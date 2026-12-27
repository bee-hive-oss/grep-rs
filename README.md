# grep-rs

[![CI](https://img.shields.io/github/actions/workflow/status/bee-hive-oss/grep-rs/.github/workflows/ci.yml?branch=main&label=CI)](https://github.com/bee-hive-oss/grep-rs/blob/main/.github/workflows/ci.yml)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)
[![5/128](https://img.shields.io/badge/official_suite-5%2F128-yellow)](SCOREBOARD.md)

Part of [Bee Hive OSS](https://beehive-oss.pages.dev).

grep-rs is a faithful Rust port of GNU grep 3.12. The current official-suite score is 5/128. The full history is in [SCOREBOARD.md](SCOREBOARD.md).

A faithful Rust port of [GNU grep](https://www.gnu.org/software/grep/) 3.12.
The program is meant to match GNU grep: the same messages, exit codes, and
files written. It does not add features beyond that port.

Build and run:

```sh
cargo build
./target/debug/grep --help
```

## Starter tests

Starter smoke cases live in `tests/cases/` and are scored by
`tests/starter_harness.py`. They cover `--version`, `--help`, and core
behavior. Run them with:

```sh
cargo build
python3 tests/starter_harness.py --cand ./target/debug/grep
```

The script prints `STARTER: passed / total passing`. A still-unfinished
binary is expected to fail core-behavior cases; `--version` and `--help`
should already pass.

## Official GNU test suite

The GNU grep 3.12 test files live in `tests/gnu_grep_testsuite/`
(see `ORIGIN.md`). Score this binary with:

```sh
cargo build
tests/run_gnu_testsuite.sh
```

The script prints `passed/total`. A test that fails to start counts as a
failure in that total.

The single entry point for every proof is `./check.sh`. It runs `cargo test`,
`cargo clippy --all-targets -- -D warnings`, the starter harness, and the
official GNU suite. If `cargo` is not on `PATH`, `./check.sh` runs the cargo
steps in a rootless `podman` container built from `Containerfile`.

```sh
./check.sh                 # build and prove the port
./check.sh --self-check    # prove the official harness against real GNU grep 3.12
```

## License

GNU General Public License, version 3 or later. See `LICENSE`.

## Credits

Bee, Grok Bot, and Nori.
