# python-pytest fixture

A tiny Python package with two tests (`test_slugify`, `test_truncate`) run by `python -m pytest`.

- **base**: both tests pass.
- **break**: `slugify` joins with `_`, so exactly 1 test fails: `tests/test_text.py::test_slugify`.
- **fix**: restores `slugify`; everything passes.

`conftest.py` sets `sys.dont_write_bytecode`. Without it, a same-size source swap within one second
(break then fix) is served from a stale `.pyc` on Linux and macOS, so the fix appeared not to apply.
