//! `preci hosted` without a word behind it: which jobs GitHub skips after a passing run here, the
//! change of the workflow files that makes it so, and `--undo`.
//!
//! It only writes files of the repo. Nothing on GitHub changes before the change is merged.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use preci_core::config::{Config, Os, PullRequests};
use preci_core::git::Repo;
use preci_core::report::count_of;
use preci_discover::hosted;
use preci_discover::skip::{self, Claim, Computer, Kept, Planned, Version};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::{FOLDER, GitHub, HostedArgs, Outcome, ask, ask_pulls};
use crate::cmd::ci::clean_name;
use crate::hosted_mark::{default_branch, here};

pub(crate) mod versions;

const CHECKS: &str = ".preci.yml";

/// One job, as it is shown.
struct Line {
    file: String,
    job: String,
    versions: Vec<Version>,
    /// The commands that put more tools there.
    prepares: Vec<String>,
    kept: Option<Kept>,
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
    /// Jobs that a pull request starts and that could be skipped there.
    pulls: Vec<String>,
    /// Files whose pushes to a branch start nothing.
    only_pulls: Vec<String>,
}

/// What happens to pull requests, and why.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pulls {
    Run,
    /// Somebody chose it, in `.preci.yml`.
    Chosen,
    /// GitHub merges only what has the newest commit of the default branch.
    Strict,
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
    let mut config = resolved.config;
    let github = GitHub::of(repo).ok();
    let mut pulls = pulls_of(&config, github.as_ref(), &texts, &default);
    let make = |config: &Config, pulls: Pulls| {
        let hosted_pull_requests = match pulls {
            Pulls::Run => PullRequests::Run,
            _ => PullRequests::Skip,
        };
        let config = Config {
            hosted_pull_requests,
            ..config.clone()
        };
        make(repo, &texts, &config, &default)
    };
    let mut change = make(&config, pulls);

    if args.agent {
        return for_agent(repo, args, &change, &default, pulls);
    }
    print_plan(&change, &versions_here(repo, &change));
    if let Some(line) = github.as_ref().and_then(|g| g.waste()) {
        println!("\n{line}");
    }

    let mut new_checks: Option<String> = None;
    // Another system can hide a failure that only it has, so nobody but a person decides that.
    let claims = claims_of(&change);
    if !claims.is_empty() {
        println!("\n{}", why_ask(&change, &default));
        if ask(
            "Count a pass on this computer for them, too?",
            false,
            "preci hosted",
        )? {
            let new = with_claims(checks_text(repo, checks.as_deref())?, &claims)?;
            config = preci_core::config::parse_config(&new).map_err(|e| e.to_string())?;
            change = make(&config, pulls);
            new_checks = Some(new);
        }
    }
    if pulls == Pulls::Run {
        let with = make(&config, Pulls::Chosen);
        if !with.pulls.is_empty() {
            let slug = github.as_ref().map(|g| g.slug.as_str());
            about_pulls(&with, slug, &default);
            if !args.yes && ask_pulls() {
                let text = match new_checks {
                    Some(text) => text,
                    None => checks_text(repo, checks.as_deref())?,
                };
                let new = skip::skip_pull_requests(&text)
                    .map_err(|why| format!("{why} Then run `preci hosted` again."))?;
                (change, pulls) = (with, Pulls::Chosen);
                new_checks = Some(new);
            }
        }
    }
    if let Some(new) = new_checks {
        change
            .files
            .insert(CHECKS.into(), (checks.unwrap_or_default(), new));
    }

    if change.files.is_empty() {
        println!("\nNo file has to change.");
        print_numbers(&change, pulls);
        return Ok(0);
    }
    println!("\nThe change:\n");
    print!("{}", diff_of(&change));
    explain(&change, &default, pulls);
    print_numbers(&change, pulls);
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
                update: false,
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
    let default = default_branch(repo).map_or_else(|| "main".to_string(), |(_, name)| name);
    for (path, text) in all {
        let without = skip::take_out(&text, &default)
            .map_err(|why| format!("nothing changed. {path}: {}", in_lines(&why)))?;
        if without != text {
            files.insert(path, (text, without));
        }
    }
    let change = Change {
        lines: vec![],
        files,
        left: vec![],
        fewer_runs: vec![],
        pulls: vec![],
        only_pulls: vec![],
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

fn for_agent(
    repo: &Repo,
    args: &HostedArgs,
    change: &Change,
    default: &str,
    pulls: Pulls,
) -> Outcome<i32> {
    let versions = versions_here(repo, change);
    let jobs: Vec<Value> = change.lines.iter().map(|line| {
        let (result, checks, why) = match &line.planned {
            Planned::Skipped { checks, .. } => ("skipped_after_a_pass_here", checks.iter().cloned().collect(), None),
            Planned::OtherSystem { on, claims } => (
                "a_person_decides",
                claims.iter().map(|c| c.check.clone()).collect(),
                Some(format!("it runs on {}, and this computer has {}", name_of(*on), name_of(here()))),
            ),
            Planned::Changed { claims } => (
                "a_person_decides",
                claims.iter().map(|c| c.check.clone()).collect(),
                Some("a step changed after somebody said that a check stands in for it".to_string()),
            ),
            Planned::RunsAfter => ("runs", vec![], Some("nothing here stands in for it".to_string())),
            Planned::Runs(why) => ("runs", vec![], Some(clean_name(why))),
        };
        json!({"file": line.file, "job": line.job, "result": result, "checks": checks, "why": why, "versions": in_words(&line.versions, &versions), "prepares": line.prepares})
    }).collect();
    let mut person_must = Vec::new();
    if !claims_of(change).is_empty() {
        person_must.push(
            "decide whether a pass on this computer counts for jobs on another system or processor, or for a step that changed: run `preci hosted` in a terminal",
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
            "pull_requests": if pulls == Pulls::Run { "run" } else { "skipped_after_a_pass_here" },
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

/// The workflow files as they are here, by name.
pub(crate) fn workflow_texts(repo: &Repo) -> Vec<(String, String)> {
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

fn pulls_of(
    config: &Config,
    github: Option<&GitHub>,
    texts: &[(String, String)],
    default: &str,
) -> Pulls {
    if config.hosted_pull_requests == PullRequests::Skip {
        return Pulls::Chosen;
    }
    if !texts.iter().any(|(_, text)| text.contains("pull_request")) {
        return Pulls::Run;
    }
    let Some(github) = github else {
        return Pulls::Run;
    };
    let gh = github.gh_with_limit(Duration::from_secs(5));
    match crate::hosted_mark::wants_newest(&gh, default) {
        true => Pulls::Strict,
        false => Pulls::Run,
    }
}

fn make(repo: &Repo, texts: &[(String, String)], config: &Config, default: &str) -> Change {
    let mut out = Change {
        lines: vec![],
        files: BTreeMap::new(),
        left: vec![],
        fewer_runs: vec![],
        pulls: vec![],
        only_pulls: vec![],
    };
    let judged: Vec<_> = texts
        .iter()
        .filter_map(|(file, text)| hosted::read(&repo.root, file, text).ok())
        .collect();
    let filter = format!("    branches: [{default}] # added by preci hosted");
    let not_whole = crate::hosted_mark::not_whole(repo, "HEAD");
    for (file, text) in texts {
        // From the file as people wrote it, so that a job which was copied or renamed gets the
        // condition of its own.
        let (own, why) = match skip::take_out(text, default) {
            Ok(own) => (own, None),
            Err(why) => (text.clone(), Some(why)),
        };
        let Ok(mut read) = skip::read(&repo.root, file, &own) else {
            out.left
                .push(format!("{file}: preci can't read it as a workflow"));
            continue;
        };
        let follower = judged.iter().find(|w| w.starts_after(&read.name, file));
        let twin = skip::twin(texts, file);
        let stays = match (&why, follower) {
            (Some(why), _) => {
                out.left.push(format!("{file}: {why}"));
                Some("somebody changed what preci wrote in this file, see below".to_string())
            }
            (None, Some(follower)) => Some(format!(
                "`{}` starts after this workflow and looks at how it ended",
                clean_name(&follower.name)
            )),
            (None, None) => twin
                .map(|other| {
                    format!(
                        "only the case of its file name tells it from {}",
                        clean_name(other)
                    )
                })
                .or_else(|| not_whole.clone()),
        };
        if let Some(why) = stays {
            out.lines.extend(read.jobs.iter().map(|job| Line {
                file: file.clone(),
                job: job.id.clone(),
                versions: vec![],
                prepares: vec![],
                kept: read.kept(job).or(Some(Kept::Other)),
                planned: Planned::Runs(why.clone()),
            }));
            continue;
        }
        let mut done = read.change(&own, config, here(), default);
        // A split only pays when GitHub can skip the new job then.
        let split = read.split(&own, here().os);
        if split != own
            && let Ok(after) = skip::read(&repo.root, file, &split)
        {
            let count = |plan: &skip::Plan| {
                let skipped = plan
                    .iter()
                    .filter(|(_, p)| matches!(p, Planned::Skipped { .. }));
                skipped.count()
            };
            let with = after.change(&split, config, here(), default);
            if count(&with.plan) > count(&done.plan) {
                (read, done) = (after, with);
            }
        }
        out.left.append(&mut done.refused);
        let new = read.tidy(&done.text, default, config, &done.plan);
        // Only a filter on `push` changes when it starts.
        if new.contains(&filter) && !text.contains(&filter) {
            out.fewer_runs.push(file.clone());
        }
        let on_pushes = read.starts_on_pushes(default);
        if read.starts_on_pull_requests() {
            let before = out.pulls.len();
            let skipped = done
                .plan
                .iter()
                .filter(|(_, p)| matches!(p, Planned::Skipped { .. }));
            out.pulls
                .extend(skipped.map(|(id, _)| format!("{file}/{id}")));
            if out.pulls.len() > before && !on_pushes {
                out.only_pulls.push(file.clone());
            }
        }
        for (id, planned) in done.plan {
            let about = read.jobs.iter().find(|j| j.id == id);
            out.lines.push(Line {
                file: file.clone(),
                versions: about.map(|j| j.versions.clone()).unwrap_or_default(),
                prepares: about.map(|j| j.prepares.clone()).unwrap_or_default(),
                kept: about.and_then(|j| read.kept(j)),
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
            Planned::OtherSystem { claims, .. } | Planned::Changed { claims } => {
                Some(claims.clone())
            }
            _ => None,
        })
        .flatten()
        .collect()
}

/// `.preci.yml`. Without the file, the one that `preci init` would write.
fn checks_text(repo: &Repo, text: Option<&str>) -> Outcome<String> {
    if let Some(text) = text {
        return Ok(text.to_string());
    }
    let found = preci_discover::discover_detected(repo);
    let found = found.map_err(|e| format!("{e}. Run `preci init`, then `preci hosted`."))?;
    Ok(crate::cmd::init::render_yml(&found))
}

fn with_claims(mut out: String, claims: &[Claim]) -> Outcome<String> {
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

fn name_of(computer: Computer) -> String {
    let usual = Computer::from(computer.os);
    let processor = match (computer.arm, usual.arm) {
        (true, false) => " with an ARM processor",
        (false, true) => " with an Intel processor",
        _ => "",
    };
    let system = match computer.os {
        Os::Windows => "Windows",
        Os::Macos => "macOS",
        Os::Linux => "Linux",
    };
    format!("{system}{processor}")
}

/// The versions here of what the jobs that can be skipped ask for.
fn versions_here(repo: &Repo, change: &Change) -> BTreeMap<&'static str, String> {
    let shown = change.lines.iter().filter(|l| {
        matches!(
            l.planned,
            Planned::Skipped { .. } | Planned::OtherSystem { .. } | Planned::Changed { .. }
        )
    });
    let programs = shown.flat_map(|l| l.versions.iter().map(|v| v.program));
    versions::of(repo, programs.collect(), None)
}

/// `node-version 20 (here 22.1.0)`
fn in_words(versions: &[Version], here: &BTreeMap<&'static str, String>) -> Vec<String> {
    let words = versions.iter().map(|v| {
        let here = match here.get(v.program) {
            Some(version) => format!("here {version}"),
            None => format!("preci can't tell the version of `{}` here", v.program),
        };
        format!("{} ({here})", clean_name(&v.asked))
    });
    words.collect()
}

/// What there is to say before the question about the claims.
fn why_ask(change: &Change, default: &str) -> String {
    let mut jobs = Vec::new();
    let mut systems = Vec::new();
    let mut steps = Vec::new();
    for line in &change.lines {
        match &line.planned {
            Planned::OtherSystem { on, .. } => {
                jobs.push(format!("{}/{}", line.file, line.job));
                if !systems.contains(&name_of(*on)) {
                    systems.push(name_of(*on));
                }
            }
            Planned::Changed { claims } => {
                steps.extend(claims.iter().map(|c| format!("  {}", clean_name(&c.step))));
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    if !jobs.is_empty() {
        out.push(format!(
            "{} {} on {} on GitHub, and this computer has {}. The same commands run here. What only fails there would then be found on `{default}`.",
            jobs.join(", "),
            if jobs.len() == 1 { "runs" } else { "run" },
            systems.join(" and "),
            name_of(here())
        ));
    }
    if !steps.is_empty() {
        steps.dedup();
        out.push(format!(
            "These steps, or the computer or the tools that they run with, changed after somebody said that a check here stands in for them. Look at what they do now:\n{}",
            steps.join("\n")
        ));
    }
    out.join("\n")
}

/// What there is to say before the question about pull requests. `with`: the change when they are
/// skipped.
fn about_pulls(with: &Change, slug: Option<&str>, default: &str) {
    println!(
        "\nPull requests: GitHub tests one as a merge with the newest `{default}`. preci looks at that only when you push."
    );
    println!(
        "If GitHub skips them too, a pull request that is opened later, when `{default}` has moved, isn't tested again with the newest `{default}`. Where preci sees that a pull request is opened, it prevents this. In a browser it can't."
    );
    println!(
        "Without the rule \"Require branches to be up to date before merging\" GitHub also merges a green pull request after `{default}` moved. With that rule the gap is gone, and preci has nothing to ask: {}",
        slug.map_or_else(
            || "it is under Settings, Rules of the repo".to_string(),
            |slug| format!("https://github.com/{slug}/settings/rules")
        )
    );
    println!(
        "Skipping them saves the run of {} for each pull request, and for each push to its branch.",
        count_of(with.pulls.len(), "job")
    );
    for file in &with.only_pulls {
        println!(
            "{file} starts only for pull requests and on `{default}`, so without this choice preci saves nothing there."
        );
    }
}

fn print_plan(change: &Change, here: &BTreeMap<&'static str, String>) {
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
                println!(
                    "  skipped  {name} (checked here by {}{})",
                    checks.join(", "),
                    tools_of(line, here)
                );
            }
            Planned::OtherSystem { on, .. } => {
                println!(
                    "  runs     {name}: it is for {}, you decide below{}",
                    name_of(*on),
                    tools_of(line, here)
                );
            }
            Planned::Changed { .. } => println!(
                "  runs     {name}: a step, its computer or its tools changed after somebody said that a check here stands in for it, you decide below{}",
                tools_of(line, here)
            ),
            Planned::RunsAfter => println!("  runs     {name}: nothing here stands in for it"),
            Planned::Runs(why) => println!("  runs     {name}: {}", clean_name(why)),
        }
    }
    for why in &change.left {
        println!("\n{}", in_lines(why));
    }
    if count == 0 {
        println!(
            "\nGitHub can't skip any of these jobs yet: each one does something that no check here does."
        );
    }
}

/// `; it asks for node-version 20 (here 22.1.0); it first runs rustup default 1.80`
fn tools_of(line: &Line, here: &BTreeMap<&'static str, String>) -> String {
    let mut out = String::new();
    if !line.versions.is_empty() {
        let versions = in_words(&line.versions, here).join(", ");
        out.push_str(&format!("; it asks for {versions}"));
    }
    if !line.prepares.is_empty() {
        let prepares: Vec<String> = line.prepares.iter().map(|p| clean_name(p)).collect();
        out.push_str(&format!("; it first runs `{}`", prepares.join("`, `")));
    }
    out
}

/// The end of the plan: what everybody gets.
fn print_numbers(change: &Change, pulls: Pulls) {
    let all = change.lines.len();
    let mut skipped = 0;
    let (mut system, mut acts, mut unknown, mut other) = (0, 0, 0, 0);
    for line in &change.lines {
        match (&line.planned, line.kept) {
            (Planned::Skipped { .. }, _) => skipped += 1,
            (Planned::OtherSystem { .. }, _) => system += 1,
            (_, Some(Kept::Acts)) => acts += 1,
            (_, Some(Kept::Unknown)) => unknown += 1,
            _ => other += 1,
        }
    }
    let when = match pulls {
        _ if skipped == 0 => "",
        Pulls::Run if !change.pulls.is_empty() => {
            ", for a push that passed here to a branch without an open pull request"
        }
        _ => ", for a push that passed here",
    };
    println!(
        "\nGitHub can skip from now on: {}{when}",
        count_of(skipped, "job")
    );
    let why: Vec<String> = [
        (system, "for another system"),
        (acts, "with a deploy, a release or write access"),
        (unknown, "that preci doesn't fully understand"),
        (other, "for another reason, see above"),
    ]
    .iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, why)| format!("{n} {why}"))
    .collect();
    let why = match why.is_empty() {
        true => String::new(),
        false => format!(" ({})", why.join(", ")),
    };
    println!(
        "GitHub keeps running: {}{why}",
        count_of(all - skipped, "job")
    );
    println!(
        "Somebody without preci gets everything: {}",
        count_of(all, "job")
    );
}

/// `text` without what a terminal would act on, each line for itself.
fn in_lines(text: &str) -> String {
    let lines: Vec<String> = text
        .lines()
        .map(|line| {
            let pad = &line[..line.len() - line.trim_start().len()];
            format!("{pad}{}", clean_name(line.trim_start()))
        })
        .collect();
    lines.join("\n")
}

fn explain(change: &Change, default: &str, pulls: Pulls) {
    println!();
    if change
        .lines
        .iter()
        .any(|l| matches!(l.planned, Planned::Skipped { .. }))
    {
        println!(
            "A job is skipped only for a commit that passed here. Pushes to `{default}` and tags run everything. So does a commit that nobody checked, such as one that was pushed with `git push --no-verify`. If the same commit passed before, GitHub still knows that and skips."
        );
        if !change.pulls.is_empty() {
            println!(
                "{}",
                match pulls {
                    Pulls::Run => "GitHub runs every pull request in full. While one is open, it also runs the pushes to its branch in full, because a skipped run could hide that the full one failed.".to_string(),
                    Pulls::Chosen => format!(
                        "GitHub skips them for a pull request, too. One that is opened after `{default}` moved may not be tested with it."
                    ),
                    Pulls::Strict => format!(
                        "GitHub skips them for a pull request, too, because `{default}` takes only branches that are up to date."
                    ),
                }
            );
        }
        println!("Everyone who can write to the repo can also set such a mark by hand.");
        println!(
            "A check here sees files that git ignores, and GitHub doesn't have them. To check a clean copy of your commit: preci verify"
        );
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
