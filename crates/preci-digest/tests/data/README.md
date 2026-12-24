# Parser test data

Every file here is real output from the real tool, captured on Windows 11 (2026-12-21) against
the Task 2 fixtures in `examples/fixtures/<name>/`, using the `base/` tree with the `break/`
overlay copied over it. Nothing was written by hand.

Two edits were made after capture, and only these:

- The absolute path of the scratch directory was replaced with `/work/` (for example
  `C:\Users\me\...\cap\node-vitest` became `/work/node-vitest`), so no machine paths are committed.
  Tests that need it pass `/work/<name>` as the repo root to `parse_in`.
- The JUnit `hostname` attribute was replaced with `host`.

Windows path separators (`tests\test_text.py`) are left as the tools printed them; the parsers
must handle both separators. Posix variants are covered by inline strings in `tests/parse.rs`.

Tool versions: vitest 2.1.x, eslint 9.39.5 (+ `@microsoft/eslint-formatter-sarif`), typescript 5.x,
pytest 8.4.2, ruff 0.12.7, mypy 2.5.0, go 1.24.5, golangci-lint 1.64.8, rustc 1.96.0.

## Captures

`<fixture>` below is the break-overlay copy of the fixture, after `npm ci` where it is a node
project. Commands ran from that directory.

| File | Fixture | Command |
| --- | --- | --- |
| `junit/vitest.xml` | node-vitest | `npx vitest run --reporter=junit --outputFile=junit/vitest.xml` |
| `junit/pytest.xml` | python-pytest | `python -m pytest --junitxml=junit/pytest.xml -q` |
| `jest/vitest.json` | node-vitest | `npx vitest run --reporter=json --outputFile=jest/vitest.json` |
| `eslint/eslint.json` | node-vitest | `npx eslint . -f json -o eslint/eslint.json` |
| `sarif/eslint.sarif` | node-vitest | `npm i --no-save @microsoft/eslint-formatter-sarif`, then `npx eslint . -f node_modules/@microsoft/eslint-formatter-sarif/sarif.js -o sarif/eslint.sarif` |
| `sarif/ruff.sarif` | python-pytest + `app/lintme.py` (see below) | `ruff check . --output-format sarif` |
| `ruff/ruff.json` | python-pytest + `app/lintme.py` | `ruff check . --output-format json` |
| `tsc/tsc.txt` | node-vitest + `src/api/typeerr.ts` | `npx tsc --noEmit` (plain output, as when stdout is not a terminal) |
| `pytest/pytest.txt` | python-pytest | `python -m pytest` (terminal output) |
| `mypy/mypy.txt` | python-pytest + `app/typed.py` | `mypy app` |
| `gotest/gotest.json` | go-mod | `go test -json ./...` (stdout) |
| `gotest/build-and-timeout.json` | a package that does not compile, and one with a test that fails and one that hangs | `go test -json -timeout 2s ./...` (go 1.27.5, without the goroutine traces) |
| `golangci/golangci.txt` | go-mod + `calc/cleanup.go` | `golangci-lint run ./...` (default text output) |
| `libtest/libtest.json` | rust-cargo | `RUSTC_BOOTSTRAP=1 cargo test -- -Z unstable-options --format json` (stdout) |
| `libtest/slow.json` | a test of 62 seconds that passes, and one that fails | as above |
| `pytest/names.txt` | parametrized names with spaces, and one test name in two files | `python -m pytest -q` (terminal output) |

### Libtest JSON

libtest's JSON format is unstable. It works on a stable toolchain only with `RUSTC_BOOTSTRAP=1`,
which is how this sample was captured. `cargo-nextest` can produce the same event shape through
`NEXTEST_EXPERIMENTAL_LIBTEST_JSON=1 cargo nextest run --message-format libtest-json`; the parser
reads the `type: "test"` / `type: "suite"` events either way.

### Extra scratch files

The break overlays of node-vitest, python-pytest and go-mod leave lint and type checks green
except for eslint, so the captures for ruff, tsc, mypy and golangci-lint needed a failing input.
Each was a small file added to the scratch copy only (not to the fixtures), captured, and removed:

- `app/lintme.py`: `import os` (unused), then `from app.text import slugify` and a function using it.
- `src/api/typeerr.ts`: `export const n: number = "x";` and a use of an undefined name.
- `app/typed.py`: a `-> int` function returning `"n/a"`, and `greet(42)` against `name: str`.
- `calc/cleanup.go`: a function with `x := 1; x = 2; return x` (ineffassign).
