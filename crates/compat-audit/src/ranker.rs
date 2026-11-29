//! Automated ROI Feature Ranker + Markdown & JSON backlog reporters.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::PageAudit;

/// High-level browser subsystem owning a missing feature.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Subsystem {
    Css,
    Html,
    Layout,
    JsSyntax,
    WebApi,
}

impl Subsystem {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Css => "CSS",
            Self::Html => "HTML",
            Self::Layout => "Layout",
            Self::JsSyntax => "JS-Syntax",
            Self::WebApi => "WebAPI",
        }
    }
}

/// A single ranked compatibility gap across the audited corpus.
#[derive(Clone, Debug)]
pub struct RankedFeature {
    pub feature_id: String,
    pub subsystem: Subsystem,
    pub sites_affected: usize,
    pub total_hits: usize,
    pub impact_weight: f64,
    pub complexity_tier: f64,
    pub roi_score: f64,
    pub sample_sites: Vec<String>,
    pub rationale: &'static str,
}

/// Aggregated audit results across a corpus of pages.
#[derive(Clone, Debug)]
pub struct CorpusAudit {
    pub pages: Vec<PageAudit>,
    pub ranked: Vec<RankedFeature>,
}

/// Metadata for scoring a feature's visual/functional impact vs implementation effort.
struct FeatureMeta {
    impact_weight: f64,
    complexity_tier: f64,
    rationale: &'static str,
}

fn subsystem_of(feature_id: &str) -> Subsystem {
    if feature_id.starts_with("css:") {
        Subsystem::Css
    } else if feature_id.starts_with("html:") {
        Subsystem::Html
    } else if feature_id.starts_with("layout:") {
        Subsystem::Layout
    } else if feature_id.starts_with("js:") {
        Subsystem::JsSyntax
    } else {
        Subsystem::WebApi
    }
}

/// Estimates `(impact_weight, complexity_tier, rationale)` for ROI ranking.
///
/// - `impact_weight`: 1.0 (cosmetic) .. 5.0 (structural layout/rendering blocker)
/// - `complexity_tier`: 1.0 (hours / tiny patch) .. 5.0 (major new subsystem)
fn feature_meta(feature_id: &str) -> FeatureMeta {
    match feature_id {
        // High-ROI CSS wins
        "css:var:custom-property-decl" | "css:val:var()" => FeatureMeta {
            impact_weight: 5.0,
            complexity_tier: 1.5,
            rationale: "Unblocks modern theme tokens (colors, spacing, fonts) on Wikipedia/docs/blogs",
        },
        "css:sel::root" => FeatureMeta {
            impact_weight: 4.5,
            complexity_tier: 1.0,
            rationale: "Trivial 5-line matcher (`parent == Document`); required for `--var` definitions",
        },
        "css:sel:attr-[...]" => FeatureMeta {
            impact_weight: 4.0,
            complexity_tier: 1.5,
            rationale: "Hides `[hidden]`/`[type=checkbox]` toggles and styles form inputs accurately",
        },
        "css:sel::not()" => FeatureMeta {
            impact_weight: 4.0,
            complexity_tier: 1.5,
            rationale: "Widely used in nav resets, icon hiding, and Wikipedia/Rust-book UI rules",
        },
        "css:sel:::before" | "css:sel:::after" => FeatureMeta {
            impact_weight: 3.5,
            complexity_tier: 2.0,
            rationale: "Generates separators (` · `), quotes, counters, and clearfixes",
        },
        "css:sel::nth-child()" | "css:sel::checked" | "css:sel::is()" | "css:sel::where()" => {
            FeatureMeta {
                impact_weight: 3.5,
                complexity_tier: 1.5,
                rationale: "Common structural/state selectors (zebra striping, CSS-only dropdowns)",
            }
        }
        "css:sel:combinator-+" | "css:sel:combinator-~" => FeatureMeta {
            impact_weight: 3.5,
            complexity_tier: 1.5,
            rationale: "Adjacent/general sibling combinators (used for spacing & CSS-only menus)",
        },
        "css:display:flex" | "css:prop:flex-*" | "css:prop:box-alignment" | "css:prop:gap" => {
            FeatureMeta {
                impact_weight: 5.0,
                complexity_tier: 3.0,
                rationale: "Primary modern horizontal nav/header/card layout primitive (1D flex)",
            }
        }
        "css:display:grid" | "css:prop:grid-*" => FeatureMeta {
            impact_weight: 4.5,
            complexity_tier: 4.0,
            rationale: "2D page/card grids (Wikipedia 2-column layout, modern dashboards)",
        },
        "css:position:absolute" | "css:prop:inset-offsets(top/right/bottom/left)" => FeatureMeta {
            impact_weight: 4.5,
            complexity_tier: 2.5,
            rationale: "Required for sr-only clipping, dropdowns, badges, and sticky headers",
        },
        "css:position:fixed" | "css:position:sticky" => FeatureMeta {
            impact_weight: 3.5,
            complexity_tier: 2.5,
            rationale: "Persistent navbars and sticky table/section headers",
        },
        "css:at:@media" => FeatureMeta {
            impact_weight: 4.5,
            complexity_tier: 1.5,
            rationale: "Viewport width & color-scheme gating; prevents mobile/print rules bleeding in",
        },
        "css:at:@supports" | "css:at:@layer" => FeatureMeta {
            impact_weight: 3.0,
            complexity_tier: 1.5,
            rationale: "Modern CSS cascade layering & feature queries",
        },
        "css:val:calc/min/max/clamp()" => FeatureMeta {
            impact_weight: 4.0,
            complexity_tier: 2.0,
            rationale: "Responsive widths, fluid typography, and gutter math",
        },
        "css:prop:logical-box-props" => FeatureMeta {
            impact_weight: 3.5,
            complexity_tier: 1.0,
            rationale: "Trivial LTR alias to margin/padding-left/right/top/bottom",
        },
        "css:prop:overflow-x/y" | "css:prop:clip/clip-path" => FeatureMeta {
            impact_weight: 3.5,
            complexity_tier: 1.5,
            rationale: "Prevents sr-only accessibility text & long code blocks from overflowing",
        },
        "css:prop:z-index" => FeatureMeta {
            impact_weight: 3.0,
            complexity_tier: 2.0,
            rationale: "Stacking order for positioned overlays",
        },
        "css:prop:background-image/pos/size" | "css:val:gradient()" => FeatureMeta {
            impact_weight: 2.5,
            complexity_tier: 2.5,
            rationale: "Decorative backgrounds, icons, and gradients",
        },
        "css:prop:box-shadow" | "css:prop:transform" | "css:prop:transition"
        | "css:prop:animation" | "css:at:@keyframes" => FeatureMeta {
            impact_weight: 1.5,
            complexity_tier: 3.0,
            rationale: "Visual polish / motion (low structural impact for static rendering)",
        },
        "css:at:@font-face" => FeatureMeta {
            impact_weight: 2.5,
            complexity_tier: 2.5,
            rationale: "Custom webfont loading (icons & brand typography)",
        },
        "css:prop:vendor-prefixed" => FeatureMeta {
            impact_weight: 0.5,
            complexity_tier: 3.0,
            rationale: "Legacy vendor-prefixed fallbacks",
        },

        // HTML features
        "html:attr:hidden" => FeatureMeta {
            impact_weight: 4.5,
            complexity_tier: 1.0,
            rationale: "1-line UA rule (`[hidden] { display: none; }`) hides hidden menus/modals",
        },
        "html:tag:<svg>" => FeatureMeta {
            impact_weight: 4.0,
            complexity_tier: 3.0,
            rationale: "Inline UI icons & logos across nearly all modern sites",
        },
        "html:attr:srcset" | "html:tag:<picture>" => FeatureMeta {
            impact_weight: 3.0,
            complexity_tier: 1.5,
            rationale: "Responsive image candidate selection",
        },
        "html:tag:<details>" => FeatureMeta {
            impact_weight: 3.0,
            complexity_tier: 1.5,
            rationale: "Native collapsible disclosures without JS",
        },
        "html:attr:placeholder" | "html:attr:checked" | "html:attr:disabled" => FeatureMeta {
            impact_weight: 3.0,
            complexity_tier: 1.5,
            rationale: "Accurate form control visual state",
        },
        "html:attr:aria-*" | "html:attr:role" | "html:attr:data-*" => FeatureMeta {
            impact_weight: 1.0,
            complexity_tier: 2.0,
            rationale: "Metadata / accessibility attributes (mainly needed for CSS attr selectors & JS)",
        },

        // Layout health
        "layout:health:horizontal-overflow" => FeatureMeta {
            impact_weight: 4.5,
            complexity_tier: 2.0,
            rationale: "Boxes escaping viewport width (table/pre/flex/width resolution bugs)",
        },
        "layout:health:sibling-overlap" => FeatureMeta {
            impact_weight: 4.5,
            complexity_tier: 2.5,
            rationale: "Sibling elements colliding due to missing flex/grid/float/position handling",
        },

        // JS syntax & WebAPI (for planning a hardware-oriented JS engine)
        "js:syntax:const/let" | "js:syntax:arrow-fn" | "js:syntax:template-literal" => {
            FeatureMeta {
                impact_weight: 4.5,
                complexity_tier: 1.5,
                rationale: "Baseline ES6 syntax present in virtually every modern inline script",
            }
        }
        "js:syntax:class" | "js:syntax:spread-rest" | "js:syntax:optional-chaining"
        | "js:syntax:nullish-coalescing" => FeatureMeta {
            impact_weight: 3.5,
            complexity_tier: 2.0,
            rationale: "Common modern ES syntax in production bundles and inline scripts",
        },
        "js:syntax:async/await" | "js:runtime:Promise" => FeatureMeta {
            impact_weight: 4.0,
            complexity_tier: 3.0,
            rationale: "Async microtask queue & Promise resolution (required for `fetch`)",
        },
        "js:runtime:JSON" => FeatureMeta {
            impact_weight: 4.0,
            complexity_tier: 1.5,
            rationale: "Config/state hydration (`JSON.parse`/`JSON.stringify`)",
        },
        "webapi:dom:querySelector"
        | "webapi:dom:getElementById"
        | "webapi:dom:classList"
        | "webapi:events:addEventListener" => FeatureMeta {
            impact_weight: 5.0,
            complexity_tier: 2.0,
            rationale: "Core interactive DOM MVP — maps directly onto SoA `DomArena` + `class_bloom`",
        },
        "webapi:dom:attributes" | "webapi:dom:textContent" | "webapi:dom:createElement"
        | "webapi:dom:tree-mutation" => FeatureMeta {
            impact_weight: 4.5,
            complexity_tier: 2.5,
            rationale: "DOM read/write & incremental arena mutation",
        },
        "webapi:dom:innerHTML" => FeatureMeta {
            impact_weight: 4.0,
            complexity_tier: 2.5,
            rationale: "Fragment HTML parsing into `DomArena`",
        },
        "webapi:net:fetch" | "webapi:timers:setTimeout/Interval" => FeatureMeta {
            impact_weight: 4.5,
            complexity_tier: 2.5,
            rationale: "Async network + event loop timers",
        },
        "webapi:storage:WebStorage" | "webapi:storage:document.cookie" => FeatureMeta {
            impact_weight: 3.5,
            complexity_tier: 1.5,
            rationale: "Theme preferences & session state (often checked on first paint)",
        },
        "webapi:cssom:matchMedia" => FeatureMeta {
            impact_weight: 3.5,
            complexity_tier: 1.5,
            rationale: "Dark-mode and responsive JS checks",
        },
        _ => FeatureMeta {
            impact_weight: 2.0,
            complexity_tier: 2.0,
            rationale: "Observed compatibility gap across audited corpus",
        },
    }
}

impl CorpusAudit {
    /// Aggregates per-page audits and computes the global ROI-ranked feature backlog.
    pub fn from_pages(pages: Vec<PageAudit>) -> Self {
        let mut agg: BTreeMap<String, (usize, usize, Vec<String>)> = BTreeMap::new();

        for page in &pages {
            let short_site = shorten_url(&page.url);
            let mut page_combined: BTreeMap<&str, usize> = BTreeMap::new();

            for (k, &v) in &page.html.feature_hits {
                *page_combined.entry(k.as_str()).or_insert(0) += v;
            }
            for (k, &v) in &page.css.feature_hits {
                *page_combined.entry(k.as_str()).or_insert(0) += v;
            }
            for (k, &v) in &page.layout.feature_hits {
                *page_combined.entry(k.as_str()).or_insert(0) += v;
            }
            for (k, &v) in &page.js.feature_hits {
                *page_combined.entry(k.as_str()).or_insert(0) += v;
            }

            for (feat, hits) in page_combined {
                if hits == 0 {
                    continue;
                }
                let entry = agg.entry(feat.to_string()).or_insert_with(|| (0, 0, Vec::new()));
                entry.0 += 1;
                entry.1 += hits;
                if entry.2.len() < 4 {
                    entry.2.push(short_site.clone());
                }
            }
        }

        let mut ranked: Vec<RankedFeature> = agg
            .into_iter()
            .map(|(feature_id, (sites_affected, total_hits, sample_sites))| {
                let subsystem = subsystem_of(&feature_id);
                let meta = feature_meta(&feature_id);
                let roi_score = (sites_affected as f64
                    * (1.0 + total_hits as f64).log2()
                    * meta.impact_weight)
                    / meta.complexity_tier;
                RankedFeature {
                    feature_id,
                    subsystem,
                    sites_affected,
                    total_hits,
                    impact_weight: meta.impact_weight,
                    complexity_tier: meta.complexity_tier,
                    roi_score,
                    sample_sites,
                    rationale: meta.rationale,
                }
            })
            .collect();

        ranked.sort_by(|a, b| {
            b.roi_score
                .total_cmp(&a.roi_score)
                .then_with(|| b.sites_affected.cmp(&a.sites_affected))
                .then_with(|| b.total_hits.cmp(&a.total_hits))
                .then_with(|| a.feature_id.cmp(&b.feature_id))
        });

        Self { pages, ranked }
    }

    /// Returns the top `n` ranked features for a specific subsystem.
    pub fn top_by_subsystem(&self, subsystem: Subsystem, n: usize) -> Vec<&RankedFeature> {
        self.ranked
            .iter()
            .filter(|f| f.subsystem == subsystem)
            .take(n)
            .collect()
    }
}

fn shorten_url(url: &str) -> String {
    let stripped = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    stripped.trim_end_matches('/').to_string()
}

/// Renders a clean, human-readable Markdown backlog report (`COMPAT_BACKLOG.md`).
pub fn render_markdown_report(audit: &CorpusAudit) -> String {
    let mut md = String::with_capacity(8192);
    let n_pages = audit.pages.len();

    let _ = writeln!(md, "# pbrowser Automated Compatibility & Feature-Gap Backlog");
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "Audited **{n_pages}** page(s). Features are automatically ranked by ROI:"
    );
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "> `ROI = (sites_affected × log2(1 + total_hits) × impact_weight) / complexity_tier`"
    );
    let _ = writeln!(md);

    // 1. Corpus Overview Table
    let _ = writeln!(md, "## 1. Audited Corpus Summary");
    let _ = writeln!(md);
    let _ = writeln!(
        md,
        "| Site | Nodes | CSS Decls (Supported %) | Overflow Boxes | Sibling Overlaps | Scripts (Inline KB) | JS Class |"
    );
    let _ = writeln!(md, "|---|---:|---:|---:|---:|---:|---|");
    for p in &audit.pages {
        let css_pct = if p.css.total_declarations == 0 {
            100.0
        } else {
            (p.css.supported_declarations as f64 / p.css.total_declarations as f64) * 100.0
        };
        let _ = writeln!(
            md,
            "| `{}` | {} | {} ({:.0}%) | {} | {} | {} ({:.1} KB) | {} |",
            shorten_url(&p.url),
            p.html.total_nodes,
            p.css.total_declarations,
            css_pct,
            p.layout.overflow_x_boxes,
            p.layout.sibling_overlap_pairs,
            p.html.script_tags,
            p.html.inline_script_bytes as f64 / 1024.0,
            p.js.js_dependency_class.as_str(),
        );
    }
    let _ = writeln!(md);

    // 2. Global Top 20 Highest-ROI Next Features
    let _ = writeln!(md, "## 2. Global Top 20 Highest-ROI Next Features");
    let _ = writeln!(md);
    write_ranked_table(&mut md, audit.ranked.iter().take(20), n_pages);

    // 3. Per-Subsystem Backlogs
    for (title, sub, limit) in [
        ("3. Top CSS Gaps", Subsystem::Css, 15),
        ("4. Top HTML Gaps", Subsystem::Html, 10),
        ("5. Layout Health Signals", Subsystem::Layout, 5),
        (
            "6. Hardware-Oriented JS Engine MVP — Top ECMAScript Constructs",
            Subsystem::JsSyntax,
            10,
        ),
        (
            "7. Hardware-Oriented JS Engine MVP — Top WebAPI / DOM Surfaces",
            Subsystem::WebApi,
            15,
        ),
    ] {
        let items = audit.top_by_subsystem(sub, limit);
        if items.is_empty() {
            continue;
        }
        let _ = writeln!(md, "## {title}");
        let _ = writeln!(md);
        write_ranked_table(&mut md, items.into_iter(), n_pages);
    }

    md
}

fn write_ranked_table<'a, I>(md: &mut String, items: I, total_sites: usize)
where
    I: Iterator<Item = &'a RankedFeature>,
{
    let _ = writeln!(
        md,
        "| Rank | Feature | Subsystem | Sites | Hits | Impact | Effort | ROI | Rationale |"
    );
    let _ = writeln!(md, "|---:|---|---|---:|---:|---:|---:|---:|---|");
    for (idx, f) in items.enumerate() {
        let _ = writeln!(
            md,
            "| {} | `{}` | {} | {}/{} | {} | {:.1} | {:.1} | **{:.1}** | {} |",
            idx + 1,
            f.feature_id,
            f.subsystem.as_str(),
            f.sites_affected,
            total_sites,
            f.total_hits,
            f.impact_weight,
            f.complexity_tier,
            f.roi_score,
            f.rationale,
        );
    }
    let _ = writeln!(md);
}

/// Renders a compact zero-dependency JSON representation of the corpus audit.
pub fn render_json_report(audit: &CorpusAudit) -> String {
    let mut out = String::with_capacity(4096);
    out.push_str("{\n  \"pages_audited\": ");
    let _ = write!(out, "{}", audit.pages.len());
    out.push_str(",\n  \"ranked_features\": [\n");
    for (i, f) in audit.ranked.iter().enumerate() {
        let comma = if i + 1 < audit.ranked.len() { "," } else { "" };
        let _ = writeln!(
            out,
            "    {{\"feature_id\": \"{}\", \"subsystem\": \"{}\", \"sites_affected\": {}, \"total_hits\": {}, \"impact\": {:.1}, \"complexity\": {:.1}, \"roi_score\": {:.2}}}{}",
            escape_json(&f.feature_id),
            f.subsystem.as_str(),
            f.sites_affected,
            f.total_hits,
            f.impact_weight,
            f.complexity_tier,
            f.roi_score,
            comma,
        );
    }
    out.push_str("  ]\n}\n");
    out
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}
