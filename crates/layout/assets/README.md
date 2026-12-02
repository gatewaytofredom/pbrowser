# Bundled test fonts

`Ahem.ttf` — the Ahem test font (every glyph is a box of known size: ascent 0.8em,
descent 0.2em, most glyphs 1em wide). Copied unmodified from web-platform-tests
(`fonts/Ahem.ttf`, commit f779e426f86117581394b3e45e7fcbbbf9e6d795), distributed under the
WPT 3-Clause BSD license. It is compiled into the binary (`include_bytes!`) so the W3C CSS 2.1
reftests, which select it with `font-family: Ahem`, get exact, font-independent glyph geometry.
