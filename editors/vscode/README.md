# preci for VS Code

Runs your repo's preci checks and shows the failures in the editor.

You need the `preci` program. [Install it](https://github.com/manaspros/preci#install), then open a folder with a git repository.

This extension is not on the Marketplace yet.

## What you get

- A status bar item that says `passed`, `failed`, `running` or `not installed`.
- Failures in the Problems panel, on the file and line. A failure with no file in the repo is listed on `.preci.yml`, or on the folder if there is none.
- A "preci checks" view in the Explorer with the checks of the last run.
- Results of runs started elsewhere, such as by a coding agent in a terminal. They load when the run ends.

## Commands

Open the Command Palette and type `preci`.

| Command | What it does |
|---|---|
| Run checks | `preci run` |
| Rerun failed checks | Runs only the checks that failed last time |
| Show digest of the last run | Prints the last run in the preci output channel |
| Set up preci | Opens `preci setup` in a terminal, or the install page if preci is missing |

## Settings

`preci.path` is the full path to the program. Leave it empty to use the `preci` on your PATH. It is a machine setting, so a repository cannot change it.

## Trust

The extension stays off in an untrusted workspace, because checks run code from the repo. It starts preci directly with a list of arguments, without a shell. It sends no telemetry.

## Development

Run these in `editors/vscode`.

```sh
npm ci
npm test            # unit tests, with node --test
npm run test:host   # downloads VS Code and tests the extension inside it
```
