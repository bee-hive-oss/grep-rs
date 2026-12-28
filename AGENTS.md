# Agent guide for grep-rs

Clean-room Rust port of GNU grep 3.12, verified against the real GNU grep 3.12 tool. License: GPL-3.0-or-later. Credited to Bee, Grok Bot, and Nori.

The imported official GNU grep 3.12 test files under `tests/gnu_grep_testsuite/` remain under the upstream GNU GPL (see `ORIGIN.md`). Do not edit them.

## Rules

1. Edit only the files the ticket lists under Allowed files. Protected files (`AGENTS.md`, `LICENSE`, `.gitleaksignore`, `Containerfile`, `check.sh`, `ORIGIN.md`, `SCOREBOARD.md`, `.forgejo/`, anything under `tests/`, any test count) change only when the ticket names them. The one exception under `tests/` is adding new starter JSON cases under `tests/cases/` when a ticket says to.
2. Never weaken, delete, skip or comment out a test, including the unit tests in `src/main.rs` and `src/regex.rs`. Never alter `tests/starter_harness.py`, `tests/run_gnu_testsuite.sh`, `tests/gnu_baseline_passing.txt`, `tests/starter_baseline_passing.txt`, or anything under `tests/gnu_grep_testsuite/`.
3. Honeypot is the sole tester. Do not run tests before pushing, and do not install packages. Running an already-installed formatter such as `cargo fmt` is allowed. Never add a per-repo check runner, check script, `[tests]` command or test workflow. Honeypot runs the `[tests]` command in `repo-index.toml` (`./check.sh`: `cargo test`, `cargo clippy --all-targets -- -D warnings`, the starter harness and the official GNU suite, with no regressions against the baseline files).
4. Read `repo-index.toml` before editing: `[modules]` maps each path to its job, `[[coupled]]` lists companion files and invariants, and `[[suites]]` lists what Honeypot runs.
5. Tickets use the 5 sections of `.forgejo/issue_template/ticket.yaml`: Goal, Allowed files, Coupled invariants, Acceptance, Needs. A PR goes into `main`, its body says `Closes #N` (never `Refs #N`), and one ticket makes one PR. Never open a Draft PR or use a `WIP:` prefix, because Honeypot ignores draft and WIP pull requests.
6. Honeypot automerges every PR that passes. Never merge, close or delete a PR or ticket yourself.
7. Work only on Forgejo, never GitHub. Author commits as `Bee <bee@localhost>`, with no legal name. No force push, no `--no-verify`, no `sudo`, no history rewrites.
8. Never print, log or commit secrets or personal data. No machine names or private paths. No em or en dashes.
9. When Honeypot catches a cross-file miss, add one `[[coupled]]` rule to `repo-index.toml` so the next ticket names it up front.
10. If something blocks the ticket, say so in the PR or ticket right away. Do not swap in other work.

## This repo

- **No `unsafe`.** Do not add `unsafe` blocks, `unsafe` functions, or `unsafe` traits.
- Clippy must stay clean: `cargo clippy --all-targets -- -D warnings`.
- Keep this crate GPL-3.0-or-later, credited to Bee, Grok Bot, and Nori.
