//! Browser User-Agent (UA) default stylesheet covering HTML 4.01 & modern HTML elements.

/// Standard browser User-Agent stylesheet applied at lowest cascade origin.
pub const UA_STYLESHEET: &str = r#"
head, title, meta, link, style, script, base, template, param, source, track, col, colgroup, area, datalist {
    display: none;
}

html, body {
    display: block;
}

html {
    font-size: 16px;
    color: #000000;
    background-color: #ffffff;
    font-family: serif;
}

body {
    margin: 8px;
}

div, p, header, footer, main, nav, section, article, aside, address, figure, figcaption,
details, summary, form, fieldset, legend, dl, dt, dd, menu, center, dialog, noscript {
    display: block;
}

p, dl {
    margin-top: 1em;
    margin-bottom: 1em;
}

dd {
    margin-left: 40px;
}

h1, h2, h3, h4, h5, h6 {
    display: block;
    font-weight: bold;
}

h1 {
    font-size: 2em;
    margin-top: 0.67em;
    margin-bottom: 0.67em;
}

h2 {
    font-size: 1.5em;
    margin-top: 0.83em;
    margin-bottom: 0.83em;
}

h3 {
    font-size: 1.17em;
    margin-top: 1em;
    margin-bottom: 1em;
}

h4 {
    font-size: 1em;
    margin-top: 1.33em;
    margin-bottom: 1.33em;
}

h5 {
    font-size: 0.83em;
    margin-top: 1.67em;
    margin-bottom: 1.67em;
}

h6 {
    font-size: 0.67em;
    margin-top: 2.33em;
    margin-bottom: 2.33em;
}

blockquote {
    display: block;
    margin-top: 1em;
    margin-bottom: 1em;
    margin-left: 40px;
    margin-right: 40px;
}

pre {
    display: block;
    font-family: monospace;
    font-size: 13px;
    white-space: pre;
    margin-top: 1em;
    margin-bottom: 1em;
}

code, kbd, samp, tt, var {
    font-family: monospace;
    font-size: 13px;
}

ul, ol {
    display: block;
    margin-top: 1em;
    margin-bottom: 1em;
    padding-left: 40px;
}

ul {
    list-style-type: disc;
}

ol {
    list-style-type: decimal;
}

li {
    display: list-item;
}

table {
    display: table;
    border-collapse: separate;
    border-spacing: 2px;
    box-sizing: border-box;
    text-align: left;
}

caption {
    display: block;
    text-align: center;
}

thead {
    display: table-header-group;
    vertical-align: middle;
}

tbody {
    display: table-row-group;
    vertical-align: middle;
}

tfoot {
    display: table-footer-group;
    vertical-align: middle;
}

tr {
    display: table-row;
    vertical-align: middle;
}

td, th {
    display: table-cell;
    vertical-align: middle;
    padding: 1px;
}

th {
    font-weight: bold;
    text-align: center;
}

a:link {
    color: #0000ee;
    text-decoration: underline;
}

b, strong {
    font-weight: bold;
}

i, em, cite, dfn, var, address {
    font-style: italic;
}

u, ins {
    text-decoration: underline;
}

/* Intentional: a dotted bottom border (painted at the border-box bottom) rather than a dotted
   text-decoration underline. It costs no InheritedStyle bytes, matches the long-standing UA
   convention, and is cleanly cancelled by legacy `abbr, acronym { border: 0; }` resets. */
abbr[title], acronym[title] {
    border-bottom: 1px dotted;
}

s, strike, del {
    text-decoration: line-through;
}

small {
    font-size: smaller;
}

big {
    font-size: larger;
}

sub {
    font-size: smaller;
    vertical-align: sub;
}

sup {
    font-size: smaller;
    vertical-align: super;
}

center {
    text-align: center;
}

center > table {
    margin-left: auto;
    margin-right: auto;
}

hr {
    display: block;
    margin-top: 0.5em;
    margin-bottom: 0.5em;
    border-top: 1px solid #808080;
    height: 0px;
}

img {
    display: inline-block;
}

input, button, select, textarea {
    display: inline-block;
    font-family: sans-serif;
    font-size: 13.333px;
    color: #000000;
    background-color: #ffffff;
    border: 1px solid #767676;
    padding: 2px 6px;
    box-sizing: border-box;
}

button, input[type="submit"], input[type="button"], input[type="reset"] {
    background-color: #efefef;
    text-align: center;
    padding: 3px 10px;
}

input[type="checkbox"], input[type="radio"] {
    background-color: transparent;
    border: none;
    padding: 0;
}

button:disabled, input:disabled, select:disabled, textarea:disabled {
    color: #6d6d6d;
    background-color: #efefef;
    border-color: #b8b8b8;
}

input[type="hidden"] {
    display: none;
}

textarea {
    white-space: pre-wrap;
    font-family: monospace;
}

[hidden] {
    display: none;
}

dialog:not([open]) {
    display: none;
}

details:not([open]) > :not(summary) {
    display: none;
}

svg {
    display: inline-block;
    overflow: hidden;
}

svg path, svg g, svg circle, svg rect, svg line, svg polyline, svg polygon,
svg ellipse, svg text, svg tspan, svg textpath, svg pattern, svg marker, svg filter,
svg switch, svg image, svg style, svg foreignobject, svg animate, svg animatetransform, svg set,
svg defs, svg clippath, svg lineargradient, svg radialgradient, svg stop,
svg mask, svg symbol, svg use, svg title, svg desc, svg metadata {
    display: none;
}
"#;
