# pbrowser

An experimental, AI-developed web browser built from scratch in Rust.

`pbrowser` implements its own HTML parser, CSS style system, layout engine (block, inline, floats, flexbox, grid, and tables), software renderer with SVG support, networking, and JavaScript bridge. It is a research and engineering project—not a daily-driver replacement for Chrome or Firefox.

## Test Results

All tests are run with zero crashes and zero timeouts against imported conformance suites and local real-site parity checks:

| Suite | Passing | Total | Pass Rate |
|---|---:|---:|---:|
| Local real-site parity (`tests/reftests/sites`) | 24 | 24 | **100.0%** |
| Local Wikipedia parity (`tests/reftests/wikipedia`) | 7 | 7 | **100.0%** |
| WPT CSS 2.1 (`wpt-css2`) | 3,397 | 6,027 | **56.4%** |
| Mozilla (`mozilla`) | 1,048 | 2,733 | **38.3%** |
| WPT CSS Modern (`wpt-css-modern`) | 930 | 2,485 | **37.4%** |
| Ladybird (`ladybird`) | 1,462 | 4,453 | **32.8%** |
| **External Suites Total** | **6,837** | **15,698** | **43.5%** |

## Screenshots (1280×900)

An honest look at how `pbrowser` renders live websites today:

### Good: The Rust Programming Language Book
Clean sidebar, icons, typography, code spans, and callout box.
![The Rust Book rendered in pbrowser](docs/screenshots/rust_book.png)

### Average: GitHub (`rust-lang/rust`)
Header, tabs, buttons, file tree, and sidebar render cleanly, while the file-table commit columns remain gray skeleton placeholders where JS hydration didn't complete.
![GitHub rust-lang/rust rendered in pbrowser](docs/screenshots/github_rust.png)

### Poor but Functional: Wikipedia Portal (`wikipedia.org`)
Core content and links are usable, but missing CJK/RTL glyph shaping, overlapping footer icons, and an oversized overlay banner show where layout and text-shaping gaps remain.
![Wikipedia portal rendered in pbrowser](docs/screenshots/wiki_portal.png)

## Building and Running

```bash
# Build and open a URL
cargo run --release -- https://doc.rust-lang.org/book/

# Take a screenshot
cargo run --release -- --screenshot https://example.com out.png --width 1280 --height 900

# Run unit & integration tests
cargo test --workspace

# Run local reftests
./target/release/pbrowser --reftest tests/reftests/sites
./target/release/pbrowser --reftest tests/reftests/wikipedia
```

To run the external conformance suites, import them first using `tools/import_reftests.py` (see `tests/external/MANIFEST.md`).
