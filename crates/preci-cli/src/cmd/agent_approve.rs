//! `preci approve agents on|off`, the approval that an agent gives where a person allowed it, and
//! `preci approve undo`.
//!
//! An agent approves in two calls. The first shows the commands and a code for exactly them. The
//! second names that code and a reason, and approves nothing if what waits is no longer what was
//! shown. Only check commands go this way: see [`crate::trust::person_only`] for those that don't,
//! and [`super::question::Question`] for all else that waits under `policy`.

use preci_core::git::Repo;
use preci_core::report::count_of;

use super::approve::{Asks, person_agrees, repo_here};
use super::question::{POLICY, Question};
use super::secrets;
use super::store::fail;
use crate::given::harmless;
use crate::trust::{Pending, PendingSet};

/// The longest reason.
const REASON: usize = 200;
/// What a summary names of the commands. `preci status --json` has all.
const NAMED: usize = 12;

/// Turn the switch, or say how it stands.
pub(super) fn switch(value: Option<&str>, all_repos: bool) -> i32 {
    // Outside a repo only the switch for all of them means something.
    let repo = super::open_repo().ok().flatten();
    if repo.is_none() && !all_repos {
        return fail(format!(
            "{}. For all repos on this computer, add --all-repos.",
            super::NOT_A_REPO.trim_start_matches("preci: ")
        ));
    }
    let repo = repo.as_ref();
    let at = if all_repos {
        "in all repos on this computer"
    } else {
        "in this repo"
    };
    match value {
        None => {
            let on = match repo {
                Some(repo) => crate::agent_yes::is_on(repo),
                None => crate::agent_yes::is_on_for_all(None),
            };
            println!(
                "Agents {} approve check commands {at}.",
                if on { "may" } else { "may not" }
            );
            0
        }
        Some("on") => {
            let spec = if all_repos {
                "agents on --all-repos"
            } else {
                "agents on"
            };
            let prompt = |code: &str| {
                format!(
                    "Let agents approve check commands {at}?\nAn agent then approves new or changed commands of .preci.yml and of shared checks, and does not ask you.\nIt can approve what it wrote itself, so this takes away a stop against mistakes.\nYou hear of it after: from the agent, in `preci status` and at the next run.\nGuard findings, new addresses, another history of shared checks, an org's policy, evals and build hosts stay with you.\nTurn it off at any time with `preci approve agents off`.\nTo approve, type this code: {code}"
                )
            };
            if let Err(code) = person_agrees(&Asks::approve(spec), &prompt) {
                return code;
            }
            turned(repo, all_repos, true, at)
        }
        // Off asks nothing: it only takes away.
        Some("off") => turned(repo, all_repos, false, at),
        Some(_) => fail("say `preci approve agents on` or `preci approve agents off`"),
    }
}

fn turned(repo: Option<&Repo>, all_repos: bool, on: bool, at: &str) -> i32 {
    if let Err(e) = crate::agent_yes::turn(repo, all_repos, on) {
        return fail(format!("{e:#}"));
    }
    match on {
        true => println!(
            "Agents may now approve check commands {at}. Turn it off with `preci approve agents off{}`.",
            if all_repos { " --all-repos" } else { "" }
        ),
        false => println!(
            "Agents may not approve check commands {at}. What they approved before still counts: `preci approve undo` takes it back."
        ),
    }
    0
}

/// Take back what agents approved.
pub(super) fn undo(id: Option<&str>) -> i32 {
    let repo = match repo_here() {
        Ok(repo) => repo,
        Err(code) => return code,
    };
    match crate::agent_yes::take_back(&repo, id) {
        Err(e) => fail(format!("{e:#}")),
        Ok(ids) if ids.is_empty() => fail(match id {
            Some(id) => format!(
                "no approval {} of an agent stands in this repo. `preci status` lists them.",
                harmless(id)
            ),
            None => {
                "no approval of an agent stands in this repo, so there is nothing to take back."
                    .into()
            }
        }),
        Ok(ids) => {
            println!(
                "Took back {}. preci asks about those commands again, unless a person approved them too.",
                ids.join(", ")
            );
            if crate::agent_yes::is_on(&repo) {
                println!(
                    "Agents may still approve them again. To stop that: preci approve agents off"
                );
            }
            0
        }
    }
}

/// What an agent finds under `policy`.
struct View {
    /// What it may approve.
    open: Vec<PendingSet>,
    /// What stays with a person, one line each.
    kept: Vec<String>,
    commit: Option<String>,
}

fn look(repo: &Repo) -> anyhow::Result<View> {
    let mut kept: Vec<String> = crate::resolve::held_addresses(repo)?
        .iter()
        .map(|held| {
            format!(
                "an address that preci has not contacted: {}",
                harmless(&held.asks())
            )
        })
        .collect();
    if let Ok(Some(name)) = crate::resolve::shared_of(repo) {
        crate::shared::current_now(&name, repo);
        if crate::shared::replaced(&name).is_some() {
            kept.push(format!(
                "another history of the shared checks {}",
                crate::shared::shown(&name)
            ));
        }
    }
    let resolved = crate::resolve::resolve(repo)?;
    // Notes the commands of the checkout first, as a run does: they are not for the agent to give.
    // Asked again after that, so that both calls of an agent see the same.
    crate::trust::gate(repo, &resolved)?;
    let waiting = crate::trust::pending(repo, &resolved)?;
    if waiting.is_none()
        && let Some(e) = &resolved.no_policy
    {
        return Err(e.clone().into());
    }
    let mut open = Vec::new();
    for set in waiting.into_iter().flat_map(|w| w.sets) {
        match crate::trust::person_only(repo, &resolved, &set) {
            None => open.push(set),
            Some(why) => kept.push(format!(
                "{} from {}, because {why}",
                count_of(set.commands.len(), "command"),
                harmless(&set.from)
            )),
        }
    }
    Ok(View {
        open,
        kept,
        commit: crate::resolve::main_commits(repo)?.0,
    })
}

/// Whether an agent may approve some of what `question` asks.
pub(super) fn may_answer(repo: &Repo, question: &Question) -> bool {
    let Question::Commands(pending, _) = question else {
        return false;
    };
    question.agent_may_answer()
        && crate::agent_yes::is_on(repo)
        && crate::resolve::resolve(repo).is_ok_and(|resolved| {
            let mut sets = pending.sets.iter();
            sets.any(|set| crate::trust::person_only(repo, &resolved, set).is_none())
        })
}

fn kept_lines(kept: &[String]) -> String {
    if kept.is_empty() {
        return String::new();
    }
    let lines: String = kept.iter().map(|line| format!("\n  {line}")).collect();
    format!(
        "\nLeft to a person, who runs `preci approve policy` in a terminal of their own:{lines}"
    )
}

/// Each set as it is shown: where it comes from, then its commands.
fn commands_text(repo: &Repo, question: &Question) -> Vec<String> {
    let body = question.body(repo);
    body.into_iter().flat_map(|piece| piece.lines).collect()
}

/// One step of an agent's approval: without `code` it shows, with it it approves. `Err` means that
/// nothing was approved. `most` is the longest text the caller can show whole.
pub(super) fn step(
    repo: &Repo,
    code: Option<&str>,
    reason: Option<&str>,
    by: &str,
    most: usize,
) -> Result<String, String> {
    if !crate::agent_yes::is_on(repo) {
        return Err("preci: agents may not approve here, so nothing was approved. A person can turn that on with `preci approve agents on`".into());
    }
    let view = look(repo).map_err(|e| format!("preci: {e:#}"))?;
    let kept = kept_lines(&view.kept);
    if view.open.is_empty() {
        return Ok(format!(
            "preci: nothing waits here that an agent may approve.{kept}"
        ));
    }
    let pending = Pending { sets: view.open };
    let question = Question::Commands(pending.clone(), view.commit.clone());
    let hash = question.hash();
    let shown = || -> Result<String, String> {
        // One for this showing, which preci keeps with the hash of all that was shown.
        let code = crate::agent_yes::code_for(repo, &hash).map_err(|e| format!("preci: {e:#}"))?;
        let commands = commands_text(repo, &question).join("\n");
        let text = format!(
            "preci: {} can be approved. A person lets agents do that here.\n{commands}\nRead them. To approve exactly these, with why in one line: preci approve {POLICY} --code {code} --reason \"...\"{kept}",
            count_of(pending.count(), "command")
        );
        match text.chars().count() > most {
            true => Err("preci: nothing was approved. The commands are too many to show whole here. Run `preci approve policy` in the shell to see and approve them.".into()),
            false => Ok(text),
        }
    };
    let Some(code) = code else { return shown() };
    let reason = reason.map(str::trim).unwrap_or_default();
    if reason.is_empty() || reason.chars().count() > REASON || reason.contains(['\n', '\r']) {
        return Err(format!(
            "preci: nothing was approved. Give the reason in one line of at most {REASON} characters, which the user will read."
        ));
    }
    if !crate::agent_yes::is_shown(repo, code, &hash) {
        return Err(format!(
            "preci: nothing was approved, because that code is not the one of what waits now.\n{}",
            shown()?
        ));
    }
    let reason = secrets::in_text(reason, &|word| secrets::is_name(repo, word));
    let lines = commands_text(repo, &question);
    // For the tests: the person says no between the check above and the write below.
    if cfg!(debug_assertions) && std::env::var_os("PRECI_TEST_NO_BEFORE_RECORD").is_some() {
        let all = pending.sets.iter().flat_map(|set| &set.commands);
        crate::agent_yes::refuse(repo, all.cloned().collect());
    }
    let count = pending.count();
    let sets = pending.sets.into_iter().map(|set| {
        let commit = view.commit.clone().filter(|_| set.shared.is_none());
        (set.shared, commit, set.commands)
    });
    let id = crate::agent_yes::record(repo, (code, &hash), sets.collect(), &reason, by)
        .map_err(|e| format!("preci: {e:#}"))?
        .ok_or_else(|| {
            "preci: nothing was approved, because agents may no longer approve here, the person said no to one of these commands, or that code was used already."
                .to_string()
        })?;
    Ok(format!(
        "preci: approved {} in this repo. Run `preci run` to check.\nTell the user this now, in your answer:\n\n{}{kept}",
        count_of(count, "command"),
        summary(&lines, &reason, &id)
    ))
}

/// What the agent passes on.
fn summary(commands: &[String], reason: &str, id: &str) -> String {
    let mut lines = commands.to_vec();
    if lines.len() > NAMED {
        let more = lines.len() - NAMED;
        lines.truncate(NAMED);
        lines.push(format!(
            "  and {}: `preci status --json` has all",
            count_of(more, "more line")
        ));
    }
    format!(
        "I approved these check commands in preci for this repo. You let agents do that.\n{}\nWhy: {}\nTo take it back: preci approve undo {id}",
        lines.join("\n"),
        harmless(reason)
    )
}

/// The command line form of [`step`].
pub(super) fn policy(repo: &Repo, code: Option<&str>, reason: Option<&str>) -> i32 {
    let by = preci_core::agent::variable_now().unwrap_or("an unnamed program");
    match step(repo, code, reason, by, usize::MAX) {
        Ok(said) => {
            println!("{said}");
            0
        }
        Err(said) => {
            eprintln!("{said}");
            1
        }
    }
}
