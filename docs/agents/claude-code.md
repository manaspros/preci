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

It does not edit `CLAUDE.md`. `preci add claude --project` installs into the repo's `.claude/`
instead. `preci remove claude` undoes what was added for you and in this repo, and names other repos
that still have it.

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

## Safe builds

Claude also starts builds and tests of its own, and several at once can fill the memory. This part is off
until you add it:

```sh
preci add memory
```

It adds one more `PreToolUse` hook. When Claude wants to run `npm test`, the hook turns that into
`preci -- npm test`. [Your own commands](../concepts.md#your-own-commands) says what that does.
`preci remove memory` takes the hook out again.

The hook changes only one plain command that preci knows as a build, a test or a lint. It leaves everything
else as it is: pipes, `&&`, redirections, variables, patterns such as `*.js`, dev servers, watchers,
and package scripts that preci can't read to the end.

Your permission rules stay as strict as they were. Claude Code looks them up for the changed command
only, so the hook works around that:

| Your settings | What the hook does |
|---|---|
| No rule is about the command | changes it; Claude Code asks you as always |
| A `deny` or `ask` rule could be about it | nothing |
| An `allow` rule is about only one of the two forms, or the mode is `auto` | tells Claude the safe command for the next time |
| The mode is `plan` or `dontAsk`, or the sandbox is on | nothing |
| Rules on the command line (`--allowedTools`, `--disallowedTools`, `--settings`), or settings that preci can't read | nothing |

- When Claude Code asks about a changed command, you can choose not to be asked again. It then allows exactly
  this command, `Bash(preci -- npm test)`, and the hook goes on changing it.
- In PowerShell the hook leaves a command with `--` in it alone, such as `npm test -- --watch=false`. `npm` is a
  script there, and PowerShell takes the first `--` out. Behind `preci --` it would stay.
- In WSL the hook changes nothing. An organization can keep rules in the registry of Windows, where preci
  can't look.
- The hook doesn't see functions and aliases of your shell, or rules that you allowed for one session only.
- If another hook changes the same command, Claude Code takes one of the two changes.

## Rules and `preci --`

Claude Code compares its rules with the command as it is typed. So `Bash(npm test)` as a `deny` rule doesn't stop
`preci -- npm test`. The hooks of `preci add claude` and `preci add memory` both look at the command behind
`preci --`, also when preci is written with its path, in quotes or inside of `bash -c`:

| Your settings | What happens to `preci -- npm test` |
|---|---|
| A `deny` rule could be about `npm test` | it is denied |
| An `ask` rule could be about it | Claude Code asks you |
| preci can't read all rules, as in WSL, or some came with `--settings` or `--disallowedTools` | Claude Code asks you |
| Any `deny` or `ask` rule, and it isn't certain what stands behind `preci --`, as in `preci -- $X` | Claude Code asks you |
| A `deny` or `ask` rule about `Read` or `Edit`, and the command is no known build, test or lint | Claude Code asks you |
| None of these | nothing; Claude Code goes on as always |

- The hooks only make this stricter. They never allow anything.
- They look at the start of a rule and would rather stop too much. The message names the command without preci:
  started that way, your rules decide about it.
- Claude Code applies `Read(./.env)` also to commands that it knows, such as `cat .env`, but not to
  `preci -- cat .env`. That is why preci asks about these.
- A text that only mentions `preci -- npm test`, such as a commit message with a here document, can lead to a
  question too. Put the text into a file then: `git commit -F message.txt`.
- The hooks can't see a command that isn't in the text, such as one in a script or in base64.
- Without either hook nothing looks behind `preci --`. Then add rules for that form too, such as
  `Bash(preci -- npm test *)`, or deny `Bash(preci -- *)`.
- Don't allow `Bash(preci -- *)` or `Bash(preci *)`: that allows every command, because any can stand behind it.
  `Bash(preci run *)` is fine. `preci run` runs the checks of the repo and takes no command.
- In Bash, Claude Code takes `npm.cmd test` for another command than `npm test`. In PowerShell a `deny` rule for
  `npm test` also stops `npm.cmd test`, but an `allow` rule doesn't allow it.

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

If preci itself fails, it prints `preci: internal error, not blocking (see preci doctor)` and lets
Claude continue. The cause is written to `preci/hook-errors.log` in the repo's git folder.

## Next

- The run takes longer than Claude waits: [When an agent is cut off](../guides/long-runs.md)
- Check every push, also your own: [Git hook](git-hook.md)
- Read hosted failures the same way: [Use it with GitHub Actions](../guides/github-actions.md#read-a-hosted-failure)
