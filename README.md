<p align="center">
  <img src="docs/assets/banner.svg" alt="preci. Failed pushes stop on your laptop." width="100%">
</p>

<h3 align="center">Stop paying for CI runs that were always going to fail</h3>

<p align="center">
  <a href="#-install"><b>🚀 Install</b></a> &nbsp;&nbsp;
  <a href="#-what-your-agent-sees"><b>👀 See it</b></a> &nbsp;&nbsp;
  <a href="#-pick-your-parts"><b>🧩 Parts</b></a> &nbsp;&nbsp;
  <a href="#-limits"><b>🚧 Limits</b></a> &nbsp;&nbsp;
  <a href="#-docs"><b>📚 Docs</b></a>
</p>

Your coding agent pushes, hosted CI fails, you pay. It fixes one line and does it again.
**preci runs your checks on your laptop first**, so a push that fails never gets there.

<p align="center">
  <img src="docs/assets/how-it-works.png" alt="Without preci, an agent's push starts 16 hosted CI jobs, 15 fail, and it costs $0.41. With preci, the laptop stops the same push in 8 seconds, no hosted job starts, and it costs $0." width="100%">
</p>

<p align="center"><i>A real commit from building preci: one line in <code>Cargo.toml</code> twice. Cost at GitHub's list price.</i></p>

- 💸 **Failed pushes cost $0.** They stop on your laptop.
- 🤖 **Your agent reads 12 lines, not 7,027.** The test, the line, the next command.
- 🧠 **Your laptop stays usable.** All agents share one memory budget.
- 🔌 **No account, no server.** Just the `git` and `gh` you already have.
- 🆓 **Free and open source.** For Claude Code, Codex and plain `git push`.

## 🚀 Install

You need git 2.30+ and [Rust](https://rustup.rs) 1.89+. Building takes a few minutes.

```sh
cargo install --git https://github.com/manaspros/preci preci-cli --locked
```

Then, in your repo:

```sh
preci
```

It finds the checks you already have, and asks before it changes anything.

![The guided setup: a list of parts to turn on, such as Claude Code, Codex and the git hook](docs/assets/setup.png)

First time? [Start here](docs/getting-started/solo.md). Agent doing the setup? Give it [this page](docs/agents/install.md).

## 👀 What your agent sees

![Left: the 7,027 line log of one failed CI run. Right: the 12 lines preci hands the agent](docs/assets/digest.png)

<details>
<summary>The blocked push from the first picture, as text</summary>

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

</details>

## 💰 What you pay

| | Hosted CI only | With preci |
|---|---|---|
| ❌ Push fails | A hosted run, every time | **Nothing** |
| ✅ Push passes | A hosted run | **Nothing** with [signoff](docs/getting-started/team.md#let-hosted-ci-skip-passed-commits), otherwise one run |
| 🚢 Main branch, releases, deploys | Hosted | Still hosted. Keep it that way |

Public repo? GitHub's standard runners are free there, so you save the waiting, not the money.
`preci add stats` estimates the minutes you saved.

## 🔧 How it works

1. **Find.** preci reads your scripts and GitHub workflows, and writes the checks to `.preci.yml`.
   You can edit it.
2. **Check.** You or your agent push. The checks run first, and if one fails, the push stops.
3. **Fix.** The agent gets at most 1,600 characters, fixes it and tries again on your laptop.

A workflow step runs locally only if preci knows every command in it as a check. Releases, deploys,
installs and anything unknown stay in hosted CI, with the reason shown.

**Low on memory?** A check waits, or runs with fewer workers, which can take longer. If memory still
runs out, the result says `not enough memory`, never "passed". The push then goes ahead unchecked,
so your agent isn't stuck and hosted CI decides. `on_no_resources: block` holds it instead.
[More](docs/concepts.md#memory)

## 🧩 Pick your parts

`preci add` lists them all. `preci remove <part>` takes one out, with everything it wrote to your
agent's settings.

| Part | What you get |
|---|---|
| 🤖 `claude`, `codex`, `git-hook` | Checks run when that agent, or you, push |
| 🔎 `mcp` | The agent searches full logs instead of reading them |
| 🚨 `guard` | A warning when tests are deleted or skipped to get to green |
| 🎲 `flaky` | Tests that only fail sometimes get a label |
| 📡 `ci` | `preci ci` shows hosted failures in the same short form |
| 🔧 `fix` | `preci fix` repairs formatting and lint, `--undo` takes it back |
| ✅ `signoff` | Hosted CI skips commits that passed here |
| 👥 `shared` | One git repo holds the checks for many repos |

**Team or company?** Same setup. Shared checks live in one git repo and change when a pull request
is merged there. A check turned off there is off everywhere, with who and why.
[Set up a team](docs/getting-started/team.md)

## 🚧 Limits

- **It's new.** Mostly run on Windows so far. The code builds for macOS and Linux.
- **It isn't proof.** Anyone can write the signoff line by hand. For signed results there is an
  optional [server](docs/getting-started/org-self-host.md).
- **It isn't a sandbox.** Checks run with your permissions, and only on your operating system.
- **It isn't a lock.** `git push --no-verify` skips the git hook.
- A test that already fails on the base branch still blocks the push, with a label that says so.
- A pass is reused until a file git knows changes. A new `.env` or tool version isn't noticed, but
  `preci run --fresh` runs everything again.
- On a busy computer a push takes longer.

[All concepts and limits](docs/concepts.md)

## 📚 Docs

- Setup: [on your own](docs/getting-started/solo.md), [team](docs/getting-started/team.md),
  [for an agent](docs/agents/install.md)
- Agents: [Claude Code](docs/agents/claude-code.md), [Codex](docs/agents/codex.md),
  [Copilot CLI](docs/agents/copilot.md) and [Cursor](docs/agents/cursor.md) (both beta),
  [git hook](docs/agents/git-hook.md)
- Reference: [command line](docs/reference/cli.md), [`.preci.yml`](docs/reference/config.md),
  [MCP tools](docs/reference/mcp.md)
- [Contributing](CONTRIBUTING.md) and [Security](SECURITY.md)

Apache-2.0
