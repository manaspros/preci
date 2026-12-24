<!-- fixture: python-pytest -->

# Repair formatting and lint

When a formatter or a linter fails, `preci fix` repairs it and runs the check again. Your agent spends no
turns on commas, and one command takes the repair back.

## Turn it on

<!-- run -->
```sh
preci add fix
```

From now on the report names `preci fix` as the next step when a formatter or linter failed. A push never
starts a fix.

## Use it

```sh
preci fix            # what failed in the last run
preci fix format     # one check
preci fix --undo     # put the files back as they were
```

It shows which files changed. **Commit them before you push.** Until then the check passes in your
folder and still fails for the commit, so the hook holds the push, names the files and says how to
commit them.

## Which command it runs

preci knows the repair for prettier, eslint, ruff, black, gofmt, `cargo fmt`, `cargo clippy` and biome.
For anything else, name it:

```yaml
checks:
  format:
    run: [npm, run, format:check]
    fix: [npm, run, format]
```

## Take it back

Before it starts, preci saves your files and what is staged, untracked files included. `preci fix --undo`
puts them back to the byte. A second `--undo` brings the fix back.

The undo stops and names the files when some of what it would replace may not come from the fix:

- you edited a file since then
- the file is outside the `paths` of the check
- the fix was cut short

`preci fix --undo --force` goes on all the same. No other fix starts after that until you bring back what
it took out, or give it up with `preci fix --keep`.

Every undo leaves copies of the files it took out in a folder of their own, and says where. The last five
of these folders stay, also after `preci remove fix`. Files that git ignores and files outside the repo
are not saved.

After an undo, the runs since the fix no longer count, so `preci fix` repairs the same failure again.

## Good to know

- Nobody else should work in the folder during a fix. For a check without `paths`, preci can't tell
  their changes from those of the fix, and an undo takes them out as well.
- preci remembers the files of a fix, also when you edit them again, until a commit has them or an undo
  takes them back. `git push --no-verify` pushes all the same. Other changes that are not committed don't
  hold a push; the hook says how many there are.
- A fix that changes a test, a CI file or another protected file is named. With `guard: block`,
  `preci fix` then exits with 2. For a test, everything but its layout counts as a change.

## Next

- Say what is checked at all: [Choose your checks](checks.md)
- A failure in hosted CI: [Use it with GitHub Actions](github-actions.md#read-a-hosted-failure)
