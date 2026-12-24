//! Did a failed check already fail in the same way on the base? Only then is the failure not from this
//! change, and it doesn't hold a push.
//!
//! That can be proven for the tools of [`super::known_tool`] and for nothing else: a test or a build
//! can fail for many reasons and says little about what it didn't get to. The whole check runs on
//! the base for the proof, and only when the answer can still decide something.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

use preci_core::config::{CheckDef, CheckKind, OnNoResources};
use preci_core::hash::canonical_hash;
use preci_core::proc::command;
use preci_core::report::{CheckStatus, Failure, Novelty, OnBase, Resource};
use preci_flaky::{History, fingerprint};
use serde::{Deserialize, Serialize};

use super::known_tool::{self, Finding, Known, Run, known};
use super::{Ctx, Ran, make_room, run_single};
use crate::prep::{self, Prepared};
use crate::probe::BaseWorktree;

/// How long all checks together may take on the base.
const BUDGET: Duration = Duration::from_secs(5 * 60);
/// Short, because the installed packages can change without a trace.
const VALID: Duration = Duration::from_secs(60 * 60);
/// Goes up when an old answer can't be used.
const FORMAT: u32 = 2;

const OTHER: &str = "preci can compare only eslint, prettier, tsc and ruff, and the command has to be one of them and nothing else";

/// How often each finding is there. Where it stands in its file doesn't count.
type Found = BTreeMap<String, u32>;

fn key(f: &Finding) -> String {
    format!("{}\n{}", f.file, f.what)
}

fn count(findings: &[Finding]) -> Found {
    let mut found = Found::new();
    for f in findings {
        *found.entry(key(f)).or_insert(0) += 1;
    }
    found
}

/// A failed check of this run that can be compared.
struct Here {
    known: Known,
    findings: Vec<Finding>,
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
    found: Found,
}

impl Ctx<'_> {
    /// Ask the base about the failed checks and label what they found.
    pub(super) async fn compare_with_base(
        &self,
        ran: &mut [Ran],
        prepared: &HashMap<String, Prepared>,
        history: Option<&History>,
        notes: &mut Vec<String>,
    ) {
        let Some(base) = self.label_base.as_deref() else {
            return;
        };
        // A signed result says what the commit does, and its rules are the org's.
        if self.opts.at.is_some() {
            return;
        }
        let mut open: Vec<usize> = Vec::new();
        for (at, r) in ran.iter().enumerate() {
            match self.standing(r) {
                Standing::Fine => {}
                Standing::Holds => return,
                Standing::Open => open.push(at),
            }
        }
        let until = Instant::now() + BUDGET;
        // What nobody has to run anything for comes first: one of them settles it.
        let mut here: Vec<(usize, Here)> = Vec::new();
        for at in open {
            let r = &ran[at];
            let def = &self.selected[&r.name];
            let known = match known(&self.repo.root, def) {
                Some(known) => known,
                None if matches!(def.kind, CheckKind::Lint | CheckKind::Typecheck) => {
                    Err(OTHER.into())
                }
                None => return,
            };
            match self.comparable(r, known, prepared, base, until).await {
                Ok(one) => here.push((at, one)),
                Err(on_base) => {
                    ran[at].on_base = Some(on_base);
                    return;
                }
            }
        }
        here.sort_by_key(|(at, _)| ran[*at].exec.duration_ms);
        let mut worktree = None;
        for (at, here) in here {
            let r = &mut ran[at];
            let p = &prepared[&r.name];
            let answer = self
                .ask(r, &here, p, base, until, &mut worktree, notes)
                .await;
            let passed = matches!(answer, Answer::Passed);
            self.label(r, &here, answer);
            if let Some(h) = history {
                for f in &r.failures {
                    // When the check fails there too, a new finding is not saved as passed: one more
                    // of an old kind has the fingerprint of the old one, which fails.
                    let there = match f.novelty {
                        Novelty::BaseFailing => false,
                        Novelty::New if passed => true,
                        _ => continue,
                    };
                    let _ = h.record(&f.fingerprint, &format!("base:{base}"), base, there);
                }
            }
            if !matches!(r.on_base, Some(OnBase::Same)) {
                return;
            }
        }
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
        let def = &self.selected[&r.name];
        self.same_surroundings(def, &known, base).map_err(unclear)?;
        if known.tool.name == "tsc" {
            self.types_are_whole(r, &known, until)
                .await
                .map_err(unclear)?;
        }
        let root = &self.repo.root;
        let findings = read(root, &known, &prepared[&r.name], &r.exec).map_err(unclear)?;
        let version = self.version(&known).map_err(unclear)?;
        let saved_as = self.installed(&known).map(|installed| {
            canonical_hash(&(
                (FORMAT, env!("CARGO_PKG_VERSION"), std::env::consts::OS),
                (base, &r.name, &prepared[&r.name].def),
                (known.tool.name, version, installed),
            ))
        });
        Ok(Here {
            known,
            findings,
            saved_as,
        })
    }

    /// Whether the tool finds the same settings and packages on the base as here.
    fn same_surroundings(&self, def: &CheckDef, known: &Known, base: &str) -> Result<(), String> {
        let root = &self.repo.root;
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
        let git = |e: &dyn std::fmt::Display| format!("git can't say what changed ({e})");
        let changed = self.repo.changed(base).map_err(|e| git(&e))?;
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
        let tracked = self.repo.tracked().map_err(|e| git(&e))?;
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
            return Ok(());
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
            None => Ok(()),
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

    /// Whether tsc lists all that it can find, and reads nothing that the base doesn't have.
    async fn types_are_whole(&self, r: &Ran, known: &Known, until: Instant) -> Result<(), String> {
        let root = &self.repo.root;
        let mut said = Vec::new();
        for flag in ["--showConfig", "--listFilesOnly"] {
            let mut def = self.selected[&r.name].clone();
            let tsc = root.join("node_modules/typescript/bin/tsc");
            def.run = vec!["node".into(), tsc.to_string_lossy().into_owned()];
            def.run.extend(known.args.iter().cloned());
            def.run.push(flag.into());
            (def.shell, def.report, def.parser) = (false, None, None);
            let def = prep::prepare_plain(root, &def).def;
            let dir = self.run_dir.join("base").join(format!("{}{flag}", r.name));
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
        let roots = [Some(root.clone()), std::fs::canonicalize(root).ok()];
        let mut read = Vec::new();
        for path in said[1].lines().map(str::trim).filter(|l| !l.is_empty()) {
            let file = roots
                .iter()
                .flatten()
                .find_map(|root| known_tool::in_repo(root, path));
            match file {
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
        match self.ignored(&read)? {
            Some(file) => Err(format!("tsc reads {file}, which is not in the commit")),
            None => Ok(()),
        }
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
    #[allow(clippy::too_many_arguments)]
    async fn ask(
        &self,
        r: &Ran,
        here: &Here,
        p: &Prepared,
        base: &str,
        until: Instant,
        worktree: &mut Option<BaseWorktree>,
        notes: &mut Vec<String>,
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
        if worktree.is_none() {
            let made = crate::verify::worktree::folder_of(self.repo).and_then(|home| {
                crate::probe::sweep_stale(self.repo, &home, Duration::from_secs(60 * 60));
                BaseWorktree::create(self.repo, &home, &format!("base-{}-all", self.id), base)
            });
            match made {
                Ok(made) => *worktree = Some(made),
                Err(e) => {
                    notes.push(format!("the base could not be checked out: {e:#}"));
                    return Answer::Unclear("the base could not be checked out".into());
                }
            }
        }
        let Some(worktree) = worktree else {
            return Answer::Unclear("the base could not be checked out".into());
        };
        let answer = self.run_there(r, here, p, worktree, left).await;
        if let (Answer::Failed(proof), Some(file)) = (&answer, &file) {
            save(file, proof);
        }
        answer
    }

    /// Run the whole check on the base.
    async fn run_there(
        &self,
        r: &Ran,
        here: &Here,
        p: &Prepared,
        worktree: &BaseWorktree,
        left: Duration,
    ) -> Answer {
        let unclear = |why: &str| Answer::Unclear(why.to_string());
        // A check that ran there before may have changed something.
        if !worktree.changes().is_ok_and(|changes| changes.is_empty()) {
            return unclear("the files of the base were changed by another check");
        }
        let root = worktree.root();
        let limit = p.def.timeout.map_or(left, |t| t.min(left));
        make_room(&prep::cwd_of(root, &p.def), p.report.as_ref());
        let dir = self.run_dir.join("base").join(format!("{}-all", r.name));
        let options = self.run_options();
        let exec = run_single(&r.name, &p.def, root, dir, Some(limit), &options).await;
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
        match read(root, &here.known, p, &exec) {
            Ok(findings) => Answer::Failed(Proof {
                exit_code: exec.exit_code,
                found: count(&findings),
            }),
            Err(why) => Answer::Unclear(format!("on the base, {why}")),
        }
    }

    fn label(&self, r: &mut Ran, here: &Here, answer: Answer) {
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
                r.on_base = unclear(why);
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
        let found = count(&here.findings);
        let is_new = |f: &Finding| {
            let key = key(f);
            found[&key] > proof.found.get(&key).copied().unwrap_or(0)
        };
        let any_new = here.findings.iter().any(is_new);
        for f in &mut r.failures {
            let mut same = here
                .findings
                .iter()
                .filter(|one| {
                    one.line == f.line
                        && f.file
                            .as_deref()
                            .is_some_and(|file| file.replace('\\', "/") == one.file)
                })
                .peekable();
            f.novelty = match (any_new, same.peek().is_some()) {
                (false, _) => Novelty::BaseFailing,
                // One more of the same kind: nobody can say which of them it is.
                (true, true) if same.any(is_new) => Novelty::New,
                (true, true) => Novelty::BaseFailing,
                (true, false) => Novelty::Unknown,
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

fn read(
    root: &Path,
    known: &Known,
    p: &Prepared,
    exec: &preci_runner::CheckExecution,
) -> Result<Vec<Finding>, String> {
    let cwd = prep::cwd_of(root, &p.def);
    let report = p
        .report
        .as_ref()
        .map(|spec| (spec, prep::report_path(&cwd, spec)));
    known.read(&Run {
        root,
        cwd: &cwd,
        exit_code: exec.exit_code,
        log: &exec.log_path,
        report: report.as_ref().map(|(spec, path)| (*spec, path.as_path())),
    })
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
