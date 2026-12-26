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
| `vitest/rejection-3.{log,xml}` | a rejection nobody catches, one test that fails; vitest 3.2.7 | `vitest run --reporter=default --reporter=junit --outputFile=report.xml` |
| `vitest/environment-2.{log,xml}` | a test environment that throws; vitest 2.1.9 | the same |
| `vitest/worker-4.{log,xml}`, `vitest/worker-5.{log,xml}` | the same with a threads pool; vitest 4.1.12 and 5.1.2 | the same |
| `node-test/late-rejection.log`, `late-rejection-spec.log` | a rejection after the test that started it ended; node 22.14 | `node --test`, and with `--test-reporter=spec` |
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
| `mocha/mocha.txt` | shop (see below) | `mocha 'test/*.test.js'` |
| `node-test/tap.txt`, `node-test/spec.txt` | shop | `node --test --test-reporter=tap`, `node --test --test-reporter=spec` |
| `node-test/tap-no-match.txt`, `node-test/spec-no-match.txt` | shop | the same with `--test-name-pattern='^nothing here$'` |
| `jest/jest.txt`, `jest/vitest.txt` | shop | `npm test` with `jest`, `vitest run` (terminal output) |
| `unittest/unittest.txt` | shop in Python | `python -m unittest` |
| `cargo/cargo.txt` | a price and an index out of bounds | `cargo test` (terminal output, stdout and then stderr) |
| `cargo/two-failed.log` | two tests of this repo that failed on a busy computer | `cargo test`, shortened: most lines of passed tests are cut |
| `cargo/timed-out.log` | the CLI tests of this repo, killed by the check's time limit | the same, shortened |
| `cargo/docs-failed.log` | a test of this repo that says what is wrong below the place; two commands in one check | the same, shortened |
| `mypy/two.txt` | two type errors | `mypy .` |
| `biome/biome.txt`, `oxlint/oxlint.txt`, `prettier/prettier.txt`, `eslint/stylish.txt`, `ruff/ruff.txt` | a file or two with findings | `biome lint .`, `oxlint --deny-warnings`, `prettier --check src`, `eslint .`, `ruff check` (terminal output) |
| `runners/*.txt` | three packages with one vitest test each, of which `@m/api` fails | `turbo run test`, `nx run-many -t test` (also with `--output-style=stream`), `lerna run test`, `pnpm -r test` |
| `pytest/names.txt` | parametrized names with spaces, and one test name in two files | `python -m pytest -q` (terminal output) |

The terminal outputs from mocha to `runners` are from 2026-12-24. The shop is one suite with 40 tests
that pass and three that fail: a price of 253 for 750, a wrong key in `src/shop.js:2`, and a cart in
USD for EUR. All ran with `NO_COLOR=1` and wrote to a file, and `\work\app` stands for the crate's
folder. Versions: mocha 12.0.3, vitest 5.1.2, jest 30.5.2, node 22.14.0, Python 3.12.9, mypy 2.5.0,
biome 2.6.12, oxlint 1.99.0, prettier 3.10.3, eslint 10.17.0, ruff 0.17.8, turbo 2.11.17, nx 24.2.1,
lerna 10.0.1, pnpm 11.19.0.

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

## Tests by name

Small files of one failed, one skipped and two or three passed tests, to see which tests a run names
(captured 2026-12-24):

| File | Command |
| --- | --- |
| `unittest/verbose.txt` | `python -m unittest -v` (Python 3.12.9) |
| `pytest/verbose.txt` | `python -m pytest -v` (8.4.2) |
| `pytest/summary.txt` | `python -m pytest --tb=no` (9.2.0) |
| `gotest/verbose.txt` | `go test -v ./...` |
| `jest/vitest-verbose.txt` | `vitest run --reporter=verbose` (5.1.2) |
| `jest/jest-verbose.txt` | `jest --verbose` |

## Test files that fail as a whole

In the `whole` folders (captured 2026-12-26), each file of a run is broken in one way: it throws, a file
it loads throws, it can't be parsed, or something it loads isn't there. `odd` has rarer ends of a node
process. Beside `/work/`, the folders of Python and node were replaced with `C:\Python312` and
`C:\nodejs`.

| Files | Command |
| --- | --- |
| `node-test/whole/<version>-tap.txt`, `-spec.txt` | `node --test --test-reporter=tap` or `=spec` (18.18.2, 20.19.4, 22.14.0, 26.15.1) |
| `jest/whole/jest.txt`, `jest.json` | `jest`, `jest --json` (30.5.2) |
| `jest/whole/jest29.txt` | `jest` (29.7.0), also with a dependency that jest can't parse |
| `jest/whole/vitest.txt` | `vitest run` (5.1.2) |
| `mocha/whole/*.txt` | `mocha` with one broken file each (12.0.3) |
| `pytest/whole/pytest.txt`, `pytest.xml` | `python -m pytest --junitxml` (9.2.0, Python 3.12.11) |
