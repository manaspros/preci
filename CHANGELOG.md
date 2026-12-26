# Changelog

## Unreleased

- `preci run --clean` checks a clean copy of the last commit, without files that git doesn't have and variables that only
  your shell sets. No server needed. `clean: true` in `.preci.yml` does it at every push and
  pull request.
  [Clean runs](docs/concepts.md#clean-runs).
- `pass_env: [NAME]` in `.preci.yml` passes a variable of your shell to `setup` and the checks of a clean run and of
  `preci verify`, such as the token for a private registry. A person approves each name. Build hosts pass none.
- Changed: `preci verify` no longer passes all variables of your shell to `setup` and the checks, and nothing that leads into
  your working copy, such as `node_modules/.bin` in the `PATH`. If a variable is missing, the run names it. Add it to
  `pass_env`.
- Changed: checks in `preci verify` and on build hosts run with `CI=true`.
- When there is no test count of the base to compare with, `preci run` and `preci explain` say so. With `guard: block` a push
  says it too, and goes ahead.
- Fixed: the test guard could be passed by running the same branch twice. preci 0.1.0 found fewer tests in the first run, and
  not in the second one, which took the result from the cache: with `guard: block` the push then went through, and with
  `guard: warn` the warning was gone. A run on `main` with deleted tests that were not committed was passed the same way.
- Fixed: one check whose tests preci can't count, here or on the base branch, turned off the comparison for all other
  checks. So did `preci run --only <check>` on the base branch. Checks that were not compared are named now.
- Fixed: a run on the base branch that left tests out, such as a failed one or one in a sparse checkout, hid lost tests. The
  highest number of tests among the saved runs of that commit counts now, also of a failed run. The message names the run,
  its number and what to do when it is too high. preci keeps that run when it deletes old ones.
- When fewer tests come from a cached check, the message names `preci run --fresh`, which counts them again.
- Fixed: on Windows a check or `setup` that names its program by a path, such as `.venv/Scripts/python.exe`, starts the one
  in the folder that it runs in. Until now it was looked for from the folder that preci was started in.
- Fixed: when its output could not be written, such as to a full disk, preci ended without a word, and with exit code 0 when
  the checks had passed. Now it says so and exits with 1. A hook that could not write that it holds a push let the push
  through in Copilot, Cursor and Grok Build. Now it holds it.
- Fixed: with some git versions, such as 2.46, preci said that a file is not on this computer when git was only not allowed
  to open it, and gave a command that could not help.
- A check that is long or short of memory here, and that a workflow of this repo runs too, gets one line that offers
  `preci ci-only`. It is said once, again only for a much longer or shorter time than before, and `--keep` ends it.
- `preci init` and the setup name checks that are likely heavy.
- `preci cores half` limits the workers that preci asks the tools of all running checks for; a check that finds no
  core free waits.
- In a container or sandbox with little memory, preci measures all of a check on Linux and macOS, also what a package manager
  starts in a group of its own. Checks on a computer with two cores are no longer twice as slow.
- In a container too small for a larger heap, a Node.js check that ran out of its own is `not enough memory`, not a
  failure of your code.
- Where the system allows no more processes or threads, preci says so.
- A check that is stopped on Linux and macOS also ends what runs in a process group or session of its own, such as
  a script of pnpm. It leaves your own browser, editor or app that the check opened, and it names in the check's log
  what else it ended.

## 0.1.0 (2026-12-26)

The first release. preci runs your CI checks on your computer before `git push`. A push that fails there never reaches
GitHub, and your coding agent gets a few lines that say what to fix.

One program for Linux, macOS and Windows, on x86-64 and ARM64. You need git 2.30 or newer. No account and no server.
[Install it](docs/getting-started/install.md).

### Checks

- Finds checks in `.preci.yml`, a CI entry point, your GitHub workflows, your scripts or the usual command of the
  language. Steps of a workflow that don't run here stay on hosted CI, with the reason.
- Without a `.preci.yml`, only direct calls of known check tools run without asking. Other checks are offered, and you
  pick them with `--pick NAME@NUMBER`. What visibly deploys or deletes is never offered.
- Runs checks in parallel and reuses a pass until something that it knows of has changed. `paths` and `when` run only
  what a change needs.
- Before the checks run, preci asks the remote for your default branch, so that everybody runs the newest checks. A new
  command from there waits until a person approved it. Meanwhile the checks approved earlier run, for at most seven
  days.
- A push waits at most 25 minutes. What is not finished by then is named as not checked. `preci ci-only <check>` leaves
  a slow check to hosted CI.
- A run that takes longer than your agent waits goes on in the background. `preci wait` takes it up.
- All runs of one user share a memory budget. A check that ran out of memory is never a pass.
- `preci -- <command>` gives any one command the same memory protection.

### Failures

- A short report with the failed test, the line and the next command. The full log stays on your computer.
- Old lint, formatting and type errors only warn, when preci can prove that the base branch has them. A failed test or
  build holds the push, also an old one.
- What fails a run without failing a test is named too, such as a vitest worker that did not start.
- Labels for a new failure, a failure that the base branch has too, and a flaky test.
- A test guard that warns when tests are skipped or deleted, or checks are weakened. If git can't tell it what changed,
  it says so.
- Search in the logs with `preci search` and `preci log`, or through MCP.

### Coding agents

- Claude Code and Codex: checks before a push or a pull request.
- Every agent and every person: a git hook.
- Beta, built from the agent's documentation and not tried in a real session: Copilot CLI, Cursor, Grok Build in the
  terminal, Factory Droid, Devin and Qwen Code.
- A skill file for agents that read one.
- `preci setup --agent` lets your agent install preci and answers in JSON.
- In Claude Code 2.1.246 or newer you approve new commands and guard findings in the session. Everywhere else you use
  `preci approve` in a terminal. An agent can't answer for you.
- If you don't want to be asked about check commands, run `preci approve agents on` once. Agents then approve them with a
  reason, tell you, and `preci approve undo` takes it back. It is off until you type the code. Guard findings, new
  addresses, orgs, evals, build hosts, names in `pass_env` and what you said no to stay with you. A no also ends what
  an agent had approved of it.

### Parts and commands for more

- `memory`: Claude Code starts its own builds and tests through `preci --`.
- `preci hosted`: GitHub skips the jobs whose checks passed on your computer, or the workflows that only check are
  turned off. It is an honor system.
- `signoff`: a commit status that tells reviewers that the checks passed. It skips nothing.
- `ci`: the same short report for a failed GitHub Actions run, through `gh`.
- `fix`: repairs what a formatter or linter found, with a way back.
- `stats`: what preci stopped and skipped, counted on your computer only.
- `shared`: many repos use the checks of one git repo. `preci propose` opens the pull request for a change.
- `evals`: measures prompts and agents within a budget. It calls the model with your own API key.

### For organizations

- An optional server that records signed results on pull requests, with policies for all repos, and build hosts that run
  checks for other computers. No server program or image is published: you build it from the source.

### Limits

- Mostly run on Windows so far.
- Checks run with your permissions. preci is not a sandbox.
- `git push --no-verify` skips the git hook.
- A change to `.env` or to an installed tool is not noticed. `preci run --fresh` checks again.
- The VS Code extension is not on the Marketplace. You build it from the source.
