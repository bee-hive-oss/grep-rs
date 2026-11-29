# grep-rs scoreboard

How far the Rust port is, measured after merges to `main`. Rows are only ever
added at the bottom, never edited or removed, so the history stays readable.

Each row is measured from a clean clone in a rootless Podman image (Rust
1.100.0, GNU grep 3.12 built from GNU's checksummed tarball, no
network):

- **Cargo tests**: unit tests passing in `cargo test`.
- **Clippy**: `cargo clippy --all-targets -- -D warnings`.
- **Self-check**: `tests/run_gnu_testsuite.sh` run against real GNU grep
  3.12, which proves the yardstick.
- **Starter cases**: `tests/starter_harness.py` and the cases in `tests/cases/`.
- **GNU grep testsuite**: the official GNU grep 3.12
  suite (`tests/run_gnu_testsuite.sh`) run against `target/release/grep`.

`./check.sh` requires cargo tests and clippy to pass, and it requires no
regressions against `tests/starter_baseline_passing.txt` and
`tests/gnu_baseline_passing.txt`. Newly passing tests are reported; add them
to the matching baseline file in the same PR (owner review).

Make a row with `python3 -m hive_runner.scoreboard --clone .` from the
hive-runner repo, then append it below.

| Date (CT) | Commit | Cargo tests | Clippy | Self-check | Starter cases | GNU grep testsuite | Note |
|---|---|---|---|---|---|---|---|

## Upstream C bugs fixed

Bugs in the original C tool (the same pinned GNU version as the table
above) that this Rust port has fixed. A bug counts only when a test
fails on the real GNU tool and passes on the Rust port. Link the
upstream bug report when one exists. Rows are only ever added at the
bottom, never edited or removed.

Count so far: 0.

| Date (CT) | Commit | GNU version | Bug | Proof test | Upstream report |
|---|---|---|---|---|---|
| 2026-11-26 13:39 | `e378087` | 2 pass | clean | n/a (local) | 4/12 | 5/128 | initial scaffold: compiling stub, starter harness, and official GNU grep 3.12 suite; official self-check not run in Podman on this machine |
