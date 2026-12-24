# make-bin-ci fixture

A repo whose only CI entry points are `bin/ci` (POSIX sh; `bin/ci.cmd` is the Windows twin)
and a Makefile `ci` target that calls `sh bin/ci`. No package manager involved.

- **base**: `bin/ci` exits 0 and prints `ci: all checks passed`.
- **break**: adds a `BROKEN` marker file, so `bin/ci` exits 1 and prints
  `ci: FAIL check 'widget-test' (BROKEN marker present)` to stderr.
- **fix**: deletes `BROKEN` (via `BROKEN.preci-delete`); `bin/ci` passes again.
