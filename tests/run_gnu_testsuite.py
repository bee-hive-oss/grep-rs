#!/usr/bin/env python3
"""Score a candidate binary against a vendored official GNU test suite."""
import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def say(status, name, detail=""):
    extra = f" {detail}" if detail else ""
    print(f"{status} {name}{extra}")


def slug(text):
    text = text.strip()
    text = re.sub(r"\s+", "-", text)
    text = re.sub(r"[^A-Za-z0-9._+-]+", "-", text)
    return text.strip("-") or "unnamed"


def parse_tests_var(am_text, var="TESTS"):
    m = re.search(rf"^{var}\s*=\s*((?:.*\\\n)*.*)$", am_text, re.M)
    if not m:
        return []
    items = re.findall(r"[\w./+-]+", m.group(1).replace("\\", ""))
    return [x for x in items if x != var]


def bindir_env(cand: Path, bin_name: str):
    bindir = tempfile.mkdtemp(prefix="gnu-suite-bin.")
    dest = Path(bindir) / bin_name
    try:
        os.symlink(cand, dest)
    except OSError:
        shutil.copy2(cand, dest)
        dest.chmod(dest.stat().st_mode | 0o111)
    env = os.environ.copy()
    env["PATH"] = bindir + ":" + env.get("PATH", "")
    env[bin_name.upper()] = str(cand)
    env["CAND"] = str(cand)
    env.setdefault("LC_ALL", "C")
    # /bin/sh is dash on this box; gnulib init.sh needs bash features.
    shell = "/bin/bash" if Path("/bin/bash").exists() else "/bin/sh"
    env.setdefault("SHELL", shell)
    env.setdefault("CONFIG_SHELL", shell)
    return env, bindir


def maybe_link_helpers(bindir: str, helpers: Path, skip_names):
    if not helpers.is_dir():
        return
    for p in helpers.iterdir():
        if not p.is_file() or p.name in skip_names:
            continue
        dest = Path(bindir) / p.name
        if dest.exists():
            continue
        try:
            os.symlink(p.resolve(), dest)
        except OSError:
            shutil.copy2(p, dest)
            dest.chmod(dest.stat().st_mode | 0o111)



def overlay_srcdir(suite: Path, work: Path):
    """Copy srcdir with a patched init.sh so the gnulib shell probe uses
    /bin/grep, not the candidate grep (which would skip every test)."""
    srcdir = work / "srcdir"
    srcdir.mkdir()
    for p in suite.iterdir():
        dest = srcdir / p.name
        if p.is_file() and p.name == "init.sh":
            text = p.read_text(encoding="utf-8", errors="replace")
            text = text.replace("LC_ALL=C grep ", "LC_ALL=C /bin/grep ")
            dest.write_text(text)
        else:
            try:
                os.symlink(p, dest)
            except OSError:
                if p.is_dir():
                    shutil.copytree(p, dest, symlinks=True)
                else:
                    shutil.copy2(p, dest)
    return srcdir


def compile_genfile(suite: Path, bindir: str):
    src = suite / "genfile.c"
    if not src.exists():
        return
    dest = Path(bindir) / "genfile"
    extra = []
    argcv = suite / "argcv.c"
    if argcv.exists():
        extra.append(str(argcv))
    cc = shutil.which("gcc") or shutil.which("cc")
    if not cc:
        return
    p = subprocess.run(
        [cc, "-O2", "-o", str(dest), str(src), *extra],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        timeout=60,
    )
    if p.returncode != 0:
        # Retry without argcv; some trees already include it.
        p2 = subprocess.run(
            [cc, "-O2", "-o", str(dest), str(src)],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=60,
        )
        if p2.returncode != 0:
            return


def run_cmd(cmd, cwd, env, timeout=60):
    try:
        p = subprocess.run(
            cmd,
            cwd=cwd,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=timeout,
        )
        return p.returncode, p.stdout.decode("utf-8", "replace")
    except subprocess.TimeoutExpired:
        return 124, "timeout"
    except FileNotFoundError as e:
        return 127, str(e)


def kind_shell_scripts(suite: Path, cand: Path, bin_name: str):
    """sed-style: scripts live in testsuite/ and source testsuite/init.sh
    from the package root, with the binary at ./sed/sed on PATH."""
    tests = sorted(
        p for p in suite.glob("*.sh") if p.name not in {"init.sh"} and p.is_file()
    )
    work = Path(tempfile.mkdtemp(prefix="gnu-suite-work."))
    env, bindir = bindir_env(cand, bin_name)
    passed = 0
    try:
        bindir_path = Path(bindir)
        # Official sed PATH is abs_top_builddir/sed, so the binary is sed/sed.
        tool_dir = work / bin_name
        tool_dir.mkdir()
        dest = tool_dir / bin_name
        try:
            os.symlink(cand, dest)
        except OSError:
            shutil.copy2(cand, dest)
            dest.chmod(dest.stat().st_mode | 0o111)
        testsuite_link = work / "testsuite"
        try:
            testsuite_link.symlink_to(suite)
        except OSError:
            shutil.copytree(suite, testsuite_link, symlinks=True)
        env["PATH"] = str(tool_dir) + ":" + bindir + ":" + env.get("PATH", "")
        env["srcdir"] = str(work)
        env["top_srcdir"] = str(work)
        env["abs_top_builddir"] = str(work)
        env["abs_top_srcdir"] = str(work)
        env["abs_srcdir"] = str(work)
        env["built_programs"] = bin_name
        env["LC_ALL"] = "C"
        for t in tests:
            cmd = ["bash", str(testsuite_link / t.name)]
            # bsd.sh defaults to ../sed/sed if argv1 is omitted; pass the candidate.
            if t.name == "bsd.sh":
                cmd.append(str(cand))
            rc, out = run_cmd(cmd, cwd=work, env=env, timeout=60)
            if rc == 0:
                say("PASS", t.name)
                passed += 1
            elif rc == 77:
                say("SKIP", t.name)
            else:
                say("FAIL", t.name)
        return passed, len(tests)
    finally:
        shutil.rmtree(work, ignore_errors=True)
        shutil.rmtree(bindir, ignore_errors=True)


def kind_shell_tests_var(suite: Path, cand: Path, bin_name: str):
    """grep/gzip style: TESTS= from Makefile.am, scripts often have no suffix."""
    am = suite / "Makefile.am"
    names = parse_tests_var(am.read_text(encoding="utf-8", errors="replace")) if am.exists() else []
    if not names:
        names = sorted(
            p.name
            for p in suite.iterdir()
            if p.is_file()
            and p.name not in {"Makefile.am", "Makefile.in", "init.sh", "init.cfg", "envvar-check"}
            and not p.name.endswith((".am", ".in", ".c", ".h", ".pm"))
        )
    work = Path(tempfile.mkdtemp(prefix="gnu-suite-work."))
    env, bindir = bindir_env(cand, bin_name)
    passed = 0
    try:
        # gzip helpers (zgrep, zcat, ...) live beside the binary on PATH.
        helpers = suite.parent / f"gnu_{bin_name}_helpers"
        maybe_link_helpers(bindir, helpers, skip_names={bin_name})
        if bin_name == "grep":
            src_dir = work / "src"
            src_dir.mkdir()
            dest = src_dir / bin_name
            try:
                os.symlink(cand, dest)
            except OSError:
                shutil.copy2(cand, dest)
                dest.chmod(dest.stat().st_mode | 0o111)
            env["PATH"] = str(src_dir) + ":" + env["PATH"]
            env["built_programs"] = "grep egrep fgrep"
            env["abs_top_builddir"] = str(work)
        else:
            # gzip: PATH starts with the package root (helpers + gzip).
            dest = work / bin_name
            try:
                os.symlink(cand, dest)
            except OSError:
                shutil.copy2(cand, dest)
                dest.chmod(dest.stat().st_mode | 0o111)
            maybe_link_helpers(str(work), helpers, skip_names={bin_name})
            env["PATH"] = str(work) + ":" + env["PATH"]
            env["built_programs"] = "gzip gunzip gzexe zcat zcmp zdiff zegrep zfgrep zforce zgrep znew"
            env["abs_top_builddir"] = str(work)
        srcdir = overlay_srcdir(suite, work)
        env["srcdir"] = str(srcdir)
        env["abs_srcdir"] = str(srcdir)
        env["top_srcdir"] = str(suite.parent)
        env["abs_top_srcdir"] = str(suite.parent)
        env["LC_ALL"] = "C"
        for name in names:
            script = srcdir / name
            if not script.exists():
                say("FAIL", name, "missing")
                continue
            text_head = script.read_bytes()[:80]
            if os.access(script, os.X_OK) or text_head.startswith(b"#!"):
                cmd = [str(script)]
            else:
                cmd = ["bash", str(script)]
            rc, out = run_cmd(cmd, cwd=work, env=env, timeout=60)
            if rc == 0:
                say("PASS", name)
                passed += 1
            elif rc == 77:
                say("SKIP", name)
            else:
                say("FAIL", name)
        return passed, len(names)
    finally:
        shutil.rmtree(work, ignore_errors=True)
        shutil.rmtree(bindir, ignore_errors=True)


def kind_m4_checks(suite: Path, cand: Path, bin_name: str):
    check = suite / "check-them"
    env, bindir = bindir_env(cand, bin_name)
    cases = sorted(p.name for p in suite.iterdir() if re.match(r"\d", p.name))
    if (suite / "stackovf.test").exists():
        cases.append("stackovf.test")
    total = len(cases)
    passed = 0
    try:
        if not check.exists():
            say("FAIL", "check-them", "missing")
            return 0, total
        examples = suite / "examples"
        inc = str(examples if examples.is_dir() else suite)
        files = [str(suite / name) for name in cases]
        work = Path(tempfile.mkdtemp(prefix="m4-checks."))
        try:
            rc, out = run_cmd(
                ["sh", str(check), "-I", inc, "-m", str(cand), *files],
                cwd=work,
                env=env,
                timeout=180,
            )
        finally:
            shutil.rmtree(work, ignore_errors=True)
        # "Failed checks were:" then a line of "file:status" tokens.
        failed = set()
        skip = set()
        m = re.search(r"Failed checks were:\n\s*(.*)", out)
        if m:
            for tok in m.group(1).split():
                failed.add(Path(tok.split(":")[0]).name)
        m = re.search(r"Skipped checks were:\n\s*(.*)", out)
        if m:
            for tok in m.group(1).split():
                skip.add(Path(tok.split(":")[0]).name)
        if "All checks successful" in out and rc == 0 and not failed:
            for name in cases:
                say("PASS", name)
            return total, total
        # If check-them did not even start the cases, do not treat that as a pass.
        if "Checking " not in out and "All checks successful" in out and not files:
            for name in cases:
                say("FAIL", name, "not-run")
            return 0, total
        for name in cases:
            if name in failed:
                say("FAIL", name)
            elif name in skip:
                say("SKIP", name)
            elif "Checking " in out or failed or rc != 0:
                if name in skip:
                    say("SKIP", name)
                elif rc == 0 and not failed:
                    say("PASS", name)
                    passed += 1
                else:
                    # Names not listed as failed are passes, if the harness ran.
                    if "Checking " in out:
                        say("PASS", name)
                        passed += 1
                    else:
                        say("FAIL", name)
            else:
                say("FAIL", name)
        # Recompute passed from the loop above if mixed.
        # The loop already increments `passed` on PASS; recount to be safe.
        return passed, total
    finally:
        shutil.rmtree(bindir, ignore_errors=True)


def kind_bc(suite: Path, cand: Path, bin_name: str):
    tests = sorted(
        p
        for p in suite.iterdir()
        if p.is_file() and p.name not in {"timetest"} and not p.name.startswith(".")
    )
    env, bindir = bindir_env(cand, bin_name)
    passed = 0
    try:
        countable = []
        for t in tests:
            # signum is a bc program (Signum paper cases), not a helper.
            if t.suffix in {".b", ".bc"} or t.name == "signum":
                countable.append(t)
                rc, out = run_cmd([str(cand), str(t)], cwd=suite, env=env, timeout=30)
            else:
                countable.append(t)
                rc, out = run_cmd(["sh", str(t)], cwd=suite, env=env, timeout=30)
            if rc == 0:
                say("PASS", t.name)
                passed += 1
            elif rc == 77:
                say("SKIP", t.name)
            else:
                say("FAIL", t.name)
        return passed, len(countable)
    finally:
        shutil.rmtree(bindir, ignore_errors=True)


def gawk_group_names(am_text):
    groups = [
        "BASIC_TESTS",
        "UNIX_TESTS",
        "GAWK_EXT_TESTS",
        "ARRAYDEBUG_TESTS",
        "EXTRA_TESTS",
        "INET_TESTS",
        "MACHINE_TESTS",
        "LOCALE_CHARSET_TESTS",
        "SHLIB_TESTS",
    ]
    names = []
    for g in groups:
        names.extend(parse_tests_var(am_text, g))
    seen = set()
    out = []
    for n in names:
        if n not in seen:
            seen.add(n)
            out.append(n)
    return out


def kind_gawk(suite: Path, cand: Path, bin_name: str):
    am = suite / "Makefile.am"
    names = gawk_group_names(am.read_text(encoding="utf-8", errors="replace")) if am.exists() else []
    if not names:
        names = sorted(p.stem for p in suite.glob("*.awk"))
    env, bindir = bindir_env(cand, bin_name)
    env["AWKPATH"] = str(suite)
    env["AWKLIBPATH"] = str(suite)
    passed = 0
    try:
        for name in names:
            awk = suite / f"{name}.awk"
            ok = suite / f"{name}.ok"
            inp = suite / f"{name}.in"
            if not awk.exists():
                say("FAIL", name, "no .awk")
                continue
            cmd = [str(cand), "-f", str(awk)]
            work = Path(tempfile.mkdtemp(prefix="gawk-case."))
            try:
                if inp.exists():
                    data = inp.read_bytes()
                    p = subprocess.run(
                        cmd,
                        input=data,
                        cwd=work,
                        env=env,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        timeout=30,
                    )
                else:
                    p = subprocess.run(
                        cmd,
                        cwd=work,
                        env=env,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        timeout=30,
                    )
                if ok.exists():
                    want = ok.read_bytes()
                    if p.returncode == 0 and p.stdout == want:
                        say("PASS", name)
                        passed += 1
                    else:
                        say("FAIL", name)
                else:
                    if p.returncode == 0:
                        say("PASS", name)
                        passed += 1
                    else:
                        say("FAIL", name)
            except subprocess.TimeoutExpired:
                say("FAIL", name, "timeout")
            finally:
                shutil.rmtree(work, ignore_errors=True)
        return passed, len(names)
    finally:
        shutil.rmtree(bindir, ignore_errors=True)


def kind_autotest(suite: Path, cand: Path, bin_name: str):
    script = suite / "testsuite"
    env, bindir = bindir_env(cand, bin_name)
    compile_genfile(suite, bindir)
    env["AUTOTEST_PATH"] = bindir
    env["PATH"] = bindir + ":" + env.get("PATH", "")
    passed = 0
    total = 0
    work = Path(tempfile.mkdtemp(prefix="autotest."))
    try:
        if not script.exists():
            print("FAIL testsuite missing", file=sys.stderr)
            return 0, 0
        # Map NUM -> .at stem via --list so ok lines have unique names.
        _, list_out = run_cmd(["sh", str(script), "--list"], cwd=work, env=env, timeout=60)
        num_names = {}
        for ln in list_out.splitlines():
            lm = re.match(r"^\s*(\d+):\s+([^:]+\.at):\d+\s+(.*)$", ln)
            if lm:
                num_names[lm.group(1)] = Path(lm.group(2)).stem
        atlocal = work / "atlocal"
        atlocal.write_text(f'PATH={bindir}:$PATH\nexport PATH\n')
        rc, out = run_cmd(
            ["sh", str(script), f"--directory={work}"],
            cwd=work,
            env=env,
            timeout=600,
        )
        # "  1: cpio version                                    ok"
        # "  2: basic functionality: copyin/copyout             FAILED (inout.at:32)"
        # " 15: CVE-2019-14866 (tar header size overflow)       skipped (CVE-2019-14866.at:18)"
        line_re = re.compile(
            r"^\s*(\d+):\s+(.*?)\s+(ok|FAILED|skipped|expected failure)\b",
            re.I,
        )
        for line in out.splitlines():
            m = line_re.match(line)
            if not m:
                continue
            num, title, st = m.group(1), m.group(2), m.group(3).lower()
            at = re.search(r"\(([^()/]+\.at):\d+\)\s*$", line)
            name = Path(at.group(1)).stem if at else num_names.get(num) or slug(title)
            total += 1
            if st == "ok":
                say("PASS", name)
                passed += 1
            elif st == "skipped":
                say("SKIP", name)
            elif st == "expected failure":
                say("XFAIL", name)
            else:
                say("FAIL", name)
        if total == 0:
            setups = 0
            for p in suite.glob("*.at"):
                setups += len(re.findall(r"AT_SETUP\(", p.read_text(encoding="utf-8", errors="replace")))
            total = setups or 1
            if rc == 0:
                say("PASS", "testsuite")
                return 1, total
            say("FAIL", "testsuite", "no per-test parse")
            return 0, total
        return passed, total
    finally:
        shutil.rmtree(work, ignore_errors=True)
        shutil.rmtree(bindir, ignore_errors=True)


def kind_make_perl(suite: Path, cand: Path, bin_name: str):
    runner = suite / "run_make_tests.pl"
    env, bindir = bindir_env(cand, bin_name)
    scripts_root = suite / "scripts"
    cases = []
    if scripts_root.exists():
        for p in sorted(scripts_root.rglob("*")):
            if p.is_file() and p.name not in {"README"}:
                rel = str(p.relative_to(scripts_root)).replace("\\", "/")
                cases.append(rel)
    total = len(cases)
    passed = 0
    work = Path(tempfile.mkdtemp(prefix="make-tests."))
    try:
        if not runner.exists():
            say("FAIL", "run_make_tests.pl", "missing")
            return 0, total
        # Official -srcdir is the GNU make source root (must contain src/gnumake.h).
        srcroot = work / "gnusrc"
        (srcroot / "src").mkdir(parents=True)
        (srcroot / "tests").mkdir(parents=True)
        header = suite.parent / "gnu_make_testdata" / "gnumake.h"
        cfg = suite.parent / "gnu_make_testdata" / "config-flags.pm"
        if header.exists():
            shutil.copy2(header, srcroot / "src" / "gnumake.h")
        else:
            (srcroot / "src" / "gnumake.h").write_text("/* placeholder for official suite srcdir check */\n")
        if cfg.exists():
            shutil.copy2(cfg, srcroot / "tests" / "config-flags.pm")
        else:
            (srcroot / "tests" / "config-flags.pm").write_text("%CONFIG_FLAGS = (USE_SYSTEM_GLOB => 'yes');\n1;\n")
        # The Perl driver looks for ./scripts from cwd and writes ./work.
        scripts_link = work / "scripts"
        try:
            scripts_link.symlink_to(suite / "scripts")
        except OSError:
            shutil.copytree(suite / "scripts", scripts_link, symlinks=True)
        # thelp.pl is loaded from $srcdir/tests/thelp.pl
        try:
            os.symlink(suite / "thelp.pl", srcroot / "tests" / "thelp.pl")
        except OSError:
            if (suite / "thelp.pl").exists():
                shutil.copy2(suite / "thelp.pl", srcroot / "tests" / "thelp.pl")
        cmd = ["perl", str(runner), "-make_path", str(cand), "-srcdir", str(srcroot)]
        env["MAKE"] = str(cand)
        rc, out = run_cmd(cmd, cwd=work, env=env, timeout=600)
        if rc == 127 or "Unknown option" in out or "unknown option" in out.lower():
            rc, out = run_cmd(
                ["perl", str(runner), "-make", str(cand), "-srcdir", str(suite)],
                cwd=work,
                env=env,
                timeout=600,
            )
        parsed = []
        # Common shapes: "features/option - ok", "work/features/option ........ ok"
        # "FAILED tests/scripts/features/option", "* features/option ... FAILED"
        for line in out.splitlines():
            m = re.search(
                r"(?i)(?:^|\s)((?:features|functions|misc|options|targets|variables|thematic)/[A-Za-z0-9_./-]+)\s*(?:\.{2,}\s*)?(ok|passed|FAILED|FAIL|not ok)\b",
                line,
            )
            if m:
                parsed.append((m.group(1), m.group(2).lower()))
                continue
            m = re.search(r"(?i)^(ok|PASS|FAILED|FAIL|not ok)\s*[:\s]+(\S+)", line)
            if m:
                parsed.append((m.group(2), m.group(1).lower()))
        seen = set()
        for name, st in parsed:
            if name in seen:
                continue
            seen.add(name)
            if st in {"ok", "pass", "passed"}:
                say("PASS", name)
                passed += 1
            else:
                say("FAIL", name)
        if passed == 0 and total and rc != 0 and not parsed:
            # Could not parse; keep official total, report the suite as failing.
            say("FAIL", "run_make_tests.pl")
            return 0, total
        if passed == 0 and rc == 0:
            if re.search(r"(?i)0 tests failed|all tests passed", out):
                for name in cases:
                    say("PASS", name)
                return total, total
        if total == 0:
            total = max(passed, 1)
        return passed, total
    finally:
        # Save last make output for debugging when parsing is empty.
        if passed == 0 and os.environ.get("MAKE_SUITE_DEBUG"):
            Path("/tmp/new-ports-recon/verify/make-raw.txt").write_text(out)
        shutil.rmtree(work, ignore_errors=True)
        shutil.rmtree(bindir, ignore_errors=True)


KINDS = {
    "shell_scripts": kind_shell_scripts,
    "shell_tests_var": kind_shell_tests_var,
    "m4_checks": kind_m4_checks,
    "bc": kind_bc,
    "gawk": kind_gawk,
    "autotest": kind_autotest,
    "make_perl": kind_make_perl,
}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--cand", required=True)
    ap.add_argument("--suite", required=True)
    ap.add_argument("--kind", required=True)
    ap.add_argument("--bin-name", required=True)
    ns = ap.parse_args()
    fn = KINDS.get(ns.kind)
    if not fn:
        print(f"unknown suite kind: {ns.kind}", file=sys.stderr)
        print("0/0")
        sys.exit(1)
    cand = Path(ns.cand).resolve()
    suite = Path(ns.suite).resolve()
    passed, total = fn(suite, cand, ns.bin_name)
    print(f"{passed}/{total}")
    sys.exit(0 if passed == total and total > 0 else 1)


if __name__ == "__main__":
    main()
