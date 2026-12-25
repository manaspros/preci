# Changelog

## Unreleased

- In Claude Code 2.1.246 or newer, you approve new commands and guard findings in the session. The agent asks for it, and only
  your answer counts. Everywhere else it is `preci approve` in a terminal, as before.
- `preci status` shows how and when each approval was given, and the next run names a new one.
- A git that the system never let run no longer makes preci wait forever: preci ends it and starts it once more. No git
  that preci started stays behind when preci is stopped.
- Lint, formatting and type errors that the base branch already has only warn: they don't hold a push. preci compares
  each finding with the base, and one that it can't prove old holds the push. A new column on an old line counts as new.
- Without a `.preci.yml`, preci runs only direct calls of check tools that it knows, and package scripts that are just
  that. Every other check is only offered, with the text that preci could read. You pick it with `--pick NAME@NUMBER`.
  Tests of a repo with a driver for a database are only offered, too. What visibly deploys or deletes is never offered.
- A push waits at most 25 minutes. What is not finished by then is named as not checked, and what failed holds the push.
- `preci ci-only <check>` leaves a slow check to hosted CI. A workflow's plain `paths` filter decides which checks run.
- A check that failed only because another check had a file there for a moment, such as a linter beside a test tool, runs
  once more, alone, and that result counts.
- When git gives the test guard no answer, the guard says so instead of finding no changes. `guard: block` holds the
  push; `guard: warn` lets it go, and the run counts for neither signoff nor `preci verify`.
- The test guard sees the old lines of a file that became a link or a submodule.
- preci asks once more for approval of commands whose check has a `report`, runs on a build host or is an eval. Other
  approvals stay. Each eval now needs an approval of its own.
- preci no longer deletes, empties or writes a file at a path that a config names. A report counts when the check wrote it;
  otherwise preci reads the output. For `go-test-json` it no longer writes go's JSON to that path.
- When a test check's tests are no longer counted, though the base branch had a count, preci says so. It holds the push when
  the branch changed the check or committed a report that the check didn't write.
- When a test file fails as a whole, the answer has the error that stopped it, with file and line: for `node --test`, and
  for files that jest, vitest or pytest can't load.
- A branch name from a git server is used only if git takes it for one, and fetching it writes no ref.
- Before it runs checks, preci asks the remote for its default branch, where the push goes, so that everybody runs
  the newest checks. A command that only that branch has waits for `preci approve policy`. Meanwhile the whole set of
  checks approved earlier runs, for at most seven days; nothing runs while shared checks or an org's policy wait.
- A new `shared` or `org.server` address that only the default branch names is not contacted until a person approves
  it, your checkout names it or this computer has used it.

## 0.1.0

The first release. preci runs your CI checks on your computer before `git push`. A push that fails there never reaches
GitHub, and your coding agent gets a few lines that say what to fix.

One program for Linux, macOS and Windows, on x86-64 and ARM64. You need git 2.30 or newer. No account and no server.
[Install it](docs/getting-started/install.md).

### Checks

- Finds checks in `.preci.yml`, a CI entry point, your GitHub workflows or common scripts. Steps it doesn't know stay on
  hosted CI, with the reason.
- Runs checks in parallel and reuses a pass until something that it knows of has changed.
- `paths` and `when` run only what a change needs. Good for monorepos.
- `preci run --all` runs every check that can run here, and `--only` runs the checks you name, also when their `paths` didn't change.
- `preci init` writes `.preci.yml`. A change to it counts once it is merged, and you approve new shared commands once per
  computer.
- All runs of one user share a memory budget. A check that ran out of memory is never a pass.
- A run that takes longer than your agent waits goes on in the background. `preci wait` takes it up.

### Failures

- A short report with the failed test, the line and the next command. The full log stays on your computer.
- Labels for a new failure, a failure that the base branch has too, and a flaky test.
- A test guard that warns when tests are skipped or deleted, or checks are weakened.
- Search in the logs with `preci search` and `preci log`, or through MCP.

### Coding agents

- Claude Code and Codex: checks before a push or a pull request.
- Every agent and every person: a git hook.
- Beta, built from the agent's documentation and not tried in a real session: Copilot CLI, Cursor, Grok Build in the
  terminal, Factory Droid, Devin and Qwen Code.
- A skill file for agents that read one.
- `preci setup --agent` lets your agent install preci and answers in JSON.

### Parts you can turn on

- `signoff`: your workflow skips the jobs of a commit that passed on your computer. It is an honor system.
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
