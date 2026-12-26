//! `where: host` checks in a run: a build host runs them beside the local ones. Without a proper
//! result from a host the check counts as failed, and it says that nothing was run.

use std::collections::BTreeMap;
use std::path::PathBuf;

use preci_attest::dsse::Envelope;
use preci_attest::statement::{Outcome, RunResult};
use preci_client::Client;
use preci_client::host::unchecked;
use preci_core::config::{CheckKind, HostReq, Os, Where};
use preci_core::report::CheckStatus;
use preci_runner::{Deadline, RunEvent};
use time::OffsetDateTime;
use tokio::task::JoinSet;

use super::passes::Passes;
use super::{Ctx, Ran, Why, quarantine};
use crate::host::{HostAsk, HostDone, HostFailure, run_on_host};

/// Checks that one host can run in one job.
struct Group {
    req: HostReq,
    os: Vec<Os>,
    /// Those of this run.
    names: Vec<String>,
}

type Answer = (Vec<String>, Result<HostDone, HostFailure>);

/// What the build hosts said. The statements go to the org server with the laptop's own.
#[derive(Default)]
pub(super) struct FromHosts {
    pub ran: Vec<Ran>,
    pub statements: Vec<Envelope>,
}

impl Ctx<'_> {
    /// Whether this process is a build host doing a job. Then `where: host` means here.
    pub(super) fn is_host(&self) -> bool {
        self.opts.at.as_ref().is_some_and(|at| at.why == Why::Host)
    }

    /// Have build hosts run `names`, one job after the other.
    pub(super) async fn run_on_hosts(&self, names: &[String], passes: &Passes) -> FromHosts {
        let mut out = FromHosts::default();
        if names.is_empty() {
            return out;
        }
        let all_fail = |why: &HostFailure| FromHosts {
            ran: names.iter().map(|n| self.no_result(n, why)).collect(),
            statements: Vec::new(),
        };
        let Some(org) = &self.org else {
            return all_fail(&HostFailure::Refused(
                "build hosts belong to an org, and this repo has none, so nothing was run. Remove `where: host`, then run `preci run`".into(),
            ));
        };
        let client = match Client::for_server(&org.server) {
            Ok(client) => client,
            Err(e) => return all_fail(&HostFailure::Refused(format!("nothing was run: {e}"))),
        };
        for name in names {
            self.emit(RunEvent::Started(name.clone()));
        }

        // A task of its own, because asking the server blocks its thread. The set stops it when a
        // run is cut short, and that cancels the job.
        let mut task: JoinSet<()> = JoinSet::new();
        let (tell, mut told) = tokio::sync::mpsc::unbounded_channel::<Answer>();
        let (repo, commit, repo_name) = (self.repo.clone(), self.head.clone(), org.repo.clone());
        let jobs: Vec<(Group, Vec<String>)> = self
            .groups(names)
            .into_iter()
            .map(|g| {
                let checks = self.with_needed(&g.names);
                (g, checks)
            })
            .collect();
        task.spawn(async move {
            for (group, checks) in jobs {
                let ask = HostAsk {
                    repo: &repo,
                    name: repo_name.clone(),
                    commit: &commit,
                    checks,
                    req: group.req,
                    os: group.os,
                };
                let _ = tell.send((group.names, run_on_host(&client, &ask).await));
            }
        });
        let mut open = names.to_vec();
        // `None` when the time is over, `Some(None)` when no more answers come.
        while let Some(Some((names, answer))) =
            Deadline::bound(self.opts.deadline, told.recv()).await
        {
            open.retain(|name| !names.contains(name));
            for name in &names {
                let ran = match &answer {
                    Ok(done) => self.read_answer(name, done),
                    Err(why) => self.no_result(name, why),
                };
                self.emit(RunEvent::Finished(ran.exec.clone()));
                if ran.clean_pass && !super::retried(ran.resources.as_ref()) {
                    passes.add(name, ran.counted());
                }
                out.ran.push(ran);
            }
            if let Ok(done) = answer {
                out.statements.push(done.envelope);
            }
        }
        let lost = HostFailure::Lost(
            "preci stopped waiting for the build host, so there is no result. Run `preci doctor`"
                .into(),
        );
        for name in &open {
            let ran = match self.opts.deadline.filter(Deadline::is_over) {
                Some(deadline) => self.unfinished(name, deadline),
                None => self.no_result(name, &lost),
            };
            self.emit(RunEvent::Finished(ran.exec.clone()));
            out.ran.push(ran);
        }
        out
    }

    fn emit(&self, event: RunEvent) {
        if let Some(sink) = &self.opts.on_event {
            sink(event);
        }
    }

    /// Checks with the same demands share a job, so that the host sets up only once.
    fn groups(&self, names: &[String]) -> Vec<Group> {
        let mut groups: Vec<Group> = Vec::new();
        for name in names {
            let def = &self.selected[name];
            let req = def.host.clone().unwrap_or_default();
            match groups.iter_mut().find(|g| g.req == req && g.os == def.os) {
                Some(group) => group.names.push(name.clone()),
                None => groups.push(Group {
                    req,
                    os: def.os.clone(),
                    names: vec![name.clone()],
                }),
            }
        }
        groups
    }

    /// `names` and what they depend on, which has to run on the host first. Hosts refuse evals and
    /// `where: remote`.
    fn with_needed(&self, names: &[String]) -> Vec<String> {
        let mut all = names.to_vec();
        let mut next = 0;
        while let Some(name) = all.get(next).cloned() {
            next += 1;
            let needed = self.all_checks.get(&name).map(|def| &def.depends_on);
            for other in needed.into_iter().flatten() {
                let possible = self
                    .all_checks
                    .get(other)
                    .is_some_and(|d| d.r#where != Where::Remote && d.kind != CheckKind::Eval);
                if possible && !all.contains(other) {
                    all.push(other.clone());
                }
            }
        }
        all
    }

    fn no_result(&self, name: &str, why: &HostFailure) -> Ran {
        let said = why.to_string();
        let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
        // The last sentence says what to do.
        let (reason, fix) = match said.trim_end_matches('.').rsplit_once(". ") {
            Some((reason, fix)) => (reason.to_string(), fix.to_string()),
            None => (said, "Run `preci doctor`".to_string()),
        };
        let ran = self.not_started(name, &reason, &fix);
        self.write_log(name, &format!("no build host ran this check\n{why}\n"));
        ran
    }

    fn read_answer(&self, name: &str, done: &HostDone) -> Ran {
        let host = &done.host;
        let lost = |what: &str| {
            let mut ran = self.not_started(
                name,
                &format!("the build host {host} {what}, so this proves nothing"),
                "Run `preci verify` again",
            );
            ran.ran_on = Some(host.clone());
            ran
        };
        self.write_log(
            name,
            &format!(
                "this check ran on the build host {host}\n{}\n{}\n",
                done.report.digest, done.report.log_hint
            ),
        );
        let Some((_, run)) = unchecked(&done.envelope) else {
            return lost("sent a result that can't be read");
        };
        let Some(check) = run.checks.iter().find(|c| c.name == name) else {
            return lost("sent no result for this check");
        };
        // A check that passed in a run that didn't: the files changed under it, for example.
        let odd = run.result != RunResult::Passed
            && run.checks.iter().all(|c| c.status == Outcome::Passed);
        if odd {
            return lost("says that its run failed although every check passed");
        }
        let status = match check.status {
            Outcome::Passed => CheckStatus::Passed,
            Outcome::Failed => CheckStatus::Failed,
            Outcome::TimedOut => CheckStatus::TimedOut,
            Outcome::Skipped => return lost("skipped this check, or a check it depends on failed"),
        };
        let mut exec = self.no_execution(name, status);
        exec.duration_ms = check.duration_ms;
        let mut ran = Ran::new(exec);
        ran.ran_on = Some(host.clone());
        let failures = done.report.failures.iter().filter(|f| f.check == name);
        ran.failures = failures.cloned().collect();
        if !check.quarantined.is_empty() {
            match self.still_excused(name, &check.quarantined) {
                Some(tests) => ran.quarantined = tests,
                None => return lost("excused a failure that the org policy here doesn't"),
            }
        }
        ran.clean_pass = status == CheckStatus::Passed && ran.quarantined.is_empty();
        ran
    }

    /// The last days of `tests`, if the policy on this computer excuses all of them now.
    fn still_excused(&self, check: &str, tests: &[String]) -> Option<BTreeMap<String, String>> {
        let approved = &self.org.as_ref()?.approved;
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let last_day = |test: &String| {
            let day = quarantine::last_day(approved, check, test, now)?;
            Some((test.clone(), day))
        };
        tests.iter().map(last_day).collect()
    }

    pub(super) fn log_of(&self, name: &str) -> PathBuf {
        self.run_dir
            .join(format!("{}.log", crate::evals::file_name(name)))
    }

    /// So that `preci log` has something to show. The full log stays on the host.
    fn write_log(&self, name: &str, text: &str) {
        let _ = std::fs::write(self.log_of(name), text);
    }
}
