//! `preci wait`: block until a run is done, then print its digest.

use std::path::Path;
use std::time::{Duration, Instant};

use clap::Args;
use notify::{RecursiveMode, Watcher};
use preci_core::paths::PreciPaths;
use preci_core::report::RunReport;

use crate::output::{OutputMode, current_mode, render, use_color};

#[derive(Args, Debug)]
pub struct WaitArgs {
    /// The run to wait for. Defaults to the latest run.
    pub run: Option<String>,
    /// How long to wait before giving up (exit code 3), such as `90s` or `30m`. Defaults to 30m, and under a coding agent to a little less than its shell tool allows.
    #[arg(long, value_parser = humantime::parse_duration)]
    pub timeout: Option<Duration>,
    /// Print the short digest meant for coding agents.
    #[arg(long)]
    pub agent: bool,
}

pub fn wait(args: WaitArgs) -> i32 {
    let repo = match super::open_repo() {
        Ok(Some(r)) => r,
        Ok(None) => {
            println!("{}", super::NOT_A_REPO);
            return 0;
        }
        Err(e) => {
            eprintln!("preci: {}", super::with_doctor(&e));
            return 1;
        }
    };
    let runs = PreciPaths::for_repo(&repo).runs;
    let Some(id) = args.run.clone().or_else(|| latest_run(&runs)) else {
        eprintln!("preci: there is no run to wait for yet. Run `preci run --detach` to start one.");
        return 1;
    };
    let dir = runs.join(&id);
    if !dir.is_dir() {
        eprintln!(
            "preci: there is no run called {id} in this repo. Run `preci run --detach` to start one."
        );
        return 1;
    }

    let agents = crate::background::patience_now();
    let timeout = args
        .timeout
        .or(agents)
        .unwrap_or(Duration::from_secs(30 * 60));
    let life = crate::pipeline::progress::SignOfLife::of(&dir, &id);
    let waited = wait_for_done(&dir, timeout, &|| false);
    drop(life);
    if waited == Waited::Gone {
        eprintln!(
            "preci: run {id} was stopped before it was done, so there is no result. Run `preci run` to check again."
        );
        return 1;
    }
    if waited == Waited::Going {
        let how_far = crate::pipeline::progress::line_of(&dir)
            .map_or_else(String::new, |line| format!(" ({line})"));
        let next = match agents {
            Some(_) => crate::background::how_to_wait(&id),
            None => format!("Run `preci wait {id}` to keep waiting."),
        };
        println!(
            "preci: run {id} is still going after {}{how_far}. {next}",
            humantime::format_duration(timeout)
        );
        return 3;
    }

    let code = std::fs::read_to_string(dir.join("done"))
        .ok()
        .and_then(|t| t.trim().parse::<i32>().ok())
        .unwrap_or(1);
    if let Ok(message) = std::fs::read_to_string(dir.join("message.txt")) {
        println!("{}", message.trim());
        return code;
    }
    if let Ok(message) = std::fs::read_to_string(dir.join("error.txt")) {
        eprintln!(
            "preci: run {id} stopped early: {}. Run `preci run` to try again.",
            message.trim()
        );
        return code;
    }
    let report: Option<RunReport> = std::fs::read(dir.join("report.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let Some(report) = report else {
        eprintln!("preci: run {id} left no report. Run `preci run` to try again.");
        return 1;
    };
    let notes: Vec<String> = std::fs::read(dir.join("meta.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|m| {
            m.get("notes")?.as_array().map(|a| {
                a.iter()
                    .filter_map(|n| n.as_str().map(String::from))
                    .collect()
            })
        })
        .unwrap_or_default();
    let mode = current_mode(args.agent);
    let text = render(&report, mode, &notes, use_color());
    let agent = mode == OutputMode::Agent;
    print!("{}", crate::heavy::under(&repo, &report, agent, text));
    code
}

/// The run started most recently, by the time its `started` marker was written.
pub(crate) fn latest_run(runs: &Path) -> Option<String> {
    std::fs::read_dir(runs)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|e| {
            let modified = std::fs::metadata(e.path().join("started"))
                .ok()?
                .modified()
                .ok()?;
            Some((modified, e.file_name().to_string_lossy().into_owned()))
        })
        .max()
        .map(|(_, name)| name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Waited {
    Done,
    /// The time is up, or waiting was cancelled.
    Going,
    /// The run was killed. There will be no result.
    Gone,
}

/// Block until `<dir>/done` exists, until its run is gone, or until `cancelled` is true. A file
/// watch wakes it at once; a short poll covers watchers that miss an event and everything else.
pub(crate) fn wait_for_done(dir: &Path, timeout: Duration, cancelled: &dyn Fn() -> bool) -> Waited {
    let done = dir.join("done");
    let (tx, rx) = std::sync::mpsc::channel();
    let watcher = notify::recommended_watcher(move |event| {
        let _ = tx.send(event);
    })
    .ok()
    .and_then(|mut w| w.watch(dir, RecursiveMode::NonRecursive).ok().map(|()| w));
    let deadline = Instant::now() + timeout;
    loop {
        if done.exists() {
            return Waited::Done;
        }
        if cancelled() {
            return Waited::Going;
        }
        if crate::alive::is_gone(dir) {
            return Waited::Gone;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Waited::Going;
        }
        let nap = left.min(Duration::from_millis(500));
        if watcher.is_some() {
            let _ = rx.recv_timeout(nap);
        } else {
            std::thread::sleep(nap);
        }
    }
}
