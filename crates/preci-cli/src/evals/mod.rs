//! Runs `kind: eval` checks on the change and on its base, within one budget.
//!
//! The tool runs once per trial, the two sides taking turns, and its model calls go through a
//! meter on this computer. Whatever keeps a trial from being measured in full (a spent budget, a
//! crash, no time left, calls that went around the meter) ends the eval as `Partial`. A clear
//! result never ends it early: stopping when the numbers look good raises the number of false
//! alarms.

mod base;
pub(crate) mod redact;
mod store;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use indexmap::IndexMap;
use preci_core::config::{Budget, CheckDef, EvalSpec, ReportFormat, ReportSpec};
use preci_core::git::Repo;
use preci_core::report::{CheckStatus, EvalResult, EvalVerdict, NotStarted};
use preci_evals::{Comparison, MIN_PAIRS, Trial, compare, incomplete_reason, read_trial};
use preci_llm::{Ledger, Meter, Refused, Spent, Unanswered, Upstream};
use preci_runner::{CheckExecution, ExecPlan, RunEvent, RunOptions, execute};

use crate::pipeline::EventSink;
use crate::prep;
use base::BaseTree;
use redact::Redactor;
use store::Store;

/// One eval check to run.
pub struct EvalRun<'a> {
    pub repo: &'a Repo,
    pub name: &'a str,
    pub def: &'a CheckDef,
    /// The files of the change: the working tree, or the clean checkout of a verified run.
    pub head_root: &'a Path,
    /// The base commit. `None` when the check doesn't exist there. The caller has to know that:
    /// a base that exists but can't be measured must not count as "nothing to compare with".
    pub base: Option<&'a str>,
    /// The config's `setup` commands, which prepare the checkout of the base.
    pub setup: &'a [Vec<String>],
    pub run_dir: &'a Path,
    /// Base results are kept here.
    pub cache_dir: &'a Path,
    /// Where the checkout of the base goes. `None`: the user's cache folder.
    pub trees_dir: Option<&'a Path>,
    pub upstream: &'a dyn UpstreamFor,
    /// For all trials together.
    pub limit: Duration,
    pub on_event: Option<EventSink>,
    /// All variables of the trials, when those are not the ones of this process.
    pub env: Option<&'a BTreeMap<OsString, OsString>>,
}

/// Where the model calls of a trial go.
pub trait UpstreamFor: Send + Sync {
    /// Called before each attempt at a trial. `trial` counts from 1, on each side; `left` is what
    /// the budget still has. The text is the run id of the org's model proxy, if that is used.
    fn upstream(
        &self,
        commit: &str,
        trial: u8,
        left: &Budget,
    ) -> Result<(Upstream, Option<String>)>;
}

/// The providers' own addresses, or the ones already set in the environment. An address in the
/// check's `env` wins over both.
pub struct Direct;

impl UpstreamFor for Direct {
    fn upstream(&self, _: &str, _: u8, _: &Budget) -> Result<(Upstream, Option<String>)> {
        let set = |name: &str| std::env::var(name).ok();
        let up = Upstream {
            anthropic: anthropic_address(set).unwrap_or_else(|| "https://api.anthropic.com".into()),
            openai: openai_address(set).unwrap_or_else(|| "https://api.openai.com/v1".into()),
            bearer: None,
        };
        Ok((up, None))
    }
}

fn anthropic_address(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    get("ANTHROPIC_BASE_URL").filter(|v| !v.is_empty())
}

/// The second and the third are promptfoo's.
fn openai_address(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    let set = |name: &str| get(name).filter(|v| !v.is_empty());
    set("OPENAI_BASE_URL")
        .or_else(|| set("OPENAI_API_BASE_URL"))
        .or_else(|| Some(format!("https://{}/v1", set("OPENAI_API_HOST")?)))
}

pub struct EvalOutcome {
    pub result: EvalResult,
    /// The eval as one check. The log has every trial.
    pub execution: CheckExecution,
}

/// Run the eval and judge it.
///
/// # Errors
/// When preci itself can't work, for example because `run_dir` isn't writable. An eval that can't
/// be measured is no error: its verdict is `Partial`, and `why` says what happened.
pub async fn run_eval(r: &EvalRun<'_>) -> Result<EvalOutcome> {
    let spec = r
        .def
        .eval
        .as_ref()
        .ok_or_else(|| anyhow!("the check `{}` has no `eval:` block", r.name))?;
    let started = Instant::now();
    let run_dir = std::path::absolute(r.run_dir)?;
    std::fs::create_dir_all(&run_dir)
        .with_context(|| format!("could not create {}", run_dir.display()))?;
    let safe = file_name(r.name);
    let log_path = run_dir.join(format!("{safe}.log"));
    let log = File::create(&log_path)
        .with_context(|| format!("could not create {}", log_path.display()))?;
    r.emit(RunEvent::Started(r.name.to_string()));

    let mut session = Session {
        r,
        spec,
        head_commit: r.repo.head()?,
        ledger: Arc::new(Ledger::new(spec.budget, spec.prices.clone())),
        deadline: started
            .checked_add(r.limit)
            .unwrap_or_else(|| started + Duration::from_secs(365 * 24 * 60 * 60)),
        scratch: Scratch(run_dir.join("evals").join(&safe)),
        redactor: Redactor::new(&r.def.env, None),
        log,
        proxy_runs: Vec::new(),
        notes: Vec::new(),
        exit_code: None,
        not_started: None,
        reported: false,
        head: Vec::new(),
        base: Vec::new(),
    };
    let stop = session.measure().await.err();
    let result = session.judge(stop);

    let status = if result.verdict.fails(spec.on_inconclusive) {
        CheckStatus::Failed
    } else {
        CheckStatus::Passed
    };
    session.say(&format!("preci: {}", result.why));
    let execution = CheckExecution {
        name: r.name.to_string(),
        status,
        exit_code: session.exit_code,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        log_path,
        not_started: session.not_started.take(),
        resources: None,
        alone_for: None,
    };
    r.emit(RunEvent::Finished(execution.clone()));
    Ok(EvalOutcome { result, execution })
}

impl EvalRun<'_> {
    fn emit(&self, event: RunEvent) {
        if let Some(sink) = &self.on_event {
            sink(event);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Head,
    Base,
}

impl Side {
    fn name(self) -> &'static str {
        match self {
            Side::Head => "the change",
            Side::Base => "the base",
        }
    }
}

/// How an attempt at a trial ended, if the eval can go on.
enum Attempt {
    Done(Trial),
    /// Worth a second attempt.
    Crashed(String),
}

/// The trials' own files. Removed when dropped: results and raw logs can hold prompts and keys.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        base::remove_tree(&self.0);
        if let Some(parent) = self.0.parent() {
            // Works only when it is empty.
            let _ = std::fs::remove_dir(parent);
        }
    }
}

struct Session<'a> {
    r: &'a EvalRun<'a>,
    spec: &'a EvalSpec,
    head_commit: String,
    ledger: Arc<Ledger>,
    deadline: Instant,
    scratch: Scratch,
    redactor: Redactor,
    log: File,
    proxy_runs: Vec<String>,
    /// For `why`, whatever the verdict.
    notes: Vec<String>,
    /// Of the last trial of the change.
    exit_code: Option<i32>,
    not_started: Option<NotStarted>,
    /// Whether the tool said that it used any tokens.
    reported: bool,
    head: Vec<Trial>,
    base: Vec<Trial>,
}

impl Session<'_> {
    /// Fill `head` and `base`. The error is the reason why not everything could be measured.
    async fn measure(&mut self) -> Result<(), String> {
        if let Some(path) = &self.spec.output {
            let inside = path
                .components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
            if !inside {
                return Err(format!(
                    "`eval.output` is {}, which is outside of the folder that each trial gets. Make it relative, and have the command write to the folder in PRECI_EVAL_DIR",
                    path.display()
                ));
            }
        }
        let mut tree = None;
        let mut store = None;
        if let Some(commit) = self.r.base {
            let borrowed = self.r.repo.root.join("node_modules");
            let borrows = self.r.setup.is_empty() && borrowed.is_dir();
            let place = Store::new(
                self.r.cache_dir,
                commit,
                self.r.def,
                self.r.setup,
                borrows.then_some(borrowed.as_path()),
            );
            let kept = place
                .load()
                .filter(|kept| incomplete_reason(self.spec, kept).is_none());
            if let Some(kept) = kept {
                self.base = kept;
                self.say("preci: the base's result is from an earlier run");
            } else {
                // Before the first call: if this fails, nothing was spent.
                let made = BaseTree::create(
                    self.r.repo,
                    self.r.trees_dir,
                    commit,
                    !self.r.setup.is_empty(),
                )
                .map_err(|e| format!("the base could not be checked out: {e:#}"))?;
                self.set_up(made.root()).await?;
                // A result of other files, or of a submodule at another commit, isn't the base's.
                let changed = made.changed().map_err(|e| {
                    format!("the base could not be compared with its commit: {e:#}")
                })?;
                if let Some(file) = changed.first() {
                    return Err(format!(
                        "the setup of the base changed what is committed: {file}. Use a setup command that leaves the files of the commit alone, such as `npm ci`"
                    ));
                }
                tree = Some(made);
                store = Some(place);
            }
        }
        for n in 1..=self.spec.trials {
            let trial = self.trial(Side::Head, n, self.r.head_root).await?;
            self.head.push(trial);
            if let Some(tree) = &tree {
                tree.touch();
                let trial = self.trial(Side::Base, n, tree.root()).await?;
                self.base.push(trial);
            }
        }
        if let Some(store) = store
            && incomplete_reason(self.spec, &self.base).is_none()
        {
            store.save(&self.base);
        }
        Ok(())
    }

    async fn set_up(&mut self, root: &Path) -> Result<(), String> {
        for command in self.r.setup {
            let shown = command.join(" ");
            self.say(&format!("== setup of the base: {shown}"));
            let def = CheckDef {
                run: command.clone(),
                shell: false,
                cwd: None,
                env: BTreeMap::new(),
                ..self.r.def.clone()
            };
            let left = self.time_left()?;
            let exec = self
                .execute(resolved(root, def, self.r.env), root, "setup", left, None)
                .await;
            if exec.status != CheckStatus::Passed {
                let how = match (exec.status, exec.exit_code) {
                    (CheckStatus::TimedOut, _) => "ran out of time".to_string(),
                    (_, Some(code)) => format!("exited with code {code}"),
                    _ => "failed".to_string(),
                };
                return Err(format!("the setup of the base, `{shown}`, {how}"));
            }
        }
        Ok(())
    }

    /// One trial, with a second attempt after a crash.
    async fn trial(&mut self, side: Side, n: u8, root: &Path) -> Result<Trial, String> {
        let label = format!("trial {n} of {}, {}", self.spec.trials, side.name());
        self.say(&format!("== {label}"));
        let first = match self.attempt(side, n, root).await? {
            Attempt::Done(trial) => return Ok(trial),
            Attempt::Crashed(why) => why,
        };
        self.say(&format!("preci: {first}. Running this trial again"));
        self.say(&format!("== {label}, again"));
        match self.attempt(side, n, root).await? {
            Attempt::Done(trial) => {
                self.notes
                    .push(format!("{label}, failed once and was run again: {first}"));
                Ok(trial)
            }
            Attempt::Crashed(why) => Err(format!("{label}, failed twice: {why}")),
        }
    }

    /// The error ends the eval: nothing more can be measured, or it would tell nothing.
    async fn attempt(&mut self, side: Side, n: u8, root: &Path) -> Result<Attempt, String> {
        let dir = self.scratch.0.join("trial");
        base::remove_tree(&dir);
        let out = dir.join("out");
        std::fs::create_dir_all(&out)
            .map_err(|e| format!("could not create {}: {e}", out.display()))?;

        let prepared =
            preci_evals::prepare(self.spec, &self.r.def.run, &out).map_err(|e| e.to_string())?;
        let mut def = self.r.def.clone();
        def.run = if def.shell {
            quote_added(&def.run, prepared.argv)
        } else {
            prepared.argv
        };
        let mut def = resolved(root, def, self.r.env);
        if let Some(why) = def.not_started {
            let said = format!("{} on {}. {}", why.reason, side.name(), why.fix);
            self.not_started = Some(why);
            return Err(said);
        }

        let left = self.budget_left()?;
        self.time_left()?;
        let commit = match (side, self.r.base) {
            (Side::Base, Some(base)) => base,
            _ => &self.head_commit,
        };
        let (mut upstream, proxy_run) = self
            .r
            .upstream
            .upstream(commit, n, &left)
            .map_err(|e| format!("no model provider can be reached: {e:#}"))?;
        if proxy_run.is_none() {
            let set = |name: &str| self.r.def.env.get(name).cloned();
            upstream.anthropic = anthropic_address(set).unwrap_or(upstream.anthropic);
            upstream.openai = openai_address(set).unwrap_or(upstream.openai);
        }
        self.proxy_runs.extend(proxy_run);
        let bearer = upstream.bearer.clone();

        let before = self.ledger.spent();
        let meter = Meter::start(upstream, self.ledger.clone())
            .await
            .map_err(|e| format!("preci could not listen on this computer: {e}"))?;
        let mut ours = prepared.env;
        ours.extend(meter.env());
        ours.insert(
            "PRECI_EVAL_DIR".into(),
            out.to_string_lossy().replace('\\', "/"),
        );
        def.def.env = child_env(&self.r.def.env, ours);

        let time = self.time_left()?;
        let exec = self
            .execute(def, root, "trial", time, bearer.as_deref())
            .await;
        // Cuts off what still runs, so that the sums below are final.
        let unanswered = meter.stop().await;
        let trial = read_trial(self.spec, &out, exec.exit_code);
        base::remove_tree(&dir);
        if side == Side::Head {
            self.exit_code = exec.exit_code;
        }

        // A refused call spoils the trial, whatever the tool made of the error.
        if let Some(refused) = self.ledger.refused() {
            return Err(self.refusal(&refused));
        }
        if exec.status == CheckStatus::TimedOut {
            return Err(self.out_of_time());
        }
        if let Some(why) = exec.not_started {
            let said = format!("{} on {}. {}", why.reason, side.name(), why.fix);
            self.not_started = Some(why);
            return Err(said);
        }
        let mut trial = trial.map_err(|e| format!("trial {n} of {}: {e}", side.name()))?;

        let after = self.ledger.spent();
        let metered = after.tokens.saturating_sub(before.tokens);
        let reported = trial.reported_tokens.unwrap_or(0);
        self.reported |= reported > 0;
        if reported > metered {
            return Err("the tool used a model without going through preci, so the budget controls nothing. Let it take the provider's address from ANTHROPIC_BASE_URL or OPENAI_BASE_URL".into());
        }
        for case in &mut trial.cases {
            case.id = self.redactor.text(&case.id);
        }
        Ok(match trial.incomplete.take() {
            Some(why) => Attempt::Crashed(why),
            // The tool may have scored these cases with 0. That says nothing about the prompt, and
            // on the base it would make the change look better.
            None if unanswered.calls > 0 => Attempt::Crashed(no_answer(&unanswered)),
            None => Attempt::Done(trial),
        })
    }

    /// Run a command, and add its output to the eval's log.
    async fn execute(
        &mut self,
        prepared: prep::Prepared,
        root: &Path,
        kind: &str,
        limit: Duration,
        bearer: Option<&str>,
    ) -> CheckExecution {
        let r = self.r;
        let mut def = prepared.def;
        def.depends_on.clear();
        def.timeout = Some(limit);
        let redactor = Redactor::new(&def.env, bearer);
        let plan = ExecPlan {
            checks: IndexMap::from([(r.name.to_string(), def)]),
            repo_root: root.to_path_buf(),
            run_dir: self.scratch.0.join(kind),
            skip: Default::default(),
        };
        let id = r.run_dir.file_name().unwrap_or_default().to_string_lossy();
        let options = RunOptions {
            env: r.env.cloned(),
            governed: Some(crate::machine::governed(r.repo, &id)),
            ..RunOptions::default()
        };
        let mut done = execute(&plan, &options, |event| {
            // To the outside, all trials are one check.
            match event {
                RunEvent::Line(name, line) => {
                    r.emit(RunEvent::Line(name, redactor.text(&line)));
                }
                waiting @ RunEvent::Waiting(..) => r.emit(waiting),
                RunEvent::Started(_) | RunEvent::Finished(_) => {}
            }
        })
        .await;
        let mut exec = done.remove(0);
        exec.not_started = exec.not_started.or(prepared.not_started);
        let _ = copy_log(&exec.log_path, &mut self.log, &redactor);
        let _ = std::fs::remove_file(&exec.log_path);
        exec
    }

    /// A line of our own, in the log and as an event.
    fn say(&mut self, line: &str) {
        let line = self.redactor.text(line);
        let _ = writeln!(self.log, "{line}");
        self.r.emit(RunEvent::Line(self.r.name.to_string(), line));
    }

    fn time_left(&self) -> Result<Duration, String> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(self.out_of_time())
        } else {
            Ok(left)
        }
    }

    fn out_of_time(&self) -> String {
        format!(
            "the {} limit for all trials was reached after {}, so this proves nothing. Raise `timeout`, or lower `trials`",
            humantime::format_duration(self.r.limit),
            self.progress()
        )
    }

    fn budget_left(&self) -> Result<Budget, String> {
        let spent = self.ledger.spent();
        let Budget { tokens, micro_usd } = self.spec.budget;
        let left = Budget {
            tokens: tokens.map(|cap| cap.saturating_sub(spent.tokens)),
            // Under a dollar cap no call without a known price is let through.
            micro_usd: micro_usd.map(|cap| cap.saturating_sub(spent.micro_usd.unwrap_or(cap))),
        };
        if left.tokens == Some(0) {
            return Err(self.refusal(&Refused::TokensSpent));
        }
        if left.micro_usd == Some(0) {
            return Err(self.refusal(&Refused::DollarsSpent));
        }
        Ok(left)
    }

    fn refusal(&self, refused: &Refused) -> String {
        let Spent {
            tokens, micro_usd, ..
        } = self.ledger.spent();
        let (cap, used) = match refused {
            Refused::TokensSpent => (
                format!("{} tokens", self.spec.budget.tokens.unwrap_or(0)),
                tokens.to_string(),
            ),
            Refused::DollarsSpent => (
                dollars(self.spec.budget.micro_usd.unwrap_or(0)),
                dollars(micro_usd.unwrap_or(0)),
            ),
            other => return other.to_string(),
        };
        format!(
            "the budget of {cap} was reached after {} ({used} used), so this proves nothing",
            self.progress()
        )
    }

    fn progress(&self) -> String {
        format!("{} of {} trials", self.finished(), self.spec.trials)
    }

    /// Trials that both sides finished.
    fn finished(&self) -> u8 {
        let mut n = self.head.len();
        if self.r.base.is_some() {
            n = n.min(self.base.len());
        }
        u8::try_from(n).unwrap_or(u8::MAX)
    }

    fn judge(&mut self, stop: Option<String>) -> EvalResult {
        let base = self.r.base.map(|_| self.base.as_slice());
        let mut c = compare(self.spec, base, &self.head);
        let why = match stop {
            Some(why) => {
                // `compare` says so too, since a trial is missing. This is what must never turn
                // green, so it doesn't hang on that alone.
                c.verdict = EvalVerdict::Partial;
                why
            }
            None => self.explain(&c),
        };
        let spent = self.ledger.spent();
        if spent.calls == 0 && !self.reported && c.verdict != EvalVerdict::Partial {
            self.notes
                .push("no model calls were seen, and the tool reports none".into());
        }
        let mut parts = vec![why];
        parts.append(&mut self.notes);
        for drop in &mut c.worst {
            drop.case = self.redactor.text(&drop.case);
        }
        EvalResult {
            verdict: c.verdict,
            why: self.redactor.text(&parts.join(". ")),
            base_commit: self.r.base.map(str::to_string),
            pairs: c.pairs,
            trials: self.finished(),
            confidence: self.spec.confidence,
            head_bp: c.head_bp,
            base_bp: c.base_bp,
            interval_bp: c.interval_bp,
            worst: c.worst,
            removed: c.removed,
            changed: c.changed,
            tokens: spent.tokens,
            micro_usd: spent.micro_usd,
            proxy_runs: std::mem::take(&mut self.proxy_runs),
        }
    }

    fn explain(&self, c: &Comparison) -> String {
        let (head, margin) = (percent(c.head_bp), self.spec.max_drop);
        let base = percent(c.base_bp.unwrap_or(0));
        match c.verdict {
            EvalVerdict::Passed => {
                format!("the score is {head}, and it did not drop by more than {margin} points")
            }
            EvalVerdict::Regressed => {
                format!("the score dropped from {base} to {head}, and {margin} points are allowed")
            }
            EvalVerdict::BelowMinimum => format!(
                "the score is {head}, under the minimum of {}%",
                self.spec.min_score.unwrap_or(0)
            ),
            EvalVerdict::Inconclusive if (c.pairs as usize) < MIN_PAIRS => format!(
                "only {} cases could be compared with the base, and it takes {MIN_PAIRS} to tell",
                c.pairs
            ),
            EvalVerdict::Inconclusive => format!(
                "the score is {head} and was {base}, but the cases differ too much to tell whether that is chance. More cases would help"
            ),
            EvalVerdict::NoBase => {
                format!("the score is {head}, and the base has no such check to compare with")
            }
            EvalVerdict::Partial => {
                let reason = |side: Side, trials: &[Trial]| {
                    let why = incomplete_reason(self.spec, trials)?;
                    Some(format!("on {}, {why}", side.name()))
                };
                reason(Side::Head, &self.head)
                    .or_else(|| reason(Side::Base, &self.base))
                    .unwrap_or_else(|| "not everything was measured".into())
            }
        }
    }
}

/// The command with its program found, and without the reporter flags that other checks get.
fn resolved(
    root: &Path,
    def: CheckDef,
    env: Option<&BTreeMap<OsString, OsString>>,
) -> prep::Prepared {
    // A check that names its report gets no flags.
    let mut def = def;
    def.report = Some(ReportSpec {
        format: ReportFormat::Junit,
        path: PathBuf::new(),
    });
    let mut prepared = prep::prepare(root, &def, env);
    prepared.def.report = None;
    prepared.report = None;
    prepared
}

/// A `shell` command is joined with spaces, and the folder of a trial can have some.
fn quote_added(original: &[String], argv: Vec<String>) -> Vec<String> {
    let mut old = original.iter().peekable();
    argv.into_iter()
        .map(|arg| {
            if old.next_if(|o| **o == arg).is_some() || !arg.contains(' ') {
                arg
            } else {
                format!("\"{arg}\"")
            }
        })
        .collect()
}

/// The check's variables, with `ours` in place of its own.
///
/// promptfoo asks `OPENAI_API_HOST` and `OPENAI_API_BASE_URL` before `OPENAI_BASE_URL`, so those
/// have to lead to the meter as well. <https://github.com/promptfoo/promptfoo/blob/main/src/providers/openai/index.ts>
fn child_env(
    check: &BTreeMap<String, String>,
    mut ours: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    if let Some(address) = ours.get("OPENAI_BASE_URL").cloned() {
        ours.insert("OPENAI_API_BASE_URL".into(), address);
        ours.insert("OPENAI_API_HOST".into(), String::new());
    }
    // Without it, a tool behind a company proxy would look for the meter there.
    let before = check
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("NO_PROXY"))
        .map(|(_, v)| v.clone())
        .or_else(|| std::env::var("NO_PROXY").ok())
        .or_else(|| std::env::var("no_proxy").ok())
        .filter(|v| !v.is_empty());
    let direct = match before {
        Some(list) => format!("{list},127.0.0.1,localhost"),
        None => "127.0.0.1,localhost".into(),
    };
    ours.insert("NO_PROXY".into(), direct.clone());
    ours.insert("no_proxy".into(), direct);

    // Windows doesn't tell names apart by case, so any spelling of ours has to go.
    let mut env: BTreeMap<String, String> = check
        .iter()
        .filter(|(k, _)| !ours.keys().any(|o| o.eq_ignore_ascii_case(k)))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    env.extend(ours);
    env
}

fn copy_log(from: &Path, to: &mut File, redactor: &Redactor) -> std::io::Result<()> {
    let mut reader = BufReader::new(File::open(from)?);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? > 0 {
        if line.last() != Some(&b'\n') {
            line.push(b'\n');
        }
        to.write_all(&redactor.bytes(&line))?;
        line.clear();
    }
    Ok(())
}

/// As the runner names a check's log.
pub(crate) fn file_name(check: &str) -> String {
    let bad = |c: char| c.is_control() || r#"/\:*?"<>|"#.contains(c);
    check
        .chars()
        .map(|c| if bad(c) { '_' } else { c })
        .collect()
}

/// 9950 is `99.5%`.
fn percent(bp: i32) -> String {
    format!("{}%", f64::from(bp) / 100.0)
}

/// `$2.50`; more digits only when they say something.
fn dollars(micro: u64) -> String {
    let digits = format!("{:06}", micro % 1_000_000);
    let cents = digits.trim_end_matches('0');
    format!("${}.{cents:0<2}", micro / 1_000_000)
}

fn no_answer(unanswered: &Unanswered) -> String {
    let calls = match unanswered.calls {
        1 => "1 model call".to_string(),
        n => format!("{n} model calls"),
    };
    let status = match unanswered.status {
        Some(status) => format!(" (HTTP {status})"),
        None => String::new(),
    };
    format!("{calls} got an error instead of an answer{status}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn money_is_written_with_at_least_two_digits() {
        assert_eq!(dollars(2_500_000), "$2.50");
        assert_eq!(dollars(10_000), "$0.01");
        assert_eq!(dollars(9_120), "$0.00912");
        assert_eq!(dollars(3_000_000), "$3.00");
    }

    #[test]
    fn only_added_arguments_are_quoted() {
        let v = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let old = v(&["promptfoo", "eval", "-c", "a b"]);
        let new = v(&[
            "promptfoo",
            "eval",
            "-c",
            "a b",
            "--output",
            "C:/my files/r.json",
        ]);
        let want = v(&[
            "promptfoo",
            "eval",
            "-c",
            "a b",
            "--output",
            "\"C:/my files/r.json\"",
        ]);
        assert_eq!(quote_added(&old, new), want);
    }
}
