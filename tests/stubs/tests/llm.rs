//! The stub model provider and eval tool must behave like the real services, or later tests
//! prove nothing.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::mpsc;
use std::time::Duration;

use preci_stubs::{StubLlm, eval_tool_path};
use serde_json::{Value, json};

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .proxy(None)
        .build()
        .into()
}

fn post(url: &str, headers: &[(&str, &str)], body: &Value) -> (u16, String) {
    let mut req = agent().post(url);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let mut res = req.send_json(body).unwrap();
    let text = res.body_mut().read_to_string().unwrap();
    (res.status().as_u16(), text)
}

fn post_json(url: &str, body: &Value) -> Value {
    let (status, text) = post(url, &[], body);
    assert_eq!(status, 200, "{text}");
    serde_json::from_str(&text).unwrap()
}

/// The `data:` payloads of an event stream, without OpenAI's `[DONE]`.
fn events(stream: &str) -> Vec<Value> {
    stream
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter(|d| *d != "[DONE]")
        .map(|d| serde_json::from_str(d).unwrap())
        .collect()
}

fn message(text: &str) -> Value {
    json!({"model": "m", "max_tokens": 50, "messages": [{"role": "user", "content": text}]})
}

#[test]
fn both_api_shapes_answer() {
    let stub = StubLlm::start();
    let url = stub.url();

    let a = post_json(&format!("{url}/v1/messages"), &message("hello"));
    assert_eq!(a["type"], "message");
    assert_eq!(a["content"][0]["text"], "right");
    assert_eq!(a["usage"]["input_tokens"], 80);
    assert_eq!(a["usage"]["output_tokens"], 20);
    assert_eq!(a["usage"]["cache_read_input_tokens"], 0);

    let o = post_json(&format!("{url}/v1/chat/completions"), &message("hello"));
    assert_eq!(o["object"], "chat.completion");
    assert_eq!(o["choices"][0]["message"]["content"], "right");
    assert_eq!(o["usage"]["prompt_tokens"], 80);
    assert_eq!(o["usage"]["completion_tokens"], 20);

    let r = post_json(
        &format!("{url}/v1/responses"),
        &json!({"model": "m", "input": "hello"}),
    );
    assert_eq!(r["object"], "response");
    assert_eq!(r["output"][0]["content"][0]["text"], "right");
    assert_eq!(r["usage"]["input_tokens"], 80);
    assert_eq!(r["usage"]["output_tokens"], 20);

    let e = post_json(
        &format!("{url}/v1/embeddings"),
        &json!({"model": "m", "input": "hello"}),
    );
    assert_eq!(e["usage"]["prompt_tokens"], 80);

    let c = post_json(
        &format!("{url}/v1/messages/count_tokens"),
        &message("hello"),
    );
    assert_eq!(c["input_tokens"], 80);

    let mut models = agent().get(format!("{url}/v1/models")).call().unwrap();
    assert_eq!(models.status(), 200);
    assert!(models.body_mut().read_to_string().unwrap().contains("data"));

    // Three generations and one embedding; counting and listing are free.
    assert_eq!(stub.total_tokens(), 3 * 100 + 80);
}

#[test]
fn stream_has_cumulative_usage() {
    let stub = StubLlm::start();
    stub.usage(11, 40);
    let url = stub.url();
    let mut body = message("hello");
    body["stream"] = json!(true);

    let (status, text) = post(&format!("{url}/v1/messages"), &[], &body);
    assert_eq!(status, 200);
    let got = events(&text);
    assert_eq!(got[0]["type"], "message_start");
    assert_eq!(got[0]["message"]["usage"]["input_tokens"], 11);
    let deltas: Vec<u64> = got
        .iter()
        .filter(|e| e["type"] == "message_delta")
        .map(|e| e["usage"]["output_tokens"].as_u64().unwrap())
        .collect();
    // Running totals: whoever adds them up gets 60 instead of 40.
    assert_eq!(deltas, [20, 40]);
    assert_eq!(got.last().unwrap()["type"], "message_stop");
    assert!(text.contains("event: message_delta\n"));

    // Chat completions report usage only when asked, in a last chunk without choices.
    let (_, plain) = post(&format!("{url}/v1/chat/completions"), &[], &body);
    assert!(events(&plain).iter().all(|e| e.get("usage").is_none()));
    assert!(plain.ends_with("data: [DONE]\n\n"));
    body["stream_options"] = json!({"include_usage": true});
    let (_, asked) = post(&format!("{url}/v1/chat/completions"), &[], &body);
    let chunks = events(&asked);
    let (last, earlier) = chunks.split_last().unwrap();
    assert!(earlier.iter().all(|e| e["usage"].is_null()));
    assert_eq!(last["choices"], json!([]));
    assert_eq!(last["usage"]["completion_tokens"], 40);

    let (_, responses) = post(
        &format!("{url}/v1/responses"),
        &[],
        &json!({"model": "m", "input": "hello", "stream": true}),
    );
    let done = events(&responses).pop().unwrap();
    assert_eq!(done["type"], "response.completed");
    assert_eq!(done["response"]["usage"]["output_tokens"], 40);
}

#[test]
fn wrong_key_is_401() {
    let stub = StubLlm::start();
    stub.require_key("right-key");
    let messages = format!("{}/v1/messages", stub.url());
    let chat = format!("{}/v1/chat/completions", stub.url());

    let (status, text) = post(&messages, &[("x-api-key", "other")], &message("hi"));
    assert_eq!(status, 401);
    let error: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(error["error"]["type"], "authentication_error");
    assert_eq!(post(&chat, &[], &message("hi")).0, 401);
    assert_eq!(stub.total_tokens(), 0);

    assert_eq!(
        post(&messages, &[("x-api-key", "right-key")], &message("hi")).0,
        200
    );
    let bearer = [("authorization", "Bearer right-key")];
    assert_eq!(post(&chat, &bearer, &message("hi")).0, 200);
}

#[test]
fn calls_are_recorded() {
    let stub = StubLlm::start();
    stub.answer(|prompt| prompt.to_uppercase());
    let url = stub.url();

    let body = json!({"model": "m1", "system": "be brief", "messages": [
        {"role": "user", "content": [{"type": "text", "text": "hi"}]},
    ]});
    let (_, text) = post(
        &format!("{url}/v1/messages"),
        &[("anthropic-version", "2023-06-01")],
        &body,
    );
    let answer: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(answer["content"][0]["text"], "BE BRIEF\nHI");

    stub.fail_next(529);
    assert_eq!(post(&format!("{url}/v1/messages"), &[], &body).0, 529);
    assert_eq!(post(&format!("{url}/v1/messages"), &[], &body).0, 200);

    let calls = stub.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].method, "POST");
    assert_eq!(calls[0].path, "/v1/messages");
    assert_eq!(calls[0].prompt, "be brief\nhi");
    assert_eq!(calls[0].body, body);
    assert_eq!(calls[0].header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(
        calls.iter().map(|c| c.status).collect::<Vec<_>>(),
        [200, 529, 200]
    );
    assert_eq!(stub.total_tokens(), 200);
}

#[test]
fn hold_delays_the_answer() {
    let stub = StubLlm::start();
    let url = format!("{}/v1/messages", stub.url());
    let held = stub.hold();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(post(&url, &[], &message("hi")).0));
    assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    assert_eq!(stub.calls().len(), 1, "the call is visible while held");
    drop(held);
    assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), 200);
}

#[test]
fn unknown_path_is_501_and_recorded() {
    let stub = StubLlm::start();
    let url = format!("{}/v1/batches", stub.url());
    assert_eq!(post(&url, &[], &json!({})).0, 501);
    let calls = stub.calls();
    assert_eq!(
        (calls[0].path.as_str(), calls[0].status),
        ("/v1/batches", 501)
    );
    assert_eq!(stub.total_tokens(), 0);
}

struct Eval {
    dir: tempfile::TempDir,
    prompt: PathBuf,
    out: PathBuf,
}

impl Eval {
    fn new(prompt: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("prompt.txt");
        std::fs::write(&file, prompt).unwrap();
        let out = dir.path().join("out").join("r.json");
        Eval {
            prompt: file,
            out,
            dir,
        }
    }

    /// Run `stub-eval` over 20 cases as `preci` would for `tool: cases`.
    fn run(&self, base_url: &str, extra: &[&str]) -> Output {
        Command::new(eval_tool_path())
            .args(["--cases", "20", "--prompt"])
            .arg(&self.prompt)
            .args(extra)
            .current_dir(self.dir.path())
            .env("ANTHROPIC_BASE_URL", base_url)
            .env("PRECI_EVAL_OUT", &self.out)
            .env_remove("ANTHROPIC_API_KEY")
            .output()
            .unwrap()
    }
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn ok(out: &Output) {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn total(cases: &Value) -> u64 {
    let scores = cases.as_array().unwrap().iter();
    scores.map(|c| c["score"].as_u64().unwrap()).sum()
}

#[test]
fn stub_eval_scores_20_and_12() {
    let stub = StubLlm::start();
    let good = Eval::new("Think step by step.");
    ok(&good.run(&stub.url(), &[]));
    let bad = Eval::new("Answer.");
    ok(&bad.run(&stub.url(), &[]));

    let (good, bad) = (read(&good.out), read(&bad.out));
    assert_eq!((total(&good), total(&bad)), (20, 12));
    // The same id and input on both sides, so the cases can be paired.
    for (g, b) in good.as_array().unwrap().iter().zip(bad.as_array().unwrap()) {
        assert_eq!((&g["id"], &g["input"]), (&b["id"], &b["input"]));
    }
    let calls = stub.calls();
    assert_eq!(calls.len(), 40);
    assert_eq!(calls[0].prompt, "Think step by step.\ncase 0");
    assert_eq!(calls[0].body["max_tokens"], 50);
}

#[test]
fn stub_eval_writes_promptfoo_results() {
    let stub = StubLlm::start();
    let eval = Eval::new("Answer.");
    let output = eval.dir.path().join("pf.json");
    let output_arg = output.to_str().unwrap();
    ok(&eval.run(
        &stub.url(),
        &[
            "--format",
            "promptfoo",
            "--output",
            output_arg,
            "--no-cache",
        ],
    ));

    assert!(!eval.out.exists(), "--output wins over PRECI_EVAL_OUT");
    let file = read(&output);
    let rows = file["results"]["results"].as_array().unwrap();
    assert_eq!(rows.len(), 20);
    assert_eq!(rows[0]["success"], false);
    assert_eq!(rows[0]["score"], 0);
    assert_eq!(rows[2]["score"], 1);
    assert_eq!(rows[2]["testIdx"], 2);
    assert_eq!(rows[2]["vars"]["case"], 2);
    assert_eq!(rows[2]["tokenUsage"]["total"], 100);
}

#[test]
fn stub_eval_can_ignore_the_base_url() {
    let (proxy, provider) = (StubLlm::start(), StubLlm::start());
    let eval = Eval::new("Answer.");
    ok(&eval.run(&proxy.url(), &["--ignore-base-url", &provider.url()]));
    assert_eq!((proxy.calls().len(), provider.calls().len()), (0, 20));
}

#[test]
fn stub_eval_stops_on_403() {
    let stub = StubLlm::start();
    stub.fail_next(403);
    let eval = Eval::new("Answer.");
    let out = eval.run(&stub.url(), &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("403"));
    assert!(!eval.out.exists());
    assert_eq!(stub.calls().len(), 1);
}

#[test]
fn crash_leaves_no_file() {
    let stub = StubLlm::start();
    let eval = Eval::new("Answer.");
    let out = eval.run(&stub.url(), &["--crash-after", "3"]);
    assert!(!out.status.success());
    assert!(!eval.out.exists());
    assert_eq!(stub.calls().len(), 3);
}
