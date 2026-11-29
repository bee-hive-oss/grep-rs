#!/bin/sh
# Run the vendored official GNU test suite against a candidate binary.
# Usage: tests/run_gnu_testsuite.sh [BINARY]
# Prints one "passed/total" line. A test that fails to start counts as a failure.

set -u

root=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
conf="$root/tests/suite.conf"
if [ ! -f "$conf" ]; then
    echo "run_gnu_testsuite: missing $conf" >&2
    echo "0/0"
    exit 1
fi
# shellcheck disable=SC1090
. "$conf"

if [ -n "${1:-}" ]; then
    cand=$1
elif [ -n "${CAND:-}" ]; then
    cand=$CAND
elif [ -x "$root/target/release/$BIN_NAME" ]; then
    cand=$root/target/release/$BIN_NAME
elif [ -x "$root/target/debug/$BIN_NAME" ]; then
    cand=$root/target/debug/$BIN_NAME
else
    echo "run_gnu_testsuite: $BIN_NAME binary not found; build it or pass a path" >&2
    echo "0/0"
    exit 1
fi

if [ ! -x "$cand" ]; then
    echo "run_gnu_testsuite: cannot execute $cand" >&2
    echo "0/0"
    exit 1
fi

suite="$root/tests/$SUITE_DIR"
if [ ! -d "$suite" ]; then
    echo "run_gnu_testsuite: missing $suite" >&2
    echo "0/0"
    exit 1
fi

python3 "$root/tests/run_gnu_testsuite.py" --cand "$cand" --suite "$suite" --kind "$SUITE_KIND" --bin-name "$BIN_NAME"
