//! The eval runner, against a stub model provider and a stub eval tool. No real call is made.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use preci_cli::evals::{Direct, EvalOutcome, EvalRun, UpstreamFor, run_eval};
use preci_cli::pipeline::EventSink;
use preci_core::config::{Budget, CheckDef, parse_config};
use preci_core::report::{CheckStatus, EvalVerdict};
use preci_llm::Upstream;
use preci_runner::RunEvent;
use preci_stubs::{StubLlm, eval_tool_path};
use preci_testkit::{FixtureRepo, fake_tool_path, fixture};
use tempfile::TempDir;

const GOOD: &str = "Think step by step.\n";
const BAD: &str = "Answer at once.\n";
const KEY: &str = "very-private-key-0123456789";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = preci_testkit::sandboxed("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn slashed(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// Sends every call to the stub, and hands out a proxy run id for each trial.
struct Proxy {
    url: String,
    asked: Mutex<Vec<(String, u8, Budget)>>,
}

impl UpstreamFor for Proxy {
    fn upstream(
        &self,
        commit: &str,
        trial: u8,
        left: &Budget,
    ) -> Result<(Upstream, Option<String>)> {
        let mut asked = self.asked.lock().unwrap();
        asked.push((commit.to_string(), trial, *left));
        let up = Upstream {
            anthropic: self.url.clone(),
            openai: format!("{}/v1", self.url),
            bearer: None,
        };
        Ok((up, Some(format!("run{}", asked.len()))))
    }
}

/// The server refuses, and quotes a key.
struct Refuses;

impl UpstreamFor for Refuses {
    fn upstream(&self, _: &str, _: u8, _: &Budget) -> Result<(Upstream, Option<String>)> {
        anyhow::bail!("the model proxy is off for {KEY}")
    }
}

/// What a test can change about a run.
struct With<'a> {
    base: Option<&'a str>,
    setup: &'a [Vec<String>],
    upstream: &'a dyn UpstreamFor,
    limit: Duration,
    on_event: Option<EventSink>,
}

/// A repo with a prompt on `main`, and a stub provider.
struct Bench {
    fx: FixtureRepo,
    llm: StubLlm,
    proxy: Proxy,
    base: String,
    files: TempDir,
    runs: Mutex<u32>,
}

impl Bench {
    fn new() -> Bench {
        let fx = fixture("empty");
        fx.write("prompt.txt", GOOD);
        git(fx.dir.path(), &["add", "-A"]);
        git(fx.dir.path(), &["commit", "-q", "-m", "prompt"]);
        let base = git(fx.dir.path(), &["rev-parse", "HEAD"]);
        let llm = StubLlm::start();
        Bench {
            proxy: Proxy {
                url: llm.url(),
                asked: Mutex::default(),
            },
            fx,
            llm,
            base,
            files: tempfile::tempdir().unwrap(),
            runs: Mutex::new(0),
        }
    }

    /// A bench whose working tree has the prompt that loses 8 cases of 20.
    fn worse() -> Bench {
        let b = Bench::new();
        b.fx.write("prompt.txt", BAD);
        b
    }

    fn trees(&self) -> PathBuf {
        self.files.path().join("trees")
    }

    fn cache(&self) -> PathBuf {
        self.files.path().join("cache")
    }

    fn next_run_dir(&self) -> PathBuf {
        let mut n = self.runs.lock().unwrap();
        *n += 1;
        self.files.path().join(format!("run-{n}"))
    }

    fn plan<'a>(&'a self, def: &'a CheckDef, run_dir: &'a Path, cache: &'a Path) -> EvalRun<'a> {
        EvalRun {
            repo: &self.fx.repo,
            name: "answers",
            def,
            head_root: self.fx.dir.path(),
            base: Some(&self.base),
            setup: &[],
            run_dir,
            cache_dir: cache,
            trees_dir: None,
            upstream: &self.proxy,
            limit: Duration::from_secs(300),
            on_event: None,
            env: None,
        }
    }

    fn run(&self, def: &CheckDef) -> EvalOutcome {
        self.run_with(def, |_| {})
    }

    fn run_with<'a>(
        &'a self,
        def: &'a CheckDef,
        change: impl FnOnce(&mut With<'a>),
    ) -> EvalOutcome {
        let mut with = With {
            base: Some(&self.base),
            setup: &[],
            upstream: &self.proxy,
            limit: Duration::from_secs(300),
            on_event: None,
        };
        change(&mut with);
        let (run_dir, cache, trees) = (self.next_run_dir(), self.cache(), self.trees());
        let plan = EvalRun {
            trees_dir: Some(&trees),
            base: with.base,
            setup: with.setup,
            upstream: with.upstream,
            limit: with.limit,
            on_event: with.on_event,
            ..self.plan(def, &run_dir, &cache)
        };
        let out = runtime().block_on(run_eval(&plan)).expect("run_eval");
        self.assert_clean(&run_dir);
        out
    }

    /// Nothing of a trial is left: no checkout, no result file, no raw log.
    fn assert_clean(&self, run_dir: &Path) {
        assert_eq!(self.checkouts(), 0, "a checkout of the base was left");
        let listed = git(self.fx.dir.path(), &["worktree", "list", "--porcelain"]);
        assert_eq!(listed.matches("worktree ").count(), 1, "{listed}");
        assert!(
            !run_dir.join("evals").exists(),
            "files of the trials were left"
        );
    }

    fn checkouts(&self) -> usize {
        let entries = std::fs::read_dir(self.trees());
        entries
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_dir())
            .count()
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// An eval check. `run` and `eval` are YAML; `more` holds further lines of the check.
fn check(run: &str, eval: &str, more: &str) -> CheckDef {
    let yaml = format!(
        "version: 1\nchecks:\n  answers:\n    kind: eval\n    run: {run}\n    eval: {{ tool: cases, {eval} }}\n{more}"
    );
    let mut config = parse_config(&yaml).unwrap_or_else(|e| panic!("{e}\n{yaml}"));
    config.checks.shift_remove("answers").unwrap()
}

/// The stub tool with 20 cases, and more arguments.
fn stub(more: &str) -> String {
    let tool = slashed(&eval_tool_path());
    format!("[\"{tool}\", \"--prompt\", \"prompt.txt\", \"--cases\", \"20\"{more}]")
}

const PLENTY: &str = "budget: { tokens: 1000000 }";

fn plain() -> CheckDef {
    check(&stub(""), PLENTY, "")
}

/// A shell line: `first`, then the stub tool with 20 cases.
fn shell(first: &str) -> CheckDef {
    let tool = slashed(&eval_tool_path());
    let line = format!("{first}&& \"{tool}\" --prompt prompt.txt --cases 20");
    let quoted = serde_json::to_string(&line).unwrap();
    check(&quoted, PLENTY, "    shell: true\n")
}

fn var(name: &str) -> String {
    if cfg!(windows) {
        format!("%{name}%")
    } else {
        format!("${name}")
    }
}

fn log_of(o: &EvalOutcome) -> String {
    String::from_utf8_lossy(&std::fs::read(&o.execution.log_path).unwrap()).into_owned()
}

fn assert_partial(o: &EvalOutcome) {
    assert_eq!(o.result.verdict, EvalVerdict::Partial, "{:?}", o.result);
    assert_eq!(o.execution.status, CheckStatus::Failed);
    assert!(!o.result.why.is_empty());
    assert_eq!(o.result.interval_bp, None);
}

#[test]
fn runs_trials_on_both_sides() {
    let b = Bench::new();
    let o = b.run(&plain());
    assert_eq!(b.llm.calls().len(), 120);
    let r = &o.result;
    assert_eq!((r.pairs, r.trials), (20, 3));
    assert_eq!(r.base_commit.as_deref(), Some(b.base.as_str()));
    assert_eq!(r.tokens, 12_000);
    assert_eq!(r.tokens, b.llm.total_tokens());
    // Both sides take turns, so that a provider's bad hour hits both.
    let order: Vec<u8> = b.proxy.asked.lock().unwrap().iter().map(|a| a.1).collect();
    assert_eq!(order, [1, 1, 2, 2, 3, 3]);
}

#[test]
fn regression_is_found() {
    let b = Bench::worse();
    let o = b.run(&plain());
    let r = &o.result;
    assert_eq!(r.verdict, EvalVerdict::Regressed, "{r:?}");
    assert_eq!((r.head_bp, r.base_bp), (6000, Some(10_000)));
    assert_eq!(r.interval_bp, Some((-6352, -1648)));
    assert_eq!(r.worst.len(), 3);
    assert!(r.why.contains("100%") && r.why.contains("60%"), "{}", r.why);
    assert_eq!(o.execution.status, CheckStatus::Failed);
}

#[test]
fn unchanged_prompt_passes() {
    let b = Bench::new();
    let o = b.run(&plain());
    assert_eq!(o.result.verdict, EvalVerdict::Passed, "{:?}", o.result);
    assert_eq!(o.execution.status, CheckStatus::Passed);
    assert_eq!(o.execution.exit_code, Some(0));
}

#[test]
fn inconclusive_follows_the_setting() {
    let tool = slashed(&eval_tool_path());
    let few = format!("[\"{tool}\", \"--prompt\", \"prompt.txt\", \"--cases\", \"3\"]");
    let b = Bench::new();
    let o = b.run(&check(&few, PLENTY, ""));
    assert_eq!(o.result.verdict, EvalVerdict::Inconclusive);
    assert!(o.result.why.contains("3 cases"), "{}", o.result.why);
    assert_eq!(o.execution.status, CheckStatus::Passed);
    let o = b.run(&check(
        &few,
        &format!("{PLENTY}, on_inconclusive: fail"),
        "",
    ));
    assert_eq!(o.execution.status, CheckStatus::Failed);
}

#[test]
fn spent_budget_is_partial() {
    let b = Bench::new();
    let o = b.run(&check(&stub(""), "budget: { tokens: 5000 }", ""));
    assert_partial(&o);
    let r = &o.result;
    assert!(b.llm.total_tokens() <= 5000, "{}", b.llm.total_tokens());
    assert_eq!(r.tokens, b.llm.total_tokens());
    assert!(r.why.contains("5000 tokens"), "{}", r.why);
    assert!(r.why.contains(&format!("{} used", r.tokens)), "{}", r.why);
    assert!(r.why.contains("proves nothing"), "{}", r.why);
    assert_eq!(r.trials, 1);
    // What was left was handed on, so that the org proxy can hold to it as well.
    let asked = b.proxy.asked.lock().unwrap();
    assert_eq!(asked[1].2.tokens, Some(3000));
    // A refused call is no crash: no trial was started again.
    assert_eq!(asked.len(), 3);
}

#[test]
fn spent_dollars_are_partial() {
    let b = Bench::new();
    // 80 x 1 + 20 x 10 micro-dollars a call.
    let eval =
        "budget: { usd: \"0.01\" }, prices: { stub-model: { input: \"1.00\", output: \"10.00\" } }";
    let o = b.run(&check(&stub(""), eval, ""));
    assert_partial(&o);
    assert!(o.result.why.contains("$0.01"), "{}", o.result.why);
    assert!(o.result.micro_usd.unwrap() <= 10_000);
}

#[test]
fn model_without_a_price_is_partial() {
    let b = Bench::new();
    let eval =
        "budget: { usd: \"5.00\" }, prices: { other: { input: \"1.00\", output: \"1.00\" } }";
    let o = b.run(&check(&stub(""), eval, ""));
    assert_partial(&o);
    assert!(o.result.why.contains("stub-model"), "{}", o.result.why);
    assert!(b.llm.calls().is_empty());
}

#[test]
fn partial_even_if_the_tool_exits_0() {
    let b = Bench::new();
    let tool = slashed(&eval_tool_path());
    // Writes a good result first; then its calls hit the cap, which the shell line hides.
    let good = b.files.path().join("good.json");
    std::fs::write(&good, r#"[{"id":"a","score":1},{"id":"b","score":1},{"id":"c","score":1},{"id":"d","score":1},{"id":"e","score":1}]"#).unwrap();
    let fake = slashed(&fake_tool_path());
    let line = format!(
        "\"{fake}\" --write-file \"{}\" --from \"{}\" && \"{tool}\" --prompt prompt.txt --cases 20 --output other.json || \"{fake}\" --exit 0",
        var("PRECI_EVAL_OUT"),
        slashed(&good)
    );
    let quoted = serde_json::to_string(&line).unwrap();
    let def = check(&quoted, "budget: { tokens: 1000 }", "    shell: true\n");
    let o = b.run(&def);
    assert_partial(&o);
    assert!(o.result.why.contains("1000 tokens"), "{}", o.result.why);
}

/// Runs the stub tool, then hands in a promptfoo result that reports `tokens`. The stub's own
/// promptfoo file lacks `results.stats`, where the real one has the total.
fn promptfoo_reporting(b: &Bench, tokens: u64, stub_args: &str) -> CheckDef {
    let rows: Vec<String> = (0..6)
        .map(|i| {
            format!(
                r#"{{"promptIdx":0,"testIdx":{i},"vars":{{"n":{i}}},"provider":{{"id":"m"}},"success":true,"score":1}}"#
            )
        })
        .collect();
    let file = b.files.path().join(format!("promptfoo-{tokens}.json"));
    let json = format!(
        r#"{{"results":{{"version":3,"results":[{}],"stats":{{"tokenUsage":{{"total":{tokens}}}}}}}}}"#,
        rows.join(",")
    );
    std::fs::write(&file, json).unwrap();
    let mut def = shell("");
    let eval = def.eval.as_mut().unwrap();
    eval.tool = preci_core::config::EvalTool::Promptfoo;
    eval.output = Some("r.json".into());
    let (tool, fake) = (slashed(&eval_tool_path()), slashed(&fake_tool_path()));
    let dir = var("PRECI_EVAL_DIR");
    def.run = vec![format!(
        "\"{tool}\" --prompt prompt.txt --cases 20 --output \"{dir}/calls.json\" {stub_args} && \"{fake}\" --write-file \"{dir}/r.json\" --from \"{}\"",
        slashed(&file)
    )];
    def
}

#[test]
fn unmetered_usage_is_partial() {
    let b = Bench::new();
    let around = format!("--ignore-base-url {}", b.llm.url());
    let o = b.run(&promptfoo_reporting(&b, 2000, &around));
    assert_partial(&o);
    assert_eq!(o.result.tokens, 0);
    assert!(o.result.why.contains("budget"), "{}", o.result.why);
    assert!(
        o.result.why.contains("ANTHROPIC_BASE_URL"),
        "{}",
        o.result.why
    );
    assert_eq!(b.llm.calls().len(), 20, "it went on after the first trial");
}

/// Each trial meters 2000 tokens. One more than that went somewhere else.
#[test]
fn usage_is_compared_with_what_was_metered() {
    let b = Bench::new();
    let o = b.run(&promptfoo_reporting(&b, 2000, ""));
    assert_eq!(o.result.verdict, EvalVerdict::Passed, "{:?}", o.result);
    assert_partial(&b.run(&promptfoo_reporting(&b, 2001, "")));
}

/// Copies a result file to where preci reads it, without any model call.
fn copies(from: &Path) -> CheckDef {
    let fake = slashed(&fake_tool_path());
    let line = format!(
        "\"{fake}\" --write-file \"{}\" --from \"{}\"",
        var("PRECI_EVAL_OUT"),
        slashed(from)
    );
    check(
        &serde_json::to_string(&line).unwrap(),
        PLENTY,
        "    shell: true\n",
    )
}

#[test]
fn no_model_calls_and_no_reported_usage_is_fine() {
    let b = Bench::new();
    let good = b.files.path().join("good.json");
    let cases: Vec<String> = (0..6)
        .map(|i| format!(r#"{{"id":"c{i}","score":1}}"#))
        .collect();
    std::fs::write(&good, format!("[{}]", cases.join(","))).unwrap();
    let o = b.run(&copies(&good));
    assert_eq!(o.result.verdict, EvalVerdict::Passed, "{:?}", o.result);
    assert!(o.result.why.contains("no model calls"), "{}", o.result.why);
    assert_eq!(o.result.tokens, 0);
}

#[test]
fn a_score_that_is_no_number_is_partial() {
    let b = Bench::new();
    let bad = b.files.path().join("bad.json");
    std::fs::write(&bad, r#"[{"id":"a","score":NaN}]"#).unwrap();
    assert_partial(&b.run(&copies(&bad)));
    std::fs::write(&bad, "[]").unwrap();
    assert_partial(&b.run(&copies(&bad)));
}

#[test]
fn second_run_reuses_base() {
    let b = Bench::new();
    b.run(&plain());
    let o = b.run(&plain());
    assert_eq!(b.llm.calls().len(), 120 + 60);
    assert_eq!(o.result.verdict, EvalVerdict::Passed);
    assert_eq!(o.result.pairs, 20);
    // Only what this run used.
    assert_eq!(o.result.tokens, 6000);
    assert!(log_of(&o).contains("earlier run"), "{}", log_of(&o));
}

/// The packages of the user's folder may not fit the base, and a verified run doesn't have them.
#[test]
fn a_base_measured_with_borrowed_packages_is_not_for_a_run_without() {
    let b = Bench::new();
    let packages = b.fx.dir.path().join("node_modules");
    b.fx.write("node_modules/dep/index.js", "");
    let with = b.run(&plain());
    assert!(!log_of(&with).contains("earlier run"), "{}", log_of(&with));
    let again = b.run(&plain());
    assert!(log_of(&again).contains("earlier run"), "{}", log_of(&again));
    std::fs::remove_dir_all(packages).unwrap();
    let without = b.run(&plain());
    assert!(
        !log_of(&without).contains("earlier run"),
        "{}",
        log_of(&without)
    );
}

#[test]
fn partial_base_is_not_kept() {
    let b = Bench::new();
    let def = plain();
    // Head 1 works. Base 1 fails twice.
    let failing = FailFrom::new(&b, 2);
    let o = b.run_with(&def, |p| p.upstream = &failing);
    assert_partial(&o);
    assert!(o.result.why.contains("base"), "{}", o.result.why);
    let before = b.llm.calls().len();
    assert_eq!(b.run(&def).result.verdict, EvalVerdict::Passed);
    assert_eq!(b.llm.calls().len(), before + 120);
}

/// Makes the first call of every trial attempt from number `from` on fail.
struct FailFrom<'a> {
    bench: &'a Bench,
    from: usize,
}

impl<'a> FailFrom<'a> {
    fn new(bench: &'a Bench, from: usize) -> Self {
        FailFrom { bench, from }
    }
}

impl UpstreamFor for FailFrom<'_> {
    fn upstream(&self, c: &str, t: u8, left: &Budget) -> Result<(Upstream, Option<String>)> {
        let up = self.bench.proxy.upstream(c, t, left)?;
        if self.bench.proxy.asked.lock().unwrap().len() >= self.from {
            self.bench.llm.fail_next(500);
        }
        Ok(up)
    }
}

#[test]
fn changed_check_measures_base_again() {
    let b = Bench::new();
    b.run(&plain());
    b.run(&check(&stub(""), &format!("{PLENTY}, max_drop: 6"), ""));
    assert_eq!(b.llm.calls().len(), 240);
    // The setup decides what the base runs with.
    let fake = slashed(&fake_tool_path());
    let setup = [vec![fake, "--exit".into(), "0".into()]];
    let def = plain();
    b.run_with(&def, |p| p.setup = &setup);
    assert_eq!(b.llm.calls().len(), 360);
}

#[test]
fn old_base_result_is_measured_again() {
    let b = Bench::new();
    b.run(&plain());
    let dir = b.cache().join("evals");
    let file = std::fs::read_dir(&dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let at = saved["saved_at"].as_i64().unwrap();
    saved["saved_at"] = (at - 7 * 24 * 60 * 60 - 1).into();
    std::fs::write(&file, saved.to_string()).unwrap();
    b.run(&plain());
    assert_eq!(b.llm.calls().len(), 240);
    // A damaged file is no result either.
    std::fs::write(&file, "{").unwrap();
    b.run(&plain());
    assert_eq!(b.llm.calls().len(), 360);
}

#[test]
fn crashed_trial_is_retried_once_then_partial() {
    let b = Bench::new();
    // One bad answer: the trial is run again, and that is said.
    b.llm.fail_next(500);
    let o = b.run(&plain());
    assert_eq!(o.result.verdict, EvalVerdict::Passed, "{:?}", o.result);
    assert!(o.result.why.contains("again"), "{}", o.result.why);
    assert_eq!(b.proxy.asked.lock().unwrap().len(), 7);

    let b = Bench::new();
    let o = b.run(&check(&stub(", \"--crash-after\", \"2\""), PLENTY, ""));
    assert_partial(&o);
    assert!(o.result.why.contains("exit code 3"), "{}", o.result.why);
    assert_eq!(b.llm.calls().len(), 4, "two attempts of two calls");
    assert_eq!(o.result.trials, 0);
    // What the crashed attempts used still counts.
    assert_eq!(o.result.tokens, 400);
}

#[test]
fn base_that_cannot_run_is_partial() {
    let b = Bench::new();
    git(b.fx.dir.path(), &["mv", "prompt.txt", "new.txt"]);
    let tool = slashed(&eval_tool_path());
    let run = format!("[\"{tool}\", \"--prompt\", \"new.txt\", \"--cases\", \"20\"]");
    let o = b.run(&check(&run, PLENTY, ""));
    assert_partial(&o);
    assert!(o.result.why.contains("base"), "{}", o.result.why);

    // A base that can't be checked out costs nothing.
    let b = Bench::new();
    let gone = "0123456789012345678901234567890123456789";
    let def = plain();
    let o = b.run_with(&def, |p| p.base = Some(gone));
    assert_partial(&o);
    assert!(b.llm.calls().is_empty());

    // Nor does one whose setup fails.
    let setup = [vec![
        slashed(&fake_tool_path()),
        "--exit".into(),
        "9".into(),
    ]];
    let o = b.run_with(&def, |p| p.setup = &setup);
    assert_partial(&o);
    assert!(o.result.why.contains("setup"), "{}", o.result.why);
    assert!(b.llm.calls().is_empty());
}

/// Otherwise the base would be measured with other files than its commit has.
#[test]
fn a_setup_that_changes_the_base_is_partial() {
    let b = Bench::new();
    let dir = b.fx.dir.path();
    // `git mv` stands in for a setup that edits a committed file, or moves a submodule.
    let commands = [
        vec!["git", "mv", "prompt.txt", "other.txt"],
        vec![
            "git",
            "-c",
            "user.name=a",
            "-c",
            "user.email=a@b.test",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x",
        ],
    ];
    for command in commands {
        let setup = [command.iter().map(ToString::to_string).collect()];
        let def = plain();
        let o = b.run_with(&def, |p| p.setup = &setup);
        assert_partial(&o);
        assert!(
            o.result.why.contains("setup of the base"),
            "{}",
            o.result.why
        );
        assert!(b.llm.calls().is_empty(), "nothing was spent");
    }
    // A submodule that the setup leaves at another commit than the base pins.
    let inner = tempfile::tempdir().unwrap();
    git(inner.path(), &["init", "-q", "-b", "main"]);
    git(inner.path(), &["config", "user.name", "t"]);
    git(inner.path(), &["config", "user.email", "t@example.com"]);
    for text in ["one", "two"] {
        std::fs::write(inner.path().join("a.txt"), text).unwrap();
        git(inner.path(), &["add", "."]);
        git(inner.path(), &["commit", "-qm", text]);
    }
    let from = slashed(inner.path());
    git(
        dir,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &from,
            "lib",
        ],
    );
    git(&dir.join("lib"), &["checkout", "-q", "HEAD~1"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-qm", "lib"]);
    let base = git(dir, &["rev-parse", "HEAD"]);
    let clone = |more: &[&str]| -> Vec<String> {
        let all = [
            "git",
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "-q",
            "--init",
        ];
        all.iter().chain(more).map(ToString::to_string).collect()
    };
    let def = plain();
    let moved = [clone(&["--remote"])];
    let o = b.run_with(&def, |p| (p.base, p.setup) = (Some(base.as_str()), &moved));
    assert_partial(&o);
    assert!(o.result.why.contains("lib"), "{}", o.result.why);
    let pinned = [clone(&[])];
    let o = b.run_with(&def, |p| (p.base, p.setup) = (Some(base.as_str()), &pinned));
    assert_eq!(o.result.verdict, EvalVerdict::Passed, "{:?}", o.result);
}

#[test]
fn check_missing_on_base_is_no_base() {
    let b = Bench::worse();
    let def = plain();
    let o = b.run_with(&def, |p| p.base = None);
    let r = &o.result;
    assert_eq!(r.verdict, EvalVerdict::NoBase, "{r:?}");
    assert_eq!(
        (r.base_bp, r.base_commit.as_ref(), r.trials),
        (None, None, 3)
    );
    assert_eq!(b.llm.calls().len(), 60);
    let strict = check(&stub(""), &format!("{PLENTY}, min_score: 80"), "");
    let o = b.run_with(&strict, |p| p.base = None);
    assert_eq!(o.result.verdict, EvalVerdict::BelowMinimum);
    assert_eq!(o.execution.status, CheckStatus::Failed);
}

#[test]
fn a_program_that_is_missing_says_so() {
    let b = Bench::new();
    let o = b.run(&check("[\"preci-no-such-tool\"]", PLENTY, ""));
    assert_partial(&o);
    let why = o.execution.not_started.expect("not_started");
    assert!(why.program.contains("preci-no-such-tool"));
}

#[test]
fn result_path_outside_the_trial_is_refused() {
    let b = Bench::new();
    for path in ["../r.json", "/tmp/r.json"] {
        let mut def = plain();
        def.eval.as_mut().unwrap().output = Some(path.into());
        let o = b.run(&def);
        assert_partial(&o);
        assert!(o.result.why.contains("PRECI_EVAL_DIR"), "{}", o.result.why);
    }
    assert!(b.llm.calls().is_empty());
}

#[test]
fn timeout_covers_all_trials() {
    let b = Bench::new();
    let slow = {
        let fake = slashed(&fake_tool_path());
        let tool = slashed(&eval_tool_path());
        let line =
            format!("\"{fake}\" --sleep-ms 1500 && \"{tool}\" --prompt prompt.txt --cases 1");
        check(
            &serde_json::to_string(&line).unwrap(),
            PLENTY,
            "    shell: true\n    timeout: 60s\n",
        )
    };
    let started = Instant::now();
    let o = b.run_with(&slow, |p| p.limit = Duration::from_secs(4));
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_partial(&o);
    assert!(o.result.why.contains("4s"), "{}", o.result.why);
    assert!(o.result.why.contains("timeout"), "{}", o.result.why);
}

#[test]
fn stopping_kills_tool_and_meter() {
    let b = Bench::new();
    let (go, done) = (b.files.path().join("go"), b.files.path().join("done"));
    let fake = slashed(&fake_tool_path());
    let line = format!(
        "echo {}&& \"{fake}\" --wait-for-file \"{}\" && \"{fake}\" --touch-file \"{}\"",
        var("ANTHROPIC_BASE_URL"),
        slashed(&go),
        slashed(&done)
    );
    let def = check(
        &serde_json::to_string(&line).unwrap(),
        PLENTY,
        "    shell: true\n",
    );
    let (send, seen) = std::sync::mpsc::channel();
    let send = Mutex::new(send);
    let sink: EventSink = Arc::new(move |e| {
        if let RunEvent::Line(_, line) = e
            && line.starts_with("http://")
        {
            let _ = send.lock().unwrap().send(line);
        }
    });
    let (run_dir, cache, trees) = (b.next_run_dir(), b.cache(), b.trees());
    let mut plan = b.plan(&def, &run_dir, &cache);
    plan.trees_dir = Some(&trees);
    plan.on_event = Some(sink);
    let address = runtime().block_on(async {
        let mut run = std::pin::pin!(run_eval(&plan));
        loop {
            tokio::select! {
                r = &mut run => panic!("ended by itself: {:?}", r.map(|o| o.result)),
                () = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
            if let Ok(line) = seen.try_recv() {
                break line;
            }
        }
        // Leaving here drops the run.
    });
    std::fs::write(&go, "").unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert!(!done.exists(), "the tool went on");
    let host = address.trim_start_matches("http://").split('/').next();
    let port = host.unwrap().parse::<std::net::SocketAddr>().unwrap();
    assert!(
        std::net::TcpStream::connect_timeout(&port, Duration::from_secs(1)).is_err(),
        "the meter still listens"
    );
    b.assert_clean(&run_dir);
}

#[test]
fn log_has_every_trial() {
    let b = Bench::new();
    let lines = Arc::new(Mutex::new(Vec::new()));
    let (starts, ends) = (Arc::new(Mutex::new(0)), Arc::new(Mutex::new(0)));
    let sink: EventSink = {
        let (lines, starts, ends) = (lines.clone(), starts.clone(), ends.clone());
        Arc::new(move |e| match e {
            RunEvent::Started(n) => {
                assert_eq!(n, "answers");
                *starts.lock().unwrap() += 1;
            }
            RunEvent::Line(_, l) => lines.lock().unwrap().push(l),
            RunEvent::Waiting(..) => {}
            RunEvent::Finished(x) => {
                assert_eq!(x.name, "answers");
                *ends.lock().unwrap() += 1;
            }
        })
    };
    let o = b.run_with(&shell("echo hello-from-the-tool"), |p| {
        p.on_event = Some(sink)
    });
    let log = log_of(&o);
    assert_eq!(log.matches("hello-from-the-tool").count(), 6, "{log}");
    for n in 1..=3 {
        assert!(
            log.contains(&format!("trial {n} of 3, the change")),
            "{log}"
        );
        assert!(log.contains(&format!("trial {n} of 3, the base")), "{log}");
    }
    assert_eq!(o.execution.log_path.file_name().unwrap(), "answers.log");
    // To the outside it is one check.
    assert_eq!((*starts.lock().unwrap(), *ends.lock().unwrap()), (1, 1));
    let seen = lines.lock().unwrap().join("\n");
    assert_eq!(seen.matches("hello-from-the-tool").count(), 6);
}

#[test]
fn proxy_run_ids_are_recorded() {
    let b = Bench::new();
    let o = b.run(&plain());
    let want: Vec<String> = (1..=6).map(|n| format!("run{n}")).collect();
    assert_eq!(o.result.proxy_runs, want);
    let asked = b.proxy.asked.lock().unwrap();
    let head = git(b.fx.dir.path(), &["rev-parse", "HEAD"]);
    assert_eq!(asked[0].0, head);
    assert_eq!(asked[1].0, b.base);
}

#[test]
fn no_window_or_leftover_worktree() {
    // `run` checks that nothing is left. Here: where the base's checkout was.
    let b = Bench::new();
    let here = if cfg!(windows) { "cd" } else { "pwd" };
    let o = b.run(&shell(&format!("{here} ")));
    let log = log_of(&o);
    let trees = slashed(&b.trees().canonicalize().unwrap());
    let trees = trees.trim_start_matches("//?/");
    let dirs: Vec<String> = log
        .lines()
        .map(|l| l.trim().replace('\\', "/"))
        .filter(|l| l.contains("/base-"))
        .collect();
    assert_eq!(dirs.len(), 3, "{log}");
    for dir in dirs {
        assert!(!dir.split('/').any(|part| part == ".git"), "{dir}");
        let name = Path::new(trees).file_name().unwrap().to_string_lossy();
        assert!(dir.contains(&format!("/{name}/")), "{dir}");
    }
}

/// A checkout can hold links to folders outside of it. Removing it must not empty those.
#[test]
fn links_in_the_checkout_are_not_followed() {
    let b = Bench::new();
    b.fx.write(".gitignore", "node_modules\n");
    let modules = b.fx.dir.path().join("node_modules");
    std::fs::create_dir(&modules).unwrap();
    std::fs::write(modules.join("keep.txt"), "x").unwrap();
    let outside = b.files.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("keep.txt"), "x").unwrap();
    // The setup makes a link of its own. With a setup, `node_modules` is not linked in: `npm ci`
    // would empty the real one.
    let target = outside.to_string_lossy().into_owned();
    let link: Vec<String> = if cfg!(windows) {
        ["cmd", "/C", "mklink", "/J", "linked", &target]
            .map(String::from)
            .to_vec()
    } else {
        ["ln", "-s", &target, "linked"].map(String::from).to_vec()
    };
    let made: Vec<String> = if cfg!(windows) {
        ["cmd", "/C", "mkdir", "node_modules"]
            .map(String::from)
            .to_vec()
    } else {
        ["mkdir", "node_modules"].map(String::from).to_vec()
    };
    let setup = [link, made];
    let def = plain();
    let o = b.run_with(&def, |p| p.setup = &setup);
    assert_eq!(o.result.verdict, EvalVerdict::Passed, "{:?}", o.result);
    assert!(outside.join("keep.txt").is_file());
    assert!(modules.join("keep.txt").is_file());
    // Without a setup it is linked in, and survives as well.
    let kept = if cfg!(windows) {
        "type node_modules\\keep.txt "
    } else {
        "cat node_modules/keep.txt "
    };
    let o = b.run(&shell(kept));
    assert_eq!(o.result.verdict, EvalVerdict::Passed, "{:?}", o.result);
    assert!(modules.join("keep.txt").is_file());
}

fn every_file(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.path().is_dir() {
            every_file(&e.path(), out);
        } else {
            out.push(e.path());
        }
    }
}

#[test]
fn keys_never_reach_logs_results_or_events() {
    let b = Bench::new();
    b.llm.require_key(KEY);
    // The tool prints its key, and one that it could have read from an `.env` file.
    let other = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz";
    let mut def = shell(&format!("echo {} {other}", var("ANTHROPIC_API_KEY")));
    def.env.insert("ANTHROPIC_API_KEY".into(), KEY.into());
    let lines = Arc::new(Mutex::new(String::new()));
    let sink: EventSink = {
        let lines = lines.clone();
        Arc::new(move |e| lines.lock().unwrap().push_str(&format!("{e:?}\n")))
    };
    let o = b.run_with(&def, |p| p.on_event = Some(sink));
    assert_eq!(o.result.verdict, EvalVerdict::Passed, "{:?}", o.result);
    assert_eq!(b.llm.calls()[0].header("x-api-key"), Some(KEY));

    let mut files = Vec::new();
    every_file(b.files.path(), &mut files);
    assert!(files.len() >= 2, "{files:?}");
    let mut texts: Vec<(String, String)> = files
        .iter()
        .map(|f| {
            let bytes = std::fs::read(f).unwrap();
            (
                f.display().to_string(),
                String::from_utf8_lossy(&bytes).into_owned(),
            )
        })
        .collect();
    texts.push(("events".into(), lines.lock().unwrap().clone()));
    texts.push(("result".into(), serde_json::to_string(&o.result).unwrap()));
    for (name, text) in &texts {
        assert!(!text.contains(KEY), "{name}:\n{text}");
        assert!(!text.contains(other), "{name}:\n{text}");
    }
    assert!(log_of(&o).contains("[hidden]"), "{}", log_of(&o));
}

#[test]
fn keys_in_case_names_and_errors_are_hidden() {
    let b = Bench::new();
    let file = b.files.path().join("cases.json");
    let cases: Vec<String> = (0..6)
        .map(|i| format!(r#"{{"id":"{KEY} {i}","score":2}}"#))
        .collect();
    std::fs::write(&file, format!("[{}]", cases.join(","))).unwrap();
    let mut def = copies(&file);
    def.env.insert("OPENAI_API_KEY".into(), KEY.into());
    let o = b.run(&def);
    assert_partial(&o);
    assert!(!o.result.why.contains(KEY), "{}", o.result.why);
    assert!(!log_of(&o).contains(KEY));

    let mut def = plain();
    def.env.insert("OPENAI_API_KEY".into(), KEY.into());
    let o = b.run_with(&def, |p| p.upstream = &Refuses);
    assert_partial(&o);
    assert!(o.result.why.contains("model proxy is off"));
    assert!(!o.result.why.contains(KEY), "{}", o.result.why);
}

#[test]
fn direct_uses_the_address_the_check_names() {
    let b = Bench::new();
    let mut def = plain();
    def.env.insert("ANTHROPIC_BASE_URL".into(), b.llm.url());
    let o = b.run_with(&def, |p| p.upstream = &Direct);
    assert_eq!(o.result.verdict, EvalVerdict::Passed, "{:?}", o.result);
    assert_eq!(b.llm.calls().len(), 120);
    assert_eq!(o.result.tokens, 12_000, "the calls were not metered");
    assert!(o.result.proxy_runs.is_empty());
}

/// promptfoo asks these before `OPENAI_BASE_URL`, and would go around the meter.
#[test]
fn every_openai_address_leads_to_the_meter() {
    let b = Bench::new();
    let line = format!(
        "echo A={} B={} C={}. N={}",
        var("OPENAI_BASE_URL"),
        var("OPENAI_API_BASE_URL"),
        var("OPENAI_API_HOST"),
        var("NO_PROXY")
    );
    let mut def = shell(&line);
    let env = [
        ("OPENAI_API_HOST", "api.example.com"),
        ("OPENAI_API_BASE_URL", "https://api.example.com/v1"),
        ("NO_PROXY", "intra.example.com"),
    ];
    for (k, v) in env {
        def.env.insert(k.into(), v.into());
    }
    let log = log_of(&b.run(&def));
    let line = log.lines().find(|l| l.starts_with("A=http")).unwrap();
    assert_eq!(line.matches("=http://127.0.0.1:").count(), 2, "{line}");
    assert!(!line.contains("api.example.com"), "{line}");
    assert!(
        line.contains("N=intra.example.com,127.0.0.1,localhost"),
        "{line}"
    );
}

#[path = "review_e/evals.rs"]
mod review_e;
