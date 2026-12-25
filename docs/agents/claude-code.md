<!-- fixture: python-pytest -->

# Claude Code

When Claude pushes or opens a pull request, preci runs your checks first. If one fails, the push stops and Claude gets a
few lines that say what to fix, instead of a whole log.

```sh
preci add claude
```

Preview it first with `--dry-run`, which changes nothing:

<!-- run contains="settings.json" contains="nothing was changed" -->
```sh
preci add claude --dry-run
```

## What it adds

- To `settings.json` in `~/.claude` (or `$CLAUDE_CONFIG_DIR`): two `PreToolUse` hooks for the
  `Bash` and `PowerShell` tools, and a `Stop` hook.
- A skill at `skills/preci/SKILL.md`.
- The [MCP server](../reference/mcp.md), registered with `claude mcp add`. If the `claude` command
  is not on your `PATH`, this step is skipped. `preci doctor` and `preci status` say so until you
  install it and run `preci add claude` again.

It does not edit `CLAUDE.md`. `preci remove claude` undoes what was added for you and in this repo,
and names other repos that still have it.

## For everyone who clones the repo

`preci add claude --project` installs into the repo's `.claude/` and `.mcp.json` instead, so you can
commit it. These files call `preci` by its name, not by the path on your computer. Whoever has `preci`
on their `PATH` gets the checks. For everyone else nothing is blocked: Claude Code says that the
hook and the MCP server could not start, and goes on.

## Your own changes

- preci recognises its hooks by the command they run. If you change a hook's timeout, your value
  stays, and adding again does not add a second hook.
- If you edited the skill file, setup and `preci doctor --fix` leave it alone. `preci add claude`
  replaces it, after copying your version to `replaced/` in preci's config folder. It prints the path.
  That also goes for a skill file that was there before preci.
- A hook of yours that does something else and then calls preci is yours. preci leaves it as it is and
  names it.
- If you set a variable on preci's MCP server, it stays as long as the server does. When the server goes,
  preci puts the entry in `replaced/`, and prints the path.
- If Claude Code already has an MCP server named `preci` that runs something else, preci does not
  replace it. It prints the command that removes it.

## What happens

When Claude runs `git push` or `gh pr create`, preci runs your checks first. Other commands pass
straight through. Your `mode` decides the rest:

- `block`: a failing run stops the command and Claude gets the digest.
- `warn`: Claude gets the digest and the command runs.
- `async`: the checks start in the background. Claude is woken with the digest if they fail. If they
  pass but files changed meanwhile, Claude is told with its next turn and not woken.

When Claude is about to stop with changes that have no passing run, the `Stop` hook tells it once
to run the checks. It does not hold Claude in a loop, so Claude can still stop without a pass.

The default is `block`, with or without a `.preci.yml`. Set `mode: warn` in `.preci.yml` if a
failing check should not stop Claude.

A [test guard](../concepts.md#test-guard) finding alone depends on your setup. With no
`.preci.yml`, or with the file `preci init` writes, a finding is only shown. In a file without a
`guard` line, `mode: block` also blocks on findings. In `async` mode nothing is stopped.

## Try the hook without Claude

This feeds preci the same JSON Claude Code sends. First save the checks and break a test, as in
[getting started](../getting-started/solo.md).

<!-- run -->
```sh
preci init --yes
```

<!-- run -->
```sh
git add .preci.yml
git commit -m "Add preci checks"
git push
```

<!-- apply: break -->
<!-- run -->
```sh
git commit -am "Break a test"
```

<!-- run exit=2 contains="preci ✗" contains="test_slugify" -->
```sh
echo '{"tool_name":"Bash","tool_input":{"command":"git push"}}' | preci hook claude pre-tool-use
```

Exit code 2 is how a hook blocks. The message on stderr is what Claude sees.

## If something is wrong

`preci doctor` checks the install, in `$CLAUDE_CONFIG_DIR` when that is set: the hooks, the program
they call, and the MCP server in Claude Code's config file. If that file cannot be read, doctor says
`recorded, not checked`. `preci doctor --fix` puts back what went missing for you or this repo, and
drops the records of repos that no longer exist. For another repo it prints the command to run there.

If `.preci.yml` cannot be read or is invalid, the push is blocked and the message says what is wrong.
The same happens when git refuses the repo because another user owns it. The message then has git's
own command to trust the folder. With `mode: warn` or `async` that case only warns.

A push goes ahead only when preci knows why it may. If git can't answer, a check has no result or preci
itself breaks, the push is blocked: `nothing could be checked, so this was blocked`, with the reason and the
next command. With `mode: warn` or `async` on the default branch it goes ahead and says first that nothing
was checked. At the end of a turn preci's own failures never hold Claude. The cause is written to
`preci/hook-errors.log` in the repo's git folder.

## Next

- The run takes longer than Claude waits: [When an agent is cut off](../guides/long-runs.md)
- Check every push, also your own: [Git hook](git-hook.md)
- Read hosted failures the same way: [Use it with GitHub Actions](../guides/github-actions.md#read-a-hosted-failure)
