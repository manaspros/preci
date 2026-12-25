<!-- fixture: python-pytest -->

# Git hook

A push from this repo is checked before it leaves your computer, whoever starts it: you, a script or any coding agent. The
guided setup
(`preci`) has it ticked when you start it inside a repo. To install only the hook:

<!-- run contains="the pre-push hook is installed" -->
```sh
preci add git-hook
```

It writes `.git/hooks/pre-push`. `preci remove git-hook` takes it out of this repo only, and names
the other repos that still have it.

If you edit the hook, `preci doctor --fix` and setup leave it alone. `preci add git-hook` keeps your lines
and changes only which `preci` the hook calls. If the hook no longer calls preci, `preci add git-hook`
replaces it, after copying your version to `replaced/` in preci's config folder. It prints the path.
`preci remove git-hook` leaves an edited hook in place and says so.

The hook records the path of the `preci` you ran, and so do the agent hooks. [Install preci](../getting-started/install.md)
to a fixed place first: one in a `target` folder goes away with the next `cargo clean`. If the path is gone, for example
after switching Node versions with nvm, the hook lets every push through. Run `preci add git-hook` again.

## What it does

- It blocks the push when a check fails. That is `mode: block`, the default with or without a
  `.preci.yml`. In `warn` mode it prints the result and lets the push go. In `async` mode it starts
  the checks and lets the push go.
- A [test guard](../concepts.md#test-guard) finding alone depends on your setup. With no
  `.preci.yml`, or with the file `preci init` writes, a finding is only shown. In a file without a
  `guard` line, `mode: block` also blocks on findings. In `async` mode the push is never stopped.
- It checks a push of `HEAD`, using your working tree as it is, including uncommitted changes.
- A push that only deletes branches or sends tags is not checked.
- When other branches or tags go along with `HEAD`, only `HEAD` is checked. Its result decides the
  whole push, and preci names the refs it did not check.
- A push without `HEAD` is **not checked**. preci says so:

<!-- run -->
```sh
git branch other
git commit --allow-empty -m "Move HEAD past the other branch"
```

<!-- run contains="not checked" -->
```sh
git push origin other
```

```text
preci: pushing a commit other than HEAD — not checked (run preci run on it first)
```

- A `.preci.yml` that preci cannot use blocks the push. The message names the file and what is wrong.
- If git refuses the repo because another user owns it, the push is blocked with git's own command to
  trust the folder. With `mode: warn` or `async` the hook only warns.
- A push goes ahead only when preci knows why it may. If git can't answer, or preci itself breaks, the
  push is blocked. preci tries an unreadable file once more before that. The message
  has the reason and the next command.
- With `mode: warn` or `async` in the `.preci.yml` of the default branch, such an error lets the push go. The
  first thing the hook says is `nothing was checked`. A repo without a `.preci.yml` is the same.
- A push from a bare repo has no files to check. The hook says so and lets it go.
- If the `preci` binary is gone, the push goes ahead with
  `preci: internal error, not blocking (see preci doctor)`.
- `git push --no-verify` skips the hook. That is how git works.

## In an org repo

This holds for the hooks of Claude Code and Codex, too. With an `org:` block at stage `report` or `enforce`, a push runs `preci verify`: the checks run on a
clean copy of the commit and the signed result goes to your server, which posts `preci/verified`.
If the server can't be reached, the push goes ahead unverified and hosted CI runs. The same holds without a
login. When this computer never had the policy and the repo has no checks of its own, the hook says
`nothing was checked` and why. A saved policy that can't be read, and can't be fetched again, blocks the
push, also when the repo has checks of its own. See the
[self-hosting guide](../getting-started/org-self-host.md).

## Other hook tools

If the repo uses lefthook, husky or `core.hooksPath`, or already has a `pre-push` hook preci did
not write, `preci add git-hook` writes nothing. It prints the line to add to your existing setup.
Once the line is there, `preci status` and `preci doctor` count the hook as wired by hand.

## With an agent hook too

Both hooks see the same push: first the agent's, then git's. The checks still run once. Checks that
passed are not run again when nothing changed. When `mode: warn` lets a push with a failed check go
ahead, git's hook shows the result that the agent's hook had.

To remove:

<!-- run -->
```sh
preci remove git-hook
```

## Next

- [What each agent gets](compare.md)
- Nothing seems to happen: [Troubleshooting](../troubleshooting.md#nothing-was-printed-at-all)
