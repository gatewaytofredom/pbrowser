#!/usr/bin/env python3
"""Multi-agent .txt Kanban board helper for pbrowser.

Uses atomic POSIX os.rename() moves between column directories so concurrent
agents cannot double-claim the same card.
"""

import argparse
import datetime as dt
import os
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
KANBAN = ROOT / "kanban"
COLUMNS = ["01-backlog", "02-in-progress", "03-review", "04-done", "05-blocked"]
COL_TO_STATUS = {
    "01-backlog": "backlog",
    "02-in-progress": "in-progress",
    "03-review": "review",
    "04-done": "done",
    "05-blocked": "blocked",
}


def parse_meta(path: Path) -> dict:
    meta = {
        "id": path.name.split("-", 1)[0],
        "title": path.stem,
        "priority": "P9",
        "area": "",
        "status": "",
        "claimed_by": "none",
        "depends_on": "none",
    }
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            break
        if ":" in line:
            k, v = line.split(":", 1)
            meta[k.strip().lower()] = v.strip()
    return meta


def update_card_text(text: str, updates: dict[str, str], note: str | None = None) -> str:
    lines = text.splitlines()
    for i, line in enumerate(lines):
        if not line.strip():
            break
        if ":" in line:
            k, _ = line.split(":", 1)
            kl = k.strip().lower()
            if kl in updates:
                lines[i] = f"{k.strip()}: {updates[kl]}"
    if note:
        stamp = dt.datetime.now().strftime("%Y-%m-%d %H:%M")
        lines.append(f"- [{stamp}] {note}")
    return "\n".join(lines) + "\n"


def find_card(query: str) -> tuple[str, Path] | None:
    matches = []
    for col in COLUMNS:
        col_dir = KANBAN / col
        if not col_dir.is_dir():
            continue
        for p in sorted(col_dir.glob("*.txt")):
            if p.name == query or p.stem == query or p.name.startswith(f"{query}-") or p.name.startswith(query):
                matches.append((col, p))
    if not matches:
        return None
    if len(matches) > 1:
        raise SystemExit(f"Ambiguous card '{query}': {[str(m[1].name) for m in matches]}")
    return matches[0]


def cmd_board(_args: argparse.Namespace) -> int:
    for col in COLUMNS:
        col_dir = KANBAN / col
        cards = sorted(col_dir.glob("*.txt")) if col_dir.is_dir() else []
        print(f"\n=== {col} ({len(cards)}) ===")
        for p in cards:
            m = parse_meta(p)
            dep = f" deps={m['depends_on']}" if m["depends_on"] not in ("", "none") else ""
            who = f" @{m['claimed_by']}" if m["claimed_by"] not in ("", "none") else ""
            print(f"  [{m['priority']}] {p.name:<44} ({m['area']}){who}{dep}")
            print(f"       {m['title']}")
    return 0


def cmd_next(_args: argparse.Namespace) -> int:
    done_ids = {parse_meta(p)["id"] for p in (KANBAN / "04-done").glob("*.txt")}
    backlog = sorted((KANBAN / "01-backlog").glob("*.txt"))
    ready = []
    for p in backlog:
        m = parse_meta(p)
        deps = [d.strip() for d in re.split(r"[, ]+", m["depends_on"]) if d.strip() and d.strip() != "none"]
        if all(d in done_ids for d in deps):
            ready.append((m["priority"], p, m))
    ready.sort(key=lambda x: (x[0], x[1].name))
    print(f"Ready to claim ({len(ready)}):")
    for prio, p, m in ready:
        print(f"  [{prio}] {p.name:<44} ({m['area']}) - {m['title']}")
    return 0


def cmd_claim(args: argparse.Namespace) -> int:
    found = find_card(args.card)
    if not found:
        print(f"Card not found: {args.card}", file=sys.stderr)
        return 1
    col, src = found
    if col != "01-backlog":
        m = parse_meta(src)
        print(f"Cannot claim {src.name}: currently in {col} (claimed_by={m['claimed_by']})", file=sys.stderr)
        return 1
    dst = KANBAN / "02-in-progress" / src.name
    try:
        os.rename(src, dst)
    except FileNotFoundError:
        print(f"Race lost: {src.name} was already claimed by another agent.", file=sys.stderr)
        return 1
    today = dt.date.today().isoformat()
    text = dst.read_text(encoding="utf-8")
    dst.write_text(
        update_card_text(
            text,
            {"status": "in-progress", "claimed_by": args.agent, "updated": today},
            note=f"Claimed by {args.agent}",
        ),
        encoding="utf-8",
    )
    print(f"Claimed {dst.relative_to(ROOT)} for {args.agent}")
    return 0


def cmd_move(args: argparse.Namespace) -> int:
    if args.column not in COLUMNS:
        print(f"Invalid column '{args.column}'. Choose from: {', '.join(COLUMNS)}", file=sys.stderr)
        return 1
    found = find_card(args.card)
    if not found:
        print(f"Card not found: {args.card}", file=sys.stderr)
        return 1
    _col, src = found
    dst = KANBAN / args.column / src.name
    if src != dst:
        os.rename(src, dst)
    today = dt.date.today().isoformat()
    text = dst.read_text(encoding="utf-8")
    updates = {"status": COL_TO_STATUS[args.column], "updated": today}
    if args.column == "01-backlog":
        updates["claimed_by"] = "none"
    dst.write_text(update_card_text(text, updates, note=args.note), encoding="utf-8")
    print(f"Moved {dst.name} -> {args.column}")
    return 0


def cmd_new(args: argparse.Namespace) -> int:
    slug = args.slug if args.slug.endswith(".txt") else f"{args.slug}.txt"
    card_id = slug.split("-", 1)[0]
    today = dt.date.today().isoformat()
    dst = KANBAN / "01-backlog" / slug
    if dst.exists():
        print(f"Card already exists: {dst}", file=sys.stderr)
        return 1
    content = (
        f"ID: {card_id}\n"
        f"TITLE: {args.title}\n"
        f"PRIORITY: {args.priority}\n"
        f"AREA: {args.area}\n"
        f"STATUS: backlog\n"
        f"CLAIMED_BY: none\n"
        f"DEPENDS_ON: {args.depends_on}\n"
        f"CREATED: {today}\n"
        f"UPDATED: {today}\n\n"
        f"GOAL:\n{args.goal or args.title}\n\n"
        f"CONTEXT / FILES:\n- (add relevant files)\n\n"
        f"ACCEPTANCE CRITERIA:\n- [ ] Implemented and verified\n"
        f"- [ ] cargo test --workspace --quiet passes\n\n"
        f"NOTES:\n- (none yet)\n"
    )
    dst.write_text(content, encoding="utf-8")
    print(f"Created {dst.relative_to(ROOT)}")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="Multi-agent .txt Kanban helper.")
    sub = ap.add_subparsers(dest="cmd", required=True)

    sub.add_parser("board", help="Print all columns and cards")
    sub.add_parser("next", help="List backlog cards whose dependencies are met")

    p_claim = sub.add_parser("claim", help="Atomically claim a backlog card")
    p_claim.add_argument("card", help="Card ID, prefix, or filename")
    p_claim.add_argument("agent", help="Agent identifier")

    p_move = sub.add_parser("move", help="Move a card to another column")
    p_move.add_argument("card", help="Card ID, prefix, or filename")
    p_move.add_argument("column", choices=COLUMNS)
    p_move.add_argument("--note", default=None, help="Optional progress note to append")

    p_new = sub.add_parser("new", help="Create a new backlog card")
    p_new.add_argument("slug", help="Filename slug, e.g. 010-fix-something")
    p_new.add_argument("--title", required=True)
    p_new.add_argument("--priority", default="P1")
    p_new.add_argument("--area", default="layout")
    p_new.add_argument("--depends-on", default="none")
    p_new.add_argument("--goal", default="")

    args = ap.parse_args()
    return {
        "board": cmd_board,
        "next": cmd_next,
        "claim": cmd_claim,
        "move": cmd_move,
        "new": cmd_new,
    }[args.cmd](args)


if __name__ == "__main__":
    raise SystemExit(main())
