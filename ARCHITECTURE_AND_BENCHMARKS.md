# `pbrowser` — Architecture & Benchmarks

A clean-slate, data-oriented, HTML 4.01 + CSS 2.1 web browser engine written in Rust (~15.4k LOC across 7 workspace crates) with both a headless screenshot/benchmark CLI and an interactive desktop window (`winit` + `softbuffer`).

---

## 1. Crate Architecture & Pipeline

```
URL / HTML
   │
   ▼
crates/net          HTTP/HTTPS (ureq + rustls + gzip), file://, GET/POST forms, PNG/JPEG/GIF decode
   │
   ▼
crates/html         Resilient HTML 4.01 tokenizer & tree builder (void tags, auto-closing, raw text, entities)
   │
   ▼
crates/core-arena   Flat pre-order DFS SoA DomArena, 64-bit class bloom filters, AtomTable interning
   │
   ▼
crates/css          CSS 1/2.1 parser, @media filtering, bloom-accelerated selector matcher, cascade, UA stylesheet
   │
   ▼
crates/layout       Pluggable FormattingContext (BlockFC, InlineFC, PreFC, TableFC), fontdue metrics, hit-testing
   │
   ▼
crates/paint        CPU software rasterizer (Framebuffer, GlyphCache, clip stack, borders, bilinear image blit, PNG)
   │
   ▼
crates/app          Concurrent subresource pipeline, headless CLI (--screenshot / --bench), interactive desktop UI
```

---

## 2. Minimal Data Structures & Memory Layout

Each stage stores only the minimal flat arrays required by downstream stages — zero `Rc`/`RefCell`, zero per-node heap allocations, and zero `strcmp` in selector matching hot loops.

### Stage 1: `core-arena::DomArena` (Flat Pre-Order DFS SoA)

| Array / Field | Element Type | Bytes / Node | Purpose |
|---|---|---:|---|
| `kind` | `NodeKind` (`#[repr(u8)]`) | 1 | `Document`, `Element`, `Text`, `Comment` |
| `tag` | `TagId` (`#[repr(u16)]`) | 2 | 100+ well-known HTML tags + `Unknown` |
| `tag_atom` | `AtomId(u32)` | 4 | Interned lowercase tag name |
| `parent` | `u32` (`NodeId`) | 4 | Parent index (`u32::MAX` for root) |
| `subtree_end` | `u32` | 4 | Exclusive pre-order DFS end index: descendants are `(i+1)..subtree_end[i]` |
| `class_bloom` | `u64` | 8 | 64-bit bloom filter over interned class `AtomId`s |
| `id_atom` | `AtomId(u32)` | 4 | Interned `#id` attribute |
| `text_slice` | `TextSlice { offset: u32, len: u32 }` | 8 | Slice into contiguous `text_arena: Vec<u8>` |
| `attrs_range` | `AttrRange { start: u32, end: u32 }` | 8 | Half-open range into contiguous `attrs: Vec<Attr>` (`12B` each) |
| **Fixed SoA total** | | **43 B/node** | Plus amortized `attrs`, `text_arena`, and `AtomTable` |

- **Pre-order DFS invariant**: `finalize_tree()` guarantees that every node's descendants occupy `(id+1)..subtree_end[id]`, enabling O(degree) direct-child iteration and cache-linear style propagation.
- **No-false-negative bloom invariant**: `class_bloom[i]` is the bitwise OR of `bloom_mask(atom)` for all whitespace-separated classes on element `i`.

### Stage 2: `css::StyleTable` (Split Inherited / Box SoA)

| Struct | Measured Size | Target Limit | Layout |
|---|---:|---:|---|
| `InheritedStyle` (`#[repr(C)]`) | **24 bytes** | `<= 32 bytes` | `font_size: f32`, `line_height: f32`, `color: Color(4B)`, `font_weight: u16`, `border_spacing_qpx: u16`, 8 × 1-byte enums (`font_family`, `font_style`, `text_align`, `text_decoration`, `white_space`, `list_style_type`, `visibility`, `border_collapse`) |
| `BoxStyle` (`#[repr(C)]`) | **56 bytes** | `<= 64 bytes` | 6 × `CompactLength(2B)` sizing, 4 × `CompactLength` margin, 4 × `CompactLength` padding, `[u16; 4]` quarter-px borders, `background_color(4B)`, `border_color(4B)`, `[BorderStyle; 4]`, 6 × 1-byte layout enums, `border_radius: u8`, `opacity: u8` |
| `CompactLength` | **2 bytes** | — | Tagged `u16` encoding `Auto`, `None`, quarter-px (`0..16383.75px`), or percentage |
| `Color` (`#[repr(C)]`) | **4 bytes** | — | `r, g, b, a: u8` |

- Pre-compiled selectors store a 64-bit `required_bloom: u64` mask and `AtomId`s; non-matching elements are rejected in a single bitwise `(elem_bloom & req) != req` check.

### Stage 3: `layout::LayoutArena` & `DisplayList`

- Flat `rects: Vec<[f32; 4]>`, `node_ids: Vec<NodeId>`, and `node_rects: Vec<[f32; 4]>` indexed by `NodeId` for O(1) bounding-box lookup and hit-testing (`HitResult` / `HitKind` for links and form controls).
- Flat `DisplayList = Vec<DrawCmd>` (`FillRect`, `BorderRect`, `DrawText`, `DrawImage`, `DrawLine`, `PushClip`, `PopClip`).
- Four independent formatting contexts implementing `FormattingContext`: `BlockFC`, `InlineFC`, `PreFC`, and `TableFC`.

### Stage 4: `paint::Framebuffer`

- Single contiguous `Vec<u32>` (`0xFF_RR_GG_BB`), `ClipRect` stack with scroll-offset culling, `GlyphCache` keyed by `(FontId, char, size_qpx)` backed by `fontdue`, and PNG output via `png`.

---

## 3. Live Web Benchmarks (`--release`, 1280×900)

Measured with `target/release/pbrowser --bench <url> --width 1280 --height 900`:

| Site | `parse_us` | `style_us` | `layout_us` | `paint_us` | `node_count` | `bytes_per_node` | `bloom_reject_rate` | `content_height` | `display_cmds` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `https://laindex.net/` | 20 µs | 124 µs | 38 µs | 450 µs | 42 | 184.52 B | 0.00%* | 900 px | 17 |
| `https://laindex.net/github-projects/` | 33 µs | 151 µs | 121 µs | 806 µs | 102 | 159.16 B | 0.00%* | 900 px | 77 |
| `https://example.com` | 16 µs | 129 µs | 25 µs | 354 µs | 15 | 360.07 B | 0.00%* | 900 px | 4 |
| `https://news.ycombinator.com` | 525 µs | 410 µs | 608 µs | 1,158 µs | 1,209 | 77.78 B | **97.19%** | 1,214 px | 429 |
| `https://lite.duckduckgo.com/lite/` | 31 µs | 192 µs | 19 µs | 445 µs | 67 | 148.13 B | **96.43%** | 908 px | 8 |
| `https://en.wikipedia.org/wiki/Serial_Experiments_Lain` | 4,536 µs | 6,154 µs | 4,931 µs | 701 µs | 8,611 | 146.22 B | **99.05%** | 15,481 px | 3,310 |

*\* `laindex.net` and `example.com` have zero class-based author CSS selectors, so `bloom_checks == 0`.*
*Note: `bytes_per_node` includes the fixed `CommonAtoms` table (~3.5 KB), which dominates tiny 15-node pages and amortizes to **77.8–146.2 B/node** on real-world pages.*

Key performance takeaways:
- Full parse + style + layout + paint for **Hacker News** (1,209 nodes) completes in **2.7 ms**.
- Full parse + style + layout + paint for **Wikipedia: Serial Experiments Lain** (8,611 nodes, 15,481 px tall) completes in **16.3 ms** (< 1 frame at 60 FPS), with **99.05%** of class-selector checks eliminated by the 64-bit bloom filter.

---

## 4. Visual Audit Findings & Fixes

All 6 live URLs were rendered headlessly at `1280×900` and visually inspected across two audit passes:

1. **`laindex.net/github-projects/` — `<pre>` right-edge clipping (Fixed in `crates/css/src/ua.rs`)**
   - *Symptom*: Long repository descriptions inside `<pre>` clipped slightly at the right edge of 1280px.
   - *Root cause*: UA stylesheet set `font-family: monospace` on `pre` without the standard browser default `font-size: 13px` (inheriting `16px`).
   - *Fix*: Added `font-size: 13px` to `pre` and `code, kbd, samp, tt, var`. All lines now fit cleanly with right margin.

2. **`news.ycombinator.com` — flush-left `#hnmain` table & centered story titles (Fixed in `crates/css/src/ua.rs` & `crates/layout/src/table.rs`)**
   - *Symptom*: HN's `<center><table id="hnmain" width="85%">` rendered flush-left while all story titles and subtexts inherited `text-align: center`.
   - *Root cause*: UA stylesheet did not reset `text-align: left` on `table`, and `TableFC` did not horizontally center tables whose parent is `<center>`.
   - *Fix*: Added `text-align: left` to `table` in `UA_STYLESHEET` and centered `<center>`-parented tables in `TableFC`. HN now renders centered with left-aligned stories and right-aligned ranks.

3. **`en.wikipedia.org/wiki/Serial_Experiments_Lain` — clamped `content_height=900` & hidden checkbox boxes (Fixed in `crates/layout/src/lib.rs`, `controls.rs`, `fc.rs`, `block.rs`)**
   - *Symptom*: `content_height` was clamped to `900px` (breaking scrolling and `--full-page`), and Vector-2022 hidden dropdown `<input type="checkbox">` elements (`opacity: 0; width: 100%`) drew giant black-bordered boxes across the top of the page.
   - *Root cause*: `content_height` was derived only from the root element's `border_box` (clamped by Wikipedia's `html, body { height: 100%; }`), and `paint_form_control` still emitted opaque borders when `style.opacity == 0`.
   - *Fix*: Computed `content_height` as the max bottom across all laid-out `arena.rects` (restoring `15,481 px`), and skipped painting controls/decorations when `style.opacity == 0`.

4. **`example.com` — `light-dark(#eee, #222)` background color (Fixed in `crates/css/src/color.rs`)**
   - *Symptom*: Page rendered with fallback `#ffffff` instead of `#eeeeee`.
   - *Fix*: Added `light-dark(light, dark)` color parsing selecting the light-scheme color.

---

## 5. Verification Summary

- `cargo test --workspace`: **37/37 passed** (33 unit tests + 4 cross-stage integration tests in `crates/app/tests/integration.rs`).
- `cargo clippy --workspace -- -D warnings`: **0 warnings**.
- `.gitignore` excludes `AGENTS.md`, `CLAUDE.md`, `/target`, and image artifacts; repository is clean and unpushed.
