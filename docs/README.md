# preci docs

preci runs your CI checks on your laptop before `git push`. A push that fails there starts no hosted
CI run, and your coding agent gets a few lines that say what to fix.

**New here?** [Start in two minutes](getting-started/solo.md), or paste
[one message](agents/install.md) into your coding agent and let it do the work.

**Something is in your way right now?** Find the message in [Troubleshooting](troubleshooting.md).

## Start

- [Start in two minutes](getting-started/solo.md): from nothing to a push that stops when a test fails
- [Install, update, remove](getting-started/install.md): every way to get preci, and to get rid of it
- [Let your agent install it](agents/install.md): one message to paste into your coding agent

## Coding agents

- [What each agent gets](agents/compare.md): the differences on one page, and what to do for any other agent
- [Saying yes to new commands](agents/saying-yes.md): how a person agrees, in Claude Code or in a terminal
- [Claude Code](agents/claude-code.md): checks before each push, and a short report when one fails
- [Codex](agents/codex.md): the same for Codex, and the step only you can do
- [Copilot CLI (beta)](agents/copilot.md): built from GitHub's documentation, not tried in a real session
- [Cursor (beta)](agents/cursor.md): built from Cursor's documentation, not tried in a real session
- [Git hook](agents/git-hook.md): every push from a repo is checked, whoever types it
- [Any other agent](agents/any-agent.md): what works with an agent that has no page of its own
- [VS Code](editors/vscode.md): failures in the Problems panel, built from the source

## Guides

- [Pay less for hosted CI](guides/ci-cost.md): stop failing pushes, and don't pay twice for what passed
- [Use it with GitHub Actions](guides/github-actions.md): which workflow steps run here, and how to read a hosted failure
- [Choose your checks](guides/checks.md): add, change, order and turn off checks in `.preci.yml`
- [Set up a team](getting-started/team.md): the same checks for everyone and for many repos, without a server
- [What a repo with preci looks like](guides/example-repo.md): two files to copy, from this repo and for a web app
- [Monorepo](guides/monorepo.md): run only what a change touches
- [Slow checks](guides/slow-tests.md): shorter waits before a push
- [Flaky tests](guides/flaky-tests.md): tell a flaky test from a real failure
- [Memory](guides/memory.md): many agents on one computer without running out
- [When an agent is cut off](guides/long-runs.md): take up a long run where it is
- [Repair formatting and lint](guides/fixes.md): one command to repair, one to take it back
- [Test prompts and agents](guides/evals.md): run evals with a score to reach and a budget

## Understand it

- [Concepts](concepts.md): checks, the base branch, labels, modes and the test guard
- [How it works, and what it touches](how-it-works.md): what runs, what is written, what leaves your computer
- [Questions](faq.md): short answers, with a link to the long one

## When something is wrong

- [Troubleshooting](troubleshooting.md): what each message means, and the way out

## Reference

- [Command line](reference/cli.md): every command, option and exit code
- [`.preci.yml`](reference/config.md): every key
- [MCP tools](reference/mcp.md): what an agent can ask preci
- [Policy files](reference/policy-files.md): the files of a repo with shared checks

## Org server (optional)

- [Run your own server](getting-started/org-self-host.md): signed results on pull requests, for an org that needs them
- [Kubernetes](getting-started/kubernetes.md): the server from a Helm chart
- [GitHub Enterprise Server](getting-started/github-enterprise.md): what is different there
- [GitLab](getting-started/gitlab.md): merge requests, and what nobody has tried yet
- [Bitbucket Cloud](getting-started/bitbucket.md): pull requests, and the limits to know first
- [Build hosts](build-hosts.md): let another computer run the checks a laptop shouldn't
- [Server API](reference/api.md): every endpoint

To change preci itself, or these pages, read
[CONTRIBUTING.md](../CONTRIBUTING.md). To report a security problem, read [SECURITY.md](../SECURITY.md).
