# Origin of `tests/gnu_grep_testsuite`

The files in `tests/gnu_grep_testsuite/` are the official GNU grep 3.12 tests/ directory (TESTS in Makefile.am)
from GNU grep 3.12, copied from the official tarball and not
modified.

- Upstream package: GNU grep
- Version: 3.12
- Released: 10 April 2025
- Official download directory: <https://ftp.gnu.org/gnu/grep/>
- Tarball: <https://ftp.gnu.org/gnu/grep/grep-3.12.tar.xz>
- SHA-256: `2649b27c0e90e632eadcd757be06c6e9a4f48d941de51e7c0f83ff76408a07b9`
- License of the imported tests: GNU GPL version 3, same as the upstream
  package (see the upstream COPYING in the tarball).

The SHA-256 was computed from the official tarball downloaded from
ftp.gnu.org. `tests/run_gnu_testsuite.sh` runs this suite against this
project's `grep` binary. It does not modify the imported files.

128 TESTS in tests/Makefile.am; XFAIL_TESTS = triple-backref. gnulib-tests/ is not imported.
