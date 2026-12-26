<!-- fixture: python-pytest -->

# Pay less for hosted CI

There are two ways to pay for nothing: a push that was going to fail, and a push that has already passed on
your laptop. preci stops the first by itself. The second takes one change in your workflow.

On public repos GitHub's standard runners are free. There you save waiting time, not money.

## Choose where CI runs

`preci setup` asks once for each repo, and `preci hosted` shows it again and changes it later. The choice changes nothing on
GitHub or in your files before you have seen the exact change and said yes.

| Answer | What GitHub still runs | Without preci | To change it |
|---|---|---|---|
| **On this laptop. GitHub runs only what didn't pass here** (recommended) | Each job that didn't pass here or that no check here covers, releases and deploys, your default branch. Pull requests as well, unless [you decide otherwise](#pull-requests) | Everything runs on GitHub | `preci hosted`, back with `preci hosted --undo` |
| **On this laptop, then everything again on GitHub** | Everything. Nothing changes | Everything runs on GitHub | `preci hosted` |
| **Only on this laptop** | Only workflows that release, deploy or that preci doesn't understand. The check workflows are off for everyone | Colleagues and forks have no check at all | `preci hosted off`, back with `preci hosted on` |

`preci status` says in one line which of the three it is.

<picture>
  <source media="(max-width: 600px) and (prefers-color-scheme: dark)" srcset="../assets/how-phone-dark.svg">
  <source media="(max-width: 600px)" srcset="../assets/how-phone-light.svg">
  <source media="(prefers-color-scheme: dark)" srcset="../assets/how-dark.svg">
  <img src="../assets/how-light.svg" width="100%" alt="The same broken push, twice. Without preci: 16 hosted jobs start, 15 fail, 17 billed minutes, $0.41, and the agent pushes again. With preci: the push is stopped on the laptop after about 8 seconds, the agent gets a few lines that say what to fix, 0 hosted jobs start, $0.">
</picture>

A real commit from building preci, at GitHub's list price: one line in `Cargo.toml` twice.

## Stop failing pushes

Turn on the git hook in each repo, or the part for your coding agent:

<!-- run contains="the pre-push hook is installed" -->
```sh
preci add git-hook
```

A push that fails here never reaches GitHub, so no hosted job starts. You need nothing else for this.

## Run each commit once

Does your workflow start on every `push` and on `pull_request`? Then GitHub runs it twice for each commit of a pull request
from your own repo. This has nothing to do with preci, and is quickly repaired:

```yaml
on:
  push:
    branches: [main]
  pull_request:
```

Pushes to a branch without a pull request then start nothing, and neither do tags. If the workflow also releases on a
tag, add `tags:` with your pattern under `push`. GitHub starts no `pull_request` run while the pull request has a merge
conflict. Take the name of your own main branch. `preci hosted` offers this change, too.

## Stop paying twice

With the first answer of `preci setup`, GitHub skips a job when the checks
that do the same passed on your computer. This command shows it for each job of the repo, and does it
after a yes:

```sh
preci hosted
```

It says which jobs GitHub can skip and which keep running, each with the reason. It ends with three
numbers: the jobs that GitHub can skip from now on, the ones that keep running and why, and what somebody
without preci gets, which is all of them. Before that it shows the exact change of the workflow files: a condition for each job that can be skipped, and nothing for a
job that releases, deploys, publishes or that preci doesn't fully understand. In a file that only
checks it also cancels runs that a newer push replaced. When GitHub may skip pull requests, too (see
[Pull requests](#pull-requests)), the change also starts one run for a commit instead of two.
Without that it leaves both, because the run for the push is the only one that can be skipped. Comments
and formatting stay. `preci propose` opens a pull request with the change, and it
counts for everyone once that is merged. `preci hosted --undo` takes it back. When somebody changed
a line that preci wrote, or added something behind or below it, it names the line and changes nothing.

Run `preci hosted` again after you add, copy or rename a job. Until then preci marks only the jobs
whose conditions are exactly the ones it would write, and names the others at the push.

### When a job is covered

A job is covered when each of its commands is one of these:

- **A check here does the same:** the same command, in the same folder, with the same variables under
  `env:`.
- **It only prepares the job,** and is on a short list with its arguments: an install from a registry or
  with a lock file (`npm ci`, `pnpm install`, `yarn install --immutable`, `pip install -r` or with
  names, `cargo install NAME`, `apt-get install`, `rustup default 1.80` and the like), `mkdir -p`, and
  `echo` of plain text.

If one command is neither, the job keeps running and preci names it. That includes commands that look
harmless, such as `ls dist/index.js`, `sha256sum -c sums.txt` or `git --version`: they can fail on GitHub,
and nothing here would notice. To cover such a step, add a check with the same command. An install that
runs code of the repo itself isn't on the list either: `pip install ./lib`, or `npm ci` when a
`package.json` of the repo has a `postinstall` or `prepare` script (`husky` is fine), or names a package
with anything but a version, a tag or `npm:name@version`. These common installs keep a job on GitHub, too:
`npm install`, `pip install -e .`, `uv sync`, `poetry install`, `bundle install`, `composer install`,
`dotnet restore`, a `preinstall` such as `only-allow`, and `workspace:` or `catalog:` in a `package.json`. The full list is in
[`prepares.rs`](../../crates/preci-discover/src/workflows/skip/prepares.rs).

What preci doesn't compare are the versions of the tools. `preci hosted` shows the version that a
job asks for next to the one on your computer, such as `node-version 20 (here 22.1.0)`, and the
commands that install more tools, such as `rustup default 1.80`. You decide whether that is close
enough. A version can also come from a file, such as `.nvmrc`, `.python-version`, `.ruby-version`,
`global.json`, `composer.json` or the `packageManager` in `package.json`, also when the workflow doesn't name it. A push
that changes such a file runs the job.

For a job on another system or processor than yours preci asks, because a failure that only that
system has would then be found late. A yes is written into `.preci.yml`, with a number for the whole
step, its runner (`runs-on`) and all that prepares the job: the actions with their inputs, the commands
from the short list, and what is in the version files. When one of these changes, such as
`ubuntu-latest` to `macos-latest`, `rustup default 1.80` to `1.20`, or `.nvmrc` from 20 to 12, the yes no
longer counts, and preci asks again.
For a job that needed no yes, a new version of a tool is only shown:

```yaml
checks:
  test:
    run: [npm, test]
    replaces: ["ci.yml/test: npm test #1f3a9c02"]
```

The shell counts, too. GitHub stops a script at the first command that fails, and `shell: bash` also
at a failure in a pipe. A check that goes on after a failure doesn't stand in for such a step.

A check that stands in for a job runs with `CI=true`, as it does on GitHub. Some tools do other things
then: a test runner doesn't write new snapshots, for example, and some builds treat warnings as errors.

Files that git ignores are in no commit, but a check on your computer sees them. So a check that
passes only because of such a file passes here, and GitHub would have failed. The same goes for a variable
of your shell. `preci run --clean` finds both, and `clean: true` in `.preci.yml` does it at every push and pull request:
[Clean runs](../concepts.md#clean-runs). It doesn't replace a job on another operating system.

The same is true for packages that you installed earlier, unless the run is a clean one. When a colleague changed the lock file and you
pulled that change without a new install, the checks here use the old packages, and GitHub would have
installed the new ones. Install again after such a pull.

### What preci understands in a workflow

A job can be skipped only when preci knows every key in it and at the top of its file. With any other
key, action or input the job runs on GitHub, and `preci hosted` names what it doesn't know. So a
new feature of GitHub can never make a job disappear.

| Where | Known |
|---|---|
| Top of the file | `name`, `run-name`, `on`, `permissions`, `env`, `defaults.run`, `concurrency`, `cache-mode`, `jobs` |
| `on` | `push`, `pull_request`, `workflow_dispatch`, `schedule`, `merge_group`, `release`, with their filters |
| Job | `name`, `runs-on`, `needs`, `if`, `permissions`, `env`, `defaults.run`, `concurrency`, `cache-mode`, `outputs`, `timeout-minutes`, `continue-on-error`, `steps` |
| Step | `name`, `id`, `if`, `run`, `uses`, `with`, `env`, `shell`, `working-directory`, `timeout-minutes`, `continue-on-error` |
| `actions/checkout` | without inputs, or with `fetch-depth`, `fetch-tags`, `persist-credentials`, `clean`, `filter`, `show-progress`, `set-safe-directory`. With `ref`, `repository`, `path`, `submodules`, `lfs` or `sparse-checkout` the job runs |
| `runs-on` | the names of GitHub's own runners, such as `ubuntu-latest`, `windows-2025` or `macos-15`. The name of a larger or self-hosted runner doesn't say what is on it, so its jobs run |
| `actions/cache`, `actions/upload-artifact`, `swatinem/rust-cache` | where the files are and how long they stay |
| Tools | `actions/setup-node`, `-python`, `-go`, `-java` and `-dotnet`, `dtolnay/rust-toolchain`, `pnpm/action-setup`, `oven-sh/setup-bun`, `denoland/setup-deno`, `astral-sh/setup-uv`, `ruby/setup-ruby`, `shivammathur/setup-php`, `erlef/setup-beam`, `extractions/setup-just`, `gradle/actions/setup-gradle`, `hashicorp/setup-terraform`, `bazel-contrib/setup-bazel`, each with its version and cache inputs, not with logins or other registries |
| Checks | `golangci/golangci-lint-action`, `pre-commit/action` |

The full list with every input is in
[`known.rs`](../../crates/preci-discover/src/workflows/skip/known.rs).

A value with `${{ }}` is one that only GitHub knows, so the job runs. There are three exceptions: your
own `if:`, `${{ env.NAME }}` in an input when the file says what `NAME` is, and places where the value
changes nothing about the checks, such as the name of a step or the key of a cache.

### Pull requests

GitHub tests a pull request as a merge with the newest commit of your default branch. preci makes
sure at the push that your branch has that commit. But when a pull request is opened later, and the
default branch has moved, nobody has tested that merge. So a pull request needs a permission of its
own:

1. **Your default branch takes only branches that are up to date.** The rule is called "Require branches
   to be up to date before merging". preci asks GitHub for it at each push. Then GitHub skips the jobs
   for the push and for the pull request. A branch that is behind has to be updated before the merge,
   and that is a new commit with a new check.
2. **There is no such rule.** `preci hosted` asks you. By default GitHub runs each pull request in
   full, and you save only the runs for pushes to a branch that has no open pull request yet. While one
   is open, preci lets the runs of its pushes be: the push and the pull request start the same workflow
   for the same commit, and a skipped run could hide that the full one failed. If your workflow starts
   only for pull requests and on the default branch, you save nothing. If you choose "Skip them too", you save the run for the pull request
   as well, and `.preci.yml` gets the line `hosted_pull_requests: skip`. It counts once it is on the
   default branch. **The gap:** a pull request that is opened after the default branch moved is then
   shown as passed, although nobody tested it together with the new commits. It can be merged like
   that and break the default branch. The run on the default branch finds it only after the merge.
3. **GitHub gives no answer, or you gave none.** GitHub runs the pull request in full.

When your coding agent opens the pull request with `gh pr create`, its hook looks at the default branch
once more, for the commit here and for the one that was pushed last. If the default branch moved, or
GitHub doesn't say, preci takes the permission back first, and GitHub runs everything. When it can't
take it back, it holds the command once, with the reason and the command that does it by hand. The
second time the command goes through. For a pull request that is opened in a browser, in a terminal of your own or by an agent
without such a hook, preci can't do that.

### What happens at a push

From then on the git hook, or the hook of your agent, tells GitHub before each push which jobs passed
here. It sets a variable of the repo with the id of the commit, through your `gh` login. Your commits
are not changed.

Before each new look preci takes away what GitHub still has about the same commit from an earlier
try. When that fails, or when GitHub doesn't answer in time, preci says so and names the command that
does it: `gh variable delete`. If the commit didn't pass this time, the push is held until that is
done, also with `mode: warn`, because GitHub would skip jobs that fail. A push with `git push --no-verify` asks preci nothing, so a commit
that passed before is still skipped then.

GitHub gives a run at most 256 KB of variables, and leaves out the last ones in the alphabet above
that. So preci removes its marks after three days, and earlier when all of them together have more than
64 KB or the repo needs the space itself.

### When GitHub runs everything

- for your default branch, for tags, and for pull requests to another branch than the default one
- when you start a run again by hand
- when files were not committed while the checks ran, or the checks didn't finish
- when the push changes `.preci.yml` or the workflow
- when the push changes a version file, or a manifest, lock file or patch that a job installs from, such
  as `package.json`, or a requirements file that another one names with `-r` or `-c`. preci doesn't repeat the install, so only
  GitHub would notice that the two don't match. When preci can't follow such a file, the job always runs
- when the job has a key, an action, an input or a command that preci doesn't know
- when another job waits for it and it writes a cache or an artifact, which that job could read
- when the repo has a submodule, or a `.gitattributes` with a filter such as the one of Git LFS. A plain
  checkout on GitHub doesn't get those files, and your computer has them
- when the branch has an open pull request that GitHub runs in full, such as each one to another branch than
  the default one, or GitHub doesn't say which ones it has
- when the `if:` of one job has the mark of another one in it. preci names the line
- when a check passed only on a second try, or was skipped by a `when` that asks for more than the
  changed files
- when another workflow starts after this one
- when the commit was on GitHub before
- when your branch doesn't have the newest commit of the default branch
- when there is no `gh`, no login, no write access or no answer within 5 seconds. The push goes
  ahead, and one line says why

GitHub starts no runner for a skipped job and counts it as passed, also where it is required.
`preci status` and `preci doctor` show whether it works.

Anyone who can write to the repo can set such a variable by hand. Use this only where that is
acceptable, and keep CI on your default branch for releases and deploys. For results that nobody can
make up, an org can run a [server](../getting-started/org-self-host.md). It is optional, and nothing above needs it.

### Tell reviewers, too

To tell reviewers that the checks passed, `preci add signoff` posts a commit status `preci` after the
push. It is only information and skips nothing.

## See what you saved

<!-- run contains="on" -->
```sh
preci add stats
preci stats
```

It counts from the moment you turn it on, for the repo you are in. The numbers stay on this computer, and
`preci remove stats` deletes them.

- **Counted:** pushes that a hook held back, and how many different commits; checks that ran; checks that were
  taken from the cache; flaky tests.
- **Estimated:** hosted minutes not spent. That is the number of commits held back, times the usual length of
  your CI jobs. It assumes that each of these commits would have started the jobs once. Jobs that GitHub skipped are not in it.

preci shows no minutes before it knows how long a job takes. With the part `ci` it reads your recent
successful runs with `gh`. Or tell it:

```sh
preci stats --job "test=8m"
preci stats --price 0.006      # what your runner costs per minute
preci stats --since 30d
```

It shows money only when you give the price and the repo is not public. Take the price from your own plan.

## When this doesn't help

- A **passing** push still starts your workflows, unless you use `preci hosted`.
- Release and deploy jobs stay hosted.
- `git push --no-verify` skips the git hook.

## Next

- Everyone in the team: [Set up a team](../getting-started/team.md)
- Which steps can run on a laptop at all: [Use it with GitHub Actions](github-actions.md)
- For marks that nobody can write by hand: [Run your own server](../getting-started/org-self-host.md)
