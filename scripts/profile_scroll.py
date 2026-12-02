#!/usr/bin/env python3
"""Scroll-profiling driver for pbrowser.

Runs `pbrowser --profile-scroll` (top-to-bottom and bottom-to-top scrolling)
against one or more URLs or local HTML files, and prints per-page frame stats
and slowest draw-command hotspots.
"""

import argparse
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = ROOT / "target" / "release" / "pbrowser"


def make_synthetic_torture_page(path: Path) -> None:
    """Create a realistic long HTML page with SVGs, gradients, rounded cards, fixed bar, and dense text."""
    svg_icon = (
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" width="24" height="24">'
        '<path fill="currentColor" d="M12 2L2 7l10 5 10-5-10-5zm0 7l-10 5 10 5 10-5-10-5z"/>'
        "</svg>"
    )
    cards = []
    for i in range(60):
        grad = (
            "linear-gradient(135deg, #f8fafc 0%, #e2e8f0 100%)"
            if i % 3 == 0
            else "radial-gradient(circle at 20% 20%, #eef2ff, #ffffff)"
        )
        cards.append(
            f"""
            <article class="card" style="background-image: {grad};">
              <div class="row">
                <span class="icon">{svg_icon}</span>
                <h2>Section {i + 1}: Rendering Performance Benchmark</h2>
              </div>
              <p>Lorem ipsum dolor sit amet, consectetur adipiscing elit. Sed do eiusmod tempor
              incididunt ut labore et dolore magna aliqua. Ut enim ad minim veniam, quis nostrud
              exercitation ullamco laboris nisi ut aliquip ex ea commodo consequat.</p>
              <div class="pill-row">
                <span class="pill">CSS Layout</span>
                <span class="pill">Rasterization</span>
                <span class="pill">Scroll Blit</span>
              </div>
            </article>
            """
        )
    html = f"""<!doctype html>
<html>
<head>
<meta charset="utf-8">
<title>Scroll Torture Test</title>
<style>
  body {{ margin: 0; font-family: sans-serif; background: #f1f5f9; color: #0f172a; }}
  header {{
    position: fixed; top: 0; left: 0; right: 0; height: 48px;
    background: #1e293b; color: #fff; display: flex; align-items: center; padding: 0 20px;
  }}
  main {{ max-width: 920px; margin: 64px auto 40px; padding: 0 16px; }}
  .card {{
    border: 1px solid #cbd5e1; border-radius: 12px; padding: 16px 20px;
    margin-bottom: 16px; overflow: hidden; background-color: #fff;
  }}
  .row {{ display: flex; align-items: center; gap: 10px; }}
  .icon {{ width: 24px; height: 24px; color: #2563eb; display: inline-block; }}
  .pill-row {{ display: flex; gap: 8px; margin-top: 8px; }}
  .pill {{
    background: #dbeafe; color: #1d4ed8; border-radius: 999px;
    padding: 4px 10px; font-size: 12px; border: 1px solid #bfdbfe;
  }}
</style>
</head>
<body>
  <header><strong>pbrowser scroll profiler</strong></header>
  <main>{''.join(cards)}</main>
</body>
</html>
"""
    path.write_text(html, encoding="utf-8")


def make_heavy_effects_page(path: Path) -> None:
    """Long page stressing backdrop-filter blur and rounded / dashed / per-side borders."""
    blocks = []
    for i in range(80):
        radius = (6, 12, 24, 40)[i % 4]
        style = ("solid", "dashed", "dotted", "double")[i % 4]
        blocks.append(
            f"""
            <section class="band" style="background-image: linear-gradient({i * 7 % 360}deg, #6366f1, #ec4899);">
              <div class="glass" style="border-radius: {radius}px;">
                <h3>Glass panel {i + 1}</h3><p>backdrop-filter: blur(12px) saturate(1.2)</p>
              </div>
              <div class="ring" style="border: 3px {style} #0f172a; border-radius: {radius}px;">ring {i + 1}</div>
              <div class="mixed" style="border-radius: {radius}px;">mixed widths</div>
            </section>
            """
        )
    html = f"""<!doctype html>
<html><head><meta charset="utf-8"><title>Heavy effects</title>
<style>
  body {{ margin: 0; font-family: sans-serif; }}
  .band {{ position: relative; height: 220px; padding: 20px; display: flex; gap: 20px; }}
  .glass {{
    width: 320px; padding: 16px; color: #fff; background: rgba(255,255,255,0.18);
    backdrop-filter: blur(12px) saturate(1.2); border: 1px solid rgba(255,255,255,0.5);
  }}
  .ring {{ width: 200px; padding: 16px; background: #fff; }}
  .mixed {{
    width: 200px; padding: 16px; background: #fff;
    border-style: solid; border-color: #0f172a #2563eb #dc2626 #16a34a; border-width: 1px 4px 2px 6px;
  }}
</style></head><body>{''.join(blocks)}</body></html>
"""
    path.write_text(html, encoding="utf-8")


def parse_summary(output: str) -> dict:
    summary = {}
    m = re.search(
        r"scroll_frames=(\d+)\s+total_ms=([\d.]+)\s+avg_ms=([\d.]+)\s+p50_ms=([\d.]+)\s+"
        r"p95_ms=([\d.]+)\s+p99_ms=([\d.]+)\s+max_ms=([\d.]+)\s+over_16ms=(\d+)\s+over_33ms=(\d+)",
        output,
    )
    if m:
        summary = {
            "frames": int(m.group(1)),
            "total_ms": float(m.group(2)),
            "avg_ms": float(m.group(3)),
            "p50_ms": float(m.group(4)),
            "p95_ms": float(m.group(5)),
            "p99_ms": float(m.group(6)),
            "max_ms": float(m.group(7)),
            "over_16ms": int(m.group(8)),
            "over_33ms": int(m.group(9)),
        }
    return summary


def main() -> int:
    ap = argparse.ArgumentParser(description="Profile pbrowser scroll performance.")
    ap.add_argument("urls", nargs="*", help="URLs or local HTML files to profile")
    ap.add_argument("--width", type=int, default=1280)
    ap.add_argument("--height", type=int, default=900)
    ap.add_argument("--step-px", type=float, default=120.0)
    ap.add_argument("--no-blit", action="store_true", help="Disable scroll-blit optimization")
    ap.add_argument("--heavy", action="store_true", help="Also profile a backdrop-filter / rounded-border stress page")
    ap.add_argument("--build", action="store_true", help="Build release binary before profiling")
    args = ap.parse_args()

    if args.build or not BIN.exists():
        print("Building release pbrowser...", file=sys.stderr)
        subprocess.run(
            ["cargo", "build", "--release", "-p", "app"],
            cwd=ROOT,
            check=True,
        )

    tmpdir = None
    targets = list(args.urls)
    if not targets:
        tmpdir = tempfile.TemporaryDirectory(prefix="pbrowser_prof_")
        torture = Path(tmpdir.name) / "scroll_torture.html"
        make_synthetic_torture_page(torture)
        targets.append(str(torture))
        if args.heavy:
            heavy = Path(tmpdir.name) / "heavy_effects.html"
            make_heavy_effects_page(heavy)
            targets.append(str(heavy))
        for candidate in [
            ROOT / "tests" / "reftests" / "sites" / "input" / "en_wikipedia_rust.html",
            ROOT / "tests" / "reftests" / "sites" / "input" / "www_wikipedia_org.html",
        ]:
            if candidate.exists():
                targets.append(str(candidate))

    results = []
    for target in targets:
        print("=" * 80)
        print(f"TARGET: {target}")
        cmd = [
            str(BIN),
            "--profile-scroll",
            target,
            "--width",
            str(args.width),
            "--height",
            str(args.height),
            "--step-px",
            str(args.step_px),
        ]
        if args.no_blit:
            cmd.append("--no-blit")
        proc = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True)
        if proc.returncode != 0:
            print(f"FAILED ({proc.returncode}): {proc.stderr.strip()}")
            continue
        print(proc.stdout.strip())
        s = parse_summary(proc.stdout)
        if s:
            s["target"] = os.path.basename(target) if os.path.exists(target) else target
            results.append(s)

    if len(results) > 1:
        print("\n" + "=" * 80)
        print("SUMMARY")
        print(
            f"{'Target':<32} {'Frames':>6} {'Avg(ms)':>8} {'P95(ms)':>8} {'Max(ms)':>8} {'>16ms':>6} {'>33ms':>6}"
        )
        for r in results:
            print(
                f"{r['target'][:32]:<32} {r['frames']:>6} {r['avg_ms']:>8.3f} "
                f"{r['p95_ms']:>8.3f} {r['max_ms']:>8.3f} {r['over_16ms']:>6} {r['over_33ms']:>6}"
            )

    if tmpdir is not None:
        tmpdir.cleanup()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
