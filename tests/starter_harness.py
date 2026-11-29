#!/usr/bin/env python3
"""Starter smoke cases for this Rust port. Prints STARTER: passed / total."""
import argparse
import json
import pathlib
import subprocess
import sys


def run_case(cand, spec):
    args = spec.get("args", [])
    stdin = spec.get("stdin", "").encode("utf-8")
    timeout = float(spec.get("timeout", 10))
    try:
        p = subprocess.run(
            [cand, *args],
            input=stdin,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        return ["timeout"]
    diffs = []
    if "expect_exit" in spec and p.returncode != spec["expect_exit"]:
        diffs.append(f"exit: got={p.returncode} want={spec['expect_exit']}")
    stdout = p.stdout.decode("utf-8", "replace")
    stderr = p.stderr.decode("utf-8", "replace")
    if "expect_stdout" in spec and stdout != spec["expect_stdout"]:
        diffs.append(f"stdout: got={stdout!r} want={spec['expect_stdout']!r}")
    if "expect_stderr_contains" in spec:
        for needle in spec["expect_stderr_contains"]:
            if needle not in stderr:
                diffs.append(f"stderr missing {needle!r} (got {stderr!r})")
    if "stderr_contains_any" in spec:
        needles = spec["stderr_contains_any"]
        if not any(n in stderr for n in needles):
            diffs.append(f"stderr missing any of {needles!r} (got {stderr!r})")
    if "stdout_contains" in spec:
        for needle in spec["stdout_contains"]:
            if needle not in stdout:
                diffs.append(f"stdout missing {needle!r}")
    if "stdout_equals_file" in spec:
        want = pathlib.Path(spec["stdout_equals_file"]).read_text(encoding="utf-8")
        # resolved relative to the case file in main()
        if stdout != want:
            diffs.append("stdout did not match the expected text file")
    return diffs


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--cand", required=True)
    ap.add_argument("--cases", default=str(pathlib.Path(__file__).parent / "cases"))
    ns = ap.parse_args()
    cases = sorted(pathlib.Path(ns.cases).glob("*.json"))
    passed = 0
    for c in cases:
        spec = json.loads(c.read_text(encoding="utf-8"))
        diffs = run_case(ns.cand, spec)
        if not diffs:
            passed += 1
            print(f"PASS {c.stem}")
        else:
            print(f"FAIL {c.stem}: " + "; ".join(diffs))
    print(f"STARTER: {passed} / {len(cases)} passing")
    sys.exit(0 if passed == len(cases) else 1)


if __name__ == "__main__":
    main()
