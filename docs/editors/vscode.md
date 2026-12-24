# preci in VS Code

The extension runs your repo's preci checks and shows the failures in the editor. You need the
`preci` program first: [install it](../getting-started/install.md).

The extension is not on the Marketplace yet. **Nobody has run it inside a real VS Code.** Its unit
tests pass, and the test that starts VS Code has not been run.

## Install it from the source

From the preci repo, in `editors/vscode`:

```sh
npm ci
npm run build
npx @vscode/vsce@3.6.0 package
```

The last command writes a `.vsix` file. In VS Code, run **Extensions: Install from VSIX** and pick
it. Then open a folder with a git repository.

## What you get

- A status bar item that says `passed`, `failed`, `running` or `not installed`. It also says when a
  run is blocked, timed out or needs approval, when the shared checks did not run, and when only
  some checks were run. A result from before you opened the editor reads `last run passed`.
- Failures in the Problems panel, on the file and line.
- A "preci checks" view in the Explorer with the checks of the last run.
- Results of runs that something else started, such as a coding agent in a terminal.

The commands in the Command Palette start with `preci`: run the checks, rerun the failed ones, show
the digest of the last run, and set up preci.

## Settings and trust

`preci.path` is the full path to the program. Leave it empty to use the `preci` on your `PATH`.

The extension stays off in an untrusted workspace, because checks run code from the repo.

## Next

[Choose your checks](../guides/checks.md)
