//! CSS Custom Properties (`--*`) compact side-table and `var()` resolver.
//!
//! Custom properties are stored in a flat, arena-backed side-table indexed by `NodeId`
//! so `InheritedStyle` (`<= 32` bytes) and `BoxStyle` (`<= 64` bytes) remain strictly
//! cache-line aligned with zero heap pointers inside style structs.

use std::borrow::Cow;
use std::collections::HashMap;

use core_arena::NodeId;

use crate::parser::Specificity;

/// Maximum recursion depth for nested `var()` resolution to prevent pathological DoS.
pub const MAX_VAR_DEPTH: usize = 32;

/// Returns `true` if `name` is a valid CSS custom property name (`--*` with at least one char after `--`).
#[inline]
pub fn is_custom_property(name: &str) -> bool {
    name.starts_with("--") && name.len() > 2
}

/// Fast ASCII check for whether `value` contains a `var(` function call outside of quoted strings.
pub fn contains_var_reference(value: &str) -> bool {
    let bytes = value.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    let mut quote: u8 = 0;

    while i < n {
        let b = bytes[i];
        if quote != 0 {
            if b == b'\\' && i + 1 < n {
                i += 2;
                continue;
            }
            if b == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = b;
            i += 1;
            continue;
        }
        if i + 4 <= n
            && (b == b'v' || b == b'V')
            && (bytes[i + 1] == b'a' || bytes[i + 1] == b'A')
            && (bytes[i + 2] == b'r' || bytes[i + 2] == b'R')
            && bytes[i + 3] == b'('
            && (i == 0 || !is_ident_char(bytes[i - 1]))
        {
            return true;
        }
        i += 1;
    }
    false
}

#[inline]
fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// Cascade priority key for custom property declarations on a single element.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct VarPriority {
    /// 0 = UA normal, 1 = presentational hint, 2 = Author normal,
    /// 3 = Author `!important`, 4 = UA `!important`.
    pub level: u8,
    pub specificity: Specificity,
    pub source_order: u32,
}

#[derive(Clone, Debug)]
struct PendingCustomProp {
    name: String,
    value: String,
    priority: VarPriority,
}

/// Reusable per-element scratch buffer for cascading `--*` declarations before committing
/// the winning values into `CustomPropertyTable`.
#[derive(Clone, Debug, Default)]
pub struct CustomPropScratch {
    entries: Vec<PendingCustomProp>,
}

impl CustomPropScratch {
    pub fn new() -> Self {
        Self {
            entries: Vec::with_capacity(8),
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Inserts a `--custom-property` declaration if its cascade priority beats or ties any
    /// previous declaration for the same case-sensitive name on the current element.
    pub fn insert(&mut self, name: &str, value: &str, priority: VarPriority) {
        if !is_custom_property(name) {
            return;
        }
        for existing in &mut self.entries {
            if existing.name == name {
                if existing.priority <= priority {
                    existing.value.clear();
                    existing.value.push_str(value.trim());
                    existing.priority = priority;
                }
                return;
            }
        }
        self.entries.push(PendingCustomProp {
            name: name.to_string(),
            value: value.trim().to_string(),
            priority,
        });
    }
}

#[repr(transparent)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
struct ScopeId(u32);

impl ScopeId {
    const EMPTY: ScopeId = ScopeId(0);
}

#[repr(transparent)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
struct VarNameId(u32);

#[derive(Copy, Clone, Debug)]
struct ScopeMeta {
    parent: ScopeId,
    start: u32,
    len: u32,
}

#[derive(Clone, Debug)]
struct VarEntry {
    name_id: VarNameId,
    /// `None` represents a guaranteed-invalid custom property (`initial` or cyclic),
    /// which shadows any inherited value from ancestor scopes.
    value: Option<String>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum ResolveError {
    /// Custom property is missing or guaranteed-invalid (fallback MAY be used).
    Invalid,
    /// Active dependency cycle detected (fallback MUST NOT break the cycle).
    Cycle,
}

/// Compact, flat-arena side-table of inherited CSS Custom Properties indexed by `NodeId`.
///
/// Elements that declare no custom properties share their parent's `ScopeId` in O(1)
/// with zero allocations. Only elements that declare at least one `--*` property
/// allocate a new `ScopeMeta` slice in the flat `entries` arena.
#[derive(Clone, Debug)]
pub struct CustomPropertyTable {
    node_scope: Vec<ScopeId>,
    scopes: Vec<ScopeMeta>,
    entries: Vec<VarEntry>,
    name_to_id: HashMap<String, VarNameId>,
}

impl Default for CustomPropertyTable {
    fn default() -> Self {
        Self::new(0)
    }
}

impl CustomPropertyTable {
    /// Creates a new side-table pre-sized for `node_count` DOM nodes.
    pub fn new(node_count: usize) -> Self {
        Self {
            node_scope: vec![ScopeId::EMPTY; node_count],
            scopes: vec![ScopeMeta {
                parent: ScopeId::EMPTY,
                start: 0,
                len: 0,
            }],
            entries: Vec::new(),
            name_to_id: HashMap::new(),
        }
    }

    #[inline]
    fn ensure_node(&mut self, node: NodeId) {
        let idx = node.index();
        if idx >= self.node_scope.len() {
            self.node_scope.resize(idx + 1, ScopeId::EMPTY);
        }
    }

    #[inline]
    fn intern_name(&mut self, name: &str) -> VarNameId {
        if let Some(&id) = self.name_to_id.get(name) {
            return id;
        }
        let id = VarNameId(self.name_to_id.len() as u32);
        self.name_to_id.insert(name.to_string(), id);
        id
    }

    /// Inherits the parent node's custom property scope directly in O(1) without allocating.
    #[inline]
    pub fn inherit_only(&mut self, node: NodeId, parent: Option<NodeId>) {
        self.ensure_node(node);
        let parent_scope = parent
            .and_then(|p| self.node_scope.get(p.index()).copied())
            .unwrap_or(ScopeId::EMPTY);
        self.node_scope[node.index()] = parent_scope;
    }

    /// Commits cascaded custom properties from `scratch` for `node`, inheriting from `parent`,
    /// and resolves any `var()` references inside the newly declared custom properties
    /// with full cycle detection.
    pub fn commit_node(
        &mut self,
        node: NodeId,
        parent: Option<NodeId>,
        scratch: &CustomPropScratch,
    ) {
        self.ensure_node(node);
        let parent_scope = parent
            .and_then(|p| self.node_scope.get(p.index()).copied())
            .unwrap_or(ScopeId::EMPTY);

        if scratch.is_empty() {
            self.node_scope[node.index()] = parent_scope;
            return;
        }

        let start = self.entries.len() as u32;
        let mut any_var_refs = false;

        for pending in &scratch.entries {
            let val = pending.value.trim();
            if val.eq_ignore_ascii_case("inherit") {
                // Inheriting from parent is already handled by parent_scope lookup.
                continue;
            }
            let name_id = self.intern_name(&pending.name);
            if val.eq_ignore_ascii_case("initial") {
                // Guaranteed-invalid value that shadows any inherited binding.
                self.entries.push(VarEntry {
                    name_id,
                    value: None,
                });
            } else {
                if contains_var_reference(val) {
                    any_var_refs = true;
                }
                self.entries.push(VarEntry {
                    name_id,
                    value: Some(val.to_string()),
                });
            }
        }

        let len = (self.entries.len() as u32).saturating_sub(start);
        if len == 0 {
            self.node_scope[node.index()] = parent_scope;
            return;
        }

        let scope_id = ScopeId(self.scopes.len() as u32);
        self.scopes.push(ScopeMeta {
            parent: parent_scope,
            start,
            len,
        });
        self.node_scope[node.index()] = scope_id;

        if any_var_refs {
            let range_start = start as usize;
            let range_end = range_start + len as usize;
            let mut updates: Vec<(usize, Option<String>)> = Vec::new();
            let mut visiting: Vec<VarNameId> = Vec::with_capacity(8);

            for idx in range_start..range_end {
                let name_id = self.entries[idx].name_id;
                let Some(ref raw_val) = self.entries[idx].value else {
                    continue;
                };
                if !contains_var_reference(raw_val) {
                    continue;
                }
                visiting.clear();
                visiting.push(name_id);
                let resolved = self
                    .resolve_str_in_scope(scope_id, raw_val, &mut visiting, 0)
                    .ok();
                updates.push((idx, resolved));
            }

            for (idx, resolved) in updates {
                self.entries[idx].value = resolved;
            }
        }
    }

    /// Returns the compact copy-on-write scope ID for `node`.
    ///
    /// Two nodes with the same `scope_id` have an identical set of inherited and local
    /// CSS custom properties (`--*`), so any `var()` expansion evaluated in that scope
    /// can be memoized and reused directly.
    #[inline]
    pub fn scope_id(&self, node: NodeId) -> u32 {
        self.node_scope
            .get(node.index())
            .copied()
            .unwrap_or(ScopeId::EMPTY)
            .0
    }

    /// Looks up the computed value of custom property `name` on `node` (including inherited scopes).
    pub fn get(&self, node: NodeId, name: &str) -> Option<&str> {
        let &name_id = self.name_to_id.get(name)?;
        let scope_id = self.node_scope.get(node.index()).copied().unwrap_or(ScopeId::EMPTY);
        self.lookup_in_scope(scope_id, name_id)
    }

    /// Resolves all `var(--name, fallback)` occurrences in `value` for `node`.
    ///
    /// - Returns `Some(Cow::Borrowed(value))` with zero allocations when no `var(` is present.
    /// - Returns `Some(Cow::Owned(resolved))` when all `var()` calls succeed.
    /// - Returns `None` if any `var()` is syntactically invalid, cyclic, or references an
    ///   undefined/guaranteed-invalid custom property without a valid fallback.
    pub fn resolve_value<'a>(&self, node: NodeId, value: &'a str) -> Option<Cow<'a, str>> {
        if !contains_var_reference(value) {
            return Some(Cow::Borrowed(value));
        }
        let scope_id = self
            .node_scope
            .get(node.index())
            .copied()
            .unwrap_or(ScopeId::EMPTY);
        let mut visiting = Vec::with_capacity(8);
        self.resolve_str_in_scope(scope_id, value, &mut visiting, 0)
            .ok()
            .map(Cow::Owned)
    }

    /// Approximate heap memory usage in bytes.
    pub fn memory_bytes(&self) -> usize {
        self.node_scope.capacity() * std::mem::size_of::<ScopeId>()
            + self.scopes.capacity() * std::mem::size_of::<ScopeMeta>()
            + self.entries.capacity() * std::mem::size_of::<VarEntry>()
    }

    fn lookup_in_scope(&self, mut scope_id: ScopeId, name_id: VarNameId) -> Option<&str> {
        while scope_id != ScopeId::EMPTY {
            let meta = self.scopes[scope_id.0 as usize];
            let start = meta.start as usize;
            let end = start + meta.len as usize;
            for entry in &self.entries[start..end] {
                if entry.name_id == name_id {
                    return entry.value.as_deref();
                }
            }
            scope_id = meta.parent;
        }
        None
    }

    fn resolve_str_in_scope(
        &self,
        scope_id: ScopeId,
        input: &str,
        visiting: &mut Vec<VarNameId>,
        depth: usize,
    ) -> Result<String, ResolveError> {
        if depth > MAX_VAR_DEPTH {
            return Err(ResolveError::Cycle);
        }

        let bytes = input.as_bytes();
        let n = bytes.len();
        let mut out = String::with_capacity(input.len());
        let mut i = 0;
        let mut quote: u8 = 0;

        while i < n {
            let b = bytes[i];
            if quote != 0 {
                if b == b'\\' && i + 1 < n {
                    out.push_str(&input[i..i + 2]);
                    i += 2;
                    continue;
                }
                if b == quote {
                    quote = 0;
                }
                let ch = input[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
                continue;
            }
            if b == b'"' || b == b'\'' {
                quote = b;
                out.push(b as char);
                i += 1;
                continue;
            }

            if i + 4 <= n
                && (b == b'v' || b == b'V')
                && (bytes[i + 1] == b'a' || bytes[i + 1] == b'A')
                && (bytes[i + 2] == b'r' || bytes[i + 2] == b'R')
                && bytes[i + 3] == b'('
                && (i == 0 || !is_ident_char(bytes[i - 1]))
            {
                let open_paren = i + 3;
                let Some(close_paren) = find_matching_paren(bytes, open_paren) else {
                    return Err(ResolveError::Invalid);
                };
                let inner = &input[open_paren + 1..close_paren];
                let (raw_name, fallback) = split_var_args(inner);
                let name = raw_name.trim();
                if !is_custom_property(name) || name.bytes().any(|c| c.is_ascii_whitespace()) {
                    return Err(ResolveError::Invalid);
                }

                let substituted = self.resolve_var_lookup(scope_id, name, fallback, visiting, depth)?;
                out.push_str(&substituted);
                i = close_paren + 1;
                continue;
            }

            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }

        Ok(out)
    }

    fn resolve_var_lookup(
        &self,
        scope_id: ScopeId,
        name: &str,
        fallback: Option<&str>,
        visiting: &mut Vec<VarNameId>,
        depth: usize,
    ) -> Result<String, ResolveError> {
        if let Some(&name_id) = self.name_to_id.get(name) {
            if visiting.contains(&name_id) {
                return Err(ResolveError::Cycle);
            }
            if let Some(raw_val) = self.lookup_in_scope(scope_id, name_id) {
                if !contains_var_reference(raw_val) {
                    return Ok(raw_val.to_string());
                }
                visiting.push(name_id);
                let res = self.resolve_str_in_scope(scope_id, raw_val, visiting, depth + 1);
                visiting.pop();
                match res {
                    Ok(v) => return Ok(v),
                    Err(ResolveError::Cycle) => return Err(ResolveError::Cycle),
                    Err(ResolveError::Invalid) => {
                        // Referenced property resolved to invalid; fall through to fallback.
                    }
                }
            }
        }

        // Property undefined or guaranteed-invalid: try fallback if provided.
        let Some(fb) = fallback else {
            return Err(ResolveError::Invalid);
        };
        let fb_trimmed = fb.trim();
        if !contains_var_reference(fb_trimmed) {
            return Ok(fb_trimmed.to_string());
        }
        self.resolve_str_in_scope(scope_id, fb_trimmed, visiting, depth + 1)
    }
}

/// Finds the index of the closing `)` matching `bytes[open_paren] == b'('`,
/// respecting nested parentheses and quoted strings.
fn find_matching_paren(bytes: &[u8], open_paren: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: u8 = 0;
    let mut i = open_paren;

    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = b,
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Splits the interior of `var(...)` at the first top-level comma into `(name, Option<fallback>)`.
fn split_var_args(inner: &str) -> (&str, Option<&str>) {
    let bytes = inner.as_bytes();
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut quote: u8 = 0;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = b,
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b',' if paren == 0 && bracket == 0 && brace == 0 => {
                return (&inner[..i], Some(&inner[i + 1..]));
            }
            _ => {}
        }
        i += 1;
    }

    (inner, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prio(level: u8, order: u32) -> VarPriority {
        VarPriority {
            level,
            specificity: Specificity::ZERO,
            source_order: order,
        }
    }

    #[test]
    fn custom_property_detection_and_var_scan() {
        assert!(is_custom_property("--bg"));
        assert!(is_custom_property("--my-color-1"));
        assert!(!is_custom_property("--"));
        assert!(!is_custom_property("-webkit-foo"));
        assert!(!is_custom_property("color"));

        assert!(contains_var_reference("var(--bg)"));
        assert!(contains_var_reference("1px solid VAR(--border, #ccc)"));
        assert!(contains_var_reference("calc(var(--w) + 10px)"));
        assert!(!contains_var_reference("10px 20px"));
        assert!(!contains_var_reference("\"var(--quoted)\""));
        assert!(!contains_var_reference("my-var(--not-a-var)"));
    }

    #[test]
    fn inheritance_and_override_across_nodes() {
        let root = NodeId(0);
        let child = NodeId(1);
        let grandchild = NodeId(2);

        let mut table = CustomPropertyTable::new(3);
        let mut scratch = CustomPropScratch::new();

        scratch.insert("--bg", "#ffffff", prio(2, 1));
        scratch.insert("--fg", "#111111", prio(2, 2));
        table.commit_node(root, None, &scratch);

        // Child declares no custom properties -> inherits O(1)
        scratch.clear();
        table.commit_node(child, Some(root), &scratch);
        assert_eq!(table.get(child, "--bg"), Some("#ffffff"));
        assert_eq!(table.get(child, "--fg"), Some("#111111"));

        // Grandchild overrides --bg, keeps --fg
        scratch.clear();
        scratch.insert("--bg", "#222222", prio(2, 3));
        table.commit_node(grandchild, Some(child), &scratch);
        assert_eq!(table.get(grandchild, "--bg"), Some("#222222"));
        assert_eq!(table.get(grandchild, "--fg"), Some("#111111"));
        assert_eq!(table.get(root, "--bg"), Some("#ffffff"));
    }

    #[test]
    fn case_sensitivity_and_cascade_priority() {
        let node = NodeId(0);
        let mut table = CustomPropertyTable::new(1);
        let mut scratch = CustomPropScratch::new();

        scratch.insert("--color", "red", prio(2, 1));
        scratch.insert("--color", "blue", prio(2, 2));
        scratch.insert("--color", "green", prio(2, 0)); // lower order loses
        scratch.insert("--Color", "yellow", prio(2, 1)); // different case
        table.commit_node(node, None, &scratch);

        assert_eq!(table.get(node, "--color"), Some("blue"));
        assert_eq!(table.get(node, "--Color"), Some("yellow"));
    }

    #[test]
    fn var_substitution_fallbacks_and_nested_vars() {
        let root = NodeId(0);
        let mut table = CustomPropertyTable::new(1);
        let mut scratch = CustomPropScratch::new();

        scratch.insert("--pad-x", "16px", prio(2, 1));
        scratch.insert("--pad-y", "8px", prio(2, 2));
        scratch.insert("--accent", "var(--brand, #0066cc)", prio(2, 3));
        scratch.insert("--alias", "var(--accent)", prio(2, 4));
        table.commit_node(root, None, &scratch);

        // Zero-alloc borrow when no var()
        let plain = table.resolve_value(root, "10px 20px").unwrap();
        assert!(matches!(plain, Cow::Borrowed("10px 20px")));

        // Multiple vars in one declaration
        assert_eq!(
            table.resolve_value(root, "var(--pad-y) var(--pad-x)").as_deref(),
            Some("8px 16px")
        );

        // Transitive resolution with fallback
        assert_eq!(
            table.resolve_value(root, "1px solid var(--alias)").as_deref(),
            Some("1px solid #0066cc")
        );

        // Nested var() in fallback
        assert_eq!(
            table
                .resolve_value(root, "var(--missing-1, var(--missing-2, rgb(1, 2, 3)))")
                .as_deref(),
            Some("rgb(1, 2, 3)")
        );

        // Fallback containing commas (e.g. font-family list)
        assert_eq!(
            table
                .resolve_value(root, "var(--font, \"Helvetica Neue\", Arial, sans-serif)")
                .as_deref(),
            Some("\"Helvetica Neue\", Arial, sans-serif")
        );

        // Empty fallback is valid
        assert_eq!(table.resolve_value(root, "var(--missing,)").as_deref(), Some(""));

        // Undefined without fallback -> None
        assert_eq!(table.resolve_value(root, "var(--missing)"), None);

        // Quoted var() is untouched
        assert_eq!(
            table.resolve_value(root, "\"var(--pad-x)\"").as_deref(),
            Some("\"var(--pad-x)\"")
        );
    }

    #[test]
    fn cycle_detection_and_initial_shadowing() {
        let root = NodeId(0);
        let child = NodeId(1);
        let mut table = CustomPropertyTable::new(2);
        let mut scratch = CustomPropScratch::new();

        // Direct cycle, mutual cycle, and cycle-with-fallback
        scratch.insert("--self", "var(--self)", prio(2, 1));
        scratch.insert("--self-fb", "var(--self-fb, red)", prio(2, 2));
        scratch.insert("--a", "var(--b)", prio(2, 3));
        scratch.insert("--b", "var(--a)", prio(2, 4));
        scratch.insert("--ok", "10px", prio(2, 5));
        table.commit_node(root, None, &scratch);

        assert_eq!(table.get(root, "--self"), None);
        assert_eq!(table.get(root, "--self-fb"), None);
        assert_eq!(table.get(root, "--a"), None);
        assert_eq!(table.get(root, "--b"), None);
        assert_eq!(table.get(root, "--ok"), Some("10px"));

        // Referencing a cyclic property from a regular declaration uses that declaration's fallback
        assert_eq!(table.resolve_value(root, "var(--a, 24px)").as_deref(), Some("24px"));
        assert_eq!(table.resolve_value(root, "var(--a)"), None);

        // `initial` on child shadows parent's `--ok`
        scratch.clear();
        scratch.insert("--ok", "initial", prio(2, 6));
        table.commit_node(child, Some(root), &scratch);
        assert_eq!(table.get(child, "--ok"), None);
        assert_eq!(
            table.resolve_value(child, "var(--ok, 99px)").as_deref(),
            Some("99px")
        );
    }

    #[test]
    fn invalid_var_syntax_returns_none() {
        let root = NodeId(0);
        let table = CustomPropertyTable::new(1);
        assert_eq!(table.resolve_value(root, "var()"), None);
        assert_eq!(table.resolve_value(root, "var(not-custom)"), None);
        assert_eq!(table.resolve_value(root, "var(--unclosed"), None);
        assert_eq!(table.resolve_value(root, "var(--bad name, 10px)"), None);
    }
}
