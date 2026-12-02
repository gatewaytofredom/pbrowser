#!/usr/bin/env python3
"""Fetch and import external reftest suites into tests/external/ (git-ignored).

Upstreams are fetched as shallow, blob-less, sparse git checkouts into tests/external/.src/
pinned to the commits recorded in tests/external/MANIFEST.md (or the latest commit with
--update-pins). Imported suites are written to tests/external/<suite>/ in a layout the
`pbrowser --reftest` runner understands directly:

  wpt-css2      W3C CSS 2.1 test suite (web-platform-tests css/CSS2), WPT root layout kept;
                root-relative URLs (/fonts/..., /css/support/...) rewritten to relative ones.
  ladybird      Ladybird Tests/LibWeb/Ref (input/ + expected/ + data/), copied as-is.
  mozilla       Selected Mozilla layout/reftests directories. Each `==`/`!=` entry of the
                reftest.list manifests becomes a copy of the test with an injected
                <link rel=match|mismatch> (and <meta name=fuzzy> for unconditional fuzzy()).
                Entries Firefox itself marks failing/random/skipped, or that need prefs,
                HTTP, query strings or non-reftest modes, are not imported.

Usage:  python3 -I tools/import_reftests.py [--suite NAME ...] [--update-pins]
"""

import argparse
import os
import re
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXT = os.path.join(ROOT, "tests", "external")
SRC = os.path.join(EXT, ".src")
MANIFEST = os.path.join(EXT, "MANIFEST.md")

UPSTREAMS = {
    "wpt": {
        "url": "https://github.com/web-platform-tests/wpt.git",
        "license": "BSD-3-Clause (LICENSE.md)",
        "sparse": ["/css/CSS2/", "/css/css-flexbox/", "/css/css-position/",
                   "/css/css-backgrounds/", "/css/css-display/", "/css/css-sizing/",
                   "/css/css-overflow/", "/css/css-tables/",
                   "/css/support/", "/fonts/", "/images/",
                   "/resources/testharness.js", "/resources/testharnessreport.js",
                   "/docs/writing-tests/reftests.md", "/LICENSE.md"],
    },
    "ladybird": {
        "url": "https://github.com/LadybirdBrowser/ladybird.git",
        "license": "BSD-2-Clause (LICENSE)",
        "sparse": ["/Tests/LibWeb/Ref/", "/LICENSE"],
    },
    "mozilla": {
        "url": "https://github.com/mozilla-firefox/firefox.git",
        "license": "MPL-2.0 (per-file headers; https://mozilla.org/MPL/2.0/)",
        "sparse": ["/layout/reftests/floats/", "/layout/reftests/block-inside-inline/",
                   "/layout/reftests/table-width/", "/layout/reftests/table-bordercollapse/",
                   "/layout/reftests/margin-collapsing/", "/layout/reftests/line-breaking/",
                   "/layout/reftests/box/", "/layout/reftests/abs-pos/",
                   "/layout/reftests/inline-borderpadding/", "/layout/reftests/text/",
                   "/layout/reftests/z-index/", "/layout/reftests/flexbox/",
                   "/layout/reftests/css-grid/", "/layout/reftests/border-radius/",
                   "/layout/reftests/backgrounds/", "/layout/reftests/position-sticky/",
                   "/layout/reftests/box-sizing/", "/layout/reftests/css-display/",
                   "/layout/reftests/fonts/Ahem.ttf"],
    },
}

TEXT_EXT = (".html", ".htm", ".xht", ".xhtml", ".css", ".svg", ".xml", ".js")


def run(cmd, cwd=None):
    return subprocess.run(cmd, cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


def read_pins():
    pins = {}
    if os.path.exists(MANIFEST):
        for line in open(MANIFEST, encoding="utf-8"):
            m = re.match(r"\|\s*`?(\w+)`?\s*\|\s*\S+\s*\|\s*`([0-9a-f]{40})`", line)
            if m:
                pins[m.group(1)] = m.group(2)
    return pins


def fetch(name, pin):
    spec = UPSTREAMS[name]
    dest = os.path.join(SRC, name)
    if not os.path.isdir(os.path.join(dest, ".git")):
        os.makedirs(SRC, exist_ok=True)
        run(["git", "clone", "-q", "--filter=blob:none", "--no-checkout", "--depth", "1",
             spec["url"], dest])
    run(["git", "sparse-checkout", "set", "--no-cone", *spec["sparse"]], cwd=dest)
    if pin:
        head = run(["git", "rev-parse", "HEAD"], cwd=dest) if os.path.exists(os.path.join(dest, ".git", "HEAD")) else ""
        if head != pin:
            run(["git", "fetch", "-q", "--depth", "1", "--filter=blob:none", "origin", pin], cwd=dest)
        run(["git", "checkout", "-q", pin], cwd=dest)
    else:
        run(["git", "fetch", "-q", "--depth", "1", "--filter=blob:none", "origin", "HEAD"], cwd=dest)
        run(["git", "checkout", "-q", "FETCH_HEAD"], cwd=dest)
    return run(["git", "rev-parse", "HEAD"], cwd=dest)


def fresh_dir(path):
    if os.path.isdir(path):
        shutil.rmtree(path)
    os.makedirs(path)


# ------------------------------------------------------------------------------------------
# WPT css/CSS2
# ------------------------------------------------------------------------------------------

ROOT_REL = re.compile(
    r"""(?P<pre>(?:\b(?:href|src)\s*=\s*["']|url\(\s*["']?|@import\s+["']))/(?!/)""",
    re.IGNORECASE)


def import_wpt_tree(out_name, css_subdirs):
    src = os.path.join(SRC, "wpt")
    out = os.path.join(EXT, out_name)
    fresh_dir(out)
    for sub in (*css_subdirs, "css/support", "fonts", "images", "resources", "docs", "LICENSE.md"):
        s = os.path.join(src, sub)
        d = os.path.join(out, sub)
        if os.path.isdir(s):
            shutil.copytree(s, d)
        elif os.path.isfile(s):
            os.makedirs(os.path.dirname(d), exist_ok=True)
            shutil.copy2(s, d)
    rewritten = 0
    for dirpath, _, files in os.walk(out):
        prefix = os.path.relpath(out, dirpath).replace(os.sep, "/") + "/"
        for f in files:
            if not f.lower().endswith(TEXT_EXT):
                continue
            p = os.path.join(dirpath, f)
            try:
                text = open(p, encoding="utf-8").read()
            except UnicodeDecodeError:
                continue
            new = ROOT_REL.sub(lambda m: m.group("pre") + prefix, text)
            if new != text:
                open(p, "w", encoding="utf-8").write(new)
                rewritten += 1
    label = ", ".join(css_subdirs)
    return f"{label} + support files; {rewritten} files had root-relative URLs rewritten"


def import_wpt():
    return import_wpt_tree("wpt-css2", ("css/CSS2",))


def import_wpt_modern():
    return import_wpt_tree(
        "wpt-css-modern",
        (
            "css/css-flexbox",
            "css/css-position",
            "css/css-backgrounds",
            "css/css-display",
            "css/css-sizing",
            "css/css-overflow",
            "css/css-tables",
        ),
    )


# ------------------------------------------------------------------------------------------
# Ladybird
# ------------------------------------------------------------------------------------------

def import_ladybird():
    src = os.path.join(SRC, "ladybird", "Tests", "LibWeb", "Ref")
    out = os.path.join(EXT, "ladybird")
    fresh_dir(out)
    for sub in os.listdir(src):
        s = os.path.join(src, sub)
        if os.path.isdir(s):
            shutil.copytree(s, os.path.join(out, sub))
    lic = os.path.join(SRC, "ladybird", "LICENSE")
    if os.path.isfile(lic):
        shutil.copy2(lic, os.path.join(out, "LICENSE"))
    return "Tests/LibWeb/Ref (input/, expected/, data/)"


# ------------------------------------------------------------------------------------------
# Mozilla layout/reftests
# ------------------------------------------------------------------------------------------

SKIP_ANNOT = re.compile(r"^(fails|random|skip|silentfail|needs-focus|asserts|slow|pref|test-pref|ref-pref|HTTP|require-or|load|script|print)\b")
FUZZY = re.compile(r"^fuzzy\((\d+)-?(\d+)?,\s*(\d+)-?(\d+)?\)$")


def inject(html, links, fuzzy):
    tags = "".join(f'<link rel="{rel}" href="{href}">' for rel, href in links)
    if fuzzy:
        tags += f'<meta name="fuzzy" content="maxDifference={fuzzy[0]};totalPixels={fuzzy[1]}">'
    m = re.search(r"<head[^>]*>", html, re.IGNORECASE)
    if m:
        return html[:m.end()] + tags + html[m.end():]
    m = re.search(r"<html[^>]*>", html, re.IGNORECASE)
    if m:
        return html[:m.end()] + tags + html[m.end():]
    m = re.search(r"<!doctype[^>]*>", html, re.IGNORECASE)
    if m:
        return html[:m.end()] + tags + html[m.end():]
    return tags + html


def parse_reftest_list(path, base, entries, seen):
    path = os.path.normpath(path)
    if path in seen or not os.path.isfile(path):
        return
    seen.add(path)
    d = os.path.dirname(path)
    for raw in open(path, encoding="utf-8", errors="replace"):
        line = raw.split("#", 1)[0].strip()
        if not line or line.startswith("defaults"):
            continue
        toks = line.split()
        if "include" in toks:
            i = toks.index("include")
            if i + 1 < len(toks) and all(not SKIP_ANNOT.match(t) for t in toks[:i]):
                parse_reftest_list(os.path.join(d, toks[i + 1]), base, entries, seen)
            continue
        op_idx = next((i for i, t in enumerate(toks) if t in ("==", "!=")), None)
        if op_idx is None or op_idx + 2 >= len(toks):
            continue  # not a reftest entry, or missing test/reference operands
        annots, op = toks[:op_idx], toks[op_idx]
        test, ref = toks[op_idx + 1], toks[op_idx + 2]
        if any(SKIP_ANNOT.match(a) for a in annots):
            continue
        if any(c in test + ref for c in "?#") or "://" in test + ref or test.startswith("data:") or ref.startswith("data:"):
            continue
        fuzzy = None
        for a in annots:
            m = FUZZY.match(a)
            if m:
                fuzzy = (f"{m.group(1)}-{m.group(2) or m.group(1)}", f"{m.group(3)}-{m.group(4) or m.group(3)}")
        t_abs, r_abs = os.path.join(d, test), os.path.join(d, ref)
        if os.path.isfile(t_abs) and os.path.isfile(r_abs):
            entries.append((t_abs, r_abs, "match" if op == "==" else "mismatch", fuzzy))


def import_mozilla():
    src = os.path.join(SRC, "mozilla", "layout", "reftests")
    out = os.path.join(EXT, "mozilla")
    fresh_dir(out)
    # Copy the selected directories verbatim (tests, references and support files)...
    for sub in sorted(os.listdir(src)):
        s = os.path.join(src, sub)
        if os.path.isdir(s):
            shutil.copytree(s, os.path.join(out, sub))
    fonts = os.path.join(src, "fonts")
    if os.path.isdir(fonts):
        shutil.copytree(fonts, os.path.join(out, "fonts"), dirs_exist_ok=True)
    # ...then turn each imported manifest entry into a self-describing test copy.
    entries = []
    seen = set()
    for sub in sorted(os.listdir(src)):
        parse_reftest_list(os.path.join(src, sub, "reftest.list"), src, entries, seen)
    counts = {}
    made = 0
    for t_abs, r_abs, rel, fuzzy in entries:
        t_rel = os.path.relpath(t_abs, src)
        stem, ext = os.path.splitext(t_rel)
        counts[t_rel] = counts.get(t_rel, 0) + 1
        suffix = "" if counts[t_rel] == 1 else f".{counts[t_rel]}"
        dst = os.path.join(out, f"{stem}.pbtest{suffix}{ext}")
        ref_href = os.path.relpath(os.path.join(out, os.path.relpath(r_abs, src)), os.path.dirname(dst)).replace(os.sep, "/")
        try:
            html = open(t_abs, encoding="utf-8").read()
        except UnicodeDecodeError:
            html = open(t_abs, encoding="latin-1").read()
        # Originals carry no reftest links; strip any pre-existing ones to avoid ambiguity.
        html = re.sub(r"<link[^>]*rel=[\"']?(?:mis)?match[\"']?[^>]*>", "", html, flags=re.IGNORECASE)
        with open(dst, "w", encoding="utf-8") as fh:
            fh.write(inject(html, [(rel, ref_href)], fuzzy))
        made += 1
    return f"{len(seen)} reftest.list manifests; {made} reftests generated (`*.pbtest*.html`)"


IMPORTERS = {
    "wpt-css2": ("wpt", import_wpt),
    "wpt-css-modern": ("wpt", import_wpt_modern),
    "ladybird": ("ladybird", import_ladybird),
    "mozilla": ("mozilla", import_mozilla),
}


def write_manifest(commits, notes):
    lines = [
        "# External reftest suites",
        "",
        "Generated by `tools/import_reftests.py`. The imported trees under `tests/external/` are",
        "git-ignored; this manifest (the pinned upstream commits) and `tests/expectations/` are",
        "tracked, so any checkout can reproduce exactly the same corpus:",
        "",
        "    python3 -I tools/import_reftests.py            # fetch pinned commits + import",
        "    python3 -I tools/import_reftests.py --update-pins   # move to upstream HEAD",
        "",
        "| upstream | repository | pinned commit | license |",
        "|---|---|---|---|",
    ]
    for name, spec in UPSTREAMS.items():
        if name in commits:
            lines.append(f"| `{name}` | {spec['url']} | `{commits[name]}` | {spec['license']} |")
    lines += ["", "## Imported suites", ""]
    for suite, note in notes.items():
        lines.append(f"- `tests/external/{suite}/`: {note}")
    lines.append("")
    with open(MANIFEST, "w", encoding="utf-8") as fh:
        fh.write("\n".join(lines))


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--suite", action="append", choices=sorted(IMPORTERS), help="suite(s) to import (default: all)")
    ap.add_argument("--update-pins", action="store_true", help="fetch upstream HEAD instead of pinned commits")
    args = ap.parse_args()
    suites = args.suite or list(IMPORTERS)
    pins = {} if args.update_pins else read_pins()
    commits = dict(read_pins())
    notes = {}
    for suite in suites:
        upstream, fn = IMPORTERS[suite]
        print(f"[{suite}] fetching {upstream} @ {pins.get(upstream, 'HEAD')}", flush=True)
        commits[upstream] = fetch(upstream, pins.get(upstream))
        print(f"[{suite}] importing", flush=True)
        notes[suite] = fn()
        print(f"[{suite}] {notes[suite]}", flush=True)
    # Keep notes of suites not re-imported in this run.
    if os.path.exists(MANIFEST):
        for line in open(MANIFEST, encoding="utf-8"):
            m = re.match(r"- `tests/external/([\w-]+)/`: (.*)", line.strip())
            if m and m.group(1) not in notes:
                notes[m.group(1)] = m.group(2)
    write_manifest(commits, notes)
    print(f"manifest: {os.path.relpath(MANIFEST, ROOT)}")


if __name__ == "__main__":
    sys.exit(main())
