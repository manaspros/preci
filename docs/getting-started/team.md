<!-- fixture: python-pytest -->

# preci for a team

Your computers, git and `gh` do everything here. There is no server, no login and no dashboard. One
person with two repos does the same as a company with two hundred.

You need `preci` on each developer's `PATH` ([install](../../README.md#install)), and a repo cloned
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

preci reads `.preci.yml` from the base branch. A change to it counts once its pull request is
merged. The [config reference](../reference/config.md) lists every key.

## 2. Share checks between repos

Checks that several repos need go into a git repo of their own, the central repo. This makes its
files, in a new folder:

<!-- run contains="gh repo create acme/ci-checks" -->
```sh
preci policy init acme/ci-checks
```

It publishes nothing. It prints the `gh` command that does. The files hold no checks yet, only
examples in comments. Write yours in `org.yml`:

```yaml
name: acme
allow:
  - [npm, test]
checks:
  test:
    run: [npm, test]
    kind: test
```

`allow` lists the beginnings of the commands that the central repo may use. `teams/<name>.yml` and
`repos/<name>.yml` add checks for some repos only. The
[reference](../reference/policy-files.md) lists every key.

Then name the central repo in each repo that should use it. `--dry-run` shows the line first:

<!-- run contains="shared: acme/ci-checks" -->
```sh
preci add shared acme/ci-checks --dry-run
```

```sh
preci add shared acme/ci-checks
preci propose
```

`preci init` asks for the central repo, too. Once the pull request is merged, everyone who works on
the repo gets the shared checks:

- preci reads the default branch of the central repo with your own git access. It looks at a run, at
  most every five minutes.
- The first time, preci shows which repo it is and which commands it would run. A person agrees once,
  in a terminal, with `preci approve policy`. New commands are asked about again.
- Without a network, or without access, the last copy is used, and the run says how old it is. If
  there is no copy yet, the repo's own checks run, and the result says that the shared ones did not.

`preci status` shows where each check comes from, and what is off.

## 3. Connect your tools

Each developer picks what they use: [Claude Code](../agents/claude-code.md),
[Codex](../agents/codex.md), [Copilot CLI](../agents/copilot.md) or [Cursor](../agents/cursor.md)
(both beta), and the [git hook](../agents/git-hook.md) for every push.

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
anything else, the checks of the base branch run, and preci offers `preci propose` to send the CI
part on its own. See [concepts](../concepts.md#changes-to-the-checks).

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

`preci add signoff` turns signoff on for this computer. After a green run preci adds a
`Preci-Verified:` trailer to your last unpushed commit, and posts a `preci` commit status after the
push.

Hosted CI skips such a commit, so preci marks it only when nothing is left for hosted CI to find:

- Every required check passed, or the change doesn't need it (`paths`, `when`). A check that only
  runs in hosted CI, is for another operating system or is turned off means no mark. preci names it.
  If hosted CI should run it for each commit, don't let its job skip, and set `required: false` for
  the check.
- The checks ran with exactly the files of the commit. A new file that you forgot to add means no
  mark. Files that git ignores are not looked at. In a sparse checkout there is no mark while files
  of the commit are missing on your computer. An edit that you hide from git with
  `git update-index --skip-worktree` means no mark, too.
- A check that the change doesn't need counts only if a remote has the commit that the change starts
  from. For the first push of a repo, push your main branch first.
- The commit isn't on a remote yet, no tag names it, and git would sign it again if it is signed.

<!-- run contains="nothing was changed" -->
```sh
preci add signoff --dry-run
```

This prints the lines to add to your GitHub workflow, so that jobs are skipped for a commit with
the trailer:

<!-- run contains="Preci-Verified" -->
```sh
preci signoff
```

GitHub doesn't start a runner for a skipped job, and it counts the job as passed, also where it is
required. After a merge CI runs once more on your main branch, unless a squash or rebase merge kept
the message and has exactly the files that were checked.

The trailer names the run and the tree id, git's id for the files of a commit. An amend, a rebase, a
squash, a cherry-pick or `git commit -C` can take the message along to other files. The condition in
the workflow doesn't skip such a commit, and preci takes the old trailer off before a push. If it
can't, it stops the push and says what to do. To take it off yourself, run `preci signoff --clear`.
If your workflow still has a condition with only `Preci-Verified:` in it, replace it with the one
that `preci signoff` prints now. Of several commits in one push, GitHub looks at the last one.

Anyone can write that trailer by hand, also with the right tree id, and preci can't tell. Use signoff only where that is acceptable, and keep CI on
your main branch for releases and deploys. For results that nobody can make up, an org can run a
[server](org-self-host.md). It is optional, and nothing above needs it.
