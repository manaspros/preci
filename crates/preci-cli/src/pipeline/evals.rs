//! `kind: eval` checks in a run: last, one at a time, and only when nothing else failed, because
//! they cost money.

use std::collections::{BTreeMap, HashMap};

use preci_client::{Client, ClientError};
use preci_core::config::parse_config;
use preci_core::report::{
    CheckStatus, EvalResult, EvalVerdict, GuardFlag, GuardRule, NotStarted, ResourceUse, SkipReason,
};
use preci_runner::cache::{PassCache, Snapshot};
use preci_runner::{CheckExecution, Deadline, RunOptions};

use super::org_proxy::OrgProxy;
use super::{Ctx, Ran};
use crate::evals::{Direct, EvalRun, UpstreamFor, run_eval};

/// What an eval is compared with.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Base {
    Commit(String),
    /// The approved config doesn't have the check yet.
    New,
    Unknown,
}

impl Ctx<'_> {
    /// Run the evals `names`. With `blocked` none is started.
    pub(super) async fn run_evals(
        &self,
        names: &[String],
        blocked: bool,
        hashes: &HashMap<String, String>,
        env: &BTreeMap<String, String>,
        cache: &PassCache,
    ) -> Vec<Ran> {
        let mut ran = Vec::new();
        for name in names {
            if let Some(deadline) = self.opts.deadline.filter(Deadline::is_over) {
                ran.push(self.unfinished(name, deadline));
                continue;
            }
            if blocked {
                let status = CheckStatus::Skipped(SkipReason::DependencyFailed);
                ran.push(Ran::new(self.no_execution(name, status)));
                continue;
            }
            let eval = Deadline::bound(self.opts.deadline, self.run_one_eval(name)).await;
            let mut entry = match (eval, self.opts.deadline) {
                (Some(entry), _) => entry,
                (None, Some(deadline)) => self.unfinished(name, deadline),
                // Without a deadline the eval always has an answer.
                (None, None) => continue,
            };
            // Kept only for the files that were there from the first trial to the last.
            entry.clean_pass &= Snapshot::take(self.repo)
                .and_then(|now| self.hash_in(&now, &self.selected[name], env))
                .is_ok_and(|now| hashes.get(name) == Some(&now));
            // Right away: the next one may take long, and this one may have cost money.
            if entry.clean_pass
                && !self.opts.proves()
                && let Some(hash) = hashes.get(name)
            {
                cache.record_pass(name, hash, &entry.counted());
            }
            ran.push(entry);
        }
        ran
    }

    async fn run_one_eval(&self, name: &str) -> Ran {
        let def = &self.selected[name];
        let base = match self.eval_base(name) {
            Base::Commit(commit) => Some(commit),
            Base::New => None,
            Base::Unknown => {
                return self.not_started(
                    name,
                    "the base commit is not known, so there is nothing to compare the score with",
                    "Run `git fetch --unshallow origin`, then `preci run`",
                );
            }
        };
        let proxy = match self.org_proxy(name) {
            Ok(proxy) => proxy,
            Err(e) => {
                return self.not_started(
                    name,
                    &format!("the org's model proxy can't be used: {e}"),
                    "Run `preci login`",
                );
            }
        };
        let upstream: &dyn UpstreamFor = match &proxy {
            Some(proxy) => proxy,
            None => &Direct,
        };
        let done = run_eval(&EvalRun {
            repo: self.repo,
            name,
            def,
            head_root: &self.repo.root,
            base: base.as_deref(),
            setup: &self.setup,
            run_dir: &self.run_dir,
            cache_dir: &self.paths.cache,
            trees_dir: None,
            upstream,
            limit: def
                .timeout
                .unwrap_or_else(|| RunOptions::default().default_timeout),
            on_event: self.opts.on_event.clone(),
            env: self.opts.clean_env().map(|env| &env.whole),
        })
        .await;
        match done {
            Ok(done) => {
                let mut entry = Ran::new(done.execution);
                entry.not_started = entry.exec.not_started.clone();
                entry.clean_pass =
                    entry.status == CheckStatus::Passed && nothing_to_mention(&done.result);
                entry.eval = Some(done.result);
                entry
            }
            Err(e) => self.not_started(
                name,
                &format!("the eval could not be run: {e:#}"),
                "Run `preci doctor`",
            ),
        }
    }

    /// `None` when the policy has no `model_proxy`: the calls go to the providers with the keys of
    /// this computer then.
    fn org_proxy(&self, name: &str) -> Result<Option<OrgProxy>, ClientError> {
        let org = self.org.as_ref();
        let Some(org) = org.filter(|org| org.approved.model_proxy.is_some()) else {
            return Ok(None);
        };
        Ok(Some(OrgProxy {
            client: Client::for_server(&org.server)?,
            repo: org.repo.clone(),
            check: name.to_string(),
        }))
    }

    fn eval_base(&self, name: &str) -> Base {
        let Some(base) = self.base_sha.clone() else {
            return Base::Unknown;
        };
        // An org's check counts as known even where the base's `.preci.yml` doesn't name it.
        // Otherwise a change could make it look new.
        if let Some(org) = &self.org {
            return match org.approved.config.checks.contains_key(name) {
                true => Base::Commit(base),
                false => Base::New,
            };
        }
        match self.repo.show(&base, ".preci.yml") {
            Ok(None) => Base::New,
            Ok(Some(text)) => match parse_config(&text) {
                Ok(config) if !config.checks.contains_key(name) => Base::New,
                // One that can't be read may well have it.
                _ => Base::Commit(base),
            },
            Err(_) => Base::Commit(base),
        }
    }

    /// A check that nothing was started for. It counts as failed.
    pub(super) fn not_started(&self, name: &str, reason: &str, fix: &str) -> Ran {
        let mut ran = Ran::new(self.no_execution(name, CheckStatus::Failed));
        ran.not_started = Some(NotStarted {
            program: name.to_string(),
            reason: reason.to_string(),
            fix: fix.to_string(),
        });
        ran
    }

    /// A check that a build host or an eval wasn't done with when the time was over.
    pub(super) fn unfinished(&self, name: &str, deadline: Deadline) -> Ran {
        let mut exec = self.no_execution(name, CheckStatus::Failed);
        exec.resources = Some(Box::new(ResourceUse {
            shortage: Some(deadline.shortage()),
            ..ResourceUse::default()
        }));
        Ran::new(exec)
    }

    pub(super) fn no_execution(&self, name: &str, status: CheckStatus) -> CheckExecution {
        CheckExecution {
            name: name.to_string(),
            status,
            exit_code: None,
            duration_ms: 0,
            log_path: self.log_of(name),
            not_started: None,
            resources: None,
            alone_for: None,
        }
    }
}

/// Whether a cached pass would say as much as this result.
fn nothing_to_mention(result: &EvalResult) -> bool {
    matches!(result.verdict, EvalVerdict::Passed | EvalVerdict::NoBase) && result.removed == 0
}

/// Cases that the change took out of an eval: deleting the ones that fail raises the score.
pub(super) fn dropped_cases(ran: &[Ran]) -> Vec<GuardFlag> {
    let flag = |r: &Ran| {
        let eval = r.eval.as_ref().filter(|e| e.removed > 0)?;
        let before = eval.pairs + eval.changed + eval.removed;
        Some(GuardFlag {
            rule: GuardRule::TestCountDrop,
            file: None,
            line: None,
            message: format!(
                "eval cases {before} → {} in `{}`",
                before - eval.removed,
                r.name
            ),
        })
    };
    ran.iter().filter_map(flag).collect()
}
