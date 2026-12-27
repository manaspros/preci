<p>
<picture>
  <source media="(max-width: 600px) and (prefers-color-scheme: dark)" srcset="docs/assets/hero-phone-dark.svg">
  <source media="(max-width: 600px)" srcset="docs/assets/hero-phone-light.svg">
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/hero-dark.svg">
  <img src="docs/assets/hero-light.svg" width="100%" alt="preci runs your CI checks locally. The name is split by a line: pre is your laptop, ci is hosted CI. Every push from you and your agents is checked on the laptop first. This push failed there, so 16 hosted CI jobs never start and $0.41 is not spent.">
</picture>
</p>

<h1 align="center">Stop paying for CI runs that were always going to fail</h1>

preci runs your CI checks on your laptop before `git push`. You pay less for hosted CI, your coding
agent burns fewer tokens, and everyone who uses it runs the same checks.

macOS and Linux:

```sh
curl -fsSL https://preci.manaschoudhary.dev/install.sh | sh
```

Windows, in PowerShell:

```powershell
irm https://preci.manaschoudhary.dev/install.ps1 | iex
```

Then open a new terminal and run `preci` in your repo. Free and open source, for Claude Code, Codex and plain `git push`.

## Highlights

**Pay less**

- **A push that fails here costs $0.** It stops before a hosted run starts.
- **Passed commits can skip hosted CI**, with [`preci hosted`](docs/getting-started/team.md#let-hosted-ci-skip-passed-commits).
  GitHub skips each job whose checks passed on your laptop.
- **See what you saved.** `stats` estimates the hosted minutes of stopped pushes.

**Save tokens**

- **Only the problem, not the log.** The test, the line, the next command: 99.7% less to read in the
  run below.
- **Hosted failures, just as short**, with `preci ci`.
- **Search in the full logs** instead of reading them, with `mcp`.
- **No hunting for old bugs.** `NEW` is yours. `BASE-FAILING` was broken before you: old lint,
  formatting and type errors only warn. `FLAKY` passes and fails on the same code.

**Build faster**

- **No waiting for a hosted runner** to hear that a test fails.
- **Passed checks are reused** until something changes. The rest run in parallel.
- **Lint and formatting repaired** with `preci fix`, only when asked. `--undo` takes it back.
- **Many agents, one memory budget.** A check of preci that doesn't fit waits. Out of memory is never
  a pass: hosted CI checks it then. [More](docs/concepts.md#memory) <!-- p7 -->
- **Several agents at once.** 8 runs of the lint, types and unit tests of Vue, started together, finished
  in 3 min 53 s on one laptop. [Numbers](docs/faq.md#how-many-ci-runs-fit-on-my-laptop-at-once)
- **Long runs go on** when Claude Code's shell stops waiting.

**Same CI for everyone**

- **The checks live in your repo**, not in one person's setup. A change counts once it is merged.
  You approve new commands once per computer.
- **Nothing to move.** preci finds them in your scripts and GitHub workflows, and asks before it runs
  what it doesn't know.
- **Turn a check off, with a reason.** Every run lists it as off.
- **A warning when tests are deleted or skipped** to get to green.
- **Same checks in many repos**, if you want that.
- **Take only the parts you want.** No account, no server.

## Reduce your GitHub Actions cost

<p>
<picture>
  <source media="(max-width: 600px) and (prefers-color-scheme: dark)" srcset="docs/assets/how-phone-dark.svg">
  <source media="(max-width: 600px)" srcset="docs/assets/how-phone-light.svg">
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/how-dark.svg">
  <img src="docs/assets/how-light.svg" width="100%" alt="The same broken push, twice. Without preci: 16 hosted jobs start, 15 fail, 17 billed minutes, $0.41, and the agent pushes again. With preci: the push is stopped on the laptop after about 8 seconds, the agent gets a few lines that say what to fix, 0 hosted jobs start, $0.">
</picture>
</p>

<p align="center"><sub>A real commit from building preci: one line in <code>Cargo.toml</code> twice. Cost at GitHub's list price.</sub></p>

A push that passes still starts your hosted workflows, unless you use `preci hosted`. Releases
and deploys stay hosted. On public repos GitHub's standard runners are free: you save time, not money.

<details>
<summary>The blocked push as text</summary>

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

## CI for coding agents

<p>
<picture>
  <source media="(max-width: 600px) and (prefers-color-scheme: dark)" srcset="docs/assets/digest-phone-dark.svg">
  <source media="(max-width: 600px)" srcset="docs/assets/digest-phone-light.svg">
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/digest-dark.svg">
  <img src="docs/assets/digest-light.svg" width="100%" alt="One failed CI run, drawn to scale with one mark per line: a log of 7,027 lines, next to the 12 lines preci gives the agent.">
</picture>
</p>

## Install

Use the [one line for your system](docs/getting-started/install.md) from the top, then:

```sh
cd your-repo
preci
```

<p>
<picture>
  <source media="(max-width: 600px) and (prefers-color-scheme: dark)" srcset="docs/assets/setup-phone-dark.svg">
  <source media="(max-width: 600px)" srcset="docs/assets/setup-phone-light.svg">
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/setup-dark.svg">
  <img src="docs/assets/setup-light.svg" width="100%" alt="The guided setup in the terminal: a list of parts to turn on, such as Claude Code, Codex and the git hook.">
</picture>
</p>

[Start here](docs/getting-started/solo.md), or [let your agent do it](docs/agents/install.md).

## Shared CI checks for many repos

Optional: many repos can use the checks of one git repo. [Set up a team](docs/getting-started/team.md)

<p>
<picture>
  <source media="(max-width: 600px) and (prefers-color-scheme: dark)" srcset="docs/assets/central-phone-dark.svg">
  <source media="(max-width: 600px)" srcset="docs/assets/central-phone-light.svg">
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/central-dark.svg">
  <img src="docs/assets/central-light.svg" width="100%" alt="Example of shared CI checks for many repos: the central git repo acme/ci-checks has the checks test and lint on, and e2e off with the reason &#x27;The test account is locked&#x27;. After one merged pull request there, the repos web, api and app all run test and lint, and e2e is off in all three.">
</picture>
</p>

## Parts

`preci add` lists them. `preci remove <part>` takes one out.

| Group | Parts |
|---|---|
| On from the start | `guard`, `flaky` |
| Check your pushes | `claude`, `codex`, `git-hook`; in beta `copilot`, `cursor`, `grok`, `droid`, `devin`, `qwen`; `skill` for other agents |
| Extras | `mcp` (log search), `memory`, `signoff`, `stats`, `ci`, `fix`, `shared` |
| Rarer | `evals` measures prompts within a budget, `hosts` runs checks on another computer, `server` signs results |

## Limits

- **New.** Mostly used on Windows so far. The tests pass on Windows, macOS and Linux.
- **Not all of CI.** Steps that preci doesn't know stay hosted, with the reason.
- **Not proof.** Anyone who can write to the repo can set the signoff, or the mark that skips a job. An optional
  [server](docs/getting-started/org-self-host.md) signs results.
- **Not a sandbox.** Checks run with your permissions, and only on your operating system.
- **Not a lock.** `git push --no-verify` skips the git hook.
- A new `.env` or tool version isn't noticed. `preci run --fresh` checks again, and `preci run --clean` checks
  your last commit without files that only you have.
- On a busy computer a push takes longer.

[All concepts and limits](docs/concepts.md)

## Docs

- **Setup:** [on your own](docs/getting-started/solo.md), [team](docs/getting-started/team.md),
  [for an agent](docs/agents/install.md)
- **Agents:** [Claude Code](docs/agents/claude-code.md), [Codex](docs/agents/codex.md),
  [Copilot CLI](docs/agents/copilot.md) and [Cursor](docs/agents/cursor.md) (both beta),
  [any other agent](docs/agents/any-agent.md), [git hook](docs/agents/git-hook.md)
- **Reference:** [command line](docs/reference/cli.md), [`.preci.yml`](docs/reference/config.md),
  [MCP tools](docs/reference/mcp.md)
- [Contributing](CONTRIBUTING.md) and [Security](SECURITY.md)

Apache-2.0
