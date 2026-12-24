<!-- fixture: python-pytest -->

# Getting started

This gets you from nothing to a blocked push. It uses the git hook, so it works with or without a
coding agent.

You need:

- `preci` on your `PATH`. See [install](../../README.md#install). Building it takes git 2.30 or newer, Rust
  1.89 or newer, and a few minutes.
- A repo cloned from a remote, on its default branch, whose tests run on your machine.

The examples below use a small Python project with a `pytest` suite. Run the commands in a POSIX
shell (on Windows, Git Bash).

## 1. Save your checks

<!-- run contains="Saved .preci.yml" -->
```sh
preci init --yes
```

preci lists what it found and writes `.preci.yml`:

```text
Checks preci found:

  NAME  COMMAND  SOURCE
  test  pytest   pyproject.toml

✓ Saved .preci.yml with 1 check. Commit it so your team and CI share it. Try it now: `preci run`.
```

If your checks come from GitHub workflows, there can be a second list, `Not run on this computer`.
It has the steps that install, publish or deploy something, and those that preci doesn't know. See
[which steps run](../concepts.md#steps-of-a-workflow).

The file says `mode: block`, so a failing check stops the push. It also says `guard: warn`, so a
finding of the [test guard](../concepts.md#test-guard) is shown but does not stop it.

## 2. Commit and push the file

preci reads `.preci.yml` from the base branch, so put it there first. A later change to the file
is shown as a guard warning.

<!-- run -->
```sh
git add .preci.yml
git commit -m "Add preci checks"
git push
```

## 3. Install the git hook

If you ran the guided setup (`preci`) in this repo and left the hook ticked, you have it already.

<!-- run contains="the pre-push hook is installed" -->
```sh
preci add git-hook
```

## 4. Commit a change that breaks a test

Break something a test covers, then commit it.

<!-- apply: break -->
<!-- run -->
```sh
git commit -am "Change how slugs are joined"
```

## 5. Push

<!-- run exit=1 contains="preci ✗" contains="NEW" contains="test_slugify" -->
```sh
git push
```

The push is blocked. The output looks like this:

```text
preci ✗ 1 of 1 check failed (run r_7657e737, 76s, base origin/main@1eb8698)

✗ test  failed (29.3s)
  NEW           tests/test_text.py::test_slugify  tests/test_text.py:5
                AssertionError: assert 'hello_big_world' == 'hello-big-world'
Next step:
  preci log r_7657e737 test
```

## Find out more, then fix it

`preci digest` shows the last run again. `preci search` looks through the logs.

<!-- run contains="NEW" -->
```sh
preci digest
preci search AssertionError
```

Fix the code, commit, and push. When the checks pass, the hook prints nothing and the push goes
through.

<!-- apply: fix -->
<!-- run -->
```sh
git commit -am "Fix slugs"
git push
```

## Next

- Let your agent see the digest: [Claude Code](../agents/claude-code.md) or
  [Codex](../agents/codex.md).
- Understand the labels and limits: [Concepts](../concepts.md).

To undo the hook:

<!-- run -->
```sh
preci remove git-hook
```
