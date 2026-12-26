//! `preci mcp`: serve preci to coding agents over MCP (stdio).
//!
//! The protocol and the tool list live in `preci-mcp`. This file is the [`Backend`] that reads
//! the run directories, the log index and the run pipeline.

use std::path::{Path, PathBuf};
use std::time::Duration;

use preci_core::git::Repo;
use preci_core::paths::PreciPaths;
use preci_core::report::{CheckStatus, Novelty, RunReport};
use preci_index::{Index, SearchQuery};
use preci_mcp::{Backend, Cancel, Person};

use crate::pipeline::{PipelineError, PipelineOpts, run_pipeline_full};

use super::wait::{Waited, latest_run, wait_for_done};

/// How long `preci_wait` waits when the agent gives no timeout.
const DEFAULT_WAIT: Duration = Duration::from_secs(30);
/// The longest `preci_wait` will block, whatever the agent asks for.
const MAX_WAIT: Duration = Duration::from_secs(120);
/// How many recent runs `preci_history` looks at.
const HISTORY_RUNS: usize = 50;

/// Start the server on this process's stdin and stdout. Returns the exit code.
pub fn run() -> i32 {
    let stdin = std::io::BufReader::new(std::io::stdin());
    match preci_mcp::serve(&CliBackend::default(), stdin, std::io::stdout()) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!(
                "preci: the MCP connection broke: {e}. Restart the agent, then run `preci doctor`."
            );
            1
        }
    }
}

/// Backend over the repo around the current directory. The repo is looked up per call, so the
/// server can start (and explain itself) outside a repo.
#[derive(Default)]
pub struct CliBackend {
    asked: super::in_harness::Session,
}

struct Ctx {
    repo: Repo,
    paths: PreciPaths,
}

impl Ctx {
    fn open() -> Result<Ctx, String> {
        match super::open_repo() {
            Ok(Some(repo)) => {
                let paths = PreciPaths::for_repo(&repo);
                Ok(Ctx { repo, paths })
            }
            Ok(None) => Err(super::NOT_A_REPO.to_string()),
            Err(e) => Err(format!("preci: {}", super::with_doctor(&e))),
        }
    }

    fn index(&self) -> Result<Index, String> {
        Index::open(&self.paths.index_db).map_err(|e| format!("preci: {e:#}"))
    }

    /// The run to use: the one asked for, else the latest.
    fn run_id(&self, asked: Option<&str>) -> Result<String, String> {
        match asked {
            Some(id) => {
                // Ids become folder names; keep them to the characters preci makes.
                let plain = !id.is_empty()
                    && id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
                if !plain || !self.paths.runs.join(id).is_dir() {
                    return Err(format!(
                        "preci: there is no run called {id} in this repo. Call preci_status to see the latest run, or preci_rerun to start one."
                    ));
                }
                Ok(id.to_string())
            }
            None => latest_run(&self.paths.runs).ok_or_else(|| NO_RUNS.to_string()),
        }
    }

    fn run_dir(&self, id: &str) -> PathBuf {
        self.paths.runs.join(id)
    }
}

const NO_RUNS: &str =
    "preci: there are no runs in this repo yet. Call preci_rerun to run the checks.";

/// False while the run is going. An error when it was killed.
fn is_done(id: &str, dir: &Path) -> Result<bool, String> {
    if crate::alive::is_gone(dir) {
        return Err(gone(id));
    }
    Ok(dir.join("done").exists())
}

fn gone(id: &str) -> String {
    format!(
        "preci: run {id} was stopped before it was done, so there is no result. Call preci_rerun to check again."
    )
}

fn read_report(dir: &Path) -> Option<RunReport> {
    serde_json::from_slice(&std::fs::read(dir.join("report.json")).ok()?).ok()
}

/// The digest of a finished run, or why there is none.
fn finished_digest(id: &str, dir: &Path) -> Result<String, String> {
    let error = std::fs::read_to_string(dir.join("error.txt"));
    // Complete as it is, and another run would end the same way: a person has to approve commands,
    // or there are no checks.
    if let Ok(message) = std::fs::read_to_string(dir.join("message.txt")) {
        let message = message.trim().to_string();
        return if error.is_ok() {
            Err(message)
        } else {
            Ok(message)
        };
    }
    if let Ok(message) = error {
        return Err(format!(
            "preci: run {id} stopped early: {}. Call preci_rerun to try again.",
            message.trim()
        ));
    }
    read_report(dir)
        .map(|r| preci_digest::render_agent_with_logs(&r))
        .ok_or_else(|| format!("preci: run {id} left no report. Call preci_rerun to try again."))
}

impl Backend for CliBackend {
    fn status(&self) -> Result<String, String> {
        let ctx = Ctx::open()?;
        let id = ctx.run_id(None)?;
        let dir = ctx.run_dir(&id);
        if !is_done(&id, &dir)? {
            return Ok(format!(
                "Run {id} is still going. Call preci_wait to get its digest."
            ));
        }
        let digest = finished_digest(&id, &dir)?;
        let first = digest.lines().next().unwrap_or_default();
        Ok(format!(
            "Latest run {id} is finished: {first}\nCall preci_digest for the details."
        ))
    }

    fn wait(
        &self,
        run: Option<&str>,
        timeout_s: Option<u64>,
        cancel: &Cancel<'_>,
    ) -> Result<String, String> {
        let ctx = Ctx::open()?;
        let id = ctx.run_id(run)?;
        let dir = ctx.run_dir(&id);
        let timeout = timeout_s
            .map_or(DEFAULT_WAIT, Duration::from_secs)
            .min(MAX_WAIT);
        let started = std::time::Instant::now();
        let waited = wait_for_done(&dir, timeout, &|| cancel.is_cancelled());
        if waited == Waited::Gone {
            return Err(gone(&id));
        }
        if waited == Waited::Going {
            let secs = started.elapsed().as_secs_f64();
            return Ok(if cancel.is_cancelled() {
                format!(
                    "Input closed before run {id} finished (waited {secs:.1}s). Call preci_wait again with run={id} to check on it."
                )
            } else {
                format!(
                    "Run {id} is still running after {secs:.1}s. Call preci_wait again with run={id} to keep waiting."
                )
            });
        }
        finished_digest(&id, &dir)
    }

    fn digest(&self, run: Option<&str>) -> Result<String, String> {
        let ctx = Ctx::open()?;
        let id = ctx.run_id(run)?;
        let dir = ctx.run_dir(&id);
        if !is_done(&id, &dir)? {
            return Err(format!(
                "preci: run {id} is still going, so it has no digest yet. Call preci_wait with run={id}."
            ));
        }
        finished_digest(&id, &dir)
    }

    fn search(
        &self,
        query: &str,
        run: Option<&str>,
        check: Option<&str>,
        limit: usize,
    ) -> Result<String, String> {
        let ctx = Ctx::open()?;
        let run = run.map(|r| ctx.run_id(Some(r))).transpose()?;
        let hits = ctx
            .index()?
            .search(&SearchQuery {
                text: query.to_string(),
                run,
                check: check.map(String::from),
                limit,
            })
            .map_err(|e| format!("preci: {e:#}"))?;
        if hits.is_empty() {
            return Ok(format!(
                "No log lines match {query:?}. Try fewer or different words, or call preci_digest to see what failed."
            ));
        }
        let mut out = String::new();
        if hits.iter().any(|h| h.run.starts_with("gh_")) {
            out.push_str(preci_digest::HOSTED_NOTE);
            out.push('\n');
        }
        for h in hits {
            out.push_str(&format!(
                "{} {} lines {}-{}: {}\n",
                h.run,
                h.check,
                h.from,
                h.to,
                h.snippet.trim()
            ));
        }
        out.push_str("Call preci_log with run, check, from and to to read a range.");
        Ok(out)
    }

    fn log(&self, run: &str, check: &str, from: u64, to: u64) -> Result<String, String> {
        let ctx = Ctx::open()?;
        let id = ctx.run_id(Some(run))?;
        let text = ctx.index()?.log_range(&id, check, from, to).map_err(|e| {
            format!("preci: {e:#}. Call preci_digest to see the run's check names.")
        })?;
        if text.is_empty() {
            return Ok(format!(
                "Lines {from}-{to} of {check} in run {id} are empty or past the end of the log."
            ));
        }
        if id.starts_with("gh_") {
            return Ok(format!("{}\n{text}", preci_digest::HOSTED_NOTE));
        }
        Ok(text)
    }

    fn rerun(
        &self,
        check: Option<&str>,
        all: bool,
        fresh: bool,
        tests: &[String],
    ) -> Result<String, String> {
        if all && check.is_some() {
            return Err("preci: `all` runs every check and `check` runs just one, so pass one of the two. For every check, call preci_rerun with all=true.".to_string());
        }
        let ctx = Ctx::open()?;
        let opts = PipelineOpts {
            only: check.map(|c| vec![c.to_string()]).unwrap_or_default(),
            all,
            clean: false,
            trigger: None,
            agent: true,
            run_id: None,
            on_event: None,
            at: None,
            approved: false,
            fresh,
            deadline: None,
            failed_there: None,
        };
        let outcome = super::runtime()
            .block_on(run_pipeline_full(&ctx.repo, opts))
            .map_err(|e| match e.downcast_ref::<PipelineError>() {
                Some(PipelineError::NoChecks | PipelineError::NoCommits) => format!("preci: {e}"),
                _ => format!("preci: {e:#}"),
            })?;
        let mut text = preci_digest::render_agent_with_logs(&outcome.report);
        if !tests.is_empty() {
            text.push_str(
                "\nNote: preci reran the whole check; it cannot select single tests yet.",
            );
        }
        Ok(text)
    }

    fn waiting(&self, what: &str, person: &dyn Person) -> Result<String, String> {
        super::in_harness::waiting(&Ctx::open()?.repo, what, person, &self.asked)
    }

    fn approve(
        &self,
        what: &str,
        text: &str,
        again: bool,
        person: &dyn Person,
    ) -> Result<String, String> {
        super::in_harness::approve(&Ctx::open()?.repo, what, text, again, person, &self.asked)
    }

    fn offers_agent_approval(&self) -> bool {
        Ctx::open().is_ok_and(|ctx| crate::agent_yes::is_on(&ctx.repo))
    }

    fn approve_commands(
        &self,
        code: Option<&str>,
        reason: Option<&str>,
        person: &dyn Person,
    ) -> Result<String, String> {
        let client = person.client().map(|c| c.name);
        let by = client.filter(|name| !name.is_empty());
        let by = by.map_or_else(|| "an MCP client".into(), |n| crate::given::harmless(&n));
        // Room for what the server cuts off a longer text.
        let most = preci_mcp::MAX_OUTPUT_CHARS;
        super::agent_approve::step(&Ctx::open()?.repo, code, reason, &by, most)
    }

    fn offers_ci(&self) -> bool {
        super::ci::is_on()
    }

    fn ci(&self, target: Option<&str>) -> Result<String, String> {
        super::ci::for_agent(&Ctx::open()?.repo, target)
    }

    fn history(&self, test: &str) -> Result<String, String> {
        let ctx = Ctx::open()?;
        let mut runs: Vec<(std::time::SystemTime, RunReport)> = std::fs::read_dir(&ctx.paths.runs)
            .map_err(|_| NO_RUNS.to_string())?
            .filter_map(Result::ok)
            .filter_map(|e| {
                let started = std::fs::metadata(e.path().join("started"))
                    .ok()?
                    .modified()
                    .ok()?;
                Some((started, read_report(&e.path())?))
            })
            .collect();
        if runs.is_empty() {
            return Err(NO_RUNS.to_string());
        }
        runs.sort_by_key(|(t, _)| std::cmp::Reverse(*t));
        runs.truncate(HISTORY_RUNS);

        let mut failed = Vec::new();
        let mut ran = 0usize;
        for (_, report) in &runs {
            let covered = report
                .checks
                .iter()
                .any(|c| !matches!(c.status, CheckStatus::Skipped(_)));
            if !covered {
                continue;
            }
            ran += 1;
            let hit = report
                .checks
                .iter()
                .flat_map(|c| &c.failures)
                .find(|f| f.test_id.as_deref() == Some(test));
            if let Some(f) = hit {
                failed.push((report.id.0.clone(), f.novelty));
            }
        }
        if failed.is_empty() {
            return Ok(format!(
                "{test:?} did not fail in any of the last {ran} runs (or its name differs from the digest). Call preci_search to look for it in the logs."
            ));
        }
        let label = |n: Novelty| match n {
            Novelty::New => "new",
            Novelty::BaseFailing => "failing on the base branch too",
            Novelty::Flaky => "flaky",
            Novelty::Unknown => "not compared with the base branch",
        };
        let mut out = format!(
            "{test:?} failed in {} of the last {ran} runs. Newest first:\n",
            failed.len()
        );
        for (id, novelty) in failed.iter().take(10) {
            out.push_str(&format!("  {id}: {}\n", label(*novelty)));
        }
        out.push_str("Call preci_digest with a run id for details.");
        Ok(out)
    }
}
