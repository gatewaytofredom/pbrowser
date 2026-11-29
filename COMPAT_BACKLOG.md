# pbrowser Automated Compatibility & Feature-Gap Backlog

Audited **9** page(s). Features are automatically ranked by ROI:

> `ROI = (sites_affected × log2(1 + total_hits) × impact_weight) / complexity_tier`

## 1. Audited Corpus Summary

| Site | Nodes | CSS Decls (Supported %) | Overflow Boxes | Sibling Overlaps | Scripts (Inline KB) | JS Class |
|---|---:|---:|---:|---:|---:|---|
| `laindex.net` | 42 | 0 (100%) | 0 | 0 | 1 (0.0 KB) | SSR + Progressive JS |
| `example.com` | 15 | 7 (86%) | 0 | 0 | 1 (0.0 KB) | SSR + Progressive JS |
| `textfiles.com` | 331 | 12 (100%) | 0 | 0 | 0 (0.0 KB) | Static (No JS) |
| `news.ycombinator.com` | 1209 | 220 (88%) | 0 | 0 | 1 (0.0 KB) | SSR + Progressive JS |
| `lobste.rs` | 2212 | 953 (85%) | 0 | 1 | 2 (0.2 KB) | SSR + Progressive JS |
| `lite.duckduckgo.com/lite` | 67 | 75 (77%) | 0 | 0 | 0 (0.0 KB) | Static (No JS) |
| `en.wikipedia.org/wiki/Main_Page` | 4010 | 3009 (76%) | 30 | 24 | 5 (6.7 KB) | SSR + Progressive JS |
| `en.wikipedia.org/wiki/Serial_Experiments_Lain` | 8611 | 3420 (77%) | 7 | 163 | 5 (11.2 KB) | SSR + Progressive JS |
| `doc.rust-lang.org/book` | 407 | 918 (86%) | 0 | 0 | 14 (2.2 KB) | SSR + Progressive JS |

## 2. Global Top 20 Highest-ROI Next Features

| Rank | Feature | Subsystem | Sites | Hits | Impact | Effort | ROI | Rationale |
|---:|---|---|---:|---:|---:|---:|---:|---|
| 1 | `css:sel:::after` | CSS | 4/9 | 179 | 3.5 | 2.0 | **52.4** | Generates separators (` · `), quotes, counters, and clearfixes |
| 2 | `css:sel:::before` | CSS | 4/9 | 152 | 3.5 | 2.0 | **50.8** | Generates separators (` · `), quotes, counters, and clearfixes |
| 3 | `layout:health:sibling-overlap` | Layout | 3/9 | 188 | 4.5 | 2.5 | **40.8** | Sibling elements colliding due to missing flex/grid/float/position handling |
| 4 | `css:prop:cursor` | CSS | 6/9 | 53 | 2.0 | 2.0 | **34.5** | Observed compatibility gap across audited corpus |
| 5 | `html:attr:srcset` | HTML | 3/9 | 53 | 3.0 | 1.5 | **34.5** | Responsive image candidate selection |
| 6 | `css:prop:z-index` | CSS | 4/9 | 48 | 3.0 | 2.0 | **33.7** | Stacking order for positioned overlays |
| 7 | `css:prop:background-image/pos/size` | CSS | 4/9 | 138 | 2.5 | 2.5 | **28.5** | Decorative backgrounds, icons, and gradients |
| 8 | `css:at:@supports` | CSS | 2/9 | 136 | 3.0 | 1.5 | **28.4** | Modern CSS cascade layering & feature queries |
| 9 | `css:prop:content` | CSS | 4/9 | 127 | 2.0 | 2.0 | **28.0** | Observed compatibility gap across audited corpus |
| 10 | `css:prop:outline` | CSS | 5/9 | 29 | 2.0 | 2.0 | **24.5** | Observed compatibility gap across audited corpus |
| 11 | `css:sel::where()` | CSS | 2/9 | 36 | 3.5 | 1.5 | **24.3** | Common structural/state selectors (zebra striping, CSS-only dropdowns) |
| 12 | `layout:health:horizontal-overflow` | Layout | 2/9 | 37 | 4.5 | 2.0 | **23.6** | Boxes escaping viewport width (table/pre/flex/width resolution bugs) |
| 13 | `css:prop:clear` | CSS | 4/9 | 58 | 2.0 | 2.0 | **23.5** | Observed compatibility gap across audited corpus |
| 14 | `css:prop:filter` | CSS | 4/9 | 47 | 2.0 | 2.0 | **22.3** | Observed compatibility gap across audited corpus |
| 15 | `css:prop:overflow-wrap` | CSS | 5/9 | 20 | 2.0 | 2.0 | **22.0** | Observed compatibility gap across audited corpus |
| 16 | `html:attr:data-*` | HTML | 4/9 | 1916 | 1.0 | 2.0 | **21.8** | Metadata / accessibility attributes (mainly needed for CSS attr selectors & JS) |
| 17 | `css:sel::is()` | CSS | 3/9 | 7 | 3.5 | 1.5 | **21.0** | Common structural/state selectors (zebra striping, CSS-only dropdowns) |
| 18 | `css:position:fixed` | CSS | 4/9 | 11 | 3.5 | 2.5 | **20.1** | Persistent navbars and sticky table/section headers |
| 19 | `css:prop:color-scheme` | CSS | 5/9 | 15 | 2.0 | 2.0 | **20.0** | Observed compatibility gap across audited corpus |
| 20 | `css:prop:box-alignment` | CSS | 4/9 | 7 | 5.0 | 3.0 | **20.0** | Primary modern horizontal nav/header/card layout primitive (1D flex) |

## 3. Top CSS Gaps

| Rank | Feature | Subsystem | Sites | Hits | Impact | Effort | ROI | Rationale |
|---:|---|---|---:|---:|---:|---:|---:|---|
| 1 | `css:sel:::after` | CSS | 4/9 | 179 | 3.5 | 2.0 | **52.4** | Generates separators (` · `), quotes, counters, and clearfixes |
| 2 | `css:sel:::before` | CSS | 4/9 | 152 | 3.5 | 2.0 | **50.8** | Generates separators (` · `), quotes, counters, and clearfixes |
| 3 | `css:prop:cursor` | CSS | 6/9 | 53 | 2.0 | 2.0 | **34.5** | Observed compatibility gap across audited corpus |
| 4 | `css:prop:z-index` | CSS | 4/9 | 48 | 3.0 | 2.0 | **33.7** | Stacking order for positioned overlays |
| 5 | `css:prop:background-image/pos/size` | CSS | 4/9 | 138 | 2.5 | 2.5 | **28.5** | Decorative backgrounds, icons, and gradients |
| 6 | `css:at:@supports` | CSS | 2/9 | 136 | 3.0 | 1.5 | **28.4** | Modern CSS cascade layering & feature queries |
| 7 | `css:prop:content` | CSS | 4/9 | 127 | 2.0 | 2.0 | **28.0** | Observed compatibility gap across audited corpus |
| 8 | `css:prop:outline` | CSS | 5/9 | 29 | 2.0 | 2.0 | **24.5** | Observed compatibility gap across audited corpus |
| 9 | `css:sel::where()` | CSS | 2/9 | 36 | 3.5 | 1.5 | **24.3** | Common structural/state selectors (zebra striping, CSS-only dropdowns) |
| 10 | `css:prop:clear` | CSS | 4/9 | 58 | 2.0 | 2.0 | **23.5** | Observed compatibility gap across audited corpus |
| 11 | `css:prop:filter` | CSS | 4/9 | 47 | 2.0 | 2.0 | **22.3** | Observed compatibility gap across audited corpus |
| 12 | `css:prop:overflow-wrap` | CSS | 5/9 | 20 | 2.0 | 2.0 | **22.0** | Observed compatibility gap across audited corpus |
| 13 | `css:sel::is()` | CSS | 3/9 | 7 | 3.5 | 1.5 | **21.0** | Common structural/state selectors (zebra striping, CSS-only dropdowns) |
| 14 | `css:position:fixed` | CSS | 4/9 | 11 | 3.5 | 2.5 | **20.1** | Persistent navbars and sticky table/section headers |
| 15 | `css:prop:color-scheme` | CSS | 5/9 | 15 | 2.0 | 2.0 | **20.0** | Observed compatibility gap across audited corpus |

## 4. Top HTML Gaps

| Rank | Feature | Subsystem | Sites | Hits | Impact | Effort | ROI | Rationale |
|---:|---|---|---:|---:|---:|---:|---:|---|
| 1 | `html:attr:srcset` | HTML | 3/9 | 53 | 3.0 | 1.5 | **34.5** | Responsive image candidate selection |
| 2 | `html:attr:data-*` | HTML | 4/9 | 1916 | 1.0 | 2.0 | **21.8** | Metadata / accessibility attributes (mainly needed for CSS attr selectors & JS) |
| 3 | `html:attr:loading` | HTML | 3/9 | 59 | 2.0 | 2.0 | **17.7** | Observed compatibility gap across audited corpus |
| 4 | `html:attr:tabindex` | HTML | 3/9 | 45 | 2.0 | 2.0 | **16.6** | Observed compatibility gap across audited corpus |
| 5 | `html:attr:aria-*` | HTML | 4/9 | 290 | 1.0 | 2.0 | **16.4** | Metadata / accessibility attributes (mainly needed for CSS attr selectors & JS) |
| 6 | `html:attr:placeholder` | HTML | 3/9 | 5 | 3.0 | 1.5 | **15.5** | Accurate form control visual state |
| 7 | `html:tag:<svg>` | HTML | 2/9 | 14 | 4.0 | 3.0 | **10.4** | Inline UI icons & logos across nearly all modern sites |
| 8 | `html:attr:dir` | HTML | 3/9 | 9 | 2.0 | 2.0 | **10.0** | Observed compatibility gap across audited corpus |
| 9 | `html:tag:<picture>` | HTML | 2/9 | 4 | 3.0 | 1.5 | **9.3** | Responsive image candidate selection |
| 10 | `html:tag:<details>` | HTML | 1/9 | 24 | 3.0 | 1.5 | **9.3** | Native collapsible disclosures without JS |

## 5. Layout Health Signals

| Rank | Feature | Subsystem | Sites | Hits | Impact | Effort | ROI | Rationale |
|---:|---|---|---:|---:|---:|---:|---:|---|
| 1 | `layout:health:sibling-overlap` | Layout | 3/9 | 188 | 4.5 | 2.5 | **40.8** | Sibling elements colliding due to missing flex/grid/float/position handling |
| 2 | `layout:health:horizontal-overflow` | Layout | 2/9 | 37 | 4.5 | 2.0 | **23.6** | Boxes escaping viewport width (table/pre/flex/width resolution bugs) |

## 6. Hardware-Oriented JS Engine MVP — Top ECMAScript Constructs

| Rank | Feature | Subsystem | Sites | Hits | Impact | Effort | ROI | Rationale |
|---:|---|---|---:|---:|---:|---:|---:|---|
| 1 | `js:syntax:const/let` | JS-Syntax | 1/9 | 10 | 4.5 | 1.5 | **10.4** | Baseline ES6 syntax present in virtually every modern inline script |
| 2 | `js:runtime:RegExp` | JS-Syntax | 2/9 | 2 | 2.0 | 2.0 | **3.2** | Observed compatibility gap across audited corpus |

## 7. Hardware-Oriented JS Engine MVP — Top WebAPI / DOM Surfaces

| Rank | Feature | Subsystem | Sites | Hits | Impact | Effort | ROI | Rationale |
|---:|---|---|---:|---:|---:|---:|---:|---|
| 1 | `webapi:storage:document.cookie` | WebAPI | 2/9 | 8 | 3.5 | 1.5 | **14.8** | Theme preferences & session state (often checked on first paint) |
| 2 | `webapi:storage:WebStorage` | WebAPI | 1/9 | 6 | 3.5 | 1.5 | **6.6** | Theme preferences & session state (often checked on first paint) |
| 3 | `webapi:dom:documentElement` | WebAPI | 3/9 | 3 | 2.0 | 2.0 | **6.0** | Observed compatibility gap across audited corpus |
| 4 | `webapi:dom:classList` | WebAPI | 1/9 | 4 | 5.0 | 2.0 | **5.8** | Core interactive DOM MVP — maps directly onto SoA `DomArena` + `class_bloom` |
| 5 | `webapi:dom:getElementById` | WebAPI | 1/9 | 3 | 5.0 | 2.0 | **5.0** | Core interactive DOM MVP — maps directly onto SoA `DomArena` + `class_bloom` |
| 6 | `webapi:dom:attributes` | WebAPI | 1/9 | 3 | 4.5 | 2.5 | **3.6** | DOM read/write & incremental arena mutation |
| 7 | `webapi:dom:querySelector` | WebAPI | 1/9 | 1 | 5.0 | 2.0 | **2.5** | Core interactive DOM MVP — maps directly onto SoA `DomArena` + `class_bloom` |
| 8 | `webapi:cssom:matchMedia` | WebAPI | 1/9 | 1 | 3.5 | 1.5 | **2.3** | Dark-mode and responsive JS checks |
| 9 | `webapi:layout:geometry-read` | WebAPI | 1/9 | 1 | 2.0 | 2.0 | **1.0** | Observed compatibility gap across audited corpus |

