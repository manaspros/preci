<!-- fixture: python-pytest -->

# Start in two minutes

At the end of this page a push with a failing test stops on your laptop, and you see in a few lines what to fix.
It works with or without a coding agent.

You need a repo with a remote, whose tests run on your computer.

## 1. Install and set up

[Install preci](install.md), then run it in your repo:

```sh
cd your-repo
preci
```

<picture>
  <source media="(max-width: 600px) and (prefers-color-scheme: dark)" srcset="../assets/setup-phone-dark.svg">
  <source media="(max-width: 600px)" srcset="../assets/setup-phone-light.svg">
  <source media="(prefers-color-scheme: dark)" srcset="../assets/setup-dark.svg">
  <img src="../assets/setup-light.svg" width="100%" alt="The guided setup in the terminal: a list of parts to turn on, such as Claude Code, Codex and the git hook.">
</picture>

It shows what it found and asks what to set up. The git hook is ticked, and so is Claude Code if you have it. If you use Codex as well, tick
it too. Press Enter. From now on a push runs the checks that preci found. **Look at them once in the next step:**
preci doesn't find the checks of every repo, and then it checks nothing.

Does your agent do the setup for you? Paste it [this message](../agents/install.md).

## 2. Try your checks

<!-- run contains="preci ✓" -->
```sh
preci run
```

```text
preci ✓ 1 check passed (run r_ea004a93, 4s)
```

Does it say `no checks to run here`, or is one missing? `preci status` lists what it found. Then
[add your checks](../guides/checks.md). Without a check every push goes ahead, and the
hook says that nothing was checked.

## 3. Save them for everyone

This writes the checks to a file, `.preci.yml`. Without the file preci finds them anew each time.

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

A push with nothing but this file goes ahead without a check. The next one with code is checked.

## See a push stop

You can try this in any repo with tests. The example is a small Python project with pytest. If you skipped the
guided setup, add the hook by hand first:

<!-- run contains="the pre-push hook is installed" -->
```sh
preci add git-hook
```

Break something that a test covers, commit it, and push:

<!-- apply: break -->
<!-- run exit=1 contains="preci ✗" contains="NEW" contains="test_slugify" -->
```sh
git commit -am "Change how slugs are joined"
git push
```

```text
preci ✗ 1 of 1 check failed (run r_7657e737, 9s, base origin/main@1eb8698)

✗ test  failed (2.3s)
  NEW           tests/test_text.py::test_slugify  tests/test_text.py:5
                AssertionError: assert 'hello_big_world' == 'hello-big-world'
Next step:
  preci log r_7657e737 test
```

Nothing has reached the remote. `NEW` says that your change did this. You see the test, the line, and the command
that shows more. A coding agent gets the same few lines instead of the whole log.

Look again, or search the full logs:

<!-- run contains="NEW" -->
```sh
preci digest
preci search AssertionError
```

Fix it, commit, and push. When the checks pass, the hook is silent and the push goes through.

<!-- apply: fix -->
<!-- run -->
```sh
git commit -am "Fix slugs"
git push
```

## Changed your mind?

<!-- run -->
```sh
preci remove git-hook
```

`git push --no-verify` skips the hook for one push.

## Next

- [Pay less for hosted CI](../guides/ci-cost.md), also for pushes that pass
- [What your coding agent gets](../agents/compare.md)
- [Set up a team](team.md)
- [Concepts](../concepts.md): what the labels and modes mean
