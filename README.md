# Stop spending money on CI checks you can run yourself

## The problem

Your coding agent pushes. Hosted CI starts, and you pay for the minutes. A test fails. The agent
reads thousands of log lines, changes one line and pushes again. You pay again, for every try, and
most of those tries could have failed on your own computer.

If Claude Code, Codex or another agent pushes to your repo all day, that is your CI bill.

**preci runs the checks on your computer, before the push leaves it.** If they fail, the push stops,
and the agent gets a few lines that say what to fix. Nothing hosted starts.

## The results

Both are real runs from building preci:

| | Hosted CI | With preci |
|---|---|---|
| **An agent pushed `Cargo.toml` with one line in it twice** | 16 jobs, 15 failed | 0 jobs. The push was stopped in about 8 seconds |
| What it cost | 17 minutes, $0.41 at list price | $0 |
| **A test failed on three systems. What the agent has to read** | 7,027 lines of log | 12 lines |

This is what preci says about that first push:

```text
$ git push
preci ✗ 2 of 19 checks failed, 17 skipped (run r_e67928ce, 9s, base origin/design/preci@c99ba16)

✗ check/format  failed (4.7s)
                `cargo metadata` exited with an error: error: duplicate key  Cargo.toml:97
- check/clippy  skipped, a check it needs did not pass
- check/test  skipped, a check it needs did not pass
✗ phase1/phase-1-exit-test  failed (4.0s)
                error: duplicate key  Cargo.toml:97
- 15 checks run only in hosted CI: check/docs, version/version-sed-n-s-version-1-p-cargo-toml-h, build/build and 12 more
Next step:
  preci log r_e67928ce check/format --lines 1-9
```

## Install

You need git and [Rust](https://rustup.rs) 1.89 or newer.

```sh
cargo install --git https://github.com/manaspros/preci preci-cli --locked
```

Then go to your repo and start it:

```sh
preci
```

It finds the checks you already have, asks what you want, and sets it up. No account, no server, no
config to write. `preci remove <part>` takes any part out again.

![The guided setup: a list of parts to turn on, such as Claude Code, Codex and the git hook](docs/assets/setup.png)

[Getting started](docs/getting-started/solo.md) goes from nothing to your first blocked push.
**Is an agent doing the setup?** Give it [this page](docs/agents/install.md).

It works with Claude Code, Codex and plain `git push`, uses the `git` and `gh` you already have, and
is free under Apache-2.0.

### What it will run

preci reads your scripts and your GitHub workflows, and shows the list before it saves it as
`.preci.yml`. A workflow step runs on your computer only if preci knows every command in it as a
check. Releases, deploys, installs and anything it doesn't know stay in hosted CI, with the reason
next to them. The file is yours to edit.

## What it costs you now, and with preci

| | Hosted CI only | With preci |
|---|---|---|
| A push that fails | A hosted run each time | Nothing hosted. It fails on your computer |
| A push that passes | A hosted run | None, if you use [signoff](docs/getting-started/team.md#let-hosted-ci-skip-passed-commits). Otherwise one |
| What the agent reads after a failure | The log | At most 1,600 characters |
| Your main branch, releases, deploys | Hosted | Hosted. Keep it that way |

GitHub's standard runners are free for public repositories. There you save the waiting, not the money.

`preci add stats` counts the pushes that were held back, and estimates the minutes you did not use.

## It won't take your laptop down

Several agents that build and test at once can use up all memory. preci looks at the free memory
before it starts a check, and all agents on the computer share one budget. A check that doesn't fit
waits, or runs with fewer workers. That can take longer.

If the memory runs out all the same, the result says `not enough memory`. It never counts as a pass,
and the agent isn't sent to look for a bug that isn't there. The push goes ahead unchecked, so that
the agent isn't stuck and hosted CI has the last word. Set `on_no_resources: block` to hold it
instead. [How it works](docs/concepts.md#memory)

## Take only the parts you want

`preci add` lists every part and says which are on. `preci remove <part>` takes one out again,
including what it wrote to your agent's settings.

| Part | What you get |
|---|---|
| `claude`, `codex`, `git-hook` | Checks run when that agent, or you, push |
| `mcp` | The agent searches full logs instead of reading them |
| `guard` | A warning when a change deletes or skips tests to get to green |
| `flaky` | Tests that fail now and then get their own label |
| `ci` | Hosted failures in the same short form: `preci ci` |
| `fix` | `preci fix` repairs what a formatter or linter found, and `--undo` takes it back |
| `signoff` | Hosted CI skips commits that passed here |
| `shared` | One git repo holds the checks for many repos |

## One person or a whole company

It is the same setup. Put the checks that several repos need into one git repo, and name it in each
of them. A change counts once its pull request is merged there. A check that is turned off there is
off everywhere, and preci says who turned it off and why.

[preci for a team](docs/getting-started/team.md) has the steps.

## Know the limits

- A local pass is not proof. Anyone can write the signoff trailer by hand. If you need signed
  results, there is an optional [server](docs/getting-started/org-self-host.md).
- Checks run on your computer with your permissions, not in a sandbox.
- A pass on your computer says nothing about other operating systems.
- A test that already fails on the base branch still blocks the push. It gets a label that says so.
- preci reuses a pass while the files git knows stay the same. It doesn't notice a changed `.env` or a
  new version of a tool. `preci run --fresh` runs everything again.
- On a busy computer a push takes longer. Asking git what changed can then take more time than a
  small check.
- `git push --no-verify` skips the git hook.
- preci is new. Most of it has only been run on Windows so far. The code builds for macOS and Linux.

[Concepts and limits](docs/concepts.md) has the rest.

## Docs

- Setup: [on your own](docs/getting-started/solo.md), [team](docs/getting-started/team.md),
  [for an agent](docs/agents/install.md)
- Agents: [Claude Code](docs/agents/claude-code.md), [Codex](docs/agents/codex.md),
  [Copilot CLI](docs/agents/copilot.md) and [Cursor](docs/agents/cursor.md) (both beta),
  [git hook](docs/agents/git-hook.md)
- Reference: [command line](docs/reference/cli.md), [`.preci.yml`](docs/reference/config.md),
  [MCP tools](docs/reference/mcp.md)
- [Contributing](CONTRIBUTING.md) and [Security](SECURITY.md)
