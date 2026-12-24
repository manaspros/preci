//! A model provider that speaks both the Anthropic and the OpenAI API, plain and streaming.
//! Response shapes: platform.claude.com (streaming, messages) and github.com/openai/openai-openapi.

use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockWriteGuard};

use serde_json::{Value, json};

use crate::{Reply, Request, Server};

type Answer = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// One request the stub received, answered or not.
#[derive(Clone, Debug)]
pub struct StubCall {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    /// The request body; `null` when there is none or it isn't JSON.
    pub body: Value,
    /// The text of the system prompt and the user's messages, one line apart.
    pub prompt: String,
    pub status: u16,
}

impl StubCall {
    /// A request header, by its lower-case name.
    pub fn header(&self, name: &str) -> Option<&str> {
        crate::lookup(&self.headers, name)
    }
}

struct State {
    key: Option<String>,
    answer: Answer,
    usage: (u64, u64),
    calls: Vec<StubCall>,
    total_tokens: u64,
    fail: Option<u16>,
}

struct Shared {
    state: Mutex<State>,
    gate: RwLock<()>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// While this lives, the stub answers nothing.
pub struct HoldGuard<'a> {
    _gate: RwLockWriteGuard<'a, ()>,
}

pub struct StubLlm {
    server: Server,
    shared: Arc<Shared>,
}

impl StubLlm {
    pub fn start() -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                key: None,
                answer: Arc::new(default_answer),
                usage: (80, 20),
                calls: Vec::new(),
                total_tokens: 0,
                fail: None,
            }),
            gate: RwLock::new(()),
        });
        let handler = shared.clone();
        let server = Server::start(move |req| handle(&handler, &req));
        StubLlm { server, shared }
    }

    /// The base address, without `/v1`.
    pub fn url(&self) -> String {
        self.server.url()
    }

    /// Answer 401 unless `x-api-key` or the bearer token is `key`.
    pub fn require_key(&self, key: &str) {
        self.shared.lock().key = Some(key.into());
    }

    /// How a prompt is answered from now on.
    pub fn answer(&self, f: impl Fn(&str) -> String + Send + Sync + 'static) {
        self.shared.lock().answer = Arc::new(f);
    }

    /// The usage every call reports from now on.
    pub fn usage(&self, input: u64, output: u64) {
        self.shared.lock().usage = (input, output);
    }

    pub fn calls(&self) -> Vec<StubCall> {
        self.shared.lock().calls.clone()
    }

    /// Input plus output tokens of every answer that was billed.
    pub fn total_tokens(&self) -> u64 {
        self.shared.lock().total_tokens
    }

    /// No request is answered until the guard is dropped. It is already in [`calls`](Self::calls).
    pub fn hold(&self) -> HoldGuard<'_> {
        HoldGuard {
            _gate: self.shared.gate.write().unwrap_or_else(|p| p.into_inner()),
        }
    }

    /// The next request fails with `status`.
    pub fn fail_next(&self, status: u16) {
        self.shared.lock().fail = Some(status);
    }
}

/// `right`, except for two cases in five when the prompt doesn't ask for steps.
fn default_answer(prompt: &str) -> String {
    let case = prompt
        .rsplit_once("case ")
        .and_then(|(_, n)| n.trim().parse::<u64>().ok());
    match case {
        Some(i) if i % 5 < 2 && !prompt.contains("step by step") => "wrong".into(),
        _ => "right".into(),
    }
}

/// The text of a string, or of a list of messages or content blocks.
fn text(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(s) => out.push(s.clone()),
                    _ if item["role"] == "assistant" => {}
                    _ => {
                        text(&item["content"], out);
                        text(&item["text"], out);
                    }
                }
            }
        }
        _ => {}
    }
}

fn prompt_of(body: &Value) -> String {
    let mut out = Vec::new();
    for field in ["system", "instructions", "messages", "input"] {
        text(&body[field], &mut out);
    }
    out.join("\n")
}

fn handle(shared: &Shared, req: &Request) -> Reply {
    let body = req.json();
    let prompt = prompt_of(&body);
    let (reply, answer, usage) = {
        let mut state = shared.lock();
        let bearer = req
            .header("authorization")
            .and_then(|v| v.strip_prefix("Bearer "));
        let refused = state.fail.take().or_else(|| {
            let key = state.key.as_deref()?;
            (req.header("x-api-key") != Some(key) && bearer != Some(key)).then_some(401)
        });
        (
            refused.map(|status| error(&req.path, status)),
            state.answer.clone(),
            state.usage,
        )
    };
    // The answer closure is the test's own code, so it runs without the lock.
    let (reply, tokens) = match reply {
        Some(reply) => (reply, 0),
        None => route(req, &body, &prompt, &answer, usage),
    };
    {
        let mut state = shared.lock();
        state.total_tokens += tokens;
        state.calls.push(StubCall {
            method: req.method.to_string(),
            path: req.path.clone(),
            headers: req
                .headers
                .iter()
                .map(|(k, v)| (k.to_string(), String::from_utf8_lossy(v.as_bytes()).into()))
                .collect(),
            body,
            prompt,
            status: reply.status,
        });
    }
    drop(shared.gate.read().unwrap_or_else(|p| p.into_inner()));
    reply
}

fn error(path: &str, status: u16) -> Reply {
    let kind = match status {
        401 => "authentication_error",
        403 => "permission_error",
        429 => "rate_limit_error",
        529 => "overloaded_error",
        _ => "api_error",
    };
    let message = format!("stub error {status}");
    let body = if path.starts_with("/v1/messages") {
        json!({"type": "error", "error": {"type": kind, "message": message}})
    } else {
        json!({"error": {"type": kind, "message": message, "code": null, "param": null}})
    };
    Reply::json(status, body)
}

/// The reply and the tokens it bills.
fn route(
    req: &Request,
    body: &Value,
    prompt: &str,
    answer: &Answer,
    (input, output): (u64, u64),
) -> (Reply, u64) {
    let model = body["model"].as_str().unwrap_or("stub-model");
    let stream = body["stream"] == true;
    let billed = input + output;
    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/messages") => (
            messages(model, &answer(prompt), input, output, stream),
            billed,
        ),
        ("POST", "/v1/messages/count_tokens") => {
            (Reply::json(200, json!({"input_tokens": input})), 0)
        }
        ("POST", "/v1/chat/completions") => {
            let include_usage = body["stream_options"]["include_usage"] == true;
            let usage = json!({"prompt_tokens": input, "completion_tokens": output,
                "total_tokens": billed});
            let text = answer(prompt);
            (chat(model, &text, usage, stream, include_usage), billed)
        }
        ("POST", "/v1/responses") => (
            responses(model, &answer(prompt), input, output, stream),
            billed,
        ),
        ("POST", "/v1/embeddings") => (
            Reply::json(
                200,
                json!({"object": "list", "model": model,
                    "data": [{"object": "embedding", "index": 0, "embedding": [0.0, 1.0]}],
                    "usage": {"prompt_tokens": input, "total_tokens": input}}),
            ),
            input,
        ),
        ("GET", "/v1/models") => (
            Reply::json(
                200,
                json!({"object": "list", "data": [{"id": "stub-model", "object": "model"}]}),
            ),
            0,
        ),
        _ => (error(&req.path, 501), 0),
    }
}

fn event_stream(body: String) -> Reply {
    Reply {
        status: 200,
        headers: vec![("content-type", "text/event-stream".into())],
        body: body.into_bytes(),
    }
}

/// Events named by their `type`, as Anthropic and the Responses API send them.
fn named_events(events: &[Value]) -> Reply {
    event_stream(
        events
            .iter()
            .map(|e| {
                let name = e["type"].as_str().unwrap_or_default();
                format!("event: {name}\ndata: {e}\n\n")
            })
            .collect(),
    )
}

fn messages(model: &str, answer: &str, input: u64, output: u64, stream: bool) -> Reply {
    let usage = |output: u64| {
        json!({"input_tokens": input, "output_tokens": output,
            "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0})
    };
    let mut message = json!({"id": "msg_stub", "type": "message", "role": "assistant",
        "model": model, "content": [{"type": "text", "text": answer}],
        "stop_reason": "end_turn", "stop_sequence": null, "usage": usage(output)});
    if !stream {
        return Reply::json(200, message);
    }
    message["content"] = json!([]);
    message["stop_reason"] = Value::Null;
    message["usage"] = usage(output.min(1));
    // Two `message_delta`s: their counts are running totals, not amounts to add up.
    let delta = |stop: Option<&str>, output: u64| {
        json!({"type": "message_delta",
            "delta": {"stop_reason": stop, "stop_sequence": null},
            "usage": {"output_tokens": output}})
    };
    named_events(&[
        json!({"type": "message_start", "message": message}),
        json!({"type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": answer}}),
        delta(None, output / 2),
        json!({"type": "content_block_stop", "index": 0}),
        delta(Some("end_turn"), output),
        json!({"type": "message_stop"}),
    ])
}

fn chat(model: &str, answer: &str, usage: Value, stream: bool, include_usage: bool) -> Reply {
    if !stream {
        return Reply::json(
            200,
            json!({"id": "chatcmpl-stub", "object": "chat.completion", "created": 0,
                "model": model, "usage": usage, "choices": [{"index": 0,
                    "finish_reason": "stop", "logprobs": null,
                    "message": {"role": "assistant", "content": answer, "refusal": null}}]}),
        );
    }
    let chunk = |choices: Value, usage: Value| {
        let mut chunk = json!({"id": "chatcmpl-stub", "object": "chat.completion.chunk",
            "created": 0, "model": model, "choices": choices});
        if include_usage {
            chunk["usage"] = usage;
        }
        format!("data: {chunk}\n\n")
    };
    let choice = |delta: Value, finish: Option<&str>| json!([{"index": 0, "delta": delta, "finish_reason": finish}]);
    let mut body = chunk(
        choice(json!({"role": "assistant", "content": answer}), None),
        Value::Null,
    );
    body += &chunk(choice(json!({}), Some("stop")), Value::Null);
    if include_usage {
        body += &chunk(json!([]), usage);
    }
    body += "data: [DONE]\n\n";
    event_stream(body)
}

fn responses(model: &str, answer: &str, input: u64, output: u64, stream: bool) -> Reply {
    let response = json!({"id": "resp_stub", "object": "response", "created_at": 0,
        "status": "completed", "model": model,
        "output": [{"type": "message", "id": "msg_stub", "status": "completed",
            "role": "assistant",
            "content": [{"type": "output_text", "text": answer, "annotations": []}]}],
        "usage": {"input_tokens": input, "input_tokens_details": {"cached_tokens": 0},
            "output_tokens": output, "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": input + output}});
    if !stream {
        return Reply::json(200, response);
    }
    let mut started = response.clone();
    started["status"] = json!("in_progress");
    started["output"] = json!([]);
    started["usage"] = Value::Null;
    named_events(&[
        json!({"type": "response.created", "response": started}),
        json!({"type": "response.output_text.delta", "item_id": "msg_stub",
            "output_index": 0, "content_index": 0, "delta": answer}),
        json!({"type": "response.completed", "response": response}),
    ])
}
