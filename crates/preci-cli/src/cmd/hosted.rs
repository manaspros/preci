//! `preci hosted`: what GitHub Actions does for this repo, and which of its jobs can be skipped
//! after a passing run here ([`plan`]). `off` turns the workflows that only check off, for everyone
//! who uses the repo, and `on` takes that back.
//!
//! Everything goes through the user's own `gh`. Only a person can change something here. What
//! preci turned off is remembered in the state folder of the repo, but whether a workflow is on is
//! always asked from GitHub.

use std::path::PathBuf;

use base64::Engine as _;
use clap::{Args, Subcommand};
use dialoguer::{Confirm, Select};
use preci_core::config::{Config, Where};
use preci_core::git::Repo;
use preci_core::paths::PreciPaths;
use preci_core::repo_name::RepoName;
use preci_discover::hosted::{self, HostedWorkflow};
use preci_discover::skip;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ci::clean_name;
use super::ci::gh::{Gh, GhError};
use super::setup::cannot_ask_now;
use super::store::fail;
use crate::ux::theme;

mod plan;

pub(crate) use plan::{versions, workflow_texts};

#[derive(Args, Debug, Default)]
pub struct HostedArgs {
    /// Take back what preci changed in the workflow files.
    #[arg(long)]
    pub undo: bool,
    /// Print the plan and the change as JSON, and ask nothing.
    #[arg(long)]
    pub agent: bool,
    /// Write the change of the files without asking. An agent can do that only on a branch.
    #[arg(long, short = 'y')]
    pub yes: bool,
    #[command(subcommand)]
    pub what: Option<What>,
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum What {
    /// Turn the workflows that only check off on GitHub, for everyone. Asks first.
    Off,
    /// Turn the workflows on again that preci turned off.
    On,
    /// Delete the marks on GitHub that nobody needs any more. Started after a push.
    #[command(hide = true)]
    Clean { remote: String },
}

const FOLDER: &str = ".github/workflows/";
/// What GitHub calls a workflow that somebody turned off.
const OFF: &str = "disabled_manually";

type Outcome<T> = Result<T, String>;

pub fn hosted(args: HostedArgs) -> i32 {
    let repo = match super::open_repo() {
        Ok(Some(r)) => r,
        Ok(None) => return fail(super::NOT_A_REPO.trim_start_matches("preci: ")),
        Err(e) => return fail(super::with_doctor(&e)),
    };
    if let Some(What::Clean { remote }) = &args.what {
        return match crate::hosted_mark::clean(&repo, remote) {
            Ok(_) => 0,
            Err(why) => {
                super::hook::log_error("hosted", Some(&repo.root), "clean", &why);
                fail(why)
            }
        };
    }
    // Whatever it changes, it changes for everybody.
    if args.what.is_some() && super::approve::agent_started_this() {
        let command = if args.what == Some(What::On) {
            "`preci hosted on`"
        } else {
            "`preci hosted off`"
        };
        return fail(format!(
            "this changes GitHub for everyone who uses the repo, so a person has to do it. Ask them to run {command} in a terminal."
        ));
    }
    let done = match args.what {
        Some(What::Off) => GitHub::of(&repo).and_then(|github| github.turn_off()),
        Some(What::On) => GitHub::of(&repo).and_then(|github| github.turn_on()),
        _ => {
            let agent = args.agent || super::approve::agent_started_this();
            let args = HostedArgs { agent, ..args };
            // What is on or off. The plan doesn't need GitHub.
            if !args.agent
                && !args.undo
                && let Err(why) = GitHub::of(&repo).and_then(|github| github.show())
            {
                eprintln!("preci: could not ask GitHub what is on: {why}\n");
            }
            match args.undo {
                true => plan::undo(&repo, &args),
                false => plan::plan(&repo, &args),
            }
        }
    };
    done.unwrap_or_else(fail)
}

// ---------------------------------------------------------------------------------------------
// The question of the setup

/// Whether there is something to decide: workflows, a repo on GitHub, a git hook that checks every
/// push, and no answer so far.
pub(crate) fn undecided(repo: &Repo) -> bool {
    let hook = super::add::install_ctx().and_then(|ctx| Ok(crate::install_state::look(&ctx)?));
    GitHub::of(repo).is_ok()
        && !plan::workflow_texts(repo).is_empty()
        && Off::of(repo).is_none()
        && !crate::hosted_mark::wanted(repo).unwrap_or(true)
        && hook.is_ok_and(|now| now.part("git-hook").works)
}

/// Ask where CI should run, after the parts are set up. What goes wrong here ends with the next
/// command and changes nothing about the setup.
pub(crate) fn ask_where() {
    let Some(repo) = super::open_repo().ok().flatten().filter(undecided) else {
        return;
    };
    const ANSWERS: [&str; 3] = [
        "On this laptop. GitHub runs only what didn't pass here (recommended)",
        "On this laptop, then everything again on GitHub",
        "Only on this laptop (turns the check workflows on GitHub off for everyone)",
    ];
    const FIRST: usize = 0;
    println!();
    let answer = match test_answer(FIRST) {
        Some(answer) => {
            println!("{}", ANSWERS[answer]);
            Some(answer)
        }
        None if cannot_ask_now().is_some() => return,
        None => {
            theme::init();
            Select::with_theme(&theme::theme())
                .with_prompt("Where should CI run for your pushes?")
                .items(ANSWERS)
                .default(FIRST)
                .interact_on_opt(&console::Term::stdout())
                .unwrap_or(None)
        }
    };
    let done = match answer {
        // Both show what would change, and do it only after a yes.
        Some(0) => plan::plan(&repo, &HostedArgs::default()),
        Some(2) => GitHub::of(&repo).and_then(|github| github.turn_off()),
        _ => {
            println!("GitHub runs everything as before. To change that later: preci hosted");
            return;
        }
    };
    if let Err(why) = done {
        eprintln!("preci: {why}");
    }
}

/// Stands in for the choice, so that tests need no terminal: a number, or nothing for Enter. Debug
/// builds only.
fn test_answer(first: usize) -> Option<usize> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let says = std::env::var("PRECI_TEST_WHERE").ok()?;
    Some(says.parse().unwrap_or(first).min(2))
}

// ---------------------------------------------------------------------------------------------
// What preci turned off

/// The workflows that preci turned off on GitHub from this clone.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Off {
    /// `acme/app`.
    pub repo: String,
    pub workflows: Vec<OffWorkflow>,
    /// The same for the repos that `origin` was before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub others: Vec<Off>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct OffWorkflow {
    pub id: u64,
    pub name: String,
}

impl Off {
    fn file(repo: &Repo) -> PathBuf {
        PreciPaths::for_repo(repo).state.join("hosted-off.json")
    }

    /// `None` when nothing is off.
    pub fn of(repo: &Repo) -> Option<Off> {
        Off::load(repo).filter(|off| !off.workflows.is_empty())
    }

    fn load(repo: &Repo) -> Option<Off> {
        serde_json::from_slice(&std::fs::read(Off::file(repo)).ok()?).ok()
    }

    /// What is off in the repo that is called `slug` now and has the workflows `now`. An id is there
    /// only once on GitHub, so it tells a repo with a new name from another one.
    fn in_repo(repo: &Repo, slug: &str, now: &[Listed]) -> Off {
        let mut all: Vec<Off> = Vec::new();
        if let Some(mut first) = Off::load(repo) {
            let others = std::mem::take(&mut first.others);
            all.push(first);
            all.extend(others);
        }
        let is_it = |off: &Off| match off
            .workflows
            .iter()
            .any(|w| now.iter().any(|n| n.id == w.id))
        {
            true => true,
            false => off.repo == slug,
        };
        let (mine, others): (Vec<Off>, Vec<Off>) = all.into_iter().partition(is_it);
        let mut out = Off {
            repo: slug.to_string(),
            workflows: vec![],
            others: others
                .into_iter()
                .filter(|o| !o.workflows.is_empty())
                .collect(),
        };
        for w in mine.into_iter().flat_map(|off| off.workflows) {
            if !out.has(w.id) {
                out.workflows.push(w);
            }
        }
        out
    }

    fn print_others(&self) {
        for other in &self.others {
            println!(
                "In {}, which `origin` was before, preci turned off {}. To turn it on there:",
                other.repo,
                other.names().join(", ")
            );
            for w in &other.workflows {
                println!("  gh workflow enable {} -R {}", w.id, other.repo);
            }
        }
    }

    fn save(&self, repo: &Repo) -> Outcome<()> {
        let file = Off::file(repo);
        let text = serde_json::to_vec_pretty(self).map_err(|e| e.to_string());
        let saved = text.and_then(|text| {
            let dir = file.parent().map_or(Ok(()), std::fs::create_dir_all);
            dir.and_then(|()| preci_core::atomic::write(&file, text))
                .map_err(|e| e.to_string())
        });
        saved.map_err(|e| {
            format!(
                "could not remember what is off in {} ({e}). Run `preci doctor`.",
                preci_core::paths::shown(&file)
            )
        })
    }

    pub fn names(&self) -> Vec<&str> {
        self.workflows.iter().map(|w| w.name.as_str()).collect()
    }
}

/// Whether everything in `off` is still off on GitHub.
pub(crate) fn still_off(repo: &Repo, off: &Off) -> Outcome<bool> {
    let all = GitHub::of(repo)?.workflows()?;
    let is_off = |id| all.iter().any(|w| w.id == id && w.state == OFF);
    Ok(off.workflows.iter().all(|w| is_off(w.id)))
}

/// Said after the git hook was removed.
pub(crate) fn warn_without_hook() {
    let Some(off) = super::open_repo().ok().flatten().and_then(|r| Off::of(&r)) else {
        return;
    };
    eprintln!(
        "preci: {} is off on GitHub, and now nothing checks a push from here either. Run `preci hosted on` to turn it on again.",
        off.names().join(", ")
    );
}

// ---------------------------------------------------------------------------------------------
// What GitHub says

struct GitHub<'a> {
    repo: &'a Repo,
    gh: Gh,
    name: RepoName,
    slug: String,
}

struct Listed {
    id: u64,
    name: String,
    /// `.github/workflows/ci.yml`. GitHub's own workflows have another folder.
    path: String,
    state: String,
}

impl Listed {
    fn file(&self) -> &str {
        self.path.strip_prefix(FOLDER).unwrap_or(&self.path)
    }

    fn shown(&self) -> String {
        format!("{} ({})", self.name, self.file())
    }
}

/// What to do about one workflow that is on.
struct Judged {
    workflow: Listed,
    /// Why it stays on. `None`: it only checks.
    keep: Option<String>,
}

impl<'a> GitHub<'a> {
    fn of(repo: &'a Repo) -> Outcome<GitHub<'a>> {
        let name = RepoName::of_remote(repo, "origin")
            .filter(|name| name.host() == "github.com")
            .ok_or("the remote `origin` is not a repo on github.com, so there are no GitHub workflows to look at. Run `git remote -v` to see where it points.")?;
        Ok(GitHub {
            repo,
            gh: Gh::new(repo, &name, "preci hosted"),
            slug: name.slug().to_string(),
            name,
        })
    }

    fn gh_with_limit(&self, limit: std::time::Duration) -> Gh {
        Gh::new(self.repo, &self.name, "preci hosted").with_limit(limit)
    }

    fn json(&self, rest: &str) -> Outcome<Value> {
        self.gh.json(rest).map_err(|e| self.gh.explain(&e))
    }

    fn workflows(&self) -> Outcome<Vec<Listed>> {
        let all = self.gh.list("actions/workflows", "workflows");
        let all = all.map_err(|e| self.gh.explain(&e))?;
        let text = |v: &Value| clean_name(v.as_str().unwrap_or_default());
        Ok(all
            .items
            .iter()
            .filter_map(|w| {
                Some(Listed {
                    id: w["id"].as_u64()?,
                    name: text(&w["name"]),
                    path: text(&w["path"]),
                    state: text(&w["state"]),
                })
            })
            .collect())
    }

    /// The file as the default branch has it. `None`: it isn't there.
    fn text_of(&self, path: &str, branch: &str) -> Outcome<Option<String>> {
        let answer = match self
            .gh
            .json(&format!("contents/{path}?ref={}", in_url(branch)))
        {
            Ok(answer) => answer,
            Err(GhError::NotFound) => return Ok(None),
            Err(e) => return Err(self.gh.explain(&e)),
        };
        let packed: String = answer["content"].as_str().unwrap_or_default().into();
        let packed: String = packed.split_whitespace().collect();
        let bytes = base64::engine::general_purpose::STANDARD.decode(packed);
        Ok(bytes.ok().and_then(|bytes| String::from_utf8(bytes).ok()))
    }

    /// What some branch or rule wants before a merge, and which one it is.
    fn required(&self, default: &str) -> Outcome<Required> {
        let names = |list: &Value, key: Option<&str>| -> Vec<String> {
            let items = list.as_array().into_iter().flatten();
            let name = |v: &Value| key.map_or(v.clone(), |key| v[key].clone());
            items
                .filter_map(|v| name(v).as_str().map(str::to_string))
                .collect()
        };
        let mut all = Required::default();
        let by_branch = |all: &mut Required, about: &Value, name: &str| {
            let old = &about["protection"]["required_status_checks"];
            let mut checks = names(&old["contexts"], None);
            checks.extend(names(&old["checks"], Some("context")));
            all.checks
                .extend(checks.into_iter().map(|c| (c, format!("`{name}`"))));
        };
        let by_rules = |all: &mut Required, rules: &Value, who: &str| {
            for rule in rules.as_array().into_iter().flatten() {
                let about = &rule["parameters"];
                let checks = names(&about["required_status_checks"], Some("context"));
                all.checks
                    .extend(checks.into_iter().map(|c| (c, who.to_string())));
                if rule["type"] == "workflows" {
                    let files = names(&about["workflows"], Some("path"));
                    all.workflows
                        .extend(files.into_iter().map(|f| (f, who.to_string())));
                }
            }
        };
        let branch = in_url(default);
        by_branch(
            &mut all,
            &self.json(&format!("branches/{branch}"))?,
            default,
        );
        let rules = self.rules(&format!("rules/branches/{branch}?per_page=100"))?;
        by_rules(&mut all, &rules, &format!("`{default}`"));
        // A release branch can want them, too, and a rule can be about branches that come later.
        for about in self.pages("branches?protected=true")? {
            let name = clean_name(about["name"].as_str().unwrap_or_default());
            by_branch(&mut all, &about, &name);
        }
        for set in self.pages("rulesets?includes_parents=true")? {
            let about_code = set["target"].as_str().is_none_or(|t| t == "branch");
            let Some(id) = set["id"].as_u64().filter(|_| about_code) else {
                continue;
            };
            if set["enforcement"] == "disabled" {
                continue;
            }
            let about = self.rules(&format!("rulesets/{id}?includes_parents=true"))?;
            let name = clean_name(set["name"].as_str().unwrap_or_default());
            by_rules(&mut all, &about["rules"], &format!("the rule `{name}`"));
        }
        Ok(all)
    }

    /// `Null` when the plan of the repo has no rules.
    fn rules(&self, rest: &str) -> Outcome<Value> {
        match self.gh.json(rest) {
            Ok(rules) => Ok(rules),
            Err(GhError::Other(why)) if why.contains("Upgrade to GitHub") => Ok(Value::Null),
            Err(e) => Err(self.gh.explain(&e)),
        }
    }

    /// A list that GitHub sends in parts, without saying how long it is.
    fn pages(&self, rest: &str) -> Outcome<Vec<Value>> {
        let mut all = Vec::new();
        for page in 1..=10 {
            let page = match page {
                1 => String::new(),
                n => format!("&page={n}"),
            };
            let got = self.rules(&format!("{rest}&per_page=100{page}"))?;
            let got = got.as_array().cloned().unwrap_or_default();
            let last = got.len() < 100;
            all.extend(got);
            if last {
                break;
            }
        }
        Ok(all)
    }

    /// The workflows that are on, each with what it is.
    fn judged(&self, workflows: Vec<Listed>, branch: &str) -> Outcome<Vec<Judged>> {
        let mut read: Vec<(Listed, Result<Vec<HostedWorkflow>, String>)> = Vec::new();
        for workflow in workflows {
            let texts = match workflow.path.starts_with(FOLDER) {
                true => self.texts(&workflow, branch)?,
                false => Err("GitHub runs it by itself, without a file in the repo".into()),
            };
            read.push((workflow, texts));
        }
        let required = self.required(branch)?;
        let waiting: Vec<(HostedWorkflow, String)> = read
            .iter()
            .flat_map(|(w, texts)| {
                let texts = texts.iter().flatten().filter(|t| !t.after.is_empty());
                texts.map(|t| (t.clone(), w.name.clone()))
            })
            .collect();
        Ok(read
            .into_iter()
            .map(|(workflow, texts)| {
                let keep = match &texts {
                    Err(why) => Some(why.clone()),
                    Ok(texts) => keep_one(&workflow, texts, &required, &waiting),
                };
                Judged { workflow, keep }
            })
            .collect())
    }

    /// What the default branch has, and what is here when that is there, too. `Err` inside: why it
    /// can't be judged.
    fn texts(
        &self,
        workflow: &Listed,
        branch: &str,
    ) -> Outcome<Result<Vec<HostedWorkflow>, String>> {
        let Some(there) = self.text_of(&workflow.path, branch)? else {
            return Ok(Err(format!("its file is not on `{branch}`")));
        };
        let here = std::fs::read_to_string(self.repo.root.join(&workflow.path)).ok();
        let read = |text: String| hosted::read(&self.repo.root, workflow.file(), &text);
        let all: Result<Vec<_>, _> = [Some(there), here]
            .into_iter()
            .flatten()
            .map(read)
            .collect();
        Ok(all.map_err(|e| format!("preci can't read its file: {}", clean_name(&e))))
    }

    // -----------------------------------------------------------------------------------------
    // The three commands

    fn show(&self) -> Outcome<i32> {
        let all = self.workflows()?;
        if all.is_empty() {
            println!("{} has no workflows on GitHub.", self.slug);
            return Ok(0);
        }
        let off = Off::in_repo(self.repo, &self.slug, &all);
        let by_preci = |id| off.has(id);
        println!("Workflows of {} on GitHub:\n", self.slug);
        for w in &all {
            let state = match w.state.as_str() {
                "active" => "on".to_string(),
                OFF if by_preci(w.id) => "off, turned off by preci".to_string(),
                OFF => format!(
                    "off, not turned off by preci here. To turn it on: gh workflow enable {}",
                    w.id
                ),
                "disabled_inactivity" => format!(
                    "off, because nothing happened in the repo for a while. To turn it on: gh workflow enable {}",
                    w.id
                ),
                other => other.replace('_', " "),
            };
            println!("  {}: {state}", w.shown());
        }
        let any_mine = all.iter().any(|w| w.state == OFF && by_preci(w.id));
        println!();
        if any_mine {
            println!("Turn on what preci turned off: preci hosted on\n");
        }
        off.print_others();
        Ok(0)
    }

    fn turn_off(&self) -> Outcome<i32> {
        let hook = super::add::install_ctx().and_then(|ctx| Ok(crate::install_state::look(&ctx)?));
        if !hook.is_ok_and(|now| now.part("git-hook").works) {
            return Err("the git hook doesn't work in this repo, so nothing at all would check a push. Run `preci add git-hook`, then `preci hosted off`.".into());
        }
        // Without the checks of this repo nobody can say what is checked nowhere then.
        let resolved = crate::resolve::resolve(self.repo)
            .map_err(|e| format!("nothing changed, because preci can't read the checks of this repo: {e:#}. Run `preci doctor`, then `preci hosted off`."))?;
        let about = self.json("")?;
        if about["permissions"]["push"] != true {
            return Err(format!(
                "your `gh` login has no write access to {}, and only that may turn workflows off. Ask somebody who has it to run `preci hosted off`.",
                self.slug
            ));
        }
        let branch = about["default_branch"].as_str().unwrap_or("main");
        let on: Vec<Listed> = self
            .workflows()?
            .into_iter()
            .filter(|w| w.state == "active")
            .collect();
        let (off, stay): (Vec<_>, Vec<_>) = self
            .judged(on, branch)?
            .into_iter()
            .partition(|j| j.keep.is_none());
        let off: Vec<Listed> = off.into_iter().map(|j| j.workflow).collect();
        if off.is_empty() {
            println!("No workflow of {} can be turned off.", self.slug);
            print_kept(&stay);
            return Ok(0);
        }
        println!("These workflows of {} only check code:\n", self.slug);
        for w in &off {
            println!("  {}", w.shown());
        }
        print_kept(&stay);
        println!(
            "\nTurned off, they run for nobody: this applies to everyone who uses {}, not only to you.",
            self.slug
        );
        println!(
            "Colleagues and forks without preci then have no check at all. Their pushes and pull requests are not checked anywhere."
        );
        let steps = self.not_here(&off, &resolved.config, branch)?;
        if !steps.is_empty() {
            println!("No check on this computer does these steps, so they would run nowhere:\n");
            for step in &steps {
                println!("  {}", clean_name(step));
            }
            println!();
        }
        let gone = only_there(&resolved.config);
        if !gone.is_empty() {
            println!(
                "These checks don't run on this computer, so they may then run nowhere: {}.",
                gone.join(", ")
            );
        }
        println!("To turn it on again, any time: preci hosted on\n");
        let what = match off.len() {
            1 => "Turn this workflow off for everyone?".to_string(),
            n => format!("Turn these {n} workflows off for everyone?"),
        };
        if !ask(&what, false, "preci hosted off")? {
            println!("Nothing changed.");
            return Ok(0);
        }
        self.switch_off(&off)
    }

    /// The steps in the workflows `off` that no check on this computer does.
    fn not_here(&self, off: &[Listed], config: &Config, branch: &str) -> Outcome<Vec<String>> {
        let mut out = Vec::new();
        for w in off {
            let here = std::fs::read_to_string(self.repo.root.join(&w.path)).ok();
            let Some(text) = here.map_or_else(|| self.text_of(&w.path, branch), |t| Ok(Some(t)))?
            else {
                continue;
            };
            let read = skip::read(&self.repo.root, w.file(), &text).map_err(|e| {
                format!(
                    "preci can't read {}: {}. Run `preci hosted`.",
                    w.file(),
                    clean_name(&e)
                )
            })?;
            out.extend(read.not_here(config, crate::hosted_mark::here()));
        }
        Ok(out)
    }

    fn switch_off(&self, off: &[Listed]) -> Outcome<i32> {
        let mut known = Off::in_repo(self.repo, &self.slug, &self.workflows()?);
        let before = known.clone();
        // First, so that a crash in between can't leave one off that nobody remembers.
        for w in off.iter().filter(|w| !known.has(w.id)).collect::<Vec<_>>() {
            known.workflows.push(OffWorkflow {
                id: w.id,
                name: w.name.clone(),
            });
        }
        known.save(self.repo)?;
        let mut failed = Vec::new();
        for w in off {
            if let Err(e) = self.gh.switch_workflow(w.id, false) {
                failed.push(format!("{}: {}", w.name, self.gh.explain(&e)));
            }
        }
        // What `gh` says it did is one thing, what GitHub has now is what counts.
        let now = self.workflows()?;
        let is_off = |id| now.iter().any(|n| n.id == id && n.state == OFF);
        known.workflows.retain(|w| is_off(w.id) || before.has(w.id));
        known.save(self.repo)?;
        let (done, not): (Vec<_>, Vec<_>) = off.iter().partition(|w| is_off(w.id));
        let names = |list: &[&Listed]| {
            let names: Vec<&str> = list.iter().map(|w| w.name.as_str()).collect();
            names.join(", ")
        };
        if !done.is_empty() {
            println!(
                "✓ Off on GitHub: {}. Runs that already started go on.",
                names(&done)
            );
        }
        if !not.is_empty() {
            for why in &failed {
                eprintln!("preci: {why}");
            }
            return Err(format!(
                "still on: {}. Run `gh workflow list -a` to see why, then `preci hosted off`.",
                names(&not)
            ));
        }
        Ok(0)
    }

    fn turn_on(&self) -> Outcome<i32> {
        let now = self.workflows()?;
        let mut known = Off::in_repo(self.repo, &self.slug, &now);
        if known.workflows.is_empty() {
            println!(
                "preci turned nothing off in {} from this clone. To see all workflows, run `preci hosted`.",
                self.slug
            );
            known.print_others();
            return Ok(0);
        }
        let is_off = |all: &[Listed], id| all.iter().any(|n| n.id == id && n.state == OFF);
        let mut failed = Vec::new();
        for w in known.workflows.iter().filter(|w| is_off(&now, w.id)) {
            if let Err(e) = self.gh.switch_workflow(w.id, true) {
                failed.push(format!("{}: {}", w.name, self.gh.explain(&e)));
            }
        }
        let now = self.workflows()?;
        let all = known.clone();
        known.workflows.retain(|w| is_off(&now, w.id));
        known.save(self.repo)?;
        let on: Vec<&str> = all
            .workflows
            .iter()
            .filter(|w| !known.has(w.id))
            .map(|w| w.name.as_str())
            .collect();
        if !on.is_empty() {
            println!("✓ On again: {}. The next push runs it.", on.join(", "));
        }
        if known.workflows.is_empty() {
            known.print_others();
            return Ok(0);
        }
        for why in &failed {
            eprintln!("preci: {why}");
        }
        Err(format!(
            "still off: {}. Run `gh workflow list -a` to see why, then `preci hosted on`.",
            known.names().join(", ")
        ))
    }
}

impl Off {
    fn has(&self, id: u64) -> bool {
        self.workflows.iter().any(|w| w.id == id)
    }
}

/// What has to pass before a merge, each with the branch or the rule that wants it.
#[derive(Default)]
struct Required {
    checks: Vec<(String, String)>,
    /// Files, such as `.github/workflows/ci.yml`.
    workflows: Vec<(String, String)>,
}

/// Why a workflow has to stay on although it may only check.
fn keep_one(
    workflow: &Listed,
    texts: &[HostedWorkflow],
    required: &Required,
    waiting: &[(HostedWorkflow, String)],
) -> Option<String> {
    if let Some(why) = texts.iter().find_map(|t| t.keep.clone()) {
        return Some(clean_name(&why));
    }
    let mut waiting = waiting.iter();
    if let Some((_, other)) = waiting.find(|(w, _)| w.starts_after(&workflow.name, workflow.file()))
    {
        return Some(format!("`{other}` starts after it"));
    }
    let checks = texts.iter().flat_map(|t| &t.checks);
    let instead = "so without it no pull request could be merged. To have its jobs skipped only for commits that passed here: preci hosted";
    let mut files = required.workflows.iter();
    if let Some((_, who)) = files.find(|(path, _)| *path == workflow.path) {
        return Some(format!(
            "{who} wants this workflow before a merge, {instead}"
        ));
    }
    let mut needed = required
        .checks
        .iter()
        .filter(|(context, _)| checks.clone().any(|c| c.may_be(context)));
    let (_, who) = needed.clone().next()?;
    let mut names: Vec<String> = needed
        .by_ref()
        .filter(|(_, other)| other == who)
        .map(|(context, _)| format!("`{}`", clean_name(context)))
        .collect();
    names.sort();
    names.dedup();
    Some(format!(
        "{who} wants {} before a merge, {instead}",
        names.join(", ")
    ))
}

fn print_kept(stay: &[Judged]) {
    if stay.is_empty() {
        return;
    }
    println!("\nThese stay on:\n");
    for Judged { workflow, keep } in stay {
        println!("  {}: {}", workflow.shown(), keep.as_deref().unwrap_or("?"));
    }
}

/// The checks of this repo that never run on this computer.
fn only_there(config: &Config) -> Vec<String> {
    let checks = config.checks.iter();
    checks
        .filter(|(_, def)| def.r#where == Where::Remote)
        .map(|(name, _)| name.clone())
        .collect()
}

/// Whether GitHub skips pull requests, too. Without a person it doesn't.
fn ask_pulls() -> bool {
    const ANSWERS: [&str; 2] = ["Run pull requests on GitHub", "Skip them too"];
    #[cfg(debug_assertions)]
    if let Ok(says) = std::env::var("PRECI_TEST_PULLS") {
        println!("{}", ANSWERS[usize::from(says == "skip")]);
        return says == "skip";
    }
    #[cfg(debug_assertions)]
    if std::env::var_os("PRECI_TEST_SAYS").is_some() {
        return false;
    }
    if cannot_ask_now().is_some() {
        return false;
    }
    theme::init();
    let answer = Select::with_theme(&theme::theme())
        .with_prompt("What should GitHub do with pull requests?")
        .items(ANSWERS)
        .default(0)
        .interact_on_opt(&console::Term::stdout());
    matches!(answer, Ok(Some(1)))
}

/// Ask a person. `again`: the command to run when there is none.
fn ask(what: &str, yes: bool, again: &str) -> Outcome<bool> {
    #[cfg(debug_assertions)]
    if let Ok(says) = std::env::var("PRECI_TEST_SAYS") {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // One answer for each question, and the last one for all that follow.
        static ASKED: AtomicUsize = AtomicUsize::new(0);
        let nth = ASKED.fetch_add(1, Ordering::Relaxed);
        let said = says.split(',').nth(nth).or(says.split(',').next_back());
        println!("{what} {}", said.unwrap_or_default());
        return Ok(said == Some("yes"));
    }
    if let Some(why) = cannot_ask_now() {
        return Err(format!(
            "nothing changed, because {why}. Run `{again}` in a terminal."
        ));
    }
    theme::init();
    Confirm::with_theme(&theme::theme())
        .with_prompt(what)
        .default(yes)
        .interact_on(&console::Term::stdout())
        .map_err(|e| {
            format!(
                "nothing changed, because the question got no answer ({e}). Run `{again}` again."
            )
        })
}

/// A branch name as one part of a URL.
pub(crate) fn in_url(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(b).to_string()
            }
            b => format!("%{b:02X}"),
        })
        .collect()
}
