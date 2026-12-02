//! Pre-compiled bloom-accelerated CSS selector matcher, cascade, HTML presentational hints,
//! inheritance, and single-pass pre-order DFS `StyleTable` builder.

use std::collections::HashMap;

use core_arena::{AtomId, AtomTable, DomArena, NodeId, NodeKind, TagId, bloom_mask, bloom_matches};

use crate::color::parse_legacy_html_color;
use crate::math::{MathContext, contains_math_function, resolve_math_tokens};
use crate::parser::{
    AttrOp, Combinator, ComplexSelector, CompoundSelector, PseudoClass, PseudoElement, Specificity,
    Stylesheet, parse_inline_declarations, parse_selector_list, parse_stylesheet,
};
use crate::properties::{
    BackgroundImageSpec, BackgroundSizeSpec, ColorSchemeSpec, ColorSpec, ContentSpec, CursorSpec,
    FontSizeSpec, FontWeightSpec, GridLineSpec, GridMinMaxBound, GridTrackSpec, LengthSpec,
    LineHeightSpec, NUM_PROPERTIES, OverflowWrapSpec, PropertyValue, TextOverflowSpec,
    TransformSpec, WordBreakSpec, expand_declaration, parse_text_align, parse_vertical_align,
};
use crate::style::{
    AlignContent, AlignSelf, BackgroundImage, BackgroundOrigin, BackgroundPosition, BackgroundSize,
    BackgroundStyle, BorderStyle, BoxAlignmentStyle, BoxStyle, Color, CompactLength, FirstLetterDecls,
    FlexStyle,
    GradientStop, GridStyle, GridTrack, InheritedStyle, InsetStyle, JustifyItems, LinearGradient,
    OutlineStyleData, OverflowWrap, PseudoElementStyle, RadialGradient, StyleStats, StyleTable,
    TextOverflow, TextWrapStyle, Transform2D, Viewport, WordBreak,
};
use crate::ua::UA_STYLESHEET;
use crate::vars::{
    CustomPropScratch, CustomPropertyTable, VarPriority, contains_var_reference, is_custom_property,
};

/// Optional interactive state (hovered / focused node) for `:hover` and `:focus`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct InteractionState {
    pub hovered: Option<NodeId>,
    pub focused: Option<NodeId>,
}

impl InteractionState {
    fn is_hovered(&self, dom: &DomArena, node: NodeId) -> bool {
        let Some(mut cur) = self.hovered else {
            return false;
        };
        loop {
            if cur == node {
                return true;
            }
            match dom.parent(cur) {
                Some(p) => cur = p,
                None => return false,
            }
        }
    }

    fn is_focus_within(&self, dom: &DomArena, node: NodeId) -> bool {
        let Some(mut cur) = self.focused else {
            return false;
        };
        loop {
            if cur == node {
                return true;
            }
            match dom.parent(cur) {
                Some(p) => cur = p,
                None => return false,
            }
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Origin {
    Ua = 0,
    Author = 1,
}

#[derive(Clone, Debug)]
struct CompiledAttr {
    name_atom: AtomId,
    op: AttrOp,
    case_insensitive: bool,
}

#[derive(Clone, Debug)]
enum CompiledPseudo {
    Link,
    AnyLink,
    Visited,
    Hover,
    Active,
    Focus,
    FocusWithin,
    FocusVisible,
    FirstChild,
    LastChild,
    OnlyChild,
    FirstOfType,
    LastOfType,
    OnlyOfType,
    Root,
    Empty,
    Checked,
    Disabled,
    Enabled,
    NthChild(i32, i32),
    NthLastChild(i32, i32),
    NthOfType(i32, i32),
    NthLastOfType(i32, i32),
    Not(Vec<CompiledSelector>),
    Is(Vec<CompiledSelector>),
    Where(Vec<CompiledSelector>),
    Has(Vec<(Option<Combinator>, CompiledSelector)>),
    LocalLink,
    Open,
    Closed,
    PlaceholderShown,
    ReadOnly,
    ReadWrite,
    Lang(Vec<String>),
}

#[derive(Clone, Debug)]
struct CompiledCompound {
    /// Known `TagId` if tag selector matched a standard HTML tag.
    tag: Option<TagId>,
    /// Interned `AtomId` if tag selector was a custom/unknown tag name.
    unknown_tag_atom: Option<AtomId>,
    /// Required ID `AtomId`s (usually 0 or 1).
    ids: Vec<AtomId>,
    /// Required class `AtomId`s.
    classes: Vec<AtomId>,
    /// Precomputed 64-bit bloom mask OR-ed over all `classes`.
    class_bloom_mask: u64,
    /// Attribute selectors.
    attrs: Vec<CompiledAttr>,
    /// Pre-compiled pseudo-classes.
    pseudos: Vec<CompiledPseudo>,
}

#[derive(Clone, Debug)]
struct CompiledSelector {
    parts: Vec<CompiledCompound>,
    combinators: Vec<Combinator>,
    specificity: Specificity,
}

#[derive(Clone, Debug)]
struct CompiledDecl {
    value: PropertyValue,
    important: bool,
}

#[derive(Clone, Debug)]
struct CompiledRawDecl {
    name: String,
    value: String,
    important: bool,
}

#[derive(Clone, Debug)]
struct CompiledRule {
    selector: CompiledSelector,
    pseudo_element: Option<PseudoElement>,
    decl_start: u32,
    decl_end: u32,
    var_start: u32,
    var_end: u32,
    dyn_start: u32,
    dyn_end: u32,
    origin: Origin,
    source_order: u32,
}

/// Stylesheet pre-compiled against a `DomArena`'s `AtomTable` for zero-strcmp hot matching.
#[derive(Clone, Debug)]
pub struct CompiledStylesheet {
    rules: Vec<CompiledRule>,
    decls: Vec<CompiledDecl>,
    /// Custom property (`--*`) declarations, resolved per-node into `CustomPropertyTable`.
    var_decls: Vec<CompiledRawDecl>,
    /// Regular declarations containing `var(...)` or `calc/min/max/clamp(...)`,
    /// resolved per-node before `expand_declaration`.
    dynamic_decls: Vec<CompiledRawDecl>,
    /// Rules whose subject (rightmost compound selector) has an `#id`.
    id_buckets: HashMap<AtomId, Vec<u32>>,
    /// Rules whose subject has a `.class` (no `#id`), indexed by the most specific class `AtomId`.
    /// O(classes_on_node) lookup — unpruned rules for absent classes cost zero cycles!
    class_buckets: HashMap<AtomId, Vec<u32>>,
    /// Total number of rules stored across `class_buckets` (for fast-reject telemetry).
    class_bucket_rule_count: usize,
    /// Rules whose subject requires `:root` (only evaluated on `<html>`).
    root_rules: Vec<u32>,
    /// Rules whose subject has an `[attr]` selector (no `#id`/`.class`/`:root`), indexed by attribute name `AtomId`.
    attr_buckets: HashMap<AtomId, Vec<u32>>,
    /// Rules whose subject is a custom/unknown element tag (e.g. `<react-partial>`, `<turbo-frame>`).
    unknown_tag_buckets: HashMap<AtomId, Vec<u32>>,
    /// Rules whose subject has a known `TagId` (no `#id`, no `.class`, no `[attr]`).
    tag_buckets: Vec<Vec<u32>>,
    /// Fallback rules (universal `*`, bare `:pseudo`).
    other_rules: Vec<u32>,
}

const TAG_BUCKET_COUNT: usize = (TagId::Dialog as usize) + 1;

enum AtomResolver<'a> {
    Lookup(&'a AtomTable),
    Intern(&'a mut AtomTable),
}

impl AtomResolver<'_> {
    #[inline]
    fn resolve(&mut self, s: &str) -> Option<AtomId> {
        match self {
            AtomResolver::Lookup(table) => table.lookup(s),
            AtomResolver::Intern(table) => Some(table.intern(s)),
        }
    }

    #[inline]
    fn resolve_ascii_lowercase(&mut self, s: &str) -> Option<AtomId> {
        match self {
            AtomResolver::Lookup(table) => table.lookup_ascii_lowercase(s),
            AtomResolver::Intern(table) => Some(table.intern_ascii_lowercase(s)),
        }
    }
}

impl CompiledStylesheet {
    /// Compiles the UA stylesheet and any number of author `Stylesheet`s against `dom`,
    /// pruning rules whose selector atoms do not appear in `dom`.
    pub fn compile(dom: &DomArena, author_sheets: &[Stylesheet], viewport: Viewport) -> Self {
        Self::compile_inner(AtomResolver::Lookup(&dom.atoms), author_sheets, viewport)
    }

    /// Compiles the UA stylesheet and author `Stylesheet`s against a persistent origin
    /// `AtomTable`, interning all selector atoms so the resulting `CompiledStylesheet` can
    /// be cached and reused across multiple pages whose `DomArena`s are seeded with `atoms`.
    pub fn compile_with_atoms(
        atoms: &mut AtomTable,
        author_sheets: &[Stylesheet],
        viewport: Viewport,
    ) -> Self {
        Self::compile_inner(AtomResolver::Intern(atoms), author_sheets, viewport)
    }

    fn compile_inner(
        mut resolver: AtomResolver<'_>,
        author_sheets: &[Stylesheet],
        viewport: Viewport,
    ) -> Self {
        let ua_sheet = parse_stylesheet(UA_STYLESHEET, viewport);
        let mut compiled = Self {
            rules: Vec::new(),
            decls: Vec::new(),
            var_decls: Vec::new(),
            dynamic_decls: Vec::new(),
            id_buckets: HashMap::new(),
            class_buckets: HashMap::new(),
            class_bucket_rule_count: 0,
            root_rules: Vec::new(),
            attr_buckets: HashMap::new(),
            unknown_tag_buckets: HashMap::new(),
            tag_buckets: vec![Vec::new(); TAG_BUCKET_COUNT],
            other_rules: Vec::new(),
        };
        let mut source_order: u32 = 0;
        compiled.add_stylesheet(&mut resolver, &ua_sheet, Origin::Ua, &mut source_order);
        for sheet in author_sheets {
            compiled.add_stylesheet(&mut resolver, sheet, Origin::Author, &mut source_order);
        }
        compiled
    }

    fn add_stylesheet(
        &mut self,
        resolver: &mut AtomResolver<'_>,
        sheet: &Stylesheet,
        origin: Origin,
        source_order: &mut u32,
    ) {
        let mut expanded = Vec::new();
        for rule in &sheet.rules {
            if rule.selectors.iter().any(selector_has_unsupported_pseudo) {
                continue;
            }
            let decl_start = self.decls.len() as u32;
            let var_start = self.var_decls.len() as u32;
            let dyn_start = self.dynamic_decls.len() as u32;
            for decl in &rule.declarations {
                if is_custom_property(&decl.name) {
                    self.var_decls.push(CompiledRawDecl {
                        name: decl.name.clone(),
                        value: decl.value.clone(),
                        important: decl.important,
                    });
                } else if contains_var_reference(&decl.value)
                    || contains_math_function(&decl.value)
                    || (decl.name != "content" && contains_attr_function(&decl.value))
                {
                    self.dynamic_decls.push(CompiledRawDecl {
                        name: decl.name.clone(),
                        value: decl.value.clone(),
                        important: decl.important,
                    });
                } else {
                    expanded.clear();
                    expand_declaration(&decl.name, &decl.value, &mut expanded);
                    for pv in expanded.drain(..) {
                        self.decls.push(CompiledDecl {
                            value: pv,
                            important: decl.important,
                        });
                    }
                }
            }
            let decl_end = self.decls.len() as u32;
            let var_end = self.var_decls.len() as u32;
            let dyn_end = self.dynamic_decls.len() as u32;
            if decl_start == decl_end && var_start == var_end && dyn_start == dyn_end {
                continue;
            }
            for sel in &rule.selectors {
                let Some(csel) = compile_complex_selector(resolver, sel) else {
                    continue;
                };
                let rule_idx = self.rules.len() as u32;
                let subject = csel.parts.last().expect("selector has at least one part");

                self.bucket_subject_rule(subject, rule_idx);

                self.rules.push(CompiledRule {
                    selector: csel,
                    pseudo_element: sel.pseudo_element,
                    decl_start,
                    decl_end,
                    var_start,
                    var_end,
                    dyn_start,
                    dyn_end,
                    origin,
                    source_order: *source_order,
                });
                *source_order = source_order.saturating_add(1);
            }
        }
    }

    /// Places `rule_idx` into the most selective subject bucket:
    /// `:root` > `#id` > `.class` > `unknown-tag` > `[attr]` > `tag` > fallback,
    /// including promoting single-branch or all-tag `:is()`/`:where()` subjects so modern
    /// Primer/Tailwind stylesheets don't flood `other_rules`.
    fn bucket_subject_rule(&mut self, subject: &CompiledCompound, rule_idx: u32) {
        if self.try_bucket_compound(subject, rule_idx) {
            return;
        }

        // Inspect `:is(...)` / `:where(...)` in the subject for fast bucketing
        for pseudo in &subject.pseudos {
            let branches = match pseudo {
                CompiledPseudo::Is(b) | CompiledPseudo::Where(b) if !b.is_empty() => b,
                _ => continue,
            };
            if branches.len() == 1 {
                if let Some(inner_sub) = branches[0].parts.last()
                    && self.try_bucket_compound(inner_sub, rule_idx)
                {
                    return;
                }
            } else {
                // If every branch has a known `TagId`, bucket into each unique `TagId` bucket
                // (mutually exclusive per DOM node -> zero duplicate rule evaluations!).
                let mut tag_ids: Vec<TagId> = Vec::with_capacity(branches.len());
                let mut all_have_tag = true;
                for br in branches {
                    if let Some(tid) = br.parts.last().and_then(|s| s.tag)
                        && (tid.as_u16() as usize) < self.tag_buckets.len()
                    {
                        if !tag_ids.contains(&tid) {
                            tag_ids.push(tid);
                        }
                    } else {
                        all_have_tag = false;
                        break;
                    }
                }
                if all_have_tag && !tag_ids.is_empty() {
                    for tid in tag_ids {
                        self.tag_buckets[tid.as_u16() as usize].push(rule_idx);
                    }
                    return;
                }
            }
        }

        self.other_rules.push(rule_idx);
    }

    fn try_bucket_compound(&mut self, subject: &CompiledCompound, rule_idx: u32) -> bool {
        if subject
            .pseudos
            .iter()
            .any(|p| matches!(p, CompiledPseudo::Root))
        {
            self.root_rules.push(rule_idx);
            return true;
        }
        if let Some(&id_atom) = subject.ids.first() {
            self.id_buckets.entry(id_atom).or_default().push(rule_idx);
            return true;
        }
        if let Some(&class_atom) = subject.classes.last() {
            self.class_buckets
                .entry(class_atom)
                .or_default()
                .push(rule_idx);
            self.class_bucket_rule_count += 1;
            return true;
        }
        if let Some(tag_atom) = subject.unknown_tag_atom {
            self.unknown_tag_buckets
                .entry(tag_atom)
                .or_default()
                .push(rule_idx);
            return true;
        }
        if let Some(attr) = subject.attrs.first() {
            self.attr_buckets
                .entry(attr.name_atom)
                .or_default()
                .push(rule_idx);
            return true;
        }
        if let Some(tid) = subject.tag {
            let idx = tid.as_u16() as usize;
            if idx < self.tag_buckets.len() {
                self.tag_buckets[idx].push(rule_idx);
                return true;
            }
        }
        false
    }

    #[inline]
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }
}

fn compile_complex_selector(
    resolver: &mut AtomResolver<'_>,
    sel: &ComplexSelector,
) -> Option<CompiledSelector> {
    if sel.parts.is_empty() {
        return None;
    }
    let mut parts = Vec::with_capacity(sel.parts.len());
    for part in &sel.parts {
        parts.push(compile_compound(resolver, part)?);
    }
    Some(CompiledSelector {
        parts,
        combinators: sel.combinators.clone(),
        specificity: sel.specificity,
    })
}

fn selector_has_unsupported_pseudo(sel: &ComplexSelector) -> bool {
    sel.parts.iter().any(|part| {
        part.pseudos.iter().any(|p| match p {
            PseudoClass::Unsupported => true,
            PseudoClass::Not(inner) | PseudoClass::Is(inner) | PseudoClass::Where(inner) => {
                inner.iter().any(selector_has_unsupported_pseudo)
            }
            PseudoClass::Has(inner) => {
                inner.iter().any(|(_, s)| selector_has_unsupported_pseudo(s))
            }
            _ => false,
        })
    })
}

fn compile_compound(
    resolver: &mut AtomResolver<'_>,
    part: &CompoundSelector,
) -> Option<CompiledCompound> {
    let mut pseudos = Vec::with_capacity(part.pseudos.len());
    for p in &part.pseudos {
        let compiled = match p {
            PseudoClass::Link => CompiledPseudo::Link,
            PseudoClass::AnyLink => CompiledPseudo::AnyLink,
            PseudoClass::Visited => CompiledPseudo::Visited,
            PseudoClass::Hover => CompiledPseudo::Hover,
            PseudoClass::Active => CompiledPseudo::Active,
            PseudoClass::Focus => CompiledPseudo::Focus,
            PseudoClass::FocusWithin => CompiledPseudo::FocusWithin,
            PseudoClass::FocusVisible => CompiledPseudo::FocusVisible,
            PseudoClass::FirstChild => CompiledPseudo::FirstChild,
            PseudoClass::LastChild => CompiledPseudo::LastChild,
            PseudoClass::OnlyChild => CompiledPseudo::OnlyChild,
            PseudoClass::FirstOfType => CompiledPseudo::FirstOfType,
            PseudoClass::LastOfType => CompiledPseudo::LastOfType,
            PseudoClass::OnlyOfType => CompiledPseudo::OnlyOfType,
            PseudoClass::Root => CompiledPseudo::Root,
            PseudoClass::Empty => CompiledPseudo::Empty,
            PseudoClass::Checked => CompiledPseudo::Checked,
            PseudoClass::Disabled => CompiledPseudo::Disabled,
            PseudoClass::Enabled => CompiledPseudo::Enabled,
            PseudoClass::NthChild(a, b) => CompiledPseudo::NthChild(*a, *b),
            PseudoClass::NthLastChild(a, b) => CompiledPseudo::NthLastChild(*a, *b),
            PseudoClass::NthOfType(a, b) => CompiledPseudo::NthOfType(*a, *b),
            PseudoClass::NthLastOfType(a, b) => CompiledPseudo::NthLastOfType(*a, *b),
            PseudoClass::Not(inner_sels) => {
                if inner_sels.iter().any(selector_has_unsupported_pseudo) {
                    return None;
                }
                // Inner selectors whose atoms don't exist in `dom` can never match any node,
                // so omitting them preserves exact `:not(...)` semantics without pruning the rule.
                let compiled_inner: Vec<CompiledSelector> = inner_sels
                    .iter()
                    .filter_map(|s| compile_complex_selector(resolver, s))
                    .collect();
                CompiledPseudo::Not(compiled_inner)
            }
            PseudoClass::Is(inner_sels) => {
                // Forgiving selector list: skip unmatchable/unsupported branches; if none survive, prune rule.
                let compiled_inner: Vec<CompiledSelector> = inner_sels
                    .iter()
                    .filter_map(|s| compile_complex_selector(resolver, s))
                    .collect();
                if compiled_inner.is_empty() {
                    return None;
                }
                CompiledPseudo::Is(compiled_inner)
            }
            PseudoClass::Where(inner_sels) => {
                let compiled_inner: Vec<CompiledSelector> = inner_sels
                    .iter()
                    .filter_map(|s| compile_complex_selector(resolver, s))
                    .collect();
                if compiled_inner.is_empty() {
                    return None;
                }
                CompiledPseudo::Where(compiled_inner)
            }
            PseudoClass::Has(inner_sels) => {
                if inner_sels.iter().any(|(_, s)| selector_has_unsupported_pseudo(s)) {
                    return None;
                }
                let compiled_inner: Vec<(Option<Combinator>, CompiledSelector)> = inner_sels
                    .iter()
                    .filter_map(|(c, s)| compile_complex_selector(resolver, s).map(|cs| (*c, cs)))
                    .collect();
                if compiled_inner.is_empty() {
                    return None;
                }
                CompiledPseudo::Has(compiled_inner)
            }
            PseudoClass::LocalLink => CompiledPseudo::LocalLink,
            PseudoClass::Open => CompiledPseudo::Open,
            PseudoClass::Closed => CompiledPseudo::Closed,
            PseudoClass::PlaceholderShown => CompiledPseudo::PlaceholderShown,
            PseudoClass::ReadOnly => CompiledPseudo::ReadOnly,
            PseudoClass::ReadWrite => CompiledPseudo::ReadWrite,
            PseudoClass::Lang(langs) => CompiledPseudo::Lang(langs.clone()),
            PseudoClass::Unsupported => return None,
        };
        pseudos.push(compiled);
    }

    let mut tag = None;
    let mut unknown_tag_atom = None;
    if let Some(ref tag_name) = part.tag {
        let tid = TagId::from_ascii_lowercase(tag_name);
        if tid != TagId::Unknown {
            tag = Some(tid);
        } else {
            // Custom tag: if it never appears in the DOM (lookup mode), prune this selector.
            let atom = resolver.resolve_ascii_lowercase(tag_name)?;
            unknown_tag_atom = Some(atom);
        }
    }

    let mut ids = Vec::with_capacity(part.ids.len());
    for id in &part.ids {
        let atom = resolver.resolve(id)?;
        ids.push(atom);
    }

    let mut classes = Vec::with_capacity(part.classes.len());
    let mut class_bloom_mask = 0u64;
    for cls in &part.classes {
        let atom = resolver.resolve(cls)?;
        class_bloom_mask |= bloom_mask(atom);
        classes.push(atom);
    }

    let mut attrs = Vec::with_capacity(part.attrs.len());
    for a in &part.attrs {
        let atom = resolver.resolve_ascii_lowercase(&a.name)?;
        attrs.push(CompiledAttr {
            name_atom: atom,
            op: a.op.clone(),
            case_insensitive: a.case_insensitive,
        });
    }

    Some(CompiledCompound {
        tag,
        unknown_tag_atom,
        ids,
        classes,
        class_bloom_mask,
        attrs,
        pseudos,
    })
}

/// Cascade priority key for a single CSS property slot.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct CascadeKey {
    /// 0 = UA normal, 1 = HTML presentational hint, 2 = Author normal,
    /// 3 = Author `!important`, 4 = UA `!important`.
    level: u8,
    specificity: Specificity,
    source_order: u32,
}

#[derive(Clone, Debug)]
struct WinningProp {
    key: CascadeKey,
    value: PropertyValue,
}

#[derive(Clone, Debug)]
struct PendingMathDecl {
    name: String,
    value: String,
    key: CascadeKey,
}

/// Memoized result of resolving a compiled `dynamic_decl` inside a specific CSS variable `ScopeId`.
#[derive(Clone, Debug)]
enum CachedDynDecl {
    /// `var()` resolution failed (missing/cyclic custom property without fallback).
    Invalid,
    /// Fully expanded `PropertyValue`s (no `calc()`/`min()`/`max()`/`clamp()`).
    Expanded(Vec<PropertyValue>),
    /// `var()`-resolved string still containing a math function evaluated per-element (`em`).
    PendingMath(String),
}

struct CascadeScratch {
    slots: [Option<WinningProp>; NUM_PROPERTIES],
    matched_rules: Vec<u32>,
    matched_before: Vec<u32>,
    matched_after: Vec<u32>,
    matched_first_letter: Vec<u32>,
    inline_expanded: Vec<PropertyValue>,
    var_scratch: CustomPropScratch,
    pending_math: Vec<PendingMathDecl>,
    /// Memoizes `(custom_prop_scope_id, compiled_dyn_decl_idx)` -> resolved/expanded result.
    dyn_decl_cache: HashMap<(u32, u32), CachedDynDecl>,
}

impl CascadeScratch {
    fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| None),
            matched_rules: Vec::with_capacity(32),
            matched_before: Vec::with_capacity(8),
            matched_after: Vec::with_capacity(8),
            matched_first_letter: Vec::with_capacity(4),
            inline_expanded: Vec::with_capacity(16),
            var_scratch: CustomPropScratch::new(),
            pending_math: Vec::with_capacity(8),
            dyn_decl_cache: HashMap::with_capacity(64),
        }
    }

    #[inline]
    fn clear_slots(&mut self) {
        self.slots.fill(None);
    }

    #[inline]
    fn insert(&mut self, value: PropertyValue, key: CascadeKey) {
        insert_slot(&mut self.slots, value, key);
    }
}

#[inline]
fn insert_slot(
    slots: &mut [Option<WinningProp>; NUM_PROPERTIES],
    value: PropertyValue,
    key: CascadeKey,
) {
    let idx = value.prop_id();
    match &slots[idx] {
        Some(prev) if prev.key > key => {}
        _ => {
            slots[idx] = Some(WinningProp { key, value });
        }
    }
}

/// Computes `StyleTable` for every node in `dom` given raw CSS strings (inline `<style>` blocks
/// and fetched external stylesheets) and `viewport`.
pub fn compute_styles_from_css(
    dom: &DomArena,
    css_sources: &[&str],
    viewport: Viewport,
    interaction: InteractionState,
) -> StyleTable {
    let sheets: Vec<Stylesheet> = css_sources
        .iter()
        .map(|src| parse_stylesheet(src, viewport))
        .collect();
    compute_styles(dom, &sheets, viewport, interaction)
}

/// Computes `StyleTable` for every node in `dom` given pre-parsed author `Stylesheet`s.
pub fn compute_styles(
    dom: &DomArena,
    author_sheets: &[Stylesheet],
    viewport: Viewport,
    interaction: InteractionState,
) -> StyleTable {
    let compiled = CompiledStylesheet::compile(dom, author_sheets, viewport);
    compute_styles_compiled(dom, &compiled, viewport, interaction)
}

/// Computes `StyleTable` using an already-compiled `CompiledStylesheet`.
pub fn compute_styles_compiled(
    dom: &DomArena,
    compiled: &CompiledStylesheet,
    viewport: Viewport,
    interaction: InteractionState,
) -> StyleTable {
    let n = dom.len();
    let mut inherited = vec![InheritedStyle::default(); n];
    let mut box_style = vec![BoxStyle::default(); n];
    let mut flex_styles: HashMap<NodeId, FlexStyle> = HashMap::new();
    let mut grid_styles: HashMap<NodeId, GridStyle> = HashMap::new();
    let mut insets: HashMap<NodeId, InsetStyle> = HashMap::new();
    let mut transforms: HashMap<NodeId, Transform2D> = HashMap::new();
    let mut z_indices: HashMap<NodeId, i32> = HashMap::new();
    let mut backgrounds: HashMap<NodeId, BackgroundStyle> = HashMap::new();
    let mut before_styles: HashMap<NodeId, PseudoElementStyle> = HashMap::new();
    let mut after_styles: HashMap<NodeId, PseudoElementStyle> = HashMap::new();
    let mut first_letter_styles: HashMap<NodeId, PseudoElementStyle> = HashMap::new();
    let mut first_letter_decls: HashMap<NodeId, FirstLetterDecls> = HashMap::new();
    let mut box_alignments: HashMap<NodeId, BoxAlignmentStyle> = HashMap::new();
    let mut text_wraps: HashMap<NodeId, TextWrapStyle> = HashMap::new();
    let mut outlines: HashMap<NodeId, OutlineStyleData> = HashMap::new();
    let mut cursors: HashMap<NodeId, &'static str> = HashMap::new();
    let mut color_schemes: HashMap<NodeId, &'static str> = HashMap::new();
    let mut stats = StyleStats {
        bloom_checks: 0,
        bloom_rejects: 0,
        rules_compiled: compiled.rule_count(),
        elements_styled: 0,
    };

    let mut scratch = CascadeScratch::new();
    let mut custom_props = CustomPropertyTable::new(n);
    let mut root_font_size: f32 = 16.0;

    // Pre-order DFS guarantee: parent index < child index for every node.
    for i in 0..n {
        let node = NodeId(i as u32);
        let parent_node = dom.parent(node);
        let parent_inh = parent_node
            .map(|p| inherited[p.index()])
            .unwrap_or_default();
        let parent_tw = if text_wraps.is_empty() {
            TextWrapStyle::default()
        } else {
            parent_node
                .and_then(|p| text_wraps.get(&p).copied())
                .unwrap_or_default()
        };
        let parent_cursor = if cursors.is_empty() {
            "auto"
        } else {
            parent_node
                .and_then(|p| cursors.get(&p).copied())
                .unwrap_or("auto")
        };
        let parent_color_scheme = if color_schemes.is_empty() {
            "normal"
        } else {
            parent_node
                .and_then(|p| color_schemes.get(&p).copied())
                .unwrap_or("normal")
        };

        match dom.kind(node) {
            NodeKind::Document | NodeKind::Comment => {
                custom_props.inherit_only(node, parent_node);
                inherited[i] = parent_inh;
                box_style[i] = BoxStyle::default();
            }
            NodeKind::Text => {
                custom_props.inherit_only(node, parent_node);
                inherited[i] = parent_inh;
                box_style[i] = BoxStyle::default();
                let inherited_tw = TextWrapStyle {
                    overflow_wrap: parent_tw.overflow_wrap,
                    word_break: parent_tw.word_break,
                    text_overflow: TextOverflow::Clip,
                };
                if inherited_tw != TextWrapStyle::default() {
                    text_wraps.insert(node, inherited_tw);
                }
            }
            NodeKind::Element => {
                stats.elements_styled += 1;
                scratch.clear_slots();
                scratch.matched_rules.clear();
                scratch.var_scratch.clear();
                scratch.pending_math.clear();

                collect_matching_rules(
                    dom,
                    compiled,
                    node,
                    interaction,
                    &mut stats,
                    &mut scratch.matched_rules,
                );

                // Partition matched rules into element rules vs `::before` / `::after` pseudo rules.
                scratch.matched_before.clear();
                scratch.matched_after.clear();
                scratch.matched_first_letter.clear();
                let mut write_idx = 0usize;
                for read_idx in 0..scratch.matched_rules.len() {
                    let ridx = scratch.matched_rules[read_idx];
                    match compiled.rules[ridx as usize].pseudo_element {
                        None => {
                            scratch.matched_rules[write_idx] = ridx;
                            write_idx += 1;
                        }
                        Some(PseudoElement::Before) => scratch.matched_before.push(ridx),
                        Some(PseudoElement::After) => scratch.matched_after.push(ridx),
                        Some(PseudoElement::FirstLetter) => scratch.matched_first_letter.push(ridx),
                    }
                }
                scratch.matched_rules.truncate(write_idx);

                // Parse inline `style="..."` once so inline custom properties participate
                // before `var()` substitution on this element.
                let inline_decls = dom
                    .attr_style(node)
                    .filter(|s| !s.is_empty())
                    .map(parse_inline_declarations);

                // 1. Cascade custom properties (`--*`) from matched rules + inline styles
                for &rule_idx in &scratch.matched_rules {
                    let rule = &compiled.rules[rule_idx as usize];
                    if rule.var_start != rule.var_end {
                        let vdecls =
                            &compiled.var_decls[rule.var_start as usize..rule.var_end as usize];
                        for d in vdecls {
                            let level = cascade_level(rule.origin, d.important);
                            scratch.var_scratch.insert(
                                &d.name,
                                &d.value,
                                VarPriority {
                                    level,
                                    specificity: rule.selector.specificity,
                                    source_order: rule.source_order,
                                },
                            );
                        }
                    }
                }
                if let Some(ref decls) = inline_decls {
                    for (idx, decl) in decls.iter().enumerate() {
                        if is_custom_property(&decl.name) {
                            let level = if decl.important { 3 } else { 2 };
                            scratch.var_scratch.insert(
                                &decl.name,
                                &decl.value,
                                VarPriority {
                                    level,
                                    specificity: Specificity::INLINE,
                                    source_order: u32::MAX - 10_000 + (idx as u32),
                                },
                            );
                        }
                    }
                }
                custom_props.commit_node(node, parent_node, &scratch.var_scratch);

                // 2. Apply matched stylesheet rules (static + dynamic var()/math)
                for m_idx in 0..scratch.matched_rules.len() {
                    let rule_idx = scratch.matched_rules[m_idx];
                    let rule = &compiled.rules[rule_idx as usize];
                    let decls = &compiled.decls[rule.decl_start as usize..rule.decl_end as usize];
                    for d in decls {
                        let level = cascade_level(rule.origin, d.important);
                        insert_slot(
                            &mut scratch.slots,
                            d.value.clone(),
                            CascadeKey {
                                level,
                                specificity: rule.selector.specificity,
                                source_order: rule.source_order,
                            },
                        );
                    }
                    if rule.dyn_start != rule.dyn_end {
                        let scope_id = custom_props.scope_id(node);
                        for dyn_idx in rule.dyn_start..rule.dyn_end {
                            let d = &compiled.dynamic_decls[dyn_idx as usize];
                            let key = CascadeKey {
                                level: cascade_level(rule.origin, d.important),
                                specificity: rule.selector.specificity,
                                source_order: rule.source_order,
                            };
                            apply_compiled_dynamic_declaration(
                                dom,
                                &custom_props,
                                node,
                                scope_id,
                                dyn_idx,
                                &d.name,
                                &d.value,
                                key,
                                parent_inh.font_size,
                                root_font_size,
                                viewport,
                                &mut scratch,
                            );
                        }
                    }
                }

                // 3. Apply HTML presentational attribute hints (level 1, zero specificity)
                apply_presentational_hints(dom, node, &mut scratch);

                // 4. Apply inline `style="..."` non-custom declarations
                if let Some(ref decls) = inline_decls {
                    for (idx, decl) in decls.iter().enumerate() {
                        if is_custom_property(&decl.name) {
                            continue;
                        }
                        let level = if decl.important { 3 } else { 2 };
                        let key = CascadeKey {
                            level,
                            specificity: Specificity::INLINE,
                            source_order: u32::MAX - 10_000 + (idx as u32),
                        };
                        if contains_var_reference(&decl.value)
                            || contains_math_function(&decl.value)
                            || (decl.name != "content" && contains_attr_function(&decl.value))
                        {
                            apply_dynamic_declaration(
                                dom,
                                &custom_props,
                                node,
                                &decl.name,
                                &decl.value,
                                key,
                                parent_inh.font_size,
                                root_font_size,
                                viewport,
                                &mut scratch,
                            );
                        } else {
                            scratch.inline_expanded.clear();
                            expand_declaration(
                                &decl.name,
                                &decl.value,
                                &mut scratch.inline_expanded,
                            );
                            for pv in scratch.inline_expanded.drain(..) {
                                insert_slot(&mut scratch.slots, pv, key);
                            }
                        }
                    }
                }

                // 5. Evaluate deferred math expressions using this element's computed `font-size` (`em`).
                if !scratch.pending_math.is_empty() {
                    let node_em =
                        resolve_font_size(&scratch.slots, parent_inh, root_font_size, viewport).0;
                    for pending_idx in 0..scratch.pending_math.len() {
                        let name = scratch.pending_math[pending_idx].name.as_str();
                        let value = scratch.pending_math[pending_idx].value.as_str();
                        let key = scratch.pending_math[pending_idx].key;
                        let pct_basis = match name {
                            "height" | "min-height" | "max-height" | "block-size"
                            | "min-block-size" | "max-block-size" | "top" | "bottom"
                            | "row-gap" | "inset-block" | "inset-block-start"
                            | "inset-block-end" => viewport.height,
                            "line-height" => node_em,
                            _ => viewport.width,
                        };
                        let ctx = MathContext::new(node_em, root_font_size, viewport, pct_basis);
                        let resolved = resolve_math_tokens(value, ctx);
                        scratch.inline_expanded.clear();
                        expand_declaration(name, &resolved, &mut scratch.inline_expanded);
                        for pv in scratch.inline_expanded.drain(..) {
                            insert_slot(&mut scratch.slots, pv, key);
                        }
                    }
                }

                let parent_ba = parent_node.and_then(|p| box_alignments.get(&p)).copied();
                let resolved = resolve_node_style(
                    &scratch.slots,
                    parent_inh,
                    parent_tw,
                    parent_cursor,
                    parent_color_scheme,
                    parent_ba,
                    root_font_size,
                    viewport,
                );
                if dom.tag(node) == TagId::Html {
                    root_font_size = resolved.inherited.font_size;
                }
                inherited[i] = resolved.inherited;
                box_style[i] = resolved.box_style;
                if let Some(fl) = resolved.flex {
                    flex_styles.insert(node, fl);
                }
                if let Some(gr) = resolved.grid {
                    grid_styles.insert(node, gr);
                }
                if let Some(ins) = resolved.inset {
                    insets.insert(node, ins);
                }
                if let Some(tr) = resolved.transform {
                    transforms.insert(node, tr);
                }
                if let Some(z) = resolved.z_index {
                    z_indices.insert(node, z);
                }
                if let Some(mut bg) = resolved.background {
                    // Positioning-area inset from the border box, per `background-origin`.
                    // Percentage padding needs the containing block, so it is taken as zero here.
                    let bs = &resolved.box_style;
                    for (side, inset) in bg.origin_inset.iter_mut().enumerate() {
                        let border = bs.border_width_px(side);
                        let padding = match bg.origin {
                            BackgroundOrigin::BorderBox => 0.0,
                            BackgroundOrigin::PaddingBox => 0.0,
                            BackgroundOrigin::ContentBox => bs.padding[side].resolve_or_zero(0.0),
                        };
                        *inset = match bg.origin {
                            BackgroundOrigin::BorderBox => 0.0,
                            _ => border + padding,
                        };
                    }
                    backgrounds.insert(node, bg);
                }
                if let Some(ba) = resolved.box_alignment {
                    box_alignments.insert(node, ba);
                }
                if let Some(tw) = resolved.text_wrap {
                    text_wraps.insert(node, tw);
                }
                if let Some(outl) = resolved.outline {
                    outlines.insert(node, outl);
                }
                if let Some(cur) = resolved.cursor {
                    cursors.insert(node, cur);
                }
                if let Some(cs) = resolved.color_scheme {
                    color_schemes.insert(node, cs);
                }

                // 6. Resolve `::before` and `::after` pseudo-elements if any rules matched.
                if !scratch.matched_before.is_empty()
                    && let Some(ps) = resolve_pseudo_element(
                        dom,
                        compiled,
                        &custom_props,
                        node,
                        resolved.inherited,
                        root_font_size,
                        viewport,
                        &mut scratch,
                        PseudoElement::Before,
                    )
                {
                    before_styles.insert(node, ps);
                }
                if !scratch.matched_after.is_empty()
                    && let Some(ps) = resolve_pseudo_element(
                        dom,
                        compiled,
                        &custom_props,
                        node,
                        resolved.inherited,
                        root_font_size,
                        viewport,
                        &mut scratch,
                        PseudoElement::After,
                    )
                {
                    after_styles.insert(node, ps);
                }
                if !scratch.matched_first_letter.is_empty()
                    && let Some(ps) = resolve_pseudo_element(
                        dom,
                        compiled,
                        &custom_props,
                        node,
                        resolved.inherited,
                        root_font_size,
                        viewport,
                        &mut scratch,
                        PseudoElement::FirstLetter,
                    )
                {
                    first_letter_decls.insert(
                        node,
                        FirstLetterDecls {
                            values: scratch
                                .slots
                                .iter()
                                .flatten()
                                .map(|w| w.value.clone())
                                .collect(),
                            root_font_size,
                            viewport,
                        },
                    );
                    first_letter_styles.insert(node, ps);
                }
            }
        }
    }

    let mut table = StyleTable::new(inherited, box_style, stats);
    table.flex_styles = flex_styles;
    table.grid_styles = grid_styles;
    table.insets = insets;
    table.transforms = transforms;
    table.z_indices = z_indices;
    table.backgrounds = backgrounds;
    table.before_styles = before_styles;
    table.after_styles = after_styles;
    table.first_letter_styles = first_letter_styles;
    table.first_letter_decls = first_letter_decls;
    table.box_alignments = box_alignments;
    table.text_wraps = text_wraps;
    table.outlines = outlines;
    table.cursors = cursors;
    table.color_schemes = color_schemes;
    table
}

/// Resolves the `::first-letter` declarations of a block over `parent`, the inherited style of the
/// element containing the letter. Relative units resolve against that element.
pub(crate) fn resolve_first_letter_inherited(
    decls: &FirstLetterDecls,
    parent: InheritedStyle,
) -> InheritedStyle {
    let mut slots: [Option<WinningProp>; NUM_PROPERTIES] = std::array::from_fn(|_| None);
    for value in &decls.values {
        insert_slot(
            &mut slots,
            value.clone(),
            CascadeKey {
                level: 2,
                specificity: Specificity::default(),
                source_order: 0,
            },
        );
    }
    resolve_node_style(
        &slots,
        parent,
        TextWrapStyle::default(),
        "auto",
        "normal",
        None,
        decls.root_font_size,
        decls.viewport,
    )
    .inherited
}

#[allow(clippy::too_many_arguments)]
fn resolve_pseudo_element(
    dom: &DomArena,
    compiled: &CompiledStylesheet,
    custom_props: &CustomPropertyTable,
    node: NodeId,
    originating_inh: InheritedStyle,
    root_font_size: f32,
    viewport: Viewport,
    scratch: &mut CascadeScratch,
    which: PseudoElement,
) -> Option<PseudoElementStyle> {
    scratch.clear_slots();
    scratch.pending_math.clear();

    let rule_count = match which {
        PseudoElement::Before => scratch.matched_before.len(),
        PseudoElement::After => scratch.matched_after.len(),
        PseudoElement::FirstLetter => scratch.matched_first_letter.len(),
    };
    let scope_id = custom_props.scope_id(node);

    for m_idx in 0..rule_count {
        let rule_idx = match which {
            PseudoElement::Before => scratch.matched_before[m_idx],
            PseudoElement::After => scratch.matched_after[m_idx],
            PseudoElement::FirstLetter => scratch.matched_first_letter[m_idx],
        };
        let rule = &compiled.rules[rule_idx as usize];
        let decls = &compiled.decls[rule.decl_start as usize..rule.decl_end as usize];
        for d in decls {
            let level = cascade_level(rule.origin, d.important);
            insert_slot(
                &mut scratch.slots,
                d.value.clone(),
                CascadeKey {
                    level,
                    specificity: rule.selector.specificity,
                    source_order: rule.source_order,
                },
            );
        }
        if rule.dyn_start != rule.dyn_end {
            for dyn_idx in rule.dyn_start..rule.dyn_end {
                let d = &compiled.dynamic_decls[dyn_idx as usize];
                let level = cascade_level(rule.origin, d.important);
                let key = CascadeKey {
                    level,
                    specificity: rule.selector.specificity,
                    source_order: rule.source_order,
                };
                apply_compiled_dynamic_declaration(
                    dom,
                    custom_props,
                    node,
                    scope_id,
                    dyn_idx,
                    &d.name,
                    &d.value,
                    key,
                    originating_inh.font_size,
                    root_font_size,
                    viewport,
                    scratch,
                );
            }
        }
    }

    // `::first-letter` generates no content of its own: it styles text the originating block
    // already contains, so it has no `content` requirement.
    let content_text = if which == PseudoElement::FirstLetter {
        String::new()
    } else {
        // Check winning `content` property: `ContentSpec::Text` or `ContentSpec::Attr` generates a pseudo-element box.
        let content_slot = &scratch.slots[PropertyValue::Content(ContentSpec::Normal).prop_id()];
        match content_slot.as_ref().map(|w| &w.value) {
            Some(PropertyValue::Content(ContentSpec::Text(s))) => s.to_string(),
            Some(PropertyValue::Content(ContentSpec::Attr { name, fallback })) => dom
                .attr(node, name)
                .map(str::to_string)
                .or_else(|| fallback.as_ref().map(|f| f.to_string()))
                .unwrap_or_default(),
            _ => return None,
        }
    };

    if !scratch.pending_math.is_empty() {
        let node_em =
            resolve_font_size(&scratch.slots, originating_inh, root_font_size, viewport).0;
        for pending_idx in 0..scratch.pending_math.len() {
            let name = scratch.pending_math[pending_idx].name.as_str();
            let value = scratch.pending_math[pending_idx].value.as_str();
            let key = scratch.pending_math[pending_idx].key;
            let pct_basis = match name {
                "height" | "min-height" | "max-height" | "block-size" | "min-block-size"
                | "max-block-size" | "top" | "bottom" | "row-gap" => viewport.height,
                "line-height" => node_em,
                _ => viewport.width,
            };
            let ctx = MathContext::new(node_em, root_font_size, viewport, pct_basis);
            let resolved = resolve_math_tokens(value, ctx);
            scratch.inline_expanded.clear();
            expand_declaration(name, &resolved, &mut scratch.inline_expanded);
            for pv in scratch.inline_expanded.drain(..) {
                insert_slot(&mut scratch.slots, pv, key);
            }
        }
    }

    let resolved = resolve_node_style(
        &scratch.slots,
        originating_inh,
        TextWrapStyle::default(),
        "auto",
        "normal",
        None,
        root_font_size,
        viewport,
    );
    if resolved.box_style.display == crate::style::Display::None || resolved.box_style.opacity == 0
    {
        return None;
    }
    Some(PseudoElementStyle {
        content: content_text,
        inherited: resolved.inherited,
        box_style: resolved.box_style,
        text_wrap: resolved.text_wrap.unwrap_or_default(),
        insets: resolved.inset,
        background: resolved.background,
        z_index: resolved.z_index,
        flex: resolved.flex,
        box_alignment: resolved.box_alignment,
        transform: resolved.transform,
    })
}

#[inline]
fn cascade_level(origin: Origin, important: bool) -> u8 {
    match (origin, important) {
        (Origin::Ua, false) => 0,
        (Origin::Author, false) => 2,
        (Origin::Author, true) => 3,
        (Origin::Ua, true) => 4,
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_compiled_dynamic_declaration(
    dom: &DomArena,
    custom_props: &CustomPropertyTable,
    node: NodeId,
    scope_id: u32,
    dyn_idx: u32,
    name: &str,
    raw_value: &str,
    key: CascadeKey,
    parent_font_size: f32,
    root_font_size: f32,
    viewport: Viewport,
    scratch: &mut CascadeScratch,
) {
    if name != "content" && contains_attr_function(raw_value) {
        apply_dynamic_declaration(
            dom,
            custom_props,
            node,
            name,
            raw_value,
            key,
            parent_font_size,
            root_font_size,
            viewport,
            scratch,
        );
        return;
    }
    let cache_key = (scope_id, dyn_idx);
    if !scratch.dyn_decl_cache.contains_key(&cache_key) {
        let entry = match custom_props.resolve_value(node, raw_value) {
            None => CachedDynDecl::Invalid,
            Some(var_resolved) => {
                if contains_math_function(&var_resolved) {
                    CachedDynDecl::PendingMath(var_resolved.into_owned())
                } else {
                    scratch.inline_expanded.clear();
                    expand_declaration(name, &var_resolved, &mut scratch.inline_expanded);
                    CachedDynDecl::Expanded(scratch.inline_expanded.clone())
                }
            }
        };
        scratch.dyn_decl_cache.insert(cache_key, entry);
    }

    match scratch.dyn_decl_cache.get(&cache_key) {
        Some(CachedDynDecl::Invalid) | None => {
            insert_unset_for_property(&mut scratch.slots, name, key);
        }
        Some(CachedDynDecl::Expanded(pvs)) => {
            for pv in pvs {
                insert_slot(&mut scratch.slots, pv.clone(), key);
            }
        }
        Some(CachedDynDecl::PendingMath(var_resolved)) => {
            if name == "font-size" {
                let ctx =
                    MathContext::new(parent_font_size, root_font_size, viewport, parent_font_size);
                let math_resolved = resolve_math_tokens(var_resolved, ctx);
                scratch.inline_expanded.clear();
                expand_declaration(name, &math_resolved, &mut scratch.inline_expanded);
                for pv in scratch.inline_expanded.drain(..) {
                    insert_slot(&mut scratch.slots, pv, key);
                }
            } else {
                scratch.pending_math.push(PendingMathDecl {
                    name: name.to_string(),
                    value: var_resolved.clone(),
                    key,
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_dynamic_declaration(
    dom: &DomArena,
    custom_props: &CustomPropertyTable,
    node: NodeId,
    name: &str,
    raw_value: &str,
    key: CascadeKey,
    parent_font_size: f32,
    root_font_size: f32,
    viewport: Viewport,
    scratch: &mut CascadeScratch,
) {
    let attr_resolved;
    let effective_raw = if name != "content" && contains_attr_function(raw_value) {
        let Some(r) = resolve_attr_functions(dom, node, raw_value) else {
            insert_unset_for_property(&mut scratch.slots, name, key);
            return;
        };
        attr_resolved = r;
        attr_resolved.as_str()
    } else {
        raw_value
    };
    let Some(var_resolved) = custom_props.resolve_value(node, effective_raw) else {
        insert_unset_for_property(&mut scratch.slots, name, key);
        return;
    };
    if contains_math_function(&var_resolved) {
        if name == "font-size" {
            let ctx = MathContext::new(parent_font_size, root_font_size, viewport, parent_font_size);
            let math_resolved = resolve_math_tokens(&var_resolved, ctx);
            scratch.inline_expanded.clear();
            expand_declaration(name, &math_resolved, &mut scratch.inline_expanded);
            for pv in scratch.inline_expanded.drain(..) {
                insert_slot(&mut scratch.slots, pv, key);
            }
        } else {
            scratch.pending_math.push(PendingMathDecl {
                name: name.to_string(),
                value: var_resolved.into_owned(),
                key,
            });
        }
    } else {
        scratch.inline_expanded.clear();
        expand_declaration(name, &var_resolved, &mut scratch.inline_expanded);
        for pv in scratch.inline_expanded.drain(..) {
            insert_slot(&mut scratch.slots, pv, key);
        }
    }
}

/// CSS Variables §3: when a `var()` declaration is invalid at computed-value time,
/// the property must be treated as `unset` (`inherit` for inherited, `initial` for non-inherited)
/// rather than falling back to earlier declarations.
fn insert_unset_for_property(
    slots: &mut [Option<WinningProp>; NUM_PROPERTIES],
    name: &str,
    key: CascadeKey,
) {
    match name.to_ascii_lowercase().as_str() {
        "place-self" => {
            insert_slot(slots, PropertyValue::AlignSelf(AlignSelf::Auto), key);
            insert_slot(slots, PropertyValue::JustifySelf(AlignSelf::Auto), key);
        }
        "place-items" => {
            insert_slot(
                slots,
                PropertyValue::AlignItems(crate::style::AlignItems::Stretch),
                key,
            );
            insert_slot(slots, PropertyValue::JustifyItems(JustifyItems::Normal), key);
        }
        "place-content" => {
            insert_slot(slots, PropertyValue::AlignContent(AlignContent::Normal), key);
            insert_slot(
                slots,
                PropertyValue::JustifyContent(crate::style::JustifyContent::FlexStart),
                key,
            );
        }
        "outline" => {
            insert_slot(slots, PropertyValue::OutlineWidth(LengthSpec::Px(3.0)), key);
            insert_slot(slots, PropertyValue::OutlineStyle(BorderStyle::None), key);
            insert_slot(
                slots,
                PropertyValue::OutlineColor(ColorSpec::CurrentColor),
                key,
            );
        }
        other => {
            let pv = match other {
                "color" => PropertyValue::Color(ColorSpec::Inherit),
                "background-color" => {
                    PropertyValue::BackgroundColor(ColorSpec::Color(Color::TRANSPARENT))
                }
                "border-color" => PropertyValue::BorderColor(ColorSpec::CurrentColor),
                "font-size" => PropertyValue::FontSize(FontSizeSpec::Inherit),
                "font-weight" => PropertyValue::FontWeight(FontWeightSpec::Inherit),
                "display" => PropertyValue::Display(crate::style::Display::Inline),
                "opacity" => PropertyValue::Opacity(255),
                "width" => PropertyValue::Width(LengthSpec::Auto),
                "min-width" | "min-inline-size" => PropertyValue::MinWidth(LengthSpec::Auto),
                "height" => PropertyValue::Height(LengthSpec::Auto),
                "min-height" | "min-block-size" => PropertyValue::MinHeight(LengthSpec::Auto),
                "content" => PropertyValue::Content(ContentSpec::Normal),
                "align-self" => PropertyValue::AlignSelf(AlignSelf::Auto),
                "justify-self" => PropertyValue::JustifySelf(AlignSelf::Auto),
                "justify-items" => PropertyValue::JustifyItems(JustifyItems::Normal),
                "align-content" => PropertyValue::AlignContent(AlignContent::Normal),
                "align-items" => PropertyValue::AlignItems(crate::style::AlignItems::Stretch),
                "justify-content" => {
                    PropertyValue::JustifyContent(crate::style::JustifyContent::FlexStart)
                }
                "overflow-wrap" | "word-wrap" => {
                    PropertyValue::OverflowWrap(OverflowWrapSpec::Inherit)
                }
                "word-break" => PropertyValue::WordBreak(WordBreakSpec::Inherit),
                "text-overflow" => PropertyValue::TextOverflow(TextOverflowSpec::Unset),
                "outline-width" => PropertyValue::OutlineWidth(LengthSpec::Px(3.0)),
                "outline-style" => PropertyValue::OutlineStyle(BorderStyle::None),
                "outline-color" => PropertyValue::OutlineColor(ColorSpec::CurrentColor),
                "outline-offset" => PropertyValue::OutlineOffset(LengthSpec::Px(0.0)),
                "cursor" => PropertyValue::Cursor(CursorSpec::Inherit),
                "color-scheme" => PropertyValue::ColorScheme(ColorSchemeSpec::Inherit),
                _ => return,
            };
            insert_slot(slots, pv, key);
        }
    }
}

fn contains_attr_function(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut i = 0usize;
    let mut in_quote: u8 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quote != 0 {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == in_quote {
                in_quote = 0;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            in_quote = b;
            i += 1;
            continue;
        }
        if i + 5 <= bytes.len()
            && bytes[i..i + 5].eq_ignore_ascii_case(b"attr(")
            && (i == 0
                || (!bytes[i - 1].is_ascii_alphanumeric()
                    && bytes[i - 1] != b'-'
                    && bytes[i - 1] != b'_'))
        {
            return true;
        }
        i += 1;
    }
    false
}

fn resolve_attr_functions(dom: &DomArena, node: NodeId, value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut i = 0usize;
    let mut in_quote: u8 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_quote != 0 {
            out.push(b as char);
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                out.push(bytes[i] as char);
            } else if b == in_quote {
                in_quote = 0;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            in_quote = b;
            out.push(b as char);
            i += 1;
            continue;
        }
        if i + 5 <= bytes.len()
            && bytes[i..i + 5].eq_ignore_ascii_case(b"attr(")
            && (i == 0
                || (!bytes[i - 1].is_ascii_alphanumeric()
                    && bytes[i - 1] != b'-'
                    && bytes[i - 1] != b'_'))
        {
            let mut j = i + 5;
            let mut depth = 1i32;
            let mut q: u8 = 0;
            while j < bytes.len() && depth > 0 {
                let c = bytes[j];
                if q != 0 {
                    if c == b'\\' && j + 1 < bytes.len() {
                        j += 2;
                        continue;
                    }
                    if c == q {
                        q = 0;
                    }
                } else if c == b'"' || c == b'\'' {
                    q = c;
                } else if c == b'(' {
                    depth += 1;
                } else if c == b')' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                j += 1;
            }
            if depth != 0 {
                return None;
            }
            let inner = value[i + 5..j].trim();
            let resolved = eval_single_attr_func(dom, node, inner)?;
            out.push_str(&resolved);
            i = j + 1;
            continue;
        }
        let ch = value[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Some(out)
}

fn eval_single_attr_func(dom: &DomArena, node: NodeId, inner: &str) -> Option<String> {
    let (lhs, fallback) = if let Some(comma) = inner.find(',') {
        (inner[..comma].trim(), Some(inner[comma + 1..].trim()))
    } else {
        (inner.trim(), None)
    };
    let mut parts = lhs.split_whitespace();
    let name = parts.next()?;
    let unit_or_type = parts.next().map(str::to_ascii_lowercase);
    let raw_attr = dom.attr(node, name);

    let parsed = raw_attr.and_then(|val| match unit_or_type.as_deref() {
        Some(u @ ("px" | "em" | "rem" | "ex" | "vw" | "vh" | "%")) => {
            let num: f32 = val.trim().parse().ok()?;
            if num.is_finite() {
                Some(format!("{num}{u}"))
            } else {
                None
            }
        }
        Some("number") => {
            let num: f32 = val.trim().parse().ok()?;
            num.is_finite().then(|| num.to_string())
        }
        Some("raw-string") | Some("string") | None => Some(val.to_string()),
        Some(_) => None,
    });

    parsed.or_else(|| fallback.map(str::to_string))
}

fn resolve_font_size(
    slots: &[Option<WinningProp>; NUM_PROPERTIES],
    parent: InheritedStyle,
    root_font_size: f32,
    vp: Viewport,
) -> (f32, bool) {
    if let Some(w) = &slots[PropertyValue::FontSize(FontSizeSpec::Inherit).prop_id()]
        && let PropertyValue::FontSize(spec) = w.value
    {
        let resolved = match spec {
            FontSizeSpec::Inherit => parent.font_size,
            FontSizeSpec::Smaller => (parent.font_size / 1.2).max(8.0),
            FontSizeSpec::Larger => parent.font_size * 1.2,
            FontSizeSpec::Length(l) => {
                let px = l
                    .to_px(parent.font_size, root_font_size, vp, parent.font_size)
                    .unwrap_or(parent.font_size);
                if px <= 0.01 {
                    0.0
                } else {
                    px.clamp(6.0, 200.0)
                }
            }
        };
        let changed = (resolved - parent.font_size).abs() > 0.01;
        return (resolved, changed);
    }
    (parent.font_size, false)
}

fn collect_matching_rules(
    dom: &DomArena,
    compiled: &CompiledStylesheet,
    node: NodeId,
    interaction: InteractionState,
    stats: &mut StyleStats,
    out: &mut Vec<u32>,
) {
    let node_bloom = dom.class_bloom(node);
    let node_id = dom.id_atom(node);
    let node_tag = dom.tag(node);

    // 0. `:root` rules (only evaluated on `<html>`)
    if node_tag == TagId::Html && !compiled.root_rules.is_empty() {
        for &rule_idx in &compiled.root_rules {
            if matches_complex_selector(
                dom,
                &compiled.rules[rule_idx as usize].selector,
                node,
                interaction,
                stats,
            ) {
                out.push(rule_idx);
            }
        }
    }

    // 1. ID bucket
    if !node_id.is_empty()
        && let Some(bucket) = compiled.id_buckets.get(&node_id)
    {
        for &rule_idx in bucket {
            if matches_complex_selector(
                dom,
                &compiled.rules[rule_idx as usize].selector,
                node,
                interaction,
                stats,
            ) {
                out.push(rule_idx);
            }
        }
    }

    // 2. Tag bucket (known HTML tags) or custom/unknown tag bucket
    if node_tag == TagId::Unknown {
        let tag_atom = dom.tag_atom[node.index()];
        if let Some(bucket) = compiled.unknown_tag_buckets.get(&tag_atom) {
            for &rule_idx in bucket {
                if matches_complex_selector(
                    dom,
                    &compiled.rules[rule_idx as usize].selector,
                    node,
                    interaction,
                    stats,
                ) {
                    out.push(rule_idx);
                }
            }
        }
    } else {
        let tag_idx = node_tag.as_u16() as usize;
        if tag_idx < compiled.tag_buckets.len() {
            for &rule_idx in &compiled.tag_buckets[tag_idx] {
                let sel = &compiled.rules[rule_idx as usize].selector;
                let subj = sel.parts.last().unwrap();
                if subj.class_bloom_mask != 0 {
                    stats.bloom_checks += 1;
                    if !bloom_matches(node_bloom, subj.class_bloom_mask) {
                        stats.bloom_rejects += 1;
                        continue;
                    }
                }
                if matches_complex_selector_subject_bloom_checked(
                    dom,
                    sel,
                    node,
                    interaction,
                    stats,
                ) {
                    out.push(rule_idx);
                }
            }
        }
    }

    // 2b. Attribute-name buckets (zero-string-hash AtomId lookup over node's attributes)
    if !compiled.attr_buckets.is_empty() {
        for attr in dom.attrs(node) {
            if let Some(bucket) = compiled.attr_buckets.get(&attr.name) {
                for &rule_idx in bucket {
                    if matches_complex_selector(
                        dom,
                        &compiled.rules[rule_idx as usize].selector,
                        node,
                        interaction,
                        stats,
                    ) {
                        out.push(rule_idx);
                    }
                }
            }
        }
    }

    // 3. Class-indexed buckets (O(classes_on_node) instead of O(total_class_rules)!)
    let class_count = compiled.class_bucket_rule_count;
    if class_count > 0 {
        if node_bloom == 0 {
            stats.bloom_checks += class_count as u64;
            stats.bloom_rejects += class_count as u64;
        } else if let Some(class_attr) = dom.attr_class(node) {
            let mut seen_atoms = [AtomId::EMPTY; 16];
            let mut seen_len = 0usize;
            let mut rules_checked = 0usize;

            for tok in class_attr.split_ascii_whitespace() {
                let Some(atom) = dom.atoms.lookup(tok) else {
                    continue;
                };
                if seen_atoms[..seen_len].contains(&atom) {
                    continue;
                }
                if seen_len < seen_atoms.len() {
                    seen_atoms[seen_len] = atom;
                    seen_len += 1;
                }
                if let Some(bucket) = compiled.class_buckets.get(&atom) {
                    rules_checked += bucket.len();
                    for &rule_idx in bucket {
                        let sel = &compiled.rules[rule_idx as usize].selector;
                        let subj = sel.parts.last().unwrap();
                        if subj.class_bloom_mask != 0 {
                            stats.bloom_checks += 1;
                            if !bloom_matches(node_bloom, subj.class_bloom_mask) {
                                stats.bloom_rejects += 1;
                                continue;
                            }
                        }
                        if matches_complex_selector_subject_bloom_checked(
                            dom,
                            sel,
                            node,
                            interaction,
                            stats,
                        ) {
                            out.push(rule_idx);
                        }
                    }
                }
            }

            let skipped = class_count.saturating_sub(rules_checked) as u64;
            stats.bloom_checks += skipped;
            stats.bloom_rejects += skipped;
        }
    }

    // 4. Other/universal rules
    for &rule_idx in &compiled.other_rules {
        if matches_complex_selector(
            dom,
            &compiled.rules[rule_idx as usize].selector,
            node,
            interaction,
            stats,
        ) {
            out.push(rule_idx);
        }
    }
}

fn compile_selector_list(dom: &DomArena, sel: &str) -> Vec<CompiledSelector> {
    let parsed = parse_selector_list(sel);
    let mut resolver = AtomResolver::Lookup(&dom.atoms);
    parsed
        .iter()
        .filter_map(|s| compile_complex_selector(&mut resolver, s))
        .collect()
}

/// Returns the first `Element` descendant of `root` (in pre-order DFS document order)
/// matching the CSS selector list `sel`.
pub fn query_selector(dom: &DomArena, root: NodeId, sel: &str) -> Option<NodeId> {
    let compiled = compile_selector_list(dom, sel);
    if compiled.is_empty() {
        return None;
    }
    let interaction = InteractionState::default();
    let mut stats = StyleStats::default();
    dom.descendants(root).find(|&node| {
        dom.kind(node) == NodeKind::Element
            && compiled
                .iter()
                .any(|s| matches_complex_selector(dom, s, node, interaction, &mut stats))
    })
}

/// Returns all `Element` descendants of `root` (in pre-order DFS document order)
/// matching the CSS selector list `sel`.
pub fn query_selector_all(dom: &DomArena, root: NodeId, sel: &str) -> Vec<NodeId> {
    let compiled = compile_selector_list(dom, sel);
    if compiled.is_empty() {
        return Vec::new();
    }
    let interaction = InteractionState::default();
    let mut stats = StyleStats::default();
    let mut out = Vec::new();
    for node in dom.descendants(root) {
        if dom.kind(node) == NodeKind::Element
            && compiled
                .iter()
                .any(|s| matches_complex_selector(dom, s, node, interaction, &mut stats))
        {
            out.push(node);
        }
    }
    out
}

/// Returns `true` if `node` is an `Element` matching the CSS selector list `sel`.
pub fn element_matches(dom: &DomArena, node: NodeId, sel: &str) -> bool {
    if dom.kind(node) != NodeKind::Element {
        return false;
    }
    let compiled = compile_selector_list(dom, sel);
    if compiled.is_empty() {
        return false;
    }
    let interaction = InteractionState::default();
    let mut stats = StyleStats::default();
    compiled
        .iter()
        .any(|s| matches_complex_selector(dom, s, node, interaction, &mut stats))
}

#[inline]
fn matches_complex_selector(
    dom: &DomArena,
    sel: &CompiledSelector,
    node: NodeId,
    interaction: InteractionState,
    stats: &mut StyleStats,
) -> bool {
    let last = sel.parts.len() - 1;
    if !matches_compound(dom, &sel.parts[last], node, interaction, stats, false) {
        return false;
    }
    if last == 0 {
        return true;
    }
    matches_ancestors(dom, sel, last - 1, node, interaction, stats)
}

#[inline]
fn matches_complex_selector_subject_bloom_checked(
    dom: &DomArena,
    sel: &CompiledSelector,
    node: NodeId,
    interaction: InteractionState,
    stats: &mut StyleStats,
) -> bool {
    let last = sel.parts.len() - 1;
    if !matches_compound(dom, &sel.parts[last], node, interaction, stats, true) {
        return false;
    }
    if last == 0 {
        return true;
    }
    matches_ancestors(dom, sel, last - 1, node, interaction, stats)
}

fn matches_ancestors(
    dom: &DomArena,
    sel: &CompiledSelector,
    part_idx: usize,
    node: NodeId,
    interaction: InteractionState,
    stats: &mut StyleStats,
) -> bool {
    let comb = sel.combinators[part_idx];
    let target = &sel.parts[part_idx];

    match comb {
        Combinator::Child => {
            let Some(p) = dom.parent(node) else {
                return false;
            };
            if dom.kind(p) != NodeKind::Element {
                return false;
            }
            if !matches_compound(dom, target, p, interaction, stats, false) {
                return false;
            }
            if part_idx == 0 {
                true
            } else {
                matches_ancestors(dom, sel, part_idx - 1, p, interaction, stats)
            }
        }
        Combinator::Descendant => {
            let mut cur = dom.parent(node);
            while let Some(anc) = cur {
                if dom.kind(anc) == NodeKind::Element
                    && matches_compound(dom, target, anc, interaction, stats, false)
                    && (part_idx == 0
                        || matches_ancestors(dom, sel, part_idx - 1, anc, interaction, stats))
                {
                    return true;
                }
                cur = dom.parent(anc);
            }
            false
        }
        Combinator::AdjacentSibling => {
            let Some(prev) = dom.prev_element_sibling(node) else {
                return false;
            };
            if !matches_compound(dom, target, prev, interaction, stats, false) {
                return false;
            }
            if part_idx == 0 {
                true
            } else {
                matches_ancestors(dom, sel, part_idx - 1, prev, interaction, stats)
            }
        }
        Combinator::GeneralSibling => {
            let mut cur = dom.prev_element_sibling(node);
            while let Some(prev) = cur {
                if matches_compound(dom, target, prev, interaction, stats, false)
                    && (part_idx == 0
                        || matches_ancestors(dom, sel, part_idx - 1, prev, interaction, stats))
                {
                    return true;
                }
                cur = dom.prev_element_sibling(prev);
            }
            false
        }
    }
}

#[inline]
fn matches_compound(
    dom: &DomArena,
    comp: &CompiledCompound,
    node: NodeId,
    interaction: InteractionState,
    stats: &mut StyleStats,
    bloom_already_checked: bool,
) -> bool {
    // 1. Tag comparison (integer TagId / AtomId)
    if let Some(tid) = comp.tag
        && dom.tag(node) != tid
    {
        return false;
    }
    if let Some(tag_atom) = comp.unknown_tag_atom
        && dom.tag_atom(node) != tag_atom
    {
        return false;
    }

    // 2. ID comparison (integer AtomId)
    if !comp.ids.is_empty() {
        let node_id = dom.id_atom(node);
        for &req_id in &comp.ids {
            if node_id != req_id {
                return false;
            }
        }
    }

    // 3. Class bloom fast-reject + exact verification on bloom hit
    if comp.class_bloom_mask != 0 {
        if !bloom_already_checked {
            stats.bloom_checks += 1;
            if !bloom_matches(dom.class_bloom(node), comp.class_bloom_mask) {
                stats.bloom_rejects += 1;
                return false;
            }
        }
        for &cls_atom in &comp.classes {
            if !dom.has_class_atom(node, cls_atom) {
                return false;
            }
        }
    }

    // 4. Attribute selectors
    for attr in &comp.attrs {
        let Some(val) = dom.attr_by_atom(node, attr.name_atom) else {
            return false;
        };
        if !matches_attr_op(val, &attr.op, attr.case_insensitive) {
            return false;
        }
    }

    // 5. Pseudo-classes
    for pseudo in &comp.pseudos {
        let ok = match pseudo {
            CompiledPseudo::Link | CompiledPseudo::AnyLink => {
                matches!(dom.tag(node), TagId::A | TagId::Area)
                    && dom.has_attr_by_atom(node, dom.common.href)
            }
            CompiledPseudo::Visited | CompiledPseudo::Active => false,
            CompiledPseudo::Hover => interaction.is_hovered(dom, node),
            CompiledPseudo::Focus | CompiledPseudo::FocusVisible => {
                interaction.focused == Some(node)
            }
            CompiledPseudo::FocusWithin => interaction.is_focus_within(dom, node),
            CompiledPseudo::Root => is_root_element(dom, node),
            CompiledPseudo::FirstChild => dom.prev_element_sibling(node).is_none(),
            CompiledPseudo::LastChild => is_last_element_child(dom, node),
            CompiledPseudo::OnlyChild => {
                dom.prev_element_sibling(node).is_none() && is_last_element_child(dom, node)
            }
            CompiledPseudo::FirstOfType => matches_nth_of_type(dom, node, 0, 1),
            CompiledPseudo::LastOfType => matches_nth_last_of_type(dom, node, 0, 1),
            CompiledPseudo::OnlyOfType => {
                matches_nth_of_type(dom, node, 0, 1) && matches_nth_last_of_type(dom, node, 0, 1)
            }
            CompiledPseudo::Empty => is_empty_element(dom, node),
            CompiledPseudo::Checked => is_checked_element(dom, node),
            CompiledPseudo::Disabled => is_disabled_element(dom, node),
            CompiledPseudo::Enabled => is_enabled_element(dom, node),
            CompiledPseudo::NthChild(a, b) => matches_nth_child(dom, node, *a, *b),
            CompiledPseudo::NthLastChild(a, b) => matches_nth_last_child(dom, node, *a, *b),
            CompiledPseudo::NthOfType(a, b) => matches_nth_of_type(dom, node, *a, *b),
            CompiledPseudo::NthLastOfType(a, b) => matches_nth_last_of_type(dom, node, *a, *b),
            CompiledPseudo::Not(sels) => !sels
                .iter()
                .any(|s| matches_complex_selector(dom, s, node, interaction, stats)),
            CompiledPseudo::Is(sels) | CompiledPseudo::Where(sels) => sels
                .iter()
                .any(|s| matches_complex_selector(dom, s, node, interaction, stats)),
            CompiledPseudo::Has(sels) => sels
                .iter()
                .any(|(comb, s)| matches_has_branch(dom, *comb, s, node, interaction, stats)),
            CompiledPseudo::LocalLink => {
                matches!(dom.tag(node), TagId::A | TagId::Area)
                    && dom.attr_href(node).is_some_and(|href| href.is_empty() || href.starts_with('#'))
            }
            CompiledPseudo::Open => {
                matches!(dom.tag(node), TagId::Details | TagId::Dialog)
                    && dom.attr(node, "open").is_some()
            }
            CompiledPseudo::Closed => {
                matches!(dom.tag(node), TagId::Details | TagId::Dialog)
                    && dom.attr(node, "open").is_none()
            }
            CompiledPseudo::PlaceholderShown => is_placeholder_shown(dom, node),
            CompiledPseudo::ReadWrite => is_read_write(dom, node),
            CompiledPseudo::ReadOnly => !is_read_write(dom, node),
            CompiledPseudo::Lang(langs) => {
                if let Some(node_lang) = get_element_lang(dom, node) {
                    langs.iter().any(|range| {
                        range == "*"
                            || node_lang.eq_ignore_ascii_case(range)
                            || (node_lang.len() > range.len()
                                && node_lang.as_bytes()[range.len()] == b'-'
                                && node_lang[..range.len()].eq_ignore_ascii_case(range))
                    })
                } else {
                    false
                }
            }
        };
        if !ok {
            return false;
        }
    }

    true
}

#[inline]
fn is_placeholder_shown(dom: &DomArena, node: NodeId) -> bool {
    if !matches!(dom.tag(node), TagId::Input | TagId::Textarea) {
        return false;
    }
    let has_placeholder = dom.attr(node, "placeholder").is_some_and(|p| !p.is_empty());
    if !has_placeholder {
        return false;
    }
    let value_empty = dom.attr(node, "value").is_none_or(|v| v.is_empty());
    if dom.tag(node) == TagId::Textarea {
        value_empty
            && !dom
                .children(node)
                .any(|c| dom.kind(c) == NodeKind::Text && !dom.text(c).is_empty())
    } else {
        value_empty
    }
}

#[inline]
fn is_read_write(dom: &DomArena, node: NodeId) -> bool {
    if dom
        .attr(node, "contenteditable")
        .is_some_and(|ce| !ce.eq_ignore_ascii_case("false"))
    {
        return true;
    }
    match dom.tag(node) {
        TagId::Input | TagId::Textarea => {
            dom.attr(node, "readonly").is_none() && dom.attr(node, "disabled").is_none()
        }
        _ => false,
    }
}

#[inline]
fn matches_has_branch(
    dom: &DomArena,
    comb: Option<Combinator>,
    sel: &CompiledSelector,
    anchor: NodeId,
    interaction: InteractionState,
    stats: &mut StyleStats,
) -> bool {
    match comb {
        None => any_descendant_matches(dom, anchor, sel, interaction, stats),
        Some(Combinator::Child) => dom
            .children(anchor)
            .filter(|&c| dom.kind(c) == NodeKind::Element)
            .any(|c| matches_complex_selector(dom, sel, c, interaction, stats)),
        Some(Combinator::AdjacentSibling) => {
            let Some(parent) = dom.parent(anchor) else {
                return false;
            };
            let mut seen_anchor = false;
            for c in dom.children(parent) {
                if c == anchor {
                    seen_anchor = true;
                    continue;
                }
                if seen_anchor && dom.kind(c) == NodeKind::Element {
                    return matches_complex_selector(dom, sel, c, interaction, stats);
                }
            }
            false
        }
        Some(Combinator::GeneralSibling) => {
            let Some(parent) = dom.parent(anchor) else {
                return false;
            };
            let mut seen_anchor = false;
            for c in dom.children(parent) {
                if c == anchor {
                    seen_anchor = true;
                    continue;
                }
                if seen_anchor
                    && dom.kind(c) == NodeKind::Element
                    && matches_complex_selector(dom, sel, c, interaction, stats)
                {
                    return true;
                }
            }
            false
        }
        Some(Combinator::Descendant) => any_descendant_matches(dom, anchor, sel, interaction, stats),
    }
}

fn any_descendant_matches(
    dom: &DomArena,
    root: NodeId,
    sel: &CompiledSelector,
    interaction: InteractionState,
    stats: &mut StyleStats,
) -> bool {
    for c in dom.children(root) {
        if dom.kind(c) != NodeKind::Element {
            continue;
        }
        if matches_complex_selector(dom, sel, c, interaction, stats)
            || any_descendant_matches(dom, c, sel, interaction, stats)
        {
            return true;
        }
    }
    false
}

#[inline]
fn is_root_element(dom: &DomArena, node: NodeId) -> bool {
    dom.kind(node) == NodeKind::Element
        && (dom.tag(node) == TagId::Html
            || dom
                .parent(node)
                .is_none_or(|p| dom.kind(p) == NodeKind::Document))
}

fn get_element_lang(dom: &DomArena, mut node: NodeId) -> Option<&str> {
    loop {
        if let Some(l) = dom.attr(node, "lang").or_else(|| dom.attr(node, "xml:lang")) {
            let trimmed = l.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
        match dom.parent(node) {
            Some(p) if dom.kind(p) == NodeKind::Element => node = p,
            _ => return None,
        }
    }
}

#[inline]
fn is_checked_element(dom: &DomArena, node: NodeId) -> bool {
    match dom.tag(node) {
        TagId::Input => {
            dom.has_attr_by_atom(node, dom.common.checked)
                && dom.attr_by_atom(node, dom.common.r#type).is_some_and(|t| {
                    t.eq_ignore_ascii_case("checkbox") || t.eq_ignore_ascii_case("radio")
                })
        }
        TagId::Option => dom.has_attr_by_atom(node, dom.common.selected),
        _ => false,
    }
}

#[inline]
fn is_disabled_element(dom: &DomArena, node: NodeId) -> bool {
    let can_disable = matches!(
        dom.tag(node),
        TagId::Button
            | TagId::Input
            | TagId::Select
            | TagId::Textarea
            | TagId::Option
            | TagId::Optgroup
            | TagId::Fieldset
    );
    if !can_disable {
        return false;
    }
    if dom.has_attr_by_atom(node, dom.common.disabled) {
        return true;
    }
    // `<option>` inside a disabled `<optgroup>` is disabled per HTML5 §4.10.10.
    if dom.tag(node) == TagId::Option
        && let Some(parent) = dom.parent(node)
        && dom.tag(parent) == TagId::Optgroup
        && dom.has_attr_by_atom(parent, dom.common.disabled)
    {
        return true;
    }
    // Elements inside a disabled `<fieldset>` (except its first `<legend>` child) are disabled.
    if matches!(
        dom.tag(node),
        TagId::Button | TagId::Input | TagId::Select | TagId::Textarea
    ) {
        let mut cur = dom.parent(node);
        let mut child_of_fs = node;
        while let Some(anc) = cur {
            if dom.tag(anc) == TagId::Fieldset && dom.has_attr_by_atom(anc, dom.common.disabled) {
                let first_legend = dom
                    .children(anc)
                    .find(|&c| dom.kind(c) == NodeKind::Element && dom.tag(c) == TagId::Legend);
                if first_legend != Some(child_of_fs) {
                    return true;
                }
            }
            child_of_fs = anc;
            cur = dom.parent(anc);
        }
    }
    false
}

fn is_enabled_element(dom: &DomArena, node: NodeId) -> bool {
    let can_disable = matches!(
        dom.tag(node),
        TagId::Button
            | TagId::Input
            | TagId::Select
            | TagId::Textarea
            | TagId::Option
            | TagId::Optgroup
            | TagId::Fieldset
    );
    can_disable && !is_disabled_element(dom, node)
}

#[inline]
fn an_plus_b_matches(index_1based: i32, a: i32, b: i32) -> bool {
    if a == 0 {
        return index_1based == b;
    }
    let diff = index_1based - b;
    if a > 0 {
        diff >= 0 && diff % a == 0
    } else {
        diff <= 0 && diff % a == 0
    }
}

fn matches_nth_child(dom: &DomArena, node: NodeId, a: i32, b: i32) -> bool {
    let Some(parent) = dom.parent(node) else {
        return an_plus_b_matches(1, a, b);
    };
    let mut idx = 0i32;
    for child in dom.children(parent) {
        if dom.kind(child) == NodeKind::Element {
            idx += 1;
            if child == node {
                return an_plus_b_matches(idx, a, b);
            }
        }
    }
    false
}

fn matches_nth_of_type(dom: &DomArena, node: NodeId, a: i32, b: i32) -> bool {
    let Some(parent) = dom.parent(node) else {
        return an_plus_b_matches(1, a, b);
    };
    let my_tag = dom.tag(node);
    let my_atom = dom.tag_atom(node);
    let mut idx = 0i32;
    for child in dom.children(parent) {
        if dom.kind(child) == NodeKind::Element
            && dom.tag(child) == my_tag
            && (my_tag != TagId::Unknown || dom.tag_atom(child) == my_atom)
        {
            idx += 1;
            if child == node {
                return an_plus_b_matches(idx, a, b);
            }
        }
    }
    false
}

fn matches_nth_last_child(dom: &DomArena, node: NodeId, a: i32, b: i32) -> bool {
    let Some(parent) = dom.parent(node) else {
        return an_plus_b_matches(1, a, b);
    };
    let mut total = 0i32;
    let mut pos = 0i32;
    for child in dom.children(parent) {
        if dom.kind(child) == NodeKind::Element {
            total += 1;
            if child == node {
                pos = total;
            }
        }
    }
    if pos == 0 {
        return false;
    }
    an_plus_b_matches(total - pos + 1, a, b)
}

fn matches_nth_last_of_type(dom: &DomArena, node: NodeId, a: i32, b: i32) -> bool {
    let Some(parent) = dom.parent(node) else {
        return an_plus_b_matches(1, a, b);
    };
    let my_tag = dom.tag(node);
    let my_atom = dom.tag_atom(node);
    let mut total = 0i32;
    let mut pos = 0i32;
    for child in dom.children(parent) {
        if dom.kind(child) == NodeKind::Element
            && dom.tag(child) == my_tag
            && (my_tag != TagId::Unknown || dom.tag_atom(child) == my_atom)
        {
            total += 1;
            if child == node {
                pos = total;
            }
        }
    }
    if pos == 0 {
        return false;
    }
    an_plus_b_matches(total - pos + 1, a, b)
}

fn is_last_element_child(dom: &DomArena, node: NodeId) -> bool {
    let Some(parent) = dom.parent(node) else {
        return true;
    };
    let mut seen = false;
    for child in dom.children(parent) {
        if child == node {
            seen = true;
            continue;
        }
        if seen && dom.kind(child) == NodeKind::Element {
            return false;
        }
    }
    true
}

fn is_empty_element(dom: &DomArena, node: NodeId) -> bool {
    for child in dom.children(node) {
        match dom.kind(child) {
            NodeKind::Element => return false,
            NodeKind::Text if !dom.text(child).is_empty() => return false,
            _ => {}
        }
    }
    true
}

fn matches_attr_op(val: &str, op: &AttrOp, ci: bool) -> bool {
    match op {
        AttrOp::Exists => true,
        AttrOp::Exact(expected) => {
            if ci {
                val.eq_ignore_ascii_case(expected)
            } else {
                val == expected
            }
        }
        AttrOp::Includes(expected) => {
            if expected.is_empty() || expected.bytes().any(|b| b.is_ascii_whitespace()) {
                return false;
            }
            val.split_ascii_whitespace().any(|tok| {
                if ci {
                    tok.eq_ignore_ascii_case(expected)
                } else {
                    tok == expected
                }
            })
        }
        AttrOp::DashMatch(expected) => {
            if ci {
                let nb = expected.as_bytes();
                val.eq_ignore_ascii_case(expected)
                    || (val.len() > nb.len()
                        && val.as_bytes()[nb.len()] == b'-'
                        && val.as_bytes()[..nb.len()].eq_ignore_ascii_case(nb))
            } else {
                val == expected
                    || (val.starts_with(expected.as_str())
                        && val.as_bytes().get(expected.len()) == Some(&b'-'))
            }
        }
        AttrOp::Prefix(expected) => {
            if expected.is_empty() {
                return false;
            }
            if ci {
                let nb = expected.as_bytes();
                val.len() >= nb.len() && val.as_bytes()[..nb.len()].eq_ignore_ascii_case(nb)
            } else {
                val.starts_with(expected.as_str())
            }
        }
        AttrOp::Suffix(expected) => {
            if expected.is_empty() {
                return false;
            }
            if ci {
                let nb = expected.as_bytes();
                val.len() >= nb.len()
                    && val.as_bytes()[val.len() - nb.len()..].eq_ignore_ascii_case(nb)
            } else {
                val.ends_with(expected.as_str())
            }
        }
        AttrOp::Substring(expected) => {
            if expected.is_empty() {
                return false;
            }
            if ci {
                let nb = expected.as_bytes();
                val.as_bytes()
                    .windows(nb.len())
                    .any(|w| w.eq_ignore_ascii_case(nb))
            } else {
                val.contains(expected.as_str())
            }
        }
    }
}

/// Applies HTML 4.01 presentational attributes (`bgcolor`, `width`, `height`, `align`,
/// `valign`, `cellpadding`, `cellspacing`, `border`, `color`) as zero-specificity hints.
fn apply_presentational_hints(dom: &DomArena, node: NodeId, scratch: &mut CascadeScratch) {
    let hint_key = CascadeKey {
        level: 1,
        specificity: Specificity::ZERO,
        source_order: 0,
    };
    let tag = dom.tag(node);

    // `bgcolor`
    if let Some(bg) = dom.attr_bgcolor(node)
        && let Some(color) = parse_legacy_html_color(bg)
    {
        scratch.insert(
            PropertyValue::BackgroundColor(ColorSpec::Color(color)),
            hint_key,
        );
    }

    // `bordercolor` on `<table>` maps to `border-color` (HTML rendering section, tables).
    if tag == TagId::Table
        && let Some(c) = dom.attr(node, "bordercolor")
        && let Some(color) = parse_legacy_html_color(c)
    {
        scratch.insert(PropertyValue::BorderColor(ColorSpec::Color(color)), hint_key);
    }

    // `color` on `<font>`
    if tag == TagId::Font
        && let Some(c) = dom.attr_color(node)
        && let Some(color) = parse_legacy_html_color(c)
    {
        scratch.insert(PropertyValue::Color(ColorSpec::Color(color)), hint_key);
    }

    // HTML 4.01 body `link` attribute on hyperlinks
    if tag == TagId::A && dom.attr_href(node).is_some() {
        let mut cur = dom.parent(node);
        while let Some(ancestor) = cur {
            if dom.tag(ancestor) == TagId::Body {
                if let Some(link_color_str) = dom.attr(ancestor, "link")
                    && let Some(color) = parse_legacy_html_color(link_color_str)
                {
                    scratch.insert(PropertyValue::Color(ColorSpec::Color(color)), hint_key);
                }
                break;
            }
            cur = dom.parent(ancestor);
        }
    }

    // HTML 4.01 body `text` attribute
    if tag == TagId::Body
        && let Some(text_color_str) = dom.attr(node, "text")
        && let Some(color) = parse_legacy_html_color(text_color_str)
    {
        scratch.insert(PropertyValue::Color(ColorSpec::Color(color)), hint_key);
    }

    // `width` & `height` on sizing-capable HTML elements (including `<svg>` with `viewBox` fallback)
    if matches!(
        tag,
        TagId::Table
            | TagId::Td
            | TagId::Th
            | TagId::Img
            | TagId::Svg
            | TagId::Hr
            | TagId::Iframe
            | TagId::Canvas
            | TagId::Input
            | TagId::Object
            | TagId::Embed
    ) {
        if let Some(w) = dom.attr_width(node)
            && let Some(len) = parse_html_dimension(w)
        {
            scratch.insert(PropertyValue::Width(len), hint_key);
        }
        if let Some(h) = dom.attr_height(node)
            && let Some(len) = parse_html_dimension(h)
        {
            scratch.insert(PropertyValue::Height(len), hint_key);
        }
    }

    // `align`
    if let Some(al) = dom.attr_align(node) {
        if tag == TagId::Table {
            if al.trim().eq_ignore_ascii_case("center") {
                scratch.insert(PropertyValue::MarginLeft(LengthSpec::Auto), hint_key);
                scratch.insert(PropertyValue::MarginRight(LengthSpec::Auto), hint_key);
            }
        } else if let Some(ta) = parse_text_align(al) {
            scratch.insert(PropertyValue::TextAlign(ta), hint_key);
        }
    }

    // `valign`
    if let Some(va) = dom.attr_valign(node)
        && let Some(parsed) = parse_vertical_align(va)
    {
        scratch.insert(PropertyValue::VerticalAlign(parsed), hint_key);
    }

    // Table-specific attributes: `cellspacing`, `border`
    if tag == TagId::Table {
        if let Some(cs) = dom.attr_cellspacing(node)
            && let Ok(px) = cs.trim().trim_end_matches("px").trim().parse::<f32>()
            && px >= 0.0
        {
            scratch.insert(PropertyValue::BorderSpacing(LengthSpec::Px(px)), hint_key);
        }
        if let Some(b) = dom.attr_border(node) {
            let bw = parse_table_border_attr(b);
            if bw > 0.0 {
                let len = LengthSpec::Px(bw);
                scratch.insert(PropertyValue::BorderTopWidth(len), hint_key);
                scratch.insert(PropertyValue::BorderRightWidth(len), hint_key);
                scratch.insert(PropertyValue::BorderBottomWidth(len), hint_key);
                scratch.insert(PropertyValue::BorderLeftWidth(len), hint_key);
                scratch.insert(PropertyValue::BorderTopStyle(BorderStyle::Solid), hint_key);
                scratch.insert(PropertyValue::BorderRightStyle(BorderStyle::Solid), hint_key);
                scratch.insert(
                    PropertyValue::BorderBottomStyle(BorderStyle::Solid),
                    hint_key,
                );
                scratch.insert(PropertyValue::BorderLeftStyle(BorderStyle::Solid), hint_key);
                scratch.insert(
                    PropertyValue::BorderColor(ColorSpec::Color(Color::GRAY)),
                    hint_key,
                );
            } else {
                scratch.insert(PropertyValue::BorderTopStyle(BorderStyle::None), hint_key);
                scratch.insert(PropertyValue::BorderRightStyle(BorderStyle::None), hint_key);
                scratch.insert(PropertyValue::BorderBottomStyle(BorderStyle::None), hint_key);
                scratch.insert(PropertyValue::BorderLeftStyle(BorderStyle::None), hint_key);
            }
        }
    }

    // Cell hints inherited from enclosing `<table>`: `cellpadding` and `border`
    if matches!(tag, TagId::Td | TagId::Th)
        && let Some(table_node) = find_enclosing_table(dom, node)
    {
        if let Some(cp) = dom.attr_cellpadding(table_node)
            && let Ok(px) = cp.trim().trim_end_matches("px").trim().parse::<f32>()
            && px >= 0.0
        {
            let len = LengthSpec::Px(px);
            scratch.insert(PropertyValue::PaddingTop(len), hint_key);
            scratch.insert(PropertyValue::PaddingRight(len), hint_key);
            scratch.insert(PropertyValue::PaddingBottom(len), hint_key);
            scratch.insert(PropertyValue::PaddingLeft(len), hint_key);
        }
        if let Some(b) = dom.attr_border(table_node)
            && parse_table_border_attr(b) > 0.0
        {
            let len = LengthSpec::Px(1.0);
            scratch.insert(PropertyValue::BorderTopWidth(len), hint_key);
            scratch.insert(PropertyValue::BorderRightWidth(len), hint_key);
            scratch.insert(PropertyValue::BorderBottomWidth(len), hint_key);
            scratch.insert(PropertyValue::BorderLeftWidth(len), hint_key);
            scratch.insert(PropertyValue::BorderTopStyle(BorderStyle::Solid), hint_key);
            scratch.insert(PropertyValue::BorderRightStyle(BorderStyle::Solid), hint_key);
            scratch.insert(
                PropertyValue::BorderBottomStyle(BorderStyle::Solid),
                hint_key,
            );
            scratch.insert(PropertyValue::BorderLeftStyle(BorderStyle::Solid), hint_key);
            scratch.insert(
                PropertyValue::BorderColor(ColorSpec::Color(Color::GRAY)),
                hint_key,
            );
        }
    }
}

fn find_enclosing_table(dom: &DomArena, cell: NodeId) -> Option<NodeId> {
    let mut cur = dom.parent(cell);
    let mut depth = 0;
    while let Some(anc) = cur {
        let t = dom.tag(anc);
        if t == TagId::Table {
            return Some(anc);
        }
        if !matches!(
            t,
            TagId::Tr | TagId::Tbody | TagId::Thead | TagId::Tfoot
        ) || depth > 4
        {
            return None;
        }
        cur = dom.parent(anc);
        depth += 1;
    }
    None
}

fn parse_html_dimension(s: &str) -> Option<LengthSpec> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(pct) = t.strip_suffix('%') {
        let v: f32 = pct.trim().parse().ok()?;
        if v >= 0.0 && v.is_finite() {
            return Some(LengthSpec::Percent(v));
        }
        return None;
    }
    let num_str = t.strip_suffix("px").unwrap_or(t).trim();
    let v: f32 = num_str.parse().ok()?;
    if v >= 0.0 && v.is_finite() {
        Some(LengthSpec::Px(v))
    } else {
        None
    }
}

fn parse_table_border_attr(s: &str) -> f32 {
    let t = s.trim();
    if t.is_empty() {
        return 1.0;
    }
    t.trim_end_matches("px")
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0)
}

struct ResolvedNodeStyle {
    inherited: InheritedStyle,
    box_style: BoxStyle,
    flex: Option<FlexStyle>,
    grid: Option<GridStyle>,
    inset: Option<InsetStyle>,
    transform: Option<Transform2D>,
    z_index: Option<i32>,
    background: Option<BackgroundStyle>,
    box_alignment: Option<BoxAlignmentStyle>,
    text_wrap: Option<TextWrapStyle>,
    outline: Option<OutlineStyleData>,
    cursor: Option<&'static str>,
    color_scheme: Option<&'static str>,
}

/// Converts winning cascaded property slots into `ResolvedNodeStyle`.
fn resolve_node_style(
    slots: &[Option<WinningProp>; NUM_PROPERTIES],
    parent: InheritedStyle,
    parent_tw: TextWrapStyle,
    parent_cursor: &'static str,
    parent_color_scheme: &'static str,
    parent_ba: Option<BoxAlignmentStyle>,
    root_font_size: f32,
    vp: Viewport,
) -> ResolvedNodeStyle {
    let mut inh = parent;
    let mut bx = BoxStyle::default();
    let mut flex: Option<FlexStyle> = None;
    let mut grid: Option<GridStyle> = None;
    let mut inset: Option<InsetStyle> = None;
    let mut transform: Option<Transform2D> = None;
    let mut z_index: Option<i32> = None;
    let mut background: Option<BackgroundStyle> = None;
    let mut box_alignment: Option<BoxAlignmentStyle> = None;
    let mut tw = TextWrapStyle {
        overflow_wrap: parent_tw.overflow_wrap,
        word_break: parent_tw.word_break,
        text_overflow: TextOverflow::Clip,
    };
    let mut outline: Option<OutlineStyleData> = None;
    let mut outline_color_set = false;
    let mut cursor = parent_cursor;
    let mut color_scheme = parent_color_scheme;
    let mut grid_col_start = GridLineSpec::Auto;
    let mut grid_col_end = GridLineSpec::Auto;
    let mut grid_row_start = GridLineSpec::Auto;
    let mut grid_row_end = GridLineSpec::Auto;
    let mut row_gap_px: Option<f32> = None;
    let mut col_gap_px: Option<f32> = None;

    // 1. Resolve `font-size` first so `em` units on this element use its own computed font-size.
    let mut font_size_changed = false;
    if let Some(w) = &slots[PropertyValue::FontSize(FontSizeSpec::Inherit).prop_id()]
        && let PropertyValue::FontSize(spec) = w.value
    {
        let resolved = match spec {
            FontSizeSpec::Inherit => parent.font_size,
            FontSizeSpec::Smaller => (parent.font_size / 1.2).max(8.0),
            FontSizeSpec::Larger => parent.font_size * 1.2,
            FontSizeSpec::Length(l) => {
                let px = l
                    .to_px(parent.font_size, root_font_size, vp, parent.font_size)
                    .unwrap_or(parent.font_size);
                if px <= 0.01 {
                    0.0
                } else {
                    px.clamp(6.0, 200.0)
                }
            }
        };
        if (resolved - parent.font_size).abs() > 0.01 {
            font_size_changed = true;
        }
        inh.font_size = resolved;
    }

    let em = inh.font_size;

    // 2. Resolve `line-height`
    if let Some(w) = &slots[PropertyValue::LineHeight(LineHeightSpec::Normal).prop_id()]
        && let PropertyValue::LineHeight(spec) = w.value
    {
        inh.line_height = match spec {
            LineHeightSpec::Normal => em * 1.2,
            LineHeightSpec::Inherit => parent.line_height,
            LineHeightSpec::Number(n) => (n * em).max(0.0),
            LineHeightSpec::Length(l) => l
                .to_px(em, root_font_size, vp, em)
                .unwrap_or(em * 1.2)
                .max(0.0),
        };
    } else if font_size_changed {
        let ratio = if parent.font_size > 0.0 {
            (parent.line_height / parent.font_size).clamp(0.0, 4.0)
        } else {
            1.2
        };
        inh.line_height = em * ratio;
    }

    // 3. Resolve `color` (needed before `border-color` / `currentcolor`)
    if let Some(w) = &slots[PropertyValue::Color(ColorSpec::Inherit).prop_id()]
        && let PropertyValue::Color(spec) = w.value
    {
        inh.color = match spec {
            ColorSpec::Color(c) => c,
            ColorSpec::CurrentColor | ColorSpec::Inherit => parent.color,
        };
    }

    // Default `border_color` is `currentcolor` (this element's computed `color`).
    bx.border_color = inh.color;

    let mut has_mask_image = false;

    // 4. Resolve all remaining properties
    for slot in slots.iter().flatten() {
        match &slot.value {
            &PropertyValue::Display(d) => bx.display = d,
            &PropertyValue::Width(l) => bx.width = l.to_compact(em, root_font_size, vp),
            &PropertyValue::MinWidth(l) => bx.min_width = l.to_compact(em, root_font_size, vp),
            &PropertyValue::MaxWidth(l) => bx.max_width = l.to_compact(em, root_font_size, vp),
            &PropertyValue::Height(l) => bx.height = l.to_compact(em, root_font_size, vp),
            &PropertyValue::MinHeight(l) => bx.min_height = l.to_compact(em, root_font_size, vp),
            &PropertyValue::MaxHeight(l) => bx.max_height = l.to_compact(em, root_font_size, vp),
            &PropertyValue::MarginTop(l) => {
                bx.margin[BoxStyle::TOP] = l.to_compact(em, root_font_size, vp)
            }
            &PropertyValue::MarginRight(l) => {
                bx.margin[BoxStyle::RIGHT] = l.to_compact(em, root_font_size, vp)
            }
            &PropertyValue::MarginBottom(l) => {
                bx.margin[BoxStyle::BOTTOM] = l.to_compact(em, root_font_size, vp)
            }
            &PropertyValue::MarginLeft(l) => {
                bx.margin[BoxStyle::LEFT] = l.to_compact(em, root_font_size, vp)
            }
            &PropertyValue::PaddingTop(l) => {
                bx.padding[BoxStyle::TOP] = non_neg_compact(l.to_compact(em, root_font_size, vp))
            }
            &PropertyValue::PaddingRight(l) => {
                bx.padding[BoxStyle::RIGHT] = non_neg_compact(l.to_compact(em, root_font_size, vp))
            }
            &PropertyValue::PaddingBottom(l) => {
                bx.padding[BoxStyle::BOTTOM] = non_neg_compact(l.to_compact(em, root_font_size, vp))
            }
            &PropertyValue::PaddingLeft(l) => {
                bx.padding[BoxStyle::LEFT] = non_neg_compact(l.to_compact(em, root_font_size, vp))
            }
            &PropertyValue::BorderTopWidth(l) => {
                bx.border_width_qpx[BoxStyle::TOP] = to_qpx(l, em, root_font_size, vp)
            }
            &PropertyValue::BorderRightWidth(l) => {
                bx.border_width_qpx[BoxStyle::RIGHT] = to_qpx(l, em, root_font_size, vp)
            }
            &PropertyValue::BorderBottomWidth(l) => {
                bx.border_width_qpx[BoxStyle::BOTTOM] = to_qpx(l, em, root_font_size, vp)
            }
            &PropertyValue::BorderLeftWidth(l) => {
                bx.border_width_qpx[BoxStyle::LEFT] = to_qpx(l, em, root_font_size, vp)
            }
            &PropertyValue::BorderTopStyle(s) => bx.border_style[BoxStyle::TOP] = s,
            &PropertyValue::BorderRightStyle(s) => bx.border_style[BoxStyle::RIGHT] = s,
            &PropertyValue::BorderBottomStyle(s) => bx.border_style[BoxStyle::BOTTOM] = s,
            &PropertyValue::BorderLeftStyle(s) => bx.border_style[BoxStyle::LEFT] = s,
            &PropertyValue::BorderColor(c) => {
                bx.border_color = match c {
                    ColorSpec::Color(col) => col,
                    ColorSpec::CurrentColor | ColorSpec::Inherit => inh.color,
                };
            }
            PropertyValue::BorderRadius(corners) => {
                for (i, l) in corners.iter().enumerate() {
                    if let Some(px) = l.to_px(em, root_font_size, vp, 0.0) {
                        bx.border_radius[i] = px.clamp(0.0, 255.0).round() as u8;
                    }
                }
            }
            &PropertyValue::BackgroundColor(c) => {
                bx.background_color = match c {
                    ColorSpec::Color(col) => col,
                    ColorSpec::CurrentColor => inh.color,
                    ColorSpec::Inherit => Color::TRANSPARENT,
                };
            }
            &PropertyValue::FontWeight(fw) => {
                inh.font_weight = match fw {
                    FontWeightSpec::Value(v) => v,
                    FontWeightSpec::Bolder => (parent.font_weight + 300).min(900),
                    FontWeightSpec::Lighter => parent.font_weight.saturating_sub(300).max(100),
                    FontWeightSpec::Inherit => parent.font_weight,
                };
            }
            &PropertyValue::FontStyle(fs) => inh.font_style = fs,
            &PropertyValue::FontFamily(ff) => inh.font_family = ff,
            &PropertyValue::TextAlign(ta) => inh.text_align = ta,
            &PropertyValue::TextDecoration(td) => inh.text_decoration = td,
            &PropertyValue::WhiteSpace(ws) => inh.white_space = ws,
            &PropertyValue::TextTransform(tt) => inh.text_transform = tt,
            &PropertyValue::TextIndent(l) => {
                // em/rem/vw resolve now; percentages stay relative to the containing block width.
                inh.text_indent = l.to_compact(em, root_font_size, vp);
            }
            &PropertyValue::BackgroundOrigin(o) => {
                background.get_or_insert_with(BackgroundStyle::default).origin = o;
            }
            &PropertyValue::BackgroundClipText(t) => {
                if t {
                    background.get_or_insert_with(BackgroundStyle::default).clip_text = true;
                } else if let Some(bg) = background.as_mut() {
                    bg.clip_text = false;
                }
            }
            &PropertyValue::LetterSpacing(l) => {
                inh.letter_spacing = l
                    .and_then(|l| l.to_px(em, root_font_size, vp, 0.0))
                    .unwrap_or(0.0);
            }
            &PropertyValue::VerticalAlign(va) => bx.vertical_align = va,
            &PropertyValue::ListStyleType(ls) => inh.list_style_type = ls,
            &PropertyValue::BorderCollapse(bc) => inh.border_collapse = bc,
            &PropertyValue::BorderSpacing(l) => {
                inh.border_spacing_qpx = to_qpx(l, em, root_font_size, vp);
            }
            &PropertyValue::Overflow(ov) => {
                bx.overflow = ov;
                bx.set_overflow_x(ov);
                bx.set_overflow_y(ov);
            }
            &PropertyValue::OverflowX(ov) => bx.set_overflow_x(ov),
            &PropertyValue::OverflowY(ov) => bx.set_overflow_y(ov),
            PropertyValue::Quotes(_)
            | PropertyValue::TextUnderlineOffset(_)
            => {}
            &PropertyValue::BackdropFilter(ref bf) => {
                if *bf != crate::style::BackdropFilter::default() {
                    bx.set_stack_flag(BoxStyle::STACK_BLEND, true);
                }
            }
            &PropertyValue::FilterSc(on) => bx.set_stack_flag(BoxStyle::STACK_FILTER, on),
            &PropertyValue::FlowRoot(on) => bx.set_table_flag(BoxStyle::DISPLAY_FLOW_ROOT, on),
            &PropertyValue::TableCaption(on) => bx.set_table_flag(BoxStyle::TABLE_CAPTION, on),
            &PropertyValue::CaptionSideBottom(on) => {
                bx.set_table_flag(BoxStyle::TABLE_CAPTION_BOTTOM, on)
            }
            &PropertyValue::Preserve3dSc(on) => bx.set_stack_flag(BoxStyle::STACK_PRESERVE_3D, on),
            &PropertyValue::AnimationSc(on) => bx.set_stack_flag(BoxStyle::STACK_ANIMATION, on),
            &PropertyValue::WillChangeSc(on) => bx.set_stack_flag(BoxStyle::STACK_WILL_CHANGE, on),
            &PropertyValue::Isolation(iso) => {
                if iso == crate::style::Isolation::Isolate {
                    bx.set_stack_flag(BoxStyle::STACK_BLEND, true);
                }
            }
            &PropertyValue::MixBlendMode(m) => {
                if m != crate::style::MixBlendMode::Normal {
                    bx.set_stack_flag(BoxStyle::STACK_BLEND, true);
                }
            }
            &PropertyValue::PerspectiveSc(on) => bx.set_stack_flag(BoxStyle::STACK_PERSPECTIVE, on),
            &PropertyValue::ContainSc(on) => bx.set_stack_flag(BoxStyle::STACK_CONTAIN, on),
            &PropertyValue::MultiCol(on) => bx.set_stack_flag(BoxStyle::MULTICOL, on),
            &PropertyValue::TableLayoutFixed(on) => {
                bx.set_table_flag(BoxStyle::TABLE_LAYOUT_FIXED, on)
            }
            &PropertyValue::ClipPathSc(on) => bx.set_stack_flag(BoxStyle::STACK_CLIP_PATH, on),
            &PropertyValue::Visibility(vis) => inh.visibility = vis,
            &PropertyValue::Float(fl) => bx.float = fl,
            &PropertyValue::Clear(cl) => bx.set_clear(cl),
            &PropertyValue::BoxSizing(bs) => bx.box_sizing = bs,
            &PropertyValue::Position(pos) => bx.position = pos,
            &PropertyValue::Opacity(op) => bx.opacity = op,
            &PropertyValue::FlexDirection(d) => {
                flex.get_or_insert_with(FlexStyle::default).direction = d;
            }
            &PropertyValue::FlexWrap(w) => {
                flex.get_or_insert_with(FlexStyle::default).wrap = w;
            }
            &PropertyValue::JustifyContent(jc) => {
                flex.get_or_insert_with(FlexStyle::default).justify_content = jc;
            }
            &PropertyValue::AlignItems(ai) => {
                flex.get_or_insert_with(FlexStyle::default).align_items = ai;
            }
            &PropertyValue::FlexGrow(g) => {
                flex.get_or_insert_with(FlexStyle::default).flex_grow = g;
            }
            &PropertyValue::FlexShrink(s) => {
                flex.get_or_insert_with(FlexStyle::default).flex_shrink = s;
            }
            &PropertyValue::FlexBasis(l) => {
                flex.get_or_insert_with(FlexStyle::default).flex_basis =
                    l.to_compact(em, root_font_size, vp);
            }
            &PropertyValue::RowGap(l) => {
                flex.get_or_insert_with(FlexStyle::default).row_gap =
                    non_neg_compact(l.to_compact(em, root_font_size, vp));
                row_gap_px = l.to_px(em, root_font_size, vp, 0.0).map(|v| v.max(0.0));
            }
            &PropertyValue::ColumnGap(l) => {
                flex.get_or_insert_with(FlexStyle::default).column_gap =
                    non_neg_compact(l.to_compact(em, root_font_size, vp));
                col_gap_px = l.to_px(em, root_font_size, vp, 0.0).map(|v| v.max(0.0));
            }
            &PropertyValue::Top(l) => {
                inset.get_or_insert_with(InsetStyle::default).offsets[BoxStyle::TOP] =
                    l.to_compact(em, root_font_size, vp);
            }
            &PropertyValue::Right(l) => {
                inset.get_or_insert_with(InsetStyle::default).offsets[BoxStyle::RIGHT] =
                    l.to_compact(em, root_font_size, vp);
            }
            &PropertyValue::Bottom(l) => {
                inset.get_or_insert_with(InsetStyle::default).offsets[BoxStyle::BOTTOM] =
                    l.to_compact(em, root_font_size, vp);
            }
            &PropertyValue::Left(l) => {
                inset.get_or_insert_with(InsetStyle::default).offsets[BoxStyle::LEFT] =
                    l.to_compact(em, root_font_size, vp);
            }
            &PropertyValue::ClipSrOnly(clipped) => {
                bx.set_clipped_sr_only(clipped);
            }
            &PropertyValue::HasMaskImage(masked) => {
                has_mask_image = masked;
            }
            &PropertyValue::Transform(spec) => {
                match spec {
                    TransformSpec::None => {
                        transform = None;
                        bx.set_has_transform(false);
                    }
                    TransformSpec::Translate(x, y) => {
                        transform = Some(Transform2D {
                            translate_x: x.to_compact(em, root_font_size, vp),
                            translate_y: y.to_compact(em, root_font_size, vp),
                        });
                        bx.set_has_transform(true);
                    }
                    TransformSpec::Other => {
                        transform = None;
                        bx.set_has_transform(true);
                    }
                }
            }
            PropertyValue::GridTemplateColumns(specs, names) => {
                let g = grid.get_or_insert_with(GridStyle::default);
                g.template_columns = specs
                    .iter()
                    .map(|&s| resolve_grid_track(s, em, root_font_size, vp))
                    .collect();
                g.col_line_names = names.to_vec();
            }
            PropertyValue::GridTemplateRows(specs, names) => {
                let g = grid.get_or_insert_with(GridStyle::default);
                g.template_rows = specs
                    .iter()
                    .map(|&s| resolve_grid_track(s, em, root_font_size, vp))
                    .collect();
                g.row_line_names = names.to_vec();
            }
            PropertyValue::GridTemplateAreas(areas) => {
                grid.get_or_insert_with(GridStyle::default).template_areas = areas.to_vec();
            }
            PropertyValue::GridArea(area) => {
                grid.get_or_insert_with(GridStyle::default).area =
                    area.as_ref().map(|a| a.to_string());
            }
            PropertyValue::GridColumnStart(spec) => grid_col_start = spec.clone(),
            PropertyValue::GridColumnEnd(spec) => grid_col_end = spec.clone(),
            PropertyValue::GridRowStart(spec) => grid_row_start = spec.clone(),
            PropertyValue::GridRowEnd(spec) => grid_row_end = spec.clone(),
            &PropertyValue::ZIndex(z) => z_index = z,
            PropertyValue::BackgroundImage(spec) => {
                let bg = background.get_or_insert_with(BackgroundStyle::default);
                bg.image = match spec {
                    BackgroundImageSpec::None => BackgroundImage::None,
                    BackgroundImageSpec::Url(u) => BackgroundImage::Url(u.clone()),
                    BackgroundImageSpec::LinearGradient {
                        angle_deg,
                        repeating,
                        stops,
                    } => BackgroundImage::LinearGradient(LinearGradient {
                        angle_deg: *angle_deg,
                        repeating: *repeating,
                        stops: stops
                            .iter()
                            .map(|(cs, l)| {
                                let color = match cs {
                                    ColorSpec::Color(col) => *col,
                                    ColorSpec::CurrentColor | ColorSpec::Inherit => inh.color,
                                };
                                GradientStop {
                                    color,
                                    position: l.map(|ls| ls.to_compact(em, root_font_size, vp)),
                                }
                            })
                            .collect(),
                    }),
                    BackgroundImageSpec::RadialGradient {
                        cx,
                        cy,
                        is_circle,
                        repeating,
                        stops,
                    } => BackgroundImage::RadialGradient(RadialGradient {
                        cx: cx.to_compact(em, root_font_size, vp),
                        cy: cy.to_compact(em, root_font_size, vp),
                        is_circle: *is_circle,
                        repeating: *repeating,
                        stops: stops
                            .iter()
                            .map(|(cs, l)| {
                                let color = match cs {
                                    ColorSpec::Color(col) => *col,
                                    ColorSpec::CurrentColor | ColorSpec::Inherit => inh.color,
                                };
                                GradientStop {
                                    color,
                                    position: l.map(|ls| ls.to_compact(em, root_font_size, vp)),
                                }
                            })
                            .collect(),
                    }),
                };
            }
            &PropertyValue::BackgroundSize(sz) => {
                let bg = background.get_or_insert_with(BackgroundStyle::default);
                bg.size = match sz {
                    BackgroundSizeSpec::Auto => BackgroundSize::Auto,
                    BackgroundSizeSpec::Cover => BackgroundSize::Cover,
                    BackgroundSizeSpec::Contain => BackgroundSize::Contain,
                    BackgroundSizeSpec::Explicit(w, h) => BackgroundSize::Explicit(
                        w.to_compact(em, root_font_size, vp),
                        h.to_compact(em, root_font_size, vp),
                    ),
                };
            }
            &PropertyValue::BackgroundPosition(pos) => {
                let bg = background.get_or_insert_with(BackgroundStyle::default);
                bg.position = BackgroundPosition {
                    x: pos.x.to_compact(em, root_font_size, vp),
                    y: pos.y.to_compact(em, root_font_size, vp),
                };
            }
            &PropertyValue::BackgroundRepeat(rep) => {
                background.get_or_insert_with(BackgroundStyle::default).repeat = rep;
            }
            &PropertyValue::AlignSelf(v) => {
                box_alignment
                    .get_or_insert_with(BoxAlignmentStyle::default)
                    .align_self = v;
            }
            &PropertyValue::AlignSelfInherit => {
                box_alignment
                    .get_or_insert_with(BoxAlignmentStyle::default)
                    .align_self = parent_ba.map_or(AlignSelf::Auto, |p| p.align_self);
            }
            &PropertyValue::JustifySelf(v) => {
                box_alignment
                    .get_or_insert_with(BoxAlignmentStyle::default)
                    .justify_self = v;
            }
            &PropertyValue::JustifySelfInherit => {
                box_alignment
                    .get_or_insert_with(BoxAlignmentStyle::default)
                    .justify_self = parent_ba.map_or(AlignSelf::Auto, |p| p.justify_self);
            }
            &PropertyValue::JustifyItems(v) => {
                box_alignment
                    .get_or_insert_with(BoxAlignmentStyle::default)
                    .justify_items = v;
            }
            &PropertyValue::AlignContent(v) => {
                box_alignment
                    .get_or_insert_with(BoxAlignmentStyle::default)
                    .align_content = v;
            }
            &PropertyValue::OverflowWrap(spec) => {
                tw.overflow_wrap = match spec {
                    OverflowWrapSpec::Value(v) => v,
                    OverflowWrapSpec::Inherit | OverflowWrapSpec::Unset => parent_tw.overflow_wrap,
                    OverflowWrapSpec::Initial => OverflowWrap::Normal,
                };
            }
            &PropertyValue::WordBreak(spec) => {
                tw.word_break = match spec {
                    WordBreakSpec::Value(v) => v,
                    WordBreakSpec::Inherit | WordBreakSpec::Unset => parent_tw.word_break,
                    WordBreakSpec::Initial => WordBreak::Normal,
                };
                // css-text-3 §5.2: the deprecated `word-break: break-word` is defined as
                // `word-break: normal` plus `overflow-wrap: anywhere`.
                if matches!(spec, WordBreakSpec::Value(WordBreak::BreakWord)) {
                    tw.overflow_wrap = OverflowWrap::Anywhere;
                }
            }
            &PropertyValue::TextOverflow(spec) => {
                tw.text_overflow = match spec {
                    TextOverflowSpec::Value(v) => v,
                    TextOverflowSpec::Inherit => parent_tw.text_overflow,
                    TextOverflowSpec::Initial | TextOverflowSpec::Unset => TextOverflow::Clip,
                };
            }
            &PropertyValue::OutlineWidth(l) => {
                let px = l.to_px(em, root_font_size, vp, 0.0).unwrap_or(3.0).max(0.0);
                outline.get_or_insert_with(OutlineStyleData::default).width = px;
            }
            &PropertyValue::OutlineStyle(s) => {
                outline.get_or_insert_with(OutlineStyleData::default).style = s;
            }
            &PropertyValue::OutlineColor(c) => {
                outline_color_set = true;
                outline.get_or_insert_with(OutlineStyleData::default).color = match c {
                    ColorSpec::Color(col) => col,
                    ColorSpec::CurrentColor | ColorSpec::Inherit => inh.color,
                };
            }
            &PropertyValue::OutlineOffset(l) => {
                let px = l.to_px(em, root_font_size, vp, 0.0).unwrap_or(0.0);
                outline.get_or_insert_with(OutlineStyleData::default).offset = px;
            }
            &PropertyValue::Cursor(spec) => {
                cursor = match spec {
                    CursorSpec::Value(s) => s,
                    CursorSpec::Inherit | CursorSpec::Unset => parent_cursor,
                    CursorSpec::Initial => "auto",
                };
            }
            &PropertyValue::ColorScheme(spec) => {
                color_scheme = match spec {
                    ColorSchemeSpec::Value(s) => s,
                    ColorSchemeSpec::Inherit | ColorSchemeSpec::Unset => parent_color_scheme,
                    ColorSchemeSpec::Initial => "normal",
                };
            }
            // Already handled above (or resolved separately for pseudo-elements)
            PropertyValue::FontSize(_)
            | PropertyValue::LineHeight(_)
            | PropertyValue::Color(_)
            | PropertyValue::Content(_) => {}
        }
    }

    // Resolve grid item placement lines (`grid-column` / `grid-row`)
    let (cs, ce) = resolve_grid_line_pair(&grid_col_start, &grid_col_end);
    let (rs, re) = resolve_grid_line_pair(&grid_row_start, &grid_row_end);
    let has_line_spec = grid_col_start != GridLineSpec::Auto
        || grid_col_end != GridLineSpec::Auto
        || grid_row_start != GridLineSpec::Auto
        || grid_row_end != GridLineSpec::Auto;
    if cs.is_some() || ce.is_some() || rs.is_some() || re.is_some() || has_line_spec {
        let g = grid.get_or_insert_with(GridStyle::default);
        g.column_start = cs;
        g.column_end = ce;
        g.row_start = rs;
        g.row_end = re;
        g.column_start_spec = grid_col_start;
        g.column_end_spec = grid_col_end;
        g.row_start_spec = grid_row_start;
        g.row_end_spec = grid_row_end;
    }

    // CSS 2.1 §9.7: floated and absolutely positioned boxes compute to a block-level display.
    // Out-of-flow `inline` / `inline-block` boxes keep their inline display here because layout
    // uses it to find their static position inside the line; only table-internal displays,
    // which have no such role, are blockified for them.
    {
        use crate::style::{Display, Float, Position};
        let floated = bx.float != Float::None;
        let abs = matches!(bx.position, Position::Absolute | Position::Fixed);
        bx.display = match bx.display {
            Display::TableRow
            | Display::TableCell
            | Display::TableRowGroup
            | Display::TableHeaderGroup
            | Display::TableFooterGroup
                if floated || abs =>
            {
                Display::Block
            }
            Display::Inline | Display::InlineBlock if floated => Display::Block,
            Display::InlineFlex if floated => Display::Flex,
            Display::InlineGrid if floated => Display::Grid,
            other => other,
        };
        // `clear` applies only to block-level elements (CSS 2.1 §9.5.2).
        if matches!(
            bx.display,
            Display::TableRow
                | Display::TableCell
                | Display::TableRowGroup
                | Display::TableHeaderGroup
                | Display::TableFooterGroup
        ) {
            bx.set_clear(crate::style::Clear::None);
        }
    }

    // Populate grid gaps when this node is a grid container or already has grid properties.
    if (bx.is_grid_container() || grid.is_some()) && (row_gap_px.is_some() || col_gap_px.is_some())
    {
        let g = grid.get_or_insert_with(GridStyle::default);
        if let Some(rg) = row_gap_px {
            g.row_gap = rg;
        }
        if let Some(cg) = col_gap_px {
            g.column_gap = cg;
        }
    }

    // Without SVG mask compositing, elements using `mask-image: url(...)` + `background-color`
    // (such as Wikipedia Vector 2022 `.vector-icon`) would paint solid opaque rectangles.
    if has_mask_image {
        bx.set_stack_flag(BoxStyle::STACK_MASK, true);
        bx.background_color = Color::TRANSPARENT;
    }

    if let Some(ref mut o) = outline
        && !outline_color_set
    {
        o.color = inh.color;
    }

    let flex = flex.filter(|f| *f != FlexStyle::default());
    let grid = grid.filter(|g| !g.is_default());
    let inset = inset.filter(|i| !i.is_all_auto());
    let transform = transform.filter(|t| !t.is_identity());
    let background = background.filter(|b| b.image != BackgroundImage::None);
    let box_alignment = box_alignment.filter(|a| *a != BoxAlignmentStyle::default());
    let text_wrap = Some(tw).filter(|t| *t != TextWrapStyle::default());
    let outline = outline.filter(|o| *o != OutlineStyleData::default());
    let cursor = (cursor != "auto").then_some(cursor);
    let color_scheme = (color_scheme != "normal").then_some(color_scheme);
    ResolvedNodeStyle {
        inherited: inh,
        box_style: bx,
        flex,
        grid,
        inset,
        transform,
        z_index,
        background,
        box_alignment,
        text_wrap,
        outline,
        cursor,
        color_scheme,
    }
}

fn resolve_grid_track(spec: GridTrackSpec, em: f32, rem: f32, vp: Viewport) -> GridTrack {
    match spec {
        GridTrackSpec::Auto => GridTrack::Auto,
        GridTrackSpec::MinContent => GridTrack::MinContent,
        GridTrackSpec::MaxContent => GridTrack::MaxContent,
        GridTrackSpec::Fr(f) => GridTrack::Fr(f),
        GridTrackSpec::Length(LengthSpec::Percent(p)) => GridTrack::Percent(p),
        GridTrackSpec::Length(LengthSpec::Auto) => GridTrack::Auto,
        GridTrackSpec::Length(l) => GridTrack::Px(l.to_px(em, rem, vp, 0.0).unwrap_or(0.0).max(0.0)),
        GridTrackSpec::MinMax(min_b, max_b) => {
            let min_px = match min_b {
                GridMinMaxBound::Length(l) => l.to_px(em, rem, vp, 0.0).map(|v| v.max(0.0)),
                GridMinMaxBound::Auto | GridMinMaxBound::MinContent => Some(0.0),
                GridMinMaxBound::MaxContent | GridMinMaxBound::Fr(_) => None,
            };
            match max_b {
                GridMinMaxBound::Fr(f) => {
                    if min_px.is_none_or(|m| m <= 0.0) {
                        GridTrack::Fr(f)
                    } else {
                        GridTrack::MinMax(min_px.unwrap_or(0.0), f32::INFINITY)
                    }
                }
                GridMinMaxBound::Length(l) => {
                    let lo = min_px.unwrap_or(0.0);
                    let hi = l.to_px(em, rem, vp, 0.0).unwrap_or(lo).max(lo);
                    GridTrack::MinMax(lo, hi)
                }
                GridMinMaxBound::Auto | GridMinMaxBound::MaxContent | GridMinMaxBound::MinContent => {
                    GridTrack::MinMax(min_px.unwrap_or(0.0), f32::INFINITY)
                }
            }
        }
    }
}

fn resolve_grid_line_pair(start: &GridLineSpec, end: &GridLineSpec) -> (Option<i16>, Option<i16>) {
    match (start, end) {
        (&GridLineSpec::Line(s), &GridLineSpec::Line(e)) => (Some(s), Some(e)),
        (&GridLineSpec::Line(s), &GridLineSpec::Span(n)) => {
            (Some(s), Some(s.saturating_add(n as i16)))
        }
        (&GridLineSpec::Line(s), GridLineSpec::Auto) => (Some(s), None),
        (&GridLineSpec::Span(n), &GridLineSpec::Line(e)) => {
            (Some(e.saturating_sub(n as i16)), Some(e))
        }
        (&GridLineSpec::Span(n), GridLineSpec::Auto) => (None, Some(n as i16)),
        (GridLineSpec::Auto, &GridLineSpec::Line(e)) => (None, Some(e)),
        (GridLineSpec::Auto, &GridLineSpec::Span(n)) => (None, Some(n as i16)),
        (&GridLineSpec::Span(n), &GridLineSpec::Span(_)) => (None, Some(n as i16)),
        _ => (None, None),
    }
}

#[inline]
fn to_qpx(l: LengthSpec, em: f32, rem: f32, vp: Viewport) -> u16 {
    let px = l.to_px(em, rem, vp, 0.0).unwrap_or(0.0);
    (px.max(0.0) * 4.0).round().min(u16::MAX as f32) as u16
}

#[inline]
fn non_neg_compact(c: CompactLength) -> CompactLength {
    if let Some(px) = c.to_px_raw()
        && px < 0.0
    {
        return CompactLength::ZERO;
    }
    if let Some(pct) = c.to_percent_raw()
        && pct < 0.0
    {
        return CompactLength::ZERO;
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::Display;

    #[test]
    fn wave1_pseudo_classes_root_not_checked_disabled_empty() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);

        let empty_div = dom.push_element(body, "div", &[("class", "box")]);
        let comment_only_div = dom.push_element(body, "div", &[("class", "box")]);
        dom.push_comment(comment_only_div, "ignored");
        let non_empty_div = dom.push_element(body, "div", &[("class", "box keep")]);
        dom.push_text(non_empty_div, "hi");

        let cb_checked = dom.push_element(
            body,
            "input",
            &[("type", "checkbox"), ("checked", "")],
        );
        let cb_unchecked = dom.push_element(body, "input", &[("type", "checkbox")]);
        let text_checked = dom.push_element(body, "input", &[("type", "text"), ("checked", "")]);
        let select = dom.push_element(body, "select", &[]);
        let opt_selected = dom.push_element(select, "option", &[("selected", "")]);
        let opt_unselected = dom.push_element(select, "option", &[]);

        let btn_disabled = dom.push_element(body, "button", &[("disabled", "")]);
        let btn_enabled = dom.push_element(body, "button", &[]);
        let fs_disabled = dom.push_element(body, "fieldset", &[("disabled", "")]);
        let fs_input = dom.push_element(fs_disabled, "input", &[("type", "text")]);
        dom.finalize_tree();

        let css = r#"
            :root { font-size: 20px; }
            div.box:empty { background-color: #112233; }
            div.box:not(.keep) { margin-top: 12px; }
            div.box:not(.nonexistent) { margin-bottom: 6px; }
            input:checked, option:checked { background-color: #00aa00; }
            :disabled { opacity: 0.5; }
        "#;

        let table = compute_styles_from_css(
            &dom,
            &[css],
            Viewport::default(),
            InteractionState::default(),
        );

        // :root
        assert_eq!(table.inherited(html).font_size, 20.0);
        assert_eq!(table.inherited(body).font_size, 20.0);

        // :empty (empty element and comment-only element match; text child does not)
        assert_eq!(
            table.box_style(empty_div).background_color,
            Color::rgb(0x11, 0x22, 0x33)
        );
        assert_eq!(
            table.box_style(comment_only_div).background_color,
            Color::rgb(0x11, 0x22, 0x33)
        );
        assert_eq!(
            table.box_style(non_empty_div).background_color,
            Color::TRANSPARENT
        );

        // :not(...) including class absent from DOM
        assert_eq!(table.box_style(empty_div).margin_top().to_px_raw(), Some(12.0));
        assert_eq!(table.box_style(non_empty_div).margin_top().to_px_raw(), Some(0.0));
        assert_eq!(table.box_style(empty_div).margin_bottom().to_px_raw(), Some(6.0));
        assert_eq!(table.box_style(non_empty_div).margin_bottom().to_px_raw(), Some(6.0));

        // :checked
        assert_eq!(
            table.box_style(cb_checked).background_color,
            Color::rgb(0, 0xaa, 0)
        );
        assert_ne!(
            table.box_style(cb_unchecked).background_color,
            Color::rgb(0, 0xaa, 0)
        );
        assert_ne!(
            table.box_style(text_checked).background_color,
            Color::rgb(0, 0xaa, 0)
        );
        assert_eq!(
            table.box_style(opt_selected).background_color,
            Color::rgb(0, 0xaa, 0)
        );
        assert_eq!(
            table.box_style(opt_unselected).background_color,
            Color::TRANSPARENT
        );

        // :disabled (direct attribute + disabled fieldset descendant)
        assert_eq!(table.box_style(btn_disabled).opacity, 128);
        assert_eq!(table.box_style(btn_enabled).opacity, 255);
        assert_eq!(table.box_style(fs_disabled).opacity, 128);
        assert_eq!(table.box_style(fs_input).opacity, 128);
    }

    #[test]
    fn media_queries_filter_mobile_print_and_dark_rules() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let card = dom.push_element(body, "div", &[("class", "card")]);
        dom.finalize_tree();

        let css = r#"
            .card { width: 500px; color: #111111; }
            @media print { .card { width: 100px; color: #ff0000; } }
            @media screen and (max-width: 600px) { .card { width: 300px; } }
            @media screen and (min-width: 1000px) { .card { width: 900px; } }
            @media (prefers-color-scheme: dark) { .card { color: #ffffff; } }
            @media (prefers-color-scheme: light) { .card { background-color: #fafafa; } }
        "#;

        let desktop = compute_styles_from_css(
            &dom,
            &[css],
            Viewport {
                width: 1280.0,
                height: 800.0,
            },
            InteractionState::default(),
        );
        assert_eq!(desktop.box_style(card).width.to_px_raw(), Some(900.0));
        assert_eq!(desktop.inherited(card).color, Color::rgb(0x11, 0x11, 0x11));
        assert_eq!(
            desktop.box_style(card).background_color,
            Color::rgb(0xfa, 0xfa, 0xfa)
        );

        let mobile = compute_styles_from_css(
            &dom,
            &[css],
            Viewport {
                width: 375.0,
                height: 667.0,
            },
            InteractionState::default(),
        );
        assert_eq!(mobile.box_style(card).width.to_px_raw(), Some(300.0));
    }

    #[test]
    fn ua_hidden_attribute_hides_element() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let hidden_div = dom.push_element(body, "div", &[("hidden", "")]);
        let overridden_div = dom.push_element(body, "div", &[("hidden", ""), ("class", "show")]);
        dom.finalize_tree();

        let table = compute_styles_from_css(
            &dom,
            &[".show { display: block; }"],
            Viewport::default(),
            InteractionState::default(),
        );
        assert_eq!(table.box_style(hidden_div).display, Display::None);
        assert_eq!(table.box_style(overridden_div).display, Display::Block);
    }

    #[test]
    fn where_is_nth_child_supports_and_svg_sizing() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let ul = dom.push_element(body, "ul", &[]);
        let li1 = dom.push_element(ul, "li", &[("class", "item")]);
        let li2 = dom.push_element(ul, "li", &[("class", "item")]);
        let li3 = dom.push_element(ul, "li", &[("class", "item")]);
        let details = dom.push_element(body, "details", &[]);
        let summary = dom.push_element(details, "summary", &[]);
        let detail_body = dom.push_element(details, "div", &[]);
        let svg = dom.push_element(body, "svg", &[("viewBox", "0 0 24 24")]);
        let path = dom.push_element(svg, "path", &[]);
        dom.finalize_tree();

        let css = r#"
            :where(.item) { color: #ff0000; }
            li { color: #00aa00; }
            :is(li.item):nth-child(even) { color: #0000ff; }
            @supports (display: flex) {
                ul { display: flex; }
            }
            @supports (nonexistent-prop: bogus) {
                ul { display: none; }
            }
        "#;

        let table = compute_styles_from_css(&dom, &[css], Viewport::default(), InteractionState::default());
        // `:where(.item)` has 0 specificity, so `li` (tag specificity 1) wins on odd items!
        assert_eq!(table.inherited(li1).color, Color::rgb(0x00, 0xaa, 0x00));
        assert_eq!(table.inherited(li3).color, Color::rgb(0x00, 0xaa, 0x00));
        // `:is(li.item):nth-child(even)` wins on li2!
        assert_eq!(table.inherited(li2).color, Color::rgb(0x00, 0x00, 0xff));
        // `@supports (display: flex)` applied; bogus `@supports` skipped
        assert_eq!(table.box_style(ul).display, Display::Flex);
        // Closed `<details>` hides non-summary children
        assert_ne!(table.box_style(summary).display, Display::None);
        assert_eq!(table.box_style(detail_body).display, Display::None);
        // `<svg viewBox="0 0 24 24">` without width/height attrs leaves CSS width/height `auto`
        // (sized intrinsically from `viewBox` in layout `measure_svg`), while `<path>` is hidden.
        assert!(table.box_style(svg).width.is_auto());
        assert!(table.box_style(svg).height.is_auto());
        assert_eq!(table.box_style(path).display, Display::None);
    }

    #[test]
    fn real_world_fidelity_button_reset_mask_icon_center_table_and_pseudos() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let btn = dom.push_element(body, "button", &[("class", "nav-btn")]);
        let icon = dom.push_element(body, "span", &[("class", "vector-icon progressive")]);
        let sr = dom.push_element(body, "span", &[("class", "sr-only")]);
        let center = dom.push_element(body, "center", &[]);
        let hn_table = dom.push_element(center, "table", &[("id", "hnmain"), ("width", "85%")]);
        let box_el = dom.push_element(body, "div", &[]);
        let h2 = dom.push_element(box_el, "h2", &[]);
        let p1 = dom.push_element(box_el, "p", &[]);
        let p2 = dom.push_element(box_el, "p", &[]);
        let a = dom.push_element(box_el, "a", &[("href", "https://example.com")]);
        dom.finalize_tree();

        let css = r#"
            .nav-btn { background: 0 0; border: 0; }
            .vector-icon { mask-image: url(icon.svg); background-color: #202122; }
            .vector-icon.progressive { background-color: #36c; }
            @supports (mask-image: none) {
                .nav-btn { color: #ff0000; }
            }
            .sr-only { width: 1px; height: 1px; clip-path: rect(0 0 0 0); position: absolute; overflow: hidden; }
            div > p:first-of-type { margin-top: 10px; }
            div > p:last-of-type { margin-bottom: 20px; }
            div > h2:only-of-type { padding-left: 8px; }
            div > :nth-last-child(2) { padding-right: 12px; }
            a:any-link { color: hsl(120, 100%, 25%); }
        "#;

        let table = compute_styles_from_css(
            &dom,
            &[css],
            Viewport::default(),
            InteractionState::default(),
        );

        // GitHub button `background: 0 0` overrides UA `#efefef` -> transparent
        assert_eq!(table.box_style(btn).background_color, Color::TRANSPARENT);
        // `@supports (mask-image: none)` stays false so `.nav-btn` does not turn red
        assert_ne!(table.inherited(btn).color, Color::rgb(255, 0, 0));
        // Wikipedia `.vector-icon` with `mask-image: url(...)` suppresses solid background square
        assert_eq!(table.box_style(icon).background_color, Color::TRANSPARENT);
        // GitHub `.sr-only` with `clip-path: rect(0 0 0 0)` is hidden
        assert!(table.box_style(sr).is_clipped_sr_only());
        // HN `<center><table id="hnmain">` gets auto horizontal margins
        assert!(table.box_style(hn_table).margin_left().is_auto());
        assert!(table.box_style(hn_table).margin_right().is_auto());
        // Structural & `:any-link` pseudo-classes
        assert_eq!(table.box_style(p1).margin_top().to_px_raw(), Some(10.0));
        assert_eq!(table.box_style(p2).margin_top().to_px_raw(), Some(16.0));
        assert_eq!(table.box_style(p2).margin_bottom().to_px_raw(), Some(20.0));
        assert_eq!(table.box_style(h2).padding_left().to_px_raw(), Some(8.0));
        assert_eq!(table.box_style(p2).padding_right().to_px_raw(), Some(12.0));
        assert_eq!(table.inherited(a).color, Color::rgb(0, 128, 0));
    }

    #[test]
    fn extract_imports_filters_media_queries() {
        let css = r#"
            /* system color scheme */
            @import url("/assets/light-normal.css");
            @import url("/assets/light-high.css") (not (prefers-color-scheme: dark)) and (prefers-contrast: more);
            @import url("/assets/dark-normal.css") (prefers-color-scheme: dark) and (not (prefers-contrast: more));
            @import "print.css" print;
            @import "desktop.css" screen and (min-width: 800px);
            body { color: #111; }
            @import "late-ignored.css";
        "#;
        let imports = crate::extract_stylesheet_imports(
            css,
            Viewport {
                width: 1280.0,
                height: 900.0,
            },
        );
        assert_eq!(
            imports,
            vec!["/assets/light-normal.css", "desktop.css"]
        );
    }

    #[test]
    fn transform_translate_and_mdbook_sidebar_calc_var() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[("class", "light")]);
        let body = dom.push_element(html, "body", &[]);
        let toggle = dom.push_element(
            body,
            "input",
            &[
                ("type", "checkbox"),
                ("id", "mdbook-sidebar-toggle-anchor"),
                ("class", "hidden"),
            ],
        );
        let sidebar = dom.push_element(
            body,
            "nav",
            &[("id", "mdbook-sidebar"), ("class", "sidebar")],
        );
        let pct_box = dom.push_element(body, "div", &[("class", "pct-shift")]);
        let both_box = dom.push_element(body, "div", &[("class", "both-shift")]);
        let d3_box = dom.push_element(body, "div", &[("class", "d3-shift")]);
        let reset_box = dom.push_element(body, "div", &[("class", "pct-shift reset")]);
        let _ = toggle;
        dom.finalize_tree();

        let css = r#"
            :root {
                font-size: 10px;
                --sidebar-target-width: 300px;
                --sidebar-width: min(var(--sidebar-target-width), 80vw);
                --sidebar-resize-indicator-width: 8px;
            }
            #mdbook-sidebar-toggle-anchor:not(:checked) ~ .sidebar {
                transform: translateX(calc(0px - var(--sidebar-width) - var(--sidebar-resize-indicator-width)));
            }
            .pct-shift {
                transform: translateX(-100%);
            }
            .both-shift {
                font-size: 20px;
                transform: translate(-2em, 1.5rem);
            }
            .d3-shift {
                transform: translate3d(12px, -24%, 0px);
            }
            .reset {
                transform: none;
            }
        "#;

        let table = compute_styles_from_css(
            &dom,
            &[css],
            Viewport {
                width: 1280.0,
                height: 800.0,
            },
            InteractionState::default(),
        );

        // mdBook sidebar hidden via translateX(calc(0px - min(300px, 80vw) - 8px)) = -308px
        let sb_tr = table.transform(sidebar).expect("sidebar should have transform");
        assert_eq!(sb_tr.translate_x.to_px_raw(), Some(-308.0));
        assert_eq!(sb_tr.translate_y.to_px_raw(), Some(0.0));

        // translateX(-100%) preserves percentage for layout-time resolution against border-box width
        let pct_tr = table.transform(pct_box).expect("pct_box should have transform");
        assert_eq!(pct_tr.translate_x.to_percent_raw(), Some(-100.0));
        assert_eq!(pct_tr.translate_y.to_px_raw(), Some(0.0));

        // translate(-2em, 1.5rem) with em=20px, rem=10px -> (-40px, 15px)
        let both_tr = table.transform(both_box).expect("both_box should have transform");
        assert_eq!(both_tr.translate_x.to_px_raw(), Some(-40.0));
        assert_eq!(both_tr.translate_y.to_px_raw(), Some(15.0));

        // translate3d(12px, -24%, 0px)
        let d3_tr = table.transform(d3_box).expect("d3_box should have transform");
        assert_eq!(d3_tr.translate_x.to_px_raw(), Some(12.0));
        assert_eq!(d3_tr.translate_y.to_percent_raw(), Some(-24.0));

        // `transform: none` clears earlier transform
        assert_eq!(table.transform(reset_box), None);
    }

    #[test]
    fn rust_book_header_link_uses_fg_not_link_blue() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(
            doc,
            "html",
            &[("lang", "en"), ("class", "light sidebar-visible"), ("dir", "ltr")],
        );
        let body = dom.push_element(html, "body", &[]);
        let content = dom.push_element(
            body,
            "div",
            &[("id", "mdbook-content"), ("class", "content")],
        );
        let main_el = dom.push_element(content, "main", &[]);
        let h1 = dom.push_element(main_el, "h1", &[("id", "the-rust-programming-language")]);
        let header_a = dom.push_element(
            h1,
            "a",
            &[
                ("class", "header"),
                ("href", "#the-rust-programming-language"),
            ],
        );
        let p = dom.push_element(main_el, "p", &[]);
        let normal_a = dom.push_element(p, "a", &[("href", "ch01-01-installation.html")]);
        dom.finalize_tree();

        let vars_css = r#"
            .light, html:not(.js) {
                --bg: hsl(0, 0%, 100%);
                --fg: hsl(0, 0%, 0%);
                --links: #20609f;
            }
        "#;
        let general_css = r#"
            html { color: var(--fg); background-color: var(--bg); }
            .content a:has(img) { display: inline-block; }
            .content .header:link,
            .content .header:visited {
                color: var(--fg);
            }
            .content .header:link,
            .content .header:visited:hover {
                text-decoration: none;
            }
        "#;
        let chrome_css = r#"
            #mdbook-searchresults a,
            .content a:link,
            a:visited,
            a > .hljs {
                color: var(--links);
            }
        "#;

        let table = compute_styles_from_css(
            &dom,
            &[vars_css, general_css, chrome_css],
            Viewport::default(),
            InteractionState::default(),
        );

        assert_eq!(table.inherited(header_a).color, Color::rgb(0, 0, 0));
        assert_eq!(table.inherited(header_a).text_decoration, crate::style::TextDecoration::None);
        assert_eq!(table.inherited(normal_a).color, Color::rgb(0x20, 0x60, 0x9f));
    }

    #[test]
    fn github_visually_hidden_focus_within_and_sr_only() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let vh = dom.push_element(
            body,
            "span",
            &[("class", "prc-VisuallyHidden-VisuallyHidden-Q0qSB")],
        );
        let vh_focused_parent = dom.push_element(
            body,
            "span",
            &[("class", "prc-VisuallyHidden-VisuallyHidden-Q0qSB")],
        );
        let inner_input = dom.push_element(vh_focused_parent, "input", &[("type", "text")]);
        let sr = dom.push_element(body, "h3", &[("class", "sr-only")]);
        dom.finalize_tree();

        let css = r#"
            .sr-only { width: 1px; height: 1px; clip-path: rect(0 0 0 0); position: absolute; overflow: hidden; }
            .prc-VisuallyHidden-VisuallyHidden-Q0qSB:not(:focus):not(:active):not(:focus-within) {
                clip-path: inset(50%);
                white-space: nowrap;
                width: 1px;
                height: 1px;
                position: absolute;
                overflow: hidden;
            }
        "#;

        let table = compute_styles_from_css(
            &dom,
            &[css],
            Viewport::default(),
            InteractionState {
                hovered: None,
                focused: Some(inner_input),
            },
        );

        // Unfocused VisuallyHidden counter span `(145)` is clipped sr-only
        assert!(table.box_style(vh).is_clipped_sr_only());
        // `.sr-only` with `clip-path: rect(0 0 0 0)` is clipped sr-only
        assert!(table.box_style(sr).is_clipped_sr_only());
        // Parent containing focused descendant matches `:focus-within`, so `:not(:focus-within)` does NOT hide it
        assert!(!table.box_style(vh_focused_parent).is_clipped_sr_only());
    }

    #[test]
    fn query_selector_and_element_matches_work() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let ul = dom.push_element(body, "ul", &[("class", "todo-list")]);
        let li1 = dom.push_element(ul, "li", &[("class", "completed"), ("data-id", "1")]);
        let li2 = dom.push_element(ul, "li", &[("data-id", "2")]);
        let span = dom.push_element(li2, "span", &[("class", "label")]);
        dom.finalize_tree();

        assert_eq!(query_selector(&dom, doc, "ul.todo-list > li"), Some(li1));
        assert_eq!(query_selector(&dom, doc, "li[data-id='2'] .label"), Some(span));
        assert_eq!(query_selector(&dom, doc, ".nonexistent"), None);
        assert_eq!(
            query_selector_all(&dom, doc, "li"),
            vec![li1, li2]
        );
        assert_eq!(
            query_selector_all(&dom, ul, ".completed, .label"),
            vec![li1, span]
        );
        assert!(element_matches(&dom, li1, "li.completed"));
        assert!(!element_matches(&dom, li2, "li.completed"));
        assert!(!element_matches(&dom, doc, "body"));
    }

    #[test]
    fn box_alignment_text_wrap_outline_cursor_and_color_scheme_cascade() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let grid = dom.push_element(body, "div", &[("class", "grid")]);
        let item = dom.push_element(grid, "div", &[("class", "item")]);
        let item_txt = dom.push_text(item, "hello");
        let ov_box = dom.push_element(item, "span", &[("class", "ov")]);
        let ov_txt = dom.push_text(ov_box, "world");
        let contents_el = dom.push_element(body, "div", &[("class", "contents-box")]);
        let out_el = dom.push_element(body, "button", &[("class", "focused")]);
        dom.finalize_tree();

        let css = r#"
            body { cursor: url(a.cur) 2 2, pointer; color-scheme: light dark; }
            .grid {
                display: grid;
                place-items: first baseline safe center;
                place-content: space-evenly end;
                overflow-wrap: anywhere;
                word-break: break-all;
                text-overflow: ellipsis;
            }
            .item {
                place-self: center left;
                cursor: grab;
            }
            .item::before {
                content: "";
                display: block;
                width: 12px;
                height: 12px;
                background-color: #ff0000;
                align-self: flex-end;
                justify-self: stretch;
            }
            .ov {
                overflow-wrap: initial;
                text-overflow: inherit;
                color-scheme: only dark;
            }
            @supports (display: contents) {
                .contents-box { display: contents; }
            }
            .focused {
                color: #112233;
                outline: 2px dashed;
                outline-offset: -3px;
            }
        "#;

        let table = compute_styles_from_css(&dom, &[css], Viewport::default(), InteractionState::default());

        // Box alignment & PseudoElementStyle.box_alignment
        let ga = table.box_alignment(grid);
        assert_eq!(ga.justify_items, JustifyItems::Center);
        assert_eq!(ga.align_content, AlignContent::SpaceEvenly);
        assert_eq!(table.flex_style(grid).align_items, crate::style::AlignItems::Baseline);
        assert_eq!(
            table.flex_style(grid).justify_content,
            crate::style::JustifyContent::FlexEnd
        );
        let ia = table.box_alignment(item);
        assert_eq!(ia.align_self, AlignSelf::Center);
        assert_eq!(ia.justify_self, AlignSelf::FlexStart);
        assert_eq!(table.get_computed_prop(item, "align-self"), "center");
        assert_eq!(table.get_computed_prop(item, "justify-self"), "flex-start");

        // Empty content visual-box ::before preserved with box_alignment
        let before = table.before(item).expect("visual-box ::before must not be dropped");
        assert_eq!(before.content, "");
        assert_eq!(before.box_style.display, crate::style::Display::Block);
        let ba = before.box_alignment.expect("pseudo box_alignment must be populated");
        assert_eq!(ba.align_self, AlignSelf::FlexEnd);
        assert_eq!(ba.justify_self, AlignSelf::Stretch);

        // TextWrapStyle inheritance (overflow-wrap & word-break inherit to elements and Text nodes; text-overflow does not)
        let gtw = table.text_wrap(grid);
        assert_eq!(gtw.overflow_wrap, OverflowWrap::Anywhere);
        assert_eq!(gtw.word_break, WordBreak::BreakAll);
        assert_eq!(gtw.text_overflow, TextOverflow::Ellipsis);

        let itw = table.text_wrap(item);
        assert_eq!(itw.overflow_wrap, OverflowWrap::Anywhere);
        assert_eq!(itw.word_break, WordBreak::BreakAll);
        assert_eq!(itw.text_overflow, TextOverflow::Clip);

        let ttw = table.text_wrap(item_txt);
        assert_eq!(ttw.overflow_wrap, OverflowWrap::Anywhere);
        assert_eq!(ttw.word_break, WordBreak::BreakAll);
        assert_eq!(ttw.text_overflow, TextOverflow::Clip);

        // `overflow-wrap: initial` resets to Normal; `text-overflow: inherit` inherits parent (`Clip` here)
        let otw = table.text_wrap(ov_box);
        assert_eq!(otw.overflow_wrap, OverflowWrap::Normal);
        assert_eq!(otw.word_break, WordBreak::BreakAll);
        assert_eq!(otw.text_overflow, TextOverflow::Clip);
        assert_eq!(table.text_wrap(ov_txt).overflow_wrap, OverflowWrap::Normal);

        // display: contents + @supports (display: contents)
        assert!(table.box_style(contents_el).is_contents());
        assert_eq!(table.get_computed_prop(contents_el, "display"), "contents");

        // outline* + currentColor + negative offset
        let out = table.outline(out_el);
        assert!(out.is_visible());
        assert_eq!(out.width, 2.0);
        assert_eq!(out.style, BorderStyle::Dashed);
        assert_eq!(out.color, Color::rgb(0x11, 0x22, 0x33));
        assert_eq!(out.offset, -3.0);
        assert_eq!(table.get_computed_prop(out_el, "outline-offset"), "-3px");

        // cursor & color-scheme inheritance + get_computed_prop
        assert_eq!(table.get_computed_prop(grid, "cursor"), "pointer");
        assert_eq!(table.get_computed_prop(item, "cursor"), "grab");
        assert_eq!(table.get_computed_prop(ov_box, "cursor"), "grab");
        assert_eq!(table.get_computed_prop(item, "color-scheme"), "light dark");
        assert_eq!(table.get_computed_prop(ov_box, "color-scheme"), "only dark");
    }

    #[test]
    fn pseudo_empty_content_and_ua_dialog_disabled_optgroup_and_utf8_attr_regression() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let none_pseudo = dom.push_element(body, "div", &[("class", "none-pseudo")]);
        let normal_pseudo = dom.push_element(body, "div", &[("class", "normal-pseudo")]);
        let empty_pos = dom.push_element(body, "div", &[("class", "empty-pos")]);
        let dlg_closed = dom.push_element(body, "dialog", &[]);
        let dlg_open = dom.push_element(body, "dialog", &[("open", "")]);
        let cb = dom.push_element(body, "input", &[("type", "checkbox"), ("checked", "")]);
        let sel = dom.push_element(body, "select", &[]);
        let og = dom.push_element(sel, "optgroup", &[("disabled", "")]);
        let opt_in_og = dom.push_element(og, "option", &[]);
        let opt_enabled = dom.push_element(sel, "option", &[]);
        let utf8_el = dom.push_element(body, "div", &[("data-utf8", "éa🦀bc"), ("data-cls", "a b")]);
        dom.finalize_tree();

        let css = r#"
            .none-pseudo::before { content: none; display: block; width: 10px; height: 10px; }
            .normal-pseudo::before { content: normal; display: block; width: 10px; height: 10px; }
            .empty-pos::after { content: ""; position: absolute; top: 4px; border: 1px solid #000; }
            option:disabled { color: #999999; }
            option:enabled { color: #008000; }
            input:checked { outline: 2px solid #0000ff; }
        "#;

        let table = compute_styles_from_css(&dom, &[css], Viewport::default(), InteractionState::default());

        assert!(table.before(none_pseudo).is_none());
        assert!(table.before(normal_pseudo).is_none());
        let after = table.after(empty_pos).expect("empty positioned ::after must exist");
        assert_eq!(after.box_style.position, crate::style::Position::Absolute);
        assert_eq!(after.insets.unwrap().top().to_px_raw(), Some(4.0));

        // UA dialog:not([open]) hides closed dialog, keeps dialog[open] block
        assert_eq!(table.box_style(dlg_closed).display, crate::style::Display::None);
        assert_eq!(table.box_style(dlg_open).display, crate::style::Display::Block);

        // UA checkbox padding/border/bg reset + :checked
        assert_eq!(table.box_style(cb).background_color, Color::TRANSPARENT);
        assert_eq!(table.box_style(cb).padding_left().to_px_raw(), Some(0.0));
        assert!(table.outline(cb).is_visible());

        // <optgroup disabled><option> inherits :disabled
        assert_eq!(table.inherited(opt_in_og).color, Color::rgb(0x99, 0x99, 0x99));
        assert_eq!(table.inherited(opt_enabled).color, Color::rgb(0x00, 0x80, 0x00));

        // Multi-byte UTF-8 case-insensitive [attr^=] / [attr$=] / [attr*=] must NOT panic
        assert!(!element_matches(&dom, utf8_el, r#"[data-utf8^="ab" i]"#));
        assert!(!element_matches(&dom, utf8_el, r#"[data-utf8$="ab" i]"#));
        assert!(element_matches(&dom, utf8_el, r#"[data-utf8*="🦀B" i]"#));
        assert!(!element_matches(&dom, utf8_el, r#"[data-utf8^="ÉA" i]"#)); // UTF-8 non-ASCII case folding stays safe
        assert!(!element_matches(&dom, utf8_el, r#"[data-cls~="a b"]"#));
        assert!(!element_matches(&dom, utf8_el, r#"[data-utf8^=""]"#));
    }

    #[test]
    fn shorthand_var_invalidation_unset_outline_color_and_escaped_attr_cascade() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let var_self = dom.push_element(body, "div", &[("id", "var-self")]);
        let var_items = dom.push_element(body, "div", &[("id", "var-items")]);
        let var_content = dom.push_element(body, "div", &[("id", "var-content")]);
        let var_outline = dom.push_element(body, "div", &[("id", "var-outline")]);
        let plain_red = dom.push_element(body, "div", &[("id", "plain-red")]);
        let attr_comma = dom.push_element(body, "div", &[("attr", "a],b")]);
        let attr_brace = dom.push_element(body, "div", &[("attr", "a]{b")]);
        let after = dom.push_element(body, "div", &[("class", "after")]);
        dom.finalize_tree();

        let css = r#"
            #var-self { place-self: center end; place-self: var(--missing); }
            #var-items { place-items: center end; place-items: var(--missing); }
            #var-content { place-content: space-between center; place-content: var(--missing); }
            #var-outline { color: #00ff00; outline: 2px solid #ff0000; outline: var(--missing); }
            #plain-red { color: rgb(255, 0, 0); }
            [attr=a\],b], .other { color: #ff0000; }
            [attr=a\]\{b] { color: #123456; }
            .after { color: #654321; }
        "#;

        let table =
            compute_styles_from_css(&dom, &[css], Viewport::default(), InteractionState::default());

        // Shorthand var(--missing) must reset all constituent longhands to initial/unset
        let ba_self = table.box_alignment(var_self);
        assert_eq!(ba_self.align_self, AlignSelf::Auto);
        assert_eq!(ba_self.justify_self, AlignSelf::Auto);

        assert_eq!(
            table.flex_style(var_items).align_items,
            crate::style::AlignItems::Stretch
        );
        assert_eq!(
            table.box_alignment(var_items).justify_items,
            JustifyItems::Normal
        );

        assert_eq!(
            table.box_alignment(var_content).align_content,
            AlignContent::Normal
        );
        assert_eq!(
            table.flex_style(var_content).justify_content,
            crate::style::JustifyContent::FlexStart
        );

        assert!(!table.outline(var_outline).is_visible());
        assert_eq!(table.get_computed_prop(var_outline, "outline-style"), "none");
        assert_eq!(table.get_computed_prop(var_outline, "outline-width"), "0px");
        assert_eq!(
            table.get_computed_prop(var_outline, "outline-color"),
            "rgb(0, 255, 0)"
        );

        // Unset outline-color falls back to currentColor (inherited color)
        assert_eq!(
            table.get_computed_prop(plain_red, "outline-color"),
            "rgb(255, 0, 0)"
        );

        // Unquoted escaped attribute selectors in stylesheet cascade properly without swallowing rules
        assert_eq!(table.inherited(attr_comma).color, Color::rgb(255, 0, 0));
        assert_eq!(table.inherited(attr_brace).color, Color::rgb(0x12, 0x34, 0x56));
        assert_eq!(table.inherited(after).color, Color::rgb(0x65, 0x43, 0x21));
    }

    #[test]
    fn out_of_flow_blockification_clear_and_border_spacing_defaults() {
        use crate::style::{Clear, Display};
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let fl_group = dom.push_element(body, "div", &[("class", "fl-group")]);
        let fl_inline = dom.push_element(body, "span", &[("class", "fl-inline")]);
        let abs_inline = dom.push_element(body, "span", &[("class", "abs-inline")]);
        let abs_cell = dom.push_element(body, "div", &[("class", "abs-cell")]);
        let group_clear = dom.push_element(body, "div", &[("class", "group-clear")]);
        let fl_group_clear = dom.push_element(body, "div", &[("class", "fl-group-clear")]);
        let div_table = dom.push_element(body, "div", &[("class", "div-table")]);
        let html_table = dom.push_element(body, "table", &[]);
        dom.finalize_tree();
        let css = r#"
            .fl-group { float: right; display: table-row-group; }
            .fl-inline { float: left; }
            .abs-inline { position: absolute; display: inline; }
            .abs-cell { position: absolute; display: table-cell; }
            .group-clear { display: table-row-group; clear: both; }
            .fl-group-clear { float: left; display: table-row-group; clear: both; }
            .div-table { display: table; }
        "#;
        let t = compute_styles_from_css(&dom, &[css], Viewport::default(), InteractionState::default());
        // CSS 2.1 §9.7: floats are blockified; abspos table-internals too.
        assert_eq!(t.box_style(fl_group).display, Display::Block);
        assert_eq!(t.box_style(fl_inline).display, Display::Block);
        assert_eq!(t.box_style(abs_cell).display, Display::Block);
        // Out-of-flow inline boxes keep `inline` so layout can find their static position.
        assert_eq!(t.box_style(abs_inline).display, Display::Inline);
        // `clear` applies only to block-level boxes.
        assert_eq!(t.box_style(group_clear).clear(), Clear::None);
        assert_eq!(t.box_style(fl_group_clear).clear(), Clear::Both);
        // `border-spacing` is 0 unless the UA sheet's `table` rule applies.
        assert_eq!(t.inherited(div_table).border_spacing_px(), 0.0);
        assert_eq!(t.inherited(html_table).border_spacing_px(), 2.0);
    }

    #[test]
    fn min_width_min_height_default_auto_and_initial_unset() {
        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let def_el = dom.push_element(body, "div", &[("id", "def")]);
        let init_el = dom.push_element(body, "div", &[("id", "init")]);
        let unset_el = dom.push_element(body, "div", &[("id", "unset")]);
        let var_fail_el = dom.push_element(body, "div", &[("id", "var-fail")]);
        dom.finalize_tree();

        let css = r#"
            #init { min-width: 50px; min-height: 40px; min-width: initial; min-height: initial; }
            #unset { min-inline-size: 80px; min-block-size: 60px; min-inline-size: unset; min-block-size: unset; }
            #var-fail { min-width: 90px; min-height: 70px; min-width: var(--missing); min-height: var(--missing); }
        "#;
        let table =
            compute_styles_from_css(&dom, &[css], Viewport::default(), InteractionState::default());

        assert!(table.box_style(def_el).min_width.is_auto());
        assert!(table.box_style(def_el).min_height.is_auto());
        assert_eq!(table.get_computed_prop(def_el, "min-width"), "auto");
        assert_eq!(table.get_computed_prop(def_el, "min-height"), "auto");

        assert!(table.box_style(init_el).min_width.is_auto());
        assert!(table.box_style(init_el).min_height.is_auto());
        assert!(table.box_style(unset_el).min_width.is_auto());
        assert!(table.box_style(unset_el).min_height.is_auto());
        assert!(table.box_style(var_fail_el).min_width.is_auto());
        assert!(table.box_style(var_fail_el).min_height.is_auto());
    }

    #[test]
    fn named_grid_lines_and_line_specs_cascade() {
        use std::sync::Arc;

        let mut dom = DomArena::new();
        let doc = dom.push_document();
        let html = dom.push_element(doc, "html", &[]);
        let body = dom.push_element(html, "body", &[]);
        let grid = dom.push_element(body, "div", &[("id", "grid")]);
        let item_sh = dom.push_element(grid, "div", &[("id", "shorthand")]);
        let item_pair = dom.push_element(grid, "div", &[("id", "pair")]);
        let item_span = dom.push_element(grid, "div", &[("id", "span-named")]);
        dom.finalize_tree();

        let css = r#"
            #grid {
                display: grid;
                grid-template-columns: [full-start] 1fr [content-start] 800px [content-end] 1fr [full-end];
                grid-template-rows: repeat(2, [row-start] 40px [row-end]);
            }
            #shorthand { grid-column: content; }
            #pair { grid-column: full-start / content-end; grid-row: row-start / row-end; }
            #span-named { grid-column: 1 / span content-end; }
        "#;
        let table =
            compute_styles_from_css(&dom, &[css], Viewport::default(), InteractionState::default());

        let gs = table.grid_style(grid).expect("grid style");
        assert_eq!(
            gs.col_line_names,
            vec![
                (Arc::from("full-start"), 1),
                (Arc::from("content-start"), 2),
                (Arc::from("content-end"), 3),
                (Arc::from("full-end"), 4),
            ]
        );
        assert_eq!(
            gs.row_line_names,
            vec![
                (Arc::from("row-start"), 1),
                (Arc::from("row-end"), 2),
                (Arc::from("row-start"), 2),
                (Arc::from("row-end"), 3),
            ]
        );

        let g_sh = table.grid_style(item_sh).expect("shorthand");
        assert_eq!(g_sh.column_start_spec, GridLineSpec::Named(Arc::from("content")));
        assert_eq!(g_sh.column_end_spec, GridLineSpec::Named(Arc::from("content")));

        let g_pair = table.grid_style(item_pair).expect("pair");
        assert_eq!(g_pair.column_start_spec, GridLineSpec::Named(Arc::from("full-start")));
        assert_eq!(g_pair.column_end_spec, GridLineSpec::Named(Arc::from("content-end")));
        assert_eq!(g_pair.row_start_spec, GridLineSpec::Named(Arc::from("row-start")));
        assert_eq!(g_pair.row_end_spec, GridLineSpec::Named(Arc::from("row-end")));

        let g_span = table.grid_style(item_span).expect("span-named");
        assert_eq!(g_span.column_start_spec, GridLineSpec::Line(1));
        assert_eq!(g_span.column_end_spec, GridLineSpec::SpanNamed(1, Arc::from("content-end")));
    }
}
