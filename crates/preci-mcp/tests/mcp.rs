//! Protocol-level tests for the MCP server, driven over in-memory stdio with a fake backend.

use std::io::Cursor;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use preci_mcp::{Backend, Cancel, MAX_OUTPUT_CHARS, Person, serve};
use serde_json::{Value, json};

struct Fake;

/// How long the fake's slow wait lasts when nothing ends it.
const SLOW_WAIT: Duration = Duration::from_secs(120);
/// How long a test gives the server to do what should happen during a slow wait. Generous for a
/// busy machine, and well short of [`SLOW_WAIT`], so a server that only gets there because the
/// wait ran out fails.
const PATIENCE: Duration = Duration::from_secs(60);

/// The slow waits that have begun, by run name (each test uses its own).
static SLOW_WAITS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Poll until `done`; panics with `what` after [`PATIENCE`].
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < PATIENCE, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Return once the server is inside the slow wait for `run`.
fn wait_for_slow_wait(run: &str) {
    wait_until("the slow wait never started", || {
        SLOW_WAITS.lock().unwrap().iter().any(|r| r == run)
    });
}

impl Backend for Fake {
    fn status(&self) -> Result<String, String> {
        Ok("status ok".into())
    }
    fn wait(
        &self,
        run: Option<&str>,
        _timeout_s: Option<u64>,
        cancel: &Cancel<'_>,
    ) -> Result<String, String> {
        if let Some(run) = run.filter(|r| r.starts_with("slow")) {
            // Stands in for a long wait: ends early only when the client cancels.
            SLOW_WAITS.lock().unwrap().push(run.to_string());
            let started = Instant::now();
            while started.elapsed() < SLOW_WAIT {
                if cancel.is_cancelled() {
                    return Ok("cancelled".into());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        Ok("waited".into())
    }
    fn digest(&self, run: Option<&str>) -> Result<String, String> {
        Ok(format!("digest of {}", run.unwrap_or("latest")))
    }
    fn search(
        &self,
        _query: &str,
        _run: Option<&str>,
        _check: Option<&str>,
        limit: usize,
    ) -> Result<String, String> {
        // Far more than the cap, and non-ASCII so a byte-based cut would be wrong.
        Ok(format!("limit={limit} {}", "é".repeat(20_000)))
    }
    fn log(&self, run: &str, check: &str, from: u64, to: u64) -> Result<String, String> {
        Ok(format!("{run}/{check}:{from}-{to}"))
    }
    fn rerun(
        &self,
        check: Option<&str>,
        _all: bool,
        _fresh: bool,
        tests: &[String],
    ) -> Result<String, String> {
        Ok(format!("rerun {check:?} {tests:?}"))
    }
    fn history(&self, test: &str) -> Result<String, String> {
        Err(format!("no history for {test}"))
    }
    fn waiting(&self, what: &str, _person: &dyn Person) -> Result<String, String> {
        Ok(format!("{what} waits"))
    }
    fn approve(
        &self,
        _what: &str,
        _text: &str,
        _again: bool,
        person: &dyn Person,
    ) -> Result<String, String> {
        let client = person.client().ok_or("nobody said hello")?;
        let answer = person.ask("Really?", "Approve?", Some("A note")).answer;
        let (name, version) = (client.name, client.version);
        Ok(format!(
            "{name} {version} {} {answer:?}",
            client.shows_forms
        ))
    }
}

/// Send each request as one line and return the responses, in order.
fn round_trip(requests: &[Value]) -> Vec<Value> {
    let mut input = String::new();
    for r in requests {
        input.push_str(&r.to_string());
        input.push('\n');
    }
    let mut out = Vec::new();
    serve(&Fake, Cursor::new(input), &mut out).expect("serve runs to end of input");
    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).expect("each output line is one JSON message"))
        .collect()
}

fn initialize() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},
        "clientInfo":{"name":"test","version":"0"}}})
}

fn initialized() -> Value {
    json!({"jsonrpc":"2.0","method":"notifications/initialized"})
}

fn call(id: u64, name: &str, args: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
           "params":{"name":name,"arguments":args}})
}

fn text_of(resp: &Value) -> String {
    resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text in {resp}"))
        .to_string()
}

#[test]
fn lists_its_tools() {
    let out = round_trip(&[
        initialize(),
        initialized(),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    ]);
    // The notification gets no response: initialize and tools/list only.
    assert_eq!(out.len(), 2, "{out:?}");
    assert_eq!(out[0]["id"], 1);
    assert_eq!(out[0]["result"]["protocolVersion"], "2025-06-18");
    assert!(out[0]["result"]["capabilities"]["tools"].is_object());
    let tools = out[1]["result"]["tools"].as_array().expect("tools array");
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "preci_approve",
            "preci_digest",
            "preci_history",
            "preci_log",
            "preci_rerun",
            "preci_search",
            "preci_status",
            "preci_wait",
            "preci_waiting"
        ]
    );
    for t in tools {
        assert_eq!(t["inputSchema"]["type"], "object", "{t}");
        assert!(t["description"].as_str().unwrap().len() > 20, "{t}");
    }
    let digest = tools.iter().find(|t| t["name"] == "preci_digest").unwrap();
    assert!(
        digest["description"]
            .as_str()
            .unwrap()
            .contains("call preci_digest first; use preci_search before preci_log")
    );
}

#[test]
fn search_bounded() {
    let out = round_trip(&[
        initialize(),
        call(2, "preci_search", json!({"query":"boom","limit":500})),
    ]);
    let text = text_of(&out[1]);
    assert!(
        text.chars().count() <= MAX_OUTPUT_CHARS && MAX_OUTPUT_CHARS == 4000,
        "got {} chars",
        text.chars().count()
    );
    assert!(
        text.starts_with("limit=20 "),
        "limit is clamped to 20: {text:.40}"
    );
    assert_eq!(out[1]["result"]["isError"], false);
}

#[test]
fn negotiates_the_protocol_version() {
    let mut old = initialize();
    old["params"]["protocolVersion"] = json!("2024-11-05");
    let mut future = initialize();
    future["params"]["protocolVersion"] = json!("2099-01-01");
    let out = round_trip(&[old, future]);
    assert_eq!(out[0]["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(out[1]["result"]["protocolVersion"], "2025-11-25");
}

#[test]
fn arguments_are_validated_and_errors_are_tool_errors() {
    let out = round_trip(&[
        initialize(),
        call(2, "preci_search", json!({})),
        call(3, "preci_log", json!({"run":"r_1","check":"t","from":1})),
        call(4, "preci_history", json!({"test":"auth > x"})),
        call(5, "preci_digest", json!({})),
        call(6, "preci_nope", json!({})),
        json!({"jsonrpc":"2.0","id":7,"method":"nope"}),
    ]);
    assert_eq!(out[1]["result"]["isError"], true);
    assert!(text_of(&out[1]).contains("query"), "{}", text_of(&out[1]));
    assert_eq!(out[2]["result"]["isError"], true);
    assert!(text_of(&out[2]).contains("to"));
    assert_eq!(out[3]["result"]["isError"], true);
    assert_eq!(text_of(&out[3]), "no history for auth > x");
    assert_eq!(text_of(&out[4]), "digest of latest");
    assert_eq!(out[5]["error"]["code"], -32602);
    assert_eq!(out[6]["error"]["code"], -32601);
}

#[test]
fn bad_json_gets_a_parse_error_and_the_server_keeps_going() {
    let mut input = String::from("{not json\n");
    input.push_str(&json!({"jsonrpc":"2.0","id":9,"method":"ping"}).to_string());
    input.push('\n');
    let mut out = Vec::new();
    serve(&Fake, Cursor::new(input), &mut out).unwrap();
    let lines: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines[0]["error"]["code"], -32700);
    assert_eq!(lines[1]["id"], 9);
    assert!(lines[1]["result"].is_object());
}

#[test]
fn non_utf8_input_gets_a_parse_error_and_the_server_keeps_going() {
    let mut input = vec![0xff, 0xfe, b'{', b'\n'];
    input.extend_from_slice(
        json!({"jsonrpc":"2.0","id":4,"method":"ping"})
            .to_string()
            .as_bytes(),
    );
    input.push(b'\n');
    let mut out = Vec::new();
    serve(&Fake, Cursor::new(input), &mut out).unwrap();
    let lines: Vec<Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines[0]["error"]["code"], -32700);
    assert_eq!(lines[1]["id"], 4);
}

#[test]
fn an_id_without_a_method_is_an_invalid_request() {
    let out = round_trip(&[
        json!({"jsonrpc":"2.0","id":5}),
        json!({"jsonrpc":"2.0","id":6,"result":{}}),
    ]);
    assert_eq!(out.len(), 1, "a stray response gets no answer: {out:?}");
    assert_eq!(out[0]["id"], 5);
    assert_eq!(out[0]["error"]["code"], -32600);
}

#[test]
fn schema_minimums_are_enforced() {
    let out = round_trip(&[
        call(
            1,
            "preci_log",
            json!({"run":"r","check":"c","from":0,"to":5}),
        ),
        call(2, "preci_wait", json!({"timeout_s":0})),
        call(3, "preci_search", json!({"query":"x","limit":0})),
    ]);
    for r in &out {
        assert_eq!(r["result"]["isError"], true, "{r}");
        assert!(text_of(r).contains("1 or more"), "{}", text_of(r));
    }
}

#[test]
fn truncation_note_names_the_real_cap() {
    let out = round_trip(&[call(1, "preci_search", json!({"query":"x"}))]);
    let t = text_of(&out[0]);
    assert!(
        t.contains(&format!("cut at {MAX_OUTPUT_CHARS} characters")),
        "{}",
        &t[t.len() - 120..]
    );
}

/// A reader fed from a channel, so a test can send input while the server is busy.
struct Feed(std::sync::mpsc::Receiver<Vec<u8>>, Vec<u8>);

impl std::io::Read for Feed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.1.is_empty() {
            match self.0.recv() {
                Ok(chunk) => self.1 = chunk,
                Err(_) => return Ok(0),
            }
        }
        let n = buf.len().min(self.1.len());
        buf[..n].copy_from_slice(&self.1[..n]);
        self.1.drain(..n);
        Ok(n)
    }
}

#[derive(Clone, Default)]
struct Shared(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Shared {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Shared {
    fn lines(&self) -> Vec<Value> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

#[test]
fn ping_is_answered_and_cancel_ends_a_wait_in_progress() {
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let out = Shared::default();
    let out2 = out.clone();
    let server = std::thread::spawn(move || {
        serve(&Fake, std::io::BufReader::new(Feed(rx, Vec::new())), out2).unwrap();
    });
    let send = |v: Value| tx.send(format!("{v}\n").into_bytes()).unwrap();
    send(initialize());
    send(call(2, "preci_wait", json!({"run":"slow-cancel"})));
    wait_for_slow_wait("slow-cancel");
    send(json!({"jsonrpc":"2.0","id":3,"method":"ping"}));

    // The ping comes back while the wait is still running.
    wait_until("ping was not answered during the wait", || {
        out.lines().iter().any(|l| l["id"] == 3)
    });
    assert!(
        !out.lines().iter().any(|l| l["id"] == 2),
        "the wait must still be running"
    );

    send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}));
    // Tool calls run one at a time, so this is answered only once the wait has ended. Input stays
    // open until then: end of input would end the wait too, and hide a cancel that does not.
    send(call(4, "preci_digest", json!({})));
    wait_until("cancel did not end the wait", || {
        out.lines().iter().any(|l| l["id"] == 4)
    });
    drop(tx);
    server.join().unwrap();
    assert!(
        !out.lines().iter().any(|l| l["id"] == 2),
        "a cancelled request gets no response: {:?}",
        out.lines()
    );
}

#[test]
fn eof_alone_ends_a_slow_wait_and_queued_requests_are_still_answered() {
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let out = Shared::default();
    let out2 = out.clone();
    let server = std::thread::spawn(move || {
        serve(&Fake, std::io::BufReader::new(Feed(rx, Vec::new())), out2).unwrap();
    });
    let send = |v: Value| tx.send(format!("{v}\n").into_bytes()).unwrap();
    send(initialize());
    send(call(2, "preci_wait", json!({"run":"slow-eof"})));
    send(call(3, "preci_digest", json!({})));
    wait_for_slow_wait("slow-eof");
    drop(tx); // end of input, no cancel
    wait_until("end of input did not stop the server", || {
        server.is_finished()
    });
    server.join().unwrap();
    // "cancelled", not "waited": the end of input ended the wait, it did not run out.
    let lines = out.lines();
    let ids: Vec<&Value> = lines.iter().map(|l| &l["id"]).collect();
    assert_eq!(ids, [&json!(1), &json!(2), &json!(3)]);
    assert_eq!(text_of(&lines[1]), "cancelled");
    assert_eq!(text_of(&lines[2]), "digest of latest");
}

/// A client that answers the server's questions in its own order.
#[test]
fn a_question_goes_to_the_client_and_its_answer_comes_back() {
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let out = Shared::default();
    let out2 = out.clone();
    let server = std::thread::spawn(move || {
        serve(&Fake, std::io::BufReader::new(Feed(rx, Vec::new())), out2).unwrap();
    });
    let send = |v: Value| tx.send(format!("{v}\n").into_bytes()).unwrap();
    let mut hello = initialize();
    hello["params"]["capabilities"] = json!({"elicitation": {}});
    send(hello);
    send(call(
        2,
        "preci_approve",
        json!({"what":"policy","text":"t"}),
    ));
    let question = || {
        let lines = out.lines();
        lines
            .into_iter()
            .find(|l| l["method"] == "elicitation/create")
    };
    wait_until("nobody was asked", || question().is_some());
    let question = question().unwrap();
    assert_eq!(question["params"]["message"], "Really?");
    let field = &question["params"]["requestedSchema"]["properties"]["approve"];
    assert_eq!(
        (&field["default"], &field["enum"][0]),
        (&json!("no"), &json!("no"))
    );

    assert_eq!(field["description"], "A note");

    let yes = json!({"action":"accept","content":{"approve":"yes"}});
    // An answer to something else is none.
    for id in [json!("preci-question-9"), json!(1), json!(null)] {
        send(json!({"jsonrpc":"2.0","id":id,"result":yes}));
    }
    send(json!({"jsonrpc":"2.0","id":3,"method":"ping"}));
    wait_until("no ping", || out.lines().iter().any(|l| l["id"] == 3));
    assert!(!out.lines().iter().any(|l| l["id"] == 2));
    send(json!({"jsonrpc":"2.0","id":question["id"],"result":yes}));
    wait_until("no result", || out.lines().iter().any(|l| l["id"] == 2));
    // A second answer comes too late for anything.
    send(json!({"jsonrpc":"2.0","id":question["id"],"result":yes}));
    // A client that goes away leaves no yes.
    send(call(
        4,
        "preci_approve",
        json!({"what":"policy","text":"t"}),
    ));
    wait_until("not asked again", || {
        let lines = out.lines();
        lines
            .iter()
            .filter(|l| l["method"] == "elicitation/create")
            .count()
            == 2
    });
    drop(tx);
    server.join().unwrap();
    let lines = out.lines();
    let text = |id: u64| text_of(lines.iter().find(|l| l["id"] == id).unwrap());
    assert_eq!(text(2), "test 0 true Yes");
    assert_eq!(text(4), "test 0 true Silence");
}

#[test]
fn the_tool_that_approves_always_needs_the_person() {
    let out = round_trip(&[
        initialize(),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        call(3, "preci_waiting", json!({})),
    ]);
    let tools = out[1]["result"]["tools"].as_array().unwrap();
    for tool in tools {
        let mark = &tool["_meta"]["anthropic/requiresUserInteraction"];
        assert_eq!(*mark == true, tool["name"] == "preci_approve", "{tool}");
    }
    assert_eq!(text_of(&out[2]), "policy waits");
}
