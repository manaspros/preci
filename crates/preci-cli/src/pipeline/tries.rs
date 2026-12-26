//! What each run of a check leaves behind. Two checks can use the same tool, a second try writes its
//! report again, and another run can go on in the same folder. So each run gets a report file of its
//! own, and it is read the moment the run ends.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use preci_core::config::{CheckDef, ReportSpec};
use preci_core::git::Repo;
use preci_core::report::CheckStatus;
use preci_runner::{CheckExecution, Findings, RunOptions};

use super::known_tool::{Finding, Known, Run};
use super::{CheckOutput, make_room, read_check};
use crate::prep::{self, Prepared};

/// All that a tool of [`super::known_tool`] found, or why nobody can say.
pub(super) type Found = Result<Vec<Finding>, String>;

/// What one run of a check said.
#[derive(Clone)]
pub(super) struct Read {
    pub output: CheckOutput,
    /// `None`: it is no such tool, or the check didn't fail.
    pub found: Option<Found>,
}

/// How to read a check.
pub(super) struct Reader {
    def: CheckDef,
    report: Option<ReportSpec>,
    /// preci chose the path of the report, so it can choose another one for each run.
    own_report: bool,
    /// A config names the path: the report counts only when the check wrote it.
    named: bool,
    known: Option<Known>,
    /// Why nobody can say whose findings are in the report.
    shared: Option<String>,
}

impl Reader {
    pub fn new(p: &Prepared, known: Option<Known>, shared: Option<String>) -> Reader {
        Reader {
            def: p.def.clone(),
            report: p.report.clone().filter(|_| shared.is_none()),
            own_report: p.own_report,
            named: p.named,
            known,
            shared,
        }
    }
}

/// One start of a check.
struct Try {
    report: Option<ReportSpec>,
    /// What was at a named report's path when it started.
    before: Option<prep::Before>,
    read: Option<Read>,
}

pub(super) struct Tries {
    /// The checkout that the checks run in.
    repo: Repo,
    /// The checkout that `repo` was made from.
    home: PathBuf,
    /// The folder of this run, for the reports.
    run_dir: PathBuf,
    readers: HashMap<String, Reader>,
    tries: Mutex<HashMap<String, Vec<Try>>>,
}

impl Tries {
    pub fn new(
        repo: Repo,
        home: &Path,
        run_dir: &Path,
        readers: HashMap<String, Reader>,
    ) -> Arc<Tries> {
        Arc::new(Tries {
            repo,
            home: home.to_path_buf(),
            run_dir: run_dir.to_path_buf(),
            readers,
            tries: Mutex::default(),
        })
    }

    /// `options` for a runner that starts these checks.
    pub fn followed(self: &Arc<Self>, options: RunOptions) -> RunOptions {
        let tries = Arc::clone(self);
        RunOptions {
            each_try: Some(Arc::new(move |name, def| tries.start(name, def))),
            ..options
        }
    }

    /// `def` for one run. Only now: a check may run in a folder that an earlier check creates.
    fn start(&self, name: &str, def: &CheckDef) -> CheckDef {
        let Some(reader) = self.readers.get(name) else {
            return def.clone();
        };
        let (def, report) = match &reader.report {
            Some(spec) if reader.own_report => {
                let (def, spec) = prep::with_own_report(def, spec, &self.run_dir);
                (def, Some(spec))
            }
            report => (def.clone(), report.clone()),
        };
        let named = reader.named && !reader.own_report;
        let before = make_room(&self.repo, &def, report.as_ref(), named);
        let mut tries = self.tries.lock().unwrap_or_else(PoisonError::into_inner);
        let all = tries.entry(name.to_string()).or_default();
        all.push(Try {
            report,
            before,
            read: None,
        });
        def
    }

    /// For [`RunOptions::findings`]: what the run that just ended says about the code.
    pub fn look(&self, exec: &CheckExecution) -> Findings {
        let Some(reader) = self.readers.get(&exec.name) else {
            return Findings::default();
        };
        let mut tries = self.tries.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(last) = tries.get_mut(&exec.name).and_then(|all| all.last_mut()) else {
            return Findings::default();
        };
        let read = self.read(reader, last.report.as_ref(), last.before.as_ref(), exec);
        let found = crate::machine::findings(&read.output.failures);
        last.read = Some(read);
        found
    }

    /// `exec` is the result that counts. Keeps what that run said, and removes the reports.
    pub fn ended(&self, exec: &CheckExecution) {
        let Some(reader) = self.readers.get(&exec.name) else {
            return;
        };
        let mut tries = self.tries.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(all) = tries.get_mut(&exec.name).filter(|all| !all.is_empty()) else {
            return;
        };
        // The second try can't excuse a failure that preci measured no shortage for: then the first
        // one is the result.
        // A run alone for a file that was there for a moment is a second try, too.
        let retried =
            exec.alone_for.is_some() || exec.resources.as_ref().is_some_and(|r| r.retried);
        let at = match retried || exec.unfinished() {
            true => all.len() - 1,
            false => 0,
        };
        if all[at].read.is_none() {
            let of = &all[at];
            all[at].read = Some(self.read(reader, of.report.as_ref(), of.before.as_ref(), exec));
        }
        if reader.own_report {
            let cwd = prep::cwd_of(&self.repo.root, &reader.def);
            for report in all.iter().filter_map(|t| t.report.as_ref()) {
                if let Some(folder) = prep::report_path(&cwd, report).parent() {
                    let _ = std::fs::remove_dir_all(folder);
                }
            }
        }
        all.swap(0, at);
        all.truncate(1);
    }

    /// What the run behind `exec` said. Of one that never started here there is only the log.
    pub fn of(&self, exec: &CheckExecution) -> Option<Read> {
        let reader = self.readers.get(&exec.name)?;
        let tries = self.tries.lock().unwrap_or_else(PoisonError::into_inner);
        let read = tries.get(&exec.name).and_then(|all| all.first());
        let read = read.and_then(|t| t.read.clone());
        Some(read.unwrap_or_else(|| self.read(reader, None, None, exec)))
    }

    /// The same for a result of another run, whose log was copied here.
    pub fn log_only(&self, exec: &CheckExecution) -> Option<Read> {
        let reader = self.readers.get(&exec.name)?;
        Some(self.read(reader, None, None, exec))
    }

    fn read(
        &self,
        reader: &Reader,
        report: Option<&ReportSpec>,
        before: Option<&prep::Before>,
        exec: &CheckExecution,
    ) -> Read {
        let name = &exec.name;
        let output = read_check(
            &self.repo,
            &self.home,
            name,
            &reader.def,
            report,
            before,
            exec,
        );
        let failed = exec.status == CheckStatus::Failed;
        let known = reader.known.as_ref().filter(|_| failed);
        let found = known.map(|known| match &reader.shared {
            Some(why) => Err(why.clone()),
            None => {
                let cwd = prep::cwd_of(&self.repo.root, &reader.def);
                // A named report that the check did not write says nothing about this run.
                let report = report.and_then(|spec| {
                    let path = match before {
                        Some(before) => {
                            prep::written_by_check(&self.repo, &reader.def, spec, before)
                                .ok()
                                .flatten()?
                        }
                        None => prep::report_path(&cwd, spec),
                    };
                    Some((spec, path))
                });
                known.read(&Run {
                    root: &self.repo.root,
                    cwd: &cwd,
                    exit_code: exec.exit_code,
                    log: &exec.log_path,
                    report: report.as_ref().map(|(spec, path)| (*spec, path.as_path())),
                })
            }
        });
        Read { output, found }
    }
}

#[cfg(test)]
mod tests {
    use preci_core::config::parse_config;
    use preci_core::report::ResourceUse;

    use super::*;

    /// A check that runs again writes its report again. The result can still be the first one.
    #[test]
    fn a_second_try_leaves_the_report_of_the_first_one_alone() {
        for (retried, expected) in [(false, "first"), (true, "second")] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let git = preci_testkit::sandboxed("git")
                .arg("-C")
                .arg(root)
                .args(["init", "-q"])
                .output()
                .unwrap();
            assert!(git.status.success());
            let repo = Repo::discover(root).unwrap().unwrap();
            let config = "checks:\n  lint: { run: [npx, eslint, .], kind: lint }\n";
            let p = prep::prepare(root, &parse_config(config).unwrap().checks["lint"], None);
            let readers = HashMap::from([("lint".to_string(), Reader::new(&p, None, None))]);
            let tries = Tries::new(repo, root, &root.join("run"), readers);
            let mut files = Vec::new();
            for text in ["first", "second"] {
                let def = tries.start("lint", &p.def);
                let file = root.join(def.report.unwrap().path);
                let name = file.file_name().unwrap().to_string_lossy().into_owned();
                let folder = file.parent().unwrap().file_name().unwrap();
                let own = format!("{}/{name}", folder.to_string_lossy());
                assert!(def.run.iter().any(|arg| arg.ends_with(&own)), "{own}");
                let report = format!(
                    r#"[{{"filePath": "a.js", "messages": [{{"ruleId": "r", "severity": 2, "message": "{text}", "line": 1}}]}}]"#
                );
                std::fs::write(&file, report).unwrap();
                files.push(file);
            }
            let exec = CheckExecution {
                name: "lint".into(),
                status: CheckStatus::Failed,
                exit_code: Some(1),
                duration_ms: 1,
                log_path: root.join("lint.log"),
                not_started: None,
                resources: Some(Box::new(ResourceUse {
                    retried,
                    ..ResourceUse::default()
                })),
                alone_for: None,
            };
            tries.ended(&exec);
            let read = tries.of(&exec).unwrap().output;
            assert_eq!(read.failures.len(), 1);
            assert!(read.failures[0].message.contains(expected), "{retried}");
            assert!(files.iter().all(|file| !file.exists()));
        }
    }
}
