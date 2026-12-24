//! What a request may cost, and what the answer says it did cost.
//!
//! Shapes: <https://platform.claude.com/docs/en/api/messages/create>,
//! <https://platform.claude.com/docs/en/build-with-claude/streaming> and
//! <https://github.com/openai/openai-openapi>.

use indexmap::IndexMap;
use preci_core::config::Price;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::ledger::Refused;

/// Assumed when a request sets no output limit.
const OUTPUT_WITHOUT_LIMIT: u64 = 4096;
/// The longest answer or event that is searched for usage. A longer one counts as unmeasured.
const MAX_READ: usize = 32 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Anthropic,
    Openai,
}

/// Tokens. `input` includes input read from and written to a cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    /// The part of `input` that was written to the provider's cache, which costs more.
    #[serde(default)]
    pub cache_write: u64,
}

impl Usage {
    pub fn total(&self) -> u64 {
        self.input.saturating_add(self.output)
    }

    fn max(self, other: Usage) -> Usage {
        Usage {
            input: self.input.max(other.input),
            output: self.output.max(other.output),
            cache_write: self.cache_write.max(other.cache_write),
        }
    }
}

/// What is known about a call before it is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallFacts {
    pub provider: Provider,
    pub model: String,
    /// All zero when the endpoint is free.
    pub estimate: Usage,
    pub stream: bool,
    /// A tool or setting that costs more than its tokens. The dollars of such a call are unknown.
    pub extra_cost: Option<String>,
}

impl CallFacts {
    /// What `usage` costs in micro-dollars, rounded up. `None` when that can't be known.
    pub fn cost(&self, price: Option<&Price>, usage: &Usage) -> Option<u64> {
        let price = price.filter(|_| self.extra_cost.is_none())?;
        let written = usage.cache_write.min(usage.input);
        let write_price = match price.cache_write {
            Some(price) => u128::from(price),
            None => self.provider.cache_write_price(price.input),
        };
        let parts = [
            (usage.input - written, u128::from(price.input)),
            (written, write_price),
            (usage.output, u128::from(price.output)),
        ];
        let total = parts.iter().fold(0u128, |sum, (tokens, price)| {
            sum.saturating_add(u128::from(*tokens).saturating_mul(*price))
        });
        Some(u64::try_from(total.div_ceil(1_000_000)).unwrap_or(u64::MAX))
    }
}

impl Provider {
    /// The highest rate for cache writes, which is the one for the longest lifetime. Answers don't
    /// always say which lifetime was used.
    ///
    /// Anthropic: 2 times the input price for 1 hour,
    /// <https://platform.claude.com/docs/en/about-claude/pricing#prompt-caching>.
    /// OpenAI: 2.5 times for 12 hours,
    /// <https://developers.openai.com/api/docs/guides/prompt-caching>.
    fn cache_write_price(self, input: u64) -> u128 {
        let input = u128::from(input);
        match self {
            Self::Anthropic => input * 2,
            Self::Openai => (input * 5).div_ceil(2),
        }
    }
}

/// Proof that a call was made. It holds no prompt, answer or key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub id: String,
    pub provider: Provider,
    pub model: String,
    pub request_sha256: String,
    pub usage: Usage,
    pub micro_usd: Option<u64>,
    pub cached: bool,
    /// Unix seconds.
    pub at: i64,
}

impl Receipt {
    /// A receipt for an answer that came from the provider, not from a cache.
    pub fn new(
        id: String,
        call: &CallFacts,
        body: &[u8],
        usage: Usage,
        price: Option<&Price>,
        at: i64,
    ) -> Self {
        Self {
            id,
            provider: call.provider,
            model: call.model.clone(),
            request_sha256: hex::encode(Sha256::digest(body)),
            usage,
            micro_usd: call.cost(price, &usage),
            cached: false,
            at,
        }
    }
}

// ---- requests ----

#[derive(Clone, Copy, PartialEq)]
enum Endpoint {
    Messages,
    Chat,
    Responses,
    Embeddings,
    /// Uses no tokens.
    Free,
}

fn endpoint(provider: Provider, method: &str, path: &str) -> Option<Endpoint> {
    let path = path.split('?').next().unwrap_or_default();
    Some(match (provider, method, path) {
        (Provider::Anthropic, "POST", "/v1/messages") => Endpoint::Messages,
        (Provider::Anthropic, "POST", "/v1/messages/count_tokens") => Endpoint::Free,
        (Provider::Openai, "POST", "/v1/chat/completions") => Endpoint::Chat,
        (Provider::Openai, "POST", "/v1/responses") => Endpoint::Responses,
        (Provider::Openai, "POST", "/v1/embeddings") => Endpoint::Embeddings,
        (_, "GET", "/v1/models") => Endpoint::Free,
        _ => return None,
    })
}

/// Reads what a call may cost. `path` starts with `/v1/` and may have a query.
///
/// Only exact paths are known, so a path that is accepted can't lead anywhere else.
pub fn classify(
    provider: Provider,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<CallFacts, Refused> {
    let Some(endpoint) = endpoint(provider, method, path) else {
        let known = match provider {
            Provider::Anthropic => "/v1/messages, /v1/messages/count_tokens, /v1/models",
            Provider::Openai => "/v1/chat/completions, /v1/responses, /v1/embeddings, /v1/models",
        };
        let path: String = path.chars().take(100).collect();
        return Err(Refused::NotSupported(format!(
            "{method} {path} can't be metered. Supported: {known}"
        )));
    };
    if method == "GET" {
        return Ok(CallFacts {
            provider,
            model: String::new(),
            estimate: Usage::default(),
            stream: false,
            extra_cost: None,
        });
    }
    let request = serde_json::from_slice::<Value>(body)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| {
            Refused::NotSupported("the request isn't a JSON object, so it can't be metered".into())
        })?;
    if request["background"] == true {
        return Err(Refused::NotSupported(
            "a response with `background: true` can't be metered: it reports no usage. Turn it off."
                .into(),
        ));
    }
    let limit = |names: &[&str]| {
        let limits = names.iter().filter_map(|name| request[name].as_u64());
        limits.max().unwrap_or(OUTPUT_WITHOUT_LIMIT)
    };
    let output = match endpoint {
        Endpoint::Messages => limit(&["max_tokens"]),
        Endpoint::Responses => limit(&["max_output_tokens"]),
        Endpoint::Chat => limit(&["max_tokens", "max_completion_tokens"])
            .saturating_mul(request["n"].as_u64().unwrap_or(1).max(1)),
        Endpoint::Embeddings | Endpoint::Free => 0,
    };
    let input = match endpoint {
        Endpoint::Free => 0,
        _ => (body.len() as u64).div_ceil(4),
    };
    let writes_cache = match endpoint {
        // Only where the request asks for it.
        Endpoint::Messages => body.windows(13).any(|part| part == b"cache_control"),
        // By itself.
        Endpoint::Chat | Endpoint::Responses => true,
        Endpoint::Embeddings | Endpoint::Free => false,
    };
    Ok(CallFacts {
        provider,
        model: request["model"].as_str().unwrap_or_default().to_string(),
        estimate: Usage {
            input,
            output,
            cache_write: if writes_cache { input } else { 0 },
        },
        stream: request["stream"] == true,
        extra_cost: extra_cost(endpoint, &request),
    })
}

/// The first thing in a request that costs more than its tokens.
///
/// Tools are free only when the provider's docs show it, so a tool that is new costs extra until
/// it is added here. <https://platform.claude.com/docs/en/about-claude/pricing#tool-use-pricing>,
/// <https://developers.openai.com/api/docs/pricing#built-in-tools>
fn extra_cost(endpoint: Endpoint, request: &Value) -> Option<String> {
    let set = |name: &str| (!request[name].is_null()).then(|| name.to_string());
    let paid = |holder: &Value, is_free: fn(&Value, &str) -> bool| {
        let tools = holder["tools"].as_array()?;
        tools.iter().find_map(|tool| {
            // Without a type it is the user's own.
            let kind = tool["type"].as_str()?;
            (!is_free(tool, kind)).then(|| kind.to_string())
        })
    };
    // Only values known to cost the usual price or less pass, so a new tier counts as extra.
    let dearer = |name: &str, usual: &[&str]| {
        let value = &request[name];
        let known = value.is_null() || value.as_str().is_some_and(|value| usual.contains(&value));
        (!known).then(|| match value.as_str() {
            Some(value) => format!("{name}: {value}"),
            None => name.to_string(),
        })
    };
    // https://platform.claude.com/docs/en/build-with-claude/fast-mode,
    // https://platform.claude.com/docs/en/build-with-claude/data-residency,
    // https://platform.claude.com/docs/en/api/service-tiers: `auto` is the default there, and
    // priority capacity is paid for in advance.
    let anthropic = || {
        dearer("speed", &["standard"])
            .or_else(|| dearer("inference_geo", &["global"]))
            .or_else(|| dearer("service_tier", &["auto", "standard_only"]))
    };
    // https://developers.openai.com/api/docs/guides/priority-processing. Without a tier, or with
    // `auto`, the project's own setting counts, which a request doesn't show.
    let openai = || dearer("service_tier", &["auto", "default", "flex"]);
    match endpoint {
        Endpoint::Messages => {
            anthropic().or_else(|| paid(request, |_, kind| is_free_anthropic(kind)))
        }
        Endpoint::Chat => {
            // https://developers.openai.com/api/docs/guides/tools-web-search: these models search
            // before every answer.
            let model = request["model"].as_str().filter(|m| m.contains("-search-"));
            openai()
                .or_else(|| set("web_search_options"))
                .or_else(|| model.map(Into::into))
                .or_else(|| paid(request, is_free_openai))
        }
        Endpoint::Responses => {
            // `additional_tools` and similar items bring tools too.
            let items = request["input"].as_array().map(Vec::as_slice);
            let mut items = items.unwrap_or_default().iter();
            openai()
                .or_else(|| paid(request, is_free_openai))
                .or_else(|| items.find_map(|item| paid(item, is_free_openai)))
                // A stored prompt can have tools that aren't in the request.
                .or_else(|| set("prompt"))
        }
        Endpoint::Embeddings | Endpoint::Free => None,
    }
}

/// Tools that run on the client, and the two that Anthropic runs without a fee.
fn is_free_anthropic(kind: &str) -> bool {
    kind == "custom"
        || [
            "bash_",
            "text_editor_",
            "computer_",
            "browser_toolset_",
            "memory_",
            "wait_",
            "web_fetch_",
            "tool_search_tool_",
        ]
        .iter()
        .any(|prefix| kind.starts_with(prefix))
}

fn is_free_openai(tool: &Value, kind: &str) -> bool {
    match kind {
        "function"
        | "custom"
        | "namespace"
        | "apply_patch"
        | "computer"
        | "computer_use_preview"
        | "mcp"
        | "tool_search"
        | "video_read" => true,
        // Anywhere else it runs in a container of OpenAI's, which has a fee.
        "shell" => tool["environment"]["type"] == "local",
        _ => false,
    }
}

/// The body to send when a chat stream would otherwise report no usage. `None`: send it as it is.
///
/// The added event surprises clients that didn't ask for it. [`HideUsage`] takes it out again.
pub fn ask_for_usage(provider: Provider, path: &str, body: &[u8]) -> Option<Vec<u8>> {
    if endpoint(provider, "POST", path)? != Endpoint::Chat {
        return None;
    }
    // Raw values, so the rest of the request keeps its order and spelling.
    let mut request: IndexMap<String, Box<RawValue>> = serde_json::from_slice(body).ok()?;
    if request.get("stream")?.get() != "true" {
        return None;
    }
    let mut options = request
        .get("stream_options")
        .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    if options["include_usage"] == true {
        return None;
    }
    options["include_usage"] = json!(true);
    let options = serde_json::value::to_raw_value(&options).ok()?;
    request.insert("stream_options".into(), options);
    serde_json::to_vec(&request).ok()
}

// ---- answers ----

/// Reads usage from an answer while it passes by.
#[derive(Debug)]
pub struct UsageReader {
    provider: Provider,
    stream: bool,
    /// The whole answer, or the current line of a stream.
    buffer: Vec<u8>,
    /// The `data:` lines of the current event.
    data: Vec<u8>,
    too_long: bool,
    seen: Usage,
    /// Events so far, without keep-alives.
    events: u64,
    /// The provider reported an error under a good status.
    failed: bool,
    /// Which of the two numbers the provider has named as a total so far.
    has_input: bool,
    has_output: bool,
    done: bool,
}

impl UsageReader {
    /// `stream`: the answer is an event stream.
    pub fn new(provider: Provider, stream: bool) -> Self {
        Self {
            provider,
            stream,
            buffer: Vec::new(),
            data: Vec::new(),
            too_long: false,
            seen: Usage::default(),
            events: 0,
            failed: false,
            has_input: false,
            has_output: false,
            done: false,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        if !self.stream {
            self.keep(chunk);
            return;
        }
        for part in chunk.split_inclusive(|byte| *byte == b'\n') {
            self.keep(part);
            if part.ends_with(b"\n") {
                self.line();
            }
        }
    }

    fn keep(&mut self, bytes: &[u8]) {
        if self.buffer.len() + self.data.len() + bytes.len() > MAX_READ {
            self.too_long = true;
        }
        if !self.too_long {
            self.buffer.extend_from_slice(bytes);
        }
    }

    fn line(&mut self) {
        let line = std::mem::take(&mut self.buffer);
        let line = line.trim_ascii_end();
        if line.is_empty() {
            let data = std::mem::take(&mut self.data);
            if !std::mem::take(&mut self.too_long) {
                self.event(&data);
            }
        } else if let Some(data) = line.strip_prefix(b"data:") {
            self.data.extend_from_slice(data);
            self.data.push(b'\n');
        }
    }

    fn event(&mut self, data: &[u8]) {
        let data = data.trim_ascii();
        if self.provider == Provider::Openai && data == b"[DONE]" {
            self.done = true;
            return;
        }
        let Ok(event) = serde_json::from_slice::<Value>(data) else {
            return;
        };
        let kind = event["type"].as_str().unwrap_or_default();
        self.events += u64::from(kind != "ping");
        self.failed |= kind == "response.failed" || is_error(&event);
        match (self.provider, kind) {
            (Provider::Anthropic, "message_start") => {
                self.note(&event["message"]["usage"]);
                // The output so far, not a total.
                self.has_output = false;
            }
            (Provider::Anthropic, "message_delta") => self.note(&event["usage"]),
            (Provider::Anthropic, "message_stop") => self.done = true,
            (
                Provider::Openai,
                "response.completed" | "response.incomplete" | "response.failed",
            ) => {
                self.note(&event["response"]["usage"]);
                self.done = true;
            }
            // Chat chunks have no type.
            (Provider::Openai, "") => self.note(&event["usage"]),
            _ => {}
        }
    }

    /// Takes over the numbers in a usage object. Later ones replace earlier ones.
    fn note(&mut self, usage: &Value) {
        let (input, output, cache_write) = match self.provider {
            Provider::Anthropic => anthropic(usage),
            Provider::Openai => openai(usage),
        };
        if let Some(input) = input {
            // Totals only grow. A smaller one leaves out the cached part named earlier.
            self.seen.input = self.seen.input.max(input);
            self.seen.cache_write = self.seen.cache_write.max(cache_write);
            self.has_input = true;
        }
        if let Some(output) = output {
            self.seen.output = output;
            self.has_output = true;
        }
    }

    /// The usage, once the provider has named the final numbers.
    pub fn done(&self) -> Option<Usage> {
        let known = self.done && self.has_input && self.has_output;
        // A paid call can't have used nothing.
        (known && self.seen != Usage::default()).then_some(self.seen)
    }

    /// Whether the answer is an error so far. Of an answer that is no stream, only after [`end`](Self::end).
    pub(crate) fn failed(&self) -> bool {
        self.failed
    }

    /// Reads what is left when the answer is over. A second time changes nothing.
    pub(crate) fn end(&mut self) {
        if self.stream {
            // The last event may lack its empty line.
            self.line();
            self.line();
        } else if !self.too_long
            && let Ok(answer) = serde_json::from_slice::<Value>(&self.buffer)
        {
            self.failed |= is_error(&answer);
            self.note(&answer["usage"]);
            self.done = true;
        }
    }

    /// `None` when the answer broke off or named no usage.
    pub fn finish(mut self) -> Option<Usage> {
        self.end();
        self.done()
    }

    /// What to count for the call: its usage or, without one, the larger of the estimate and the
    /// numbers seen before the answer broke off. A stream brings about a token per event, which can
    /// be more than was estimated when the request set no limit.
    pub fn counted(mut self, estimate: &Usage) -> Usage {
        self.end();
        let streamed = Usage {
            output: self.events,
            ..Usage::default()
        };
        self.done()
            .unwrap_or_else(|| self.seen.max(streamed).max(*estimate))
    }
}

/// Good answers of the Responses API have the field too, as `null`.
fn is_error(answer: &Value) -> bool {
    !answer["error"].is_null()
}

/// Input, output and cache writes.
type Numbers = (Option<u64>, Option<u64>, u64);

fn anthropic(usage: &Value) -> Numbers {
    let read = |usage: &Value| {
        let written = usage["cache_creation_input_tokens"].as_u64().unwrap_or(0);
        let cached = usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
        let input = usage["input_tokens"].as_u64();
        (
            input.map(|input| input.saturating_add(cached).saturating_add(written)),
            usage["output_tokens"].as_u64(),
            written,
        )
    };
    let (input, output, written) = read(usage);
    // With compaction, each step is listed and the top level may leave some out.
    let steps = usage["iterations"].as_array().map(Vec::as_slice);
    let steps = steps.unwrap_or_default().iter().map(read);
    let sum = steps.fold((0u64, 0u64, 0u64), |sum, step| {
        (
            sum.0.saturating_add(step.0.unwrap_or(0)),
            sum.1.saturating_add(step.1.unwrap_or(0)),
            sum.2.saturating_add(step.2),
        )
    });
    (
        input.map(|n| n.max(sum.0)),
        output.map(|n| n.max(sum.1)),
        written.max(sum.2),
    )
}

/// Chat and embeddings say `prompt_tokens`, responses say `input_tokens`.
fn openai(usage: &Value) -> Numbers {
    let either = |a: &str, b: &str| usage[a].as_u64().or_else(|| usage[b].as_u64());
    let input = either("input_tokens", "prompt_tokens");
    let output = either("output_tokens", "completion_tokens");
    // Embeddings name only the input and the total.
    let rest = usage["total_tokens"]
        .as_u64()
        .zip(input)
        .map(|(total, input)| total.saturating_sub(input));
    let written = ["input_tokens_details", "prompt_tokens_details"]
        .iter()
        .find_map(|details| usage[details]["cache_write_tokens"].as_u64());
    (input, output.max(rest), written.unwrap_or(0))
}

/// Takes the usage event out of a chat stream whose client didn't ask for it.
///
/// Its `choices` are empty, and clients that read `choices[0]` of every event would crash.
#[derive(Debug, Default)]
pub struct HideUsage {
    event: Vec<u8>,
}

impl HideUsage {
    /// The events that are complete now, without the hidden one.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for part in chunk.split_inclusive(|byte| *byte == b'\n') {
            self.event.extend_from_slice(part);
            if self.event.ends_with(b"\n\n") || self.event.ends_with(b"\n\r\n") {
                let event = std::mem::take(&mut self.event);
                if !is_usage_event(&event) {
                    out.extend(event);
                }
            } else if self.event.len() > MAX_READ {
                out.append(&mut self.event);
            }
        }
        out
    }

    /// What is left when the stream ends in the middle of an event.
    pub fn finish(self) -> Vec<u8> {
        self.event
    }
}

fn is_usage_event(event: &[u8]) -> bool {
    let mut lines = event.split(|byte| *byte == b'\n');
    let Some(data) = lines.find_map(|line| line.strip_prefix(b"data:")) else {
        return false;
    };
    serde_json::from_slice::<Value>(data).is_ok_and(|data| {
        data["usage"].is_object() && data["choices"].as_array().is_some_and(Vec::is_empty)
    })
}
