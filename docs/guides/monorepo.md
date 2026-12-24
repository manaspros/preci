# Monorepo

A change in `web/` runs the checks of `web/`, not those of the whole repo. You say which files belong to which
check.

preci does not look into workspaces by itself. `preci init` reads the scripts and workflows at the root of the
repo. It makes no check per package for npm, pnpm, Turborepo, Cargo or Go workspaces, so add them yourself.

## One check per package

```yaml
version: 1
checks:
  web:
    run: [npm, test]
    kind: test
    cwd: web
    paths: ["web/**", "shared/**", "package-lock.json"]
  api:
    run: [go, test, ./...]
    kind: test
    cwd: api
    paths: ["api/**", "shared/**"]
  lint:
    run: [npm, run, lint]
    kind: lint
```

- `cwd` is the folder that the command runs in.
- `paths` are the files that the check is about. Name everything it depends on, such as shared code and the
  lockfile. **What you leave out, preci can't notice.**
- `lint` has no `paths`, so it runs for every change.

Your build tool already knows what is affected? Then one check is enough, such as
`run: [npx, turbo, run, test]`.

## How `paths` match

- They count from the **root of the repo**, not from `cwd`.
- A `*` also matches `/`. So `*.md` means every Markdown file in the repo, and `web/*` includes all
  subfolders.
- `web` alone matches only a file of that name. Write `web/**`.
- `{a,b}`, `?` and `[ab]` work. There is no `!` to leave files out. Use `when` for that.

## When `paths` are not enough

`when` is a condition over `files`, `branch` and `repo`, written in
[CEL](https://cel.dev). This runs the check when something other than documentation changed:

```yaml
checks:
  e2e:
    run: [npm, run, e2e]
    when: 'files.exists(f, !f.endsWith(".md"))'
```

The check is skipped only if the answer is a clear no. If preci can't tell, for example with more than 300
changed files, it runs.

## Which files count as changed

Everything that differs from your default branch: your commits, and also edits and new files that you haven't
committed. On the default branch without commits of your own there is nothing to compare with, so
every check runs.

A skipped check is never counted as passed. The report lists it as skipped.

## Next

- Still too slow? [Slow checks](slow-tests.md)
- Several repos instead of one: [Set up a team](../getting-started/team.md#2-share-checks-between-repos)
