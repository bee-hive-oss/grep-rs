#!/bin/sh
# Single entry point for grep-rs proofs.
#
# Runs, in order:
#   1) cargo test
#   2) cargo clippy --all-targets -- -D warnings
#   3) cargo build --release
#   4) tests/run_gnu_testsuite.sh against real GNU grep 3.12
#      (self-check: the yardstick must be sound)
#   5) tests/starter_harness.py against target/release/grep
#   6) tests/run_gnu_testsuite.sh against target/release/grep
#
# The port is not finished, so steps 5 and 6 do not require a perfect
# score. They require no regressions: every test listed in
# tests/starter_baseline_passing.txt and tests/gnu_baseline_passing.txt
# must still pass. Fixing a test is reported but does not raise the bar
# on its own; add the test to the baseline file in the same PR (owner
# review).
#
# Usage:
#   ./check.sh              build grep-rs and prove it against the suites
#   ./check.sh --self-check prove only the official harness against GNU grep 3.12
#
# GNU_REFERENCE names the reference binary (default /usr/local/bin/grep),
# which must report GNU grep 3.12.
# If cargo is not on PATH, everything runs in a rootless podman container
# built from ./Containerfile. No root needed.

set -eu

ROOT=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
cd "$ROOT"

SELF_CHECK=0
IN_CONTAINER=0
GNU_REF=${GNU_REFERENCE:-/usr/local/bin/grep}
GNU_VERSION_NEEDLE="grep (GNU grep) 3.12"
STARTER_BASELINE="$ROOT/tests/starter_baseline_passing.txt"
GNU_BASELINE="$ROOT/tests/gnu_baseline_passing.txt"

usage() {
	sed -n '2,28p' "$0" | sed 's/^# \{0,1\}//'
}

for arg in "$@"; do
	case "$arg" in
		--self-check) SELF_CHECK=1 ;;
		--in-container) IN_CONTAINER=1 ;;
		-h|--help) usage; exit 0 ;;
		*)
			echo "unknown option: $arg" >&2
			usage >&2
			exit 2
			;;
	esac
done

log() {
	printf '==> %s\n' "$*"
}

have_cmd() {
	command -v "$1" >/dev/null 2>&1
}

IMAGE_NAME="localhost/grep-rs-check:latest"

if ! have_cmd cargo && [ "$IN_CONTAINER" -eq 0 ]; then
	if ! have_cmd podman; then
		echo "cargo is not on PATH, and podman is not available to run ./Containerfile" >&2
		exit 2
	fi
	log "building rootless podman image ${IMAGE_NAME} from Containerfile"
	podman build -t "$IMAGE_NAME" -f "$ROOT/Containerfile" "$ROOT"
	set --
	[ "$SELF_CHECK" -eq 1 ] && set -- --self-check
	exec podman run --rm --network=none --userns=keep-id \
		-e CARGO_HOME=/tmp/cargo-home \
		-v "$ROOT:/work:rw" -w /work \
		"$IMAGE_NAME" ./check.sh --in-container "$@"
fi
if ! have_cmd cargo; then
	echo "cargo is not on PATH inside the container" >&2
	exit 2
fi

ref_version_ok() {
	# $1 = binary. The first line of --version must contain the pinned version.
	[ -x "$1" ] && "$1" --version 2>/dev/null | head -n 1 | grep -F "$GNU_VERSION_NEEDLE" >/dev/null
}

run_gnu_suite() {
	# $1 = binary, $2 = output file. Sets TALLY to the final passed/total line.
	rc=0
	"$ROOT/tests/run_gnu_testsuite.sh" "$1" >"$2" 2>&1 || rc=$?
	cat "$2"
	TALLY=$(grep -E '^[0-9]+/[0-9]+$' "$2" | tail -n 1 || true)
	if [ -z "$TALLY" ]; then
		echo "run_gnu_testsuite.sh printed no passed/total line (exit $rc)" >&2
		exit 1
	fi
}

pass_names_from_gnu() {
	sed -n 's/^PASS \([^ ]*\).*/\1/p' "$1" | sort
}

pass_names_from_starter() {
	sed -n 's/^PASS \([^ ]*\).*/\1/p' "$1" | sort
}

no_regression() {
	# $1 = output file, $2 = baseline file, $3 = label
	out=$1
	base=$2
	label=$3
	if [ ! -f "$base" ]; then
		echo "missing $base" >&2
		exit 1
	fi
	passfn=$4
	$passfn "$out" >"$out.pass"
	grep -v '^[[:space:]]*\(#\|$\)' "$base" | sort >"$out.base" || true
	regressed=$(comm -23 "$out.base" "$out.pass" | tr '\n' ' ' | sed 's/ $//')
	fixed=$(comm -13 "$out.base" "$out.pass" | tr '\n' ' ' | sed 's/ $//')
	rm -f "$out.pass" "$out.base"
	if [ -n "$fixed" ]; then
		echo "newly passing, not yet in the $label baseline: $fixed"
	fi
	if [ -n "$regressed" ]; then
		echo "regressions against $base: $regressed" >&2
		exit 1
	fi
}

self_check() {
	if ! ref_version_ok "$GNU_REF"; then
		echo "$GNU_REF is not GNU grep 3.12; build it from GNU's tarball (see Containerfile)" >&2
		exit 2
	fi
	log "run_gnu_testsuite.sh --self-check against $GNU_REF"
	out=$(mktemp)
	run_gnu_suite "$GNU_REF" "$out"
	tally=$TALLY
	echo "GNU_SELFCHECK: ${tally%/*} / ${tally#*/} passing"
	rm -f "$out"
}

port_check() {
	cand="$ROOT/target/release/grep"
	if [ ! -x "$cand" ]; then
		echo "grep-rs binary not found at $cand" >&2
		exit 1
	fi
	log "starter_harness.py against $cand"
	sout=$(mktemp)
	python3 "$ROOT/tests/starter_harness.py" --cand "$cand" >"$sout" 2>&1 || true
	cat "$sout"
	no_regression "$sout" "$STARTER_BASELINE" "starter" pass_names_from_starter
	rm -f "$sout"

	log "run_gnu_testsuite.sh against $cand"
	gout=$(mktemp)
	run_gnu_suite "$cand" "$gout"
	tally=$TALLY
	pass=${tally%/*}
	total=${tally#*/}
	base=$(grep -cv '^[[:space:]]*\(#\|$\)' "$GNU_BASELINE" || true)
	echo "GNU_TESTSUITE: $pass / $total passing"
	echo "GNU_BASELINE: $base / $total required"
	no_regression "$gout" "$GNU_BASELINE" "GNU" pass_names_from_gnu
	rm -f "$gout"
}

log "grep-rs check (self_check=${SELF_CHECK}) in $ROOT"
log "cargo test"
cargo test
log "cargo clippy --all-targets -- -D warnings"
cargo clippy --all-targets -- -D warnings
if [ "$SELF_CHECK" -eq 0 ]; then
	log "cargo build --release"
	cargo build --release
fi
self_check
if [ "$SELF_CHECK" -eq 0 ]; then
	port_check
fi
log "all checks passed"
