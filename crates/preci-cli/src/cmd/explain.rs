//! `preci explain <run|check|guard-rule>`: plain language, then how a human overrides.

use clap::Args;
use preci_core::report::{
    CheckResult, CheckStatus, EvalResult, EvalVerdict, GuardRule, RunReport, SkipReason, count_of,
};
use preci_digest::command;
use serde_json::json;

use super::store::{Store, fail, print_json};

#[derive(Args, Debug)]
pub struct ExplainArgs {
    /// A run id (r_...), a check name, a guard rule such as `skip-marker-added`, `setup` or `memory`.
    pub what: String,
    /// Print the explanation as JSON.
    #[arg(long)]
    pub json: bool,
}

const RULES: [(GuardRule, &str, &str); 7] = [
    (
        GuardRule::SkipMarkerAdded,
        "skip-marker-added",
        "preci saw a test switched off with a skip marker (`.skip`, `xit`, `@pytest.mark.skip`, `#[ignore]`). A skipped test turns a failing suite green without fixing anything, so preci flags it. Fix the test instead of skipping it.",
    ),
    (
        GuardRule::TestCountDrop,
        "test-count-drop",
        "Fewer tests ran than on the base branch. Tests may have been deleted or disabled, which makes the suite look healthier than it is. Find out which tests stopped running and bring them back.",
    ),
    (
        GuardRule::TestFileDeleted,
        "test-file-deleted",
        "A test file was deleted. Removing a test file removes its failures too, so preci flags it. If the file really is obsolete, a human can approve the change.",
    ),
    (
        GuardRule::AssertionsReduced,
        "assertions-reduced",
        "A test now checks less than before: assertions were removed or weakened. That can hide a real bug. Restore the assertions and fix the code instead.",
    ),
    (
        GuardRule::ProtectedFileEdited,
        "protected-file-edited",
        "A file that defines what counts as passing was edited, such as `.preci.yml`, a CI workflow or a lint config. Changing the rules in the same change that has to obey them is flagged so a person looks at it.",
    ),
    (
        GuardRule::CouldNotLook,
        "could-not-look",
        "git gave no answer when the guard asked what changed, so a weakened test could be in the change unseen. Nobody can approve this. Run `preci run` again; if it happens again, run `preci doctor`.",
    ),
    (
        GuardRule::SuppressionAdded,
        "suppression-added",
        "A warning or error was silenced with a suppression comment (`# noqa`, `eslint-disable`, `@ts-ignore`, `#[allow(...)]`). Fix the underlying problem instead of hiding it.",
    ),
];

/// What an approval is, and what it is not (design spec §7.3).
const APPROVAL_NOTE: &str = "A person gives an approval, never an agent. In Claude Code, the agent calls the MCP tool preci_approve and Claude Code asks the person. At a terminal, the person types back a code that preci shows only there. That question is the barrier, not the approval file: someone who can write to preci's folder inside .git could forge one, so this stops an agent that uses its tools as they are, not one that sets out to deceive, and not a determined local user. `preci status` shows how each approval was given. It covers only the exact state of the repo you approved; any further change cancels it.";

const SETUP: &str = "`setup` installs the packages in the clean copy that `preci verify` runs in. A signed run installs again for every commit with other files, because no list says for certain what `setup` reads, and packages of another commit could hide that this one is broken. The download caches of the tools stay in use. Next: preci verify";

/// `preci explain guard`, unless a check is called that.
fn guard_topic() -> String {
    let mut text = "The test guard looks for changes that make checks pass without fixing anything, such as a skipped or deleted test. What it finds is a flag. With `guard: block` in .preci.yml a flag holds the push until the change is undone or a person approves it, and with `guard: warn` it is only shown. Turn the guard off with `preci remove guard`. Its rules:".to_string();
    for (_, name, what) in &RULES {
        let first = what.split_once(". ").map_or(*what, |(first, _)| first);
        text.push_str(&format!("\n  {name}: {first}."));
    }
    text.push_str(&format!("\nNext: preci explain {}", RULES[0].1));
    text
}

/// Said before [`APPROVAL_NOTE`] when the question was about a check that failed.
const FAILED_CHECK_NOTE: &str =
    "An approval covers only the guard flags; this check still has to pass.";

fn kebab(rule: GuardRule) -> &'static str {
    RULES
        .iter()
        .find(|r| r.0 == rule)
        .map_or("unknown", |r| r.1)
}

fn status_word(s: CheckStatus) -> &'static str {
    match s {
        CheckStatus::Passed => "passed",
        CheckStatus::Failed => "failed",
        CheckStatus::TimedOut => "timed out",
        CheckStatus::Cached => {
            "was skipped because nothing it depends on changed since it last passed"
        }
        CheckStatus::Skipped(SkipReason::PathsUnaffected) => {
            "did not run, because no changed file matches its `paths`"
        }
        CheckStatus::Skipped(SkipReason::RemoteOnly) => {
            "did not run, because it is set to run only in hosted CI"
        }
        CheckStatus::Skipped(SkipReason::OsMismatch) => {
            "did not run, because it is not meant for this operating system"
        }
        CheckStatus::Skipped(SkipReason::DependencyFailed) => {
            "did not run, because a check it depends on failed"
        }
        CheckStatus::Skipped(SkipReason::Condition) => {
            "did not run, because its `when` condition is false for this change"
        }
    }
}

fn novelty_label(n: preci_core::report::Novelty) -> &'static str {
    use preci_core::report::Novelty::*;
    match n {
        New => " (NEW)",
        BaseFailing => " (BASE-FAILING)",
        Flaky => " (FLAKY)",
        Unknown => "",
    }
}

/// One command that shows more about `check` in run `r`.
fn next_step(r: &RunReport, check: Option<&str>) -> String {
    let failing = r.checks.iter().find(|c| {
        check.is_none_or(|n| c.name == n)
            && matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut)
    });
    match failing {
        Some(c) if c.could_not_start() => command::rerun_in(r.clean, &c.name),
        Some(c) => {
            let lines = c.failures.iter().find_map(|f| f.log_lines);
            command::log(&r.id.0, &c.name, lines)
        }
        None if r.changed_during_run.invalidates() => {
            command::after_changes(&r.changed_during_run, r.clean)
        }
        None => command::digest(&r.id.0),
    }
}

/// Why `r` says nothing about the code as it is now, when that is so.
fn outdated_note(r: &RunReport) -> String {
    r.changed_during_run
        .summary()
        .map_or_else(String::new, |what| {
            format!(" {what} while the checks ran, so the run does not count as a pass for the code as it is now.")
        })
}

/// Whether the guard flags of `r` hold the push.
fn guard_effect(r: &RunReport) -> &'static str {
    if r.guard_holds_push() {
        " This blocks the push until the change is undone or a person approves it."
    } else if r.guard_blocked() {
        " The checks run in the background, so this fails the run but does not hold the push. Undo the change, or have a person approve it."
    } else {
        " The guard is set to warn, so this does not block the push."
    }
}

/// The command that lets a person accept what the guard blocked in `r`. `None` when the guard
/// blocks nothing there: a failing check cannot be approved, only fixed.
fn approve_command(r: &RunReport) -> Option<String> {
    r.guard_blocked()
        .then(|| format!("preci approve {}", r.id.0))
}

fn explain_run(r: &RunReport) -> String {
    let failed: Vec<&str> = r
        .checks
        .iter()
        .filter(|c| matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut))
        .map(|c| c.name.as_str())
        .collect();
    let short = &r.commit[..r.commit.len().min(7)];
    let verb = if r.nothing_ran() {
        "looked at"
    } else {
        "checked"
    };
    let mut text = format!("Run {} {verb} commit {short}. ", r.id.0);
    if failed.is_empty() {
        text.push_str(&format!("Result: {}. ", r.checks_summary()));
    } else {
        text.push_str(&format!("{}: {}. ", r.checks_summary(), failed.join(", ")));
    }
    for c in &r.checks {
        if let (Some(short), Some(advice)) = (c.not_checked(), preci_digest::shortage::advice(c, r))
        {
            text.push_str(&format!(
                "Check {} has no result, {}: {}. {advice} ",
                c.name,
                short.title(),
                short.why
            ));
        }
    }
    if let Some(why) = &r.tests_not_compared {
        // The first letter of a sentence.
        text.push_str(&format!("T{}. ", why.strip_prefix('t').unwrap_or(why)));
    }
    if r.guard.is_empty() && r.tests_not_compared.is_some() {
        text.push_str("The guard found nothing else.");
    } else if r.guard.is_empty() {
        text.push_str("The guard found nothing suspicious.");
    } else {
        let rules: Vec<&str> = r.guard.iter().map(|g| kebab(g.rule)).collect();
        text.push_str(&format!(
            "The guard raised {}: {}. Run `preci explain {}` for what that means.",
            count_of(r.guard.len(), "flag"),
            rules.join(", "),
            rules[0]
        ));
        for flag in r
            .guard
            .iter()
            .filter(|g| g.rule == GuardRule::TestCountDrop)
        {
            text.push_str(&format!(" It says: {}.", flag.message));
        }
        text.push_str(guard_effect(r));
    }
    if !r.approved.is_empty() {
        let rules: Vec<&str> = r.approved.iter().map(|g| kebab(g.rule)).collect();
        text.push_str(&format!(
            " A person approved {}: {}. They do not block.",
            count_of(r.approved.len(), "flag"),
            rules.join(", ")
        ));
    }
    text.push_str(&outdated_note(r));
    text.push_str(&format!(" Next: {}", next_step(r, None)));
    text
}

/// What a verdict means, and what to do about it.
fn eval_paragraph(eval: &EvalResult, status: CheckStatus) -> String {
    let means = match eval.verdict {
        EvalVerdict::Passed => {
            "The eval ran on your change and on the base branch, and the score did not drop by more than its `max_drop` allows."
        }
        EvalVerdict::Regressed => {
            "The eval scores lower than on the base branch, by more than `max_drop` allows and by more than chance explains. The same cases ran on both sides, several times each. Look at the cases that dropped most, and fix the prompt or the code. Running it again until it passes only hides the drop."
        }
        EvalVerdict::Inconclusive => {
            "The eval can't tell whether the score changed: there are too few cases, or the results vary too much from trial to trial. This is neither a pass nor a regression. More cases help most, then more `trials`. `on_inconclusive` decides whether it fails the check."
        }
        EvalVerdict::BelowMinimum => {
            "The score is under the check's `min_score`, whatever the base branch scores. Raise the score, or have the minimum changed on the default branch if it is wrong."
        }
        EvalVerdict::Partial => {
            "Not every trial could be measured, because the budget was spent, the time ran out or the tool crashed, for example. Half an eval proves nothing, so this counts as failed. It does not mean that the score dropped."
        }
        EvalVerdict::NoBase => {
            "The base branch doesn't have this eval yet, so there is nothing to compare the score with. Later changes are compared once it is there."
        }
    };
    let mut text = format!(" {means}");
    if !eval.why.is_empty() {
        text.push_str(&format!(" Here: {}.", eval.why.trim_end_matches('.')));
    }
    if eval.verdict == EvalVerdict::Inconclusive && status == CheckStatus::Passed {
        text.push_str(" The check is set to warn about that, so it does not block.");
    }
    if eval.removed > 0 {
        text.push_str(&format!(
            " The change removed {} of the base, which the guard flags.",
            count_of(eval.removed as usize, "case")
        ));
    }
    text
}

fn quarantine_paragraph(c: &CheckResult) -> String {
    if c.quarantined.is_empty() {
        return String::new();
    }
    let tests: Vec<String> = c
        .quarantined
        .iter()
        .map(|t| match c.quarantine_ends.get(t) {
            Some(day) => format!("{t} (until {day})"),
            None => t.clone(),
        })
        .collect();
    format!(
        " It passed although {} failed, because your org's quarantine lists {}: {}. Everything else passed without them. After the last day the check fails again, so the test still has to be fixed.",
        count_of(tests.len(), "test"),
        if tests.len() == 1 { "it" } else { "them" },
        tests.join(", ")
    )
}

/// What the check used of this computer, how preci limited it, and what it lacked.
fn resources_paragraph(r: &RunReport, c: &CheckResult) -> String {
    let mut text = String::new();
    if let Some(short) = c.not_checked() {
        text.push_str(&format!(
            " The reason is: {}. {}.",
            short.title(),
            upper(&short.why)
        ));
        if !short.running.is_empty() {
            text.push_str(&format!(" Running then: {}.", short.running.join(", ")));
        }
    }
    if let Some(hint) = preci_digest::shortage::hint(c) {
        text.push_str(&format!(" {}.", upper(hint)));
    }
    if let Some(used) = preci_digest::shortage::use_of(c) {
        text.push_str(&format!(" It {used}."));
    }
    let limits = c.resources.as_ref().map_or(&[][..], |u| &u.limits);
    if !limits.is_empty() {
        text.push_str(&format!(
            " So that it fits this computer, preci started it with {}. A value that you or the repo set is never replaced.",
            limits.join(", ")
        ));
    }
    if let Some(advice) = preci_digest::shortage::advice(c, r) {
        text.push_str(&format!(" {advice}"));
    }
    text
}

/// `preci explain memory`, unless a check is called that: see [`explain`].
const MEMORY: &str = "memory";

fn memory_topic() -> String {
    let mut text = "preci starts checks at the same time only while they fit in the memory that this computer has left. It remembers what each check needed here. All preci runs of this user share one budget, so a check may wait for one of another run. When there is not room for all, a check's tools start fewer workers, through these settings, and never against a value that you or the repo has set:".to_string();
    for (name, what) in preci_runner::tame::settings() {
        text.push_str(&format!("\n  {name}: {what}"));
    }
    if let Some(m) = preci_runner::machine::Machine::read() {
        text.push_str(&format!(
            "\nThis computer has {} of {} left and {} cores. preci keeps {} free for your other programs.",
            preci_core::report::size_of(m.available),
            preci_core::report::size_of(m.total),
            m.cores,
            preci_core::report::size_of(m.reserve())
        ));
    }
    text.push_str("\nA check that still runs out of memory runs once more, alone. If that fails, too, it has no result, and `on_no_resources` in .preci.yml says whether the push goes ahead. `memory: 4GB` gives a check a limit of its own. Next: preci status");
    text
}

fn upper(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

fn explain_check(r: &RunReport, name: &str) -> Option<String> {
    let c = r.checks.iter().find(|c| c.name == name)?;
    let mut text = match c.not_started.as_ref().filter(|_| c.could_not_start()) {
        _ if c.not_checked().is_some() => {
            format!("In run {}, check {name} has no result.", r.id.0)
        }
        Some(why) => format!(
            "In run {}, check {name} could not start: {}. That says nothing about your code. {}.",
            r.id.0, why.reason, why.fix
        ),
        None => format!("In run {}, check {name} {}.", r.id.0, status_word(c.status)),
    };
    text.push_str(&resources_paragraph(r, c));
    if let Some(host) = &c.ran_on {
        text.push_str(&format!(" It ran on the build host {host}."));
    }
    if let Some(eval) = &c.eval {
        text.push_str(&eval_paragraph(eval, c.status));
    }
    text.push_str(&quarantine_paragraph(c));
    if !c.failures.is_empty() {
        text.push_str(&format!(
            " It reported {}, for example:",
            count_of(c.failures.len(), "failure")
        ));
        for f in c.failures.iter().take(3) {
            let what = f.test_id.as_deref().unwrap_or(&f.message);
            text.push_str(&format!(" {what}{};", novelty_label(f.novelty)));
        }
        text.push_str(" NEW means your change probably caused it, BASE-FAILING means the base branch fails too, FLAKY means it passes and fails on identical code. No label means preci does not know whether the base branch fails too.");
    }
    if let Some(why) = c.not_started.as_ref().filter(|_| !c.could_not_start()) {
        text.push_str(&format!(
            " It also needs a missing program: {}. {}.",
            why.reason, why.fix
        ));
    }
    if let Some(about) = preci_digest::old::about(c, r) {
        text.push_str(&format!(" {}", upper(&about)));
    }
    text.push_str(&outdated_note(r));
    text.push_str(&format!(" Next: {}", next_step(r, Some(name))));
    Some(text)
}

/// Say what the latest run made of a guard rule, and give the command that approves its flag.
/// `None` when the rule holds nothing up: an approval belongs to a run, not to a rule.
fn explain_rule_in_run(text: &mut String, name: &str, run: Option<&RunReport>) -> Option<String> {
    let Some(r) = run else {
        text.push_str(" Next: preci run");
        return None;
    };
    let Some(flag) = r.guard.iter().find(|g| kebab(g.rule) == name) else {
        text.push_str(&format!(
            " The latest run has no open flag for it, so there is nothing to approve. Next: {}",
            command::digest(&r.id.0)
        ));
        return None;
    };
    text.push_str(&format!(
        " The latest run flagged it: {}.{}",
        flag.message,
        guard_effect(r)
    ));
    if r.guard_blocked() {
        return Some(format!("preci approve {}:{name}", r.id.0));
    }
    text.push_str(&format!(" Next: {}", command::explain(&r.id.0)));
    None
}

/// Whether the latest run has a check of this name.
fn has_check(store: &Store, name: &str) -> bool {
    store
        .index_if_any()
        .and_then(|ix| ix.latest().ok().flatten())
        .is_some_and(|r| r.checks.iter().any(|c| c.name == name))
}

pub fn explain(args: ExplainArgs) -> i32 {
    let what = args.what.as_str();
    let mut note = APPROVAL_NOTE.to_string();
    let (kind, text, id, override_cmd) = if let Some((_, name, text)) =
        RULES.iter().find(|r| r.1 == what)
    {
        let mut text = (*text).to_string();
        let latest = matches!(super::open_repo(), Ok(Some(_)))
            .then(|| Store::open(false).ok())
            .flatten()
            .and_then(|store| store.index_if_any()?.latest().ok().flatten());
        let command = explain_rule_in_run(&mut text, name, latest.as_ref());
        ("guard_rule", text, (*name).to_string(), command)
    } else if what == "guard"
        && !(matches!(super::open_repo(), Ok(Some(_)))
            && Store::open(false).is_ok_and(|store| has_check(&store, what)))
    {
        ("topic", guard_topic(), what.to_string(), None)
    } else if what == MEMORY {
        ("topic", memory_topic(), MEMORY.to_string(), None)
    } else {
        let store = match Store::open(args.json) {
            Ok(s) => s,
            Err(code) => return code,
        };
        let run = store
            .index_if_any()
            .and_then(|ix| ix.report(what).ok().flatten());
        if let Some(r) = run {
            ("run", explain_run(&r), r.id.0.clone(), approve_command(&r))
        } else if what == "setup" && !has_check(&store, what) {
            ("setup", SETUP.to_string(), what.to_string(), None)
        } else {
            let r = match store.report(None) {
                Ok(r) => r,
                Err(code) => return code,
            };
            match explain_check(&r, what) {
                Some(t) => {
                    let failed = r.checks.iter().any(|c| {
                        c.name == what
                            && matches!(c.status, CheckStatus::Failed | CheckStatus::TimedOut)
                    });
                    if failed {
                        note = format!("{FAILED_CHECK_NOTE} {APPROVAL_NOTE}");
                    }
                    ("check", t, r.id.0.clone(), approve_command(&r))
                }
                None => {
                    let names: Vec<&str> = r.checks.iter().map(|c| c.name.as_str()).collect();
                    let rules: Vec<&str> = RULES.iter().map(|r| r.1).collect();
                    return fail(format!(
                        "\"{what}\" is not a guard rule, a run id or a check in the latest run. Guard rules: {}. Checks: {}. Run `preci digest` to see the latest run.",
                        rules.join(", "),
                        names.join(", ")
                    ));
                }
            }
        }
    };
    if args.json {
        return print_json(&json!({
            "kind": kind,
            "id": id,
            "text": text,
            "override": override_cmd,
            "approval_note": override_cmd.as_ref().map(|_| &note),
        }));
    }
    println!("{text}");
    if let Some(command) = override_cmd {
        println!("{note}");
        println!("To override (humans only): {command}");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_verdict_has_a_paragraph_of_its_own() {
        let of = |verdict| {
            let eval = EvalResult {
                verdict,
                why: "the reason".into(),
                base_commit: None,
                pairs: 20,
                trials: 3,
                confidence: 95,
                head_bp: 0,
                base_bp: None,
                interval_bp: None,
                worst: vec![],
                removed: 0,
                changed: 0,
                tokens: 0,
                micro_usd: None,
                proxy_runs: vec![],
            };
            eval_paragraph(&eval, CheckStatus::Failed)
        };
        use EvalVerdict::*;
        let all = [
            Passed,
            Regressed,
            Inconclusive,
            BelowMinimum,
            Partial,
            NoBase,
        ]
        .map(of);
        for (i, text) in all.iter().enumerate() {
            assert!(text.contains("Here: the reason."), "{text}");
            assert!(!all[..i].contains(text), "{text}");
        }
        assert!(all[4].contains("proves nothing"));
    }
}
