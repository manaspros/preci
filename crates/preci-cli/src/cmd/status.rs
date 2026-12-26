//! `preci status`: what is wired where, the mode, and how the last run went.
//!
//! The install manifest is read from `<config_dir>/preci/installed.json`; `config_dir` is
//! `preci_agents::config_dir()`.

use clap::Args;
use preci_core::config::GuardMode;
use preci_core::paths::PreciPaths;
use preci_core::policy::Stage;
use preci_core::report::{CheckStatus, Compliance, OffCheck, RunReport, count_of};
use preci_index::Index;
use serde_json::json;

use super::store::{fail, print_json};
use crate::install_state::{Problem, look};
use crate::resolve::Resolved;
use crate::trust::Admission;

#[derive(Args, Debug)]
pub struct StatusArgs {
    /// Print the status as JSON.
    #[arg(long)]
    pub json: bool,
}

fn result_word(code: i32, r: &RunReport) -> &'static str {
    match code {
        0 if r.nothing_ran() => "skipped",
        1 if r.only_old() => "failed, but the base fails in the same way",
        1 if r.missing_central().any(|c| c.unfinished()) && !r.lets_push_through() => {
            "NOT CHECKED and held, the shared rules require a check that was not finished"
        }
        1 if r.only_short() && r.only_unfinished() => "NOT CHECKED, the push waited long enough",
        1 if r.lets_push_through() => "NOT CHECKED, this computer lacked the memory or disk space",
        1 if r.only_short() => {
            "NOT CHECKED and held, this computer lacked the memory or disk space"
        }
        1 if outdated(r) => "not valid, the code changed while it ran",
        0 => "passed",
        1 => "failed",
        2 if !r.guard_holds_push() => "failed on a guard flag",
        2 => "blocked by the guard",
        3 => "timed out",
        _ => "unknown",
    }
}

/// True when no check failed but the run cannot vouch for the code.
fn outdated(r: &RunReport) -> bool {
    r.changed_during_run.invalidates()
        && !r
            .checks
            .iter()
            .any(|c| matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut))
}

/// The checks of all preci runs of this user on this computer, those that run first.
fn here_now() -> Vec<preci_runner::budget::Claim> {
    crate::machine::folder().map_or_else(Vec::new, |dir| preci_runner::budget::look(dir))
}

fn line_of_claim(c: &preci_runner::budget::Claim) -> String {
    if c.running {
        let used = preci_core::report::size_of(c.used);
        format!("running now: {} (run {}, {used} of memory)", c.what, c.run)
    } else {
        let what = match c.limited {
            true => "a free core or memory",
            false => "memory",
        };
        format!("waiting for {what}: {} (run {})", c.what, c.run)
    }
}

fn compliance_word(r: &RunReport) -> String {
    word_of(r.compliance)
}

fn word_of(label: Compliance) -> String {
    serde_json::to_value(label)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

/// The org part of the status.
struct Org {
    server: String,
    /// The name the policy and the server know this repo by.
    repo: Option<String>,
    /// Bundle version and stage, when there is a policy to use.
    policy: Option<(u64, Stage)>,
    /// How the checks here relate to the approved ones, before any run.
    label: Compliance,
    notes: Vec<String>,
    /// `preci add signoff` was run, but pushes here send signed results instead.
    signoff_off: bool,
    /// Why the server does not have the result for `HEAD`.
    unsent: Option<String>,
}

impl Org {
    fn of(repo: &preci_core::git::Repo, r: &Resolved) -> Option<Org> {
        let server = match &r.org {
            Some(org) => org.server.clone(),
            None => crate::resolve::org_of(repo).ok()??.0.server,
        };
        Some(Org {
            server,
            repo: r.org.as_ref().map(|o| o.repo.to_string()),
            policy: r.org.as_ref().map(|o| (o.bundle_version, o.stage)),
            label: r.compliance,
            notes: {
                let alias = crate::pipeline::alias_note(repo).filter(|_| r.org.is_some());
                r.notes.iter().cloned().chain(alias).collect()
            },
            signoff_off: preci_agents::settings::load_default().signoff
                && r.org.as_ref().is_none_or(|o| o.stage != Stage::Draft),
            unsent: repo.head().ok().and_then(|head| {
                let problem = crate::verify::outbox::problem(repo, &head)?;
                Some(format!("{}: {problem}", &head[..head.len().min(7)]))
            }),
        })
    }

    fn json(&self) -> serde_json::Value {
        json!({
            "server": self.server,
            "repo": self.repo,
            "bundle_version": self.policy.map(|p| p.0),
            "stage": self.policy.map(|p| p.1),
            "compliance": self.label,
            "notes": self.notes,
            "signoff_off": self.signoff_off,
            "unsent": self.unsent,
        })
    }

    fn print(&self) {
        println!("  org server: {}", self.server);
        match self.policy {
            Some((version, stage)) => {
                let effect = match stage {
                    Stage::Draft => "draft: not used yet",
                    Stage::Report => "report: nothing is blocked",
                    Stage::Enforce => "enforce",
                };
                println!("  org policy: version {version}, {effect}");
            }
            None => println!("  org policy: none in use"),
        }
        println!("  checks here: {}", word_of(self.label));
        for note in &self.notes {
            println!("  note: {note}");
        }
        if self.signoff_off {
            println!("  signoff: off here, the org server gets signed results instead");
        }
        if let Some(unsent) = &self.unsent {
            println!("  result of {unsent}");
        }
    }
}

/// Which checks there are, and where each comes from.
#[derive(Default)]
struct Checks {
    /// Name and source.
    on: Vec<(String, String)>,
    off: Vec<OffCheck>,
    /// The central repo in use, or why there is none.
    shared: Option<String>,
    /// Remarks about the shared checks. Those about an org policy are in [`Org`].
    notes: Vec<String>,
}

impl Checks {
    fn of(repo: &preci_core::git::Repo, r: &Resolved) -> Checks {
        let written = repo.root.join(".preci.yml").exists() || r.compliance != Compliance::Unknown;
        let from = |name: &String| match r.origins.get(name) {
            Some(file) => r.place(file),
            None if written => ".preci.yml".to_string(),
            None => "detected".to_string(),
        };
        let names = r.config.checks.keys();
        let shared = r.shared.as_ref().map(|shared| {
            let stage = match shared.stage {
                Stage::Draft => ", draft: not used yet",
                Stage::Report => ", report: nothing is blocked",
                Stage::Enforce => "",
            };
            let commit = &shared.commit[..shared.commit.len().min(7)];
            format!(
                "{} (version {commit}{stage})",
                crate::shared::shown(&shared.repo)
            )
        });
        Checks {
            on: names.map(|name| (name.clone(), from(name))).collect(),
            off: r.off_checks(),
            shared: shared.or_else(|| r.shared_missing.clone()),
            notes: match r.org {
                Some(_) => Vec::new(),
                None => r.notes.clone(),
            },
        }
    }

    fn json(&self) -> serde_json::Value {
        let list = self.on.iter();
        list.map(|(name, from)| json!({"name": name, "from": from}))
            .collect()
    }

    fn print(&self) {
        if let Some(shared) = &self.shared {
            println!("  shared checks: {shared}");
        }
        for note in &self.notes {
            println!("  note: {note}");
        }
        let names = self.on.iter().map(|(name, _)| name);
        let names = names.chain(self.off.iter().map(|off| &off.name));
        let width = names.map(|name| name.chars().count()).max().unwrap_or(0);
        if !self.on.is_empty() {
            println!("  checks:");
        }
        for (name, from) in &self.on {
            println!("    {name:<width$}  {from}");
        }
        if !self.off.is_empty() {
            println!("  off:");
        }
        for OffCheck {
            name, by, reason, ..
        } in &self.off
        {
            println!("    {name:<width$}  by {by}: {reason}");
        }
    }
}

/// One approval. That of an agent says so, with what it covers.
fn approval_json(given: &crate::given::Given) -> serde_json::Value {
    let mut all = json!({"at": given.at, "what": given.what, "how": given.how});
    if let Some(yes) = &given.agent {
        all["agent"] = json!({
            "id": yes.id,
            "by": yes.by,
            "reason": yes.reason,
            "commit": yes.commit,
            "taken_back": yes.taken_back,
            "commands": yes.commands.iter().map(crate::trust::Command::describe).collect::<Vec<_>>(),
        });
    }
    all
}

pub fn status(args: StatusArgs) -> i32 {
    let now = match super::add::install_ctx() {
        Ok(ctx) => match look(&ctx) {
            Ok(now) => now,
            Err(e) => return fail(e),
        },
        Err(e) => return fail(format!("{e:#}")),
    };
    let problems: Vec<&Problem> = now.problems().collect();
    let claude_problem = problems.iter().find(|p| p.part == "claude" && p.direct);
    // One row per part, in install order.
    let mut parts: Vec<(String, usize, Vec<String>)> = Vec::new();
    for entry in &now.manifest.entries {
        let file = preci_core::paths::shown(&entry.edit.file);
        match parts.iter_mut().find(|p| p.0 == entry.part) {
            Some(p) => {
                p.1 += 1;
                if !p.2.contains(&file) {
                    p.2.push(file);
                }
            }
            None => parts.push((entry.part.clone(), 1, vec![file])),
        }
    }

    // The repo is optional: status also works outside one.
    let repo = match super::open_repo() {
        Ok(r) => r,
        Err(e) => return fail(super::with_doctor(&e)),
    };
    let (settings, settings_problem) = preci_agents::settings::load_default_checked();
    let mut problem: Option<String> = None;
    let mut last: Option<RunReport> = None;
    let mut meta: Option<serde_json::Value> = None;
    let mut mode: String = "unknown (not inside a git repository)".into();
    // What a guard flag does here: `block`, `warn`, or `off` after `preci remove guard`.
    let mut guard: Option<&'static str> = None;
    let mut org: Option<Org> = None;
    let mut waiting = 0;
    let mut nothing_runs = true;
    let mut checks = Checks::default();
    if let Some(repo) = &repo {
        let paths = PreciPaths::for_repo(repo);
        if paths.index_db.is_file() {
            match Index::open(&paths.index_db).and_then(|ix| ix.latest()) {
                Ok(r) => last = r,
                Err(e) => {
                    problem = Some(format!(
                        "could not read the run index ({e:#}). Run `preci doctor`."
                    ))
                }
            }
        }
        if let Some(r) = &last {
            meta = std::fs::read(paths.runs.join(&r.id.0).join("meta.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok());
        }
        mode = match crate::resolve::resolve(repo) {
            Ok(r) => {
                org = Org::of(repo, &r);
                checks = Checks::of(repo, &r);
                waiting = crate::trust::pending(repo, &r)
                    .ok()
                    .flatten()
                    .map_or(0, |p| p.count());
                nothing_runs = !matches!(
                    crate::trust::admission(repo, &r),
                    Ok(Admission::All | Admission::Earlier(_))
                );
                let (config, compliance) = (r.config, r.compliance);
                guard = Some(match config.guard {
                    _ if !settings.guard => "off",
                    GuardMode::Block => "block",
                    GuardMode::Warn => "warn",
                });
                let word = serde_json::to_value(config.mode)
                    .ok()
                    .and_then(|v| v.as_str().map(String::from))
                    .unwrap_or_default();
                let guessed = org.is_none()
                    && compliance == Compliance::Unknown
                    && !repo.root.join(".preci.yml").exists();
                if guessed {
                    format!("{word} (checks detected automatically)")
                } else {
                    word
                }
            }
            Err(e) => format!("unknown (could not resolve the checks: {e:#}; run `preci doctor`)"),
        };
    }
    let hosted_off = repo.as_ref().and_then(super::hosted::Off::of);
    let hosted_skip = repo.as_ref().and_then(crate::hosted_mark::State::of);
    let exit_code = meta
        .as_ref()
        .and_then(|m| m.get("exit_code")?.as_i64())
        .map(|c| c as i32);
    let next = match (&problem, &last, exit_code) {
        (Some(_), _, _) => Some("preci doctor".to_string()),
        _ if waiting > 0 => Some("preci approve policy".to_string()),
        (None, Some(r), Some(c)) if c != 0 => Some(if c == 2 {
            format!("preci explain {}", r.id.0)
        } else if outdated(r) {
            "preci run".to_string()
        } else {
            "preci digest".to_string()
        }),
        _ if org.as_ref().is_some_and(|o| o.unsent.is_some()) => Some("preci verify".to_string()),
        _ => problems.first().map(|p| {
            if p.direct {
                p.fix.clone()
            } else {
                "preci doctor".to_string()
            }
        }),
    };

    let approvals = repo.as_ref().map_or_else(Vec::new, |repo| {
        let shared = crate::resolve::shared_of(repo).ok().flatten();
        crate::given::all(repo, shared.as_ref())
    });

    // Whether a person let agents approve check commands, here.
    let agents_may = repo.as_ref().is_some_and(crate::agent_yes::is_on);

    if args.json {
        let parts_json: Vec<_> = parts
            .iter()
            .map(|(part, edits, files)| json!({"part": part, "edits": edits, "files": files}))
            .collect();
        let last_json = last.as_ref().map(|r| {
            let failed = r
                .checks
                .iter()
                .filter(|c| matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut))
                .count();
            json!({
                "id": r.id.0,
                "result": exit_code.map(|c| result_word(c, r)),
                "exit_code": exit_code,
                "compliance": compliance_word(r),
                "checks": r.checks.len(),
                "failed": failed,
                "guard_flags": r.guard.len(),
            })
        });
        let mut all = json!({
            "parts": parts_json,
            "in_repo": repo.is_some(),
            "mode": mode,
            "guard": guard,
            "org": org.as_ref().map(Org::json),
            "checks": checks.json(),
            "off": checks.off,
            "shared": checks.shared,
            "hosted_skip": hosted_skip.as_ref().map(|s| serde_json::json!({
                "on_default_branch": s.waits_for.is_none(), "last": s.last})),
            "hosted_off": hosted_off.as_ref().map(super::hosted::Off::names).unwrap_or_default(),
            "waiting_for_approval": waiting,
            "approvals": approvals.iter().map(approval_json).collect::<Vec<_>>(),
            "last_run": last_json,
            "running_now": here_now()
                .iter()
                .map(|c| json!({
                    "check": c.what,
                    "run": c.run,
                    "running": c.running,
                    "memory": c.used,
                }))
                .collect::<Vec<_>>(),
            "problem": problem,
            "settings_problem": settings_problem,
            "claude_problem": claude_problem.as_ref().map(|p| &p.message),
            "problems": problems
                .iter()
                .map(|p| json!({"part": p.part, "message": p.message, "fix": p.fix}))
                .collect::<Vec<_>>(),
            "notes": now.parts.iter().flat_map(|p| &p.notes).collect::<Vec<_>>(),
            "next": next,
        });
        // Only when it is on, so that nothing changes where it is not.
        if agents_may {
            all["agents_may_approve"] = json!(true);
        }
        return print_json(&all);
    }

    println!("preci status");
    if parts.is_empty() && !now.anything() {
        println!(
            "  installed: nothing installed yet. Run `preci setup` to wire preci into your agents."
        );
    } else {
        println!("  installed:");
        for (part, edits, files) in &parts {
            let s = if *edits == 1 { "" } else { "s" };
            let new = part == "cursor" || preci_agents::claude_like::by_name(part).is_some();
            let beta = if new { " (beta)" } else { "" };
            println!("    {part}{beta}: {edits} edit{s} ({})", files.join(", "));
        }
    }
    for note in now.parts.iter().flat_map(|p| &p.notes) {
        println!("  note: {note}");
    }
    for p in &problems {
        println!("  problem: {}. Run `{}`.", p.message, p.fix);
    }
    println!("  mode: {mode}");
    // One line for where CI runs.
    if let Some(off) = &hosted_off {
        println!(
            "  CI runs only on this laptop, off on GitHub: {}. To take that back, run `preci hosted on`.",
            off.names().join(", ")
        );
    } else if let Some(skip) = &hosted_skip {
        println!("  {}.", skip.text());
    } else if repo.as_ref().is_some_and(super::hosted::undecided) {
        println!(
            "  CI runs on this laptop, then everything again on GitHub. To change that, run `preci hosted`."
        );
    }
    for line in here_now().iter().map(line_of_claim) {
        println!("  {line}");
    }
    if let Some(guard) = guard {
        println!("  guard: {guard}");
    }
    if let Some(org) = &org {
        org.print();
    }
    checks.print();
    if agents_may {
        let wide = match crate::agent_yes::is_on_for_all(repo.as_ref()) {
            true => "all repos on this computer",
            false => "this repo",
        };
        println!(
            "  agents may approve check commands: on for {wide}. Turn it off: `preci approve agents off`"
        );
    }
    if waiting > 0 {
        let until = crate::trust::until_then(nothing_runs);
        let now = repo.as_ref().and_then(|repo| {
            let r = crate::resolve::resolve(repo).ok()?;
            let pending = crate::trust::pending(repo, &r).ok().flatten();
            let said_no = pending.is_some_and(|pending| pending.said_no());
            Some((said_no, crate::agent_yes::may(repo, &r)))
        });
        let who = match now {
            Some((true, _)) => "you said no to one of them when preci asked, so a person has",
            Some((false, true)) => "a person, or an agent with `preci approve policy`, has",
            _ => "a person has",
        };
        println!(
            "  approval: {who} to approve {} from the policy or .preci.yml. {until}",
            count_of(waiting, "command")
        );
    }
    // What an agent approved is never folded away.
    const SHOWN: usize = 3;
    let mut persons = 0;
    for given in &approvals {
        persons += usize::from(given.agent.is_none());
        if given.agent.is_some() || persons <= SHOWN {
            println!("  {given}");
        }
    }
    if persons > SHOWN {
        println!(
            "  {} more. Run `preci status --json` to see all.",
            count_of(persons - SHOWN, "older approval")
        );
    }
    if let Some(p) = &settings_problem {
        println!("  settings: {p}");
    }
    match (&repo, &last, &problem) {
        (None, _, _) => {
            println!("  repo: not inside a git repository, so there is no run to show.")
        }
        (Some(_), _, Some(p)) => println!("  last run: {p}"),
        (Some(_), None, None) => {
            println!("  last run: no runs yet. Run `preci run` to make the first one.")
        }
        (Some(_), Some(r), None) => {
            let result = exit_code.map_or("unknown", |c| result_word(c, r));
            println!(
                "  last run: {} {result} ({}, {})",
                r.id.0,
                r.checks_summary(),
                count_of(r.guard.len(), "guard flag")
            );
            // Without an org there is nothing to comply with.
            if org.is_some() || checks.shared.is_some() {
                println!("  compliance: {}", compliance_word(r));
            }
        }
    }
    if let Some(n) = next {
        println!("  next: run `{n}`");
    }
    0
}
