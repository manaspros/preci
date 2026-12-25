//! `preci add <part>` and `preci remove <part>`: install and undo preci's integrations.
//!
//! The parts are listed in [`crate::parts`]; this module holds the entry point for each one.

use clap::Args;
use preci_agents::claude::registration::config_dir_var;
use preci_agents::claude::{ClaudePart, MemoryPart};
use preci_agents::claude_like::{self, LikePart};
use preci_agents::codex::CodexPart;
use preci_agents::copilot::CopilotPart;
use preci_agents::cursor::CursorPart;
use preci_agents::githook::{Advice, GitHookPart};
use preci_agents::mcp::McpPart;
use preci_agents::settings::{FlagOffPart, load_checked, set_switch};
use preci_agents::signoff::{SignoffPart, add_text};
use preci_agents::skill::{AGENTS_MD, SkillPart};
use preci_agents::{
    ApplyOpts, Changes, Error, InstallCtx, Part, RemoveOpts, apply_with, program_exists, remove_in,
};

use crate::install_state::{self, Place, look, place_of, planned};
use crate::parts::{self, AddOpts, PartOutcome, Status};
use crate::repo_parts;

#[derive(Args, Debug)]
pub struct AddArgs {
    /// What to add: claude, codex, copilot, cursor, grok, droid, devin, qwen, skill, git-hook, mcp,
    /// guard, flaky, signoff, ci, stats, fix, memory, shared, evals, hosts or server. Without it,
    /// preci lists them and says which are on.
    pub part: Option<String>,
    /// For `shared`: the repo with the shared checks, as `owner/name` or `host/owner/name`.
    pub value: Option<String>,
    /// Show what would change and change nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Install into this repo's `.claude/` instead of `~/.claude/` (claude only).
    #[arg(long)]
    pub project: bool,
}

#[derive(Args, Debug)]
pub struct RemoveArgs {
    /// What to remove: claude, codex, copilot, cursor, grok, droid, devin, qwen, skill, git-hook,
    /// mcp, guard, flaky, signoff, ci, stats, fix, memory, shared, evals, hosts or server.
    #[arg(required_unless_present = "agent", conflicts_with = "agent")]
    pub part: Option<String>,
    /// Show what would change and change nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// For coding agents: print what is installed as JSON, and never ask.
    #[arg(long, conflicts_with = "dry_run")]
    pub agent: bool,
    /// With `--agent`: the parts to remove, comma-separated. Without `--yes` nothing changes.
    #[arg(long, value_delimiter = ',', requires = "agent")]
    pub parts: Vec<String>,
    /// With `--agent --parts`: remove them.
    #[arg(long, requires = "agent")]
    pub yes: bool,
}

/// [`preci_agents::home_dir`], but never the real one in a unit test.
pub(crate) fn home_dir() -> Option<std::path::PathBuf> {
    // Unit tests run inside this process, where `test_root` does not look.
    if cfg!(test) && std::env::var_os("PRECI_HOME").is_none_or(|h| h.is_empty()) {
        panic!("a unit test asked for the real home folder");
    }
    preci_agents::home_dir()
}

pub(crate) fn install_ctx() -> anyhow::Result<InstallCtx> {
    let home = home_dir().ok_or_else(|| {
        anyhow::anyhow!(
            "preci could not find your home folder. Set HOME (or USERPROFILE on Windows), then run `preci add claude` again."
        )
    })?;
    let config_dir = preci_agents::config_dir().ok_or_else(|| {
        anyhow::anyhow!(
            "preci could not find your config folder. Set XDG_CONFIG_HOME (or APPDATA on Windows), then run `preci add claude` again."
        )
    })?;
    let preci_exe = std::env::current_exe()?;
    Ok(InstallCtx {
        home,
        config_dir,
        preci_exe,
        repo: super::open_repo()?,
    })
}

// ---- what an add or remove did, as data ----

/// An outcome that shows what changed.
fn done(status: Status, changes: Changes) -> PartOutcome {
    let mut out = PartOutcome::new(status);
    out.diffs = changes.diffs.iter().map(ToString::to_string).collect();
    out.notes = changes.notes;
    out
}

/// A failed add or remove: the error, as one string.
fn failed(e: impl Into<anyhow::Error>) -> PartOutcome {
    let e = e.into();
    let mut out = PartOutcome::failed(format!("{e:#}"));
    if let Some(Error::McpTaken { remove, .. } | Error::McpUnseen { remove, .. }) =
        e.downcast_ref::<Error>()
    {
        out.fix = Some(remove.clone());
    }
    out
}

fn install(part: &dyn Part, ctx: &InstallCtx, opts: AddOpts) -> Result<Changes, Error> {
    let opts = ApplyOpts {
        dry_run: opts.dry_run,
        keep_changed: opts.keep_changed,
    };
    apply_with(&[part], ctx, opts)
}

/// Print what an add or remove did, with the same text as always, and return the exit code.
pub(crate) fn show(out: &PartOutcome) -> i32 {
    for note in &out.notes {
        eprintln!("{note}");
    }
    for diff in &out.diffs {
        println!("{diff}");
    }
    if let Status::Failed { reason } = &out.status {
        eprintln!("preci: {reason}");
        return 1;
    }
    if !out.message.is_empty() {
        println!("{}", out.message);
    }
    0
}

/// The part called `name`, or a message (what, the valid names, what next) and exit code 1.
fn find_part(verb: &str, name: &str) -> Result<&'static parts::PartDef, i32> {
    parts::by_name(name).ok_or_else(|| {
        eprintln!(
            "preci: `{name}` is not a part preci can {verb}. The parts are: {}. To see which are on, run `preci add`.",
            parts::names()
        );
        1
    })
}

/// `preci add` without a name: every part, on or off, on one line each.
fn list_parts() -> i32 {
    let now = match install_ctx().and_then(|ctx| Ok(look(&ctx)?)) {
        Ok(now) => now,
        Err(e) => return show(&failed(e)),
    };
    println!("preci runs your checks without any of these. Add what you want:\n");
    for part in &now.parts {
        let on = if part.on { "on" } else { "off" };
        println!("  {on:<4} {:<9} {}", part.def.name, part.def.description);
    }
    println!(
        "\nAdd one with `preci add <name>` and take it out with `preci remove <name>`. For details, run `preci status`."
    );
    0
}

pub fn add(args: AddArgs) -> i32 {
    let Some(name) = &args.part else {
        return list_parts();
    };
    let part = match find_part("add", name) {
        Ok(p) => p,
        Err(code) => return code,
    };
    if args.project && part.name != "claude" {
        eprintln!(
            "preci: --project only applies to `preci add claude`. Run `preci add {}` without it.",
            part.name
        );
        return 1;
    }
    if part.name == "shared" {
        return show(&repo_parts::add_shared(args.value.as_deref(), args.dry_run));
    }
    if args.value.is_some() {
        eprintln!(
            "preci: `preci add {}` takes no other name. Run it without one: `preci add {}`.",
            part.name, part.name
        );
        return 1;
    }
    show(&part.add(AddOpts {
        dry_run: args.dry_run,
        project: args.project,
        keep_changed: false,
    }))
}

pub fn remove_cmd(args: RemoveArgs) -> i32 {
    let Some(name) = args.part.filter(|_| !args.agent) else {
        return super::agent_setup::remove(&args.parts, args.yes);
    };
    match find_part("remove", &name) {
        Ok(part) => show(&part.remove(args.dry_run)),
        Err(code) => code,
    }
}

fn dry_run_note(add_cmd: &str) -> String {
    format!("preci: dry run, nothing was changed. Run `{add_cmd}` to install.")
}

/// About a project install, whose files call preci by its name.
pub(crate) const NOT_ON_PATH: &str = "`preci` is not on your PATH, so the hooks of this project do nothing here. Add the folder of the preci program to PATH, then start Claude Code again.";
pub(crate) const CODEX_STEP: &str = "Codex: open Codex and run /hooks to review and trust preci's hooks. It runs them only after that.";
pub(crate) const SIGNOFF_STEP: &str = "Signoff: your CI workflow needs a small snippet to skip commits preci verified. Print it with `preci signoff`.";

// ---------------------------------------------------------------------------------------------
// claude, codex, git-hook

pub(crate) fn add_codex(opts: AddOpts) -> PartOutcome {
    let result = install_ctx().and_then(|ctx| Ok(install(&CodexPart::new(), &ctx, opts)?));
    match result {
        Ok(changes) => {
            let mut out = done(Status::Installed, changes);
            if opts.dry_run {
                out.message = dry_run_note("preci add codex");
            } else {
                out.message = "preci: Codex is set up. Codex runs a new hook only after you trust it: open Codex and run /hooks to review and trust preci's hooks. Undo it any time with `preci remove codex`.".into();
                out.next_steps.push(CODEX_STEP.into());
            }
            out
        }
        Err(e) => failed(e),
    }
}

fn add_beta(part: &dyn Part, agent: &str, opts: AddOpts) -> PartOutcome {
    let name = part.name();
    match install_ctx().and_then(|ctx| Ok(install(part, &ctx, opts)?)) {
        Ok(changes) => {
            let mut out = done(Status::Installed, changes);
            out.message = if opts.dry_run {
                dry_run_note(&format!("preci add {name}"))
            } else {
                format!(
                    "preci: {agent} is set up (beta: not yet tried in a real {agent} session). Undo it any time with `preci remove {name}`."
                )
            };
            out
        }
        Err(e) => failed(e),
    }
}

pub(crate) fn add_copilot(opts: AddOpts) -> PartOutcome {
    add_beta(&CopilotPart::new(), "Copilot CLI", opts)
}

pub(crate) fn add_cursor(opts: AddOpts) -> PartOutcome {
    add_beta(&CursorPart::new(), "Cursor", opts)
}

pub(crate) fn remove_copilot(dry_run: bool) -> PartOutcome {
    remove_part("copilot", "Copilot CLI integration is", dry_run)
}

pub(crate) fn remove_cursor(dry_run: bool) -> PartOutcome {
    remove_part("cursor", "Cursor integration is", dry_run)
}

pub(crate) fn add_memory(opts: AddOpts) -> PartOutcome {
    let part = MemoryPart::default().config_dir(config_dir_var());
    if !part.detect() {
        let reason = "Claude Code was not found, and only it lets preci start its commands safely";
        let mut out = PartOutcome::new(Status::NotInstalled {
            reason: reason.into(),
            fix: "preci add memory".into(),
        });
        out.message = format!(
            "preci: {reason}. With another agent, start a build yourself with `preci -- <command>`. Once Claude Code is installed, run `preci add memory`."
        );
        return out;
    }
    match install_ctx().and_then(|ctx| Ok(install(&part, &ctx, opts)?)) {
        Ok(changes) => {
            let mut out = done(Status::Installed, changes);
            out.message = if opts.dry_run {
                dry_run_note("preci add memory")
            } else {
                "preci: Claude Code now starts plain builds and tests with `preci --`. Undo it any time with `preci remove memory`.".into()
            };
            out
        }
        Err(e) => failed(e),
    }
}

fn like(name: &str) -> &'static claude_like::Like {
    claude_like::by_name(name).expect("every one of these parts is in the table")
}

pub(crate) fn add_like(name: &str, opts: AddOpts) -> PartOutcome {
    let like = like(name);
    add_beta(&LikePart::new(like), like.title, opts)
}

pub(crate) fn remove_like(name: &str, dry_run: bool) -> PartOutcome {
    let like = like(name);
    remove_part(
        like.name,
        &format!("The integration with {} is", like.title),
        dry_run,
    )
}

pub(crate) fn add_skill(opts: AddOpts) -> PartOutcome {
    match install_ctx().and_then(|ctx| Ok(install(&SkillPart, &ctx, opts)?)) {
        Ok(changes) => {
            let mut out = done(Status::Installed, changes);
            out.message = if opts.dry_run {
                dry_run_note("preci add skill")
            } else {
                format!(
                    "preci: the skill is in ~/.agents/skills, where Codex, Copilot CLI, Gemini CLI, OpenCode and others read it. For an agent that reads no skills, put this into AGENTS.md of the repo:\n\n{AGENTS_MD}\npreci does not edit that file. Undo the skill any time with `preci remove skill`."
                )
            };
            out
        }
        Err(e) => failed(e),
    }
}

pub(crate) fn remove_memory(dry_run: bool) -> PartOutcome {
    remove_part("memory", "The hook for safe builds is", dry_run)
}

pub(crate) fn remove_skill(dry_run: bool) -> PartOutcome {
    remove_part("skill", "The skill in ~/.agents/skills is", dry_run)
}

pub(crate) fn add_git_hook(opts: AddOpts) -> PartOutcome {
    let result = install_ctx().and_then(|ctx| {
        let part = GitHookPart::new();
        if let Some(wired) = part.wired(&ctx)?
            && program_exists(&wired.program)
        {
            let mut out = PartOutcome::new(Status::AlreadyInstalled);
            out.message = format!(
                "preci: the pre-push hook is already wired by hand in {}, so there is nothing to add. To undo it, delete that line.",
                preci_core::paths::shown(&wired.file)
            );
            return Ok(Err(out));
        }
        if let Some(advice) = part.advice(&ctx)? {
            return Ok(Err(owned_by_another_tool(&advice)));
        }
        Ok(Ok(install(&part, &ctx, opts)?))
    });
    match result {
        Ok(Err(out)) => out,
        Ok(Ok(changes)) => {
            let mut out = done(Status::Installed, changes);
            out.message = if opts.dry_run {
                dry_run_note("preci add git-hook")
            } else {
                "preci: the pre-push hook is installed. Undo it any time with `preci remove git-hook`.".into()
            };
            out
        }
        Err(e) => failed(e),
    }
}

/// Another hook manager owns the pre-push hook: preci wrote nothing and says how to add it there.
fn owned_by_another_tool(advice: &Advice) -> PartOutcome {
    let mut out = PartOutcome::new(Status::NotInstalled {
        reason: format!(
            "{} owns the pre-push hook, so preci did not write one",
            advice.manager
        ),
        fix: "preci add git-hook".into(),
    });
    out.message = advice.to_string();
    out.detail = advice.to_string();
    out
}

pub(crate) fn add_claude(opts: AddOpts) -> PartOutcome {
    let mut cli_missing = false;
    let result = install_ctx().and_then(|ctx| {
        let mut part = ClaudePart::new(opts.project).config_dir(config_dir_var());
        // Without the `claude` CLI there is no MCP registration to make. Hooks and the skill
        // are plain files and still install; `preci remove claude` undoes exactly what was done.
        cli_missing = !part.cli_found();
        if cli_missing {
            part = part.mcp(false);
        }
        Ok(install(&part, &ctx, opts)?)
    });
    let mut out = match result {
        Ok(changes) => {
            let mut out = done(Status::Installed, changes);
            if cli_missing {
                out.status = Status::NotInstalled {
                    reason: "the `claude` command was not found, so the MCP server was not registered (the hooks and skill were written)".into(),
                    fix: "preci add claude".into(),
                };
            }
            out.message = if opts.dry_run {
                dry_run_note("preci add claude")
            } else {
                "preci: Claude Code is set up. Undo it any time with `preci remove claude`.".into()
            };
            out
        }
        Err(e) => failed(e),
    };
    if opts.project && !ClaudePart::name_on_path() {
        out.notes.push(format!("preci: {NOT_ON_PATH}"));
    }
    if cli_missing {
        out.notes.push("preci: Claude Code CLI not found, so the MCP server was not registered. Install it, then run: preci add claude".into());
    }
    out
}

/// Undo one part for the user and this repo. What it installed in other repos stays, and the
/// result says so; so does anything of it that could not be taken out here. `what` starts the
/// closing sentence, with its verb.
fn remove_part(part: &'static str, what: &str, dry_run: bool) -> PartOutcome {
    let result = install_ctx().and_then(|ctx| {
        let here =
            |e: &preci_agents::ManifestEntry| !matches!(place_of(e, &ctx), Place::Other(_) | Place::Gone(_));
        let before = look(&ctx)?;
        let others = &before.part(part).other_repos;
        let opts = RemoveOpts {
            dry_run,
            only: Some(&here),
            planned: planned(part, false, &ctx),
        };
        let mut changes = match remove_in(part, &ctx, &opts) {
            Err(Error::NothingInstalled { .. }) if !others.is_empty() => {
                anyhow::bail!(
                    "{part} is not installed here. It is installed in {}. Go there and run `preci remove {part}`.",
                    install_state::list(others)
                );
            }
            Err(Error::NothingInstalled { .. }) if before.part(part).on => {
                anyhow::bail!(
                    "preci did not install {part} here ({}), so it leaves it alone. Look at that file, then run `preci status`.",
                    before.part(part).notes.join("; ")
                );
            }
            other => other?,
        };
        if !others.is_empty() {
            changes.notes.push(format!(
                "preci: {part} is still installed in {}. Run `preci remove {part}` there to remove it.",
                install_state::list(others)
            ));
        }
        if !dry_run {
            let left = look(&ctx)?;
            let left = left.part(part);
            // A changed file that stays already has its own note.
            if left.on && changes.notes.is_empty() {
                for p in &left.problems {
                    changes.notes.push(format!("preci: still there — {}.", p.message));
                }
            }
        }
        Ok(changes)
    });
    match result {
        Ok(changes) => {
            let mut out = PartOutcome::removed(&changes.diffs, dry_run);
            out.notes = changes.notes;
            out.message = if dry_run {
                format!(
                    "preci: dry run, nothing was changed. Run `preci remove {part}` to remove it."
                )
            } else {
                format!("preci: {what} removed. Add it back with `preci add {part}`.")
            };
            out
        }
        Err(e) => failed(e),
    }
}

pub(crate) fn remove_codex(dry_run: bool) -> PartOutcome {
    remove_part("codex", "Codex integration is", dry_run)
}

pub(crate) fn remove_git_hook(dry_run: bool) -> PartOutcome {
    remove_part("git-hook", "The git pre-push hook is", dry_run)
}

pub(crate) fn remove_claude(dry_run: bool) -> PartOutcome {
    remove_part("claude", "Claude Code integration is", dry_run)
}

// ---------------------------------------------------------------------------------------------
// mcp

pub(crate) fn add_mcp(opts: AddOpts) -> PartOutcome {
    let result = install_ctx().and_then(|ctx| {
        let part = McpPart::detected().claude_config_dir(config_dir_var());
        if part.targets().is_empty() {
            return Ok(None);
        }
        Ok(Some(install(&part, &ctx, opts)?))
    });
    match result {
        Ok(None) => {
            let mut out = PartOutcome::new(Status::NotInstalled {
                reason: "neither Claude Code nor Codex was found, so there is nothing to register the search tools in".into(),
                fix: "preci add mcp".into(),
            });
            out.message = "preci: neither Claude Code nor Codex was found, so there is nothing to register the search tools in. Install one of them, then run `preci add mcp`.".into();
            out
        }
        Ok(Some(changes)) => {
            let mut out = done(Status::Installed, changes);
            out.message = if opts.dry_run {
                dry_run_note("preci add mcp")
            } else {
                "preci: the search tools are registered (no hooks were added). Undo it any time with `preci remove mcp`.".into()
            };
            out
        }
        Err(e) => failed(e),
    }
}

pub(crate) fn remove_mcp(dry_run: bool) -> PartOutcome {
    // `claude` and `codex` register the same server. If only they hold the registration,
    // there is nothing of `mcp`'s own to remove, and removing it would break them.
    let shared = install_ctx()
        .and_then(|ctx| Ok(look(&ctx)?))
        .is_ok_and(|now| {
            let holds = |part: &str| {
                now.manifest
                    .entries
                    .iter()
                    .any(|e| e.part == part && e.edit.preci_id.ends_with(".mcp"))
            };
            !holds("mcp")
                && ["claude", "codex", "copilot", "cursor"]
                    .into_iter()
                    .any(holds)
                && now.part("mcp").on
        });
    if shared {
        let mut out = PartOutcome::new(Status::NotInstalled {
            reason: "the search tools were registered by `preci add claude` or `preci add codex`"
                .into(),
            fix: "preci remove claude".into(),
        });
        out.message = "preci: the search tools were registered by `preci add claude` or `preci add codex`, so they go when you remove those. Run `preci remove claude` or `preci remove codex`.".into();
        return out;
    }
    remove_part("mcp", "The search tools are", dry_run)
}

// ---------------------------------------------------------------------------------------------
// signoff

pub(crate) fn add_signoff(opts: AddOpts) -> PartOutcome {
    let result = install_ctx().and_then(|ctx| Ok(install(&SignoffPart, &ctx, opts)?));
    match result {
        Ok(changes) => {
            let mut out = done(Status::Installed, changes);
            let tail = if opts.dry_run {
                dry_run_note("preci add signoff")
            } else {
                out.next_steps.push(SIGNOFF_STEP.into());
                "\npreci: signoff is on. Undo it any time with `preci remove signoff`.".into()
            };
            // The workflow snippet, then the closing line, printed as one block.
            out.message = format!("{}{tail}", add_text());
            out
        }
        Err(e) => failed(e),
    }
}

pub(crate) fn remove_signoff(dry_run: bool) -> PartOutcome {
    // Switched on by hand in the settings file: there is no record to undo, so switch it off.
    let by_hand = install_ctx().and_then(|ctx| {
        let now = look(&ctx)?;
        let recorded = now.manifest.entries.iter().any(|e| e.part == "signoff");
        if recorded || !now.part("signoff").on {
            return Ok(None);
        }
        Ok(Some(set_switch(
            &ctx.config_dir,
            "signoff",
            false,
            dry_run,
        )?))
    });
    match by_hand {
        Ok(None) => remove_part("signoff", "Signoff is", dry_run),
        Ok(Some(diff)) => {
            let mut out = PartOutcome::removed([&diff], dry_run);
            out.message = if dry_run {
                "preci: dry run, nothing was changed. Run `preci remove signoff` to turn it off."
                    .into()
            } else {
                "preci: signoff is off. Turn it back on with `preci add signoff`.".into()
            };
            out
        }
        Err(e) => failed(e),
    }
}

// ---------------------------------------------------------------------------------------------
// guard and flaky: on by default, so "add" removes the off switch and "remove" sets it

/// `preci add guard` / `preci add flaky`: delete the "off" switch. One that someone wrote by
/// hand is set to on instead, because the rest of that file is theirs.
fn turn_on(off: FlagOffPart, part: &'static str, what: &str, opts: AddOpts) -> PartOutcome {
    let result = install_ctx().and_then(|ctx| {
        if let (_, Some(problem)) = load_checked(&ctx.config_dir) {
            anyhow::bail!("{problem}");
        }
        let was_on = look(&ctx)?.part(part).on;
        let undo = RemoveOpts {
            dry_run: opts.dry_run,
            ..RemoveOpts::default()
        };
        let mut changes = match remove_in(off.name_str(), &ctx, &undo) {
            Ok(changes) => changes,
            Err(Error::NothingInstalled { .. }) if was_on => return Ok(None),
            Err(Error::NothingInstalled { .. }) => Changes::default(),
            Err(e) => return Err(e.into()),
        };
        let still_off = if opts.dry_run {
            changes.diffs.is_empty() && !was_on
        } else {
            !look(&ctx)?.part(part).on
        };
        if still_off {
            let diff = set_switch(&ctx.config_dir, part, true, opts.dry_run)?;
            changes.diffs.push(diff);
        }
        Ok(Some(changes))
    });
    match result {
        Ok(Some(changes)) => {
            let mut out = done(Status::Installed, changes);
            out.message = if opts.dry_run {
                format!(
                    "preci: dry run, nothing was changed. Run `preci add {part}` to turn {what} on."
                )
            } else {
                format!("preci: {what} is on. Turn it off with `preci remove {part}`.")
            };
            out
        }
        Ok(None) => {
            let mut out = PartOutcome::new(Status::AlreadyInstalled);
            out.message =
                format!("preci: {what} is already on. Turn it off with `preci remove {part}`.");
            out
        }
        Err(e) => failed(e),
    }
}

/// `preci remove guard` / `preci remove flaky`: write the "off" switch.
fn turn_off(off: FlagOffPart, part: &str, what: &str, dry_run: bool) -> PartOutcome {
    let opts = AddOpts {
        dry_run,
        ..AddOpts::default()
    };
    match install_ctx().and_then(|ctx| Ok(install(&off, &ctx, opts)?)) {
        Ok(changes) => {
            let mut out = PartOutcome::removed(&changes.diffs, dry_run);
            out.notes = changes.notes;
            out.message = if dry_run {
                format!(
                    "preci: dry run, nothing was changed. Run `preci remove {part}` to turn {what} off."
                )
            } else {
                format!("preci: {what} is off. Turn it back on with `preci add {part}`.")
            };
            out
        }
        Err(e) => failed(e),
    }
}

pub(crate) fn add_guard(opts: AddOpts) -> PartOutcome {
    turn_on(FlagOffPart::guard(), "guard", "the test guard", opts)
}

pub(crate) fn remove_guard(dry_run: bool) -> PartOutcome {
    turn_off(FlagOffPart::guard(), "guard", "the test guard", dry_run)
}

pub(crate) fn add_flaky(opts: AddOpts) -> PartOutcome {
    turn_on(FlagOffPart::flaky(), "flaky", "flaky-test tracking", opts)
}

pub(crate) fn remove_flaky(dry_run: bool) -> PartOutcome {
    let mut out = turn_off(
        FlagOffPart::flaky(),
        "flaky",
        "flaky-test tracking",
        dry_run,
    );
    if out.status != Status::Removed {
        return out;
    }
    if dry_run {
        out.message
            .push_str(" That also deletes the test history of this repo.");
        return out;
    }
    match forget_flaky() {
        Ok(true) => out
            .message
            .push_str(" The test history of this repo is deleted, too."),
        Ok(false) => {}
        Err(e) => {
            return failed(e.context("flaky-test tracking is off, but its history is still there"));
        }
    }
    out
}

/// Delete what flaky-test tracking kept about this repo. False when there is nothing.
fn forget_flaky() -> anyhow::Result<bool> {
    let Some(repo) = super::open_repo()? else {
        return Ok(false);
    };
    let index = preci_core::paths::PreciPaths::for_repo(&repo).index_db;
    if !index.is_file() {
        return Ok(false);
    }
    preci_flaky::History::open(&index)?.delete()?;
    Ok(true)
}
