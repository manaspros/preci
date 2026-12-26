# Questions

Short answers. Each links to the page that has the whole one.

## Before you start

### Does it cost anything?

No. It is free and open source, under Apache-2.0. There is no account and no paid plan.

### Does my code leave my computer?

Not with what is on from the start. preci has no telemetry and doesn't look for updates. Before it runs checks it fetches
your default branch from your own remote. No file of yours goes with that, and no id of a commit that you haven't pushed:
git names the branch it asks for, and ids of commits that this clone already has from that remote. In a fork, `gh` may ask GitHub which repo it is a fork of. Some parts that you turn on talk to GitHub or to a
server of your own: [What leaves your computer](how-it-works.md#what-leaves-your-computer).

### Does it replace GitHub Actions?

No. Your workflows stay. Failing pushes stop before they start a run, and with
[`preci hosted`](guides/ci-cost.md#stop-paying-twice) hosted CI can skip what has passed here. Releases and deploys stay hosted.

### Do I have to write a second CI config?

No. preci finds your checks in your scripts and workflows. `preci init` saves them as `.preci.yml`, and you can
[change the file](guides/checks.md).

### Who is preci not for?

A repo whose checks take longer on your computer than on GitHub, where the money for hosted runners doesn't matter. Then
preci costs you waiting time and saves nothing that you care about. If only some checks are like that, leave those to
hosted CI: [Slow checks](guides/slow-tests.md#heavy-checks).

### Which systems does it run on?

Linux, macOS and Windows. It is new and has mostly been run on Windows so far. On Windows, checks that are written for a
Unix shell need Git for Windows.

### Does it need Docker?

No. Checks run directly on your computer, with the tools that you have. So they are fast, but
[not isolated](how-it-works.md#it-is-not-a-sandbox).

## In daily use

### Can I still push when I'm in a hurry?

Yes: `git push --no-verify`. To let failing pushes through in general, set [`mode: warn`](concepts.md#modes).

### Something was broken before my change. Does it stop me?

Lint, formatting and type errors don't, if preci can prove that they were all there before. The push then goes ahead with
a warning. A broken test or build does stop it, and so does one new error. The report says which it is:
[Old failures](concepts.md#old-failures).

- To push all the same: `git push --no-verify`, in your own terminal.
- For good: repair the test, or [turn the check off](guides/checks.md#turn-a-check-off) with a reason. That counts for
  everyone once it is merged.

### Do all checks run on every push?

No. A check that passed is reused until something it watches changes, and a check with
[`paths`](guides/monorepo.md) runs only for changes to those files.

### Can my agent cheat?

It is harder than without preci. A push is checked with the checks of the default branch, so editing `.preci.yml` in the same
push doesn't help. The [test guard](concepts.md#test-guard) names tests that were deleted, skipped or weakened. An agent
can't approve that itself. New commands of a check wait for you too, unless you
[let your agents approve them](agents/saying-yes.md#let-your-agents-approve-check-commands). But it works with your
permissions: this stops mistakes and shortcuts, not an attacker.

### My agent is stuck until I type a code. Can it say yes itself?

For check commands, yes, after you run `preci approve agents on` once in a terminal. It gives a reason, you are told,
and one command takes it back. Guard findings and new addresses stay with you. Read
[what you give up](agents/saying-yes.md#let-your-agents-approve-check-commands) first.

### Several agents work at the same time. Is that a problem?

No. Each worktree has its own runs, and the checks of all of them share [one memory budget](guides/memory.md). A command
that an agent starts by itself is covered with [`preci --` in front](concepts.md#your-own-commands), and in Claude Code
`preci add memory` adds that to plain builds and tests.

### How many CI runs fit on my laptop at once?

There is no fixed number. Checks start while they fit in the memory that is left, and the rest wait in line. So more runs
take longer, and one can always run. Measured with the lint, type check and unit tests of `vuejs/core`, each run in a
worktree of its own:

| Started at once | All done after | Least free memory |
|---|---|---|
| 1 | 33 s | 9.4 GB |
| 2 | 52 s | 6.7 GB |
| 4 | 2 min 21 s | 4.5 GB |
| 8 | 3 min 53 s | 3.7 GB |

That was one measurement each, on a Windows laptop with 16 cores and 31 GB, of which about 11 GB were free. No run
failed. In one of the 8, a test of Vue that measures its own speed was too slow once and passed on the second try.
`preci status` shows what runs and what waits, and [Memory](guides/memory.md) has the rules.

### Does it commit or change my files?

Not by itself. Three parts do, when you turn them on and use them: `preci hosted` writes a condition into your
workflow files, `preci fix` repairs files, and `preci propose` opens a pull request.

### Why did my push go ahead although nothing was checked?

The computer had no memory left, the repo has no check that runs here, or the checks took longer than 25 minutes. preci
says so each time: [The push went ahead](troubleshooting.md#the-push-went-ahead-but-was-not-checked). When git can't answer
or preci itself breaks, the push is held.

## Teams

### Does everybody have to install it?

No. Who doesn't have it pushes as before, and hosted CI checks the push. `.preci.yml` in the repo does nothing by itself.

### Do we need a server?

No. Checks shared by many repos live in a [git repo of yours](getting-started/team.md). A
[server](getting-started/org-self-host.md) is only for orgs that want signed results on pull requests.

### Can a local pass be trusted?

As much as you trust the person. [What each level proves](concepts.md#trust) is in the concepts.

### Does it work with GitLab or Bitbucket?

Local checks and hooks work with any git remote. `preci ci`, `hosted`, `signoff` and `propose` are for GitHub. The org server has
support for [GitLab](getting-started/gitlab.md) and [Bitbucket Cloud](getting-started/bitbucket.md) that nobody has run
against the real thing yet.

## Next

- [Start in two minutes](getting-started/solo.md)
- [How it works, and what it touches](how-it-works.md)
