# pbrowser Multi-Agent Kanban System

Plain-text (`.txt`) file-based Kanban board designed for concurrent multi-agent orchestration.

## Columns
- `01-backlog/` — Ready-to-claim tasks ordered by ID/priority (`P0` highest).
- `02-in-progress/` — Actively claimed by an agent (`CLAIMED_BY: <agent-id>`).
- `03-review/` — Implementation complete; awaiting verification (`cargo test`, reftests, or peer review).
- `04-done/` — Verified and accepted.
- `05-blocked/` — Blocked on another card, missing spec/asset, or external decision.

## Multi-Agent Coordination Protocol
1. **Atomic Claim**: Claim a card by moving it from `01-backlog/` to `02-in-progress/` using POSIX `mv` (or `python3 scripts/kanban.py claim <card> <agent-id>`). If `mv` fails because the file is gone, another agent claimed it—pick a different card.
2. **Respect `DEPENDS_ON`**: Check `DEPENDS_ON` before claiming; do not claim if dependencies are not yet in `04-done/`.
3. **Avoid File Conflicts**: Check `CONTEXT / FILES` on active cards in `02-in-progress/` before starting work on overlapping files (e.g., two agents editing `crates/layout/src/block.rs` simultaneously should use isolated workspaces/branches or coordinate).
4. **Update Card Notes**: Append timestamped progress notes under `NOTES:` and update `UPDATED:` / `STATUS:`.
5. **Verify Before `04-done/`**: Before moving a card to `03-review/` or `04-done/`, run `cargo test --workspace --quiet` and the relevant `--reftest` / `--profile-scroll` checks, and record the exact results in `NOTES:`.

## Quick Commands
```bash
python3 scripts/kanban.py board
python3 scripts/kanban.py next
python3 scripts/kanban.py claim 001 agent-alpha
python3 scripts/kanban.py move 001 03-review --note "Fixed X, cargo test 284/284 passed"
python3 scripts/kanban.py new 011-my-task --title "Short title" --priority P1 --area paint
```
