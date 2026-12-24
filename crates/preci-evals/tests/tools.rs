//! The adapters: which flags are added to each tool, and how its result file is read.
//! Every fixture says in `_source` where its shape comes from; that key is itself unknown to
//! the readers, so each fixture also proves that unknown fields are ignored.

use std::path::{Path, PathBuf};

use preci_core::config::{Budget, EvalSpec, EvalTool, OnInconclusive};
use preci_evals::{EvalError, Trial, compare, prepare, read_trial};

fn spec(tool: EvalTool) -> EvalSpec {
    EvalSpec {
        tool,
        output: None::<PathBuf>,
        trials: 1,
        confidence: 95,
        max_drop: 5,
        min_score: None,
        on_inconclusive: OnInconclusive::Warn,
        budget: Budget {
            tokens: Some(1000),
            micro_usd: None,
        },
        prices: Default::default(),
    }
}

fn argv(line: &str) -> Vec<String> {
    line.split_whitespace().map(String::from).collect()
}

fn fixture(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(name);
    std::fs::read_to_string(p).unwrap()
}

/// Where each tool leaves its result when `prepare` told it to.
fn file_for(tool: EvalTool) -> &'static str {
    match tool {
        EvalTool::Deepeval => "test_run_20261222_100000.json",
        EvalTool::Inspect => "2026-12-22T10-00-00+00-00_arithmetic_abc.json",
        _ => "r.json",
    }
}

fn read(tool: EvalTool, text: &str, exit: Option<i32>) -> Result<Trial, EvalError> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(file_for(tool)), text).unwrap();
    read_trial(&spec(tool), dir.path(), exit)
}

fn scores(t: &Trial) -> Vec<(&str, f64)> {
    t.cases.iter().map(|c| (c.id.as_str(), c.score)).collect()
}

const ALL: [(EvalTool, &str, i32); 5] = [
    (EvalTool::Promptfoo, "promptfoo.json", 100),
    (EvalTool::Deepeval, "deepeval.json", 1),
    (EvalTool::Inspect, "inspect.json", 0),
    (EvalTool::ClaudePlugin, "claude_plugin.json", 1),
    (EvalTool::Cases, "cases.json", 0),
];

// ---- reading -------------------------------------------------------------------------------

#[test]
fn promptfoo_output_is_read() {
    let t = read(EvalTool::Promptfoo, &fixture("promptfoo.json"), Some(0)).unwrap();
    assert_eq!(t.incomplete, None);
    assert_eq!(
        scores(&t),
        [
            (
                "adds small numbers [prompt 1, anthropic:messages:stub]",
                1.0
            ),
            (r#"{"a":1,"q":"2+2"} [prompt 1, small model]"#, 0.25),
            (r#"{"a":1,"q":"2+2"} [prompt 2, small model]"#, 0.75),
        ]
    );
    // The order of the variables is no change of the input.
    assert_eq!(t.cases[1].input_hash, t.cases[2].input_hash);
    assert_ne!(t.cases[0].input_hash, t.cases[1].input_hash);
    assert_eq!(t.reported_tokens, Some(350)); // answers and graders
}

#[test]
fn promptfoo_prompt_text_is_not_part_of_the_case() {
    // Editing the prompt is what an eval measures: the cases must still pair up.
    let base = fixture("promptfoo.json");
    let head = base
        .replace("Answer:", "Reply briefly:")
        .replace("Think.", "Hurry.");
    let (b, h) = (
        read(EvalTool::Promptfoo, &base, Some(0)).unwrap(),
        read(EvalTool::Promptfoo, &head, Some(0)).unwrap(),
    );
    let c = compare(&spec(EvalTool::Promptfoo), Some(&[b]), &[h]);
    assert_eq!((c.pairs, c.removed, c.changed), (3, 0, 0));
}

#[test]
fn promptfoo_earlier_answers_are_not_input() {
    let a = fixture("promptfoo.json");
    let b = a.replace(
        r#""_conversation": []"#,
        r#""_conversation": [{"output": "2"}]"#,
    );
    assert_ne!(a, b);
    let hash = |t: &str| {
        read(EvalTool::Promptfoo, t, Some(0)).unwrap().cases[0]
            .input_hash
            .clone()
    };
    assert_eq!(hash(&a), hash(&b));
}

#[test]
fn deepeval_output_is_read() {
    let t = read(EvalTool::Deepeval, &fixture("deepeval.json"), Some(1)).unwrap();
    assert_eq!(t.incomplete, None);
    // A name that is only a position would shift when a case is deleted, so the input names it.
    assert_eq!(
        scores(&t),
        [
            ("test_refund", 0.7),
            ("What are your opening hours?", 1.0),
            ("test_chat", 0.75)
        ]
    );
    assert_eq!(t.reported_tokens, Some(200));
}

#[test]
fn deepeval_files_of_one_trial_are_joined() {
    let dir = tempfile::tempdir().unwrap();
    for (name, case) in [("test_run_1.json", "a"), ("test_run_2.json", "b")] {
        let text = format!(r#"{{"testCases":[{{"name":"{case}","input":"x","success":true}}]}}"#);
        std::fs::write(dir.path().join(name), text).unwrap();
    }
    let t = read_trial(&spec(EvalTool::Deepeval), dir.path(), Some(0)).unwrap();
    assert_eq!(scores(&t), [("a", 1.0), ("b", 1.0)]);
}

#[test]
fn deepeval_metric_that_counts_down_is_an_error() {
    // Older versions scored bias as "less is better"; averaging it would turn a drop into a gain.
    let text = r#"{"testCases":[{"name":"a","input":"x","success":true,
        "metricsData":[{"name":"Bias","threshold":0.5,"success":true,"score":0.1}]}]}"#;
    let e = read(EvalTool::Deepeval, text, Some(0))
        .unwrap_err()
        .to_string();
    assert!(e.contains("Bias") && e.contains("deepeval"), "{e}");
}

#[test]
fn inspect_log_is_read() {
    let t = read(EvalTool::Inspect, &fixture("inspect.json"), Some(0)).unwrap();
    assert_eq!(t.incomplete, None);
    assert_eq!(
        scores(&t),
        [
            ("arithmetic/1", 1.0),
            ("arithmetic/2", 0.25),
            ("arithmetic/partly", 0.5),
            ("arithmetic/silent", 0.0),
            ("arithmetic/flag", 1.0)
        ]
    );
    assert_eq!(t.reported_tokens, Some(300));

    // Message ids are random in every run.
    let again = fixture("inspect.json").replace("msg-random-1", "msg-random-2");
    let again = read(EvalTool::Inspect, &again, Some(0)).unwrap();
    assert_eq!(t.cases[2].input_hash, again.cases[2].input_hash);
    // An edited expected answer is another case.
    let edited = fixture("inspect.json").replace(r#""target": "4""#, r#""target": "5""#);
    let edited = read(EvalTool::Inspect, &edited, Some(0)).unwrap();
    assert_ne!(t.cases[1].input_hash, edited.cases[1].input_hash);
}

#[test]
fn claude_plugin_result_is_read() {
    let text = fixture("claude_plugin.json");
    let t = read(EvalTool::ClaudePlugin, &text, Some(1)).unwrap();
    assert_eq!(t.incomplete, None);
    assert_eq!(
        scores(&t),
        [("writes-a-changelog", 1.0), ("asks-before-deleting", 0.5)]
    );
    // It reports dollars, not tokens; money spent means at least one token was used.
    assert_eq!(t.reported_tokens, Some(1));
}

#[test]
fn cases_file_is_read() {
    let t = read(EvalTool::Cases, &fixture("cases.json"), Some(0)).unwrap();
    assert_eq!(scores(&t), [("greets", 1.0), ("no-input", 0.5), ("7", 0.0)]);
    assert_eq!(t.reported_tokens, None);
    let same = r#"[{"id":7,"input":{"a":2,"b":1},"score":1}]"#;
    let same = read(EvalTool::Cases, same, Some(0)).unwrap();
    assert_eq!(t.cases[2].input_hash, same.cases[0].input_hash);
}

// ---- trials that did not finish ------------------------------------------------------------

#[test]
fn promptfoo_exit_100_is_a_finished_trial() {
    let text = fixture("promptfoo.json");
    let t = read(EvalTool::Promptfoo, &text, Some(100)).unwrap();
    assert_eq!((t.incomplete, t.cases.len()), (None, 3));
    let t = read(EvalTool::Promptfoo, &text, Some(1)).unwrap();
    assert!(t.incomplete.unwrap().contains("exit code 1"));
}

#[test]
fn a_tool_that_was_stopped_is_incomplete() {
    for (tool, name, _) in ALL {
        let t = read(tool, &fixture(name), None).unwrap();
        assert!(t.incomplete.is_some(), "{name}");
    }
}

#[test]
fn promptfoo_provider_error_is_incomplete() {
    // failureReason 2: the call failed, so its score of 0 says nothing about the prompt.
    let text = fixture("promptfoo.json").replace(r#""failureReason": 1"#, r#""failureReason": 2"#);
    let t = read(EvalTool::Promptfoo, &text, Some(100)).unwrap();
    assert!(t.incomplete.unwrap().contains("Expected output"));
}

#[test]
fn deepeval_metric_error_is_incomplete() {
    let text = r#"{"testCases":[{"name":"a","input":"x","success":false,
        "metricsData":[{"name":"Answer Relevancy","success":false,"error":"403 budget is spent"}]}]}"#;
    let t = read(EvalTool::Deepeval, text, Some(1)).unwrap();
    assert!(t.incomplete.unwrap().contains("403 budget is spent"));
}

#[test]
fn exit_1_with_nothing_failed_is_incomplete() {
    // Something else went wrong, such as a case file that did not load.
    let text = r#"{"testCases":[{"name":"a","input":"x","success":true}]}"#;
    assert!(
        read(EvalTool::Deepeval, text, Some(1))
            .unwrap()
            .incomplete
            .is_some()
    );
    assert!(
        read(EvalTool::Deepeval, text, Some(0))
            .unwrap()
            .incomplete
            .is_none()
    );
    let text = fixture("claude_plugin.json").replace(r#""casesPassed": 1"#, r#""casesPassed": 2"#);
    assert!(
        read(EvalTool::ClaudePlugin, &text, Some(1))
            .unwrap()
            .incomplete
            .is_some()
    );
}

#[test]
fn inspect_status_error_is_incomplete() {
    for status in ["error", "cancelled", "started"] {
        let text = fixture("inspect.json").replace(
            r#""status": "success""#,
            &format!(r#""status": "{status}""#),
        );
        let t = read(EvalTool::Inspect, &text, Some(0)).unwrap();
        assert!(t.incomplete.unwrap().contains(status));
    }
}

#[test]
fn inspect_error_before_any_sample_is_incomplete() {
    let text = r#"{"status":"error","eval":{"task":"t"},"error":{"message":"no such model"}}"#;
    let t = read(EvalTool::Inspect, text, Some(1)).unwrap();
    assert!(t.incomplete.is_some() && t.cases.is_empty());
}

#[test]
fn inspect_unscored_sample_is_incomplete() {
    for value in ["NaN", "null", "Infinity", "-Infinity"] {
        let text =
            fixture("inspect.json").replace(r#""value": 0.5"#, &format!(r#""value": {value}"#));
        let t = read(EvalTool::Inspect, &text, Some(0)).unwrap();
        assert!(t.incomplete.unwrap().contains("arithmetic/2"), "{value}");
        assert!(t.cases.iter().all(|c| c.score.is_finite()));
    }
    // The word inside a text is only text.
    let text = fixture("inspect.json").replace("4+4", r#"is \"NaN\" a number? NaN"#);
    let t = read(EvalTool::Inspect, &text, Some(0)).unwrap();
    assert_eq!((t.incomplete, t.cases.len()), (None, 5));
}

#[test]
fn claude_exit_2_is_incomplete() {
    let text = fixture("claude_plugin.json");
    let t = read(EvalTool::ClaudePlugin, &text, Some(2)).unwrap();
    assert!(t.incomplete.is_some());
    let text = text.replace(
        r#""partial": false"#,
        r#""partial": true, "partialReason": "cost_ceiling""#,
    );
    for exit in [0, 1, 2] {
        let t = read(EvalTool::ClaudePlugin, &text, Some(exit)).unwrap();
        assert!(
            t.incomplete.unwrap().contains("cost_ceiling"),
            "exit {exit}"
        );
    }
}

#[test]
fn claude_run_error_is_incomplete() {
    let text = fixture("claude_plugin.json").replacen(
        r#""error": null"#,
        r#""error": "API error 403""#,
        1,
    );
    let t = read(EvalTool::ClaudePlugin, &text, Some(1)).unwrap();
    assert!(t.incomplete.unwrap().contains("API error 403"));
    let text = fixture("claude_plugin.json").replacen(
        r#""error": null"#,
        r#""error": null, "skippedPaidGraders": true"#,
        1,
    );
    let t = read(EvalTool::ClaudePlugin, &text, Some(1)).unwrap();
    assert!(t.incomplete.is_some());
}

#[test]
fn crash_without_a_file_names_the_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let t = read_trial(&spec(EvalTool::Cases), dir.path(), Some(1)).unwrap();
    assert!(t.cases.is_empty());
    assert!(t.incomplete.unwrap().contains("exit code 1"));
}

// ---- files that cannot be trusted ----------------------------------------------------------

#[test]
fn garbled_file_is_an_error_not_an_empty_trial() {
    for (tool, name, exit) in ALL {
        let text = fixture(name);
        for bad in ["", "not json", "{}", "[1]", &text[..text.len() / 2]] {
            let got = read(tool, bad, Some(exit));
            assert!(got.is_err(), "{name}: {bad:.20} gave {got:?}");
        }
    }
}

/// Review 2026-12-24: a promptfoo assertion may give any number, such as a grade from 1 to 10. Cut to
/// 1, a fall from 9 to 2 in every case is no fall at all. The other tools refuse such a score.
#[test]
fn a_drop_on_a_1_to_10_scale_is_not_a_pass_for_promptfoo() {
    let with = |score: u32| {
        let rows: Vec<_> = (0..40)
            .map(|n| {
                serde_json::json!({
                    "description": format!("case {n}"), "promptIdx": 0, "vars": {"q": n},
                    "provider": {"id": "stub"}, "failureReason": 0, "success": true, "score": score,
                })
            })
            .collect();
        let text = serde_json::json!({"results": {"results": rows}}).to_string();
        read(EvalTool::Promptfoo, &text, Some(0))
    };
    let (Ok(base), Ok(head)) = (with(9), with(2)) else {
        return; // Refused, as with the other tools.
    };
    let c = compare(&spec(EvalTool::Promptfoo), Some(&[base]), &[head]);
    assert_ne!(c.verdict, preci_core::report::EvalVerdict::Passed, "{c:?}");
}

#[test]
fn missing_file_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    for (tool, ..) in ALL {
        let e = read_trial(&spec(tool), dir.path(), Some(0)).unwrap_err();
        assert!(matches!(e, EvalError::NoResult { .. }), "{e}");
    }
}

#[test]
fn score_outside_0_to_1_is_an_error() {
    // A 1-10 scale cut to 1 would hide every drop.
    let e = read(EvalTool::Cases, r#"[{"id":"a","score":7}]"#, Some(0)).unwrap_err();
    assert!(e.to_string().contains("between 0 and 1"), "{e}");
    let text = fixture("inspect.json").replace(r#""value": 0.5"#, r#""value": 7"#);
    assert!(read(EvalTool::Inspect, &text, Some(0)).is_err());
    let text = fixture("inspect.json").replace(r#""value": 0.5"#, r#""value": "banana""#);
    assert!(read(EvalTool::Inspect, &text, Some(0)).is_err());
    let text = fixture("promptfoo.json").replace(r#""score": 0.25"#, r#""score": 3"#);
    let e = read(EvalTool::Promptfoo, &text, Some(0)).unwrap_err();
    assert!(e.to_string().contains("between 0 and 1"), "{e}");
}

#[test]
fn unknown_fields_are_ignored() {
    for (tool, name, exit) in ALL {
        let text = fixture(name);
        assert!(
            text.contains("_source"),
            "{name} says where its shape is from"
        );
        let t = read(tool, &text, Some(exit)).unwrap();
        assert!(!t.cases.is_empty() && t.incomplete.is_none(), "{name}");
    }
}

#[test]
fn byte_order_mark_is_accepted() {
    let t = read(
        EvalTool::Cases,
        "\u{feff}[{\"id\":\"a\",\"score\":1}]",
        Some(0),
    )
    .unwrap();
    assert_eq!(t.cases.len(), 1);
}

// ---- preparing the command -----------------------------------------------------------------

const OUT: &str = "/tmp/o";

fn prepared(tool: EvalTool, line: &str) -> String {
    prepare(&spec(tool), &argv(line), Path::new(OUT))
        .unwrap()
        .argv
        .join(" ")
}

#[test]
fn flags_are_added_to_a_direct_call() {
    use EvalTool::*;
    for (tool, line, added) in [
        (
            Promptfoo,
            "promptfoo eval",
            "--output /tmp/o/r.json --no-cache",
        ),
        (
            Promptfoo,
            "npx -y promptfoo@latest eval -c x.yaml",
            "--output /tmp/o/r.json --no-cache",
        ),
        (
            Promptfoo,
            "pnpm exec promptfoo eval",
            "--output /tmp/o/r.json --no-cache",
        ),
        (
            Promptfoo,
            r"node_modules\.bin\promptfoo.cmd eval",
            "--output /tmp/o/r.json --no-cache",
        ),
        (
            Promptfoo,
            "promptfoo eval --no-cache",
            "--output /tmp/o/r.json",
        ),
        (
            Inspect,
            "inspect eval a.py",
            "--log-dir /tmp/o --log-format json",
        ),
        (
            Inspect,
            "python -m inspect_ai eval a.py",
            "--log-dir /tmp/o --log-format json",
        ),
        (
            Inspect,
            "uvx --from inspect-ai inspect eval a.py",
            "--log-dir /tmp/o --log-format json",
        ),
        (
            Inspect,
            "inspect eval a.py --log-format=json",
            "--log-dir /tmp/o",
        ),
        (
            ClaudePlugin,
            "claude plugin eval . --tag a",
            "--json /tmp/o/r.json --runs 1 --ablation none",
        ),
        (
            ClaudePlugin,
            "claude plugin eval . --runs 1",
            "--json /tmp/o/r.json --ablation none",
        ),
    ] {
        assert_eq!(prepared(tool, line), format!("{line} {added}"));
    }
    assert_eq!(
        prepared(Promptfoo, "promptfoo eval -- x"),
        "promptfoo eval --output /tmp/o/r.json --no-cache -- x"
    );
}

#[test]
fn environment_tells_the_other_tools() {
    let p = prepare(
        &spec(EvalTool::Deepeval),
        &argv("deepeval test run t.py"),
        Path::new(OUT),
    )
    .unwrap();
    assert_eq!(p.argv, argv("deepeval test run t.py"));
    assert_eq!(p.env["DEEPEVAL_RESULTS_FOLDER"], OUT);
    assert_eq!(p.env["DEEPEVAL_LOCAL_STORE"], "json");
    // Environment variables pass through a wrapper, so none is an error here.
    let p = prepare(&spec(EvalTool::Cases), &argv("make eval"), Path::new(OUT)).unwrap();
    assert_eq!(p.argv, argv("make eval"));
    assert_eq!(p.env["PRECI_EVAL_OUT"], "/tmp/o/r.json");
}

#[test]
fn promptfoo_cache_is_off_behind_a_wrapper_too() {
    // A cached answer would make every trial the same and the interval too narrow.
    let mut s = spec(EvalTool::Promptfoo);
    s.output = Some("/repo/out.json".into());
    let p = prepare(&s, &argv("npm run eval"), Path::new(OUT)).unwrap();
    assert_eq!(p.argv, argv("npm run eval"));
    assert_eq!(p.env["PROMPTFOO_CACHE_ENABLED"], "false");
}

#[test]
fn user_flag_that_clashes_is_an_error() {
    use EvalTool::*;
    for (tool, line, flag) in [
        (Promptfoo, "promptfoo eval --output x.json", "--output"),
        (Promptfoo, "promptfoo eval --output=x.json", "--output"),
        (Promptfoo, "promptfoo eval -o x.json", "-o"),
        (Inspect, "inspect eval a.py --log-dir logs", "--log-dir"),
        (
            Inspect,
            "inspect eval a.py --log-format eval",
            "--log-format",
        ),
        (ClaudePlugin, "claude plugin eval . --json x.json", "--json"),
        (ClaudePlugin, "claude plugin eval . --runs 3", "--runs"),
        (
            ClaudePlugin,
            "claude plugin eval . --ablation with-without",
            "--ablation",
        ),
    ] {
        let e = prepare(&spec(tool), &argv(line), Path::new(OUT)).unwrap_err();
        assert!(
            matches!(&e, EvalError::FlagClash { flag: f, .. } if f == flag),
            "{line}: {e}"
        );
        assert!(e.to_string().contains(&format!("Remove `{flag}`")), "{e}");
    }
}

#[test]
fn wrapper_without_output_path_is_an_error() {
    use EvalTool::*;
    for (tool, line) in [
        (Promptfoo, "npm run eval"),
        (Inspect, "make eval"),
        (ClaudePlugin, "sh -c claude"),
        (Promptfoo, "promptfoo redteam run"),
        (Promptfoo, ""),
    ] {
        let e = prepare(&spec(tool), &argv(line), Path::new(OUT)).unwrap_err();
        assert!(matches!(e, EvalError::NeedsOutput { .. }), "{line}: {e}");
        assert!(e.to_string().contains("eval.output"), "{e}");
    }
}

#[test]
fn output_path_is_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("mine.json");
    std::fs::write(&file, fixture("promptfoo.json")).unwrap();
    let mut s = spec(EvalTool::Promptfoo);
    s.output = Some(file.clone());
    let elsewhere = tempfile::tempdir().unwrap();
    let t = read_trial(&s, elsewhere.path(), Some(0)).unwrap();
    assert_eq!(t.cases.len(), 3);
    // With the path declared, the user's own flag is no clash and nothing is written twice.
    let p = prepare(&s, &argv("promptfoo eval -o mine.json"), elsewhere.path()).unwrap();
    assert_eq!(p.argv, argv("promptfoo eval -o mine.json --no-cache"));
}

#[test]
fn argument_after_a_switch_is_not_its_value() {
    let line = "promptfoo eval --no-cache config.yaml";
    assert_eq!(
        prepared(EvalTool::Promptfoo, line),
        format!("{line} --output /tmp/o/r.json")
    );
}
