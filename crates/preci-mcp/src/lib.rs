//! preci's MCP server: JSON-RPC 2.0 over stdio, one message per line.
//!
//! The server knows the protocol and the tools; a [`Backend`] supplies the data. That keeps
//! this crate free of the run pipeline (`preci-cli` implements `Backend` and depends on us).
//! See README.md for why the protocol layer is hand-written.
//!
//! Input is read on its own thread. Tool calls run one at a time on the calling thread, but while
//! one is running the reader still answers `ping` and honours `notifications/cancelled`, so a long
//! `preci_wait` never makes the client think the server has hung.

mod person;
mod tools;

use std::io::{self, BufRead, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;

use serde_json::{Value, json};

pub use person::{Answer, Client, Nobody, Person, Reply};
pub use tools::MAX_OUTPUT_CHARS;
use tools::{CallError, call};

/// Handed to a long-running backend call; true once the client cancelled that request.
pub struct Cancel<'a> {
    shared: &'a Shared,
    id: &'a Value,
}

impl Cancel<'_> {
    /// True once the client cancelled this request, or closed its input (nothing more can be
    /// asked, so a long call should end and let the server finish).
    pub fn is_cancelled(&self) -> bool {
        self.shared.eof.load(Ordering::SeqCst) || self.shared.was_cancelled(self.id)
    }

    /// A token that is never cancelled, for callers outside a server.
    pub fn never() -> Cancel<'static> {
        static SHARED: Shared = Shared::new();
        static ID: Value = Value::Null;
        Cancel {
            shared: &SHARED,
            id: &ID,
        }
    }
}

/// What the tools read from. Each method returns the tool's text, or an error message that
/// says what happened and what to do next. Results longer than [`MAX_OUTPUT_CHARS`] are cut by
/// the server, so a backend does not need to bound its own output.
pub trait Backend {
    fn status(&self) -> Result<String, String>;
    /// Blocks up to `timeout_s`; should return early when `cancel` fires.
    fn wait(
        &self,
        run: Option<&str>,
        timeout_s: Option<u64>,
        cancel: &Cancel<'_>,
    ) -> Result<String, String>;
    fn digest(&self, run: Option<&str>) -> Result<String, String>;
    fn search(
        &self,
        query: &str,
        run: Option<&str>,
        check: Option<&str>,
        limit: usize,
    ) -> Result<String, String>;
    fn log(&self, run: &str, check: &str, from: u64, to: u64) -> Result<String, String>;
    fn rerun(
        &self,
        check: Option<&str>,
        all: bool,
        fresh: bool,
        tests: &[String],
    ) -> Result<String, String>;
    fn history(&self, test: &str) -> Result<String, String>;
    /// What waits for a person's yes, as the text that [`Backend::approve`] wants back.
    fn waiting(&self, _what: &str, _person: &dyn Person) -> Result<String, String> {
        Err("preci: nothing here can wait for a person.".into())
    }
    /// Ask `person` about `what`. `text` is what the window before this call showed them.
    fn approve(
        &self,
        _what: &str,
        _text: &str,
        _again: bool,
        _person: &dyn Person,
    ) -> Result<String, String> {
        Err("preci: nothing here can wait for a person.".into())
    }
    /// Whether the `preci_approve_commands` tool is offered: only where a person let agents approve
    /// check commands.
    fn offers_agent_approval(&self) -> bool {
        false
    }
    /// Show the commands that an agent may approve, or with `code` and `reason` approve them.
    fn approve_commands(
        &self,
        _code: Option<&str>,
        _reason: Option<&str>,
        _person: &dyn Person,
    ) -> Result<String, String> {
        Err("preci: agents may not approve here.".into())
    }
    /// Whether the `preci_ci` tool is offered: only with the part `ci` on.
    fn offers_ci(&self) -> bool {
        false
    }
    /// The digest of a failed hosted run, for `preci_ci`.
    fn ci(&self, _target: Option<&str>) -> Result<String, String> {
        Err("preci: the part `ci` is off. Run `preci add ci`.".into())
    }
}

/// Protocol versions we speak, newest first.
const SUPPORTED_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "preci runs this repo's checks locally. Call preci_digest first; use preci_search before preci_log. Start heavy builds and tests of your own with `preci -- <command>` in the terminal; exit code 3 with `not enough memory` there means no result, not a bug. Never use it for a command that a permission rule denies, that was refused, or that needs a question to the user first: start that one without preci.";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

/// State shared between the reader thread and the thread running tool calls.
struct Shared {
    busy: AtomicBool,
    /// Set by the reader when input ends.
    eof: AtomicBool,
    cancelled: Mutex<Vec<Value>>,
    /// Who is at the other end, once it said so.
    client: Mutex<Option<Client>>,
    /// The question that waits for an answer: its id, and where the answer goes.
    asked: Mutex<Option<(String, mpsc::Sender<Value>)>>,
    questions: AtomicU64,
}

impl Shared {
    const fn new() -> Shared {
        Shared {
            busy: AtomicBool::new(false),
            eof: AtomicBool::new(false),
            cancelled: Mutex::new(Vec::new()),
            client: Mutex::new(None),
            asked: Mutex::new(None),
            questions: AtomicU64::new(0),
        }
    }

    fn cancel(&self, id: Value) {
        self.cancelled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(id);
    }

    fn forget(&self, id: &Value) {
        self.cancelled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|c| c != id);
    }

    /// Whether `msg` is the answer to the question that waits. Then it goes there.
    fn take_answer(&self, msg: &Value) -> bool {
        let mut asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
        let is_it = |(id, _): &mut (String, _)| msg.get("id").and_then(Value::as_str) == Some(id);
        asked
            .take_if(is_it)
            .is_some_and(|(_, answer)| answer.send(msg.clone()).is_ok())
    }

    fn was_cancelled(&self, id: &Value) -> bool {
        self.cancelled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(id)
    }
}

enum Item {
    Message(Value),
    /// A line that could not be read as JSON text; carries the error to send.
    Bad(&'static str),
}

/// Read requests from `input` until it ends, writing one response line per request.
/// Notifications get no response. Output order follows input order, except that `ping` is
/// answered at once while a tool call is running.
pub fn serve(
    backend: &dyn Backend,
    input: impl BufRead + Send,
    output: impl Write + Send,
) -> io::Result<()> {
    let shared = Shared::new();
    let out = Mutex::new(output);
    let send = |value: &Value| -> io::Result<()> {
        let mut w = out.lock().unwrap_or_else(|e| e.into_inner());
        writeln!(w, "{value}")?;
        w.flush()
    };
    let (tx, rx) = mpsc::channel::<Item>();

    std::thread::scope(|scope| {
        // `move` so the sender drops when the reader ends, which ends the loop below.
        let (shared_ref, send_ref) = (&shared, &send);
        let reader = scope.spawn(move || -> io::Result<()> {
            let mut input = input;
            let mut raw = Vec::new();
            loop {
                raw.clear();
                if input.read_until(b'\n', &mut raw)? == 0 {
                    shared_ref.eof.store(true, Ordering::SeqCst);
                    return Ok(());
                }
                let item = match std::str::from_utf8(&raw) {
                    Err(_) => Item::Bad("that line is not UTF-8 text. Send UTF-8 JSON, one JSON-RPC message per line."),
                    Ok(line) if line.trim().is_empty() => continue,
                    Ok(line) => match serde_json::from_str::<Value>(line) {
                        Err(_) => Item::Bad("that line is not valid JSON. Send one JSON-RPC message per line."),
                        Ok(msg) => {
                            if intercept(shared_ref, &msg, send_ref)? {
                                continue;
                            }
                            Item::Message(msg)
                        }
                    },
                };
                if tx.send(item).is_err() {
                    return Ok(());
                }
            }
        });

        let mut result = Ok(());
        for item in &rx {
            let response = match item {
                Item::Bad(why) => Some(error(Value::Null, PARSE_ERROR, why)),
                Item::Message(msg) => handle(backend, &shared, &msg, &send),
            };
            if let Some(r) = response
                && let Err(e) = send(&r)
            {
                result = Err(e);
                break;
            }
        }
        drop(rx);
        match reader.join() {
            Ok(read_result) => result.and(read_result),
            Err(_) => result,
        }
    })
}

/// Messages the reader thread deals with itself. Returns true when the message is fully handled.
fn intercept(
    shared: &Shared,
    msg: &Value,
    send: &dyn Fn(&Value) -> io::Result<()>,
) -> io::Result<bool> {
    match msg.get("method").and_then(Value::as_str) {
        Some("notifications/cancelled") => {
            if let Some(id) = msg.get("params").and_then(|p| p.get("requestId")) {
                shared.cancel(id.clone());
            }
            Ok(true)
        }
        None if shared.take_answer(msg) => Ok(true),
        Some("ping") if shared.busy.load(Ordering::SeqCst) => {
            if let Some(id) = msg.get("id") {
                send(&json!({"jsonrpc":"2.0","id":id,"result":{}}))?;
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn handle(
    backend: &dyn Backend,
    shared: &Shared,
    msg: &Value,
    send: person::Out<'_>,
) -> Option<Value> {
    let Some(obj) = msg.as_object() else {
        return Some(error(
            Value::Null,
            INVALID_REQUEST,
            "a message must be a JSON object.",
        ));
    };
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        if obj.contains_key("result") || obj.contains_key("error") {
            // A response to a question that waits no longer.
            return None;
        }
        return obj.get("id").map(|id| {
            error(
                id.clone(),
                INVALID_REQUEST,
                "a request needs a `method`. Send {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}.",
            )
        });
    };
    // No `id` means a notification (`notifications/initialized`).
    let id = obj.get("id")?.clone();
    let params = obj.get("params").cloned().unwrap_or(Value::Null);
    shared.busy.store(true, Ordering::SeqCst);
    let outcome = if shared.was_cancelled(&id) {
        None
    } else {
        Some(dispatch(backend, shared, &id, method, &params, send))
    };
    shared.busy.store(false, Ordering::SeqCst);
    // A cancelled request gets no response.
    let cancelled = shared.was_cancelled(&id);
    shared.forget(&id);
    let outcome = outcome.filter(|_| !cancelled)?;
    Some(match outcome {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err((code, message)) => error(id, code, &message),
    })
}

fn dispatch(
    backend: &dyn Backend,
    shared: &Shared,
    id: &Value,
    method: &str,
    params: &Value,
    send: person::Out<'_>,
) -> Result<Value, (i64, String)> {
    match method {
        "initialize" => {
            let client = Client::of(params);
            *shared.client.lock().unwrap_or_else(|e| e.into_inner()) = Some(client);
            Ok(initialize(params))
        }
        "ping" => Ok(json!({})),
        "tools/list" => {
            let (ci, approval) = (backend.offers_ci(), backend.offers_agent_approval());
            Ok(json!({"tools": tools::list(ci, approval)}))
        }
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).ok_or_else(|| {
                (
                    INVALID_PARAMS,
                    "tools/call needs a tool `name`.".to_string(),
                )
            })?;
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let cancel = Cancel { shared, id };
            let person = person::AtTheClient {
                shared,
                cancel: &cancel,
                send,
            };
            match call(backend, name, &args, &cancel, &person) {
                Ok(out) => Ok(json!({
                    "content": [{"type":"text","text":out.text}],
                    "isError": out.is_error,
                })),
                Err(CallError::UnknownTool(t)) => Err((
                    INVALID_PARAMS,
                    format!("there is no tool called {t}. Call tools/list to see the tools."),
                )),
                // A wrong argument is the model's mistake to fix, so it goes back as a tool error.
                Err(CallError::BadArgs(message)) => Ok(json!({
                    "content": [{"type":"text","text":message}],
                    "isError": true,
                })),
            }
        }
        other => Err((
            METHOD_NOT_FOUND,
            format!("this server has no method {other}."),
        )),
    }
}

/// Echo the client's protocol version when we speak it, else offer our newest.
fn initialize(params: &Value) -> Value {
    let wanted = params.get("protocolVersion").and_then(Value::as_str);
    let version = wanted
        .filter(|v| SUPPORTED_VERSIONS.contains(v))
        .unwrap_or(SUPPORTED_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": {"name": "preci", "version": env!("CARGO_PKG_VERSION")},
        "instructions": INSTRUCTIONS,
    })
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
