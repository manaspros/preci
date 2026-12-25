//! Does a failed check fail in the same way on the base? Only then is the failure not from this
//! change, and it doesn't hold a push.
//!
//! The whole check runs on the base for that, once per base commit. This happens only when the
//! answer can still decide something: a run that passes, or fails for something known to be new,
//! waits for nothing here.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use preci_core::config::{CheckKind, OnNoResources};
use preci_core::hash::canonical_hash;
use preci_core::report::{CheckStatus, Novelty, OnBase, Resource};
use preci_digest::compare::{Findings, ReadFrom, findings};
use preci_flaky::History;
use serde::{Deserialize, Serialize};

use super::{Ctx, Ran, make_room, read_check, run_single};
use crate::prep::Prepared;
use crate::probe::BaseWorktree;

/// How long all checks together may take on the base.
const BUDGET: Duration = Duration::from_secs(5 * 60);
/// A program that was missing can be there tomorrow.
const VALID: Duration = Duration::from_secs(24 * 60 * 60);
/// Goes up when an old answer can't be used.
const FORMAT: u32 = 1;

/// What the check did on the base.
#[derive(Debug, Clone, Serialize, Deserialize)]
enum Answer {
    Passed {
        tests_run: Option<u32>,
    },
    Failed {
        exit_code: Option<i32>,
        findings: Findings,
        tests_run: Option<u32>,
    },
    /// It says nothing, for this reason.
    Unclear(String),
}

impl Ctx<'_> {
    /// Ask the base about the failed checks and label what they found. Returns how many tests each
    /// check ran there.
    pub(super) async fn compare_with_base(
        &self,
        ran: &mut [Ran],
        prepared: &HashMap<String, Prepared>,
        history: Option<&History>,
        notes: &mut Vec<String>,
    ) -> HashMap<String, Option<u32>> {
        let mut counts = HashMap::new();
        let Some(base) = self.label_base.as_deref() else {
            return counts;
        };
        // A signed result says what the commit does, and its rules are the org's.
        if self.opts.at.is_some() {
            return counts;
        }
        let mut open: Vec<usize> = Vec::new();
        for (at, r) in ran.iter().enumerate() {
            match self.standing(r) {
                Standing::Fine => {}
                Standing::Holds => return counts,
                Standing::Open => open.push(at),
            }
        }
        // What nobody has to run anything for comes first: one of them settles it.
        let mut known: Vec<(usize, Findings)> = Vec::new();
        for at in open {
            match self.comparable(&ran[at], base) {
                Ok(findings) => known.push((at, findings)),
                Err(on_base) => {
                    ran[at].on_base = Some(on_base);
                    return counts;
                }
            }
        }
        known.sort_by_key(|(at, _)| ran[*at].exec.duration_ms);
        let until = Instant::now() + BUDGET;
        let mut worktree = None;
        for (at, here) in known {
            let r = &mut ran[at];
            let p = &prepared[&r.name];
            let answer = self.ask(r, p, base, until, &mut worktree, notes).await;
            if let Answer::Passed { tests_run } | Answer::Failed { tests_run, .. } = &answer {
                counts.insert(r.name.clone(), *tests_run);
            }
            let passed = matches!(answer, Answer::Passed { .. });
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
            if !matches!(r.on_base, Some(OnBase::Same { .. })) {
                break;
            }
        }
        counts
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
    fn comparable(&self, r: &Ran, base: &str) -> Result<Findings, OnBase> {
        let unclear = |why: String| Err(OnBase::Unclear { why });
        let def = &self.selected[&r.name];
        if self.required_centrally(&r.name) {
            return Err(OnBase::Required);
        }
        if let Some(host) = &r.ran_on {
            return unclear(format!("the check ran on the build host {host}"));
        }
        if let Some(needs) = def.depends_on.first() {
            return unclear(format!(
                "the check needs `{needs}`, whose files are not there on the base"
            ));
        }
        // The base uses the installed packages of this folder, so those are the same on both sides.
        let packages = self.repo.changed(base).map(|changed| {
            let mut files = changed.files.into_iter();
            files.find(|f| crate::verify::worktree::is_manifest(f))
        });
        match packages {
            Ok(None) => {}
            Ok(Some(file)) => {
                return unclear(format!("{file} changed, and so may the installed packages"));
            }
            Err(e) => return unclear(format!("git can't say what changed ({e})")),
        }
        let open: Vec<_> = r
            .failures
            .iter()
            .filter(|f| {
                let excused = |test: &String| r.quarantined.contains_key(test);
                !f.test_id.as_ref().is_some_and(excused)
            })
            .cloned()
            .collect();
        match findings(&open, r.read_from, &r.exec.log_path, &[&self.repo.root]) {
            Some(findings) => Ok(findings),
            None => unclear("its output has no findings that preci can compare".into()),
        }
    }

    /// The saved answer for this base commit, or a run there.
    async fn ask(
        &self,
        r: &Ran,
        p: &Prepared,
        base: &str,
        until: Instant,
        worktree: &mut Option<BaseWorktree>,
        notes: &mut Vec<String>,
    ) -> Answer {
        let key = canonical_hash(&(FORMAT, base, &r.name, &p.def, std::env::consts::OS));
        let file = self.paths.cache.join("base").join(format!("{key}.json"));
        if !self.opts.fresh
            && let Some(saved) = saved(&file)
        {
            return saved;
        }
        let mut left = until.saturating_duration_since(Instant::now());
        if let Some(limit) = &self.opts.deadline {
            left = left.min(limit.at.saturating_duration_since(Instant::now()));
        }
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
        let Some(root) = worktree.as_ref().map(BaseWorktree::root) else {
            return Answer::Unclear("the base could not be checked out".into());
        };
        let (answer, keep) = self.run_there(r, p, root, left).await;
        if keep {
            save(&file, &answer);
        }
        answer
    }

    /// Run the whole check in `root`. Also says whether the answer holds for the next push.
    async fn run_there(
        &self,
        r: &Ran,
        p: &Prepared,
        root: &Path,
        left: Duration,
    ) -> (Answer, bool) {
        let limit = p.def.timeout.map_or(left, |t| t.min(left));
        let there = self.repo.linked_worktree(root.to_path_buf());
        let before = make_room(&there, &p.def, p.report.as_ref(), p.named);
        let dir = self.run_dir.join("base").join(format!("{}-all", r.name));
        let options = self.run_options();
        let exec = run_single(&r.name, &p.def, root, dir, Some(limit), &options).await;
        let shortage = exec.resources.as_ref().and_then(|u| u.shortage.as_ref());
        let unclear = |why: &str| Answer::Unclear(why.to_string());
        if exec.unfinished() || exec.status == CheckStatus::TimedOut {
            // The end of the push came first, or the check is too slow for good.
            let keep = !exec.unfinished();
            return (
                unclear("the check did not finish on the base in time"),
                keep,
            );
        }
        if shortage.is_some() {
            return (
                unclear("this computer lacked the memory or disk space to run it on the base"),
                false,
            );
        }
        let report = p.report.as_ref();
        let read = read_check(
            &there,
            &self.repo.root,
            &r.name,
            &p.def,
            report,
            before.as_ref(),
            &exec,
        );
        if exec.status == CheckStatus::Passed {
            let tests_run = read.tests_run;
            return (Answer::Passed { tests_run }, true);
        }
        let found = findings(
            &read.failures,
            read.read_from,
            &exec.log_path,
            &[root, &self.repo.root],
        );
        let answer = match found {
            Some(findings) if exec.not_started.is_none() => Answer::Failed {
                exit_code: exec.exit_code,
                findings,
                tests_run: read.tests_run,
            },
            _ => unclear("the check fails on the base before it finds anything"),
        };
        (answer, true)
    }

    fn label(&self, r: &mut Ran, here: &Findings, answer: Answer) {
        let unclear = |why: String| Some(OnBase::Unclear { why });
        let (exit_code, there, tests) = match answer {
            Answer::Unclear(why) => {
                r.on_base = unclear(why);
                return;
            }
            Answer::Passed { .. } => {
                for f in &mut r.failures {
                    f.novelty = Novelty::New;
                }
                return;
            }
            Answer::Failed {
                exit_code,
                findings,
                tests_run,
            } => (exit_code, findings, tests_run),
        };
        let new: Vec<&str> = here.new_findings(&there).collect();
        if !here.found.keys().any(|k| there.found.contains_key(k)) {
            for f in &mut r.failures {
                // A fingerprint knows no numbers, so it can take another finding for this one.
                if f.novelty == Novelty::BaseFailing {
                    f.novelty = Novelty::Unknown;
                }
            }
            r.on_base = unclear("the check fails on the base too, but with other findings".into());
            return;
        }
        // Guessed failures have no findings of their own, so only all of them can get a label.
        for f in &mut r.failures {
            let key = preci_digest::compare::key(f, &[&self.repo.root]);
            let is_new = match r.read_from {
                ReadFrom::Guess => !new.is_empty(),
                // One more of the same kind: nobody can say which of them it is.
                _ => new.contains(&key.as_str()),
            };
            f.novelty = match (is_new, r.read_from) {
                (true, ReadFrom::Guess) => continue,
                (true, _) => Novelty::New,
                (false, _) => Novelty::BaseFailing,
            };
        }
        if !new.is_empty() {
            return;
        }
        r.on_base = if let Some(line) = here.new_error(&there) {
            unclear(format!(
                "it also prints an error that the base doesn't: {line}"
            ))
        } else if exit_code != r.exec.exit_code {
            unclear("it ends with another exit code on the base".into())
        } else {
            Some(OnBase::Same {
                unseen: self.unseen(r, tests),
            })
        };
    }

    /// What the failure may hide.
    fn unseen(&self, r: &Ran, tests_on_base: Option<u32>) -> Option<String> {
        let def = &self.selected[&r.name];
        if let (Some(here), Some(there)) = (r.tests_run, tests_on_base)
            && here < there
        {
            return Some(format!("only {here} tests ran, and {there} on the base"));
        }
        let steps = def.shell
            && def
                .run
                .iter()
                .any(|c| c.contains("&&") || c.trim().contains('\n'));
        let no_test = def.kind == CheckKind::Test && r.failures.iter().any(|f| f.test_id.is_none());
        let stops = def.kind == CheckKind::Build || r.read_from == ReadFrom::Guess;
        (steps || no_test || stops)
            .then(|| "it stops there, so nobody knows whether what comes after it works".into())
    }
}

enum Standing {
    /// It doesn't hold a push.
    Fine,
    /// It holds one, whatever the base does.
    Holds,
    /// The base decides.
    Open,
}

fn saved(file: &Path) -> Option<Answer> {
    let age = SystemTime::now().duration_since(file.metadata().ok()?.modified().ok()?);
    if age.is_ok_and(|age| age > VALID) {
        return None;
    }
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

/// Best effort: without it the check runs there again.
fn save(file: &Path, answer: &Answer) {
    if let Some(dir) = file.parent() {
        for old in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let changed = old.metadata().and_then(|m| m.modified());
            let age = changed.map(|at| SystemTime::now().duration_since(at).unwrap_or_default());
            if age.is_ok_and(|age| age > VALID) {
                let _ = std::fs::remove_file(old.path());
            }
        }
    }
    if let Ok(text) = serde_json::to_vec(answer) {
        let _ = preci_core::atomic::write(file, text);
    }
}
