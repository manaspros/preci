//! What a request may cost, and what an answer says it did cost.
//!
//! Shapes: <https://platform.claude.com/docs/en/build-with-claude/streaming>,
//! <https://platform.claude.com/docs/en/api/messages/create> and
//! <https://github.com/openai/openai-openapi>.

use preci_core::config::Price;
use preci_llm::{
    CallFacts, HideUsage, Provider, Receipt, Refused, Usage, UsageReader, ask_for_usage, classify,
};
use serde_json::{Value, json};

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input,
        output,
        cache_write: 0,
    }
}

fn written(input: u64, output: u64, cache_write: u64) -> Usage {
    Usage {
        input,
        output,
        cache_write,
    }
}

/// Server-sent events, one per item.
fn events(items: &[Value]) -> String {
    items
        .iter()
        .map(|item| match item.as_str() {
            Some(text) => format!("data: {text}\n\n"),
            None => {
                let name = item["type"].as_str().unwrap_or("message");
                format!("event: {name}\ndata: {item}\n\n")
            }
        })
        .collect()
}

fn read(provider: Provider, stream: bool, text: &str) -> Option<Usage> {
    let mut reader = UsageReader::new(provider, stream);
    reader.push(text.as_bytes());
    reader.finish()
}

fn facts(provider: Provider, path: &str, body: &Value) -> CallFacts {
    classify(provider, "POST", path, body.to_string().as_bytes()).unwrap()
}

// ---- requests ----

#[test]
fn estimate_is_a_quarter_of_the_bytes_plus_the_output_limit() {
    let body = json!({"model": "m", "max_tokens": 50, "stream": true, "messages": []});
    let facts = facts(Provider::Anthropic, "/v1/messages?beta=true", &body);
    let bytes = body.to_string().len() as u64;
    assert_eq!(facts.model, "m");
    assert!(facts.stream);
    assert_eq!(facts.estimate, usage(bytes.div_ceil(4), 50));
}

#[test]
fn output_limit_is_read_from_every_shape() {
    let output = |path, body: Value| facts(Provider::Openai, path, &body).estimate.output;
    let chat = "/v1/chat/completions";
    assert_eq!(output(chat, json!({"model": "m", "max_tokens": 7})), 7);
    assert_eq!(
        output(chat, json!({"model": "m", "max_completion_tokens": 8})),
        8
    );
    // Every choice may use the whole limit.
    assert_eq!(
        output(chat, json!({"model": "m", "max_tokens": 7, "n": 3})),
        21
    );
    assert_eq!(output(chat, json!({"model": "m"})), 4096);
    assert_eq!(
        output(chat, json!({"model": "m", "max_tokens": null})),
        4096
    );
    assert_eq!(
        output(
            "/v1/responses",
            json!({"model": "m", "max_output_tokens": 9})
        ),
        9
    );
    assert_eq!(
        output("/v1/embeddings", json!({"model": "m", "input": "a"})),
        0
    );
}

#[test]
fn counting_and_listing_are_free() {
    let count = facts(
        Provider::Anthropic,
        "/v1/messages/count_tokens",
        &json!({"model": "m"}),
    );
    assert_eq!(count.estimate, Usage::default());
    for provider in [Provider::Anthropic, Provider::Openai] {
        let list = classify(provider, "GET", "/v1/models?limit=5", b"").unwrap();
        assert_eq!(list.estimate, Usage::default());
    }
}

#[test]
fn estimate_assumes_a_cache_write_where_one_can_happen() {
    let estimate = |provider, path, body| facts(provider, path, &body).estimate;
    let plain = json!({"model": "m", "messages": []});
    let marked =
        json!({"model": "m", "system": [{"text": "a", "cache_control": {"type": "ephemeral"}}]});
    let path = "/v1/messages";
    // Anthropic writes only where it is asked to, OpenAI by itself.
    assert_eq!(
        estimate(Provider::Anthropic, path, plain.clone()).cache_write,
        0
    );
    let marked = estimate(Provider::Anthropic, path, marked);
    assert_eq!(marked.cache_write, marked.input);
    for path in ["/v1/chat/completions", "/v1/responses"] {
        let automatic = estimate(Provider::Openai, path, plain.clone());
        assert_eq!(automatic.cache_write, automatic.input);
    }
    let embedding = json!({"model": "m", "input": "a"});
    assert_eq!(
        estimate(Provider::Openai, "/v1/embeddings", embedding).cache_write,
        0
    );
}

fn extra_cost(provider: Provider, path: &str, body: Value) -> Option<String> {
    facts(provider, path, &body).extra_cost
}

#[test]
fn anthropic_tools_with_their_own_cost_are_named() {
    let of = |tools: Value| {
        extra_cost(
            Provider::Anthropic,
            "/v1/messages",
            json!({"model": "m", "tools": tools}),
        )
    };
    let own = json!({"name": "web_search", "input_schema": {}});
    for kind in [
        "web_search_20260318",
        "code_execution_20260521",
        // Billed at another model's price.
        "advisor_20260301",
        "not_known_yet_20270101",
    ] {
        assert_eq!(of(json!([own, {"type": kind}])).as_deref(), Some(kind));
    }
    // A tool of the user's own may have any name.
    let mut free = vec![own, json!({"type": "custom", "name": "code_execution"})];
    for kind in [
        "bash_20250124",
        "text_editor_20250728",
        "computer_20250124",
        "computer_toolset_20260801",
        "browser_toolset_20260801",
        "memory_20250818",
        "wait_20261101",
        "web_fetch_20260318",
        "tool_search_tool_regex_20251119",
    ] {
        free.push(json!({"type": kind}));
    }
    assert_eq!(of(json!(free)), None);
    assert_eq!(of(Value::Null), None);
    let count = json!({"model": "m", "tools": [{"type": "web_search_20260318"}]});
    let path = "/v1/messages/count_tokens";
    assert_eq!(extra_cost(Provider::Anthropic, path, count), None);
}

#[test]
fn openai_tools_with_their_own_cost_are_named() {
    let of = |body| extra_cost(Provider::Openai, "/v1/responses", body);
    let paid = |tool: Value| of(json!({"model": "m", "tools": [{"type": "function"}, tool]}));
    for kind in [
        "web_search",
        "web_search_2025_08_26",
        "web_search_preview",
        "file_search",
        "code_interpreter",
        "image_generation",
        "shell",
        "not_known_yet",
    ] {
        assert_eq!(paid(json!({"type": kind})).as_deref(), Some(kind));
    }
    let hosted = json!({"type": "shell", "environment": {"type": "container_auto"}});
    assert_eq!(paid(hosted).as_deref(), Some("shell"));
    let local = json!({"type": "shell", "environment": {"type": "local"}});
    assert_eq!(paid(local), None);
    for kind in [
        "custom",
        "namespace",
        "apply_patch",
        "computer",
        "computer_use_preview",
        "mcp",
        "tool_search",
        "video_read",
    ] {
        assert_eq!(paid(json!({"type": kind})), None, "{kind}");
    }
    // Tools can also be added in the middle of the input.
    let item = json!({"type": "additional_tools", "tools": [{"type": "web_search"}]});
    let late = of(json!({"model": "m", "input": [{"role": "user"}, item]}));
    assert_eq!(late.as_deref(), Some("web_search"));
    // A stored prompt can bring tools that the request doesn't show.
    let stored = of(json!({"model": "m", "prompt": {"id": "pmpt_1"}}));
    assert_eq!(stored.as_deref(), Some("prompt"));
}

#[test]
fn chat_search_is_named() {
    let of = |body| extra_cost(Provider::Openai, "/v1/chat/completions", body);
    let option = of(json!({"model": "m", "web_search_options": {}}));
    assert_eq!(option.as_deref(), Some("web_search_options"));
    // These models search before every answer.
    let model = of(json!({"model": "gpt-5-search-api"}));
    assert_eq!(model.as_deref(), Some("gpt-5-search-api"));
    assert_eq!(of(json!({"model": "m", "web_search_options": null})), None);
    assert_eq!(
        of(json!({"model": "m", "tools": [{"type": "function"}]})),
        None
    );
}

#[test]
fn unsupported_path_names_the_supported_ones() {
    for (provider, method, path) in [
        (Provider::Openai, "POST", "/v1/batches"),
        (Provider::Openai, "POST", "/v1/messages"),
        (Provider::Anthropic, "GET", "/v1/messages"),
        (Provider::Anthropic, "POST", "/v1/messages/../batches"),
        (Provider::Anthropic, "POST", "/v1/messages/"),
        (Provider::Anthropic, "POST", "//elsewhere/v1/messages"),
        (Provider::Anthropic, "POST", "/v1/%6dessages"),
    ] {
        let refused = classify(provider, method, path, br#"{"model":"m"}"#).unwrap_err();
        assert!(matches!(refused, Refused::NotSupported(_)), "{path}");
        let text = refused.to_string();
        let supported = match provider {
            Provider::Anthropic => "/v1/messages, /v1/messages/count_tokens, /v1/models",
            Provider::Openai => "/v1/chat/completions, /v1/responses, /v1/embeddings, /v1/models",
        };
        assert!(text.contains(path) && text.contains(supported), "{text}");
    }
}

#[test]
fn what_cannot_be_estimated_is_refused() {
    for body in [&b"\x1f\x8b\x08 zipped"[..], b"[]", b""] {
        let refused = classify(Provider::Openai, "POST", "/v1/responses", body).unwrap_err();
        assert!(matches!(refused, Refused::NotSupported(_)));
    }
    // It answers at once without usage, and spends the tokens later.
    let body = br#"{"model":"m","background":true}"#;
    let refused = classify(Provider::Openai, "POST", "/v1/responses", body).unwrap_err();
    assert!(refused.to_string().contains("background"), "{refused}");
}

#[test]
fn refusal_text_has_no_control_characters() {
    let refused = classify(Provider::Openai, "POST", "/v1/\u{1b}[2J", b"{}").unwrap_err();
    assert!(!refused.to_string().contains('\u{1b}'));
    let refused = Refused::UnknownPrice(format!("\u{1b}[2J{}", "x".repeat(5000)));
    let text = refused.to_string();
    assert!(!text.contains('\u{1b}') && text.len() < 600, "{text}");
}

#[test]
fn openai_chat_stream_asks_for_usage() {
    let path = "/v1/chat/completions";
    let ask = |body: &str| ask_for_usage(Provider::Openai, path, body.as_bytes());
    let asked = |body: &str| -> Value {
        serde_json::from_slice(&ask(body).expect("the body should change")).unwrap()
    };
    let missing = asked(r#"{"model":"m","stream":true}"#);
    assert_eq!(missing["stream_options"], json!({"include_usage": true}));
    let off = asked(
        r#"{"model":"m","stream":true,"stream_options":{"include_usage":false,"include_obfuscation":false}}"#,
    );
    assert_eq!(
        off["stream_options"],
        json!({"include_usage": true, "include_obfuscation": false})
    );
    let null = asked(r#"{"model":"m","stream":true,"stream_options":null}"#);
    assert_eq!(null["stream_options"], json!({"include_usage": true}));

    assert!(ask(r#"{"stream":true,"stream_options":{"include_usage":true}}"#).is_none());
    assert!(ask(r#"{"model":"m"}"#).is_none());
    let stream = br#"{"stream":true}"#;
    assert!(ask_for_usage(Provider::Openai, "/v1/responses", stream).is_none());
    assert!(ask_for_usage(Provider::Anthropic, "/v1/messages", stream).is_none());
}

#[test]
fn asking_for_usage_leaves_the_rest_as_it_was() {
    // Key order in a schema and the spelling of a number can change a model's answer.
    let body = r#"{"z":{"b":1.0,"a":1e2},"stream":true,"model":"m"}"#;
    let new = ask_for_usage(Provider::Openai, "/v1/chat/completions", body.as_bytes()).unwrap();
    let new = String::from_utf8(new).unwrap();
    assert!(
        new.starts_with(r#"{"z":{"b":1.0,"a":1e2},"stream":true,"model":"m""#),
        "{new}"
    );
}

// ---- answers ----

fn message_start() -> Value {
    json!({"type": "message_start", "message": {"usage": {"input_tokens": 25, "output_tokens": 1}}})
}

fn message_delta(output: u64) -> Value {
    json!({"type": "message_delta", "delta": {}, "usage": {"output_tokens": output}})
}

#[test]
fn anthropic_stream_usage_is_cumulative() {
    let text = events(&[
        message_start(),
        json!({"type": "ping"}),
        message_delta(10),
        message_delta(15),
        json!({"type": "message_stop"}),
    ]);
    assert_eq!(read(Provider::Anthropic, true, &text), Some(usage(25, 15)));
}

#[test]
fn anthropic_stream_may_correct_the_input() {
    let mut last = message_delta(510);
    last["usage"]["input_tokens"] = json!(10_682);
    last["usage"]["cache_read_input_tokens"] = json!(8);
    let text = events(&[message_start(), last, json!({"type": "message_stop"})]);
    assert_eq!(
        read(Provider::Anthropic, true, &text),
        Some(usage(10_690, 510))
    );
}

#[test]
fn anthropic_cached_input_counts() {
    let body = json!({"type": "message", "usage": {
        "input_tokens": 10, "cache_creation_input_tokens": 200, "cache_read_input_tokens": 3000, "output_tokens": 5
    }});
    assert_eq!(
        read(Provider::Anthropic, false, &body.to_string()),
        Some(written(3210, 5, 200))
    );
    let nulls = json!({"usage": {
        "input_tokens": 10, "cache_creation_input_tokens": null, "cache_read_input_tokens": null, "output_tokens": 5
    }});
    assert_eq!(
        read(Provider::Anthropic, false, &nulls.to_string()),
        Some(usage(10, 5))
    );
}

#[test]
fn openai_cache_writes_are_read() {
    let chat = json!({"usage": {
        "prompt_tokens": 90, "prompt_tokens_details": {"cached_tokens": 10, "cache_write_tokens": 70},
        "completion_tokens": 5, "total_tokens": 95
    }});
    let responses = json!({"usage": {
        "input_tokens": 90, "input_tokens_details": {"cached_tokens": 10, "cache_write_tokens": 70},
        "output_tokens": 5, "total_tokens": 95
    }});
    for body in [chat, responses] {
        let used = read(Provider::Openai, false, &body.to_string());
        assert_eq!(used, Some(written(90, 5, 70)));
    }
}

#[test]
fn stream_keeps_cache_writes_that_later_events_leave_out() {
    let start = json!({"type": "message_start", "message": {"usage": {
        "input_tokens": 5, "cache_creation_input_tokens": 200, "cache_read_input_tokens": 30, "output_tokens": 1
    }}});
    let mut last = message_delta(15);
    last["usage"]["input_tokens"] = json!(5);
    let text = events(&[start, last, json!({"type": "message_stop"})]);
    assert_eq!(
        read(Provider::Anthropic, true, &text),
        Some(written(235, 15, 200))
    );
}

#[test]
fn openai_chat_usage_is_read() {
    let body = json!({"usage": {"prompt_tokens": 9, "completion_tokens": 12, "total_tokens": 21}});
    assert_eq!(
        read(Provider::Openai, false, &body.to_string()),
        Some(usage(9, 12))
    );
    let text = events(&[
        json!({"choices": [{"delta": {"content": "hi"}}], "usage": null}),
        json!({"choices": [], "usage": {"prompt_tokens": 9, "completion_tokens": 12, "total_tokens": 21}}),
        json!("[DONE]"),
    ]);
    assert_eq!(read(Provider::Openai, true, &text), Some(usage(9, 12)));
}

#[test]
fn openai_responses_usage_is_read() {
    let used = json!({"input_tokens": 36, "input_tokens_details": {"cached_tokens": 30}, "output_tokens": 87, "total_tokens": 123});
    let body = json!({"object": "response", "usage": used});
    assert_eq!(
        read(Provider::Openai, false, &body.to_string()),
        Some(usage(36, 87))
    );
    for last in [
        "response.completed",
        "response.incomplete",
        "response.failed",
    ] {
        let text = events(&[
            json!({"type": "response.created", "response": {"usage": null}}),
            json!({"type": last, "response": {"usage": used}}),
        ]);
        assert_eq!(read(Provider::Openai, true, &text), Some(usage(36, 87)));
    }
}

#[test]
fn openai_embeddings_usage_is_read() {
    let body = json!({"data": [], "usage": {"prompt_tokens": 8, "total_tokens": 8}});
    assert_eq!(
        read(Provider::Openai, false, &body.to_string()),
        Some(usage(8, 0))
    );
}

#[test]
fn usage_split_across_chunks_is_read() {
    let anthropic = events(&[
        message_start(),
        json!({"type": "content_block_delta", "delta": {"text": "gr\u{fc}n \u{1f7e2}"}}),
        message_delta(15),
        json!({"type": "message_stop"}),
    ]);
    // Both line endings are allowed in an event stream.
    for text in [anthropic.clone(), anthropic.replace('\n', "\r\n")] {
        for size in [1, 2, 7, 64] {
            let mut reader = UsageReader::new(Provider::Anthropic, true);
            for chunk in text.as_bytes().chunks(size) {
                reader.push(chunk);
            }
            assert_eq!(reader.finish(), Some(usage(25, 15)), "chunks of {size}");
        }
    }
    let body = json!({"usage": {"input_tokens": 1, "output_tokens": 2}}).to_string();
    let mut reader = UsageReader::new(Provider::Anthropic, false);
    for byte in body.as_bytes() {
        reader.push(std::slice::from_ref(byte));
    }
    assert_eq!(reader.finish(), Some(usage(1, 2)));
}

#[test]
fn unfinished_or_unreadable_answers_have_no_usage() {
    let cut = events(&[message_start(), message_delta(10)]);
    let failed = events(&[
        message_start(),
        json!({"type": "error", "error": {"type": "overloaded_error"}}),
    ]);
    let silent = events(&[message_start(), json!({"type": "message_stop"})]);
    for text in [cut.as_str(), &failed, &silent, "", "not an event stream"] {
        assert_eq!(read(Provider::Anthropic, true, text), None, "{text}");
    }
    let no_usage = events(&[json!({"choices": []}), json!("[DONE]")]);
    assert_eq!(read(Provider::Openai, true, &no_usage), None);
    for body in [
        "",
        "<html>",
        "{}",
        r#"{"usage":null}"#,
        r#"{"usage":{"input_tokens":3}}"#,
    ] {
        assert_eq!(read(Provider::Anthropic, false, body), None, "{body}");
    }
    // A paid call can't have used nothing, so a gateway that says so didn't measure it.
    let zero = r#"{"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}}"#;
    assert_eq!(read(Provider::Openai, false, zero), None);
}

#[test]
fn usage_quoted_in_an_answer_is_not_usage() {
    let quoted = r#"{"usage":{"input_tokens":1,"output_tokens":1}} [DONE] message_stop"#;
    let text = events(&[
        message_start(),
        json!({"type": "content_block_delta", "delta": {"text": quoted}}),
    ]);
    assert_eq!(read(Provider::Anthropic, true, &text), None);
}

#[test]
fn unfinished_answer_counts_the_larger_of_estimate_and_what_was_seen() {
    let counted = |text: &str, estimate| {
        let mut reader = UsageReader::new(Provider::Anthropic, true);
        reader.push(text.as_bytes());
        reader.counted(&estimate)
    };
    let cut = events(&[message_start(), message_delta(900)]);
    assert_eq!(counted(&cut, usage(10, 50)), usage(25, 900));
    assert_eq!(counted(&cut, usage(100, 1000)), usage(100, 1000));
    let whole = cut + &events(&[json!({"type": "message_stop"})]);
    assert_eq!(counted(&whole, usage(100, 1000)), usage(25, 900));
}

#[test]
fn unfinished_stream_counts_at_least_a_token_per_event() {
    // Without an output limit, an answer can be far longer than the estimate.
    let mut reader = UsageReader::new(Provider::Openai, true);
    let chunk = events(&[json!({"choices": [{"delta": {"content": "a"}}], "usage": null})]);
    for _ in 0..5000 {
        reader.push(chunk.as_bytes());
    }
    assert_eq!(reader.counted(&usage(10, 4096)), usage(10, 5000));
}

#[test]
fn asked_for_usage_is_hidden_from_the_client() {
    let text = json!({"choices": [{"delta": {"content": "hi"}}], "usage": null});
    let last = json!({"choices": [], "usage": {"prompt_tokens": 9, "completion_tokens": 12}});
    let all = events(&[text.clone(), last, json!("[DONE]")]);
    let wanted = events(&[text, json!("[DONE]")]);
    for ending in ["\n", "\r\n"] {
        let (all, wanted) = (all.replace('\n', ending), wanted.replace('\n', ending));
        for size in [1, 5, 4096] {
            let mut hide = HideUsage::default();
            let mut seen = Vec::new();
            for chunk in all.as_bytes().chunks(size) {
                seen.extend(hide.push(chunk));
            }
            seen.extend(hide.finish());
            assert_eq!(String::from_utf8(seen).unwrap(), wanted);
        }
    }
}

#[test]
fn receipt_holds_a_hash_and_not_the_request() {
    let body = br#"{"model":"m","messages":["secret prompt"]}"#;
    let facts = classify(Provider::Anthropic, "POST", "/v1/messages", body).unwrap();
    let price = Price {
        input: 1_000_000,
        output: 1_000_000,
        cache_write: None,
    };
    let receipt = |id: &str| {
        let used = written(100, 2, 40);
        Receipt::new(id.into(), &facts, body, used, Some(&price), 5)
    };
    let stored = serde_json::to_value(receipt("a")).unwrap();
    assert_eq!(stored["provider"], "anthropic");
    assert_eq!(stored["request_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(stored["cached"], false);
    assert_eq!(stored["usage"]["cache_write"], 40);
    assert_eq!(stored["micro_usd"], 60 + 80 + 2);
    assert!(!stored.to_string().contains("secret prompt"));
    let back: Receipt = serde_json::from_value(stored).unwrap();
    assert_eq!(back, receipt("a"));
}

#[test]
fn receipt_never_shows_a_price_that_is_too_low() {
    let price = Price {
        input: 1_000_000,
        output: 1_000_000,
        cache_write: None,
    };
    let body = br#"{"model":"m","tools":[{"type":"web_search_20260318"}]}"#;
    let search = classify(Provider::Anthropic, "POST", "/v1/messages", body).unwrap();
    let receipt = Receipt::new("a".into(), &search, body, usage(1, 2), Some(&price), 5);
    assert_eq!((receipt.usage, receipt.micro_usd), (usage(1, 2), None));

    let body = br#"{"model":"m"}"#;
    let plain = classify(Provider::Anthropic, "POST", "/v1/messages", body).unwrap();
    let receipt = |price| Receipt::new("a".into(), &plain, body, usage(1, 2), price, 5);
    assert_eq!(receipt(Some(&price)).micro_usd, Some(3));
    assert_eq!(receipt(None).micro_usd, None);
}

#[test]
fn dearer_tiers_and_regions_cost_extra() {
    let of = |provider, path, name: &str, value: Value| {
        let mut body = json!({"model": "m", "max_tokens": 5, "messages": []});
        body[name] = value;
        extra_cost(provider, path, body)
    };
    let messages = "/v1/messages";
    let extra = |name, value: &str| of(Provider::Anthropic, messages, name, json!(value));
    assert_eq!(extra("speed", "fast").unwrap(), "speed: fast");
    assert_eq!(extra("inference_geo", "us").unwrap(), "inference_geo: us");
    assert!(extra("service_tier", "priority").is_some());
    for (name, value) in [
        ("speed", "standard"),
        ("inference_geo", "global"),
        ("service_tier", "auto"),
        ("service_tier", "standard_only"),
    ] {
        assert_eq!(extra(name, value), None, "{name}: {value}");
    }
    for name in ["speed", "inference_geo", "service_tier"] {
        assert_eq!(of(Provider::Anthropic, messages, name, Value::Null), None);
        assert!(of(Provider::Anthropic, messages, name, json!(["fast"])).is_some());
    }
    for path in ["/v1/chat/completions", "/v1/responses"] {
        let tier = |value: &str| of(Provider::Openai, path, "service_tier", json!(value));
        for value in ["priority", "fast", "ultrafast", "scale", "new"] {
            assert!(tier(value).is_some(), "{path} {value}");
        }
        for value in ["auto", "default", "flex"] {
            assert_eq!(tier(value), None, "{path} {value}");
        }
    }
}
