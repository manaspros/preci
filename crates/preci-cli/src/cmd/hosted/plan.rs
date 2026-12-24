//! `preci hosted` without a word behind it: which jobs GitHub skips after a passing run here, the
//! change of the workflow files that makes it so, and `--undo`.
//!
//! It only writes files of the repo. Nothing on GitHub changes before the change is merged.

use std::collections::{BTreeMap, HashMap, HashSet};

use preci_core::config::{Config, Os};
use preci_core::git::Repo;
use preci_core::report::count_of;
use preci_discover::hosted;
use preci_discover::skip::{self, Claim, Planned};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::{FOLDER, GitHub, HostedArgs, Outcome, ask};
use crate::cmd::ci::clean_name;
use crate::hosted_mark::{default_branch, here};

const CHECKS: &str = ".preci.yml";

/// One job, as it is shown.
struct Line {
    file: String,
    job: String,
    versions: Vec<String>,
    planned: Planned,
}

/// What `preci hosted` would do.
struct Change {
    lines: Vec<Line>,
    /// Files that differ, by path: before and after.
    files: BTreeMap<String, (String, String)>,
    /// What preci left alone although it wanted to change it, and why.
    left: Vec<String>,
    /// A push to a branch without a pull request doesn't start this file any more.
    fewer_runs: Vec<String>,
}

pub(super) fn plan(repo: &Repo, args: &HostedArgs) -> Outcome<i32> {
    let default = default_branch(repo).map_or_else(|| "main".to_string(), |(_, name)| name);
    let texts = workflow_texts(repo);
    if texts.is_empty() {
        return Err("this repo has no workflows in .github/workflows, so there is nothing to skip on GitHub. To see what runs here, run `preci status`.".into());
    }
    let resolved =
        crate::resolve::resolve(repo).map_err(|e| format!("{e:#}. Run `preci doctor`."))?;
    let checks = std::fs::read_to_string(repo.root.join(CHECKS)).ok();
    let mut change = make(repo, &texts, &resolved.config, &default);

    if args.agent {
        return for_agent(repo, args, &change, &default);
    }
    print_plan(&change);
    if let Some(line) = GitHub::of(repo).ok().and_then(|g| g.waste()) {
        println!("\n{line}");
    }

    // Another system can hide a failure that only it has, so nobody but a person decides that.
    let claims = claims_of(&change);
    if !claims.is_empty() {
        println!(
            "\n{} on GitHub, and this computer has {}. The same commands run here. What only fails there would then be found on `{default}`.",
            others(&change),
            name_of(here())
        );
        if ask(
            "Count a pass on this computer for them, too?",
            false,
            "preci hosted",
        )? {
            let new = with_claims(repo, checks.as_deref(), &claims)?;
            let config = preci_core::config::parse_config(&new).map_err(|e| e.to_string())?;
            change = make(repo, &texts, &config, &default);
            change
                .files
                .insert(CHECKS.into(), (checks.unwrap_or_default(), new));
        }
    }

    if change.files.is_empty() {
        println!("\nNo file has to change.");
        return Ok(0);
    }
    println!("\nThe change:\n");
    print!("{}", diff_of(&change));
    explain(&change, &default);
    let yes = args.yes || ask("Write this change?", true, "preci hosted --yes")?;
    if !yes {
        println!("Nothing changed.");
        return Ok(0);
    }
    write(repo, &change)?;
    println!("✓ Written: {}.", names(&change).join(", "));
    println!(
        "It counts for everyone as soon as it is on `{default}`. To take it back: preci hosted --undo"
    );
    if ask("Open a pull request with it now?", false, "preci propose").unwrap_or(false) {
        return Ok(crate::cmd::propose::propose(
            crate::cmd::propose::ProposeArgs {
                title: Some("Skip jobs on GitHub that passed before the push".into()),
                dry_run: false,
            },
        ));
    }
    println!("To open a pull request with it: preci propose");
    Ok(0)
}

pub(super) fn undo(repo: &Repo, args: &HostedArgs) -> Outcome<i32> {
    let mut files: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut all: Vec<(String, String)> = workflow_texts(repo)
        .into_iter()
        .map(|(file, text)| (format!("{FOLDER}{file}"), text))
        .collect();
    if let Ok(text) = std::fs::read_to_string(repo.root.join(CHECKS)) {
        all.push((CHECKS.into(), text));
    }
    for (path, text) in all {
        let without = skip::take_out(&text);
        if without != text {
            files.insert(path, (text, without));
        }
    }
    let change = Change {
        lines: vec![],
        files,
        left: vec![],
        fewer_runs: vec![],
    };
    if args.agent {
        let written = args.yes && !change.files.is_empty();
        if written {
            on_own_branch(repo)?;
            write(repo, &change)?;
        }
        println!(
            "{}",
            json!({"files": names(&change), "diff": diff_of(&change), "written": written})
        );
        return Ok(0);
    }
    if change.files.is_empty() {
        println!(
            "preci changed nothing in these workflow files. To see the plan, run `preci hosted`."
        );
        return Ok(0);
    }
    print!("{}", diff_of(&change));
    println!();
    if !(args.yes || ask("Write this change?", true, "preci hosted --undo --yes")?) {
        println!("Nothing changed.");
        return Ok(0);
    }
    write(repo, &change)?;
    println!(
        "✓ Taken back in {}. Next: preci propose",
        names(&change).join(", ")
    );
    Ok(0)
}

fn for_agent(repo: &Repo, args: &HostedArgs, change: &Change, default: &str) -> Outcome<i32> {
    let jobs: Vec<Value> = change.lines.iter().map(|line| {
        let (result, checks, why) = match &line.planned {
            Planned::Skipped { checks, .. } => ("skipped_after_a_pass_here", checks.iter().cloned().collect(), None),
            Planned::OtherSystem { os, claims } => (
                "a_person_decides",
                claims.iter().map(|c| c.check.clone()).collect(),
                Some(format!("it runs on {}, and this computer has {}", name_of(*os), name_of(here()))),
            ),
            Planned::RunsAfter => ("runs", vec![], Some("nothing here stands in for it".to_string())),
            Planned::Runs(why) => ("runs", vec![], Some(clean_name(why))),
        };
        json!({"file": line.file, "job": line.job, "result": result, "checks": checks, "why": why, "versions": line.versions})
    }).collect();
    let mut person_must = Vec::new();
    if !claims_of(change).is_empty() {
        person_must.push(
            "decide whether a pass on this computer counts for jobs on another system: run `preci hosted` in a terminal",
        );
    }
    if !change.files.is_empty() {
        person_must.push("review and merge the change of the workflow files");
    }
    let written = args.yes && !change.files.is_empty();
    if written {
        on_own_branch(repo)?;
        write(repo, change)?;
    }
    println!(
        "{}",
        json!({"jobs": jobs, "files": names(change), "diff": diff_of(change), "left_alone": change.left,
            "written": written, "default_branch": default, "person_must": person_must})
    );
    Ok(0)
}

/// An agent may prepare the change, and people look at it before it counts.
fn on_own_branch(repo: &Repo) -> Outcome<()> {
    let default = default_branch(repo).map(|(_, name)| name);
    let branch = repo.current_branch().ok().flatten();
    match branch {
        Some(branch) if Some(&branch) != default.as_ref() => Ok(()),
        _ => Err("an agent writes this only on a branch of its own. Run `git switch -c skip-on-github`, then the same command again.".into()),
    }
}

// ---------------------------------------------------------------------------------------------
// The plan

pub(super) fn workflow_texts(repo: &Repo) -> Vec<(String, String)> {
    let dir = repo.root.join(FOLDER);
    let mut all: Vec<(String, String)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let is_one = name.ends_with(".yml") || name.ends_with(".yaml");
            let text = is_one.then(|| std::fs::read_to_string(entry.path()).ok())??;
            Some((name, text))
        })
        .collect();
    all.sort();
    all
}

fn make(repo: &Repo, texts: &[(String, String)], config: &Config, default: &str) -> Change {
    let mut out = Change {
        lines: vec![],
        files: BTreeMap::new(),
        left: vec![],
        fewer_runs: vec![],
    };
    let judged: Vec<_> = texts
        .iter()
        .filter_map(|(file, text)| hosted::read(&repo.root, file, text).ok())
        .collect();
    for (file, text) in texts {
        let Ok(read) = skip::read(&repo.root, file, text) else {
            out.left
                .push(format!("{file}: preci can't read it as a workflow"));
            continue;
        };
        let name = hosted::read(&repo.root, file, text).map(|w| w.name);
        let follower = judged
            .iter()
            .find(|w| name.as_ref().is_ok_and(|name| w.after.contains(name)));
        if let Some(follower) = follower {
            let why = format!(
                "`{}` starts after this workflow and looks at how it ended",
                clean_name(&follower.name)
            );
            out.lines.extend(read.jobs.iter().map(|job| Line {
                file: file.clone(),
                job: job.id.clone(),
                versions: vec![],
                planned: Planned::Runs(why.clone()),
            }));
            continue;
        }
        // A split only pays when GitHub can skip the new job then.
        let (mut start, mut read) = (text.clone(), read);
        let split = read.split(text, here());
        if split != *text
            && let Ok(after) = skip::read(&repo.root, file, &split)
        {
            let count = |f: &skip::HostedFile| {
                let plan = f.plan(config, here(), default);
                let skipped = plan
                    .iter()
                    .filter(|(_, p)| matches!(p, Planned::Skipped { .. }));
                skipped.count()
            };
            if count(&after) > count(&read) {
                (start, read) = (split, after);
            }
        }
        let plan = read.plan(config, here(), default);
        let mut new = match read.edit(&start, &plan, default) {
            Ok(new) => new,
            Err(why) => {
                out.left.push(why);
                text.clone()
            }
        };
        let tidy = read.tidy(&new, default);
        if tidy != new {
            // Only a filter on `push` changes when it starts.
            if tidy.contains(&format!(
                "    branches: [{default}] # added by preci hosted"
            )) && !new.contains(&format!(
                "    branches: [{default}] # added by preci hosted"
            )) {
                out.fewer_runs.push(file.clone());
            }
            new = tidy;
        }
        for (id, planned) in plan {
            let versions = read.jobs.iter().find(|j| j.id == id);
            out.lines.push(Line {
                file: file.clone(),
                versions: versions.map(|j| j.versions.clone()).unwrap_or_default(),
                job: id,
                planned,
            });
        }
        if new != *text {
            out.files
                .insert(format!("{FOLDER}{file}"), (text.clone(), new));
        }
    }
    out
}

fn claims_of(change: &Change) -> Vec<Claim> {
    let lines = change.lines.iter();
    lines
        .filter_map(|line| match &line.planned {
            Planned::OtherSystem { claims, .. } => Some(claims.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

/// `.preci.yml` with `claims`. Without the file, first the one that `preci init` would write.
fn with_claims(repo: &Repo, text: Option<&str>, claims: &[Claim]) -> Outcome<String> {
    let mut out = match text {
        Some(text) => text.to_string(),
        None => {
            let found = preci_discover::discover_detected(repo);
            let found =
                found.map_err(|e| format!("{e}. Run `preci init`, then `preci hosted`."))?;
            crate::cmd::init::render_yml(&found)
        }
    };
    let mut by_check: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for claim in claims {
        by_check
            .entry(&claim.check)
            .or_default()
            .push(claim.step.clone());
    }
    for (check, steps) in by_check {
        out = skip::claim(&out, check, &steps)
            .map_err(|why| format!("{why} Then run `preci hosted` again."))?;
    }
    Ok(out)
}

fn write(repo: &Repo, change: &Change) -> Outcome<()> {
    for (path, (_, new)) in &change.files {
        let file = repo.root.join(path);
        preci_core::atomic::write_users(&file, new).map_err(|e| {
            format!("could not write {path} ({e}). Check that you can write to it, then run `preci hosted` again.")
        })?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// What a person sees

fn names(change: &Change) -> Vec<&str> {
    change.files.keys().map(String::as_str).collect()
}

fn name_of(os: Os) -> &'static str {
    match os {
        Os::Windows => "Windows",
        Os::Macos => "macOS",
        Os::Linux => "Linux",
    }
}

/// `ci.yml/test and ci.yml/lint run on Linux`
fn others(change: &Change) -> String {
    let mut jobs = Vec::new();
    let mut systems = Vec::new();
    for line in &change.lines {
        if let Planned::OtherSystem { os, .. } = line.planned {
            jobs.push(format!("{}/{}", line.file, line.job));
            if !systems.contains(&name_of(os)) {
                systems.push(name_of(os));
            }
        }
    }
    let verb = if jobs.len() == 1 { "runs" } else { "run" };
    format!("{} {verb} on {}", jobs.join(", "), systems.join(" and "))
}

fn print_plan(change: &Change) {
    let skipped = |p: &Planned| matches!(p, Planned::Skipped { .. });
    let count = change.lines.iter().filter(|l| skipped(&l.planned)).count();
    println!("Jobs on GitHub, for a push that passed here:\n");
    for line in &change.lines {
        let name = format!("{}/{}", line.file, line.job);
        match &line.planned {
            Planned::Skipped { checks, .. } if checks.is_empty() => {
                println!("  skipped  {name} (it checks nothing)");
            }
            Planned::Skipped { checks, .. } => {
                let checks: Vec<&str> = checks.iter().map(String::as_str).collect();
                let versions = match line.versions.is_empty() {
                    true => String::new(),
                    false => format!("; it asks for {}", line.versions.join(", ")),
                };
                println!(
                    "  skipped  {name} (checked here by {}{versions})",
                    checks.join(", ")
                );
            }
            Planned::OtherSystem { os, .. } => {
                println!(
                    "  runs     {name}: it is for {}, you decide below",
                    name_of(*os)
                );
            }
            Planned::RunsAfter => println!("  runs     {name}: nothing here stands in for it"),
            Planned::Runs(why) => println!("  runs     {name}: {}", clean_name(why)),
        }
    }
    for why in &change.left {
        println!("\n{}", clean_name(why));
    }
    println!();
    if count == 0 {
        println!(
            "GitHub can't skip any of these jobs yet: each one does something that no check here does."
        );
    } else {
        println!(
            "GitHub can skip {count} of {}.",
            count_of(change.lines.len(), "job")
        );
    }
}

fn explain(change: &Change, default: &str) {
    println!();
    if change
        .lines
        .iter()
        .any(|l| matches!(l.planned, Planned::Skipped { .. }))
    {
        println!(
            "A job is skipped only for a commit that passed here. Pushes to `{default}`, tags, and pushes without preci run everything."
        );
        println!("Everyone who can write to the repo can also set such a mark by hand.");
    }
    for file in &change.fewer_runs {
        println!(
            "{file}: a push to a branch without a pull request no longer starts it. With one, each commit runs once and not twice."
        );
    }
}

fn diff_of(change: &Change) -> String {
    let files = change.files.iter();
    files
        .map(|(path, (old, new))| diff(path, old, new))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A unified diff with two lines around each change. The files are short, so the plain way to find
/// the longest common part is fast enough.
fn diff(path: &str, old: &str, new: &str) -> String {
    const AROUND: usize = 2;
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let mut common = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            common[i][j] = match a[i] == b[j] {
                true => common[i + 1][j + 1] + 1,
                false => common[i + 1][j].max(common[i][j + 1]),
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut lines: Vec<(char, &str)> = Vec::new();
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            lines.push((' ', a[i]));
            (i, j) = (i + 1, j + 1);
        } else if i < a.len() && (j == b.len() || common[i + 1][j] >= common[i][j + 1]) {
            lines.push(('-', a[i]));
            i += 1;
        } else {
            lines.push(('+', b[j]));
            j += 1;
        }
    }
    let near = |at: usize| {
        let from = at.saturating_sub(AROUND);
        let to = (at + AROUND + 1).min(lines.len());
        lines[from..to].iter().any(|(sign, _)| *sign != ' ')
    };
    let mut out = format!("{path}\n");
    let mut gap = false;
    for (at, (sign, line)) in lines.iter().enumerate() {
        if near(at) {
            if std::mem::take(&mut gap) {
                out.push_str("  ...\n");
            }
            out.push_str(format!("{sign} {line}").trim_end());
            out.push('\n');
        } else {
            gap = true;
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// What GitHub does for nothing today

impl GitHub<'_> {
    /// From one question about the last runs. `None` when there is nothing to say.
    fn waste(&self) -> Option<String> {
        let answer = self.gh.json("actions/runs?per_page=100").ok()?;
        waste_in(answer["workflow_runs"].as_array()?)
    }
}

fn waste_in(runs: &[Value]) -> Option<String> {
    let at = |v: &Value| OffsetDateTime::parse(v.as_str()?, &Rfc3339).ok();
    let took = |run: &Value| -> i64 {
        let (from, to) = (at(&run["run_started_at"]), at(&run["updated_at"]));
        match (from, to) {
            (Some(from), Some(to)) => (to - from).whole_minutes().max(0),
            _ => 0,
        }
    };
    let done = |run: &Value| run["status"] == "completed" && run["conclusion"] != "cancelled";
    let mut minutes = 0;
    let mut counted = HashSet::new();
    // The same commit in the same workflow, for the push and for the pull request.
    let mut same: HashMap<(u64, &str), Vec<&Value>> = HashMap::new();
    for run in runs.iter().filter(|r| done(r)) {
        let id = run["workflow_id"].as_u64().unwrap_or(0);
        same.entry((id, run["head_sha"].as_str().unwrap_or_default()))
            .or_default()
            .push(run);
    }
    let mut twice = 0;
    for runs in same.values() {
        let of = |event: &str| runs.iter().find(|r| r["event"] == event);
        if let (Some(_), Some(second)) = (of("push"), of("pull_request")) {
            twice += 1;
            counted.insert(second["id"].as_u64());
            minutes += took(second);
        }
    }
    // Another commit of the branch came before it ended, and it went on all the same.
    let mut replaced = 0;
    for run in runs.iter().filter(|r| done(r)) {
        let newer = runs.iter().any(|other| {
            other["workflow_id"] == run["workflow_id"]
                && other["head_branch"] == run["head_branch"]
                && other["event"] == run["event"]
                && other["head_sha"] != run["head_sha"]
                && at(&other["created_at"]) > at(&run["created_at"])
                && at(&other["created_at"]) < at(&run["updated_at"])
        });
        if newer && counted.insert(run["id"].as_u64()) {
            replaced += 1;
            minutes += took(run);
        }
    }
    if twice + replaced == 0 {
        return None;
    }
    let mut parts = Vec::new();
    if twice > 0 {
        parts.push(format!(
            "{} the same commit for the push and again for the pull request",
            if twice == 1 {
                "1 checked".into()
            } else {
                format!("{twice} checked")
            }
        ));
    }
    if replaced > 0 {
        parts.push(format!(
            "{replaced} went on although a newer push had replaced them"
        ));
    }
    Some(format!(
        "Of the last {} on GitHub, {}. That took {}.",
        count_of(runs.len(), "run"),
        parts.join(", and "),
        count_of(minutes as usize, "minute")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_diff_shows_the_change_and_what_is_around_it() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\n";
        let new = "a\nb\nc\nd\nX\nf\ng\nh\nY\n";
        assert_eq!(
            diff("f", old, new),
            "f\n  ...\n  c\n  d\n- e\n+ X\n  f\n  g\n  h\n+ Y\n"
        );
    }

    #[test]
    fn waste_is_counted_once() {
        let run = |id: u64, event: &str, sha: &str, from: &str, to: &str| {
            json!({"id": id, "workflow_id": 1, "head_sha": sha, "head_branch": "feat", "event": event,
                "status": "completed", "conclusion": "success",
                "created_at": format!("2026-01-01T10:{from}:00Z"),
                "run_started_at": format!("2026-01-01T10:{from}:00Z"),
                "updated_at": format!("2026-01-01T10:{to}:00Z")})
        };
        let runs = [
            run(1, "push", "a", "00", "10"),
            run(2, "pull_request", "a", "00", "09"),
            run(3, "push", "b", "05", "15"),
        ];
        let said = waste_in(&runs).unwrap();
        assert!(said.contains("1 checked the same commit"), "{said}");
        assert!(said.contains("1 went on"), "{said}");
        assert!(said.contains("19 minutes"), "{said}");
        assert_eq!(waste_in(&runs[2..]), None);
    }
}
