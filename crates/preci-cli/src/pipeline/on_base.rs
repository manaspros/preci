//! Did a failed check already fail in the same way on the base? Only then is the failure not from this
//! change, and it doesn't hold a push.
//!
//! That can be proven for the tools of [`super::known_tool`] and for nothing else: a test or a build
//! can fail for many reasons and says little about what it didn't get to. The whole check runs on
//! the base for the proof, and only when the answer can still decide something.
//!
//! A push has a time limit, so the base is asked while other checks still run. The answer counts only
//! at the end, when it is clear that no file changed meanwhile.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use indexmap::IndexMap;
use preci_core::config::{CheckDef, CheckKind, OnNoResources};
use preci_core::git::{Line, Moved, Repo};
use preci_core::hash::canonical_hash;
use preci_core::proc::command;
use preci_core::report::{CheckStatus, Failure, Novelty, OnBase, Resource};
use preci_flaky::{History, fingerprint};
use preci_index::Index;
use preci_runner::cache::{PassCache, Snapshot};
use preci_runner::{CheckExecution, Deadline, safe_name};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::error::TryRecvError;

use super::known_tool::{self, Finding, Known, known};
use super::progress::Progress;
use super::tries::{Found, Tries};
use super::{Ctx, Ran, run_single};
use crate::prep::{self, Prepared};
use crate::probe::BaseWorktree;

/// How long all checks together may take on the base.
const BUDGET: Duration = Duration::from_secs(5 * 60);
/// Short, because the installed packages can change without a trace.
const VALID: Duration = Duration::from_secs(60 * 60);
/// Goes up when an old answer can't be used.
const FORMAT: u32 = 3;

const OTHER: &str = "preci can compare only eslint, prettier, tsc and ruff, and the command has to be one of them and nothing else";

/// The lines on which each finding is.
type Places = BTreeMap<String, Vec<Option<u32>>>;

fn key(file: &str, what: &str) -> String {
    format!("{file}\n{what}")
}

fn places(findings: &[Finding]) -> Places {
    let mut places = Places::new();
    for f in findings {
        places
            .entry(key(&f.file, &f.what))
            .or_default()
            .push(f.line);
    }
    places
}

/// A failed check of this run that can be compared.
struct Here {
    known: Known,
    findings: Vec<Finding>,
    /// The files with findings that the base has, too.
    files: BTreeMap<String, There>,
    /// The name of the saved answer. `None`: nobody can say when it would be out of date.
    saved_as: Option<String>,
}

/// What the check did on the base.
enum Answer {
    Passed,
    Failed(Proof),
    /// It says nothing, for this reason.
    Unclear(String),
}

/// The only answer that is saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Proof {
    exit_code: Option<i32>,
    found: Places,
}

/// A file of this run, as the base has it. Only a tracked regular file of the base has one, under
/// the very name that the tool gave: no link on the way, and the same upper and lower case.
struct There {
    name: String,
    /// `None`: the push doesn't change what is in it.
    moved: Option<Moved>,
}

/// What a finding of this run is, compared with the base.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Is {
    /// Proven to be on the base.
    Old,
    /// The base doesn't have it, or the push wrote its line.
    New,
    /// Nobody can tell, for this reason.
    Unclear(String),
}

/// Whether it is proven that each finding is on the base. This is the only place that says so.
fn compare(here: &Here, proof: &Proof) -> Vec<Is> {
    let mut left = proof.found.clone();
    let one = |f: &Finding| {
        let there = here.files.get(&f.file);
        let name = there.map_or(&f.file, |there| &there.name);
        let Some(lines) = left.get_mut(&key(name, &f.what)) else {
            return Is::New;
        };
        let file = &f.file;
        let Some(there) = there else {
            return Is::Unclear(format!("{file} is no file of the base under this name"));
        };
        // A formatter looks at whole files, and so says nothing about lines.
        let moved = there
            .moved
            .as_ref()
            .filter(|_| !here.known.tool.whole_files);
        let line = match (moved, f.line.filter(|_| !f.in_cell || moved.is_none())) {
            (None, _) => f.line,
            (Some(_), None) => {
                return Is::Unclear(format!(
                    "a finding in {file} names no line, and the push changes that file"
                ));
            }
            (Some(Moved::OtherLineEnds), _) => {
                return Is::Unclear(format!(
                    "{file} has line ends that are no LF or CRLF, and the push changes that file"
                ));
            }
            (Some(moved), Some(line)) => match moved.line(line) {
                Line::Was(line) => Some(line),
                Line::Written => return Is::New,
                Line::Unsure => {
                    return Is::Unclear(format!(
                        "nothing shows that line {line} of {file} is an old line and not a copy"
                    ));
                }
            },
        };
        match lines.iter().position(|l| *l == line) {
            Some(at) => {
                lines.swap_remove(at);
                Is::Old
            }
            None => Is::New,
        }
    };
    here.findings.iter().map(one).collect()
}

/// A question that was asked while other checks still ran.
struct Early {
    found: Option<Found>,
    exit_code: Option<i32>,
    said: Result<(Here, Answer), OnBase>,
}

/// What is known of the base by now.
#[derive(Default)]
pub(super) struct Asked {
    early: HashMap<String, Early>,
    /// The base commit, for all checks that run there.
    worktree: Option<Arc<BaseWorktree>>,
    /// How much of [`BUDGET`] is gone.
    spent: Duration,
    notes: Vec<String>,
}

/// git and the disk can take long, and the checks that still run don't wait for them.
async fn aside<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(work).await {
        Ok(done) => done,
        Err(e) => std::panic::resume_unwind(e.into_panic()),
    }
}

impl Ctx<'_> {
    /// Whether anybody is asked about the base at all, and about which commit.
    fn base_to_ask(&self) -> Option<&str> {
        // A signed result says what the commit does, and its rules are the org's.
        self.label_base
            .as_deref()
            .filter(|_| self.opts.at.is_none())
    }

    /// Ask the base about the checks that fail, while others still run. `done` gives each check that
    /// is done, and `None` once there is nothing to wait for any more.
    pub(super) async fn ask_meanwhile(
        &self,
        mut done: UnboundedReceiver<Option<CheckExecution>>,
        tries: &Tries,
        prepared: &HashMap<String, Prepared>,
        hashes: &HashMap<String, String>,
        env: &BTreeMap<String, String>,
    ) -> Asked {
        let mut asked = Asked::default();
        // Without a limit there is time for it when the checks are done, and then it is clear
        // whether the answer still matters.
        let Some(base) = self.base_to_ask().filter(|_| self.opts.deadline.is_some()) else {
            return asked;
        };
        let mut before = None;
        let mut open: Vec<Ran> = Vec::new();
        loop {
            let next = match open.is_empty() {
                true => done.recv().await.flatten(),
                false => match done.try_recv() {
                    Ok(next) => next,
                    Err(TryRecvError::Disconnected) => None,
                    Err(TryRecvError::Empty) => {
                        // The shortest one first: it may settle it.
                        open.sort_by_key(|r| std::cmp::Reverse(r.exec.duration_ms));
                        let Some(r) = open.pop() else { continue };
                        let ask = self.ask_early(r, prepared, base, &mut asked);
                        match Deadline::bound(self.opts.deadline, ask).await {
                            Some(true) => continue,
                            // It holds the push, whatever the base says about the others.
                            Some(false) | None => return asked,
                        }
                    }
                },
            };
            let Some(exec) = next else { return asked };
            if exec.status != CheckStatus::Failed && exec.status != CheckStatus::TimedOut {
                continue;
            }
            let Some(p) = prepared.get(&exec.name) else {
                continue;
            };
            let Some(read) = tries.of(&exec) else {
                continue;
            };
            let mut one = [self.entry(exec, p, read)];
            let look = self.novelty_before(&mut one, hashes, env, base, &mut before);
            if Deadline::bound(self.opts.deadline, look).await.is_none() {
                return asked;
            }
            let [r] = one;
            match self.standing(&r) {
                Standing::Fine => {}
                Standing::Open if self.tool_of(&r.name).is_some() => open.push(r),
                // The push is held, so there is nothing more to ask.
                Standing::Holds | Standing::Open => return asked,
            }
        }
    }

    /// Ask about `r`. False when it holds the push.
    async fn ask_early(
        &self,
        mut r: Ran,
        prepared: &HashMap<String, Prepared>,
        base: &str,
        asked: &mut Asked,
    ) -> bool {
        let Some(known) = self.tool_of(&r.name) else {
            return false;
        };
        let started = Instant::now();
        let until = started + BUDGET.saturating_sub(asked.spent);
        let said = match self.comparable(&r, known, prepared, base, until).await {
            Ok(here) => {
                let p = &prepared[&r.name];
                let answer = self.ask(&r, &here, p, base, until, asked).await;
                Ok((here, answer))
            }
            Err(on_base) => Err(on_base),
        };
        asked.spent += started.elapsed();
        if let Ok((here, answer)) = &said {
            self.label(&mut r, here, answer);
        }
        let old = r.on_base == Some(OnBase::Same);
        let early = Early {
            found: r.found,
            exit_code: r.exec.exit_code,
            said,
        };
        asked.early.insert(r.name, early);
        old
    }

    /// Fill in what this computer knows of the failures from before.
    async fn novelty_before(
        &self,
        ran: &mut [Ran],
        hashes: &HashMap<String, String>,
        env: &BTreeMap<String, String>,
        base: &str,
        before: &mut Option<Before>,
    ) {
        if before.is_none() {
            let (repo, commit) = (self.repo.clone(), base.to_string());
            let files = match self.opts.fresh {
                true => None,
                false => aside(move || Snapshot::of_commit(&repo, &commit).ok()).await,
            };
            let settings = preci_agents::settings::load_default();
            let index = Index::open(&self.paths.index_db).ok();
            let history = index
                .filter(|_| settings.flaky)
                .and_then(|_| History::open(&self.paths.index_db).ok());
            *before = Some(Before { files, history });
        }
        let Some(Before { files, history }) = before else {
            return;
        };
        let Some(history) = history else { return };
        self.classify(ran, history, hashes);
        if let Some(files) = files {
            self.new_if_passed_with(files, ran, &PassCache::open(self.paths), env);
        }
    }

    /// The tool that `check` runs, or why its findings can't be compared. `None`: a failure says too
    /// little about what the check didn't get to.
    fn tool_of(&self, check: &str) -> Option<Result<Known, String>> {
        let def = &self.selected[check];
        match known(&self.repo.root, def) {
            None if matches!(def.kind, CheckKind::Lint | CheckKind::Typecheck) => {
                Some(Err(OTHER.into()))
            }
            known => known,
        }
    }

    /// Ask the base about the failed checks and label what they found.
    pub(super) async fn compare_with_base(
        &self,
        ran: &mut [Ran],
        prepared: &HashMap<String, Prepared>,
        history: Option<&History>,
        mut asked: Asked,
        progress: &Progress,
        notes: &mut Vec<String>,
    ) {
        let Some(base) = self.base_to_ask() else {
            return;
        };
        let mut open: Vec<usize> = Vec::new();
        let mut settled = false;
        for (at, r) in ran.iter().enumerate() {
            match self.standing(r) {
                Standing::Fine => {}
                Standing::Holds => settled = true,
                Standing::Open => open.push(at),
            }
        }
        settled |= open.iter().any(|at| self.tool_of(&ran[*at].name).is_none());
        let until = Instant::now() + BUDGET.saturating_sub(asked.spent);
        // What nobody has to run anything for comes first: one of them settles it.
        let mut here: Vec<(usize, Here, Option<Answer>)> = Vec::new();
        for at in open {
            let r = &ran[at];
            let early = asked.early.remove(&r.name);
            let early = early.filter(|e| e.found == r.found && e.exit_code == r.exec.exit_code);
            let said = match (early, self.tool_of(&r.name)) {
                (Some(early), _) => early.said.map(|(here, answer)| (here, Some(answer))),
                // Nothing is asked for a push that is held anyway.
                (None, None) => continue,
                (None, Some(_)) if settled => continue,
                (None, Some(known)) => {
                    let here = self.comparable(r, known, prepared, base, until).await;
                    here.map(|here| (here, None))
                }
            };
            match said {
                Ok((one, answer)) => here.push((at, one, answer)),
                Err(on_base) => {
                    ran[at].on_base = Some(on_base);
                    settled = true;
                }
            }
        }
        here.sort_by_key(|(at, _, answer)| (answer.is_none(), ran[*at].exec.duration_ms));
        for (at, here, answer) in here {
            let r = &mut ran[at];
            let answer = match answer {
                Some(answer) => answer,
                None if settled => continue,
                None => {
                    let p = &prepared[&r.name];
                    self.ask(r, &here, p, base, until, &mut asked).await
                }
            };
            self.label(r, &here, &answer);
            // Only now is it known that no file changed while the base was asked.
            if r.on_base == Some(OnBase::Same) {
                progress.old(&r.name);
            }
            if let Some(h) = history {
                for f in &r.failures {
                    // When the check fails there too, a new finding is not saved as passed: one more
                    // of an old kind has the fingerprint of the old one, which fails.
                    let there = match f.novelty {
                        Novelty::BaseFailing => false,
                        Novelty::New if matches!(answer, Answer::Passed) => true,
                        _ => continue,
                    };
                    let _ = h.record(&f.fingerprint, &format!("base:{base}"), base, there);
                }
            }
            settled |= r.on_base != Some(OnBase::Same);
        }
        notes.append(&mut asked.notes);
    }

    /// What `r` means for a push before anybody asks the base.
    fn standing(&self, r: &Ran) -> Standing {
        match r.status {
            CheckStatus::Failed => {}
            CheckStatus::TimedOut => return Standing::Holds,
            _ => return Standing::Fine,
        }
        let shortage = r.resources.as_ref().and_then(|u| u.shortage.as_ref());
        if let Some(short) = shortage {
            let goes = short.computer
                && r.failures.is_empty()
                && (short.of == Resource::Time || self.on_no_resources == OnNoResources::Push);
            return if goes {
                Standing::Fine
            } else {
                Standing::Holds
            };
        }
        let new = r.failures.iter().any(|f| f.novelty == Novelty::New);
        if new || r.not_started.is_some() || r.eval.is_some() {
            return Standing::Holds;
        }
        Standing::Open
    }

    /// What the failed check `r` found, or why the base can't be asked about it.
    async fn comparable(
        &self,
        r: &Ran,
        known: Result<Known, String>,
        prepared: &HashMap<String, Prepared>,
        base: &str,
        until: Instant,
    ) -> Result<Here, OnBase> {
        let unclear = |why: String| OnBase::Unclear { why };
        if self.required_centrally(&r.name) {
            return Err(OnBase::Required);
        }
        if let Some(host) = &r.ran_on {
            return Err(unclear(format!("the check ran on the build host {host}")));
        }
        let known = known.map_err(unclear)?;
        let around = self.surroundings();
        let (def, tool) = (self.selected[&r.name].clone(), known.clone());
        let commit = base.to_string();
        let changed = aside(move || around.same_on(&def, &tool, &commit)).await;
        let changed = changed.map_err(unclear)?;
        if known.tool.name == "tsc" {
            self.types_are_whole(r, &known, until)
                .await
                .map_err(unclear)?;
        }
        let findings = match &r.found {
            Some(found) => found.clone().map_err(unclear)?,
            None => return Err(unclear("nobody read what it found".into())),
        };
        let named: BTreeSet<String> = findings.iter().map(|f| f.file.clone()).collect();
        let (repo, from) = (self.repo.clone(), base.to_string());
        let files = aside(move || as_on_base(&repo, &from, &named, &changed)).await;
        let files = files.map_err(|e| unclear(git_fails(&e)))?;
        let (around, tool) = (self.surroundings(), known.clone());
        let (version, installed) =
            aside(move || (around.version(&tool), around.installed(&tool))).await;
        let version = version.map_err(unclear)?;
        let saved_as = installed.map(|installed| {
            canonical_hash(&(
                (FORMAT, env!("CARGO_PKG_VERSION"), std::env::consts::OS),
                (base, &r.name, &prepared[&r.name].def),
                (known.tool.name, version, installed),
            ))
        });
        Ok(Here {
            known,
            findings,
            files,
            saved_as,
        })
    }

    fn surroundings(&self) -> Surroundings {
        Surroundings {
            repo: self.repo.clone(),
            all_checks: self.all_checks.clone(),
        }
    }

    /// Whether tsc lists all that it can find, and reads nothing that the base doesn't have.
    async fn types_are_whole(&self, r: &Ran, known: &Known, until: Instant) -> Result<(), String> {
        let root = &self.repo.root;
        if self.left(until).is_zero() {
            return Err("there is not enough time to ask the base".into());
        }
        let mut said = Vec::new();
        for flag in ["--showConfig", "--listFilesOnly"] {
            let mut def = self.selected[&r.name].clone();
            let tsc = root.join("node_modules/typescript/bin/tsc");
            def.run = vec!["node".into(), tsc.to_string_lossy().into_owned()];
            def.run.extend(known.args.iter().cloned());
            def.run.push(flag.into());
            (def.shell, def.report, def.parser) = (false, None, None);
            let def = prep::prepare_plain(root, &def).def;
            let name = safe_name(&r.name);
            let dir = self.run_dir.join("base").join(format!("{name}{flag}"));
            let left = self.left(until).min(Duration::from_secs(60));
            let exec = run_single(&r.name, &def, root, dir, Some(left), &self.run_options()).await;
            if exec.status != CheckStatus::Passed {
                return Err(format!("`tsc {flag}` doesn't work here"));
            }
            said.push(std::fs::read_to_string(&exec.log_path).unwrap_or_default());
        }
        let config: serde_json::Value = serde_json::from_str(&said[0])
            .map_err(|e| format!("preci can't read `tsc --showConfig` ({e})"))?;
        let options = &config["compilerOptions"];
        if options["noEmit"] != true && !known.args.iter().any(|a| a == "--noEmit") {
            return Err("tsc writes files, so run it with `--noEmit`".into());
        }
        if options["declaration"] == true || options["composite"] == true {
            return Err("tsc looks at declarations only when all types are right".into());
        }
        if !options["tsBuildInfoFile"].is_null() {
            return Err("tsc saves a file in a folder of its own (`tsBuildInfoFile`)".into());
        }
        let mut read = Vec::new();
        for path in said[1].lines().map(str::trim).filter(|l| !l.is_empty()) {
            match known_tool::in_repo(root, path) {
                Some(file) if file.starts_with("node_modules/") => {}
                Some(file) if file.contains("/node_modules/") => {
                    return Err(format!("{file} is not there on the base"));
                }
                Some(file) => read.push(file),
                None => {}
            }
        }
        if read.is_empty() {
            return Err("tsc doesn't say which files it reads".into());
        }
        let around = self.surroundings();
        match aside(move || around.ignored(&read)).await? {
            Some(file) => Err(format!("tsc reads {file}, which is not in the commit")),
            None => Ok(()),
        }
    }

    /// The time that is left, for the push as well.
    fn left(&self, until: Instant) -> Duration {
        let left = until.saturating_duration_since(Instant::now());
        let push = self
            .opts
            .deadline
            .map(|d| d.at.saturating_duration_since(Instant::now()));
        push.map_or(left, |push| left.min(push))
    }

    /// The saved answer for this base commit, or a run there.
    async fn ask(
        &self,
        r: &Ran,
        here: &Here,
        p: &Prepared,
        base: &str,
        until: Instant,
        asked: &mut Asked,
    ) -> Answer {
        let folder = self.paths.cache.join("base");
        let file = here
            .saved_as
            .as_ref()
            .map(|key| folder.join(format!("{key}.json")));
        if !self.opts.fresh
            && let Some(proof) = file.as_deref().and_then(saved)
        {
            return Answer::Failed(proof);
        }
        let left = self.left(until);
        // It takes about as long there as here.
        if Duration::from_millis(r.exec.duration_ms) > left {
            return Answer::Unclear("there is not enough time to run it on the base".into());
        }
        let worktree = match &asked.worktree {
            Some(worktree) => Arc::clone(worktree),
            None => {
                let (repo, commit) = (self.repo.clone(), base.to_string());
                let name = format!("base-{}-all", self.id);
                let made = aside(move || {
                    let home = crate::verify::worktree::folder_of(&repo)?;
                    crate::probe::sweep_stale(&repo, &home, Duration::from_secs(60 * 60));
                    BaseWorktree::create(&repo, &home, &name, &commit)
                });
                match made.await {
                    Ok(made) => Arc::clone(asked.worktree.insert(Arc::new(made))),
                    Err(e) => {
                        let note = format!("the base could not be checked out: {e:#}");
                        asked.notes.push(note);
                        return Answer::Unclear("the base could not be checked out".into());
                    }
                }
            }
        };
        let answer = self.run_there(r, p, &worktree, left).await;
        if let (Answer::Failed(proof), Some(file)) = (&answer, &file) {
            save(file, proof);
        }
        answer
    }

    /// Run the whole check on the base.
    async fn run_there(
        &self,
        r: &Ran,
        p: &Prepared,
        worktree: &Arc<BaseWorktree>,
        left: Duration,
    ) -> Answer {
        let unclear = |why: &str| Answer::Unclear(why.to_string());
        // A check that ran there before may have changed something.
        let files = Arc::clone(worktree);
        let changes = aside(move || files.changes()).await;
        if !changes.is_ok_and(|changes| changes.is_empty()) {
            return unclear("the files of the base were changed by another check");
        }
        let root = worktree.root();
        let limit = p.def.timeout.map_or(left, |t| t.min(left));
        let name = safe_name(&r.name);
        let dir = self.run_dir.join("base").join(format!("{name}-all"));
        let (exec, read) = self
            .run_once(&r.name, p, &p.def, root, dir, Some(limit))
            .await;
        if exec.unfinished() || exec.status == CheckStatus::TimedOut {
            return unclear("the check did not finish on the base in time");
        }
        if exec
            .resources
            .as_ref()
            .is_some_and(|u| u.shortage.is_some())
        {
            return unclear("this computer lacked the memory or disk space to run it on the base");
        }
        if exec.status == CheckStatus::Passed {
            return Answer::Passed;
        }
        let found = read.and_then(|read| read.found);
        match found.unwrap_or_else(|| Err("nobody read what it found".into())) {
            Ok(findings) => Answer::Failed(Proof {
                exit_code: exec.exit_code,
                found: places(&findings),
            }),
            Err(why) => Answer::Unclear(format!("on the base, {why}")),
        }
    }

    fn label(&self, r: &mut Ran, here: &Here, answer: &Answer) {
        let unclear = |why: String| Some(OnBase::Unclear { why });
        // For a tool without a parser, the failures are only lines that look like errors.
        if !r.failures.iter().any(|f| f.file.is_some()) {
            let kind = self.selected[&r.name].kind;
            r.failures = here
                .findings
                .iter()
                .map(|f| failure(&r.name, kind, f))
                .collect();
        }
        let proof = match answer {
            Answer::Unclear(why) => {
                r.on_base = unclear(why.clone());
                return;
            }
            Answer::Passed => {
                for f in &mut r.failures {
                    f.novelty = Novelty::New;
                }
                return;
            }
            Answer::Failed(proof) => proof,
        };
        let compared = compare(here, proof);
        let any_new = compared.contains(&Is::New);
        let unsure = compared.iter().find_map(|is| match is {
            Is::Unclear(why) => Some(why),
            _ => None,
        });
        if !any_new && let Some(why) = unsure {
            r.on_base = unclear(why.clone());
            return;
        }
        for f in &mut r.failures {
            let of_it = here.findings.iter().zip(&compared).filter(|(one, _)| {
                one.line == f.line
                    && f.file
                        .as_deref()
                        .is_some_and(|file| file.replace('\\', "/") == one.file)
            });
            let same: Vec<&Is> = of_it.map(|(_, is)| is).collect();
            f.novelty = match (any_new, same.is_empty()) {
                (false, _) => Novelty::BaseFailing,
                (true, true) => Novelty::Unknown,
                (true, false) if same.contains(&&Is::New) => Novelty::New,
                (true, false) if same.iter().any(|is| matches!(is, Is::Unclear(_))) => {
                    Novelty::Unknown
                }
                (true, false) => Novelty::BaseFailing,
            };
        }
        if any_new {
            return;
        }
        r.on_base = match proof.exit_code == r.exec.exit_code {
            true => Some(OnBase::Same),
            false => unclear("it ends with another exit code on the base".into()),
        };
    }
}

fn failure(check: &str, kind: CheckKind, found: &Finding) -> Failure {
    let mut failure = Failure {
        check: check.to_string(),
        kind,
        test_id: None,
        file: Some(found.file.clone()),
        line: found.line,
        message: found.what.clone(),
        detail: None,
        log_lines: None,
        novelty: Novelty::Unknown,
        fingerprint: String::new(),
    };
    failure.fingerprint = fingerprint(&failure);
    failure
}

/// What can be found out without the run, on another thread.
struct Surroundings {
    repo: Repo,
    all_checks: IndexMap<String, CheckDef>,
}

/// The files among `named` that the base has too, under this name or, with nothing in them changed,
/// under an older one. `changed`: the files that differ from the base.
fn as_on_base(
    repo: &Repo,
    base: &str,
    named: &BTreeSet<String>,
    changed: &BTreeSet<String>,
) -> preci_core::git::Result<BTreeMap<String, There>> {
    let entries = repo.tree_entries(base)?.into_iter();
    // A link has a mode of its own, and nothing under a linked folder is listed.
    let regular: BTreeSet<String> = entries
        .filter(|e| e.mode.starts_with("100"))
        .map(|e| e.path)
        .collect();
    let touched: BTreeSet<String> = named
        .iter()
        .filter(|f| regular.contains(*f) && changed.contains(*f))
        .cloned()
        .collect();
    let mut moved = repo.moved_lines(base, &touched)?;
    let mut renamed = match named.iter().all(|f| regular.contains(f)) {
        true => BTreeMap::new(),
        false => repo.renamed(base)?,
    };
    let there = |file: &String| {
        let there = if regular.contains(file) {
            There {
                name: file.clone(),
                moved: moved.remove(file),
            }
        } else {
            let name = renamed.remove(file).filter(|old| regular.contains(old))?;
            There { name, moved: None }
        };
        Some((file.clone(), there))
    };
    Ok(named.iter().filter_map(there).collect())
}

fn git_fails(e: &dyn std::fmt::Display) -> String {
    format!("git can't say what changed ({e})")
}

impl Surroundings {
    /// Whether the tool finds the same settings and packages on the base as here. Returns the files
    /// that differ from it.
    fn same_on(
        &self,
        def: &CheckDef,
        known: &Known,
        base: &str,
    ) -> Result<BTreeSet<String>, String> {
        let root = &self.repo.root;
        // It goes out with this push, and so does what it broke.
        if !crate::resolve::on_a_remote(&self.repo, base) {
            let short = &base[..base.len().min(7)];
            return Err(format!(
                "the base commit {short} is on no remote, so its failures can be new there"
            ));
        }
        for needs in self.needs(def) {
            let harmless = self
                .all_checks
                .get(&needs)
                .and_then(|def| known_tool::known(root, def));
            if !matches!(harmless, Some(Ok(_))) {
                return Err(format!(
                    "the check needs `{needs}`, whose files are not there on the base"
                ));
            }
        }
        let changed = self.repo.changed(base).map_err(|e| git_fails(&e))?;
        if let Some(folder) = changed.folders.iter().next() {
            return Err(format!("nobody can say which files changed in {folder}"));
        }
        // The base uses the installed packages of this folder, so those are the same on both sides.
        if let Some(file) = changed
            .files
            .iter()
            .find(|f| crate::verify::worktree::is_manifest(f))
        {
            return Err(format!("{file} changed, and so may the installed packages"));
        }
        if let Some(file) = changed.files.iter().find(|f| known.is_settings(f)) {
            return Err(format!("{file} changed, and so may the rules"));
        }
        let tracked = self.repo.tracked().map_err(|e| git_fails(&e))?;
        let tracked: Vec<String> = tracked.into_iter().map(|t| t.path).collect();
        let cwd = prep::cwd_of(root, def);
        let all: BTreeSet<&str> = tracked.iter().map(String::as_str).collect();
        for dir in cwd.ancestors().take_while(|dir| dir.starts_with(root)) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let file = entry.path();
                let file = file
                    .strip_prefix(root)
                    .unwrap_or(&file)
                    .to_string_lossy()
                    .replace('\\', "/");
                if known.is_settings(&file)
                    && !all.contains(file.as_str())
                    && entry.path().is_file()
                {
                    return Err(format!(
                        "{file} is not in the commit, so the base has other rules"
                    ));
                }
            }
        }
        if let Some(why) = known.unclear_settings(root, &tracked) {
            return Err(why);
        }
        if known.tool.package.is_none() {
            return Ok(changed.files);
        }
        if let Some(dir) = known_tool::nested_packages(root, &cwd) {
            return Err(format!(
                "the packages of {} are not there on the base",
                dir.display()
            ));
        }
        match known_tool::package_in_repo(root)? {
            Some(name) => Err(format!(
                "the package {name} is a folder of this repo, and the base would use it as it is here"
            )),
            None => Ok(changed.files),
        }
    }

    /// All checks that have to run before `def`.
    fn needs(&self, def: &CheckDef) -> BTreeSet<String> {
        let mut all = BTreeSet::new();
        let mut open = def.depends_on.clone();
        while let Some(name) = open.pop() {
            if let Some(def) = self.all_checks.get(&name) {
                open.extend(def.depends_on.iter().filter(|n| !all.contains(*n)).cloned());
            }
            all.insert(name);
        }
        all
    }

    /// The first of `files` that git ignores.
    fn ignored(&self, files: &[String]) -> Result<Option<String>, String> {
        let fails = |e: std::io::Error| format!("git can't say which files it ignores ({e})");
        let mut git = self.repo.command();
        git.args(["check-ignore", "-z", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = git.spawn().map_err(fails)?;
        let input = files.join("\0") + "\0";
        let stdin = child.stdin.take();
        let write =
            std::thread::spawn(move || stdin.map(|mut pipe| pipe.write_all(input.as_bytes())));
        let out = child.wait_with_output().map_err(fails)?;
        let _ = write.join();
        match out.status.code() {
            Some(1) => Ok(None),
            Some(0) => {
                let text = String::from_utf8_lossy(&out.stdout).into_owned();
                Ok(text.split('\0').next().map(str::to_string))
            }
            _ => Err("git can't say which files it ignores".into()),
        }
    }

    fn version(&self, known: &Known) -> Result<String, String> {
        let name = known.tool.name;
        let Some(package) = known.tool.package else {
            let program = name.split(' ').next().unwrap_or(name);
            let out = command(program)
                .arg("--version")
                .stdin(Stdio::null())
                .output();
            let out = out.ok().filter(|out| out.status.success());
            let out = out.ok_or_else(|| format!("`{program} --version` doesn't work"))?;
            return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
        };
        let file = self
            .repo
            .root
            .join("node_modules")
            .join(package)
            .join("package.json");
        let json: Option<serde_json::Value> = std::fs::read(file)
            .ok()
            .and_then(|text| serde_json::from_slice(&text).ok());
        let version = json.and_then(|json| json["version"].as_str().map(str::to_string));
        version.ok_or_else(|| format!("{package} is not in the packages of the repo's main folder"))
    }

    /// What says which packages are installed.
    fn installed(&self, known: &Known) -> Option<String> {
        if known.tool.package.is_none() {
            return Some(String::new());
        }
        let dir = self.repo.root.join("node_modules");
        let lists = [
            ".package-lock.json",
            ".modules.yaml",
            ".yarn-integrity",
            ".yarn-state.yml",
        ];
        let texts: Vec<Option<Vec<u8>>> = lists
            .iter()
            .map(|name| std::fs::read(dir.join(name)).ok())
            .collect();
        texts
            .iter()
            .any(Option::is_some)
            .then(|| canonical_hash(&texts))
    }
}

/// What is known from before about the base.
struct Before {
    files: Option<Snapshot>,
    history: Option<History>,
}

enum Standing {
    /// It doesn't hold a push.
    Fine,
    /// It holds one, whatever the base does.
    Holds,
    /// The base decides.
    Open,
}

fn saved(file: &Path) -> Option<Proof> {
    let age = SystemTime::now().duration_since(file.metadata().ok()?.modified().ok()?);
    if age.is_ok_and(|age| age > VALID) {
        return None;
    }
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

/// Best effort: without it the check runs there again.
fn save(file: &Path, proof: &Proof) {
    if let Some(dir) = file.parent() {
        for old in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let changed = old.metadata().and_then(|m| m.modified());
            let age = changed.map(|at| SystemTime::now().duration_since(at).unwrap_or_default());
            if age.is_ok_and(|age| age > VALID) {
                let _ = std::fs::remove_file(old.path());
            }
        }
    }
    if let Ok(text) = serde_json::to_vec(proof) {
        let _ = preci_core::atomic::write(file, text);
    }
}
