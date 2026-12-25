<!-- fixture: python-pytest -->

# Set up a team

Everyone runs the same checks before a push, and a change to them goes through a pull request. Your computers, git and
`gh` do it all: there is no server, no login and no dashboard.

You need `preci` on each developer's computer ([install](install.md)), and a repo cloned
from a remote on its default branch. For pull requests with `preci propose` you also need `gh`,
logged in. The commands run in a POSIX shell (on Windows, Git Bash).

## 1. Write down the checks of a repo

<!-- run contains="Saved .preci.yml" -->
```sh
preci init --yes
```

<!-- run -->
```sh
git add .preci.yml
git commit -m "Add preci checks"
git push
```

preci reads `.preci.yml` from the newest commit of your default branch. It looks there before it checks
a push, so a change counts for everyone once its pull request is merged, also on older branches. A new
command there [waits until a person agreed](../concepts.md#new-commands). The [config reference](../reference/config.md) lists every key.

## 2. Share checks between repos

Checks that several repos need go into a git repo of their own, the central repo. This makes its
files in a new folder with the name of the repo, here `ci-checks`:

<!-- run contains="gh repo create acme/ci-checks" -->
```sh
preci policy init acme/ci-checks
```

The files hold no checks yet, only examples in comments. Write yours in `org.yml` and commit:

```yaml
name: acme
allow:
  - [npm, test]
checks:
  test:
    run: [npm, test]
    kind: test
```

Nothing is on GitHub yet. To publish the repo, run the `gh repo create` command that preci printed.

`allow` lists the beginnings of the commands that the central repo may use. `teams/<name>.yml` and
`repos/<name>.yml` add checks for some repos only. The
[reference](../reference/policy-files.md) lists every key.

<picture>
  <source media="(max-width: 600px) and (prefers-color-scheme: dark)" srcset="../assets/central-phone-dark.svg">
  <source media="(max-width: 600px)" srcset="../assets/central-phone-light.svg">
  <source media="(prefers-color-scheme: dark)" srcset="../assets/central-dark.svg">
  <img src="../assets/central-light.svg" width="100%" alt="Example of shared CI checks for many repos: the central git repo acme/ci-checks has the checks test and lint on, and e2e off with the reason &#x27;The test account is locked&#x27;. After one merged pull request there, the repos web, api and app all run test and lint, and e2e is off in all three.">
</picture>

Then name the central repo in each repo that should use it. `--dry-run` shows the line first:

<!-- run contains="shared: acme/ci-checks" -->
```sh
preci add shared acme/ci-checks --dry-run
```

```sh
preci add shared acme/ci-checks
preci propose
```

A check that is in both keeps the settings of the central repo, so take it out of the repo's `.preci.yml`.

`preci init` asks for the central repo, too. Once the pull request is merged, everyone who works on
the repo gets the shared checks:

- preci reads the default branch of the central repo with your own git access. It looks at a run, at
  most every five minutes.
- The first time, preci shows which repo it is and which commands it would run. A person agrees once
  per computer, [in Claude Code or in a terminal](../agents/saying-yes.md). That holds for all repos that share these checks. New
  commands are asked about again. Until then
  [nothing runs](../concepts.md#new-commands).
- Without a network, or without access, the last copy is used, and the run says how old it is. If
  there is no copy yet, the repo's own checks run, and the result says that the shared ones did not.

`preci status` shows where each check comes from, and what is off.

## 3. Connect your tools

Each developer picks what they use: [Claude Code](../agents/claude-code.md),
[Codex](../agents/codex.md), [Copilot CLI](../agents/copilot.md) or [Cursor](../agents/cursor.md)
(both beta), [another agent](../agents/any-agent.md), and the [git hook](../agents/git-hook.md) for
every push.

<!-- run contains="the pre-push hook is installed" -->
```sh
preci add git-hook
```

`preci add` without a name lists every part and says which are on:

<!-- run contains="git-hook" contains="shared" -->
```sh
preci add
```

## Change a check

Edit `.preci.yml`, or a file of the central repo in a clone of it. Then:

```sh
preci propose
```

It opens a pull request with only the CI files, through your `gh`. If you can't push to the repo, it
uses your fork. The change counts for everyone once it is merged.

A push that changes only CI files goes ahead without running the checks. If a push also changes
anything else, the checks of the default branch run, and preci offers `preci propose` to send the CI
part on its own. See [concepts](../concepts.md#changes-to-the-checks).

If someone adds a check to a workflow and not to `.preci.yml`, preci names it once. This opens a pull
request that adds it, and leaves your own files alone:

```sh
preci propose --update
```

## Turn a check off

Add it to `disabled`, with a reason, in `.preci.yml` or in the central repo:

```yaml
disabled:
  - check: e2e
    reason: "The test account is locked"
```

A check that is off in the central repo is off in every repo that uses it. It stays off when a repo
adds a check of that name, until a merged change in the central repo removes the entry. A repo can't
turn off a check of the central repo.

## Let hosted CI skip passed commits

GitHub can skip each job whose checks passed on the computer that pushed. One of you runs `preci hosted`, looks at the
change of the workflow files and merges it. After that it works for everyone who pushes with preci. It is an honor
system, so read the rules first: [Stop paying twice](../guides/ci-cost.md#stop-paying-twice).

## What a new colleague does

1. [Install preci](install.md).
2. Run `preci` in each repo. The git hook is per repo.
3. With shared checks: once the change that adds them is merged, pull it and let your agent run the checks in one of the
   repos. Read the commands that it shows and [say yes](../agents/saying-yes.md). The other repos with the same shared checks need no second approval.

Someone who does nothing pushes as before. Then only your hosted workflow checks the push. It doesn't know the shared
checks, so keep the ones that matter in the workflow, too.

## Run the checks only on your computers

The third answer of `preci setup`. This turns off the workflows on GitHub that only check code:

```sh
preci hosted off
```

It lists each workflow with what happens to it, and asks. It applies to everyone who uses the repo,
and colleagues and forks without preci then have no check at all. Only a person
can answer, so a coding agent can't do it.

These stay on, each with the reason: a workflow that releases, deploys, publishes, runs on a
schedule or for tags, or that has a step preci doesn't understand; one that another workflow waits
for; and one with a check that a protected branch or a rule requires, because without it no pull
request could be merged. preci also names each step that no check on your computer does. preci needs
`gh` with write access to the repo, and a git hook that works.

`preci hosted on` turns on again what preci turned off, and nothing else. It works only in the clone
where `preci hosted off` ran, because only that one has the list. In another clone `preci hosted` shows
the `gh` command for each workflow that is off. `preci status` and
`preci doctor` say so as long as something is off.

## Next

- [Pay less for hosted CI](../guides/ci-cost.md)
- [Choose your checks](../guides/checks.md)
- For results that nobody can write by hand: [Run your own server](org-self-host.md)
