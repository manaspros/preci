//! `preci doctor`: check the install, say what is wrong in one line each, and give the command
//! that fixes it. `--fix` runs the fixes that are safe and reversible.

use preci_core::proc::Held;
use std::path::{Path, PathBuf};

use clap::Args;
use preci_agents::{Manifest, Part as _, config_dir, forget};
use preci_client::{BundleState, ClientError};
use preci_core::config::{Config, Mode, Trigger, Where};
use preci_core::git::Repo;
use preci_core::paths::PreciPaths;
use preci_core::paths::shown;
use serde_json::json;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::store::{fail, print_json};
use crate::install_state::{Installed, Place, Repair, look, place_of};
use crate::parts::{self, AddOpts};

#[derive(Args, Debug)]
pub struct DoctorArgs {
    /// Put back what went missing for you or this repo, and forget repos that were deleted. Files
    /// you changed are left alone.
    #[arg(long)]
    pub fix: bool,
    /// Print the findings as JSON.
    #[arg(long)]
    pub json: bool,
    /// For coding agents: the findings as JSON, with the one command to run next.
    #[arg(long)]
    pub agent: bool,
}

/// The oldest git preci works with.
const MIN_GIT: (u32, u32) = (2, 30);

/// A hook error newer than this counts as a problem; older ones are shown but not failed.
const RECENT_ERROR_DAYS: i64 = 7;

/// How many hook-error lines to show.
const TAIL_LINES: usize = 5;

#[derive(Debug, Clone)]
struct Finding {
    check: &'static str,
    ok: bool,
    message: String,
    fix: Option<String>,
    repair: Option<Repair>,
    /// Extra lines shown under the finding (the hook error tail).
    detail: Vec<String>,
    /// Nothing runs the checks on a push here.
    unchecked: bool,
    /// Shown instead of `✓` for a line that is information or skipped, not a pass.
    mark: Option<&'static str>,
}

impl Finding {
    fn ok(check: &'static str, message: impl Into<String>) -> Finding {
        Finding {
            check,
            ok: true,
            message: message.into(),
            fix: None,
            repair: None,
            detail: vec![],
            unchecked: false,
            mark: None,
        }
    }

    fn bad(check: &'static str, message: impl Into<String>, fix: impl Into<String>) -> Finding {
        Finding {
            check,
            ok: false,
            message: message.into(),
            fix: Some(fix.into()),
            repair: None,
            detail: vec![],
            unchecked: false,
            mark: None,
        }
    }

    /// A line that is information only: it never counts as a problem.
    fn info(check: &'static str, message: impl Into<String>) -> Finding {
        Finding {
            mark: Some("·"),
            ..Finding::ok(check, message)
        }
    }

    /// A check that was not run here.
    fn skipped(check: &'static str, message: impl Into<String>) -> Finding {
        Finding {
            mark: Some("-"),
            ..Finding::ok(check, message)
        }
    }

    fn line(&self) -> String {
        if let (Some(mark), true) = (self.mark, self.ok) {
            return format!("{mark} {}", self.message);
        }
        match (&self.fix, self.ok) {
            (Some(fix), false) => format!("✗ {} — fix: {fix}", self.message),
            (_, false) => format!("✗ {}", self.message),
            _ => format!("✓ {}", self.message),
        }
    }
}

pub fn doctor(args: DoctorArgs) -> i32 {
    let as_json = args.json || args.agent;
    if as_json && args.fix {
        return fail(
            "`--json` and `--fix` cannot be used together, because fixing prints its own progress. Run `preci doctor --fix`, then `preci doctor --json`.",
        );
    }
    let repo = super::open_repo().ok().flatten();
    let git_version = git_version();
    let mut findings = check_all(repo.as_ref(), &git_version);

    if as_json {
        let ok = findings.iter().all(|f| f.ok);
        let list: Vec<_> = findings
            .iter()
            .map(|f| {
                json!({
                    "check": f.check,
                    "ok": f.ok,
                    "message": f.message,
                    "fix": f.fix,
                    "detail": f.detail,
                })
            })
            .collect();
        // One that preci can put back itself goes first.
        let bad = || findings.iter().filter(|f| !f.ok);
        let next = if bad().any(|f| f.repair.is_some()) {
            Some("preci doctor --fix".to_string())
        } else {
            bad().find_map(|f| f.fix.clone())
        };
        print_json(&json!({"ok": ok, "findings": list, "next": next}));
        return i32::from(!ok);
    }

    println!("preci doctor\n");
    print_findings(&findings);

    if args.fix {
        let repairs: Vec<Repair> = {
            let mut r: Vec<Repair> = findings
                .iter()
                .filter(|f| !f.ok)
                .filter_map(|f| f.repair.clone())
                .collect();
            let mut once: Vec<Repair> = vec![];
            for repair in r.drain(..) {
                if !once.contains(&repair) {
                    once.push(repair);
                }
            }
            once
        };
        if repairs.is_empty() {
            if findings.iter().any(|f| !f.ok) {
                println!(
                    "\n--fix only puts back what went missing for you or this repo. The rest needs you: run the `fix:` commands above."
                );
            }
        } else {
            println!();
            for repair in &repairs {
                match repair {
                    Repair::Add { part, project } => add_again(part, *project),
                    Repair::Forget => forget_deleted(),
                }
            }
            println!("\nChecking again:\n");
            findings = check_all(repo.as_ref(), &git_version);
            print_findings(&findings);
        }
    }

    println!();
    if findings.iter().all(|f| f.ok) {
        if findings.iter().any(|f| f.check == "config" && f.unchecked) {
            println!(
                "✓ No problems found, but nothing checks your pushes yet. Set it up with `preci setup`."
            );
        } else {
            println!("✓ Everything looks fine. See what is wired with `preci status`.");
        }
        0
    } else {
        let n = findings.iter().filter(|f| !f.ok).count();
        let s = if n == 1 { "" } else { "s" };
        if args.fix {
            println!("{n} problem{s} left. Run the `fix:` commands above, then `preci doctor`.");
        } else {
            println!(
                "{n} problem{s} found. Run `preci doctor --fix` to fix what is safe to fix, or the `fix:` commands above."
            );
        }
        1
    }
}

fn add_again(part: &'static str, project: bool) {
    let flag = if project { " --project" } else { "" };
    println!("Fixing: preci add {part}{flag}");
    if let Some(def) = parts::by_name(part) {
        let code = super::add::show(&def.add(AddOpts {
            dry_run: false,
            project,
            keep_changed: true,
        }));
        if code != 0 {
            println!("  preci add {part} did not finish (exit code {code}).");
        }
    }
}

/// Drop the records of folders that no longer exist, naming each.
fn forget_deleted() {
    let result = super::add::install_ctx().and_then(|ctx| {
        let mut gone: Vec<PathBuf> = vec![];
        for e in Manifest::load(&ctx.config_dir)?.entries {
            if let Place::Gone(dir) = place_of(&e, &ctx)
                && !gone.contains(&dir)
            {
                gone.push(dir);
            }
        }
        forget(&ctx, &|e| matches!(place_of(e, &ctx), Place::Gone(_)))?;
        Ok(gone)
    });
    match result {
        Ok(gone) => {
            for dir in gone {
                println!(
                    "Dropped the record for {}: it no longer exists.",
                    shown(&dir)
                );
            }
        }
        Err(e) => println!("  the old records could not be dropped: {e:#}"),
    }
}

fn print_findings(findings: &[Finding]) {
    for f in findings {
        println!("{}", f.line());
        for d in &f.detail {
            println!("    {d}");
        }
    }
}

fn check_all(repo: Option<&Repo>, git: &GitVersion) -> Vec<Finding> {
    let config = config_dir();
    let mut out = vec![check_path()];
    out.extend(repo.and_then(check_other_preci));
    let now = match super::add::install_ctx() {
        Ok(ctx) => match look(&ctx) {
            Ok(now) => Some(now),
            Err(e) => {
                let path = Manifest::path(&ctx.config_dir);
                out.push(Finding::bad("manifest", e.to_string(), move_aside(&path)));
                None
            }
        },
        Err(e) => {
            out.push(Finding::bad(
                "manifest",
                format!("preci cannot tell what is installed: {e:#}"),
                "set HOME and XDG_CONFIG_HOME (USERPROFILE and APPDATA on Windows), then run `preci doctor`",
            ));
            None
        }
    };
    if let Some(now) = &now {
        out.extend(check_installed(now));
    }
    let set_up = |part: &str| now.as_ref().is_some_and(|n| n.part(part).on);
    out.push(check_cli(
        "claude",
        "Claude Code",
        preci_agents::claude::ClaudePart::new(false).cli_found(),
        set_up("claude"),
        "npm install -g @anthropic-ai/claude-code",
    ));
    out.push(check_cli(
        "codex",
        "Codex",
        preci_agents::codex::CodexPart::new().detect(),
        set_up("codex"),
        "npm install -g @openai/codex",
    ));
    if let Some(now) = &now {
        out.extend(check_mcp(now));
    }
    out.push(check_git(git));
    out.push(check_config(repo, now.as_ref()));
    out.extend(repo.map(check_org).unwrap_or_default());
    out.extend(repo.map(check_shared).unwrap_or_default());
    out.extend(repo.and_then(|repo| check_hosted(repo, now.as_ref())));
    out.extend(repo.and_then(check_marks));
    out.extend(check_state(repo));
    out.push(check_settings(config.as_deref()));
    out
}

// ---------------------------------------------------------------------------------------------
// preci on PATH

/// How a program can be called in a folder.
fn file_names(program: &str) -> Vec<String> {
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .map(str::to_string)
            .collect()
    } else {
        vec![String::new()]
    };
    exts.iter().map(|ext| format!("{program}{ext}")).collect()
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let names = file_names(program);
    std::env::split_paths(&path)
        .find_map(|dir| names.iter().map(|n| dir.join(n)).find(|p| p.is_file()))
}

/// A program in the repo that somebody can start who types `preci` there. cmd looks in the current
/// folder first, and other shells do when the `PATH` says so.
fn check_other_preci(repo: &Repo) -> Option<Finding> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let here =
        |dir: PathBuf| dir.as_os_str().is_empty() || dir == Path::new(".") || dir == repo.root;
    if !cfg!(windows) && !std::env::split_paths(&path).any(here) {
        return None;
    }
    let mut files = file_names("preci").into_iter().map(|n| repo.root.join(n));
    let file = files.find(|p| p.is_file())?;
    Some(Finding::bad(
        "path",
        format!(
            "{} is a program in this repo, and typing `preci` here can start it instead of the installed one. The hooks of Claude Code don't start it",
            shown(&file)
        ),
        format!("find out who added it, then: {}", remove_file_cmd(&file)),
    ))
}

fn check_path() -> Finding {
    if let Some(found) = find_on_path("preci") {
        return Finding::ok("path", format!("preci is on your PATH ({})", shown(&found)));
    }
    let dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    let fix = if cfg!(windows) {
        format!(
            "[Environment]::SetEnvironmentVariable('Path', [Environment]::GetEnvironmentVariable('Path','User') + ';{}', 'User')",
            shown(&dir)
        )
    } else {
        format!("export PATH=\"{}:$PATH\"", shown(&dir))
    };
    Finding::bad(
        "path",
        "preci is not on your PATH, so typing `preci` in a new terminal will not find it (agent hooks still work: they call it by full path)",
        fix,
    )
}

// ---------------------------------------------------------------------------------------------
// the install manifest

fn move_aside(path: &Path) -> String {
    if cfg!(windows) {
        format!(
            "Rename-Item -LiteralPath \"{}\" -NewName \"{}.bak\"",
            shown(path),
            path.file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
        )
    } else {
        format!("mv \"{}\" \"{}.bak\"", shown(path), shown(path))
    }
}

fn remove_file_cmd(path: &Path) -> String {
    if cfg!(windows) {
        format!("Remove-Item -LiteralPath \"{}\"", shown(path))
    } else {
        format!("rm \"{}\"", shown(path))
    }
}

/// One finding per problem, or one line saying all is in place, then what is good to know.
fn check_installed(now: &Installed) -> Vec<Finding> {
    let mut out: Vec<Finding> = now
        .problems()
        .map(|p| {
            // The registration has its own line further down in a healthy install.
            let check = if p.direct { "mcp" } else { "manifest" };
            let mut f = Finding::bad(check, p.message.clone(), p.fix.clone());
            f.repair = p.repair.clone();
            f
        })
        .collect();
    if out.iter().all(|f| f.check != "manifest") {
        let n = now.in_place;
        if n > 0 {
            let word = if n == 1 { "entry" } else { "entries" };
            out.push(Finding::ok(
                "manifest",
                format!("everything preci installed is still in place ({n} {word})"),
            ));
        } else if !now.anything() && out.is_empty() {
            out.push(Finding::ok(
                "manifest",
                "nothing is installed yet (`preci` or `preci add claude` sets it up)",
            ));
        }
    }
    let notes = now.parts.iter().flat_map(|p| &p.notes);
    out.extend(notes.map(|n| Finding::info("manifest", n.clone())));
    out
}

// ---------------------------------------------------------------------------------------------
// agent CLIs, MCP

fn check_cli(check: &'static str, name: &str, found: bool, set_up: bool, install: &str) -> Finding {
    match (found, set_up) {
        (true, _) => Finding::ok(check, format!("{name} is installed")),
        (false, false) => Finding::ok(
            check,
            format!("{name} is not installed (only needed if you use it with preci)"),
        ),
        (false, true) => Finding::bad(
            check,
            format!("preci is set up for {name}, but the command was not found on your PATH"),
            install,
        ),
    }
}

/// MCP is optional: not being registered is information, never a problem. A registration that is
/// on record and gone has its own finding, so there is nothing to add here.
fn check_mcp(now: &Installed) -> Option<Finding> {
    if now.problems().any(|p| p.direct) {
        return None;
    }
    Some(if now.mcp_unchecked {
        Finding::info(
            "mcp",
            "the preci search tools (MCP) are recorded, not checked: Claude Code's config file could not be read",
        )
    } else if now.part("mcp").on {
        Finding::ok("mcp", "the preci search tools (MCP) are registered")
    } else {
        Finding::info(
            "mcp",
            "search tools not registered (optional) — add: preci add mcp",
        )
    })
}

// ---------------------------------------------------------------------------------------------
// git

#[derive(Debug)]
enum GitVersion {
    Found { text: String, version: (u32, u32) },
    Unreadable(String),
    Missing,
}

/// Ask `git --version`, once.
fn git_version() -> GitVersion {
    let out = match preci_core::proc::command("git")
        .arg("--version")
        .held_output(preci_core::proc::Input::Nothing)
    {
        Ok(o) => o,
        Err(_) => return GitVersion::Missing,
    };
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    match parse_git_version(&text) {
        Some(version) => GitVersion::Found { text, version },
        None => GitVersion::Unreadable(text),
    }
}

/// `git version 2.43.0.windows.1` → `(2, 43)`.
fn parse_git_version(text: &str) -> Option<(u32, u32)> {
    let rest = text.strip_prefix("git version ")?;
    let mut nums = rest.split(|c: char| !c.is_ascii_digit());
    let major = nums.next()?.parse().ok()?;
    let minor = nums.next()?.parse().ok()?;
    Some((major, minor))
}

fn check_git(git: &GitVersion) -> Finding {
    let update = "install a newer git from https://git-scm.com/downloads, then run `preci doctor`";
    match git {
        GitVersion::Missing => Finding::bad(
            "git",
            "git was not found on your PATH, and preci needs git 2.30 or newer",
            update,
        ),
        GitVersion::Unreadable(t) => Finding::bad(
            "git",
            format!(
                "preci could not read the version from `git --version` (it printed `{t}`), and needs git 2.30 or newer"
            ),
            update,
        ),
        GitVersion::Found { text, version } if *version < MIN_GIT => {
            Finding::bad("git", format!("{text} is older than 2.30"), update)
        }
        GitVersion::Found { text, .. } => {
            Finding::ok("git", format!("{text} (2.30 or newer is needed)"))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// the checks and what blocks

/// What happens to a push here: which hook runs the checks, on what, and what then blocks.
fn describe_push(config: &Config, now: Option<&Installed>) -> (String, bool) {
    let works = |part: &str| now.is_some_and(|n| n.part(part).works);
    let guard_on = now.is_none_or(|n| n.part("guard").on);
    let agents = ["claude", "codex", "copilot", "cursor"]
        .into_iter()
        .chain(preci_agents::claude_like::ALL.iter().map(|like| like.name))
        .any(works);
    let on = |t: Trigger| config.triggers.contains(&t);
    let push = on(Trigger::Push) && (agents || works("git-hook"));
    let pr = on(Trigger::Pr) && agents;
    let guard_off = if guard_on {
        ""
    } else {
        "; the test guard is off"
    };
    let effect = match config.mode {
        Mode::Block if !guard_on => "a failing check blocks the push",
        Mode::Warn if !guard_on => "nothing blocks the push: failing checks only warn",
        _ => crate::output::describe_settings(config.mode, config.guard),
    };
    let text = if push {
        format!("{effect}{guard_off}")
    } else if pr {
        let pr_effect = if config.mode == Mode::Block {
            "a failing check blocks opening a PR"
        } else {
            "opening a PR is, and nothing blocks it"
        };
        format!("a push is not checked (`triggers` leaves it out); {pr_effect}{guard_off}")
    } else if agents || works("git-hook") {
        format!("the hook that is installed is not in `triggers`, so nothing runs them{guard_off}")
    } else {
        format!(
            "no hook is installed here, so a push is not checked (with one, {effect}{guard_off}) — add: preci setup"
        )
    };
    (text, push || pr)
}

fn check_config(repo: Option<&Repo>, now: Option<&Installed>) -> Finding {
    let Some(repo) = repo else {
        return Finding::skipped("config", "checks: skipped (not in a git repo)");
    };
    match crate::resolve::resolve(repo).map(|r| (r.config, r.no_policy)) {
        Ok((config, Some(missing))) if config.checks.is_empty() => Finding::bad(
            "config",
            "this repo has no checks of its own, and there is no org policy that says which ones count",
            missing.why,
        ),
        Ok((config, _)) if config.checks.is_empty() => Finding::info(
            "config",
            "no checks were found in this repo, so pushes are not checked — add some: preci init",
        ),
        Ok((config, _)) if config.checks.values().all(|c| c.r#where == Where::Remote) => Finding {
            unchecked: true,
            ..Finding::info(
                "config",
                "every check of this repo runs only in hosted CI, so pushes are not checked on this computer — see what can run here too: preci setup --agent",
            )
        },
        Ok((config, _)) => {
            let n = config.checks.len();
            let s = if n == 1 { "" } else { "s" };
            let from = if repo.root.join(".preci.yml").exists() {
                "from .preci.yml"
            } else {
                "detected automatically"
            };
            let (what, checked) = describe_push(&config, now);
            let message = format!("{n} check{s} {from}: {what}");
            if checked {
                Finding::ok("config", message)
            } else {
                Finding {
                    unchecked: true,
                    ..Finding::info("config", message)
                }
            }
        }
        Err(e) => Finding::bad(
            "config",
            format!("the checks could not be read, so preci cannot check a push ({e:#})"),
            "correct that file, then run `preci doctor`",
        ),
    }
}

// ---------------------------------------------------------------------------------------------
// the org server

/// Server, login, clock, policy and approvals. Nothing for a repo without an org.
fn check_org(repo: &Repo) -> Vec<Finding> {
    // A file that can't be read has its own finding above.
    let Ok(Some((org, _))) = crate::resolve::org_of(repo) else {
        return vec![];
    };
    let login = preci_client::login_state(&org.server);
    let mut out = Vec::new();
    match &login.session {
        Ok(()) => {
            out.push(Finding::ok(
                "org-server",
                format!("the org server {} answers", org.server),
            ));
            let until = login.expires_at.map_or_else(String::new, |at| {
                format!(" (until {})", super::login::day(at))
            });
            out.push(Finding::ok(
                "org-login",
                format!("this computer is logged in{until}"),
            ));
        }
        Err(ClientError::Unreachable) => out.push(Finding::bad(
            "org-server",
            format!(
                "the org server {} could not be reached, so results can't be verified",
                org.server
            ),
            "check your network or VPN, then run `preci doctor`",
        )),
        Err(ClientError::NotLoggedIn) => out.push(Finding::bad(
            "org-login",
            format!("this computer is not logged in to {}", org.server),
            "preci login",
        )),
        Err(e) => out.push(Finding::bad("org-login", e.to_string(), "preci login")),
    }
    if let Some(clock) = &login.clock {
        out.push(Finding::bad(
            "org-clock",
            clock.split(". ").next().unwrap_or(clock).to_string(),
            "set this computer's clock, then run `preci doctor`",
        ));
    }

    let current = preci_client::bundle_with_notes(&org, false);
    match current.state {
        BundleState::Fresh(b) | BundleState::Cached(b) => {
            let age = (OffsetDateTime::now_utc().unix_timestamp() - b.issued_at).max(0) / 86_400;
            out.push(Finding::ok(
                "org-policy",
                format!(
                    "org policy version {} is {} old and valid until {}",
                    b.version,
                    preci_core::report::count_of(usize::try_from(age).unwrap_or(0), "day"),
                    super::login::day(b.expires_at)
                ),
            ));
        }
        BundleState::Expired(b) => out.push(Finding::bad(
            "org-policy",
            format!(
                "org policy version {} expired on {}",
                b.version,
                super::login::day(b.expires_at)
            ),
            "ask an admin to release the policy again, then run `preci run`",
        )),
        // Without a login there is no policy either, and logging in fixes both.
        BundleState::None(_) if login.session.is_err() => {}
        BundleState::None(why) => out.push(Finding::bad(
            "org-policy",
            "there is no org policy this computer can use",
            why,
        )),
    }
    out.extend(approvals_and_notes(repo, "org-policy"));
    out
}

/// The central repo with shared checks: always looked at here, so that this is the way to get a
/// change at once.
fn check_shared(repo: &Repo) -> Vec<Finding> {
    let Ok(Some(name)) = crate::resolve::shared_of(repo) else {
        return vec![];
    };
    let shown = crate::shared::shown(&name);
    let mut out = Vec::new();
    match crate::shared::current_now(&name, repo).copy {
        Ok(copy) => out.push(Finding::ok(
            "shared-checks",
            format!(
                "the shared checks of {shown} are at version {}",
                copy.short()
            ),
        )),
        Err(why) => out.push(Finding::bad(
            "shared-checks",
            format!("this computer has no copy of the shared checks of {shown}, so they don't run"),
            why,
        )),
    }
    out.extend(approvals_and_notes(repo, "shared-checks"));
    out
}

fn approvals_and_notes(repo: &Repo, check: &'static str) -> Vec<Finding> {
    let mut out = Vec::new();
    if let Ok(r) = crate::resolve::resolve(repo) {
        if let Ok(Some(waiting)) = crate::trust::pending(repo, &r) {
            out.push(Finding::bad(
                "approval",
                format!(
                    "{} from {} wait for a person, so nothing runs",
                    preci_core::report::count_of(waiting.count(), "command"),
                    waiting.from()
                ),
                "preci approve policy",
            ));
        }
        out.extend(r.notes.iter().map(|n| Finding::info(check, n.clone())));
    }
    out
}

// ---------------------------------------------------------------------------------------------
// state dir, SQLite, hook errors

/// Only when a workflow asks which jobs passed here.
fn check_marks(repo: &Repo) -> Option<Finding> {
    let state = crate::hosted_mark::State::of(repo)?;
    Some(match crate::hosted_mark::may_mark(repo) {
        Ok(()) => Finding::info("hosted-skip", state.text()),
        Err(why) => Finding::skipped(
            "hosted-skip",
            format!("GitHub runs all jobs, because preci can't tell it what passed here: {why}"),
        ),
    })
}

/// Only when preci turned workflows off on GitHub.
fn check_hosted(repo: &Repo, now: Option<&Installed>) -> Option<Finding> {
    let off = super::hosted::Off::of(repo)?;
    let names = off.names().join(", ");
    if !now.is_some_and(|now| now.part("git-hook").works) {
        return Some(Finding::bad(
            "hosted",
            format!(
                "off on GitHub: {names}. The git hook doesn't work here either, so nothing checks a push from this computer"
            ),
            "preci add git-hook",
        ));
    }
    Some(match super::hosted::still_off(repo, &off) {
        Ok(true) => Finding::info(
            "hosted",
            format!(
                "off on GitHub: {names}. preci turned that off for everyone on {}. To take it back, run `preci hosted on`",
                off.repo
            ),
        ),
        Ok(false) => Finding::info(
            "hosted",
            format!(
                "someone turned a workflow on again that preci had turned off ({names}). To see which, run `preci hosted`"
            ),
        ),
        Err(why) => Finding::skipped(
            "hosted",
            format!(
                "off on GitHub: {names}, as far as preci knows. It could not ask GitHub: {why}"
            ),
        ),
    })
}

fn check_state(repo: Option<&Repo>) -> Vec<Finding> {
    let Some(repo) = repo else {
        let why = "skipped (not in a git repo)";
        return vec![
            Finding::skipped("state", format!("state folder: {why}")),
            Finding::skipped("sqlite", format!("run index: {why}")),
            Finding::skipped("hook-errors", format!("hook errors: {why}")),
        ];
    };
    let paths = PreciPaths::for_repo(repo);
    let mut out = vec![check_writable(&paths.state)];
    out.push(check_sqlite(&paths));
    out.push(check_hook_log(&paths.state));
    out
}

fn check_writable(state: &Path) -> Finding {
    // Doctor does not create the state folder: when it is not there yet, test its parent.
    let existing = state.is_dir();
    let dir = if existing {
        Some(state)
    } else {
        state.parent()
    };
    let result = match dir {
        Some(dir) => {
            let probe = dir.join(format!(".preci-doctor-{}", std::process::id()));
            std::fs::write(&probe, b"x").and_then(|()| std::fs::remove_file(&probe))
        }
        None => Err(std::io::Error::other("no parent folder")),
    };
    if result.is_ok() && !existing {
        return Finding::ok(
            "state",
            format!(
                "the state folder is not created yet ({}), and preci can create it",
                shown(state)
            ),
        );
    }
    match result {
        Ok(()) => Finding::ok(
            "state",
            format!("the state folder is writable ({})", shown(state)),
        ),
        Err(e) => Finding::bad(
            "state",
            format!(
                "preci cannot write to its state folder {} ({e})",
                shown(state)
            ),
            if cfg!(windows) {
                grant_command(state)
            } else {
                format!("chmod -R u+rwX \"{}\"", shown(state))
            },
        ),
    }
}

/// Give the user full rights on `dir`, in PowerShell like every other Windows fix.
fn grant_command(dir: &Path) -> String {
    format!(
        "icacls \"{}\" /grant \"${{env:USERNAME}}:(OI)(CI)F\"",
        shown(dir)
    )
}

fn check_sqlite(paths: &PreciPaths) -> Finding {
    // `Index::open` switches the database to WAL and fails if it cannot. Without a run index
    // yet, try a scratch database beside it, so the check does not create the real one.
    let scratch_dir = if paths.state.is_dir() {
        paths.state.clone()
    } else {
        std::env::temp_dir()
    };
    let scratch = scratch_dir.join(format!(".preci-doctor-{}.db", std::process::id()));
    let target = if paths.index_db.is_file() {
        paths.index_db.clone()
    } else {
        scratch.clone()
    };
    let result = preci_index::Index::open(&target);
    if target == scratch {
        for suffix in ["", "-wal", "-shm"] {
            let mut name = scratch.clone().into_os_string();
            name.push(suffix);
            let _ = std::fs::remove_file(name);
        }
    }
    match result {
        Ok(_) => Finding::ok("sqlite", "the run index opens in WAL mode"),
        Err(e) => Finding::bad(
            "sqlite",
            format!(
                "the run index {} does not open ({e:#}). Without it preci starts a new one on the next run, and past logs are lost",
                shown(&paths.index_db)
            ),
            remove_file_cmd(&paths.index_db),
        ),
    }
}

fn check_hook_log(state: &Path) -> Finding {
    let path = state.join("hook-errors.log");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return Finding::ok("hook-errors", "no hook errors are logged");
    }
    let tail: Vec<String> = lines
        .iter()
        .skip(lines.len().saturating_sub(TAIL_LINES))
        .map(|l| (*l).to_string())
        .collect();
    let last = lines[lines.len() - 1];
    let when = last
        .split_whitespace()
        .next()
        .and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok());
    let recent =
        when.is_none_or(|t| (OffsetDateTime::now_utc() - t).whole_days() < RECENT_ERROR_DAYS);
    let n = lines.len();
    let s = if n == 1 { "" } else { "s" };
    let mut f = if recent {
        Finding::bad(
            "hook-errors",
            format!(
                "{n} hook error{s} in {}, the latest below (read them, then clear the log)",
                shown(&path)
            ),
            remove_file_cmd(&path),
        )
    } else {
        Finding::ok(
            "hook-errors",
            format!(
                "{n} old hook error{s} in {}, none in the last {RECENT_ERROR_DAYS} days",
                shown(&path)
            ),
        )
    };
    f.detail = tail;
    f
}

// ---------------------------------------------------------------------------------------------
// settings.toml

fn check_settings(config: Option<&Path>) -> Finding {
    let (_, problem) = match config {
        Some(dir) => preci_agents::settings::load_checked(dir),
        None => return Finding::ok("settings", "no settings file to read"),
    };
    match problem {
        None => Finding::ok(
            "settings",
            "settings.toml is readable (or not there: the defaults apply)",
        ),
        Some(p) => {
            let path = config
                .map(preci_agents::settings::settings_path)
                .unwrap_or_default();
            Finding::bad(
                "settings",
                p.trim_end_matches(" Fix or delete that file, then run `preci doctor`.")
                    .to_string(),
                move_aside(&path),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_versions_parse() {
        assert_eq!(
            parse_git_version("git version 2.43.0.windows.1"),
            Some((2, 43))
        );
        assert_eq!(parse_git_version("git version 2.30.0"), Some((2, 30)));
        assert_eq!(parse_git_version("git version 2.9"), Some((2, 9)));
        assert_eq!(parse_git_version("nonsense"), None);
    }

    #[test]
    fn old_and_missing_git_are_problems_with_a_fix() {
        let old = check_git(&GitVersion::Found {
            text: "git version 2.25.1".into(),
            version: (2, 25),
        });
        assert!(!old.ok && old.line().contains("fix:"));
        let new = check_git(&GitVersion::Found {
            text: "git version 2.30.0".into(),
            version: (2, 30),
        });
        assert!(new.ok);
        assert!(!check_git(&GitVersion::Missing).ok);
        assert!(!check_git(&GitVersion::Unreadable("x".into())).ok);
    }

    #[test]
    fn findings_are_one_line_with_a_fix() {
        let f = Finding::bad("x", "something broke", "preci add claude");
        assert_eq!(f.line(), "✗ something broke — fix: preci add claude");
        assert_eq!(Finding::ok("x", "fine").line(), "✓ fine");
    }

    #[test]
    fn fixes_can_be_pasted_as_they_are() {
        let fix = grant_command(Path::new("C:\\state"));
        assert_eq!(
            fix,
            "icacls \"C:\\state\" /grant \"${env:USERNAME}:(OI)(CI)F\""
        );
        let dir = tempfile::tempdir().unwrap();
        let paths = PreciPaths {
            state: dir.path().to_path_buf(),
            runs: dir.path().join("runs"),
            index_db: dir.path().join("index.db"),
            cache: dir.path().join("cache"),
        };
        std::fs::write(
            &paths.index_db,
            "not a database, long enough to be read as one",
        )
        .unwrap();
        let f = check_sqlite(&paths);
        assert!(!f.ok, "{f:?}");
        assert_eq!(f.fix.unwrap(), remove_file_cmd(&paths.index_db));
        assert!(f.message.contains("past logs are lost"));
    }

    #[test]
    fn old_hook_errors_do_not_fail_but_are_shown() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("hook-errors.log");
        std::fs::write(&log, "2020-01-01T00:00:00Z claude stop: old\n").unwrap();
        let f = check_hook_log(dir.path());
        assert!(f.ok && f.detail.len() == 1, "{f:?}");
        let now = OffsetDateTime::now_utc().format(&Rfc3339).unwrap();
        std::fs::write(&log, format!("{now} claude stop: fresh\n")).unwrap();
        assert!(!check_hook_log(dir.path()).ok);
        std::fs::remove_file(&log).unwrap();
        assert!(check_hook_log(dir.path()).ok);
    }
}
