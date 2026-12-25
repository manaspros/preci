<!-- fixture: gh-workflow -->

# Use it with GitHub Actions

You keep your workflows. preci reads them, runs the steps that are checks on your laptop, and leaves the
rest to GitHub. When a hosted run fails all the same, one command tells you why.

## See which steps run here

<!-- run -->
```sh
preci init --yes
```

This saves your checks as `.preci.yml`. preci looks in your workflows first, also in reusable workflows and
composite actions of the same repo, and fills what is missing with the scripts of the repo.
[Where checks come from](../concepts.md#checks)

Steps that stay on GitHub are listed under "Only hosted CI runs these", each with the reason. In the file
they have `where: remote`. With more than five, the file has one entry for each workflow instead. If a step
can run on your laptop after all, delete that line, or [pick the check](../concepts.md#checks-that-you-pick).

## Read a hosted failure

Turn on the part `ci`. It uses your own `gh` login.

<!-- run -->
```sh
preci add ci
```

```sh
preci ci              # this branch
preci ci 42           # pull request 42
preci ci --wait       # wait for the runs, then one line
```

You get the same short report as for a local run: the job, the test, the file and line, and the local
check that does the same thing. A run id, or the address of a run or pull request, works too. Agents get
it through the MCP tool `preci_ci`.

| Exit code | Meaning |
|---|---|
| 0 | passed |
| 1 | failed, or nothing ran |
| 3 | no result yet |

## Skip hosted jobs that passed here

That is a part of its own, with its own rules. See
[Pay less for hosted CI](ci-cost.md#stop-paying-twice).

## Why a step stays on GitHub

Workflow steps are written for a machine that is thrown away. preci runs a step on your computer only if
it knows every command in it, and each one is a check or does no harm. Checks are tools for tests, lint,
formatting, types and builds, and scripts whose name says so, such as `npm run lint`, `make ci` or
`./scripts/ci.sh`. Installing packages into the repo, as `npm ci` does, is fine too. Actions of others
(`uses:`) are never run.

These steps stay on GitHub:

- steps that publish, deploy, push, upload or notify
- steps that install software, change settings, or name a path outside the repo
- steps of a job that has an `environment:` or is named after a deployment or release
- steps of a job with `services:` or `container:`, steps after one that starts a database, such as
  `docker compose up`, and steps that get the address of a database on `localhost`. Here that could be
  your own database. Formatters, linters and type checks such as `cargo clippy` or `eslint` run here all
  the same
- steps that use production or staging settings, a real key, or another computer. `NODE_ENV=production` is
  fine for a build, and so is a value that says it is no real one, such as `test-secret-not-for-production`
- steps that change your files, such as `prettier --write` or `eslint --fix`. `preci init` names the form
  that only checks
- steps that need a value or a condition that only GitHub knows, or use a variable
- end-to-end tests, which need a browser or the running app
- steps for another shell than `bash` or `sh`, or that `cmd` on Windows would read differently
- steps that preci can't tell apart from these

### How preci judges a step

Words count wherever they stand: in an argument, in the name of a script and in the name or value of an
environment variable. So `make build PUSH=1`, `mvn verify -Pdeploy` and `npm run build:s3` stay on GitHub.
So does a step with an option or a variable that preci doesn't know to be harmless. A program that
starts another one, such as `npx` or `coverage run`, is judged by what it starts. A script of your repo
may only have arguments that name a check, too.

One such command is enough for the whole step. A step that is known to check nothing, such as
`git config`, `apt-get install` or `npm publish`, is counted and not saved. If a step installs something
and then runs a check, such as `pip install` and `pytest`, `preci init` names the check, and you can add
it as a check of its own.

### What preci reads in your scripts

`npm run lint` says little, so preci reads what it runs, through every level, by the same rule as a step.
What it can't read or doesn't know doesn't run here. `preci init` offers it, with the text.

| Source | Read | Not read, so only offered |
|---|---|---|
| `package.json` | the script, its `pre` and `post` scripts, scripts in other packages of a workspace, `run-s`, `run-p`, `concurrently`, `turbo` with `dependsOn` | `nx`, `moon`, a workspace with more than 1000 packages |
| Makefile | targets with what they need, variables with one value, files that it includes from the repo | functions such as `$(shell ...)`, a variable with several values, targets with `%`, `make -f` |
| justfile | recipes with what they need, files that it imports from the repo | `mod`, `set dotenv-load`, values that just works out, recipes in another language |
| Taskfile | `cmds`, `deps`, `status` and plain `vars` | `includes`, `dotenv`, loops, templates with functions |
| mise | `run` and `depends` in `mise.toml` | task files in a folder |
| composer | scripts as text, `@other` scripts | scripts that are PHP classes |
| pre-commit, lefthook | the hooks of the repo itself, the commands | hooks in containers, `extends`, `remotes` |
| Script files | those for `sh` and `bash` | files that aren't UTF-8 or are bigger than 512 KB |

A script in another language, such as `node scripts/check.js`, counts by its name, as in a workflow. preci
looks for harmful commands in its text, but that isn't the same as reading it. `tox`, `nox`, `rake`,
`gradle` and `mvn` read files of their own, which preci doesn't follow either.

A script that changes files doesn't run here: for `eslint . --fix`, preci takes `npx eslint .`, which only
looks, if nothing else gives the lint.

**What preci can't see.** It doesn't follow a program into its own code. If your test runner itself publishes
something or opens a database, write your own checks in `.preci.yml`. What that file says is never changed
or second-guessed.

### Conditions and variables

`always()`, `success()` and `!cancelled()` are no conditions, because the step runs whenever nothing goes
wrong. Conditions that hold for an ordinary push or pull request, such as `github.event_name == 'push'`, or a
filter for changed files, don't hold a step back either. For a matrix preci takes the values that fit this
computer, once for each tool or package, and not once for each version. If another leg runs another command,
it is listed as a check of hosted CI. A step for `failure()` is left out.

If an environment variable has a value that only GitHub knows, a linter or type check runs without it, and
`preci init` says so. A test doesn't: without its settings it could find your own accounts, such as those of
the AWS command line. It is offered instead, and preci doesn't run the same test from your scripts either.
Tokens for a cache or a coverage service, such as `TURBO_TOKEN`, make no difference to a check.

A step with several lines runs in bash and ends at the first line that fails, as on GitHub. See
[Shell commands](../concepts.md#shell-commands).

## How `preci ci` decides

- **Which runs count.** For a branch, only the runs of the commit that is checked out. Right after a push
  GitHub still lists the runs of the commit before; `--wait` waits for the new ones. If the commit isn't
  pushed, preci says so at once.
- **When it is a pass.** Only when every run that GitHub has begun for the commit is done.
- **Pull request numbers.** The commit is the one GitHub names. For a moment after a push that can still
  be the one before: check out the branch and run `preci ci --wait` without a number.
- **Skipped by signoff.** `preci ci` says that the commit was checked here, and by which run. That is a
  pass only if this computer has that run, it was green, and it checked exactly the files of the commit.
  Otherwise the exit code is 3.
- **Waiting.** `--wait` tries again when GitHub gives no answer, until its `--timeout`. It ends with 3
  after two minutes without any run, because perhaps no workflow runs for the commit. An error that stays,
  such as a `gh` that isn't logged in, ends it at once with 1.
- **What is read.** Only the step that failed. Its command and `env:` lines and the runner's warnings are
  never taken for the failure. The full log is kept with your local runs, so `preci log` and
  `preci search` find it. A hosted run never counts as a local run.
- **Older failures.** A failure that the last run of the default branch also has is marked
  `BASE-FAILING`. When that run can't be read, nothing is marked.
- **A job GitHub never started** has no log. preci shows the reason GitHub gives, or says that it gives
  none. `preci run` runs your checks without hosted minutes.

A log can come from a stranger's pull request. preci strips control characters, hides what looks like a
secret, and says that the text is data. Not every secret has a shape that preci knows. It never suggests a
command taken from a log, only your own checks.

## Next

- [Pay less for hosted CI](ci-cost.md)
- [Choose your checks](checks.md)
