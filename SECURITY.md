# Security

## What preci runs

- **Your repo's checks**, with your permissions and your environment variables. They come from
  `.preci.yml`, or a CI script, workflow `run:` steps or package scripts. **For your own copy of
  them preci does not ask.** A `.preci.yml` that your branch or working copy changed runs, also when
  a stranger's pull request that you checked out. A person has to approve (or an agent, after
  `preci approve agents on`) the
  commands of shared checks and of an org's policy, and those that only the newest commit of the default branch
  has, in its `.preci.yml` or in a workflow. Do not run preci, or let an agent push, in a repo you would not run tests in.
  preci never deletes or writes a file at a report path that a config names. An approval covers what runs, where it runs (this computer or which kind of build host), the report file it reads, and what an eval may spend and where its model calls go. It does not cover whether a failure counts (`required`, `mode`, `when` and the score limits of an eval), how long or how often a check runs, or that a check was removed.
- Some failing tests again on the base branch, in a temporary git worktree.
- `git`, always. `gh`, only for signoff, `preci hosted` and the workflows it changed, `preci ci`, `preci stats`,
  `preci propose` and the `preci policy` commands, and in a repo with more than one GitHub remote to find the one
  it is a fork of. `claude mcp add` and `claude mcp remove`, when you add or
  remove the Claude Code part or the search tools.

## What preci writes

| Where | What |
|---|---|
| `preci/` in the repo's git folder | Run logs, reports, the search index, the pass cache, flaky history, approvals, the hook error log |
| `.preci/out/` in the repo | Test reports preci asks tools to write |
| `.git/info/exclude` | One line, `.preci/` |
| `.preci.yml` | Only with `preci init` |
| `.git/hooks/pre-push` | Only with `preci add git-hook` |
| Claude Code and Codex settings | Only with `preci add` |
| `preci/` in your config folder | What preci installed, with backups and copies of files it replaced; your on/off switches; approved commands; whether agents may approve, and what they approved; copies of shared checks; the memory budget; counts of `stats`; after `preci login` the device key |
| `preci/` in your cache folder | Clean checkouts, for the base branch and `preci verify` |
| `.github/workflows/` and `.preci.yml` | Only with `preci hosted`, after it showed the change |
| Variables `PRECI_PASSED_<commit>` of the repo on GitHub | Before a push, only if the workflows ask for them |

Logs can hold whatever your checks print, including secrets. They are not encrypted.

## What leaves your machine

preci has no telemetry. It talks to a preci server only if you set one up: your org's `preci-server`,
when `.preci.yml` has an `org:` block, or when you run `preci login` or `preci policy release`.
The server gets hashes, outcomes, durations, tool versions and fingerprints. Whole logs and source
files are not uploaded.

With each result of `preci verify` it also gets the **digest**: the summary that preci prints, at
most 1600 characters. For a failure that holds the test's name and the start of its message, and a
message can quote values from your code or test data:

```text
unit  ✗ test_pay.py::test_price  AssertionError: assert {'card': '4711'} == {'card': '4712'}
```

Whoever has the server's database or a backup can read it. The server keeps it with the result and never deletes it by itself.
A result that is not sent yet waits in the repo's git folder, at most a day. To send nothing, use
`preci verify --no-submit`.

A [build host](docs/build-hosts.md#what-the-host-sends-and-keeps) sends its own digest, up to 20
failures, each with its file, line and first message, and the id of its run. The server deletes these
30 days after the job finished.

If your org turns on the model proxy, the prompts of your evals and the answers to them pass through
the server, and with `cache_hours` it keeps the answers that long.

These can use the network:

- Before it runs checks (a push, `preci run`, `preci fix`, your agent's run tool), preci fetches the newest
  commit of the default branch from the repo's own remote with `git`, at most every five minutes, and one
  minute after a failure. It never asks for a password there. What
  takes longer than ten seconds goes on in the background, for at most five minutes. In a repo with more than one
  GitHub remote, `gh` is asked once a day which one `origin` is a fork of, and again the next time while it
  gives no answer.
- Your checks do whatever your commands do.
- In a repo whose workflows were changed with `preci hosted`: `gh` sets a variable of the repo with
  the commit id, the branch, the jobs that passed and the id of the run, and deletes old ones.
- With signoff on: `gh` posts a commit status to
  GitHub with the commit id and the number of checks that passed. `git ls-remote` is used to wait
  for the push.
- `shared` fetches the central repo with git. `preci ci` and `preci stats` read runs from GitHub with `gh`.
- Evals call the model that they test, with your key.
- The install scripts and the npm package download the release from GitHub.

An agent that reads a digest or a log sends that text to its model provider. That is between you
and your agent.

## With an org server

The docs and check text use this description of the two ways a local pass reaches a
pull request:

| Level | How a local pass reaches the PR | What it proves |
|---|---|---|
| `signoff` (solo/team, no server) | `gh` posts a commit status as the user | Honor system: "this person says it passed" (like basecamp/gh-signoff) |
| `verified` (org server) | The CLI signs an attestation, the server verifies it, and the server's GitHub App posts the `preci/verified` check run. That check is required, with the App pinned as its expected source. | Who claimed which result, for which commit and tree, under which approved config. **It doesn't prove** the run was honest on a machine the developer controls, and it isn't SLSA Build L2. The docs say this plainly. |

- The device key is a plain file protected by file permissions. The server stores the GitHub App
  key, your sign-in provider's client secret, the tokens of other forges and the keys of model
  providers in its database, in clear. Whoever reads the database or a backup has them. Use a
  separate model provider key for preci, with its own spending limit.
- No log level of the server shows these secrets. The `trace` messages of the library that
  sends requests are left out of the build.
- The signing key for policy bundles is a secret of the policy repo. The server never has it.
  Anyone who can merge to the policy repo or run its release workflow can change the policy.
- The login endpoints have no rate limit. Set one at your reverse proxy.
- Merge queue commits are not covered. A ruleset that does not pin the App, or an admin who
  bypasses it, means the check does not protect the branch.

The [self-hosting guide](docs/getting-started/org-self-host.md) has the setup and the limits.

## What the protections do not cover

- Signoff is an honor system. Anyone who can write to the repo can post the status or set the mark that skips a job.
- Approvals stop an agent that has no terminal. The approval file is not tamper-proof against a
  local user.
- With `preci approve agents on`, off until you type its code, an agent can approve new or changed
  check commands, also ones that it wrote itself. It already runs with your rights, so this takes away
  a stop against mistakes, not a wall. [What stays with you](docs/agents/saying-yes.md#let-your-agents-approve-check-commands).
  The setting is a file in preci's folder in your config folder, which is not tamper-proof either. It is
  not tied to that folder or computer: whoever can write files and set `PRECI_CONFIG_DIR` for a command
  can turn it on for that command.
- The test guard matches text patterns. It can be bypassed.
- Hooks fail open, so a crash in preci never blocks. It also means a crash lets a push through.
- A local user can remove any hook or push with `--no-verify`.

## Reporting a problem

Report a vulnerability privately with **Report a vulnerability** on this repository's Security tab.
If that button is not there, open an issue asking for a private contact, with no details in it.
