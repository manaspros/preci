# Contributing

## Set up

You need Rust 1.89 or newer and git. The fixture tests also run real test suites, so install Node,
Python with `pytest`, and Go. CI uses the same.

```sh
cargo test --workspace
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
```

preci supports Linux, macOS and Windows. Keep paths, processes and line endings in mind for all
three.

## How changes are checked

Install preci ([install](docs/getting-started/install.md)), run `preci add git-hook`, and push. Your
computer then runs the checks of `.preci.yml` whose `paths` your change touches. They also need Rust
1.89 (`rustup toolchain install 1.89`), Node 20 or newer, and on Windows the `sh` of Git for Windows.
Changed commands in `.preci.yml` count once they are on `main`, and preci asks a person to approve
them.
The tests run several times faster with `cargo install cargo-nextest --locked`; without it they run
with plain cargo.

GitHub does what your computer can't ([why it looks like this](docs/guides/example-repo.md)):

- A pull request that is ready for review: tests and exit tests on Linux and macOS (`ci.yml`). A draft
  starts nothing. A pull request from a fork also gets Windows and the quick checks.
- A `v*` tag: everything on all systems, with containers, Helm and VS Code, then the release
  (`release.yml`).
- A change to the website on `main`: `site.yml`.

To run everything yourself: `preci run --all`, with a preci that has `--all`, or
`cargo test --workspace` and `cargo test -p preci-e2e -- --include-ignored`.
For all systems: `gh workflow run release.yml --ref <branch>`, which publishes nothing.

## Crate map

| Crate | What is in it |
|---|---|
| `preci-cli` | The `preci` binary, the commands, and the run pipeline |
| `preci-core` | Config model and schema, git calls, report types, hashing |
| `preci-discover` | Finding checks when there is no `.preci.yml` |
| `preci-runner` | Running checks, process trees, the pass cache |
| `preci-digest` | Report and log parsers, and the digest |
| `preci-index` | The SQLite search index and retention |
| `preci-guard` | Test-integrity rules |
| `preci-flaky` | Failure fingerprints and history |
| `preci-mcp` | The MCP server |
| `preci-attest` | Signed run statements and policy bundles |
| `preci-agents` | Agent and git hook adapters, reversible installs |
| `preci-testkit` | Shared fixtures for tests |
| `preci-fake-tool` | A stand-in tool used by tests |
| `preci-e2e` | The end-to-end exit test, in `tests/e2e` |
| `xtask` | Generates and checks the docs |

Fixture repos are in `examples/fixtures/`.

## Add a parser in 4 steps

A tool whose plain output has a shape of its own needs no setting: save the output, write the test in
`crates/preci-digest/tests/parse_text.rs`, and add the parser to `tools` in `parse/text.rs`. It must
find nothing in the output of other tools. The steps below are for a structured report, or for a
text format that has to be named in the config.

1. Save real output from the tool under `crates/preci-digest/tests/data/<tool>/`, and write a
   failing test in `crates/preci-digest/tests/parse.rs`.
2. Add a variant to `ReportFormat` (structured report) or `ParserKind` (text log) in
   `crates/preci-core/src/config.rs`. Update the schema with
   `PRECI_BLESS=1 cargo test -p preci-core --test config`.
3. Write `crates/preci-digest/src/parse/<tool>.rs`, and call it from `parse_report` or
   `parse_text` in `parse/mod.rs`. Follow the conventions at the top of that file.
4. If preci can ask the tool for that report itself, add it to `inject_reporter`. Then run
   `cargo run -p xtask -- docs` and `cargo test --workspace`.

## Add an agent adapter in 4 steps

1. Read the agent's current hook and MCP documentation. Write failing tests in
   `crates/preci-agents/tests/` for the files the install must write, and for removing them.
2. Implement the `Part` trait in `crates/preci-agents/src/<agent>/`. Plan edits only. The install
   framework applies them, records them and undoes them.
3. Add the hook handlers under `preci hook <agent>` in `crates/preci-cli/src/cmd/hook/`. A call
   that is not a push or PR command must exit at once, and a failure inside preci must never
   block the agent.
4. Register the part in `crates/preci-cli/src/parts.rs`, add a page in `docs/agents/`, and run
   `cargo run -p xtask -- docs`.

## Docs

`docs/reference/` is generated. Do not edit it by hand.

```sh
cargo run -p xtask -- docs                   # write the reference
cargo run -p xtask -- docs --check           # fail if it is out of date
cargo run -p xtask -- docs --check-commands  # run the marked commands in the docs
```

In a doc, `<!-- run -->` before a `sh` block makes the last command run it in a throwaway copy of a
fixture repo, with a temporary home folder. The markers are described in `xtask/src/commands.rs`.

The website is built from the same files. Look at it on http://localhost:4000/docs/ while you write (needs Node 20
or newer):

```sh
npm start --prefix site/docs
```

- `docs/README.md` is the start page and the menu. A page that it doesn't list fails the build, and so does a dead link.
- A page starts with what the reader gets from it, and ends with **Next**.
- Each fact has one place. Link to it instead of repeating it.
- A heading in `docs/troubleshooting.md` that quotes a message must match the text in the code. A test checks it.

## Releases

A pushed `v*` tag publishes through `.github/workflows/release.yml`, after `before-release.yml` is
green. Its publishing jobs are in the
GitHub environment `release`, which asks nobody until you add a reviewer: on GitHub, open
**Settings > Environments > release**, turn on **Required reviewers** and add one. Keep the
publishing tokens as secrets of that environment.

## Sign your commits

Contributions are under the Apache-2.0 license, with the
[Developer Certificate of Origin](https://developercertificate.org/). Add the sign-off line with
`git commit -s`.
