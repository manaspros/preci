<!-- fixture: python-pytest -->

# Install, update, remove

One program, no account and no server. You need git 2.30 or newer.

> The install commands below work from the first release on. Until then,
> [build it from the source](#build-it-from-the-source).

## Install

macOS and Linux:

```sh
curl -fsSL https://preci.manaschoudhary.dev/install.sh | sh
```

Windows, in PowerShell:

```powershell
irm https://preci.manaschoudhary.dev/install.ps1 | iex
```

The installer downloads the newest release from GitHub, compares its SHA-256 checksum, and puts one file here:

| System | Folder |
|---|---|
| macOS, Linux | `~/.local/bin` |
| Windows | `%LOCALAPPDATA%\Programs\preci\bin` |

It adds the folder to your `PATH`, and prints what it changed and how to undo it. Open a new terminal, go to your repo and start the guided setup:

```sh
preci
```

You see a list of parts. Tick what you want and press Enter. Nothing changes before that.

### Settings for the installer

Set them as environment variables before you run it.

| Variable | What it does |
|---|---|
| `PRECI_VERSION` | Install this version instead of the newest |
| `PRECI_INSTALL_DIR` | Put the program in this folder |
| `PRECI_NO_MODIFY_PATH` | `1` leaves your `PATH` alone |

## Build it from the source

This needs Rust 1.89 or newer, and takes a few minutes:

```sh
cargo install --git https://github.com/manaspros/preci preci-cli --locked
```

## See whether it is right

```sh
preci doctor
```

It checks the program, git, your hooks and your checks, and prints the command that repairs each problem.

## Update

Run the install command again. Hooks call preci by its full path, so they use the new version at once. If you moved
the program to another folder, run `preci doctor --fix` in your repos.

## Remove

1. See which parts are on. `preci add` without a name only lists them:

   <!-- run contains="git-hook" -->
   ```sh
   preci add
   ```

2. Take each of them out. This undoes what preci changed in your settings:

   ```sh
   preci remove claude
   preci remove git-hook
   ```

   `git-hook` is per repo. preci names the other repos that still have it. If you added a line to husky or lefthook by
   hand, delete it there.
3. Delete the program, and take its folder out of your `PATH`:
   - **Windows:** delete `%LOCALAPPDATA%\Programs\preci`. Then open the list with
     `rundll32 sysdm.cpl,EditEnvironmentVariables` and remove that folder from your user `Path`.
   - **macOS, Linux:** delete `~/.local/bin/preci`, and in your shell profile the lines from `# >>> preci installer >>>` to
     `# <<< preci installer <<<`.
   - **Built from the source:** `cargo uninstall preci-cli`. There is nothing in your `PATH` to remove.
4. Delete what preci has saved, if you want: `.git/preci`, `.preci/out` and the line for it in `.git/info/exclude` in each repo, and the two folders named `preci`
   in your [config and cache folder](../how-it-works.md#what-it-writes).
5. `.preci.yml` and a condition in your workflow belong to your repo. Other people may use them.

If you delete the program first, the hooks let every push through and say so. Nothing breaks.

## Next

[Start in two minutes](solo.md)
