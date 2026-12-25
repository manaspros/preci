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
- The [MCP server](../reference/mcp.md), registered with `claude mcp add`. It also lets you [say yes](saying-yes.md) in
  the session. If the `claude` command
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
- The hook doesn't see functions and aliases of your shell, or rules that you allowed for one session only.
- If another hook changes the same command, Claude Code takes one of the two changes.

## Your permission rules

Claude Code compares its rules with the command as it is typed. So `Bash(npm test)` as a `deny` rule doesn't stop
`preci -- npm test`. That is why preci looks at your rules itself, before it starts anything. It always does,
whoever starts it: Claude, a script, a command in the background or you in your own terminal.

| Your settings | What `preci -- npm test` does |
|---|---|
| A `deny` or `ask` rule could be about `npm test` | starts nothing |
| Any `deny` or `ask` rule about commands, and preci can't be certain what the command starts, as in `preci -- bash -c '$X; b'` | starts nothing |
| A `deny` or `ask` rule about `Read`, `Edit` or `Write`, and a word of the command could name such a file | starts nothing |
| Settings that preci can't read, or Claude Code was started with `--settings` or `--disallowedTools` | starts nothing |
| None of these, or no settings of Claude Code at all | starts it |

When it starts nothing, preci ends with exit code 2. It names the rule, the file with the rule, and the command
without preci. For a rule with something that the shell replaces, such as `~`, it asks for the same line as typed
instead. When Claude runs that one, Claude Code decides by your rules, and asks you if they say so. Only the
memory limit is missing then. No option turns this off.

- preci never allows anything. It aims to stop what Claude Code would have stopped, and no more.
- A rule without `*` is stricter here than in Claude Code: `Bash(npm test)` also stops `npm test -- --watch`.
- What a shell replaces, such as `$HOME`, `~` or `{a,b}`, stands for anything in a rule, because preci only sees the
  result. `Bash(rm -rf ~/*)` stops `rm -rf` for every whole path, and not `rm -rf build`.
- A rule about a whole line, such as `Bash(* | sh)`, stays with Claude Code. preci only sees one command of the line.
- In a rule for PowerShell, `Remove-Item` and its short names such as `rm` are the same.
- Code as in `python -c` is stopped when it names a program from one of your rules.
- The settings of your organization can be files, a value in the registry of Windows or a configuration profile of
  macOS. preci reads all of them.
- It reads the settings of your organization, of your user and of the folder it starts in, with all folders above. When
  it finds Claude Code among the programs that led to it, it also takes the settings of the folder where that one runs.
- Rules about files: `eslint --config .env` doesn't run when a rule names `.env`. `npm start` and `node x.js` do. What a
  program opens by itself, Claude Code doesn't see either.
- In WSL, the policies of Windows count when an administrator has set `wslInheritsWindowsSettings`, as for Claude Code.
- What a script or a `package.json` starts, preci doesn't see. Claude Code doesn't see it either.
- When preci can't find the process of Claude Code, it doesn't see rules that are only on its command line, in a config
  folder that only it was told, or in a project outside of the folder where preci starts. The config folder is also
  missed when the system doesn't show the environment of Claude Code and preci's own doesn't name it.
- After preci refused a command, the hook leaves that command alone for an hour.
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

A push goes ahead only when preci knows why it may. If git can't answer, a check has no result or preci
itself breaks, the push is blocked: `nothing could be checked, so this was blocked`, with the reason and the
next command. With `mode: warn` or `async` on the default branch it goes ahead and says first that nothing
was checked. At the end of a turn preci's own failures never hold Claude. The cause is written to
`preci/hook-errors.log` in the repo's git folder.

## Next

- The run takes longer than Claude waits: [When an agent is cut off](../guides/long-runs.md)
- Check every push, also your own: [Git hook](git-hook.md)
- Read hosted failures the same way: [Use it with GitHub Actions](../guides/github-actions.md#read-a-hosted-failure)
