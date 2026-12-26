//! `preci setup --agent` and `preci remove --agent`: the setup for a coding agent, which has no
//! terminal to answer questions in.
//!
//! Everything is one JSON object on stdout with the same keys each time. Nothing waits for input.
//! `next` holds the one command to run now, or null. `then` holds the one after it, when `next` is
//! a command of another program that only clears the way. What only a person may do is listed under
//! `person_must`; no option here does it for them.

use preci_agents::claude_like;
use preci_agents::githook::{Advice, GitHookPart};
use preci_discover::DiscoveredCheck;
use serde_json::{Value, json};

use super::setup::{self, Detection, SCREEN_PARTS};
use super::store::print_json;
use crate::install_state::{Installed, look};
use crate::parts::{self, AddOpts, PartDef, PartOutcome, Status};

/// Raised when a key changes its meaning or goes away.
const FORMAT: u32 = 1;

/// Which files or settings a part touches, in one line.
fn changes(part: &str) -> &'static str {
    match part {
        "claude" => {
            "hooks and a skill in ~/.claude, and the MCP server through the `claude` command"
        }
        "mcp" => "registers preci's MCP server in the agents that are installed",
        "guard" => "a setting of preci itself; no file of yours",
        "codex" => "hooks.json and the MCP server in config.toml, both in ~/.codex",
        "git-hook" => "the pre-push hook of this repo",
        "signoff" => "a setting of preci itself; passing commits then get a GitHub status",
        "flaky" => "a setting of preci itself; no file of yours",
        "copilot" => "hooks for the Copilot CLI in ~/.copilot",
        "cursor" => "hooks for Cursor in ~/.cursor",
        "grok" => "a hook for Grok Build in the terminal, in ~/.grok/hooks/preci.json",
        "droid" => "hooks for Factory Droid in ~/.factory",
        "devin" => "hooks in Devin's config.json",
        "qwen" => "hooks for Qwen Code in ~/.qwen/settings.json",
        "skill" => "one skill file in ~/.agents/skills, which several agents share",
        "ci" => "a setting of preci itself; `preci ci` then reads failed runs through your `gh`",
        "stats" => "a setting of preci itself; it then keeps counts in its own config folder",
        "fix" => {
            "a setting of preci itself; `preci fix` then saves your files in the git folder first"
        }
        "memory" => "one hook in Claude Code's settings.json",
        "shared" => "one line in .preci.yml, which counts for everyone once it is merged",
        "evals" => "nothing by itself: a person describes the evals in .preci.yml",
        "hosts" => "nothing by itself: a person joins this computer to a server",
        "server" => "nothing by itself: a person sets up the server and names it in .preci.yml",
        _ => "see `preci add <part> --dry-run`",
    }
}

/// What to do by hand when another tool has this repo's pre-push hook. preci never writes there.
fn other_hook() -> Option<Advice> {
    let ctx = super::add::install_ctx().ok()?;
    ctx.repo.as_ref()?;
    let part = GitHookPart::new();
    match part.wired(&ctx) {
        Ok(None) => part.advice(&ctx).ok()?,
        _ => None,
    }
}

fn why(part: &str, d: &Detection, recommended: bool) -> String {
    let yes = |text: &str| text.to_string();
    match part {
        "claude" if d.claude => yes("Claude Code is installed here"),
        "claude" => yes("the `claude` command was not found"),
        "mcp" if d.claude || d.codex => yes("an agent that can use the search tools is installed"),
        "mcp" => yes("no agent that can use it was found"),
        "guard" | "flaky" => yes("on by default"),
        "codex" if d.codex && recommended => yes("Codex is installed here"),
        "codex" if d.codex => {
            yes("Codex is installed here too; add it if this person works with Codex")
        }
        "codex" => yes("Codex was not found"),
        "git-hook" if recommended => yes(
            "each `git push` in this repo is checked then, by a person or an agent; checks that just passed don't run again",
        ),
        "git-hook" if d.in_repo => {
            yes("another tool has the pre-push hook here, so a person adds preci's line to it")
        }
        "git-hook" => yes("only inside a git repo"),
        "signoff" => yes("only when the person wants a commit status on GitHub after a pass here"),
        "copilot" if d.copilot => yes("the Copilot CLI is installed; this part is a beta"),
        "copilot" => yes("the Copilot CLI was not found"),
        "cursor" if d.cursor => yes("Cursor is installed; this part is a beta"),
        "cursor" => yes("Cursor was not found"),
        name if claude_like::by_name(name).is_some() => {
            let title = claude_like::by_name(name).map_or(name, |like| like.title);
            match d.others.iter().any(|(there, _)| *there == name) {
                true => format!("{title} is installed; this part is a beta"),
                false => format!("{title} was not found"),
            }
        }
        "skill" if d.reads_skill() => {
            yes("an agent that reads skills from ~/.agents/skills is installed here")
        }
        "skill" => yes("no agent that reads ~/.agents/skills was found"),
        "ci" => yes("only when this repo uses GitHub Actions and `gh` is logged in"),
        "stats" => yes("only when the person wants to see what preci saved"),
        "fix" => {
            yes("only when the person wants `preci fix` to change files; `--undo` puts them back")
        }
        "memory" if d.claude => {
            yes("only when the person wants preci to start Claude's builds and tests")
        }
        "memory" => yes("the `claude` command was not found"),
        "shared" => {
            yes("only when a central repo has checks for this one: `preci add shared owner/name`")
        }
        "evals" => yes("only when this repo has prompts or agents to measure"),
        "hosts" => yes("only when the org has a preci server"),
        "server" => yes("only for orgs that need signed results; preci works without one"),
        _ => String::new(),
    }
}

fn recommended(d: &Detection, other_hook: Option<&Advice>) -> Vec<&'static str> {
    let ticked = setup::screen_defaults(d, &[]);
    SCREEN_PARTS
        .iter()
        .zip(ticked)
        .filter_map(|(name, on)| on.then_some(*name))
        // It could not be installed, and an agent would try it again each time.
        .filter(|name| *name != "git-hook" || other_hook.is_none())
        .chain(d.reads_skill().then_some("skill"))
        .collect()
}

/// One error with one next command.
fn error(message: &str, next: &str) -> i32 {
    print_json(&json!({
        "format": FORMAT,
        "ok": false,
        "error": message,
        "next": next,
    }));
    1
}

fn installed() -> Result<Installed, i32> {
    super::add::install_ctx()
        .and_then(|ctx| Ok(look(&ctx)?))
        .map_err(|e| error(&format!("{e:#}"), "preci doctor --agent"))
}

fn named(names: &[String], again: &str) -> Result<Vec<&'static PartDef>, i32> {
    let mut found: Vec<&'static PartDef> = Vec::new();
    for name in names.iter().map(|n| n.trim()).filter(|n| !n.is_empty()) {
        match parts::by_name(name) {
            Some(part) if found.iter().any(|p| p.name == part.name) => {}
            Some(part) => found.push(part),
            None => {
                return Err(error(
                    &format!("`{name}` is not a part. The parts are: {}", parts::names()),
                    again,
                ));
            }
        }
    }
    if found.is_empty() {
        return Err(error("`--parts` names no part", again));
    }
    Ok(found)
}

fn list(names: &[&str]) -> String {
    names.join(",")
}

/// What only a person may do before everything works.
fn person_must() -> Vec<String> {
    let mut steps = Vec::new();
    let Ok(Some(repo)) = super::open_repo() else {
        return steps;
    };
    if let Ok(resolved) = crate::resolve::resolve(&repo)
        && let Ok(Some(pending)) = crate::trust::pending(&repo, &resolved)
        && (pending.said_no() || !crate::agent_yes::may(&repo, &resolved))
    {
        steps.push(format!(
            "Approve the shared commands of this repo ({} wait): in Claude Code, the agent calls the MCP tool preci_waiting and the person is asked there. Everywhere else they run `preci approve policy` in a terminal. preci runs nothing before that.",
            pending.count()
        ));
    }
    if super::hosted::undecided(&repo) {
        steps.push("Decide where CI should run. Now it runs on this laptop, then everything again on GitHub. Recommended: on this laptop, and GitHub runs only what didn't pass here. `preci hosted` shows that change and asks first. `preci hosted off` turns the workflows that only check off, for everyone on the repo.".into());
    }
    steps
}

/// Said to an agent in a repo of which nothing is checked. It may know the project better than any
/// rule, but what runs on each push is for the person to decide.
const CHOOSE: &str = "Nothing checks a push from this computer yet. Propose checks to the person: commands from `can_pick`, with the text in `runs`, or others that you know from this repo and that change, send and delete nothing. `runs` is what preci could read, and a command can start more than that. So read the files that it starts, show the person what each one runs, and ask. Only when they agree, save them with the command in `pick`, or write them into .preci.yml.";

/// Most steps that are listed for an agent.
const MOST_STEPS: usize = 20;

/// The checks that a person can pick, and the other steps that don't run here, with the reasons.
fn not_run_here(found: &[DiscoveredCheck]) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let shown = |text: &str| preci_discover::without_keys(text);
    let offers = preci_discover::offers(found);
    let others = found.iter().filter_map(|c| match &c.note {
        Some(preci_discover::Note::NotHere(n)) if !offers.iter().any(|o| o.name == c.name) => {
            Some(json!({"name": c.name, "command": shown(&n.line), "reason": n.why.text()}))
        }
        _ => None,
    });
    let not_taken = others.take(MOST_STEPS).collect();
    let can_pick = offers.iter().take(MOST_STEPS).map(|o| {
        json!({
            "name": o.name,
            "pick": super::init::pick_command(o),
            "command": shown(&o.command),
            "folder": o.cwd,
            "reason": o.why.text(),
            "because_of": shown(&o.line),
            "runs": o.script,
            "note": super::init::CAN_START_MORE,
            "kinds": o.kinds,
        })
    });
    (can_pick.collect(), not_taken)
}

/// The command that comes after a finished setup.
fn after_setup(d: &Detection) -> &'static str {
    let saved = super::open_repo()
        .ok()
        .flatten()
        .is_some_and(|repo| repo.root.join(".preci.yml").exists());
    let nothing = d.checks.is_empty() && d.hosted_only.is_empty();
    match (d.in_repo && !saved, nothing) {
        // Without a file preci finds the checks anew each time, which works, too.
        (true, false) => "preci init --yes",
        _ => "preci doctor --agent",
    }
}

pub(super) fn setup(chosen: &[String], yes: bool) -> i32 {
    let now = match installed() {
        Ok(now) => now,
        Err(code) => return code,
    };
    let d = setup::detect();
    if chosen.is_empty() {
        if yes {
            return error(
                "`--yes` needs `--parts` with the parts to install",
                "preci setup --agent",
            );
        }
        return overview(&now, &d);
    }
    let picked = match named(chosen, "preci setup --agent") {
        Ok(picked) => picked,
        Err(code) => return code,
    };
    let opts = AddOpts {
        dry_run: !yes,
        keep_changed: true,
        ..AddOpts::default()
    };
    let mut results = Vec::new();
    for part in &picked {
        let state = now.part(part.name);
        let mut done = if state.on && state.problems.is_empty() {
            PartOutcome::new(Status::AlreadyInstalled)
        } else {
            part.add(opts)
        };
        // It needs a name that preci can't know.
        if part.name == "shared" && matches!(done.status, Status::Failed { .. }) {
            done.fix = Some("preci add shared owner/name".into());
        }
        results.push((*part, done));
    }
    let names: Vec<&str> = picked.iter().map(|p| p.name).collect();
    if !yes {
        let next = format!("preci setup --agent --parts {} --yes", list(&names));
        return finish(&results, true, "setup", &next);
    }
    // As in the guided setup, each part has to work now, whatever its add said.
    let after = match installed() {
        Ok(after) => after,
        Err(code) => return code,
    };
    for (part, done) in &mut results {
        let state = after.part(part.name);
        if matches!(done.status, Status::Installed | Status::AlreadyInstalled) && !state.works {
            let (reason, fix) = setup::why_not_working(state);
            done.status = Status::NotInstalled { reason, fix };
        }
    }
    finish(&results, false, "setup", after_setup(&d))
}

fn overview(now: &Installed, d: &Detection) -> i32 {
    let other_hook = other_hook();
    let recommended = recommended(d, other_hook.as_ref());
    let mut person = person_must();
    person.extend(other_hook.map(|advice| {
        format!(
            "Have `git push` checked, too: this repo uses {} for its hooks. Add this to {}: {}",
            advice.manager,
            preci_core::paths::shown(&advice.target),
            advice.snippet.trim_end()
        )
    }));
    let parts: Vec<Value> = parts::ALL
        .iter()
        .map(|part| {
            let state = now.part(part.name);
            let pick = recommended.contains(&part.name);
            json!({
                "part": part.name,
                "title": part.title,
                "does": part.description,
                "changes": changes(part.name),
                "installed": state.on,
                "works": state.works,
                "recommended": pick,
                "why": why(part.name, d, pick),
            })
        })
        .collect();
    let missing: Vec<&str> = recommended
        .iter()
        .copied()
        .filter(|name| !now.part(name).on || !now.part(name).problems.is_empty())
        .collect();
    let next = if missing.is_empty() {
        after_setup(d).to_string()
    } else {
        format!("preci setup --agent --parts {} --yes", list(&missing))
    };
    let agents: Vec<&str> = [
        (d.claude, "claude"),
        (d.codex, "codex"),
        (d.copilot, "copilot"),
        (d.cursor, "cursor"),
    ]
    .into_iter()
    .filter_map(|(there, name)| there.then_some(name))
    .chain(d.others.iter().map(|(name, _)| *name))
    .collect();
    let (can_pick, not_taken) = not_run_here(&d.found);
    if d.in_repo && d.checks.is_empty() {
        person.push(CHOOSE.to_string());
    }
    print_json(&json!({
        "format": FORMAT,
        "ok": true,
        "found": {
            "in_repo": d.in_repo,
            "project": d.project,
            "checks": d.checks,
            "only_in_hosted_ci": d.hosted_only,
            "can_pick": can_pick,
            "not_taken": not_taken,
            "agents": agents,
        },
        "parts": parts,
        "recommended": recommended,
        "person_must": person,
        "next": next,
    }))
}

/// Report what each part of `preci <verb> --agent` did. `next` is for when all went well.
fn finish(
    results: &[(&'static PartDef, PartOutcome)],
    dry_run: bool,
    verb: &str,
    next: &str,
) -> i32 {
    let mut person = Vec::new();
    let mut fix: Option<String> = None;
    let mut list = Vec::new();
    for (part, out) in results {
        let (result, reason) = match &out.status {
            Status::Installed if dry_run => ("would_install", None),
            Status::Removed if dry_run => ("would_remove", None),
            Status::Installed => ("installed", None),
            Status::AlreadyInstalled => ("already_installed", None),
            Status::Removed => ("removed", None),
            Status::NotInstalled { reason, fix: then } => {
                fix.get_or_insert_with(|| then.clone());
                ("not_installed", Some(setup::one_line(reason)))
            }
            Status::Failed { reason } => {
                let then = out.fix.clone();
                fix.get_or_insert_with(|| then.unwrap_or_else(|| "preci doctor --agent".into()));
                ("failed", Some(setup::one_line(reason)))
            }
        };
        if !dry_run {
            person.extend(out.next_steps.iter().cloned());
        }
        list.push(json!({
            "part": part.name,
            "result": result,
            "reason": reason,
            "changed": out.diffs,
            "notes": out.notes,
            "detail": out.detail,
        }));
    }
    person.extend(person_must());
    let ok = fix.is_none();
    // A command of another program only clears the way. The parts still have to be done after it.
    let then = fix.as_ref().filter(|f| !f.starts_with("preci ")).map(|_| {
        let failed = results.iter().filter(|(_, out)| {
            matches!(
                out.status,
                Status::NotInstalled { .. } | Status::Failed { .. }
            )
        });
        let failed: Vec<&str> = failed.map(|(part, _)| part.name).collect();
        let yes = if dry_run { "" } else { " --yes" };
        format!("preci {verb} --agent --parts {}{yes}", self::list(&failed))
    });
    print_json(&json!({
        "format": FORMAT,
        "ok": ok,
        "dry_run": dry_run,
        "parts": list,
        "person_must": person,
        "next": fix.as_deref().unwrap_or(next),
        "then": then,
    }));
    i32::from(!ok)
}

pub(super) fn remove(chosen: &[String], yes: bool) -> i32 {
    let now = match installed() {
        Ok(now) => now,
        Err(code) => return code,
    };
    let there: Vec<&str> = now
        .parts
        .iter()
        .filter(|p| p.on)
        .map(|p| p.def.name)
        .collect();
    if chosen.is_empty() {
        let list: Vec<Value> = there
            .iter()
            .map(|name| json!({"part": name, "changes": changes(name)}))
            .collect();
        print_json(&json!({
            "format": FORMAT,
            "ok": !yes,
            "error": yes.then_some("`--yes` needs `--parts` with the parts to remove"),
            "parts": list,
            // Which one to take out is not for preci to guess.
            "next": (!there.is_empty())
                .then(|| format!("preci remove --agent --parts {}", there[0])),
        }));
        return i32::from(yes);
    }
    let picked = match named(chosen, "preci remove --agent") {
        Ok(picked) => picked,
        Err(code) => return code,
    };
    let results: Vec<_> = picked
        .iter()
        .map(|part| (*part, part.remove(!yes)))
        .collect();
    let names: Vec<&str> = picked.iter().map(|p| p.name).collect();
    if yes {
        finish(&results, false, "remove", "preci doctor --agent")
    } else {
        finish(
            &results,
            true,
            "remove",
            &format!("preci remove --agent --parts {} --yes", list(&names)),
        )
    }
}
