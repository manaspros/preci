# preci design decisions

## MSRV raised from 1.85 to 1.89

- Date: 2026-12-21
- Decision: the workspace `rust-version` is 1.89 (was 1.85).
- Reason: rusqlite 0.44 needs Rust 1.89 and rmcp 3.x needs 1.88, so 1.85 cannot build the planned dependencies.
- Affects: design spec and phase 1 plan, wherever they say "MSRV 1.85" (global constraints, Task 1 workspace manifest).
- Kept honest since 2026-12-22 by the CI job `msrv`, which runs `cargo check --workspace --locked` with 1.89 on Linux. `notify` is held at 8.2 and `notify-types` at 2.0.0 in `Cargo.lock` for it: `notify` 9.0.1 and `notify-types` 2.3.1 declare Rust 1.91.

## MCP server: hand-rolled stdio JSON-RPC, not rmcp

- Date: 2026-12-21
- Decision: `preci-mcp` implements the MCP stdio protocol itself (`initialize` with version negotiation, `ping`, `tools/list`, `tools/call`, `notifications/cancelled`) instead of depending on `rmcp`. The unused `rmcp` entry is removed from `[workspace.dependencies]`.
- Reason: spec sections 5 and 12 allow "pin rmcp or hand-roll the small stdio JSON-RPC layer". rmcp's API has broken compatibility often, we need four methods and seven tools (about 250 lines with tests), and the hand-rolled layer needs no macros, async runtime or `schemars` version to keep in step. It reads input on its own thread, so `ping` and cancellation work during a long `preci_wait`, and `serve` takes plain `BufRead`/`Write`, so protocol tests run in memory.
- Revisit if we need resources, prompts, streaming or progress notifications. Details: `crates/preci-mcp/README.md`.
- Affects: design spec sections 5 and 12 (no change to their wording; this picks the hand-rolled option).

## Pass line uses singular "check" for one check

- Date: 2026-12-21
- Decision: the agent digest's pass line reads `preci ✓ 1 check passed (run r_…, …s)` for one check and `N checks` otherwise.
- Reason: plain-copy rule, correct grammar wins.
- Affects: phase 1 plan Task 11 (`fake_pass_single_line`), whose text says "1 checks passed".

## Discovered checks run in warn mode

- Date: 2026-12-21
- Decision: when no `.preci.yml` exists, the checks preci detected run with `mode: warn`. A failing check still exits 1 (so the push hook still blocks), but guard flags only warn and do not exit 2.
- Reason: preci guessed those checks. Blocking a push over guard findings on guessed checks would punish the user for a config they never wrote. Human output says so once: "checks were detected automatically — guard warnings won't block; run preci init to save them".
- Affects: `resolve_config`, `RunReport::exit_code` callers, phase 1 plan Task 11.
- **Amended 2026-12-22: wrong in practice, and replaced by the next entry.** The decision assumed that exit code 1 makes the hook block. It does not: every hook (Claude, Codex, git pre-push) blocks only in `mode: block`, and `preci init` wrote `mode: warn` too. So nobody who kept the defaults ever had a push blocked. The end-to-end test missed it because it wrote `mode: block` itself.

## Failing checks block by default, the guard only warns: the `guard` field

- Date: 2026-12-22
- Decision: `.preci.yml` has an optional top-level field `guard: block | warn`. `mode` governs failing checks and `guard` governs guard flags. Without `guard`, the guard follows `mode` (it blocks in `block`, warns in `warn` and `async`), so an existing file behaves as before, including exit code 2 for a guard flag under `mode: block`. Detected checks and the file `preci init` writes use `mode: block` with `guard: warn`. `mode: warn` is the way to opt out.
- Reason: the promise of Phase 1 is a blocked push. A failing check is a fact about the code, so it blocks even when preci guessed the check. A guard finding is a guess from text patterns, so it needs an explicit choice before it holds up a push.
- A check that could not start (a missing program or folder) still exits 1 and blocks: it has not passed. It is reported as "could not start" with the program's name, never as a failure of the user's code.
- The report stores the guard setting it ran with (`guard_mode`); `preci approve` is suggested only for a run that the guard blocks.
- Affects: `Config`, `RunReport::exit_code`, the hooks, digest, `explain`, `status`, `doctor`, MCP, `preci init`; `crates/preci-cli/tests/default_blocking.rs` and `tests/e2e/phase1.rs` pin it.

## A commit on `main` is never compared with itself

- Date: 2026-12-22
- Decision: the base branch is `origin/HEAD`, else `origin/main` or `origin/master`, else the remote upstream of the local `main` or `master`, else that local branch. When only the local branch is left and it is the one checked out, the run reports no base, and nothing is labelled `BASE-FAILING`. The guard still compares uncommitted changes with `HEAD`.
- Reason: many clones have no `origin/HEAD`. The base was then the user's own `main`, so a commit that broke a test there was reported as "also fails on main".
- Affects: `Repo::default_branch`, `resolve::label_base`, `docs/concepts.md`.

## `preci approve` is a terminal barrier, not tamper-proof

Since 2026-12-25 there is a second way: see "A person says yes inside Claude Code".

- Date: 2026-12-21
- Decision: `preci approve` requires stdin and stdout to be terminals, shows a random five-word code on the controlling terminal (`/dev/tty`, `CONOUT$`) and reads the answer from it (`CONIN$`). The approval file `<state>/approvals/<input_hash>.json` is plain JSON, keyed by a hash of the check inputs plus the content of every changed file, and is not tamper-proof against a local user. Approved flags stay in the stored report as `approved` (audit trail) and do not count toward the exit code.
- Reason: design spec §7.3 says the override "isn't tamper-proof against a determined local user, and doesn't need to be". The goal is to stop an agent working through a tool channel. Org setups rely on a server-side approval instead.
- Affects: phase 1 plan Task 19, `preci explain` copy.

## Codex: hooks in hooks.json, MCP in config.toml, git pre-push as the push gate

- Date: 2026-12-21
- Decision: `preci add codex` writes `PreToolUse` (matcher `Bash`) and `Stop` command hooks into `$CODEX_HOME/hooks.json` (default `~/.codex/hooks.json`) and an MCP entry `[mcp_servers.preci]` (`command`, `args = ["mcp"]`) into `config.toml` in the same directory. Both call `preci hook codex <event>`, which shares the decision code with the Claude hooks. Codex has no `asyncRewake`, so `mode: async` only starts the run and tells the agent its id. `preci add git-hook` is the push gate that does not depend on the agent.
- Reason: Codex does have PreToolUse-style command hooks (exit 2 blocks, stderr is the reason), but they are "a useful guardrail, not a complete enforcement boundary", and Codex only runs a non-managed hook after the user has reviewed and trusted its hash (`/hooks` in the CLI). preci cannot do that review, so it tells the user to, and any change to a hook definition (for example a moved `preci` binary) needs a new review. Codex has no `args` exec form, so `command` is one quoted string that Codex runs through a shell.
- Affects: phase 1 plan Task 16 (the plan assumed a hook config shape to be confirmed in Step 0), `preci doctor` (should report untrusted Codex hooks if Codex exposes that).

## Git pre-push hook never blocks on preci's own failures

- Date: 2026-12-21
- Decision: the installed `pre-push` script checks that the preci binary exists (otherwise it prints `preci: internal error, not blocking (see preci doctor)` and exits 0) and then `exec`s `<preci> hook git pre-push "$@"`. The hook exits 1 only in `mode: block` when the checks fail; in `warn` mode it prints the human digest and exits 0. It reads the ref list git sends on stdin (bounded to 1 MiB, never from a terminal; a read error fails open) and checks only what is pushed: all-delete or tag-only pushes exit 0 at once, a push of exactly HEAD runs the checks, and a push of any other commit is skipped with `preci: pushing a commit other than HEAD — not checked (run preci run on it first)`. Checking another commit would need the pipeline to run in a temporary worktree of that sha; the base-probe worktree helper is not enough for that (a full run is rooted at the repo it is given), so it is left out of Phase 1. A dirty tree with HEAD pushed is checked as it is, like `preci run`. When lefthook, husky, `core.hooksPath` or a pre-push hook preci did not write is present, preci writes nothing and prints the exact line to add.
- Reason: a missing or broken tool must not make `git push` impossible, and overwriting another tool's hook is destructive.
- Affects: phase 1 plan Task 16.

## Codex hook command on Windows

- Date: 2026-12-21
- Decision: on Windows `preci add codex` writes `commandWindows` as the bare forward-slash absolute path plus arguments with no quotes (`C:/tools/preci/preci.exe hook codex pre-tool-use`), valid unchanged in cmd, PowerShell and sh. If the preci path has whitespace or a shell metacharacter (anything but letters, digits and `/ : _ - . + @`), it refuses with a message naming the path and saying to install preci to a path without spaces, ending with `preci add codex`. `command` stays POSIX-quoted for Unix.
- Reason: Codex does not document which shell runs hook commands on either OS, nor the tool name a Windows shell reports. Codex 0.178.0 is installed here and logged in, but a hook only fires during a model turn, `codex debug` cannot run hooks, and an isolated `CODEX_HOME` has no login (copying credentials to test was not done). So no shell was observed; the chosen shape is the one that does not depend on the answer.
- Affects: `preci add codex`, `preci doctor` (should flag a spaced install path).

## Notes on the agent hooks and the git hook together

- Date: 2026-12-21
- `preci add ... --dry-run`: the hook cannot tell it was started by a dry run, so a hook never behaves differently under it; dry runs only affect the installer.
- Double runs: with an agent hook and the git hook both installed, one push can run checks twice (agent hook, then git hook). preci does not dedupe in code: the pass cache keys on the check's inputs, so the second run replays cached passes and is close to free. A failing check is re-run, but then the agent hook has already blocked the push, so git never starts.
- Codex `Stop` never gets `additionalContext` (not valid for that event): the message to the agent is `{"decision":"block","reason":...}` and a quiet or failed-open Stop prints `{}`.

## guard and flaky are off-switches in the manifest

- Date: 2026-12-21
- Decision: the test guard and the flaky-test history are on by default (spec §6.2), so `preci remove guard` / `preci remove flaky` write `guard.enabled = false` / `flaky.enabled = false` to `<config_dir>/preci/settings.toml` through the install manifest (parts `guard-off`, `flaky-off`), and `preci add guard` / `preci add flaky` remove that entry. Remove then add restores the settings file byte for byte; add while already on says so and changes nothing. `signoff` writes `signoff.enabled = true` the same way. A settings file preci cannot parse gives the defaults, and says so (stderr on runs, `preci status`).
- Reason: there is nothing to "install" for a default-on feature, but turning it off has to be reversible exactly like every other part.
- Affects: `preci add`/`remove`, the run pipeline, signoff hooks, Task 18 setup and doctor.

## Shared MCP registration

- Date: 2026-12-21
- Decision: `preci add mcp`, `preci add claude` and `preci add codex` plan the identical MCP registration edit. The install framework treats an edit that several parts planned as shared: the first installer makes it, later ones only record that they need it, and it is undone only when the last of them is removed. `mcp` counts as installed when any of the three registered it.
- Reason: `claude mcp add preci` fails when the server already exists, and removing one part must not break another.
- Affects: `preci add`/`remove`, `preci status`, Task 18.

## unsafe is allowed in one module: Windows handle inheritance for detached children

- Date: 2026-12-21
- Decision: the workspace lint `unsafe_code` is `deny` (was `forbid`), and `crates/preci-core/src/proc.rs` has the only `#[allow(unsafe_code)]` module, with SAFETY comments. `preci_core::proc::spawn_detached` is the one way preci starts a background child (`preci run --detach`, async-mode hooks, the signoff status poster). On Windows it first clears `HANDLE_FLAG_INHERIT` on this process's stdin/stdout/stderr handles (`GetStdHandle` + `SetHandleInformation`, via `windows-sys`), then spawns with `CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW` and null stdio. Unix is unchanged.
- Reason: Rust's `Command` always passes `bInheritHandles = TRUE`, so a child inherits the hook's stdout/stderr pipe handles even with `Stdio::null()`. A host that reads a hook's output to EOF (Node's `close`) then waits for the child, which holds a held `git push` for as long as the child runs. Safe Rust has no way to clear the flag. The caller is a short-lived hook or CLI process, and clearing the flag only stops children inheriting those handles.
- Affects: every detached spawn; `tests/detach.rs` and `tests/signoff_wiring.rs` read the hook's pipes to EOF while the child is still running.

## Releases: hand-written workflow and installers, not dist

- Date: 2026-12-22
- Decision: `.github/workflows/release.yml`, `install/install.sh`, `install/install.ps1` and `packages/npm` are written by hand. `dist` (axodotdev/cargo-dist) is not used.
- Evidence (primary sources, read 2026-12-22): `dist` is maintained (v0.34.0 published 2026-11-02, repo not archived, pushed 2026-12-21, https://github.com/axodotdev/cargo-dist/releases). Its config reference (https://axodotdev.github.io/cargo-dist/book/reference/config.html) lists all six of our targets, shell, PowerShell, npm and Homebrew installers, `.sha256` files and GitHub attestations (marked experimental), but no Scoop. The installer templates miss the checksum requirement: `templates/installer/installer.ps1.j2` contains no checksum check at all, and `installer.sh.j2` continues with "no checksums to verify" when none is configured (and, per a summary of the part not read verbatim, also when `sha256sum` is missing, as on stock macOS). `templates/installer/npm/install.js` delegates to a `binary` module that was not checked.
- Reason: our installers must refuse a mismatched or missing checksum. With the installers hand-written, dist would only replace a short build matrix.
- Also: build provenance comes from `actions/attest-build-provenance`; a release tag must equal the Cargo version (`v0.1.0-rc.1` needs version `0.1.0-rc.1` in `Cargo.toml` and `packages/npm/package.json`); the npm name is `preci`, or `@preci/cli` if someone else owns `preci`.
- Affects: phase 1 plan Task 20.

## A failure that already exists on base still blocks: labelled BASE-FAILING, not waived

- Date: 2026-12-22
- Replaced on 2026-12-24 by "What was already broken on the base warns", for the push. What it says about the exit code and about marks still holds.
- Decision: a check that fails only with failures the base branch also has still fails. `preci run` exits 1 and a `mode: block` hook blocks the push; the digest tags those failures `BASE-FAILING`.
- Reason: the exit codes are fixed ("1 checks failed", one failed check gives 1), and a green result also drives signoff and later the verified attestation, so a run with a failing check must never report as passing: hosted CI would still be red.
- Trade-off: a red `main` blocks every push until it is fixed, or until the check is removed on the base branch.
- Affects: `RunReport::exit_code`; `tests/e2e/phase1.rs` pins this behaviour.

## What is installed is read from disk; the install record only explains it

- Date: 2026-12-22
- Decision: `install_state::look` in `preci-cli` is the one place that says what is installed. Setup, `add`, `remove`, `doctor` and `status` use it. It checks the record against the agents' files, the git hook, the settings file and the programs they call, for the current user and repo. preci's own hooks and MCP servers are recognised by command and arguments, not by exact value.
- MCP: the registration is read from Claude Code's config file (`~/.claude.json`, or `.mcp.json` for project scope), never with `claude mcp get`, which reports the connection status and so may start the server. The two files are documented (https://code.claude.com/docs/en/mcp); that `CLAUDE_CONFIG_DIR` moves `.claude.json` was observed, not documented. A file that is missing or unreadable gives "recorded, not checked".
- User edits: a whole file the user changed is never repaired automatically. `preci add <part>` replaces it after copying it to `<config>/preci/replaced/`, which preci never cleans up.
- Scope: `doctor --fix` and `remove` act on the user and the current repo. Other repos are named with the command to run there; records of deleted repos are dropped with a line saying so.
- Affects: `preci-agents` (`owned.rs`, `verify.rs`, `claude/registration.rs`), `crates/preci-cli/tests/install_state.rs`.

## Code that changes during a run: the run is not green

- Date: 2026-12-22
- Decision: preci compares the working tree before and after a run, by content. If `HEAD` moved, or a file of the commit was edited, deleted or restored, the run exits 1 even when every check passed. The report names the files and says to run again. Such a run is not evidence for the hooks, the Stop hook, signoff, the flaky history or the base test count. A pass is cached only if the check's input hash is the same after the run as before it.
- Files that are not in the commit (new, or already there and edited) are named in the report and keep the pass out of the cache if the check watches them, but do not make the run red. Many checks write a report such as `coverage.xml` that nobody ignores, often with a timestamp in it, and those repos could otherwise never push.
- Reason: a push sends commits, so only `HEAD` and tracked content can make the verdict untrue.
- A file of the commit that a check rewrites with new bytes each time, such as a tracked `coverage.xml` with a timestamp, would make every run red. So when all the changed files of the commit also changed during the last run of the same checks, preci takes them for the checks' own output: the run counts, one note names the files, and a pass whose inputs include them is not cached. The first push after such a file appears is refused and says to run again, and the next one goes through. One other changed file makes the run red again, and so does a moved `HEAD`. "The last run of the same checks" is the newest kept run with the same config in which every check that runs now ran too. The message says how to stop it for good: have the check write the file only when its content changes, or take it out of git.
- A verified run accepts no such file: it runs on a clean copy of the commit, and its signed result is about exactly that commit. So the message there does not promise that the next run accepts the file.
- Decision: a file that only became executable is named as such, with `git add --chmod=+x <file>` as the way out. On Linux and macOS `npm ci` does that to the `bin` of a package that is a folder of the repo, in every clean copy, so `preci verify` could never pass and the advice for rewritten files did not help. The run is still not green: the commit does not hold what was checked.
- In `mode: async` the agent is expected to edit while the checks run. A run whose checks all passed never wakes it; the changed files are handed over as information with the next turn. The run still exits 1 and is no evidence for the Stop hook, because it did not see the final files.
- A submodule counts as one file of the commit: its content is the commit that is checked out in it, plus the edits to its files. New files in it do not count.
- Remaining gap: a file of the commit that is edited by hand during two runs in a row looks the same as one a check writes, so the second run is accepted although it may not have seen the last edit.
- Remaining gap: a source file that is not in the commit yet and is created or edited during a run does not make that run red, so the Stop hook can accept a run that never saw the final version. It is checked once it is committed. A file that is changed and put back within one run is not noticed either.
- Affects: `RunReport::exit_code`, `RunReport::changed_during_run`, the pass cache, the flaky history, `preci signoff`.

## A push that includes HEAD is checked, whatever else goes along

- Date: 2026-12-22
- Decision: this amends "Git pre-push hook never blocks on preci's own failures", which ran the checks only for a push of exactly HEAD. The git hook now runs them whenever a pushed branch is at HEAD (`git push origin main other`, `--all`, a delete plus an update), and HEAD's result decides the whole push. Other branches and tags in the same push are named in a note as not checked; a tag that points at HEAD is not. A push without HEAD is still let through with `preci: pushing a commit other than HEAD — not checked (run preci run on it first)`, and a push of only deletes or tags still exits at once.
- The agent hooks always check HEAD. When the command names a branch or tag at another commit they print the same notes.
- Reason: `git push origin main other` moved the remote `main` to a commit whose checks fail, because the second ref turned the check off. A pre-push hook can only stop the whole push, so a failing HEAD has to hold the other refs too.
- Affects: `plan_push` and `pre_push` in `crates/preci-cli/src/cmd/hook/agents.rs`, `docs/agents/git-hook.md`.

## A `.preci.yml` that preci cannot use blocks the push

- Date: 2026-12-22
- Decision: a `.preci.yml` that cannot be read or is invalid is the user's config, not an internal error. A `paths` entry that is not a glob, and checks that wait for each other through `depends_on`, are invalid too. With an `org` block the loop check runs on the file and again on the merged config. The hooks that can block (Claude and Codex PreToolUse, git pre-push) block, with a message that names the file, the line when it is known, and `preci doctor`. The Stop hook only warns. Nothing is written to `hook-errors.log`. Every other failure inside preci still fails open.
- A git push that would not have been checked anyway (only deletes, only tags, or no branch at HEAD) is not held.
- Reason: a typo such as `mode: blok` turned the gate off and blamed "internal error", so a person who had asked for blocking checks had none and was not told why. The fix is one edit away, and `git push --no-verify` still works.
- Affects: `BackendError` in `crates/preci-agents/src/claude/hook.rs`, `crates/preci-cli/src/cmd/hook.rs`, `preci doctor` wording, `docs/agents/`.

## git's environment: settings are passed on, the repo location is used once

- Date: 2026-12-22
- Decision: preci's own git calls and every check run without the variables that name a repo (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE` and the rest of `git rev-parse --local-env-vars`). They keep `GIT_CONFIG_PARAMETERS` (`git -c`) and `GIT_CONFIG_COUNT` with its keys and values: those hold settings.
- Before the variables are dropped, `Repo::discover` asks git which repo they name. If git would not find that repo from its working tree (`git --git-dir=X --work-tree=Y push`), the `Repo` remembers the git folder and names it in each of preci's own git calls. Checks are not told.
- A git hook that finds no repo with files says that nothing was checked, and exits 0: preci cannot know what the repo wants. This includes a push from a bare repo.
- A repo that git refuses because another user owns it (`safe.directory`) is for the user to fix, like an invalid config: the hooks show git's own fix command and block, unless its `.preci.yml` says `mode: warn` or `async`. That file is read without git. A file with an `org` block blocks, because the policy may be stricter.
- Reason: containers pass `safe.directory` and tokens through `GIT_CONFIG_COUNT`. Without them preci's git refused the repo, the hook failed open, and good checks failed. With an explicit `GIT_DIR` the hook found no repo and let the push through without a word.
- Affects: `preci_core::proc`, `Repo::discover`, `Repo::command`, `Repo::hand_over`, `BackendError::Unchecked`.

# Phase 2 decisions

"Open" means the user may still change it.

## P2-1: The server uses rusqlite and postgres, not sqlx

- Date: 2026-12-22
- Decision: The server uses rusqlite and postgres, not sqlx.
- Reason: sqlx 0.9.1 needs Rust 1.94, above our 1.89 MSRV, and its SQLite driver can't be linked next to rusqlite 0.44. `$1` parameters and `ON CONFLICT DO NOTHING` let both databases share one SQL text. Calls run in `spawn_blocking`.
- Affects: §8 Server.

## P2-2: TLS uses rustls with ring

- Date: 2026-12-22
- Decision: TLS uses rustls with ring.
- Reason: ureq's default pulls in aws-lc, which needs a C build on every OS.
- Affects: preci-client, preci-server, preci-cli dependencies.

## P2-3: `preci/verified` is never `neutral` or `skipped`

- Date: 2026-12-22
- Decision: `preci/verified` is never `neutral` or `skipped`.
- Reason: GitHub counts both as passing ([F2]). Waiting is `in_progress`; everything unproven is `failure` or `action_required`.
- Affects: §7, `preci/verified`.

## P2-4: The App asks for `statuses: write` as well as `checks: write`

- Date: 2026-12-22
- Decision: The App asks for `statuses: write` as well as `checks: write`.
- Reason: GitHub requires it to pin an App as the expected source ([F3]). It doesn't get `contents: write`.
- Affects: GitHub App manifest.

## P2-5: Hosted jobs are listed, not inferred

- Date: 2026-12-22
- Decision: Hosted jobs are listed, not inferred.
- Reason: A `hosted:` list names each job and matrix leg with its OS and toolchain. Reading them out of workflow files would mean emulating Actions. A checker (T19) compares the list with the files.
- Affects: §7.2.

## P2-6: A PR can't weaken its own fallback

- Date: 2026-12-22
- Decision: A PR can't weaken its own fallback.
- Reason: `workflow_dispatch` runs the PR branch's copy of the workflow ([F5]). If that file, a reusable workflow it calls or an action under `.github/actions` differs from the tip of the default branch, its result needs a CODEOWNER's approval.
- Affects: §7.1.

## P2-7: Fork PRs are never dispatched

- Date: 2026-12-22
- Decision: Fork PRs are never dispatched.
- Reason: The fork's branch isn't a ref in the base repo. The check becomes `action_required` and tells a maintainer to check out the PR and run `preci verify`. A fork that is picked for a spot check needs a CODEOWNER's approval instead of the hosted run.
- Affects: §7.1.

## P2-8: Default-branch CI keeps its `push` trigger

- Date: 2026-12-22
- Decision: Default-branch CI keeps its `push` trigger.
- Reason: §7.1 has the server dispatch it; GitHub already does that without us, and it still works when the server is down.
- Affects: §7.1.

## P2-9: Repo config and trust keys come from the tip of the default branch

- Date: 2026-12-22
- Decision: Repo config and trust keys come from the tip of the default branch. If `.preci.yml` at the merge-base asks for something else than the tip's, and the PR's own copy does too, the answer is `action_required`: update this branch. The client applies the same rule before it signs.
- Reason: A removed key stops working at once, even for old branches. The config first came from the merge-base, as in Phase 1. Review C showed that a PR can choose its merge-base: any old commit, even one in the middle of a merged PR, with weaker checks. A commit that passed is still judged by the tip it passed against, so a later change on the default branch doesn't turn it red.
- Affects: §8.

## P2-10: With `org:` set, auto-detection is off

- Date: 2026-12-22
- Decision: With `org:` set, auto-detection is off.
- Reason: The server can't reproduce what a laptop detects, so it couldn't compute the expected hash.
- Affects: §8.

## P2-11: A verified run uses no cached passes and no path skipping

- Date: 2026-12-22
- Decision: A verified run uses no cached passes and no path skipping.
- Reason: "Covered" then always means "ran on this commit". It costs local time.
- Affects: §7.2, `preci verify`.
- Status: open.

## P2-12: A failed or `modified` submission holds the check at `failure`

- Date: 2026-12-22
- Decision: A failed or `modified` submission holds the check at `failure` until a newer acceptable submission for that commit.
- Reason: Hosted fallback starts only when nothing was submitted.
- Affects: §7.1, server decisions.
- Status: open.

## P2-13: Spot-checked PRs wait for the hosted result

- Date: 2026-12-22
- Decision: Spot-checked PRs wait for the hosted result. A pick stays with the PR until one check has finished, and closing the PR doesn't end it. A suspension holds for every device of the person, enrolled before or after, until an admin restores one.
- Reason: Otherwise a PR could merge green and turn red afterwards, and a new commit, a closed PR or a new device would be a way out.
- Affects: §7, spot checks.
- Status: open.

## P2-14: Bundle version = the release workflow's `github.run_number`

- Date: 2026-12-22
- Decision: Bundle version = the release workflow's `github.run_number` (plus an optional base).
- Reason: It rises with each run and stays the same on a re-run ([F6]), so re-running an old release can't publish old policy as new.
- Affects: §8, policy release.

## P2-15: The CLI creates the policy repo and signing key; the wizard shows the command

- Date: 2026-12-22
- Decision: The CLI creates the policy repo and signing key; the wizard shows the command.
- Reason: If the server did it, the server would hold the signing key.
- Affects: §10.2.

## P2-16: `preci propose` always uses the user's `gh`

- Date: 2026-12-22
- Decision: `preci propose` always uses the user's `gh`.
- Reason: That avoids giving the App `contents: write`.
- Affects: §8.

## P2-17: First run uses a one-time setup token printed in the server log

- Date: 2026-12-22
- Decision: First run uses a one-time setup token printed in the server log.
- Reason: OIDC can't protect the page that configures OIDC.
- Affects: §10.2.

## P2-18: The CLI proves its device key to get a 1-hour token

- Date: 2026-12-22
- Decision: The CLI proves its device key to get a 1-hour token.
- Reason: There is no refresh token to steal. Devices must log in again after 30 days, so someone removed from SSO loses access.
- Affects: §8 Auth.

## P2-19: A CODEOWNER can't label their own PR

- Date: 2026-12-22
- Decision: A CODEOWNER can't label their own PR.
- Reason: GitHub blocks approving your own PR but not labelling it.
- Affects: §7.3, org overrides.
- Status: open.

## P2-20: The hash covers the resolved guard level

- Date: 2026-12-22
- Decision: The hash covers the resolved guard level.
- Reason: `guard` may be absent, meaning it follows `mode`. The effective config always writes the resolved value, so "absent" and "the same value written out" hash alike. The `warn` that stage `report` applies locally isn't part of the hash.
- Affects: §8, config hash.

## P2-21: A guard flag needs a CODEOWNER for `verified` even when `guard: warn`

- Date: 2026-12-22
- Decision: A guard flag needs a CODEOWNER for `verified` even when `guard: warn`.
- Reason: §7 requires that the guard passed. `warn` only means the developer's push isn't blocked.
- Affects: §7, server decisions.
- Status: open.

## P2-22: Command approval starts from a baseline

- Date: 2026-12-22
- Decision: Command approval starts from a baseline.
- Reason: Org bundle commands are asked about the first time. In a repo without an org, the first base `.preci.yml` seen on a machine is recorded without asking, and only later changes ask, so the 2-minute first run stays prompt-free.
- When the default branch's `.preci.yml` cannot be used and the working copy can, the working copy's commands need the approval. It is likely a repair of a file that came with a pull, and its commands came with it.
- Affects: §7.3; Phase 1 has no such approval.

## P2-23: `preci verify --approved` runs the approved checks and ignores the working copy's `.preci.yml`

- Date: 2026-12-22
- Decision: `preci verify --approved` runs the approved checks and ignores the working copy's `.preci.yml`.
- Reason: A PR that edits `.preci.yml` would otherwise always be `modified` and could never pass. Its result is `compliant` because the approved checks are what ran; the edit takes effect only after review and merge.
- Affects: §8.

## P2-24: Left out of Phase 2

- Date: 2026-12-22
- Decision: Not in Phase 2: uploading failed logs (§8 opt-in), private Sigstore, SCIM, GHES testing.
- Reason: None is in the §10 scope or exit test. The GitHub base URL is configurable from day one.
- Affects: phase 2 scope.

## A hosted job can be claimed only from the layer that owns it, or above

- Date: 2026-12-22
- Decision: the owner of a hosted job is the highest layer that lists it or names it in `replaces`. A lower layer's check cannot claim it. If several allowed checks claim one job, it is covered only when all of them passed.
- Reason: a repo could otherwise add a check that always passes and keep a job the org requires from running.
- Affects: design §7.2 and §8, `preci_core::policy`, phase 2 plan T3 and T13.

## With an `org:` block, check names are resolved after the layers are merged

- Date: 2026-12-22
- Decision: names in `depends_on` and `replaces` are checked on the merged config when `.preci.yml` has an `org:` block. An unknown name is still an error. Without `org:` they are checked when the file is read, as before.
- Reason: a repo's check may depend on a check that only the policy defines.
- Affects: design §8, `preci_core::config`, `preci_core::policy::check_names`.

## P3-1: An eval's verdict is a field on the check result, not a new check status

- Date: 2026-12-22
- Decision: `partial` and `regressed` are stored as `Failed` plus `eval.verdict`, like `not_started`.
- Reason: Every place that asks "did it fail" stays right without a change, which a new status couldn't promise.
- Affects: §9, `preci_core::report`.

## P3-2: preci runs the eval tool once per trial

- Date: 2026-12-22
- Decision: Three separate runs instead of the tool's own `--repeat`.
- Reason: The budget can stop between trials, and all four tools behave alike.
- Affects: §9, eval runner.

## P3-3: The unit of an eval is the case

- Date: 2026-12-22
- Decision: Scores are averaged over trials per case, then head minus base per case, then a t interval over cases.
- Reason: Trials of one case aren't independent samples, so counting them as such would make the interval too narrow. Based on paired differences as in [G11].
- Affects: §9, `preci-evals`.

## P3-4: An eval has three outcomes, with a margin

- Date: 2026-12-22
- Decision: `regressed` when the whole interval is below 0 and the mean drop is larger than `max_drop`; `passed` when the interval's lower end is no worse than `-max_drop`; anything else is `inconclusive`. Defaults: 3 trials, 95% confidence, `max_drop` 5 points, and at least 5 paired cases.
- Reason: A small or noisy suite must be able to say "can't tell" instead of claiming a pass or a drop it can't support.
- Affects: §9, `EvalSpec`.

## P3-5: `inconclusive` warns and passes by default

- Date: 2026-12-22
- Decision: `on_inconclusive: fail` makes it fail.
- Reason: The recommended answer in the phase 3 plan §6. An org can choose the strict setting.
- Affects: §9.
- Status: open.

## P3-6: Model calls go through a loopback proxy on the laptop

- Date: 2026-12-22
- Decision: It forwards to the provider or to the org proxy.
- Reason: The tool gets a random local address, so its own key passes through unchanged and an org key never reaches the laptop.
- Affects: §9, `preci-llm`.

## P3-7: preci has no built-in price list

- Date: 2026-12-22
- Decision: A dollar cap needs `prices:` in the config; a token cap needs nothing.
- Reason: A price list in the binary would be wrong within months and nobody would notice.
- Affects: §9, `eval.budget`.
- Status: open.

## P3-8: The response cache key includes the trial number

- Date: 2026-12-22
- Decision: Each trial gets its own cached answers.
- Reason: Otherwise three trials would get one answer three times and the interval would shrink to nothing.
- Affects: §9, org model proxy.

## P3-9: Quarantined failures pass, visibly

- Date: 2026-12-22
- Decision: A failure passes only for a test listed in the policy repo, by name, with an end date at most 30 days away, and only if every failure of that check is listed.
- Reason: This amends "a failing check never reports green". It is reviewed, ends by itself and is always shown.
- Affects: §10 Phase 3, `verified`.
- Status: open.

## P3-10: Build hosts take names, not commands

- Date: 2026-12-22
- Decision: The queue holds repo, commit and check names. The host resolves the approved config itself.
- Reason: A hacked server can't run code on hosts.
- Affects: §3 anti-goal, §10 Phase 3.

## P3-11: A commit reaches a host through `refs/preci/host/<sha>` on the repo's own remote

- Date: 2026-12-22
- Decision: The ref is deleted afterwards, and uncommitted work is never sent.
- Reason: At the push gate the commit isn't on any branch yet, and source must not go through the server.
- Affects: §10 Phase 3, build hosts.
- Status: open.

## P3-12: A host operator approves policy commands once, at a terminal

- Date: 2026-12-22
- Decision: `preci host trust` means "this machine runs whatever the signed org policy says".
- Reason: Asking again for each policy change would stop the queue until someone logs in.
- Affects: §7.3, build hosts.
- Status: open.

## P3-13: Host results travel inside the laptop's attestation

- Date: 2026-12-22
- Decision: They are separately signed envelopes in `host_runs`.
- Reason: The server still judges one submission per commit.
- Affects: §7, `preci_attest::statement`.

## P3-14: GitLab uses commit statuses with "Pipelines must succeed", not external status checks

- Date: 2026-12-22
- Decision: `preci/verified` is a commit status there.
- Reason: External checks need Ultimate, and one that stays pending for more than two minutes counts as failed ([G2]), which a 10-minute check would hit every time.
- Affects: §4, GitLab.
- Status: open.

## P3-15: Conditions fail closed

- Date: 2026-12-22
- Decision: `when:` is CEL over the changed files, the branch and the repo. An expression that fails or runs too long, or a change of more than 300 files, means the check runs.
- Reason: GitHub's compare lists at most 300 files ([G8]), so both sides use that limit. `cel` is 0.16.1, not the 0.15 of the plan, because 0.15 has no limit on iterations.
- Memory and work: before a condition runs, `preci-when` works out from its text and the change how large its values and how much its work can get. Above 16 MiB for a value, 256 MiB of work or 256 KiB for all regexes together, the check runs. A regex has to be written out in the condition. It is built once, when the condition is parsed; `cel` itself builds it again in every step of a loop, which took 29 s for one condition. A thread of its own evaluates, for 5 seconds at most. The server evaluates conditions as well, over file names that anyone who opens a PR chooses, and `cel` itself limits only iterations and nesting.
- Affects: §5, `preci-when`.

## P3-16: Left out of Phase 3

- Date: 2026-12-22
- Decision: SCIM groups, promptfoo red-team runs, the OpenAI Batch and Realtime APIs in the proxy, GitLab external status checks, Bitbucket Data Center, publishing the extension or chart, private Sigstore and log upload.
- Reason: None is in the §10 scope or exit test. The last two are still open from P2-24.
- Affects: phase 3 scope.

## Revoking a bundle key takes its bundles out of use

- Date: 2026-12-22
- Decision: the server uses a bundle only while a registered key that wasn't revoked signed it. That covers the newest bundle, a bundle by version, the version comparison at publishing, new nonces and intake. An admin revokes a key with `POST /api/v1/bundle-keys/revoke`; the setup token can't. It is final, and it queues a sweep. A bundle that several keys signed stays while one of them does.
- Decision: `bundles::latest` and `bundles::version` return the signers with the payload, in the text form of `org.bundle_keys`. Whoever judges a result has to compare them with the repo's default branch.
- Decision: a new version may be at most 1,000,000 above the highest one ever published, counting bundles of revoked keys. Versions are workflow run numbers: one run a minute with nothing published would take almost two years to get there.
- Reason: a leaked key could publish a policy without checks that the server kept judging by after the key was removed, and one bundle with the highest possible version blocked every later release. Bundles of revoked keys count for the upper limit because laptops may have seen them and refuse lower versions.
- Trade-off: revoking the only key leaves the server without a policy until the next release. A release may replace a revoked bundle of the same version, whose envelope is then gone.
- Affects: design §8, `preci-server` (`bundles.rs`, `intake.rs`), phase 2 plan T11, T13 and T17, the policy repo's README.

## The setup link stops working for the sign-in provider once an admin has signed in

- Date: 2026-12-22
- Decision: until an admin has signed in, the setup link can save the provider again. After that only an admin's browser session can, also when setup is finished. A change of issuer or admin address ends all web sessions, unused enrollment tokens, waiting logins and admin rights in the same transaction. Enrolled devices stay. `preci-server --reset-setup` does the same and prints a new setup link.
- Reason: the link is printed in the server's log. Whoever reads that log must not be able to swap a working provider for their own. The reset needs access to the database, which is already full control.
- Affects: `POST /api/v1/setup/oidc`, plan T17.

## The first admin can be confirmed by hand when the provider doesn't vouch for the address

- Date: 2026-12-22
- Decision: the first admin still needs `email_verified: true` with the address given at setup. If the provider leaves the claim out, the server logs a warning, and the holder of the setup link can confirm the person by issuer and subject after they have signed in (`/api/v1/setup/admin`). Only someone who signed in with the admin's address can be confirmed, and only while there is no admin.
- Reason: some providers never send the claim. Trusting an unverified address would make anyone who can type it an admin.
- Affects: design §8, setup page.

## The provider's document is read every 10 minutes, and 8 sign-ins run at once

- Date: 2026-12-22
- Decision: the provider's addresses and keys are kept for 10 minutes and read again at once when a token's signature doesn't match them. At most 8 requests may use the provider at a time. Others wait 3 seconds, then get `503 sign_in_busy`. At most 10000 device-code logins may wait. Only a provider on the server's own computer may name addresses on that computer.
- Reason: sign-in needs no login, and a slow provider could otherwise hold every thread that other requests need.
- Affects: `identity::oidc`, `identity::cli_login`.

## The session cookie is `__Host-preci_session` on https

- Date: 2026-12-22
- Decision: with an https public address the cookie has the `__Host-` prefix. On plain http it is `preci_session`, because browsers refuse the prefix there. Both consent pages say who is signed in.
- Reason: a sibling site could otherwise plant a session, and someone would connect their computer to another person's account.
- Affects: `auth`, `schemas/api.openapi.yaml`. Everyone signs in once more after the upgrade.

## Enrollment doesn't prove that the client holds the key

- Date: 2026-12-22
- Decision: accepted as it is. Someone who knows a public key can enroll it for their own account, but can't sign with it.
- Reason: the client makes a new key at each login and sends it only then, so a key that others know is one that is already enrolled. A proof would change every enrollment call of the client.
- Affects: phase 2 plan T5 and T9.

## One server per database, held by a lock

- Date: 2026-12-22
- Decision: a server holds an advisory lock on Postgres, or a lock on `preci.lock` in the data folder with SQLite. A second one waits 30 seconds, then exits. If the connection with the Postgres lock breaks, no new job starts until the lock is held again.
- Reason: a starting server queues again what was running, and identical jobs are kept apart inside one process. With two servers both would run a job twice. A pooler in transaction mode breaks such a lock, so `PRECI_DATABASE_URL` must point at Postgres itself or at a pooler in session mode.
- Affects: `store::lock`, `jobs`, deployment docs.

## How a job ended is kept until the database has it

- Date: 2026-12-22
- Decision: an outcome that can't be saved is saved again before the next job is taken. Rows marked `running` that no worker holds are queued again after a failed claim or a lost lock. A push of a waiting job no longer resets its failed tries.
- Reason: after a short database outage such a job stayed `running`, and kept identical jobs from running until a restart. A job pushed every few minutes could fail forever without being listed as failed.
- Affects: `jobs`. A job may still run twice, as before.

## A stop waits 5 seconds for clients, and for running jobs

- Date: 2026-12-22
- Decision: on a stop signal no new job starts, open requests get 5 seconds, and running jobs finish. A second signal ends the process at once with exit code 130. A request must send its body within 30 seconds.
- Reason: `docker stop` kills after 10 seconds. One slow client used to hold the server until then.
- Affects: `serve`, `http`.

## Clean checkouts live in the user's cache folder, not in `.git/preci`

- Date: 2026-12-22
- Decision: the worktrees of `preci verify` are in `<cache folder>/preci/trees/<repo>/<key>`, or under `PRECI_CONFIG_DIR` when that is set. `<repo>` is a short hash of the repo's common git folder. On Unix only the user can open `trees`. No name in the path is one that tools skip (`.git`, `node_modules`, `target`, ...). The two newest per repo are kept. `preci clean` removes those of the repo, and each run removes those of repos that are gone.
- Reason: Jest skips every path with `/.git/` in it. Measured with the current version: a failing test exits 1 in a normal folder, and 0 under `.git/preci/verify/k` with `--passWithNoTests`, because no test is found. That would be signed as a pass. A folder below the repo also lets Node, ESLint and Cargo find files of the working copy by walking up.
- The temporary checkout of the base commit (`base-<run>`) is in the same place. In `.git/preci/tmp` a Jest failure that is also on base was labelled NEW.
- Affects: phase 2 plan T12, `preci_cli::verify::worktree`, `preci_cli::probe`.

## A check that can't run on this computer does not make a verified run fail

- Date: 2026-12-22
- Decision: a verified run is signed `PASSED` when nothing failed, timed out or could not start, and every required check either passed or was left out because of its `os` or `where: remote`. Those are listed as skipped, and the server demands hosted proof for them. Any other reason for not passing makes it `FAILED`. When no check ran, nothing is signed.
- Reason: a repo with one required Linux-only check could otherwise never go green from a Mac or Windows laptop.
- Affects: design §8, phase 2 plan T12 and T13.

## Reported files are relative to the repo root

- Date: 2026-12-22
- Decision: every file in a failure is relative to the repo root, with `/`, also when the check has a `cwd`. A relative path is looked up in the check's folder first and then in the repo root. An absolute path counts when it is in the checkout the check ran in, or for a base run in the checkout that one was made from. A file outside the repo, or a relative one that is in neither folder, stays as the tool printed it. `preci_core::paths::CheckDir` does this, and turns a file back into the tool's form when failed tests are run again.
- Decision: fingerprints keep using the path relative to the check's folder. They did not change for checks with a `cwd`, nor for relative paths, nor for absolute paths that start with the check's folder as git spells it. They don't depend on which files exist, so a base run and a head run agree.
- Changed fingerprints: absolute paths that preci used to leave absolute, because they had a `\\?\` prefix, went through a link, or were in the repo but outside the check's folder. Those contained the checkout's own path, so a base run could never match them. Their history starts again.
- Trade-off: two checks in different folders with the same test name, message and relative path still share one fingerprint, as before. Using the repo path would separate them, but would drop the history of every check with a `cwd`.
- Affects: agent digest, `--json`, MCP answers, the VS Code extension, `preci-core` (`paths.rs`), `preci-cli` (`pipeline.rs`), `preci-digest`.

## P3-17: A forge without tree hashes relies on the commit id

- Date: 2026-12-22
- Decision: `Forge::commit_tree` returns `Result<Option<String>>`. `None` is a fixed property of the forge, and only Bitbucket Cloud has it. There, `evaluate` still requires the attested commit to equal the head exactly, leaves out the tree comparison, and says so in the check text. A failed or empty answer is an error and proves nothing.
- Reason: the Bitbucket Cloud REST API returns no tree hash for a commit (https://api.bitbucket.org/swagger.json). The commit id fixes the tree.
- Affects: §7, `Forge`, T8, T9, T16.

## The allow-list covers what a command runs with, and what an open field changes

- Date: 2026-12-22
- Decision: with `allow` set, a check in a policy file may set only the environment variables that `allow_env` in `org.yml` lists, compared exactly. Its `cwd` has to stay inside the repo; `/`, `\` and drive letters are read the same way on every system.
- Decision: the same rules hold when `.preci.yml` changes a field that a policy check lists under `overridable`. The policy's value stays and a note says so. Checks that `.preci.yml` adds itself aren't affected.
- Reason: `env: {PATH: ./tools}` or `NODE_OPTIONS` turns an allowed `npm test` into another program, and an open `run` let a repo turn a required test into `true`. A list of forbidden names would always miss some.
- Limits: a folder in the repo can be a link that leads out of it, and an allowed command still runs what the repo tells it to.
- Affects: design §8, `preci_core::policy` (`OrgPolicy::allow_env`), `schemas/policy.schema.json`.

## Policy that would silently do nothing is an error

- Date: 2026-12-22
- Decision: these are errors in a policy file: a glob under `protected` or `paths` that can't be read, a name written twice in one mapping (`checks`, `env`, `runner_rates`), and a YAML file whose ending isn't exactly `.yml`. The first two are errors in `.preci.yml` too, for `checks`, `env` and `paths`.
- Decision: the guard flags a `protected` pattern that it can't read as a protected-file edit without a file, on every run, because nobody can say what the pattern should have covered.
- Decision: a policy check that replaces a hosted job which no policy file lists is allowed. `preci policy check` prints a note, because each repo then says which system the job needs.
- Decision: `required` changes an upper layer's value only when the file writes it. `Config::required_set` remembers that, outside the JSON and the hash.
- Reason: each of these looked fine in review and then protected nothing, dropped a check, or applied a setting nobody wrote.
- Affects: `preci_core::{config, policy}`, `preci-guard`, `preci policy check`.

## The signing key is stored only where the branch `main` alone can use it

- Date: 2026-12-22
- Decision: `preci policy key` accepts a `release` environment with a custom list that holds the branch `main` and nothing else. An empty list gets `main`. Any other entry, a tag called `main` included, stops it before a key is made, and the message names the entries. preci removes nothing itself.
- Decision: an environment for protected branches is accepted only when `main` has a branch protection rule. GitHub: "If no branch protection rules are defined for any branch in the repository, then all branches can deploy" (https://docs.github.com/en/actions/reference/workflows-and-actions/deployments-and-environments, read 2026-12-22).
- Limits: with the second kind, other protected branches can use the key too. Rulesets don't count as protection rules here.
- Affects: `preci policy init`, `preci policy key`.

## A release is built from the commit, not from the folder

- Date: 2026-12-22
- Decision: `preci policy release` reads the policy files from the commit with `git ls-tree` and `git cat-file`, and refuses if the folder holds other policy, apart from line ends. A link or submodule in a policy place is an error.
- Reason: `git status` names neither the files of a repo inside the repo nor files marked `skip-worktree`, so unreviewed policy could be signed.
- Affects: `preci policy release`.

## The policy repo checks preci's build provenance before it runs preci

- Date: 2026-12-22
- Decision: both workflows of the template download the release archive and run `gh attestation verify` on it with `--repo`, `--signer-workflow`, `--source-ref refs/tags/v<version>` and `--deny-self-hosted-runners`. Only then is it unpacked. They no longer run `install.sh`.
- Reason: a release's files, its checksums included, can be replaced by whoever can edit the release, and the signing key goes to the installed program. A pinned SHA-256 would do as well, but the template is built into preci, and a binary can't hold the checksum of its own archive.
- Source: https://cli.github.com/manual/gh_attestation_verify, read 2026-12-22.
- Open: preci has no release yet, so the step hasn't run. GitHub's docs don't say whether the token of another repo's workflow can read the attestations of a public repo. Try both before the first org uses the template. Immutable releases should also be turned on for the preci repo.
- Affects: `templates/policy-repo`, plan T11.

## What the server checks in a bundle, and for a nonce

- Date: 2026-12-22
- Decision: a bundle names the server it is for (`server`, optional so that older bundles stay readable). The server refuses a bundle for another address, one whose `org` differs from `name` in its org.yml or from the policy it already has, one that lasts more than 90 days, and one issued more than 5 minutes in the future.
- Decision: the client refuses a bundle, fresh or saved, that names another server than `org.server` of the repo. The addresses are compared parsed: the case of the host, the default port and a slash at the end don't matter.
- Decision: a bundle may have 3 signatures at most. The server checks 60 bundles without a registered signature a minute. Then it answers 429 to everyone until the minute is over, because it can't tell a release from a forgery without checking. The count is per process and not per sender: behind a proxy all senders look the same.
- Decision: a nonce is refused when the repo isn't on the server's own GitHub host, when the newest policy has expired, and after 200 runs of one device within an hour. Rows are deleted a day after they expire.
- Decision: a result with text in a guard message is refused, and its nonce is used up.
- Trade-off: to rename an org, revoke the keys of the old policy first. Someone who floods the publish address can delay a release; a policy lasts 30 days and is renewed weekly.
- Affects: design §8, `preci_attest::bundle`, `preci-server` (`bundles.rs`, `intake.rs`).

## P3-18: Resetting setup turns SCIM off, but lets nobody back in

- Date: 2026-12-22
- Decision: `preci-server --reset-setup` also removes the SCIM token, which turns SCIM off, and prints that. People whom SCIM made inactive or removed stay refused. People it doesn't know can sign in again. An admin turns SCIM on again with a new token.
- Decision: SCIM is on once there is a token and the identity provider has sent the first person. A token alone locks nobody out.
- Decision: a person removed through SCIM answers 404 and frees the user name, as RFC 7644 section 3.6 asks. Their row stays, so that preci still knows whom to refuse.
- Reason: SCIM refuses everyone it doesn't list. If the old identity provider is gone, nobody could sign in through a new one, and the reset is the only way back in.
- Limit: someone who was removed or made inactive and later returns under a new provider needs to be added through SCIM again.
- Affects: `scim`, `settings::reset_setup`, `identity::enroll`, admin docs.

## P3-19: Lower layers can't loosen an eval, a build host or a condition

- Date: 2026-12-22
- Decision: `eval`, `host` and `when` follow the rule of every other field: a team file, a repo file or `.preci.yml` changes them only where the check lists them under `overridable`. A refused change is a problem in the policy repo and a note on the laptop. Both name the field and the next step.
- Decision: two changes of an eval are always allowed, because they are stricter: a lower or additional cap in `budget`, and `on_inconclusive: fail`. A cap that the lower file doesn't name stays. Every other difference is refused by its own name, such as `eval.max_drop`. A setting that is left out of an `eval` block counts as its default there, so it can be refused too; the message says so. With `eval` open, the lower block replaces the whole upper one.
- Decision: a change of `kind` to or from `eval` needs both `kind` and `eval` open.
- Decision: with `allow` set, `eval.output` in a policy check has to stay in its folder, like `cwd`.
- Decision: the prices in `model_proxy` win over `eval.prices` in every file, `org.yml` included. A price that is too low would make a budget in dollars last longer.
- Limits: `where: local` is the default, so a lower file that writes it over `where: host` changes nothing and isn't told. The same goes for other fields written at their default.
- Affects: design §8, `preci_core::policy`, `preci policy check`, `preci propose`, `PUT /api/v1/bundles`.

## P3-20: Only `quarantine.yml` can excuse a test

- Date: 2026-12-22
- Decision: entries are read from `quarantine.yml` at the top of the policy repo and nowhere else. In a team or repo file, or in `.preci.yml`, `quarantine` is an error that says where it belongs.
- Decision: an entry names one repo, check and test. Names are compared exactly, and one that starts or ends with `*` is an error. The check has to be defined by a policy file for that repo.
- Decision: `until` is the last day that counts, in UTC, at most 30 days ahead. `preci policy check`, `preci policy release` and the server refuse a later one. `Effective::quarantined` also ignores it, in case a policy was signed some other way.
- Decision: an entry that has ended is never a problem, so an old file doesn't block a release.
- Affects: design §8, `preci_core::policy` (`Quarantined`, `PolicySet::problems_at`), `preci quarantine add`.

## P3-21: Policy files name a repo with its host

- Date: 2026-12-22
- Decision: team lists, repo files and quarantine entries match the full name of a repo. Before, `acme/app` on GitLab got the rules that were written for `acme/app` on GitHub.
- Decision: a name without a host is on github.com, as everywhere else. `repos/<name>.yml` stands for the org's repo of that name on github.com. For any other host the file is `repos/<host>/<owner>/<name>.yml`, such as `repos/gitlab.com/acme/platform/app.yml`. The owner is written out, because on another host it can differ from the org's name, and GitLab has groups in groups. Folders work on every system, while `:` isn't allowed in file names on Windows.
- Decision: a file under `repos/github.com/` is an error, so that a repo has one place for its file.
- Decision: `preci policy check` and `preci policy release` print the full names. When the policy repo is on another host than the repos it names, `preci policy check` prints what to write instead. A repo whose path is listed only for another host gets a note, in `preci status` and in each run.
- Consequence: an org that has only GitHub Enterprise Server has to add its host to these names. `org.yml` still applies to every repo.
- Affects: design §8, `preci_core::policy`, `preci-server` (`views.rs`).

## P3-22: What a person agrees to with `preci host trust`

- Date: 2026-12-22
- Decision: a build host keeps, for each server, the fingerprints of the keys that may sign the policy and the owners or repos it runs checks for. `preci host trust <server>` shows both before it asks for the code. `--repo <owner>` or `--repo <owner>/<name>` names what to serve and can be repeated. Without it, it is the org's own name as an owner on github.com.
- Decision: the host refuses a job for any other repo before it fetches anything, and a policy that no confirmed key signed before it runs anything. The refusal ends with the `preci host trust` command that would allow it. The policy itself may change without a new question.
- Reason: a job names a repo, and the repo's default branch names the policy keys. Whoever controls the server could offer a repo of their own with their own key and commands. The signature alone doesn't stop that.
- Decision: on a host nobody approves single commands. Host trust stands for that, and it holds only because commands come from the signed policy and from `.preci.yml` on the default branch, never from the server or the commit.
- Decision: a check on a host gets a fixed list of variables (`crates/preci-cli/src/host/env.rs`) and what its own `env` sets. Proxy settings and `SSH_AUTH_SOCK` are not on the list. git finds no user or system config there.
- Decision: a host answers a job it won't do with a signed result that isn't passed, in which every check is skipped and the config hash is empty. The laptop shows that as "the build host refused, and nothing was run", never as failed checks.
- Limits: this is no sandbox. A check runs as the operator's user and can read that user's files, the host's key and git logins included. Ignored files that a check leaves in a worktree can still be there for the next commit that uses it. Git LFS files stay pointers on a host.
- Affects: design §8, `preci_cli::host`, `preci host`.

## P3-23: What the org model proxy keeps, reaches and counts

- Date: 2026-12-22
- Decision: the provider key is in the `settings` table as it is, like the server's other credentials. Whoever reads the database or a backup of it has the key. Use a separate key for preci, with its own spending limit at the provider.
- Decision: the server sends model calls only to public addresses, over https. The lookup that the connection uses refuses private, link-local, metadata and other reserved addresses, also when they are written as IPv6, so a second DNS answer can't lead elsewhere. Debug builds also reach this computer, for tests.
- Consequence: an internal model gateway can't be used. Neither can an HTTP proxy, because it would do its own lookup, so a server that reaches the internet only through one can't offer the model proxy.
- Decision: a call writes its receipt with an estimate in the transaction that checks the caps, and corrects it afterwards. A call that breaks off, or a server that stops, leaves the estimate counted. A call that the provider refused costs nothing.
- Decision: under a cap in dollars the proxy refuses fast and priority tiers, regional pricing and paid tools, and models without a price.
- Limits: long prompts, audio and images can cost more than is counted. So can a default in the provider account, such as a priority tier for the project or a US region for the workspace, because the request doesn't show it.
- Decision: answers are kept only with `cache_hours`, and never shared between repos or trials. The device names the repo of a run, so a device that sends the very same request for another repo's name can get that repo's kept answer.
- Decision: a build host may start a run only while it holds a running job for the same repo, commit and check. The run ends with the job.
- Affects: `llm_proxy`, `preci_llm::forward`, `model_proxy` in `org.yml`, admin docs.

## P3-24: No log level shows secrets

- Date: 2026-12-22
- Decision: `preci-server` builds the `log` crate with `max_level_debug`. At `trace`, ureq logged whole requests, with the tokens of forges, the sign-in client secret and the model provider key.
- Decision: the limit is in the build, not in a log filter, because `RUST_LOG` could undo a filter. `log::STATIC_MAX_LEVEL` holds in every profile unless a `release_max_level_*` feature is set, and `preci-server` doesn't compile when it allows more than `debug`.
- At `debug`, tokio-postgres logs each statement with its parameters. The server's `Param` type prints none of their values, and a test on Postgres checks it for the model provider key.
- Consequence: `RUST_LOG=trace` shows no trace messages of libraries that use `log`. The server's own messages use `tracing` and are not affected.
- Limit: the command line tools install no logger, so nothing is logged there. If one of them ever does, it needs the same limit.
- Affects: `Cargo.toml`, `preci-server`.

## Hosted runs are stored like runs, and never count as runs

- Date: 2026-12-23
- Decision: `preci ci` saves a failed hosted run as `gh_<run id>` in the run index, so `digest`, `log`, `search` and the MCP tools work on it. `latest`, `latest_for_commit` and `recent_reports` leave these out, so a hosted run is never evidence for a hook, signoff, the flaky history or `preci wait`.
- Decision: only `gh api` is used. Log text is cleaned before it is stored, the digest says it is data, and the only command suggested is one of this repo's own checks.
- Decision: a failure is `BASE-FAILING` only when the newest finished run of the same workflow on the default branch has the same job with the same test and message.

## `preci stats` counts events, and estimates only minutes

- Date: 2026-12-23
- Decision: `preci stats` is a part. While it is on, each run and each held push adds one line to `<config>/preci/stats/<repo>.jsonl`. Nothing is derived from the saved runs, which are pruned.
- Decision: minutes not spent are blocked commits (not attempts) times the known job lengths, labelled as an estimate, and left out when no length is known. Money needs a price the person gave and a repo that is not public; preci has no price list (P3-7).
- Open: an org's `runner_rates` are not read.

## P3-26: The rules for judging a commit are the same on every forge

- Date: 2026-12-22
- Decision: `evaluate` and `decide` hold the rules, and the `Forge` trait only answers questions. What a forge can't answer, or cuts off, needs a CODEOWNER of the whole repo. It never counts as "nothing changed".
- Decision: the workflow files are the ones that decide what hosted CI runs. On GitHub: the workflow, the reusable workflows it calls and `.github/actions`. On GitLab: the file of `ci_config_path` and its local includes. On Bitbucket: `bitbucket-pipelines.yml`.
- Decision: a team owns code only with write access of its own. GitLab answers this for groups that the project is in or was shared with. Bitbucket doesn't tell who is in a group, so groups own nothing there.
- Decision: a person is every account with the same email address, in any case of letters. A suspension holds for all their devices, build hosts and model proxy runs. A new sign-in provider or an entry that SCIM removed and added again doesn't end it.
- Limit: a GitLab group that was shared only with a parent group may not be in GitLab's answer. Then it owns nothing, and a person has to be named.
- Affects: `forge`, `evaluate`, `decide`, `overrides`, `identity`, `hosts`, `llm_proxy`, `scim`.

## The server is optional

- Date: 2026-12-22
- Decision: the main way to use preci needs no server, no login and no dashboard. The developer's computer, git and `gh` do everything. A company and a single person are the same case.
- Decision: checks for many repos come from a git repo ("Shared checks"). A change counts when it is merged there. The review of that pull request is the control.
- Decision: a server stays possible for an org that wants signed results on its pull requests. Its signed policy wins over `shared`, and the user is told.
- Decision: every feature is a part that a user adds or leaves out. `preci add` lists them all. The guard and the flaky history are on by default, because they are part of a plain `preci run` and change nothing outside it. `preci remove` turns them off.
- Limit: without a server, nothing proves that a person ran the checks. Signoff is an honor system.
- Affects: design §3, §4 and §8, `preci add`, docs/getting-started/team.md.

## Shared checks come from a repo that `.preci.yml` names

- Date: 2026-12-22
- Decision: the key is `shared: owner/name` or `host/owner/name`. It says what a reader needs to know, that these checks are shared, and doesn't suggest a server or rules from above as `policy` or `org` would. A URL is refused, because it could hold a password, an option for git or a transport that runs a command. The message doesn't repeat it.
- Decision: the key counts only on the default branch. The files, the merge rules and the code are those of the policy repo. `stage` may be left out and then means `enforce`, because merging is the release.
- Decision: preci keeps the policy files of the version in use in the user's config folder. It looks for a newer one at a run, at most every 5 minutes, for at most 10 seconds and 50 MB. The repo is fetched into a bare repo without tags, submodules, hooks or templates, and nothing is checked out. A link or a submodule in place of a policy file is refused.
- Decision: a new version is used if it has no mistakes and its history continues the one in use. If not, the version before it stays in use and the user is told. A history that doesn't continue waits for a person: the owner may have given up the name, and a stranger's first step would be to turn checks off.
- Decision: a person agrees to the commands once per central repo, not once per repo that uses it. The question shows the repo and the commands.
- Decision: without any copy, the repo's own checks run. The result says that the shared ones did not, and is never green for signoff.
- Rejected: a second engine for merging, because two would disagree. Also rejected: a signing key for the central repo, because access to it is what git already controls.
- Affects: `preci_cli::shared`, `preci_cli::resolve`, `preci_cli::trust`, `preci_core::policy`.

## A check that is off above stays off below

- Date: 2026-12-22
- Decision: `disabled` is a list of `check` and `reason` in `org.yml`, team files, repo files and `.preci.yml`. It is about the name, so it also holds for a check that is added later.
- Decision: only the file that defines a check, one at the same height or one above it can turn it off. A lower file that tries is refused with a note.
- Decision: a check that is off is in the report with who turned it off and why. It isn't passed, and a hosted job that it replaces isn't covered. Checks that wait for it run without it.
- Decision: the same command under another name runs, with a clear warning. Refusing it would need a comparison of what commands do, which preci can't make.
- Limit: the warning needs the check that is off to be written down in some file. Once a repo has merged a rename and no file defines the old check, preci can't recognize the command.
- Decision: turning a check on again brings a command that never ran on that computer. It is asked about like any other new command.
- Decision: `disabled` is part of the config hash, and only when it isn't empty. So hashes from before stay valid.
- Affects: `preci_core::policy`, `preci_core::report`, the digest.

## A push that changes only CI files is not checked

- Date: 2026-12-22
- Decision: such a push goes ahead with one line, because the change counts only after its pull request is merged. The guard still names what it weakens. That holds in `guard: block`, too.
- Decision: the CI files are `.preci.yml`, `.gitlab-ci.yml`, `.github/workflows/*.yml` and `*.yaml`, and in a central repo its policy files. Scripts and composite actions are not on the list, because checks can call them. A repo is central when `org.yml` on its base can be read as one.
- Decision: the answer comes from comparing the trees of the merge-base and `HEAD`, without rename detection. Links, submodules and names that aren't UTF-8 count as something else. When git can't tell, when `.preci.yml` has a mistake, or when the command could change or send more than `HEAD`, the checks run.
- Decision: a push with other changes is checked with the version on the base branch, not with the working copy's. Before, a push could bring its own checks. `preci run` still uses the working copy, so an edit can be tried. The first `.preci.yml` of a repo is used as written.
- Limit: with an org server, a push that isn't checked has no signed result, so its pull request waits for hosted CI.
- Affects: `preci_cli::ci_change`, the hooks, `preci propose`.

## P3-27: A signed result rests on nothing that an earlier run or the author chose

- Date: 2026-12-23
- Decision: a signed run uses only package folders that `setup` made in an empty copy for exactly this tree. preci compares the content of these folders with what `setup` left. If anything differs or can't be read, it starts over. `setup_inputs` skips `setup` only in runs that sign nothing, because no list says for certain what `setup` reads.
- Cost: `npm ci` with a warm download cache for a project with 177 packages (62 MB, 2,065 files) took 19, 24 and 32 seconds on a busy Windows laptop. This is what each new commit pays. Reading and hashing the same files took about 1 second, measured with a script and not in preci itself.
- Decision: a tool that doesn't say its version within 10 seconds is asked once more, for up to 60 seconds. Then the run stops. A slow tool is never taken for a missing one, because the versions are signed and choose the clean copy. A build host tells the server that it is alive from a task of its own, so that such a wait doesn't cost it the job.
- Decision: the score of an eval's base that was measured with the `node_modules` of the user's folder is never used by a run that doesn't have that folder.
- Decision: the server compares test files, protected files and CI files with the tip of the default branch too, because the author picks the commit where a branch starts. An old version needs an update of the branch, and an owner's approval doesn't replace it. When a forge can't list all changes, an owner has to approve.
- Decision: a branch that is behind only on other files needs nothing.
- Decision: a push to the default branch queues the open commits that wait for a person, at most 50 at once and once in 10 minutes for each repo.
- Limit: an eval compares with the commit where the branch starts, so a branch from an older commit is compared with that older score.
- Affects: `verify::worktree`, `verify::platform`, `host::serve`, `evals::store`, `evaluate`, `decide`, `setup_inputs`, admin docs.

## Removing a part deletes what it kept

- Date: 2026-12-23
- Decision: `preci remove flaky` also deletes the test history of the repo it runs in, as `ci` and `stats` delete what they saved. The saved runs stay, because they belong to `preci run`.
- Decision: the copy of shared checks stays while the default branch still names them. Afterwards nothing says which copy is meant, so `preci clean` deletes the ones that no repo on the computer has used for 30 days. A copy that waits for a person stays.
- Limit: with the copy goes the knowledge of its history. If the central repo is named again later, preci takes the version it finds then, and asks about commands that nobody agreed to yet.
- Affects: `preci remove flaky`, `preci clean`, `preci_cli::shared`.

## `preci fix` saves everything before it starts

- Date: 2026-12-23
- Decision: `fix` is a part. While it is off, no digest names it and nothing is saved. A push, a hook or a run never starts a fix.
- Decision: a check can name its `fix`. Otherwise preci makes one from `run` for tools it knows. A command that is more than one call of a tool gets none, because preci can't tell what the rest does.
- Decision: before a fix, preci copies the bytes of all files that git doesn't ignore, and the index, to `<git folder>/preci/fix/`. It doesn't use `git stash`: that is shared between worktrees, normalizes line ends and leaves the index in another state after a conflict.
- Decision: an undo is a swap, so a second one brings the fix back. It stops when `HEAD` moved, and when a file may hold somebody's work: it was edited after the fix, it is outside the check's `paths`, or the fix was cut short. It names the files, and `--force` goes on.
- Decision: after an undo with `--force` no other fix starts, and the part can't be removed, until what it took out is back or was given up with `preci fix --keep`. The same holds while a fix or an undo is unfinished.
- Decision: before an undo replaces anything, it copies the files that it takes out to `<git folder>/preci/fix/<worktree>/taken-<n>/`, and names them and the folder. The next fix doesn't delete them; the last five folders per worktree stay. When a second undo has put the files back, their folder goes. `preci remove fix` deletes everything else that was saved, keeps these folders and names them, because they can be the only copy.
- Decision: an undo looks for a lock on git's index and for links in the way before it replaces anything. It never writes through a link, also with `--force`.
- Decision: a push is held while the commit has another version of a file than the one that a fix repaired, because the checks ran on the files and not on the commit. preci keeps the ids of the repaired files, also over later fixes, edits, a fix that was cut short and `--keep`. It forgets a file when a commit had the repaired version, when the commit has what is in the folder, or when an undo takes the repair back. Other uncommitted changes get one line and hold nothing. The hook of an agent says both only when no command comes before the push that may commit; the git hook says them always.
- Decision: without a name, `preci fix` repairs what failed when the checks last ran in this worktree. When nothing failed it does nothing. Runs between a fix and its undo were about files that are gone, so they don't count after the undo.
- Decision: a fix that changes a test, a CI file or a protected file is named, whatever it changed there but formatting. A test is compared word by word, with its texts as they are; in doubt it is named. In `guard: block` the command exits with 2.
- Decision: the command in `fix` needs an approval as a fix. One for the same command as a check doesn't count, nor the other way round, because a check runs on every push. Approvals from before are for checks. The command has to be on the org's `allow` list.
- Decision: a check without a result (memory or disk space ran out, or its tool could not start) offers no fix. A fix command keeps to the `memory` limit of its check.
- Limit: files that git ignores and files outside the repo are not saved. The copy can be large in a large repo; the last fix is the only one kept.
- Limit: when you edit a repaired file, commit it, and edit it again before the next push, preci can't tell that the commit has the repair. It holds the push until the second edit is committed.
- Limit: for a check without `paths`, work that somebody else does in the folder during the fix counts as the fix's own. An undo takes it out without asking, a second one brings it back until the next fix, and the copy in the folder that the undo names stays until five later undos. What was only staged, and differs from the file, is not in these copies.
- Limit: fixes that preci makes itself are not compared with the org's `allow` list. Tests inside a source file, such as `#[cfg(test)]`, are not test files for the guard.
- Affects: `preci_cli::fix`, `preci_guard::edited`, `preci_core::config`.

## The signoff workflow runs on `push` only

- Date: 2026-12-24
- Decision: the workflow that `preci signoff` prints has one job on `push`, skipped as a whole by a job-level `if:`, as section 7.1 says. Before, a second job on `pull_request` started a runner to look for the trailer, which GitHub bills as a full minute, and the push job was reported again as skipped, which counts as a success next to a push that failed.
- Limit: a push to a fork doesn't start it. The printed text says what to add for pull requests from forks.
- Limit: CI runs once on the main branch after a merge, because a merge commit and a squash commit have no trailer.
- Affects: `preci signoff`, `preci add signoff`, `docs/getting-started/team.md`.

## A push behind an unknown program counts as a push

- Date: 2026-12-24
- Decision: in `rtk git push` or `timeout 60 git push` the first `git` or `gh` behind the unknown program decides. Another hook can put such a program in front of the agent's command, and with a list of known programs that push went out unchecked without a word.
- Decision: behind a program that only prints or searches its words, such as `echo` and `grep`, it is no push.
- Limit: a program that only mentions a push in plain words, and isn't on that list, costs a run of the checks.
- Affects: `preci_agents::claude::command_match`, used for Claude Code, Codex, Copilot CLI and Cursor.

## P4-D1: Every run fits the machine, and all runs share one budget

- Date: 2026-12-22
- Decision: this is no part that can be added. It only prevents crashes, so every run has it. `memory` and `on_no_resources` are the optional settings.
- Decision: the budget is a folder in preci's config folder, with one file of claims for each preci process. Each process holds a lock on a file of its own. The system frees that lock however the process ends, so a killed owner needs no timeout and no process id is trusted.
- Decision: when nothing runs, the first in line starts, whatever it needs. Waiting would not make more room. That rule is also why nothing can deadlock.
- Decision: the line is first come, first served. A check that fits may pass one that doesn't fit yet, but each waiter is passed at most three times. Our own build slots showed why: with waiters that poll at random, one waited for an hour. A waiter that hasn't asked for 10 seconds, such as a suspended process, keeps no place.
- Decision: a preci inside a check of another preci (`PRECI_INSIDE` names a living owner) stays out of the shared line. Its memory is part of the outer check's.
- Decision: two runs share a result only for a clean working copy of the same commit, with the same checks, base and declared variables. A signed run never takes the result of another.
- Decision: `MAKEFLAGS` is not set. Plain `make` runs one job at a time, so `-j` would start more, and could break a makefile that depends on the order.
- Decision: injected limits are not part of the check's definition. The cache key and what is signed stay the same. The report lists them.
- Decision: the highest peak of the last 14 days is planned with, not the latest. A build that found most of its work done uses little, and the next one may start from nothing. How much of the peak grows with the workers comes from the guess for the kind of tool.
- Decision: on Windows, plans count on a page file that can still grow. Windows enlarges one that it manages by itself once nine tenths of the commit limit are in use. On a laptop with 10 GB of free memory the limit left 6 GB, so four builds that would all have fitted ran one after the other. What counts as a real shortage is still judged by the limit as it is.
- Decision: a twentieth of the memory stays free (1 to 4 GB), counted as if all checks needed their most at the same moment. Four measured builds together used 6.1 to 6.6 GB, though their single peaks add up to about 8.
- Decision: checks run with a low priority, so that the computer keeps answering while agents build. Limit: beside other heavy work they take longer. Measured beside other builds: 24 to 26 seconds, and 16 with normal priority.
- Decision: on Windows, a check that in 10 seconds got less than a quarter of a processor for each of its processes that ran at all gets normal priority, once and to its end. No more processes count than the computer has processors. A low priority is no smaller share there: while other programs want every processor, it gets nothing but a short boost every few seconds. Measured on battery, where Windows used 8 of 22 processors, beside other builds: `npm ci` got 2.25 seconds of a processor in 9 minutes, and the step took 807 seconds, not 46. An agent whose check stands still until its time limit can't push.
- Why this rule: one number for the whole check would miss eight test workers that share one processor. Processes that only wait for another one, such as a shell, don't count, or most checks would seem slow. The job object gets the priority, so what the check starts later has it, and a preci inside the check with its checks. The `setup` commands, fixes and evals start the same way as checks.
- Limit: a check that waits for the network or sleeps for 10 seconds gets normal priority as well. That does no harm while it waits, and it keeps it when it works again. A single process with many threads counts as one, so it is lifted only below a quarter of a processor.
- Decision: a preci inside a check whose job sets the priority, as a lifted one does, holds its own checks below normal with a limit on their jobs. A creation flag counts for nothing there. preci asks its own job, and then whether it can change its own priority at all, because Windows names only the innermost job and cargo makes one of its own. Without a limit around it nothing changes.
- Limit: under that limit a program in a check can't choose another priority, not a lower one either. A new check is at normal priority for the few milliseconds until the limit is set. A lift that comes while an inner check already runs takes that check to normal priority too. Linux and macOS have no such fault: nothing lifts there, and a `nice` value can't be lowered without rights.
- Decision: preci names the variables that it set for a check, and their values, in `PRECI_SET`. A preci inside the check may lower those that still have that value. It never raises one. A check gets no more workers than the lowest of them, and the second try a quarter of that.
- Limit: preci tells its own value from a person's only by the value. A person who sets, inside a check, the very value that the outer preci set counts as the outer preci.
- Decision: to find a priority limit, preci only ever asks for a higher priority than it has. At a lower one it could stand still for seconds beside busy programs: 2.5 seconds each time, measured on one processor beside two busy programs.
- Decision: macOS and Linux stay as they are. `nice` is a smaller share there, not none.
- Decision: the guess for a first `cargo` run is on the high side, so not all large builds start at once on it. The first run of small builds can take longer for that. From the second run on, the measured peak counts.
- Limit: a check keeps the number of workers it started with. The tools read it once, at the start.
- Affects: `preci_runner::{machine, budget, history, tame, governor, watch, starve}`, `preci_cli::{machine, pipeline::shared}`.

## P4-D2: A check that ran out of memory has no result

- Date: 2026-12-22
- Decision: its status stays `failed` in the report and the exit code stays 1, so nothing that reads either can take it for a pass. `resources.shortage` says that it is none. Every view shows `NOT CHECKED`.
- Decision: it needs a measurement by preci itself: free memory or disk space was low, preci stopped the check, the check reached its own `memory` limit, or preci could not write the log because the disk was full. Words in the output, exit codes such as 137 and the kernel's count of kills are none. Any test can print `MemoryError`, and a hung one ends with 137. They only add a hint to the failure.
- Decision: a check that looks as if memory had run out still runs once more, alone, with fewer workers where it had more than one. Without a measurement a pass then excuses nothing: the first failure stands, with its log and its report. From there it goes the way of every failure, so only `rerun_failed` may call it flaky. The lower number of workers, or the larger heap for Node.js, is kept for the next run.
- Decision: that lower number is also kept when the second try was too short to measure. Otherwise the check would run out of memory again each time.
- Limit: preci looks several times a second. A shortage shorter than that is missed, and so is one large allocation that fails far below the check's own limit. Both are failures with a hint then.
- Decision: a first try that shows a real failure is a failure. It doesn't run again for memory, and only `rerun_failed` may call it flaky. Otherwise a test that prints `MemoryError` would get a free second try.
- Decision: in doubt it is a failure. The words about the shortage must be near the end of the output, and no other line may tell of an error that they don't explain. A line that only follows from another, such as `could not compile`, is known by a short list.
- Decision: when the disk is too full for the log, the rest of the output is kept in memory and searched like the log. A log that can't be written for that reason is proof as well.
- Decision: the kernel's count of kills covers the whole system, so a kill counts for the computer only when preci also measured that memory was low. A failed allocation in a check with a `memory` limit never does.
- Limit: when the disk is so full that not even the report can be saved, a run in the background ends without a result, and the push is held.
- Decision: a push goes ahead only when preci itself measured that the computer was short. A limit in the repo, in a cgroup of the user, or inside Node.js doesn't count. Neither does a check that suddenly needs more than twice as much as before and over 1 GB more. Otherwise a change could make itself unchecked.
- Decision: in a container, the limit on the root of the cgroup mount counts as the computer's, also for root, who may write that file. It was set from outside, and an agent in a small container must be able to deliver. Only a limit on a folder below that root counts as the user's own, and only when this user could have set it.
- Limit: an agent that may start containers can pick a small one and gets the same. The cgroup rules are tested with temporary folders on Windows only. No real container and no Linux has run them yet.
- Limit: a user who fills the computer with another program on purpose gets an unchecked push. `git push --no-verify` does the same with less work.
- Affects: `preci_runner::trouble`, `preci_core::report`, `preci_digest::shortage`.

## P4-D3: A run hands over before the agent's tool stops waiting

- Date: 2026-12-22
- Decision: under an agent, `preci run` starts the checks in a background process and waits for it. The background process stops when the lock of the waiting command is freed without a hand-over, so a killed agent leaves nothing behind.
- Decision: the limits are those in the documentation of Claude Code (2 minutes, `BASH_DEFAULT_TIMEOUT_MS`) and in the source of Codex (10 seconds). For Copilot CLI and Cursor no fixed limit was found, so they get the same 2 minutes. `PRECI_AGENT_TIMEOUT` changes it for any agent.
- Decision: the git hook holds the push at the hand-over. A push that went ahead would be unchecked for no lack of the computer.
- Decision: the next push of the same commit, files, checks and refs takes the result of that run, whatever it is, once and for an hour. After a `preci approve` it starts a new one, since what the guard held may pass now. Without this an agent could never deliver when its checks take longer than its tool waits and end without a result.
- Decision: a run holds a lock on a file in its folder until it is done. When the lock is free and there is no result, the run was killed, and `preci wait` says so.

## P4-D4: Windows memory calls need `unsafe`

- Date: 2026-12-22
- Decision: `preci_runner::win32` calls `K32GetPerformanceInfo`, `GetDiskFreeSpaceExW`, `RegGetValueW` (for the setting of the page file) and the job object, process memory and processor time functions directly. The one thing it changes is the limits of a job that preci made. No crate in use offers the commit limit or the peak of a job. The module has only these calls, each with safe arguments.
- Affects: the rule that `preci_core::proc` holds the only `unsafe` code.

## What preci can't prove it wrote stays

- Date: 2026-12-24
- Decision: a hook line is preci's only when its command is one program, `preci`, followed by preci's own arguments. A line that does something else first is the user's. `preci add` and `preci remove` leave it and name it. For Codex both `command` and `commandWindows` have to be preci's.
- Decision: a skill file that the user wrote is replaced only after a copy to `replaced/`, also without a record. A changed file that stays after a removal keeps what was there before preci in `replaced/`, too.
- Decision: lines of the user's in the git hook stay, and `preci add git-hook` changes only the path of preci in it. This replaces "`preci add <part>` replaces it after copying it" for a git hook that still calls preci.
- Decision: a variable on preci's MCP server stays while any part needs the server. The entry goes as a whole with the last part, since a server without a command breaks the agent's config, and a copy goes to `replaced/`. Messages name the keys and never the values.
- Decision: when preci moved and its server in Claude Code has settings of the user's, preci doesn't register it again, because that would drop them. It names the file and the value to change.
- Limit: the user's own keys on one of preci's hooks, such as a timeout, go with the hook.
- Affects: `preci-agents` (`owned.rs`, `lib.rs`, `githook`, `claude/registration.rs`), `preci remove shared`, which keeps a `.preci.yml` that has a comment.

## A build host clears the locks that a killed git left

- Date: 2026-12-24
- Decision: before a job fetches, and under preci's own lock on the mirror, the host removes git's `*.lock` files there that stay the same for a second, and finishes a mirror that was only half made. A job that is cancelled ends its git at any moment, and every later job failed on what it left.
- Limit: only in the host's own mirror, never in a user's repo. The seats of other jobs are left alone.
- Affects: `crates/preci-cli/src/host/mirror.rs`.

## A workflow step runs on a laptop only if every command in it is known

- Date: 2026-12-24
- Decision: a `run:` step becomes a local check only if each of its commands is on a list of checks, or on a list of commands that do no harm. Before, every plain step did, so `preci init --yes` turned `git config --global`, `npm publish` and `terraform apply` into something that ran before each push.
- Decision: everything else is kept with `where: remote` and a reason. The lists of harmful commands only pick the reason. A command that is missing there still doesn't run, because it isn't on the list of checks either. Text that preci can't split into commands, such as a here document, doesn't run.
- Decision: scripts and tasks count as checks by their name: `make ci`, `./scripts/ci.sh`, `npm run test:unit`. Every word of the name has to be known, so `build:s3` is no check. A script's arguments have to be check words too.
- Decision: a known command is not enough. In its arguments, in option values and in the names and values of variables (also from `env:` of the step, job or workflow), a path outside the repo, a variable without a known value, or a word about publishing, releasing, deploying, pushing, uploading, installing or applying makes the step remote. A review found 59 harmful steps that a list of commands alone let through, such as `mvn compile jib:build` and `make build PUSH=1`.
- Decision: a program that starts another one (`npx`, `c8`, `coverage run`, `cargo hack`, `cargo run`) is judged by what it starts.
- Decision: a "no" from the rule of a program is final. Only a word that no rule knows can be a script of the project (`uv run lint`, `yarn lint`). Before, `uv run coverage run manage.py migrate` passed as a script named `coverage`.
- Decision: options and variables are judged by what is known to be harmless, too. An option that is not on the list, a variable that programs read as code or options (`BASH_ENV`, `NODE_OPTIONS`, `RUSTC_WRAPPER`, `GIT_*`), an address on another computer, an environment other than test or development, a watch mode or a server makes the step remote. `-D warnings`, `-Xmx2g` and `--max-old-space-size` pass.
- Decision: `.preci.yml` leaves out a workflow step only if every command in it is known to check nothing: installs, settings, git, caches, artifacts, publishing, deploying, notifications, and a list of such actions. `preci init` counts these. Everything else stays in the file with `where: remote`, also a step that preci doesn't understand, an unknown action and every reusable workflow. Signoff knows only the checks in the file, so with one missing it would mark a commit that hosted CI then skips. A first version kept only steps with a word of a check, and lost `tox -e ${{ matrix.toxenv }}`.
- Decision: after the table of the checks that run here, `preci init` prints at most about 25 lines, and "and N more" after that. `preci setup` and a repo without a `.preci.yml` count the same checks.
- Decision: a check that changes the user's files is no check. `prettier --write`, `eslint --fix`, `ruff format`, `cargo fmt` without `--check`, `rubocop -A` and `jest -u` are remote with the reason "changes your files", and `preci init` names the form that only checks, such as `prettier --check .`. Before, such options were allowed. `preci fix` is the place for them.
- Decision: in a job with `services:` or `container:`, only steps that read the source run here: formatters in their checking form, linters and type checks, by the program and not by the name of a script. The rest stays remote. On GitHub the database of such a job is empty. The same address here is the user's own, and tests often empty their tables. The steps that run here don't get the variables that name the service.
- Decision: the same holds after a step that starts a database (`docker compose up`, `docker run -d`, `systemctl start`, an action with the name of a database), and for a step that gets the address of a database on `localhost`, however it was started. This holds back some tests that would be fine. Tests that empty the user's own database are worse.
- Decision: a script in `package.json` is read, with `pre` and `post` scripts and the scripts that it runs, but only for commands that change files or publish. To ask that every command is known would hold back most projects. The same holds for the scripts that preci finds without a workflow. An `npm run ci` with such a command is no entry point, so the steps and scripts are looked at one by one.
- Decision: the values of options and variables may not name production or staging, or another computer than this one. `NODE_ENV=production` for a build and the options of a build are the exception, because they only choose how it is built. For tests `NODE_ENV=production` can choose the database.
- Decision: only `bash` and `sh` as `shell:`. preci starts a step with `cmd` on Windows, so a step in which `cmd` would see other commands than a shell does, as in `echo 'a & b'`, is remote on every system.
- Decision: writing a file is not harmless inside the repo either, because `cp .env.example .env` would replace the user's own file. Dependencies are the exception: `npm ci` and the like stay local checks, as before. `pip install` and `bundle install` don't, because they can install outside the project.
- Decision: in a job with an `environment:`, or with a name about a release and not about a check, nothing runs here. In a job with write `permissions:`, or in a workflow named after a release, only known tools and package scripts do. A workflow whose `push` names tags and no branches is no CI.
- Decision: `if:` is read for a run in which nothing failed. `always()`, `success()` and `!cancelled()` hold, `failure()` and `cancelled()` don't, and such a step is dropped. Any other condition makes it remote.
- Decision: a variable whose value is a GitHub expression is left out if the step doesn't mention it and it holds no secret and no result of another step or job. `preci init` names it. Otherwise this repo's `cargo test --workspace` would not run, because of a database address that is set on Linux only.
- Decision: `depends_on` names only checks that run here.
- Limit: a Makefile target or a script outside `package.json` is judged by its name, not by what it does. A `make test` that publishes something runs. So is a script of another package in a workspace.
- Limit: harmless steps are held back as well, for example `sh -n install/install.sh` because of the word. That costs a line in the output of `preci init`, the opposite costs a release.
- Limit: a check that needs an earlier step which doesn't run here, such as a database in a container, can fail here.
- Limit: a step that installs and tests in one, such as `pip install pytest` followed by `pytest`, doesn't run. `preci init` names the check in it and says how to add it on its own.
- Affects: `preci_discover::verdict`, `preci_discover::workflows`, `preci init`, `docs/concepts.md`. A `.preci.yml` that exists stays as it is.

## A text with several lines runs in bash and stops at the first line that fails

- Date: 2026-12-24
- Problem: `shell: true` ran `cmd /C` on Windows, which runs only the first line of a text, and `sh -c` elsewhere, which reports how the last line went. A workflow step with `npm ci` and then `npm test` was green on Windows without a test. With `sh -c`, a failure before the last line was green.
- Decision: a text with more than one line runs with `bash -e -o pipefail`, or with `sh -e` on macOS and Linux if there is no bash. GitHub sets `-e` for every step, and `pipefail` only if the step says `shell: bash` ([source](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-syntax#exit-codes-and-error-action-preference)). preci always sets it, so a step can fail here that passes there, but not the other way round.
- Decision: on Windows it is the bash of the installed git, found with `git --exec-path`. The one in `System32` is WSL, another computer with other files. Without git's bash the check doesn't start, and the message has the command that installs it.
- Decision: one line keeps the system's shell, so nothing changes for a line written for `cmd`. A line with something that `cmd` doesn't know (`$NAME`, `'...'`, `[ ]`, `export`, `./x`, `; `) runs in bash. `%NAME%`, `^&` and a program with `\` in its path keep `cmd`.
- Decision: `bash` and `sh` as a program also mean git's bash on Windows, in one line and in an argument list (`run: [bash, x.sh]`). The first `bash` in the PATH is often WSL's. A path such as `C:/x/bash.exe` stays as it is. That holds however the check names it: `BASH`, `"bash"`, `bash.exe`, `env bash`, `timeout 60 bash`. A line that stays with `cmd`, such as `call bash x.sh`, gets the folder of git's bash first in its PATH. A line that starts bash and has a `%NAME%` doesn't start, and the message says why.
- Decision: a workflow step of one line that says `shell: bash` gets `set -eo pipefail` as its first line in `.preci.yml`, and one with a `;` gets `set -e`, because GitHub ends `npm test; echo done` at the first failure. That makes it a text with several lines, so the file needs no new field.
- Decision: the text gets to bash on Windows in a variable that its programs don't see. As an argument, `\\` arrived as something else.
- Decision: on macOS, a line that is only `[[ ... ]]` or `(( ... ))` gets ` || false`. The bash of macOS is 3.2, and before 4.1 `-e` overlooks both, so the check would pass. Limit: a condition that shares its line with another command, or that follows a here-document, is still overlooked there.
- Affects: `preci_runner::shell`, the only place that starts a text, for checks, evals, verified runs and build hosts. `setup:` has argument lists only.
- Change for existing files: a check with several lines can now fail where it was green before. It was not tested then.

## A run counts only for the files it checked, and signoff marks only what hosted CI may skip

- Date: 2026-12-24
- Problem: signoff marked commits that nothing had checked: with a required check that only hosted CI runs, with a file that was never added, and with an old trailer after an amend or a rebase. `preci signoff --post` did it for a run with uncommitted edits. The Stop hook took a run from before a file was deleted, or one of another worktree. Hosted CI skips a marked commit, so nobody would have noticed.
- Decision: a run saves the tree id that its files would have in a commit: edited, staged, deleted and new ones, without those that git ignores (`Repo::files_id`). It is made with a copy of the index and a temporary object folder, so nothing in the repo changes. Edits inside a submodule add a hash, because no commit of the repo can hold them. Runs without the id, from before this change, count for nothing.
- Decision: one function decides about the trailer, the status and the git hook (`signoff::why_not`). Each required check has to have passed, come from the cache, or not be needed for the change. The reasons for a skipped check are matched by name, so a new one doesn't compile until somebody decides about it. `required: false` takes a check out, but one that fails still means no mark.
- Decision: the trailer is `Preci-Verified: <run id> <tree id>`. The condition of the workflow asks for the `tree_id` of `head_commit` as well, so GitHub itself doesn't skip a message that moved to other files. GitHub's `contains` ignores the case, and so does preci. A line that is exactly a trailer counts wherever it stands, also when a squash indented it. Other text about a trailer doesn't.
- Decision: before every push preci takes an old trailer off HEAD, under the same conditions as adding one, also where signoff is off. If it can't, it stops the push. `preci signoff --clear` is the command for that, and works with uncommitted files. The git hook can't amend, so it stops the push.
- Decision: a commit with an old trailer that is on a remote already holds nothing. GitHub can leave one there with a squash or rebase merge, and holding every new branch from it would help nobody.
- Decision: a trailer with the right tree id goes when the newest run of these files failed. When the computer lacked memory or disk space, that run says nothing, and the trailer stays.
- Decision: no amend when the push names the commit by its id, when a tag names it, or when it is signed and git would not sign it again. The status is still posted.
- Decision: no trailer when something comes before the push that can change the commit, such as `git commit --amend --no-edit && git push`.
- Decision: files that git was told not to look at (`--skip-worktree`, `--assume-unchanged`, a sparse checkout) count as they are on the disk, for the id, the changed files and the pass cache. New files in a submodule count as well, unless it ignores them. One that appears there during a run doesn't make the run invalid, because a build can leave it.
- Decision: new and edited files over 50 MB count by size and modification time, because git would copy each of them for every run. A repo without commits inside the folder counts with its files. No commit can have such an id, so there is no mark until the file is committed or the folder is gone.
- Decision: when git can't make the id, the run says so, and the Stop hook says it once and lets the agent stop. Asking for another run would never end.
- Decision: a push of all branches (`--all`, `--mirror`, `:`, a pattern) is held for an old trailer on any of them. A push that sends no branch (a delete, only tags, a dry run) leaves HEAD as it is.
- Decision: a check that was skipped because the change since the base doesn't need it counts for a mark only when a remote had the base at the start of the run (`RunReport::base_pushed`). The run still skips it: running every check would slow down each run in a repo without a remote.
- Limit: a trailer that a person writes by hand with the right tree id can't be told from a real one.
- Limit: files that git ignores are not part of the id.
- Affects: `RunReport::tree`, `preci_agents::signoff`, the push hooks, the Stop hook, `preci signoff`.

## What preci reads from git and from an agent's command doesn't depend on settings or quotes

- Date: 2026-12-24
- Problem: with `diff.noprefix`, `diff.mnemonicPrefix` or `diff.external` the test guard saw nothing, and neither did it with `-diff` in `.gitattributes`. The agent hook missed a `git push` behind a here-document or a comment with an apostrophe, and `cd ../other && git push` was checked in the wrong repo.
- Decision: `Repo::command` turns off the settings that change what git prints (`PLAIN_OUTPUT`). A diff that is read line by line also gets `--text`, `--no-ext-diff` and `--no-textconv`.
- Decision: the hook leaves out comments and here-documents, and looks into those that a shell reads. If a text can't be read to its end, every line that starts with a push counts as one.
- Decision: the hook follows `cd`, `pushd`, `popd`, `Set-Location` and `git -C` with a plain path. For a folder that can't be known it checks the current one and says that the other was not checked. Stopping would lock out an agent whose command is fine, and the git hook sees the push anyway.
- Decision: the hook looks into what a shell gets from `echo`, a here-string, `$(cat <<EOF)`, `cmd /c` and `iex`. A `cd` that may not happen or may have no effect (after `||`, in a pipe, before `&`, in an `if` or a loop) makes the folder unknown, and so does a `GIT_DIR` that is set before.
- Decision: the guard compares files with `skip-worktree` or `assume-unchanged` too, with a copy of the index that has no such marks. It costs one `git ls-files`, and two or three more calls when there are such files.
- Limit: the hook doesn't see a push in a script, a `trap`, an alias or a variable. The git hook does.
- Limit: the guard doesn't see what a `clean` filter takes out, because no commit has it.
- Limit: only the first of several pushes from different folders is checked. The hook says so.
- Affects: `preci_core::git`, `preci_guard`, `preci_agents::claude::command_match`.

## A check that runs gets its dependencies run too

- Date: 2026-12-24
- Problem: the pass cache says that a check passed with these inputs. It says nothing about the files the check left behind. After `git clean`, or after a build of other sources, a check that uses them failed for no reason, or passed with the output of another commit.
- Decision: when a check has to run, the cached checks in its `depends_on` run as well, and theirs. Checks that nothing needs stay cached.
- Decision: evals stay cached because they cost money, and so do checks of a build host, whose files are not here.
- Limit: a dependency that is skipped because none of its `paths` changed is still skipped, and what it left behind can be old. A verified run doesn't skip.
- Affects: `Ctx::run_what_is_needed` in `crates/preci-cli/src/pipeline.rs`.

## The hook that waits for a background run knows which one is its own

- Date: 2026-12-24
- Problem: all worktrees share the folder of runs, and the waiting hook took the newest run. A failure in one worktree was not told when another one had just started a run that passed.
- Decision: a run that a push starts notes the worktree and Claude Code's `tool_use_id`, which both hooks of a call get. The waiting hook takes the run with its id. Without an id it takes the newest run that a push of this worktree started.
- Affects: `preci hook claude rewake`, the files `pushed-from` and `tool-call` in the folder of a run.

## `preci ci` answers for the commit that is checked out

- Date: 2026-12-24
- Problem: right after a push GitHub needs seconds to make the new runs. `preci ci --wait` took the newest run of the branch, which was that of the commit before, and said that hosted CI passed.
- Decision: for a branch preci asks for the runs of `HEAD`. None yet means wait, and at the timeout there is no result: exit code 3.
- Decision: a commit that no branch of `origin` has and that GitHub doesn't know will never get a run. preci says that at once, with the command that shows the newest run of the branch.
- Decision: GitHub makes a check suite for each workflow run. One without a listed run keeps the answer from being a pass, and so does a run younger than 30 seconds, because the runs of one push come one after the other. If the login may not read checks, a pass says that preci could not look.
- Decision: runs that were skipped because of a signoff mark are a pass only when the run that the mark names is on this computer and signoff would mark the commit for it (`signoff::why_not`). Anyone can write a mark, so without the run it is a claim and ends with 3.
- Decision: this also holds when only some jobs were skipped. Signoff skips jobs, and GitHub calls a run with a skipped job and a passed one a success. So for a commit with a mark, preci asks for the jobs of its runs. A job that another run of the same workflow ran counts as checked.
- Decision: a mark for other files, beside skipped jobs, is no pass either. Workflows from before the condition had the tree id skip for any mark.
- Limit: a job of a matrix that was skipped has another name than when it runs, so it never counts as checked by another run. The answer is then 3, not a pass.
- Decision: a check suite that ended as failed, timed out or with a startup failure and has no listed run counts as a failure, not as something to wait for. Every other end without a pass (cancelled, stale) is no result: 3.
- Decision: `--wait` asks again after an answer that says nothing about the login or the repo, such as a 502 or a lost connection, and ends with 3 and the reason at the timeout. An agent that sees 1 goes and looks for a failure in the code. Errors that stay end it at once with 1, the code that all commands have for errors, and say that this is nothing about hosted CI.
- Decision: when GitHub's rate limit is used up, preci waits until it ends if that is within the timeout, and otherwise says at once when it ends.
- Decision: two minutes without any run end the wait with 3, unless GitHub has begun a check suite for a workflow. GitHub makes runs within seconds, and a commit that only a `paths` filter or `[skip ci]` keeps from running would cost 30 minutes. The message names `preci run` and is never a pass.
- Limit: a suite has no name of a workflow, so preci says how many runs are missing and not which.
- Limit: for a pull request number the commit is the one GitHub names. For a moment after a push that can be the one before.
- Affects: `preci ci`, `preci ci --wait`, the MCP tool `preci_ci`.

## What the key of a saved pass covers

- Date: 2026-12-24
- Problem: a commit that only took the right to run from a script kept the pass from before, and got a signoff mark with it. The key had the contents of the files and not their modes.
- Decision: the key also has the mode of each file, where a link leads, files that git was told not to look at (`skip-worktree`, sparse checkouts, `assume-unchanged`), new files in a submodule, whether a submodule is checked out, and the version of preci with the system it runs on.
- Decision: a changed submodule matches each of the `paths` that can match a file in it, and so do a link, before or after the change, and a repo in a folder that git doesn't track. git names only the one path. A `when` that asks about `files` runs its check then. preci compares what stands before the first special character of the glob, so a check can run without need, but it isn't skipped by mistake.
- Decision: submodules and `.gitattributes` count for every check, also when its `paths` don't match them. git names a submodule and not the files in it, and the attributes decide which bytes a checkout writes.
- Decision: saved passes from before this change don't count, so each check runs once more.
- Limit: files that git ignores, installed tools, refs and everything outside of the repo are not in the key.
- Affects: `preci_runner::cache::Snapshot`.

## `preci run --fresh` takes no saved pass

- Date: 2026-12-24
- Problem: a changed `.env`, another ignored file or a new version of a tool is not in the key of a saved pass. There was no way to run a check all the same.
- Decision: `--fresh` (the name that `preci verify` has) runs every selected check and saves the new passes. It doesn't join a run that is going on, because that one may have used a saved pass.
- Decision: the old pass is deleted before the check starts, for every check that runs. A failure, a crash or Ctrl-C then leaves none, and the next `preci run` can't be green from it.
- Decision: preci doesn't ask tools for their versions. That would start a program for each check in every run, and the files that pin versions are in the key already.
- Limit: `--fresh` still skips a check whose `paths` no changed file matches.
- Affects: `preci run`, the MCP tool `preci_rerun`, `PassCache::forget`.

## Files of the user are replaced in one step

- Date: 2026-12-24
- Decision: preci writes a new file next to the old one and renames it, so a full disk or a crash leaves the old text. It follows links, and keeps permissions and owner.
- Decision: it writes into the old file when a new one could not take its place: with a second hard link, another owner, or a program that holds the file open. It never writes to a read-only file.
- Decision: the exclude file of git is only added to, in bytes, because it can hold text that is not UTF-8.
- Limit: on Windows a file with a second hard link loses it, and permissions set on the file alone are replaced by those of the folder.
- Affects: `preci_core::atomic::write_users` and everything that `preci add`, `preci remove`, `preci setup`, `preci init` and `preci quarantine` write.

## The git hook starts ticked in a repo

- Date: 2026-12-24
- Decision: the guided setup ticks the git hook when it runs inside a repo, and `preci setup --agent` recommends it with the reason. The design doc had it unticked. The owner overruled that: after an install, each `git push` is checked first, whoever makes it.
- Decision: a hook of husky, lefthook or `core.hooksPath`, or one that preci did not write, is never overwritten. The setup shows the line to add. An agent gets the line under `person_must` and not as a recommended part, because the command would fail each time.
- Problem: with the hook of an agent and the one of git on, a failed check ran twice when the mode let the push go ahead (`warn`, or a check that isn't required). Only passes are saved.
- Decision: the hook of the agent then leaves the id of its run for git's hook, with the key of the files, the checks and the base. git's hook takes it once, within 10 minutes, and only when the key is the same. This amends "preci does not dedupe in code".
- Limit: a verified run of an org repo leaves no such result. Its passes are saved as always.
- Affects: `screen_defaults`, `agent_setup`, `leave_for_gits_hook` in `crates/preci-cli/src/pipeline/shared.rs`.

## Old lint, formatting and type errors warn, and don't hold a push

- Date: 2026-12-24
- Decision, by the owner: lint that was already broken doesn't stop a push, it warns. The check stays failed, `preci run` exits 1, no pass is saved and the commit gets no mark.
- Scope: only static checks, and only a check that is one known tool. The table is `TOOLS` in `pipeline/known_tool.rs`: eslint, prettier, tsc, ruff check, ruff format. Tests, builds, evals and scripts with several commands hold the push as before, and `BASE-FAILING` is only information there.
- Reason: a test or a build that fails says little about what it didn't get to, and a line that looks like an error is not all errors. An earlier version of this decision covered them, and its review found several ways to push something new behind something old.
- Not in the table: golangci-lint (it stops at 50 findings of a linter and 3 of the same text), mypy (its packages can come from any Python), clippy and other compilers (they stop at the first broken crate).
- Proof: the check runs on the base commit, in a clean worktree. Each finding (file, rule, whole message) has to be there on the same line, and the exit code has to be the same. A diff from the base to the files as they are says where a line was. A finding on a line that the push added or changed is new, whatever the count says. One without a line proves nothing if the push touches its file.
- Formatters: they name only files. A file that was already unformatted keeps warning when the push edits it, because the owner doesn't want old formatting to block. So worse formatting in such a file goes out with a warning.
- The base commit has to be on a remote. Without `origin/main` the base can be a local commit that goes out with this push.
- Reports: each run of a check, also a second try and the one on the base, writes a report of its own in `.preci/out/<id>/`, and it is read when the run ends. For a `report.path` from `.preci.yml` that two checks share while both can run, preci reads the logs and can't tell what is old.
- Time: in a push, the base is asked while other checks still run. The answer counts only if no file changed by the end.
- "Can't tell" holds the push and names the reason: an unknown flag or output line, `--max-warnings`, a tool that stopped early, a rule or type error that can depend on a file that is not in the commit, a changed manifest, lockfile or settings file, an installed package that is a folder of the repo, a flag that writes into `node_modules`, a check that needs files of another one, a build host, five minutes without a result.
- tsc: `--showConfig` and `--listFilesOnly` run first. With `declaration` tsc hides declaration errors behind type errors, and it can read files that git ignores.
- Saved answers: only a proven failure, for one hour, with the versions of preci and of the tool, the command, the base commit and the state of the installed packages in the key.
- Later steps: a failed static check doesn't stop the checks that need it, because in a workflow "needs" is often only the order. This also holds for a `depends_on` that somebody wrote. A push never goes ahead because of an old failure while a check was skipped for a failed one.
- Central rules: a check that an org policy or a central repo defines and requires holds the push as before.
- Affects: `RunReport::lets_push_through`, `OnBase` in `report.rs`, `pipeline/known_tool.rs`, `pipeline/on_base.rs`, `RunOptions::blocks_nothing`, `tests/old_failures.rs`, `tests/known_tools/`.

## The checks of a push are the ones on the default branch now

- Date: 2026-12-24
- Problem: The checks came from the merge-base with the locally known default branch, and nothing
  fetched it. Two people could run different checks, and a merged check reached a branch only after a
  merge or rebase.
- Decision: Before it runs checks (a push, `preci run`, `preci fix`, the agent's run tool), preci asks the
  remote for its default branch, where the push goes.
  At most every five minutes (one minute after a failure), for at most ten seconds, without a
  password. The answer is in `<state>/main/state.json`. No ref is written, so nothing of the person
  moves. A failure holds nothing: the known checks run and the result says how old they are.
- Decision: Two bases. `.preci.yml`, and the workflows if there is none, are read at the newest commit,
  so that everybody runs the same. The changed files, the test guard and "already fails on base" stay
  with the merge-base, because they are about what this branch did: what others merged since is
  neither its change nor in its files.
- Decision: A `.preci.yml` on the default branch with a mistake doesn't stop everyone. The one from the
  merge-base is used, with a line that says so, also if that means none. A file that isn't on this
  computer (a pruned commit, a partial clone) is something else than no file: the one from the merge-base
  is used if there is one, else the push waits. It must not choose its own checks for that reason.
- Decision: A command runs without a question only if the person's checkout has it (the working copy or the
  merge-base) or a person approved it. What only the fetched commit has waits, from `.preci.yml` and from a
  workflow, at the first use too. Before, the first `.preci.yml` seen was the baseline wherever it came from,
  so a fetch could have brought a command that ran unseen.
- Decision: A new command of a check that the checkout has an approved version of runs the approved one
  meanwhile, and a line says that the new one waits. Only a push with nothing that may run is held.
- Decision: A `shared` or `org.server` address that only the fetched commit names is not contacted until the
  checkout names it, this computer has used it, or a person approved it. The address from before counts
  meanwhile, and the run is marked `modified`.
- Decision: `.preci.yml` counts as `modified` only if the branch changed it, not because the default branch
  has a newer one.
- Decision: An answer belongs to one address and one default branch. The state has a hash of the address,
  without user and password, and never the address. In a fork the parent is asked, as in `preci propose`.
- Decision: A fetch writes to a folder of its own, and its packs go to the repo when they are complete. So one
  that is stopped leaves no `tmp_*` files. After ten seconds a detached preci takes over, for five minutes.
- Decision: Nothing that reads the fetched commit goes over the network. In a partial clone the look fetches
  the few files that say which checks there are, within its limits.
- Decision: Checks that only the workflows have are found by comparing them with how they were at the
  last change of `.preci.yml` on the default branch. Whoever changed it saw those, so a check that is
  missing since then was left out on purpose. That needs no list of decisions, and everybody gets the
  same answer. It is computed once per commit and said once per set of checks.
  `preci propose --update` adds them in a pull request. Of a check that changed it edits only the fields that
  the workflow sets. "Said" means that a result with the line was shown.
- Decision: `main_branch::has_main` says whether a commit contains the newest default branch: yes, no
  with the command that gets there, or unknown with the reason. It asks the remote each time and gives the
  commit that it compared with. After a failed look it is never yes.
- Limit: A command that is new on the default branch waits for `preci approve policy` at the next push,
  not only after a pull. In an org the signed run asks the remote itself, and these lines are left out
  there. Conflicts are named with git 2.38 or later.
- Limit: Any change of `.preci.yml` on the default branch, also of its line endings, counts as having
  seen the workflows of that time. A check that was named and not added by then isn't named again.
- Affects: `main_branch.rs`, `drift.rs`, `resolve.rs`, `ci_change.rs`, `pipeline.rs`, `propose.rs`.

## A required central check that did not run holds the push

- Date: 2026-12-24
- Decision: a check that an org policy or a central repo defines and requires holds the push when it was skipped because a check it needs failed, whatever that failure was, and when it wasn't finished by the time the push stopped waiting.
- Reason: central rules say what every push needs. "Not run" is no result, and a push that goes ahead without it would turn the rule off.
- Not changed: a central check with `required: false` holds nothing, and one that is limited to other files or another system is not needed for this push, so it holds nothing. When memory or disk space ran out, `on_no_resources` still decides, because an org can set that itself.
- Replaced on 2026-12-25 for what goes ahead: see "While newer checks wait, the last approved set runs as a whole". A central check with `required: false` waits and holds like any other, and A central check that is limited to other files or another system is not needed for this push, so it holds nothing.
- The digest says `The push goes ahead.` or `The push is held`, with the names, so that nobody has to work it out.
- Affects: `CheckResult::central`, `RunReport::missing_central` and `lets_push_through` in `report.rs`, `push_line` in `preci-digest/src/old.rs`.

## The path filter of a workflow becomes `when`, not `paths`

- Date: 2026-12-24
- Decision: `on.push.paths` decides only whether the checks of the workflow run here.
- Reason: `paths` also says which files a saved pass depends on. A filter says nothing about what a test reads, so a change of another file would have found an old pass.
- Sharing: a condition that asks only about the changed files no longer keeps two pushes of one commit from sharing a run. One with `branch` or `repo` still does.
- Affects: `path_filter.rs` in `preci-discover`, `key_of` in `pipeline/shared.rs`, `tests/workflow_filter.rs`.

## At the time limit, what is known to fail holds the push

- Date: 2026-12-24
- Decision: after 25 minutes a push goes ahead with what is not finished, but not when a check has already failed for a reason that isn't old, or when central rules require one that isn't finished. A failure counts too when only another run of the same commit knows it, or when there was no time for a report.
- How: a run writes each finished check to `finished.txt` in its folder. Whoever stops waiting reads it.
- Affects: `pipeline/progress.rs`, `pipeline/shared.rs`, `no_report` in `cmd/hook.rs`, `tests/hook.rs`.

## Shared settings call `preci` by its bare name on Windows too

- Date: 2026-12-24
- Question: can a `preci.exe` that somebody commits to the repo folder be started by the hooks or the MCP server of the shared settings?
- Tried on Windows with Claude Code 2.1.358 and 2.1.139, with a planted `preci.exe` in the repo folder. With another one on the `PATH`, that one started for hooks with `args`, and in 2.1.358 also for bash hooks, PowerShell hooks and the MCP server. Without another one, nothing started: hooks with `args` said `Executable not found in $PATH`, and 2.1.358 refused the MCP server.
- The docs say the same of hooks with `args`: Claude Code "resolves `command` as an executable on `PATH` and spawns it directly".
- Decision: the bare name stays. `preci doctor` names a `preci` program in the repo folder, because cmd starts that one when somebody types `preci` there.
- Limit: other versions were not tried.
- Affects: `check_other_preci` in `cmd/doctor.rs`.

## `preci -- <command>` and the part `memory`

- Date: 2026-12-24
- Problem: builds and tests that an agent starts by itself were outside of the shared budget, and could still run the computer out of memory.
- Decision: `preci -- <command>` puts one command under the protection of a check. Its streams are preci's own, so preci doesn't read the output. Only what preci measured makes a shortage, never the words of the command.
- Decision: a shortage ends with exit code 3 and is no pass. Only a command that preci would run unasked itself, or a plain build that writes only its output, runs a second time. A deploy must never start twice, so whatever nobody has read gets no second try.
- Decision: it stops the command when a shell or agent above it has ended. A killed agent leaves its shells behind, so looking at the parent alone isn't enough.
- Decision: the part `memory` is a hook of its own and off by default, because it changes what the agent runs.
- Decision: the hook never returns a permission decision. Claude Code checks its rules for the changed command only (tried with 2.1.358: a deny rule for the old command no longer worked). So the hook changes a command only after it has read all settings files and found no rule that could be about it. In doubt it does nothing.
- Decision: no hook for Codex. It takes a changed command only together with `allow`, which would skip the person's approval.
- Limit: rules that a person allowed for one session, aliases and functions of the shell, and changes by other hooks are not visible to the hook.
- Limit: on macOS and Linux a command runs in its own session, without `/dev/tty` and Ctrl Z.
- Affects: `preci_runner::command`, `preci_discover::typed`, `preci_core::starter`, `preci hook claude memory`.

## A typed command never passes by its second try alone

- Date: 2026-12-24
- Problem: after a stop for memory, the second try got an empty input, because the first one had read the pipe. `echo "bad code" | preci -- node test.js` passed. The output of both tries also ended up in one report.
- Decision: a second try only when stdin is a terminal, the null device or closed, and when stdout and stderr are each one of these or a file that has not changed since the start. A pipe counts as written, because nobody can tell. Otherwise exit code 3, and the next run gets a quarter of the workers.
- Decision: after a normal end preci releases what the command left behind. Only a stop for memory or a lost starter kills the whole tree.
- Decision: two commands in one pipeline don't wait for each other. preci knows them by a shell above both, a pipe on stdout of one and on stdin of the other. Commands that only share the pipes of their shell do wait. Both together may take too much, and then the watching stops one.
- Decision: nothing waits for a command that is known as a server or a watcher. Its memory still counts. For a command that nobody knows, the waiting line says what to do if it is a server.
- Decision: a command whose starter has ended says so and ends with 3. `nohup`, or SIGHUP ignored, turns that watching off. If the agent itself ignores SIGHUP, the command only got it from there, and the watching stays on.
- Limit: agents often connect stdout to a pipe or a file, so a second try is rare there.
- Affects: `preci_runner::command`, `streams`, `budget::Typed`, `Tree::release`, `preci_core::starter`, `preci hook claude memory`.

## `preci run` takes no command, and preci is no way around a rule

- Date: 2026-12-24
- Problem: `preci run -- <command>` made every permission rule for `preci run` a rule for every command. Who had allowed `Bash(preci run *)` for the checks would have allowed `preci run -- rm -rf ~`.
- Decision: `preci -- <command>` is the only form. `preci run` with a command says so and ends with 1.
- Tried with Claude Code 2.1.358, what it offers for "don't ask again": `preci run *` for `preci run --agent`, which now is only about checks, and exactly the one command for `preci -- npm test` and for the form with preci's whole path.
- Problem: a deny or ask rule for `npm test` is not about `preci -- npm test` for Claude Code.
- Decision: preci itself keeps to the rules. See "`preci -- <command>` keeps to Claude Code's rules by itself".
- Affects: `preci_cli::cmd::Cli::typed`, the skill, the MCP instructions.

## `preci hosted off` turns workflows off on GitHub

- Date: 2026-12-24
- Decision: a person can have the checks run only on the computers of the team. `preci hosted off` turns the workflows that only check off with `gh workflow disable`, and `preci hosted on` takes back exactly that. An agent can do neither, and no option answers the question.
- Decision: a workflow only checks when preci understands all of it, in the file here and in the one on the default branch: the events, each step, also those after a failure, and the scripts in `package.json` that they run. To install something is no reason to keep it. Everything else stays on, with the reason.
- Decision: a workflow whose job is a required check stays on, also when only another protected branch or a rule wants it, or when a rule names the workflow itself. GitHub's docs say that a required check of a workflow that doesn't run stays pending and blocks the merge. They say it for path filters, not for a workflow that is turned off, but there the check can't be reported either. When GitHub doesn't say what is required, nothing is turned off.
- Decision: the list of what is off is saved in the state folder of the repo before the first change, and after it only what GitHub shows as off stays in it.
- Decision: before the question, each step that no check on this computer does is named. If the checks of the repo can't be read, nothing is turned off.
- Limit: another clone doesn't know what this one turned off. There `preci hosted` shows it as off with the `gh` command that turns it on.
- Affects: `crates/preci-cli/src/cmd/hosted.rs`, `crates/preci-discover/src/workflows/hosted.rs`.

## This laptop is the default place for CI

- Date: 2026-12-25
- Decision: `preci setup` asks where CI runs, and the first and preselected answer is "On this laptop. GitHub runs only what didn't pass here". Then "On this laptop, then everything again on GitHub", then "Only on this laptop". Enter leads to the plan with the exact change. Nothing on GitHub or in the files changes without a yes to that.
- Decision: the plan ends with three numbers: jobs that GitHub can skip, jobs that keep running and why, and what somebody without preci gets. `preci status` names the choice in one line, worked out from what is there and not from a saved answer.
- Limit: pull requests run in full unless a person decides otherwise or the default branch only takes branches that are up to date. So with the first answer alone, a push to a branch with an open pull request saves nothing. The plan says so.
- Affects: `crates/preci-cli/src/cmd/hosted.rs`, `crates/preci-cli/src/cmd/status.rs`.

## GitHub skips jobs that passed here, per job and without changing the commit

- Date: 2026-12-24
- Decision: before a push preci sets the repo variable `PRECI_PASSED_<commit>` to the jobs whose checks passed, and an `if:` in each job looks it up. This replaces the `Preci-Verified:` trailer, which amended commits, skipped a whole workflow, and did not work for a push without an agent. The trailer, its snippet and `preci signoff --clear` are gone. The commit status `preci` stays as information.
- Decision: one variable per commit, looked up by its name. GitHub prints the condition with its values into the log, and `toJSON(vars)` would print every variable of the repo.
- Decision: a job is covered per step. A step counts only when a check here has the same command, folder, shell and variables under `env:`, or names the step in `replaces`. A command that no check does keeps the job running, unless it is on a short list that only `hosted` uses (`skip/prepares.rs`): installs from a registry or a lock file, `mkdir -p` and `echo`, each with its known arguments. The list of commands that discovery leaves out as glue is not used here, because `ls dist/index.js` and `sha256sum -c` on it can fail. The versions of the tools are not compared, only shown next to those on this computer. `replaces: ["ci.yml/test"]` without a step is only for the savings that `preci stats` shows. Matrix jobs, services, containers and unknown actions are not covered.
- Decision: a job is a candidate only when every key and value in it, and at the top of its file, is on one list (`skip/known.rs`): keys of the workflow, the job and the step, events and their filters, permissions, actions and their inputs. Anything else runs on GitHub, with one line that names the key. Before, the code looked for what prevents a skip and let the rest pass, so a value with `${{ }}` in `env:` and a checkout of another repo went through.
- Decision: a value with `${{ }}` keeps the job running, except where it changes nothing about the checks: the name of a step or run, concurrency, outputs, and where a cache or an artifact lies. Almost every cache key has an expression, so without this exception no job with a cache could be skipped. `${{ env.NAME }}` in an input counts when the file gives `NAME` a plain value.
- Decision: a job on another system or processor needs the yes of a person, and that goes into `.preci.yml`. The yes ends with a short hash of the whole step (text, folder, variables, shell, action and its inputs), of `runs-on`, and of all that prepares the job: the actions that set up tools, by name and input, the commands from the short list, and the content of each version file, named or read by default (a table per action in `skip/known.rs`). Of `package.json` only the parts about versions count. The version of such an action (`@v4`) is not in it. When one of these changes, a new yes is needed. `timeout-minutes`, names and the like are not in the hash.
- Limit: a job on the same system as this computer needs no yes, so a new version of a tool in it is shown and not asked about.
- Decision: at the push every workflow file is judged as it is on the commit, not as `preci hosted` would make it. A job is marked only when each condition that asks for its mark is exactly the generated one for that file and job, apart from the person's own condition that the generated one keeps in it, and when each job after it is marked, too, or has a condition that lets it run. A job that was copied, renamed or added later could else be skipped by the mark of another one.
- Decision: the shell of a step is compared. A check that goes on after a failure doesn't stand in for a step that stops.
- Decision: installs count as proved by the default branch. If the push changes a manifest or a lock file that they read, the job isn't marked. Requirements files are followed through `-r` and `-c`. A job with one that can't be followed (missing, a URL, a variable, a folder of the repo, after `cd`) always runs. An install of Node.js packages that starts a script of the repo itself, or of a package in its workspace, isn't proved by the default branch, so that job runs, too. The same holds when a `package.json` or the settings of pnpm or yarn name a package with anything but a range of versions, a tag or `npm:<name>@<range>`: there are too many ways to write a folder. That keeps each job on GitHub that installs a `package.json` with `workspace:` or `catalog:`.
- Decision: the person's own part of a condition may not have a mark in it. If it has, no job of that file that the mark is about is skipped, and preci names the line. A merge that was resolved badly can leave the condition of one job in the one of another.
- Decision: a job that another one waits for, and that writes a cache or an artifact, keeps running. The paths aren't compared.
- Decision: no mark for a commit with a submodule or with a `filter=` in a `.gitattributes`. A plain checkout on GitHub has other files than the one here.
- Decision: the names of GitHub's own runners are a list. A larger runner has the name that its owner gave it, so `windows-my-pool` says nothing about its system.
- Decision: while pull requests run in full, a push to a branch with an open pull request gets no mark for a workflow that also starts for pull requests. Both runs belong to the same workflow and commit. A pull request to another branch than the default one always runs in full, also with `hosted_pull_requests: skip` or the rule about branches that are up to date. So preci asks GitHub for all open pull requests of the branch at each such push. No answer, or 100 and more of them, means that everything runs.
- Limit: a pull request that is opened after that question and before the run of the push has read the mark still gets both runs.
- Limit: packages that were installed here before a pull changed the lock file are older than the ones GitHub installs. preci doesn't notice that.
- Decision: a check that stands in for a hosted job runs with `CI=true`, and that is part of its cache key.
- Decision: `--undo` removes a line only when it is what preci would write, with nothing behind it, and when nobody added a key to a block that preci made. Otherwise it changes nothing and names the lines.
- Decision: a mark is about one look. Before each new look, and before every push of a commit that didn't pass, the hook deletes the variable of the commit. When that fails after a pass, or a write got no answer in time, it says so with the `gh variable delete` command, and the next push of the commit deletes it again. Without a pass the push is held (see "A push goes ahead only for a reason that is known"). A push with `--no-verify` doesn't ask preci, so an earlier mark counts there. The commit did pass.
- Limit: a write that arrives at GitHub after the time was up can make it skip jobs of that push. They are jobs whose checks passed here, but the look at the default branch was over by then.
- Decision: no mark when two workflow files differ only in the case of their names, because GitHub compares without regard to it.
- Decision: a workflow counts as a follower when its `workflow_run` names the workflow, or the path of its file. GitHub uses the path for a workflow without `name:` ([workflow syntax](https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-syntax#name)). The followers on the default branch count as well, because GitHub starts them only from there.
- Problem: GitHub tests a pull request as a merge with the default branch. A pull request that is opened after that branch moved is a merge that nobody checked. The condition can't see this. `github.event.pull_request.base.sha` can be older than the base of `refs/pull/N/merge`: GitHub's docs say that it doesn't update the base commit when the branch moves, and there are reports of a merge commit with a newer base. `github.sha` is the merge itself, which nobody knows before.
- Decision: so an entry is for one kind of event, `push:refs/heads/<branch>:<file>/<job>;` or `pull_request:<branch>:<file>/<job>;`, and the second one is written in two cases only. (1) A fresh answer of GitHub says that the default branch takes only branches that are up to date. That saves the run for the push and for the pull request, and the gap can't reach the default branch, because the branch needs a new commit before the merge. (2) `hosted_pull_requests: skip` is in `.preci.yml` on the default branch. `preci hosted` asks for that, and the preselected answer is no. That saves the same, and the gap stays open: a pull request that is opened after the default branch moved is shown as passed without a test of that merge, and can be merged like that. (3) In all other cases pull requests run. That saves the run for the push, and nothing for a workflow that starts only for pull requests and on the default branch.
- Decision: before `gh pr create` the hook of an agent takes the entries for pull requests back when the default branch moved or GitHub doesn't say. It looks at `HEAD` and at what GitHub has of the branch. When an entry can't be taken back, the hook holds the command once with the reason and the command that does it by hand. The second time it lets the command through, so a problem with GitHub never stops the work for good. Nothing does that for a pull request from a browser.
- Limit: `gh pr create --head <other branch>` is looked at as if it were about the current branch.
- Decision: the filter that starts one run per commit is added only when GitHub may skip pull requests. Otherwise it would remove the only run that can be skipped.
- Decision: the concurrency group starts with the name of the file. `github.workflow` is the `name:`, and two files with the same one would cancel each other.
- Decision: on the default branch each run has a concurrency group of its own. GitHub keeps at most one waiting run per group and cancels it when a newer one comes, also without `cancel-in-progress`.
- Decision: no mark for a commit that a remote has. A run there may have failed, and GitHub reports a skipped job as passed.
- Decision: no mark when `.preci.yml` or the workflow differs from the default branch, because a push could else choose what checks it.
- Limit: a check here sees files that git ignores, and GitHub doesn't. `preci verify` checks a clean copy.
- Decision: a job after a skipped one gets `!failure() && !cancelled()`, because GitHub skips it otherwise. If such a job deploys or has its own `if:`, the one before it keeps running.
- Decision: marks go after 3 days, and beyond 300 the oldest. GitHub keeps 500 variables for a repo. A run gets at most 256 KB of variables of the repo and its organization, and above that the last ones in the order of their names are missing without a word ([limits](https://docs.github.com/en/actions/reference/workflows-and-actions/variables)). So all marks together stay under 64 KB, and under what is left up to 192 KB beside the repo's own variables. One mark has at most 16 KB. The cleaning runs in the background.
- Decision: a check that passed only on a second try for lack of memory isn't kept as a pass for the next run.
- Limit: a job that was run again by hand and failed is skipped when a later event starts the workflow for the same commit.
- Affects: `crates/preci-discover/src/workflows/skip.rs`, `crates/preci-cli/src/hosted_mark.rs`, `crates/preci-cli/src/cmd/hosted/plan.rs`.

## Any coding agent: git hook, one skill, and few adapters

- Date: 2026-12-24
- Problem: preci worked well with Claude Code and Codex. Another agent wasn't recognised, so its own command limit could cut off the checks, and nothing told it to run them before a push.
- Decision: the git hook is the layer that enforces, for every agent. An agent gets an adapter only when that adds something: `gh pr create`, or a word at the end of a turn.
- Decision: one table (`preci_core::agent`) says by which variables an agent is known and how long it lets a command run. `AI_AGENT` and `AGENT` stand for agents that preci doesn't know. `AGENT` doesn't count for the output and the time limit where `CI` is set, because build systems use that name too. What only a person may do, such as approving, is refused with any of the variables, whatever `CI` says.
- Decision: a process without a terminal and without such a variable gets no hand-over. It may be a script, and exit code 3 would look like a failure there. `PRECI_AGENT_TIMEOUT` is the way to say it.
- Decision: the part `skill` writes the text of Claude Code's skill to `~/.agents/skills`, which many agents read. Both files come from one constant. preci never replaces a file there that it didn't write, and it prints a snippet for `AGENTS.md` instead of editing that file.
- Decision: agents with hooks like Claude Code's are rows of one table (`preci_agents::claude_like`): Grok Build in the terminal, Factory Droid, Devin and Qwen Code. They are beta and never picked by themselves.
- Decision: some of these agents also load Claude Code's hooks. preci's Claude hook steps aside only when the agent's own hook for the same event is there and its program exists. In doubt it checks: twice is better than never.
- Decision: a hook that doesn't say which shell it is (Codex, Copilot CLI and others on Windows) has its command read as PowerShell and as bash. What only bash takes for a push counts if it is a plain command there, because text for PowerShell can look like one. If the two lead to different folders, the syntax decides, or preci says that the folder isn't certain.
- Decision: Kiro is left out. Its hook format is a different one, and its documentation doesn't say how a hook at the end of a turn avoids a loop.
- Decision: no A2A and no ACP. A2A lets agents give each other tasks, and ACP connects an editor with an agent. In both, preci would have to be an agent or sit between the two, and neither one sees a `git push` that the agent runs in its shell. The command line, the git hook and the MCP server reach the same agents without that.
- Limit: only Codex was tried for real, on Windows with version 0.180.0 and a local stand-in for the model. The others were tested with the payloads that their documentation describes.
- Affects: `preci add skill|grok|droid|devin|qwen`, `preci setup --agent`, `docs/agents/any-agent.md`.

## Checks come from the workflows first, and from the project's own scripts for what is missing

- Date: 2026-12-24
- Problem: in 13 of 26 popular repos `preci init` found no check that runs on the laptop, and in 16 no test. The first source that gave anything won, also when all that it gave was hosted. Somebody who installed preci there pushed unchecked, and preci didn't say so.
- Decision: a workflow that gives no lint, no type check or no unit test that runs here leaves a gap, and the scripts of the repo fill it, then the usual command of its language. This replaces "the first source that has checks wins". `.preci.yml` is still never mixed with anything.
- Decision: reusable workflows and composite actions of the same repo are read as part of the job that calls them, up to four levels deep.
- Decision: a value counts as real or not by its name and by itself. A phrase that denies production (`not-for-production`) is dropped before the words are judged. A known form of a key, or a random value in a variable for a secret, is held back whatever else it says.
- Decision: end-to-end tests are never run unasked. They need a browser or the running app, and are slow. This changes what an explicit `npx playwright test` in a workflow gave before. The same holds for tests that hosted CI gives a database.
- Decision: conditions that hold for an ordinary push don't hold a step back. Of a matrix, the leg for Linux and the stable version is taken. A step becomes several checks only for values that are names, such as packages, at most 8, and never when one of them names a release.
- Decision: steps that only print, and installs that no check needs, are no checks. The same command in two jobs runs once.
- Decision: more than five hosted steps are one entry for each workflow, or one for all of them with more than five workflows. The entries stay `required` with `where: remote`, because signoff must know that hosted CI checks more than this computer.
- Decision: what looks like a check and isn't run is offered, with the text that preci could read. `--pick` takes a name, and `preci setup --agent` lists the offers, so that an agent can propose checks and the person decides.
- Decision: a push for which nothing ran says so, for a person and for an agent. The push goes ahead.
- Decision (2026-12-26): a file or a folder of the repo that can't be read ends the search with an error, also deep in a script or a lock file. It never turns a check that runs here into one that is only offered. Without a `.preci.yml` the push then goes ahead, says that nothing was checked and names the file. What git ignores, or knows nothing of, doesn't count: the data folder of a database is often closed to everybody else. The same file is a reason to leave a job to hosted CI, and to not start a test again after it ran out of memory.
- Decision: a step that only looks at files (`test -f dist/app.js`) and comes after a hosted step in its job stays hosted, and so do a part of split tests (`TEST_SHARD`), merged reports and `cargo test -- --ignored`. Here they would fail before each push, or pass and say nothing.
- Decision: a secret that a whole workflow gets holds only the steps back that name it, and the check runs without it. A secret of a job or a step holds back what gets it, except linters.
- Decision: a linter that would change files is run in the form that only looks, such as `npx eslint .` for `eslint . --fix`, when nothing else gives the lint.
- Decision (2026-12-25, after two reviews): only what matches one small grammar completely runs unasked. It is a direct call of a known check tool with options from that tool's own list, a script of one `package.json` whose text is such calls joined with `&&`, or a plain install when no package acts on an install. The grammar stands in one place, `known.rs`, and every check goes through it at the end, wherever it was found.
- Reason: before, readers for Makefiles, justfiles, Taskfiles, turbo, lefthook, pre-commit and others each judged their own format, and each skipped what it didn't understand. `$(shell ...)`, a filter with `...` or an `entry:` could then hide a deploy. Those formats are now always asked about, and their readers only collect the text to show.
- Decision (2026-12-25): what visibly does harm is neither run nor offered, and `--pick` refuses it, also for an agent. preci looks for it at every word of the text. This is a help for the person and can miss something. The protection is the grammar.
- Decision (2026-12-25): a test that loses a secret or a setting is an offer, and the same test from the scripts of the repo is held back too. This replaces "a secret that a whole workflow gets holds only the steps back that name it" for everything but linters, type checks and tokens of caches. A value with unusual characters is passed on exactly.
- Decision (2026-12-25): of a matrix, a hosted entry stays whenever another leg runs another command, so that signoff asks for it.
- Decision (2026-12-25): a driver for a database server among the dependencies, or a compose file, Prisma schema or `.env.example` that names one, turns every test into an offer. There are no exceptions. Tests that empty the database of the person who works here would be the worst thing that preci could do unasked. Linters and type checks still run.
- Decision (2026-12-26, after four reviews): preci never says that it has shown all that an offer starts, and nothing but the grammar is ticked or saved by itself. Before, an offer counted as shown whole when preci could follow each command in it. Three reviews in a row found new ways to hide a script from that: a variable in front, a second package with the same text, a rule of a Makefile. No reader of other formats is ever complete, so the claim is gone and so is the code that worked it out. The question with ticks in `preci init` went with it.
- Decision (2026-12-26): so that ordinary repos lose little by that, the grammar also has ordinary variables in front of a call, `cross-env`, `c8` and `nyc` from the lock file, `go build -v ./...`, and a report without a folder, such as `coverage.out`. That file must not be tracked by git, and it is either new or the report of an earlier run.
- Decision (2026-12-25): cloud databases and the packages in the lock file count as drivers, too. A lock file is read by its own form, so that a package that another one could use, but that isn't installed, doesn't count.
- Decision (2026-12-25): a pick needs the number of the text, also from a person. A pick is for the text that was shown. If it is another one at that moment, preci shows it again. It keeps no hash after that, because the tests of a branch are code of that branch anyway.
- Consequence: fewer repos get a test that runs unasked, and more get one after a single yes.
- Limit: a script in another language than shell is offered with its text, and preci doesn't understand what it does.
- Limit: preci doesn't follow a command into the program that it starts. A unit test that opens a database with nothing in the repo that says so still runs.
- Affects: `preci_discover`, `preci init`, `preci setup --agent`, `preci doctor`, the hooks, `docs/concepts.md`. A `.preci.yml` that exists stays as it is.

## A command that waits for approval stops every check

- Date: 2026-12-25
- Decision: as long as a command that is new on the default branch waits for a person, no check runs and the push is held.
- Tried and dropped: to run the approved checks and let the push go while a new check waited. preci had to prove that the check was new and not a changed one. Names and commands can't prove that, and three reviews each found more ways to get a changed, broken check out as new.
- Affects: nothing. `trust.rs` is as before.

## `preci -- <command>` keeps to Claude Code's rules by itself

- Date: 2026-12-25
- Problem: Claude Code compares its rules with the text that was typed, so a deny rule for `npm test` says nothing about `preci -- npm test`. Three times the hooks tried to read that text and to find the command in it. Each time a review found spellings that got past, and everyday commands that led to a question. No reader of Bash, PowerShell and cmd text is ever complete.
- Decision: the rules are applied where the command is certain, in `preci -- <command>`, which gets the real words from the system. When a rule could be about them, preci starts nothing, ends with 2 and names the command without preci. Claude Code then judges that one. A false alarm costs only the protection of the memory. The hooks no longer say anything about `preci --`.
- Decision, the measure: `preci -- X` starts only what Claude Code would have let start for `X`, and refuses nothing that Claude Code lets start, except when preci can't tell. One exception: a rule without `*` also counts for the same command with more words behind it. To a person that is still the denied command.
- Decision: a shell, or a program that starts another one, is only looked through when each command inside is as plain as `npm test`. `bash -c "a && b"` is two of them. Everything else is a doubt, and with any deny or ask rule about commands a doubt starts nothing. Behind any other program a word is only a word: `cargo test curl` has nothing to do with `Bash(curl *)`.
- Decision: code for an interpreter is only stopped when it names a program of a rule as a word. Claude Code lets `python -c` start under `Bash(rm *)`.
- Decision: what a shell replaces stands for anything in a rule: `$X`, `$(x)`, backticks, `{a,b}`, `[ab]`, `?`, and what follows a backslash. `~`, `$HOME` and, on Windows, a path with `/` in front (Git Bash rewrites those) stand for any path from the root or from a home, so that `Bash(rm -rf ~/*)` doesn't stop `rm -rf build`. When such a rule stops a command, preci doesn't name the line without preci: Claude Code would not know the rule in what the shell made of it (tried).
- Decision: in a rule for PowerShell the built-in short names count as the command they stand for, in both directions.
- Decision: the rules always count, whoever starts preci. A first version asked whether Claude Code was above it. A command in the background whose shell had ended had nobody above it, and so no rules. A person now gets the same answer as Claude, which costs only the memory limit. No option turns it off.
- Decision: preci always reads the settings of the organization, of the user (the home folder from the system as well as from the environment) and of the folder it starts in, with all above. The process of Claude Code, when it is found, only adds places: its folder, its config folder and the rules on its command line. No typed command can change these. Tried with 2.1.358: the environment of a command has no folder of the project, and the folder of the process stays the same after a `cd`. Without any sign of Claude Code on the computer nothing is looked for.
- Decision: on Windows the way up can have a gap, because a program of Git Bash that starts another one in its own place leaves a parent that has ended. The `ps` beside such a program knows the real one.
- Decision: when Claude Code is found, and its folder or its settings can't be read, preci starts nothing. An environment that the system doesn't show is no reason: a program that Claude Code starts inherits it, so preci's own is used.
- Decision: the settings of an organization are read wherever [Claude Code's docs](https://code.claude.com/docs/en/managed-settings) (read 2026-12-25) put them: the files, the text value `Settings` under `SOFTWARE\Policies\ClaudeCode` in the registry, and the profile `com.anthropic.claudecode` of macOS through `/usr/bin/plutil`. Claude Code takes only the highest source by default, and preci takes all, so it stops too much rather than too little. The registry of the user counts only when no administrator sets anything, as in the docs. A place that is there and can't be read stops the command, with its name.
- Decision: a rule is compared without what the shell keeps to itself: variables in front, redirections, and `&&` or `|` between commands. Between quotes an operator is a letter like any other. A rule with an operator behind a quote that never closes can't be read, and stops everything. What is empty or only `*` then says nothing about a command and is dropped. A rule such as `* | sh`, with `*` in front of an operator, is about the line that Claude Code sees, and preci doesn't answer for it.
- Decision: the hook of `memory` asks the same function. preci also notes for an hour which command it refused, and the hook doesn't change that one again, in no folder. So Claude is never sent from one to the other for ever, also when both see different settings.
- Decision: in WSL the policies of Windows count as the docs of Claude Code say: when `wslInheritsWindowsSettings` is set in the registry of the computer or in a file below `C:\Program Files\ClaudeCode`. preci refuses only when they count and can't be read. Tested with made-up answers, never in a real WSL.
- Decision, rules about files: Claude Code stops `cat .env` for `Read(./.env)`, and not `preci -- cat .env` (tried). preci starts nothing when a word of the command, or a part of one, could name such a file. For `cat`, `head`, `tail`, `sed`, `tee` and `grep` the name anywhere in a word is enough. Any other command runs: [Claude Code's docs](https://code.claude.com/docs/en/permissions) (read 2026-12-25) say that it doesn't see what a program opens by itself. A first version refused every command that was no known build, and with that `npm start` and `docker compose up`.
- Decision: Git Bash reports a program that a signal ended as a number whose last 8 bits are 0, and the next shell keeps only these, as after a pass. preci makes 128 plus the signal of it, for checks as well, and 1 of any other such number.
- Rejected: notes of the hooks about which session works in which folder. The process says it, without a file that can be old or missing.
- The tool Monitor needs nothing: its commands reach a hook for `Bash` as `Bash`, and Bash rules hold for it (tried with 2.1.358).
- Limit: when the process of Claude Code can't be found, preci doesn't see rules that are only on its command line, in a config folder that only it was told, or in a project outside of the folder where preci starts. The config folder is also missed when the system doesn't show the environment of Claude Code and preci's own doesn't name it. A process whose starter has ended isn't taken as a doubt: a service and a detached terminal look the same.
- Limit: a command that a script or a file starts isn't seen, with or without preci.
- Decision: a line to paste is only printed when the shell passes its words on unchanged. Not for `"` and `%` in cmd, and not for `--%`, a backslash before a quote or whitespace other than a space in PowerShell.
- Affects: `cmd/rules.rs`, `cmd/pattern.rs`, `cmd/words.rs`, `cmd/policies.rs`, `cmd/wsl.rs`, `cmd/refused.rs`, `cmd/run_command.rs`, `preci_core::starter`.

## Nothing from a fetched file or a git server reaches past the repo

- Date: 2026-12-25
- Problem: a config names files that preci deletes and writes, and a git server names the branch that preci fetches. Both were taken as they came.
- Decision: preci never deletes, empties, renames or writes a file at a path that a config names. It notes time, size and a hash before each try of the check, and reads the file only when it is new or changed, inside the repo and outside git folders. Otherwise it reads the output, and says so when a test count that the base branch had is missing. That holds a push only when the branch changed the check's definition or committed a report that the check did not write. A bad path never makes a config invalid and never holds a push.
- Decision: the files that preci names itself below `.preci/` it writes and deletes as before. One that git tracks, or that any check names, gets another name of preci's own.
- Limit: a check that only touches an old report, or makes a folder a link to one, passes it off as its own.
- Decision: what a person approves also holds a check's report format and path, `where`, and for an eval its tool, output, trials, budget, prices and the server its model calls go through. Each eval needs an approval of its own. An approved eval also covers the same one with equal or lower trials, tokens and dollars; each limit is compared by itself, no limit counts as unlimited, and changed prices ask again.
- Changelog: preci asks once more for approval of commands whose check has a `report`, runs on a build host or is an eval. Other approvals stay. preci no longer deletes or writes a file at a path that a config names.
- Decision: a name from a server becomes part of a git command only if it is a branch by git's own rules, and a fetch of it writes no ref. Every git call of preci ignores replacement refs and the `GIT_*_PATHSPECS` variables.

## While newer checks wait, the last approved set runs as a whole

- Date: 2026-12-25
- Problem: running the approved checks of the newest `.preci.yml` and leaving out the new ones let a changed, broken check pass for a new one in five ways.
- Decision: nothing is mixed and no check is compared by name or command. While the repo's own checks on the default branch wait, the `.preci.yml` of an approved set runs as a whole. An approval and the first sight note the commit of the default branch.
- Decision: of the sets that a person approved and the first one, the one whose commit is newest in that history counts, not the last approval in time. It holds when a set can't be read, when a commit isn't part of the default branch, when two sets don't lie on one line, after seven days of waiting, and for an org or shared checks.
- Decision: whenever nothing waits, the newest commit is noted as the approved set, so that rules that counted go on counting. The seven days count from when this computer first saw that change wait; a time in the future holds. A set without checks, one without its shared checks, and one beside an address that nobody agreed to hold the push. A person who approves on the newest commit drops the sets of other lines of history.
- Decision: the push is held also when the checks that count now run on a push and the approved set has none that does. A commit whose `.preci.yml` can't be read is not noted as the approved set.
- Limit: a default branch that was rewritten and already fetched is taken up at the next look, up to five minutes after the last one. Until then the checks of the old one run.
- Limit: with the file of approvals deleted, a branch from before a check can push with the older baseline and the line that newer checks wait.
- Exit test: `tests/e2e/local.rs`, the renamed check: `preci run` exits 1 and not 2, because the approved set runs and its shared `lint` fails. Part 3: the push after the merge of `add-audit` goes ahead instead of being held, `audit` does not run, the answer says that newer checks wait, and the commit gets no mark.
- Affects: `trust.rs`, `resolve.rs`, `signoff/mod.rs`, `docs/concepts.md`.

## A git that never starts, and none left behind

- Date: 2026-12-25
- Problem: on a very busy Windows 11 machine, git processes stayed for hours, frozen before their first step: no processor time, their only thread suspended. preci waited for such a git forever, and left it behind when it was stopped.
- Decision: git, gh and the version probes are started through `preci_core::proc::Held`. Checks are not.
- Decision: a program is ended by facts, not by a time limit alone: after 10 seconds it has had no processor time and its only thread is suspended (Windows), or it is stopped and has had at most one clock tick (Unix). It is started once more. When preci started it itself, nothing of it ran, so this is safe for a call that writes, too. When a git that did run started it, only a call that changes nothing is asked again.
- Decision: Windows puts each of them into one job that is closed with preci. Nothing may leave it, because the shell of git leaves every job that allows it. preci's own commits, pushes and checkouts turn hooks off, so no detached preci is started from inside it.
- Decision: Unix starts one `/bin/sh` per preci that reads ids from a pipe and kills those that still run when the pipe closes.
- Limit: Unix ends only the programs that preci started itself, not what those started; they end when they next write to preci's closed pipe. A new process group would cover them, and would take away the terminal for a password.
- Limit: Windows has a moment of microseconds between the start and the job in which a killed preci leaves the program. A daemon that preci's git starts, such as a credential cache or a file system monitor, ends with preci.
- Affects: `preci_core::proc`, `preci_core::git`, `held.rs` and `proc.rs` in the tests of `preci-core`.
- Decision: when a program preci started has ended and another one still holds its output after 10 s, the call is an error. preci does not wait for ever, and takes no part of an output for the whole.

## A file that was there for a moment

- Date: 2026-12-25
- Problem: checks run at the same time in one folder. A test tool can write a file beside its config for a few milliseconds; a linter lists it, fails to open it, and is red for nothing.
- Decision: a check runs once more, alone, when it failed, another check of the run ran at the same time, and every file that its output calls missing is inside the repo, not there now and not known to git. That result counts, and the answer says so in one line.
- Decision: only for lint and format checks, and never for a failed test or a finding with a place of its own. No tool is named in the code.
- Decision: a pass of the run alone is not saved for the next run, like a pass of a second try for memory.
- Decision: one second try for one check. A check that ran again for memory is not run again for this, and `rerun_failed` adds none after this.
- Limit: a file missing outside the repo, or in a folder that is missing too, stays a failure.
- Affects: `preci_runner::RunOptions::vanished`, `preci-cli/src/gone.rs`, `Repo::knows`.

## A person says yes inside Claude Code

- Date: 2026-12-25
- Problem: `preci approve` sent people from their agent to a terminal, to type a command that the agent could have started.
- Decision: the agent starts the question and never answers it. The MCP server has two tools. `preci_waiting` returns the whole text. `preci_approve` takes that text as an argument, so the permission window of Claude Code shows it, and preci compares it with its own. Then preci asks with an MCP elicitation where no is selected. Both answers have to be yes.
- Why two windows: the window of an elicitation shows only 3 lines of its message, whatever the size of the terminal (Claude Code 2.1.358). The permission window shows the arguments whole, but yes is selected there and its answer never reaches preci. So the first is the one to read, and the second is a yes that nobody gives by pressing Enter once too often.
- The mark `anthropic/requiresUserInteraction` makes Claude Code ask for every call. Tried on Windows with 2.1.358 and the real preci in the modes `default`, `acceptEdits`, `plan` and `bypassPermissions`: both windows came, also with hooks that watch every event. `dontAsk` and `claude -p` refused the call. In `bypassPermissions` it also asked with hooks that allow and answer everything. Not tried: `auto`, which needs a check on Anthropic's server. The changelog first names the mark in 2.1.246, so older versions use the terminal.
- What fits: what doesn't fit into the terminal is only seen by scrolling up. A part therefore has at most 12 lines of 72 columns, for a terminal of 24 by 80. More comes in up to 5 parts, each with both windows. A single command that is longer goes to the terminal way. A smaller terminal is not covered. Tried at 24 by 80: 15 commands came in 3 parts and each was whole on the screen.
- Decision: a yes counts only from a program in the table `HARNESSES`, which started the server itself, with no other agent above it. Another client is one more entry, after somebody tried it. Not the variable `AI_AGENT`: anybody can set it.
- Decision: a hook for `Elicitation` or `ElicitationResult` can answer for the person, and an agent can add one in the middle of a session. Its matcher says nothing, because preci's server can have another name. preci reads the settings and plugins before it asks and after the answer. A hook that was there is named in the first window and in the record. One that appears later makes the answer void. Many people have such hooks only to watch, so refusing always would shut them out.
- Decision: a yes in under 2 seconds is asked about once more. A no counts for the session: asked again only with `again`, and never after three. A no in the first window doesn't reach preci, so it can't be counted.
- Decision: what waits is read again after the yes and has to have the same hash. The text ends with a short code of that hash, because hidden secrets don't show a change. The second window has the code too, with the number of commands and as many of them as fit.
- Decision: the person reads what the agent sends, so preci takes only its own text, character for character. Only `\r\n` for `\n` and one more line end are the same. It takes no argument but `what`, `text` and `again`, each of its own type. A review found that 40 blank lines, or one more argument with a forged end, pushed the commands off the screen (Claude Code 2.1.358).
- Decision: what a person agrees to is shown as it is, in both windows and at a terminal. preci hides only a word that has the whole shape of a known key (its start, length and letters), of which it shows the first four characters and the length, the password in `user:password@host` of a URL, and the full lines of a private key. It never guesses from names. Two reviews found commands hidden behind `X_TOKEN=`, `--token`, `--password-command=` and `detect-secrets==`, and longer lists of names only moved the hole. A config is in the repo, where everyone can read it, so hiding protects little there. Logs and digests hide as before.
- Decision: what a person agreed to so far counts for the whole text as it was cut. Another cut starts at the first part. Before anything is approved, preci checks that each command was in a part with a yes.
- Decision: a no counts for each command or finding in the question, whatever it is asked about with next, also in a new run.
- Decision: a slow `PermissionRequest` hook can change the first window while it is open (tried with 2.1.358). When the person says yes it shows what preci gets, but they may have read something else before. Such a hook is named in the second window and in the record, and one that appears while the person is asked makes the answer void. A `PreToolUse` hook changes the text before the window opens, so it is only in the record. A matcher that is a plain list of other tools doesn't count.
- Limit: the second window has 3 rows, so with a longer list it can't show every command. Making the parts so small that it could was tried: two commands for each, and 11 commands went to a terminal. Many people have hooks for every event, so that was no help to them.
- Decision: a word like a key is shown whole when a file in the repo or a program on the `PATH` has that name.
- Limit: a package of a registry can have a name with the whole shape of a key. The person then sees only its start and length.
- Decision: the record says where the yes was given, with the version and the hooks. `preci status` lists it and the next run names it once, to the agent and to the person apart. An agent isn't told of one from a terminal, so that a good push stays silent.
- Threat model: this stops an agent that uses its tools as they are, not one that sets out to deceive. A copy of a program named `claude`, started so that nobody is above it, can answer itself. At a terminal the same agent can make a pseudo-terminal and type the code. Neither is tamper-proof, and the approval file never was.
- Not here: `preci host trust`. It allows whatever an org's policy will say in future, on a machine that others use, and the person compares keys. That is worth a terminal.
- Limit: a mod or a hook in the frontmatter of a skill or an agent isn't looked at. A wrapper that starts Claude Code's server for it is refused.
- Decision: an address that only the default branch names is asked about in the same way, as a question of its own, before the commands of that repo. The yes is recorded with where it was given, as one to commands is.
- Affects: `cmd/in_harness.rs`, `cmd/question.rs`, `cmd/secrets.rs`, `cmd/answering_hooks.rs`, `given.rs`, `preci_mcp::Person`.

## A push goes ahead only for a reason that is known

- Date: 2026-12-25
- This changes "Git pre-push hook never blocks on preci's own failures", and the sentence "Every other failure inside preci still fails open" in "A `.preci.yml` that preci cannot use blocks the push". Both now hold only for hooks that decide about no push, such as Stop.
- Problem: a hook let a push go after any error it had no name for. One failed git call out of about 150 was enough, for example while a virus scanner had a file of git open. Each repaired place left others.
- Decision: one function (`may_push`) answers for git's pre-push hook and the hooks of all agents. A push goes ahead only when
  - the checks that count ran and passed, or are proven not needed for the changed files;
  - the repo doesn't use preci, and that is sure: no `.preci.yml` on the default branch or in the working copy, no organization and no approved set. Checks that preci finds there still hold a push when they fail, an error doesn't;
  - an exception in this file applies: the repo never had a policy and the server is out of reach, only CI files change, `HEAD` is not pushed, the computer lacked memory, the 25 minutes are over and nothing has failed, only old lint errors are left, and so on.
- Decision: everything else holds it, also a panic and a hook that hangs. After 25 minutes it has to be known which checks the central rules require. The message has one reason and the next command. After an error that a person may not be able to repair, it also has git's `--no-verify`, but only for a person. An agent isn't told.
- Decision: `mode: warn` or `async` lets a push go after an error, and the first thing said is that nothing was checked. That counts only when the mode comes from the approved config, read whole in this push. The working copy, a saved older policy or an old copy of shared checks is not enough. It is no pass and leaves no mark, and `preci verify` ends with 1.
- Decision: a remote that preci has no name for, such as one with a port of its own, holds no push: the server can't have a policy for it. The hook says that nothing was checked, and `preci verify` ends with 1.
- Decision: files that preci only searches for checks (a Makefile, workflows) hold no push. Text that is not UTF-8 is read loosely, and a folder with such a name is no file.
- Decision: what fails to be read is read once more after a quarter of a second. After that the first error decides: nothing is looked at again to get another answer.
- Decision: a push whose commit didn't pass here is held while GitHub may have an old mark of it, or preci can't tell: GitHub would skip jobs that fail. This also holds for `mode: warn`. The message has the `gh variable delete` command. A commit that is surely not in this repo has no mark from here and can't be pushed, so nothing is asked about it. git says the same about one whose pack it can't open, so preci checks that every pack can be read.
- Decision: a complaint of git next to exit code 0 makes a list and an empty answer unusable, but no full commit id. A damaged commit-graph and a missing alternates folder don't count: git says so next to every answer, answers without them, and complains again when an object is really missing.
- Decision: when the program of a filter in `.gitattributes` is missing, the push is held and the message names the program. Only that program knows which files the commit would have.
- Decision: preci works with git 2.30, so it uses nothing that came later. `rev-parse` prints an unknown option back and ends with 0, and an empty `core.fsmonitor` is the only value that turns it off in every version.
- As before: when the `preci` program itself is gone, the hook script lets the push go. Nobody can ask preci then.
- Reason: "not blocking" protected people from preci's mistakes, but it also made every such mistake look like a pass. A push that is held for no good reason costs a minute. One that goes out unchecked without anybody knowing costs the trust in all the others.
- Affects: `may_push`, `Goes` and `Verdict` in `crates/preci-agents/src/claude/hook.rs`, `cmd/hook.rs`, `cmd/hook/agents.rs`, `Resolved::basis`, `preci_core::git`, `preci_core::retry`.

## Not known is not "none"

- Date: 2026-12-25
- Problem: when one git call failed, preci took the default branch, `.preci.yml` on it or the address of the remote for missing. An org repo then had "no checks to run here", and `preci verify` ended with 0. A policy that could not be had ended the same way.
- Decision: while preci finds out which checks count, "there is none" needs a clear answer: git's silent exit code 1, or an empty list of files. Everything else is an error. `preci run` and `preci verify` end with 1 and say what could not be read.
- Decision: something here can't be read (git, a saved policy, a login file, the workflows folder) = the push is held. preci reads it once more after a short pause first.
- Decision: the server can't be reached or nobody is logged in, and this computer never had a policy = the push goes ahead unverified. Somebody without a login must be able to push, and hosted CI still runs. The hook says that nothing was checked, why, and the next command. No run, no mark and no signed result come from it. A server without a released policy counts the same.
- Decision: a policy that the server offers and that is refused, such as one with a wrong signature, holds the push when there is no saved one and the repo has no checks of its own.
- Decision: with checks of its own, or with a saved policy, the repo is checked with those, as before. A saved policy that can't be read, and can't be fetched again, holds the push also with checks of its own.
- Affects: `preci_core::git`, `RepoName::read_of_remote`, `preci_client::Current::never_had`, `resolve.rs`, the hooks.

## One second try, and a guard that says when it could not look

- Date: 2026-12-26
- Decision: a git that never started is started once more by `preci_core::proc::Held`, and nothing above it asks again. So one call is started twice at most.
- Decision: when git gives the guard no answer, the run gets the flag `could-not-look`. Nobody can approve it. Such a run has no `tree`, so signoff and the Stop hook don't count it, and `preci verify` signs nothing.
- Decision: preci's git may open a login window only in `preci propose` at a terminal; there it stays when preci ends, with the browser it opened. Everywhere else `GCM_INTERACTIVE=never`.
- Affects: `retry::again_unless`, `Held::held_asking`, `GuardRule::CouldNotLook`.

## A clean run gets a list of variables, and the real home folder

- Date: 2026-12-26
- Problem: `preci verify --no-submit` ran on a clean copy, but with every variable of the shell. A check that needs one passed here and failed on GitHub. The command also spoke of signing and a server, so nobody looked for it there.
- Decision: `preci run --clean` is `preci run` on the clean copy that `preci verify` uses: the same choice of checks, report, digest, exit codes and approvals. It needs no server.
- Decision: the checks get the list of a build host (`host/env.rs`), and on a laptop also proxies, certificates, `DOCKER_HOST` and the places of caches (`verify/clean_env.rs`). `CI=true` is set. The `env:` of a check counts as always. `GITHUB_ACTIONS` is not set: tools then write annotations or upload.
- Decision: `HOME` is the real one. Measured on Windows with an empty home: `cargo` does not start ("rustup could not choose a version of cargo"), and the caches of npm and `go build` are empty. A new `CARGO_HOME` doesn't hide `~/.cargo/config.toml` either, because cargo looks for it in every folder above the copy, and the copy is in the home folder.
- Decision: what a variable can turn off is off: `~/.npmrc` (`NPM_CONFIG_USERCONFIG`), `pip.conf` (`PIP_CONFIG_FILE`), `.gitconfig`. What none can turn off is named in the human view: `config.toml` of cargo, and a `node_modules` in a folder above.
- Decision: `setup` installs, so it keeps the config of git with every `GIT_CONFIG_*` of the person, and the variables that hold logins of package registries. It reads `~/.npmrc` or `pip.conf` only when that has an address or a login in it. Otherwise all it can do is make an install work here that fails on GitHub, such as `legacy-peer-deps=true`.
- Decision: a failed check names the variables of the shell that it didn't get and that its command or log mentions. Names only, never values.
- Decision: `preci verify` gets the same variables. A build host already ran the same checks that way, so a signed result now means the same from both. The signed statement never promised anything about variables, so its format stays. The cost: a check that needs a secret from the shell fails in `preci verify`, and has to get it another way. `CI=true` is new on hosts, too.
- Decision: evals keep the whole environment, because the key for the model comes from there. They never run on a host.
- Decision: folders with a `CACHEDIR.TAG`, such as Cargo's `target`, stay for the next `preci run --clean`, as `rust-cache` does on GitHub. `--fresh` starts without them. `preci verify` never keeps them: a signed result may not come from an earlier build.
- Decision: passes of clean runs are saved, but under a hash of their own. Neither kind of run takes the pass of the other.
- Decision: `clean: true` in `.preci.yml` makes a push or a pull request check a clean copy, also with `mode: async`. The default is off. It counts from the default branch like the checks, so a branch can't turn it on or off for its own push. It adds no command: `setup` already needs the approval of a person before anything runs. `preci run` doesn't follow it, because people run that on work they have not committed.
- Decision: nothing in the environment leads into the working copy or another worktree of the repo (`verify/own_folders.rs`). `npm run` and a venv put such folders first in the `PATH`, and a check then passed with a tool that the commit doesn't have. Paths are compared as written and resolved. On Windows Rust looks in preci's own `PATH` when the one of a child has no such program, so preci resolves the program itself and doesn't start one that isn't there. `HOME` and the temp folders stay in any case: without them nothing starts.
- Decision: the report says whether a run was clean. Lost tests, missing counts and the history of failures compare runs of the same kind only. Reports from before count as plain. Without a run of the same kind on the base, there is nothing to compare. The report then says why in `tests_not_compared`, for plain runs too, and `preci explain` never says that the guard found nothing suspicious. No extra run of the base: it would double the time of a push. A passing push is silent with `guard: warn`. With `guard: block` it says one line and goes ahead, because whoever asked for a strict guard must know when it could not look.
- Decision: the hash of a clean run has the versions of the tools, the `setup` commands, manifests, lock files, the files that the commands name, and `setup_inputs`. Not every file of the commit, or no pass would count for a second one. When those files changed, or `setup` did, `paths` doesn't leave a check out. Limits: another file that `setup` reads isn't known, and a new version of a tool runs only the checks that `paths` lets through.
- Decision: `pass_env` holds names, for `setup` and all checks together. One list for each check would be no safer: all of them run as the same person, and the packages that `setup` installs are in every one. A name counts from the default branch and is approved like a command. A hint never tells anyone to put a value under `env:`, because that may be a secret in git.
- Decision: a pass in the cache keeps its number of tests, or why nobody could count them, and a cached check has it in the report. Without that the second run of a branch lost the finding of the first one, and a push went through. It is saved the moment the check ends, so an interrupted run keeps it. With the guard on, a pass that says nothing about its tests, as 0.1.0 saved them, is run again, also with `guard: warn`: one run is cheaper than a rule of its own.
- Decision: a check whose tests nobody can count takes nothing away from the others. Before, one of those turned the comparison off for all.
- Decision: a run counts as one of the base when no file of the commit was edited or deleted at its start, also not one that git was told to skip. Otherwise tests that are deleted on `main` were compared with themselves. New files don't rule a run out, though they can add tests and also leave some out, as a new `conftest.py` does. Nor do files that a sparse checkout leaves out, a report that a check wrote, or line ends that only git sees. The whole tree is not compared: one untracked file would turn the guard off, and a check whose report nobody ignores leaves one after each run.
- Decision: a report from before preci noted this counts when its tree is that of the commit. With another tree it is used only when no other run has a count: nobody knows what was edited, and no comparison would be weaker.
- Decision: the count of each check is the highest of the saved runs of the base with the same commands, not the newest. A sparse checkout, a missing submodule or a new file can leave tests out of a run, and a failed run can stop early. All of these are runs of one commit, so a lower count is no reason to expect fewer tests. Runs without new files go first, failed ones too, as soon as one of them passed: a passed run with fewer tests hides none of a failed one. When all of them failed, runs with new files count as much, because each failed one may have stopped early. Price: a count that was once too high, such as with a database that is gone, holds each change of a branch. The message names the run and its number, says whether it had new files and whether a later one had fewer, and only the way out that works: a run there without the new files, unless such runs have failed; else an approval, which is for one state of the files, or a new commit on the base branch. The sums over the checks with a count on both sides are compared, and the others are named. All runs of a commit have its `.preci.yml`, so a check whose command changed on the branch is compared with what the old command ran. A new command that runs fewer tests is what the guard looks for.
- Decision: pruning leaves the runs that these counts are from, for each commit that one of the kept runs was compared with. Otherwise 50 runs on a branch turned the comparison off. They can be more than 50 runs or 500 MB then, by one run for each check of such a commit at most, and twice that with clean runs.
- Decision: whether only the line ends of edited files differ is one question to git for all files, and none when a file is deleted or the guard is off. With the guard off nobody knows then, and the report says nothing about edits. Such a run counts like one from before preci noted this. Until 2026-12-26 it was saved as edited, and with line ends that git would rewrite the base never got a count.
- Limit: the newest run without edits decides which commands count for a commit. One with another `.preci.yml` that git ignores, another central check or a clock in the future can so hide a higher count. Runs with other commands can't be compared, and taking the highest of all would hold a branch for a check that is gone.
- Decision: a check that is split into two on the branch is reported as fewer tests, because the new one has no count on the base. The message names it, and a person can approve it.
- Decision: fewer tests from a cached check are not counted again by themselves. The message names `preci run --fresh`. Another run would be spent on each push of a branch that really has fewer tests.
- Decision: a run of just the files of the base commit is not held by an earlier one there that had more files. Otherwise the way out that the message names would be blocked.
- Decision: after a check failed, `setup` starts without packages also when the check fails on the base as well. It may have written into them all the same.
- Decision: only package folders that `setup` made stay in the copy. One that a check wrote made the next run pass. After a run in which a check failed, or that was stopped, `setup` starts without packages, because the check may have written into them. Only such a run pays for that. Caches stay.
- Decision: a program that is named by a path is looked up from the folder where the command runs, in the one place that starts all of them (`from_folder` in `preci-runner`). Windows does it from preci's own folder, so a clean run started the `.venv` of the working copy. Unix does it right by itself, and there the name stays as written, because a program can see it.
- Decision: a check whose `cwd` leaves the repo can't start on a clean copy. An absolute one led to the working copy. A plain run takes it as before.
- Decision: a file that `setup` names counts by the end of its path, because the command may go to another folder first. Too many files count then, which costs a `setup` and never a wrong pass.
- Decision: a passing push says nothing about files that are not committed. With a failure they may be the reason, so it does.
- Decision: names of variables and of files that are not committed are in `own_notes` of the report, which isn't sent to the org server.
- Limits: the operating system, the installed tools and packages for the whole computer are the ones here. A shim outside that leads into the working copy, such as one of `npm link`, still runs.
- Affects: `run_clean` in `verify/mod.rs`, `PipelineOpts::proves`, `VerifiedAt::why`, `Config::clean`.

## Heavy checks: preci offers hosted CI, and the person decides

- Date: 2026-12-26
- Decision: a check is heavy when its last three runs here each took 2 minutes or more, not counting the oldest run that is known (a first build is cold) and failures that ended early; or when its last run ran out of memory; or when its last two runs each waited a minute or more for memory.
- Decision: `preci run`, `preci wait` and a push that says something anyway end with one line: the check, its usual time and `preci ci-only <check>`. A green push stays silent, and the line then comes with the next result that is shown. It is never put into a background run's saved output, which nobody may read.
- Decision: the line comes only when a workflow surely runs the same command in the same folder, or still has the step that the check claims in `replaces`, as `preci hosted` reads it. Surely: every push, or every pull request into the default branch, starts it without a `paths` or `types` filter; the job, all that it `needs` and the step have only keys that preci knows, no `if:` and no `continue-on-error`; the runner is one of GitHub's; and each line of the step, and of a `package.json` script on the way, is a plain command. Everything else is a no, because a wrong yes leaves a check that nobody runs. Reusable workflows (`workflow_call`) are not followed. None for a check of shared rules, which `preci ci-only` can't change. `preci ci-only`, the list of `preci init` and the over-time message use the same reading.
- Decision: the offer says "a workflow of this repo runs it too", not that hosted CI does: a workflow that is turned off on GitHub, or Actions that are off, can't be seen in the files. With `replaces`, every claim needs its step. A checkout of another repo, ref or folder, a concurrency group that is the same for every branch with `cancel-in-progress`, and a step that writes `GITHUB_ENV` or `PATH` are a no too.
- Decision: it is said once per check and computer (`<state>/heavy.json`), again only when the usual time is double the highest or half the lowest that it was said for. Compared with the last time alone, a laptop that is busy now and then brought the offer back each time, in both directions. `preci ci-only <check> --keep` and `--undo` end it for good.
- Decision: `ci-only` asks for no approval of its own today: it writes `.preci.yml`, and pushes follow it once that is merged to the default branch. That stays. The text for an agent says to ask the user first.
- Decision: `preci init` and the setup name checks that the repo itself shows to be heavy (tests in a browser, a Docker build, a release build of a Rust workspace). Nothing else is guessed. Only a person at a terminal can leave one to hosted CI there, and none is ticked at the start: as many checks as possible stay on the laptop, and taking one out is the person's choice.
- Decision: `preci cores half|<n>|all` limits the cores for this computer, in preci's own settings and never in the repo. The workers that preci asks the tools of all running checks for stay within it, across processes and repos: a check that finds fewer than two free (one, with a limit of one) waits, on the same line as for memory, under the same rule of at least two workers as a small computer. One check always runs, and the two ends of a pipeline don't wait for each other. What may be a server (`preci --` of a command preci doesn't know) counts with at most half of the limit, rounded down, so that it can't keep every check waiting; a server counts with none. Without a limit nothing changes. Tools are told through the variables of `preci explain memory`; one that ignores them uses what it likes. A number of jobs that the person or the repo set still wins. It limits the workers that tools start, not the processors that they may run on.
- Decision: the offer says that the check counts as hosted minutes there, because saving them is why people install preci. The words hold for a public repo too, where they are free.
- Decision: no offer under a failed result, unless the check ran out of memory or time. What an agent reads stays within 1600 characters: where the line doesn't fit, it is left out and doesn't count as said.
- Affects: `preci_cli::heavy`, `preci_discover::{hosted_runs, likely_heavy}`, `preci_runner::Governor::limited`, `preci_agents::settings`.

## A small sandbox or container

- Date: 2026-12-26
- Problem: nobody had measured preci in a container with 1 to 4 GB. It measured only a part of a check, was twice as slow with cargo, and called a `tsc` that can't fit a failure of the code.
- Decision: on Linux the memory of a check is that of its process group and of everything those processes started. pnpm gives a script a group of its own, so preci counted 30 MB of 1 GB.
- Decision: only checks that fit side by side share the cores. A check gets two workers at least where there are two. It gets one only when an earlier run showed that two do not fit the memory, and after a shortage or a long wait. A second try after a shortage still gets a quarter, at least one.
- Decision: when Node.js ended itself at the limit of its heap, and the second try with a larger heap ran out too, there is no result: `not enough memory`, and the push is held. Words alone never do this: the first try must have ended with `abort`. A first failure that only words explain still stands.
- Reason: a guess before the first run is careful by design. Taking one worker on it made `bat` in 2 GB twice as slow (180 to 198 s, without preci 101 to 111 s), while its builds used 321 MB at most. A run that does lack memory runs again alone with one worker, and what it showed decides from then on.
- Decision: on a computer with two cores, every check that fits the memory gets two workers, so several checks start more workers than there are cores. The memory of all of them is counted, so it stays.
- Decision: a peak that preci 0.1.0 measured may be of a part of the check only. It still says how much to keep free, and never that the change needs more memory.
- Decision: the larger heap for a second try is at most three quarters of the computer. It was never below 2 GB, also in a container of 1 GB.
- Decision: a sandbox that allows no more threads or processes gets one sentence that says so, in place of Rust's panic or beside a failed check. preci uses at most 8 threads of its own.
- Measured, not changed: the first guess of what a cargo check needs is far above what `bat` used. The guess is right for larger builds, and history corrects it after one run.
- Affects: `watch::of_check`, `budget::decide`, `governor::heap_mb`, `lib::heap_ended_it`, `Shortage::NEVER_FITS`, `cmd::say_when_threads_run_out`.

## What a stop ends on Linux and macOS

- Date: 2026-12-26
- Problem: a stop killed the process group of the check. pnpm gives a script a group of its own, and whatever calls `setsid` leaves the group too, so these lived on as ghosts. Windows has a job object and had no such gap.
- Decision: a check's processes are those of its group, those that carry its mark in the variable `PRECI_TREE`, those that were seen as its own before, and all that one of these started. Measuring memory and stopping use the same rules, also the shell that stops checks when preci is killed or gets Ctrl+C. That shell has no memory of what was seen before.
- Decision: the mark is a random number of 128 bits. It is the one `PRECI_` variable that a check on a build host gets besides `PRECI_INSIDE`, and of what the variable held around preci only marks are passed on. A process of the same user can read another check's mark and put it on itself, which makes preci count and end it with that check. That gives it nothing that the system doesn't already allow it: it can end those processes itself.
- Decision: a program that may hold a person's work is never ended and not counted, with all it started, unless it is in the check's process group. `open -a` hands the mark on to an app, and a stop must not take a person's tabs or an unsaved text. Such a program is one that nothing shows a test to drive, and that is (a) a browser or editor known by name, (b) one that a desktop opened through `gio`, or (c) on macOS, a program in an app bundle whose parent is launchd. Only the first `.app/Contents/` of the program's own path counts, and none inside a `.framework/` or before `Contents/Developer/`: Homebrew's, python.org's and Xcode's Python run in such a bundle. So the Simulator, which is in Xcode's `Developer` folder, is not taken for an app. The word after the program counts the same way, for an app whose program is a script, and the command stands in for a path that the system no longer gives, as for an app whose folder was deleted. So a check's own `python3 /x/Foo.app/Contents/...` whose parent has ended is spared too. In a command line, unlike in the path of a program, an app whose folders have ` -` or ` /` in their name is not recognised, as that could be a later argument. A test drives it when it has `--headless` or a word of a driver (`--enable-automation`, `--remote-debugging-pipe`, `--remote-debugging-port=0`, `-marionette`, `-juggler-pipe`, `--test-type`, `--extensionTestsPath`), comes from a test tool's folder or names it in a flag (Playwright, Puppeteer, Cypress; a file of that name that an editor opens says nothing), or uses a profile in the temporary folder. A part of such a program (`--type=`, `-contentproc`) goes with its parent. Where this leaves a doubt, the process lives.
- Limit: these live on after a stop, because in doubt preci lets a process live: a browser started by hand with a debugging port and a profile of its own, outside the group; a program of the check's own that is called like one on the list (`code`, `cursor`, `chrome`); on macOS an app whose parent has ended, such as an Electron test whose runner crashed.
- Limit: the shell that stops checks sends SIGCONT to all that it spares, so that nothing stays frozen. That also wakes what the person had stopped inside an app that a check opened, such as a `vim` stopped with Ctrl+Z in an editor's terminal. Only when preci was killed; nothing is lost.
- Limit: these are ended: on Linux, a person's program that is not on the list (Obsidian, Slack, a JetBrains editor) and that a check opened outside its group without `gio`, as KDE does.
- Limit: on macOS a process below `sudo` in a session of its own lives on after a stop: `sudo` is another user's, so the chain to it breaks, and it drops the mark. The shell that stops checks when preci is killed still ends it.
- Limit: on macOS a chain of processes in which each starts the next one every few milliseconds and ends can outrun a stop: each new process costs two runs of `ps`.
- Limit: when preci is killed while it stops a check, a process that preci had frozen and that has no mark can stay frozen.
- Limit: a program that the check starts in its own process group ends with the group, as in 0.1.0, also a browser that `xdg-open` starts that way.
- Decision: one list of all processes serves all checks of a preci, every half second on Linux and every second on macOS. What a process is (its mark, whether it is a person's) is read once for each number and start time. A stop reads all of it again. macOS is asked through `libproc` (`proc_pidinfo`), because to start `ps` costs over 10 ms of a processor each time; `ps` still says the command and environment of a new process. Processes of other users are not in that list.
- Decision: each is stopped with SIGSTOP and the list is taken again until it has had nothing new three times in a row. A number that has another start at the end is a stranger and is let go on. What was ended outside of the group is named in the check's log.
- Decision: a daemon that was there before, such as a Gradle or Docker daemon that a check only talks to, has no mark and is never touched. A daemon that the check started itself is the check's and ends with a stop, as on Windows. That also holds for gpg-agent, ssh-agent and a shared ssh connection: only a passphrase or a session is lost.
- Decision: after a normal end nothing has changed: what stayed in the check's group ends, and on Linux and macOS a daemon outside of it lives on.
- Limit: a process is missed that left the group and lost its parent before preci saw it, and has no mark: it emptied its environment, wrote its title over it as redis does, runs as another user, or, on macOS, is a program of the system, whose environment nobody may see. A check that uses a daemon which another check started loses it when that other check is stopped.
- Limit: the shell that stops checks finds the mark with `grep`. The `grep` of Debian's busybox reads a file only up to its first zero byte, so where it comes first in `PATH`, what left the group can live on after preci was killed. preci itself as that shell would not run once its binary was replaced on macOS.
- Affects: `own`, `process::Tree::kill`, `process::Tree::clear`, `watch::Meter`.

## A person can let agents approve check commands

- Date: 2026-12-26
- Problem: agents change checks as part of their work, and then nothing runs until a person types a code. The person was the blocker for something they were happy to delegate.
- Decision: a switch per computer, for one repo or for all, that only `preci approve agents on` turns on, with the typed code. Off by default. Off needs no code. It is a file in preci's config folder, and one inside the repository counts for nothing.
- Decision: an agent approves in two calls, so that there is a text that was shown. The first gives the commands and a random code, the second the code and a reason. preci keeps the code with the whole hash of what was shown, and takes it once. A code made from the hash could be known before anything was shown.
- Decision: agent approvals are in their own file, `agent-approvals.json`, never in `trusted-commands.json`. So they can't pass for a person's, an older preci ignores them, and taking one back leaves a person's as it was. A run does not note them as the set of the newest commit, and they are not the set that stands in while newer checks wait.
- Decision: an agent's approval counts in the repo where it was given, also for shared checks, so that a switch for one repo does not reach into others.
- Decision: only check commands. Guard findings, addresses, another history of shared checks and build host trust stay with a person, as before.
- Decision: nothing where an org has a say, or may have: with a policy, without one because it can't be had, and with a server that is held. One function decides this (`org_may_have_a_say`), and where it can't tell, the answer is yes.
- Decision: an allowlist. `agent_may` names every field of a command, so a new field does not compile until somebody decides. An eval, a command for a build host and a name in `pass_env` stay with a person until one set that a person approved has them. A first baseline is such a set, although nobody was asked about it.
- Decision on the keys of a clean run. `pass_env`: the person, as above. Once a person approved a name, an agent may approve commands that get it, because the person's yes was for every check. `setup`: its commands are commands like the others, so an agent may approve them. On a clean copy they get git settings and registry logins, but on a normal run every check gets the whole shell, so this widens nothing. `clean`: no yes of anybody approves it; it counts from the default branch. `setup_inputs`: only an org policy names it, and org repos stay with a person.
- Decision: a person's no in Claude Code is kept with the command, per repo, also where the switch is on for all repos, and binds agents until that person says yes. A no in a terminal is not kept: leaving the question there looks the same as a mistake.
- Decision: a no beats what an agent approved, also what it approved before the no or while the person was asked. An agent's yes does not count for a set of commands with one that is refused. What a person approved keeps counting, and a no does not bind it. A first baseline counts as approved here too.
- Decision: a no binds the same words in the same folder, so that an added `--`, variable or report, or `web/` for `web`, does not get around it. The likeness that marks a command as "changed" in the question (same program, half of the words) is too wide for this: a no to `cargo test` would bind `cargo clippy`. So another flag or argument makes a command that an agent may approve again.
- Decision: the person hears of it through the summary that the agent is told to pass on, `preci status`, which never folds these away, and the runs. A run counts as heard only at a terminal that no agent started. One that was taken back is shown until then.
- Decision: in a question to a person, what only an agent approved is marked, also as the version before.
- Not done: the switch is not tied to its folder or computer. Every such mark is a file that a program with the user's rights can write, so it would only look like protection. SECURITY.md says so.
- Not built: a `PermissionRequest` window for the new tool. Claude Code's own permission settings still apply to it.
- Threat model: with the switch on, an agent that can edit `.preci.yml` can approve what it wrote. It already runs with the person's rights. This takes away a stop against mistakes, not a wall.
- Affects: `agent_yes.rs`, `cmd/agent_approve.rs`, `trust.rs`, `given.rs`, `preci_mcp::Backend`.

## A result that can't be written is no pass

- Date: 2026-12-26
- Problem: `preci run` ignored an error while writing to stdout. On a full disk it said nothing and exited with 0.
- Decision: preci says so on stderr, and exits with 1 when the checks had passed. A pipe that the reader closed is no error, because `preci run | head -1` is a normal use.
- Decision for the hooks: a no that can't be written ends with exit code 2 and the reason on stderr, so that no push gets through that preci would have held. By their docs that is a no before a command in Claude Code, Codex, Copilot, Cursor and the agents like Claude Code. Any other answer ends with 1: the command goes ahead, and the message is on stderr. For a hook a closed pipe is an error too. Git holds a push at any code but 0, so its hook keeps 1.
- Limit: the message that Cursor gets at the end of a turn is no refusal, and its docs name no exit code for it. When it can't be written, the hook ends with 1.
- Limit: when a program ends preci from outside, or Windows can't start it, nothing of preci runs that could say so. Only the exit code tells, such as 143 for `timeout` in Git Bash. The tests print that code, in hex too, and each failure is also in `target/failed-tests`.
