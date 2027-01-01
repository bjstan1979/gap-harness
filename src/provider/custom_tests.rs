use super::*;
use crate::provider::types::{ImageAttachment, ToolCall};

fn config(providers: Value) -> Result<Config> {
    Config::parse(&json!({ "providers": providers }).to_string())
}

fn request(model: &str, effort: Option<&str>) -> ChatRequest {
    ChatRequest {
        session_id: "s".into(),
        prompt_cache_key: None,
        model: model.into(),
        system_prompt: String::new(),
        messages: vec![ChatMessage::user("hi")],
        tools: Vec::new(),
        tool_choice: crate::provider::types::ToolChoice::Auto,
        max_tokens: None,
        reasoning_effort: effort.map(str::to_owned),
    }
}

fn body(config: &Config, model: &str, effort: Option<&str>) -> Value {
    config
        .route(model)
        .unwrap()
        .body(request(model, effort))
        .unwrap()
}

fn answer(thinking: &str) -> ChatMessage {
    ChatMessage::Assistant {
        content: String::new(),
        thinking: thinking.into(),
        tool_calls: vec![ToolCall {
            id: "c".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        }],
        anthropic: None,
        responses: None,
    }
}

#[test]
fn routes_by_endpoint_and_keeps_slashes_in_model_ids() {
    let c = config(json!({
        "a": { "base_url": "http://a/v1/" },
        "router": { "base_url": "https://r/v1/chat/completions", "models": ["vendor/m", { "id": "n" }] },
    }))
    .unwrap();
    let route = c.route("router/vendor/m").unwrap();
    assert_eq!((route.name, route.id), ("router", "vendor/m"));
    assert_eq!(route.endpoint.base_url, "https://r/v1");
    assert_eq!(c.route("a/x").unwrap().endpoint.base_url, "http://a/v1");
    assert_eq!(body(&c, "router/vendor/m", None)["model"], "vendor/m");
    // An endpoint without a list cannot name a default model.
    assert_eq!(c.first_model().as_deref(), Some("router/vendor/m"));

    let unknown = c.route("nope/x").err().unwrap().to_string();
    assert!(
        unknown.contains("Unknown custom endpoint 'nope'") && unknown.contains("a, router"),
        "{unknown}"
    );
    for bad in ["", "plain", "a/", "/x"] {
        assert!(c.route(bad).is_err(), "{bad}");
    }
}

#[test]
fn effort_defaults_lists_and_mappings_shape_the_request() {
    let c = config(json!({
        "e": {
            "base_url": "http://e",
            "defaults": { "efforts": ["high", "off"] },
            "models": [
                "inherits",
                { "id": "fixed", "efforts": [] },
                { "id": "mapped", "efforts": {
                    "off": { "thinking": { "type": "disabled" } },
                    "low": null,
                    "max": "xhigh",
                    "high": { "thinking": { "type": "enabled", "budget_tokens": 9 } },
                } },
            ],
        },
        "plain": { "base_url": "http://p" },
    }))
    .unwrap();
    let levels = |m: &str| c.route(m).unwrap().levels();
    assert_eq!(levels("plain/x"), THINKING_LEVELS);
    assert_eq!(levels("e/inherits"), ["off", "high"]);
    assert_eq!(levels("e/fixed"), ["off"]);
    assert_eq!(levels("e/mapped"), ["off", "low", "high", "max"]);

    let sent = |m: &str, effort| {
        let b = body(&c, m, effort);
        (b["reasoning_effort"].clone(), b["thinking"].clone())
    };
    assert_eq!(sent("plain/x", None), (Value::Null, Value::Null));
    assert_eq!(sent("plain/x", Some("off")), (Value::Null, Value::Null));
    for level in ["minimal", "medium", "xhigh", "max"] {
        assert_eq!(sent("plain/x", Some(level)).0, level);
    }
    // A level saved before the configuration changed is moved to a valid one.
    assert_eq!(sent("e/inherits", Some("medium")).0, "high");
    assert_eq!(sent("e/fixed", Some("high")), (Value::Null, Value::Null));
    assert_eq!(
        sent("e/mapped", Some("off")).1,
        json!({ "type": "disabled" })
    );
    assert_eq!(sent("e/mapped", Some("low")).0, "low");
    assert_eq!(sent("e/mapped", Some("max")).0, "xhigh");
    assert_eq!(
        sent("e/mapped", Some("high")),
        (
            Value::Null,
            json!({ "type": "enabled", "budget_tokens": 9 })
        )
    );
}

#[test]
fn extra_body_merges_removes_and_yields_to_the_effort() {
    let c = config(json!({ "e": {
        "base_url": "http://e",
        "defaults": {
            "extra_body": { "stream_options": null, "chat_template_kwargs": { "a": 1, "enable_thinking": false } },
            "efforts": { "high": { "chat_template_kwargs": { "enable_thinking": true } } },
        },
        "models": [{ "id": "m", "extra_body": { "temperature": 0.5 } }],
    } }))
    .unwrap();
    let b = body(&c, "e/m", Some("high"));
    assert!(b.get("stream_options").is_none());
    assert_eq!(b["temperature"], 0.5);
    assert_eq!(
        b["chat_template_kwargs"],
        json!({ "a": 1, "enable_thinking": true })
    );
    assert_eq!(b["stream"], true);
}

#[test]
fn output_limit_is_sent_capped_and_named_as_configured() {
    let c = config(json!({ "e": { "base_url": "http://e", "models": [
        "free",
        { "id": "capped", "max_output_tokens": 8000 },
        { "id": "openai", "max_output_tokens": 50000, "max_tokens_field": "max_completion_tokens" },
    ] } }))
    .unwrap();
    let sent = |m: &str, wanted: Option<u32>| {
        let mut req = request(m, None);
        req.max_tokens = wanted;
        let b = c.route(m).unwrap().body(req).unwrap();
        (b["max_tokens"].clone(), b["max_completion_tokens"].clone())
    };
    assert_eq!(sent("e/free", None), (Value::Null, Value::Null));
    assert_eq!(sent("e/free", Some(16384)).0, 16384);
    assert_eq!(sent("e/capped", None).0, 8000);
    assert_eq!(sent("e/capped", Some(16384)).0, 8000);
    assert_eq!(sent("e/openai", Some(16384)), (Value::Null, json!(16384)));
}

#[test]
fn reasoning_is_replayed_without_gaps_when_the_endpoint_wants_it() {
    let c = config(json!({ "e": { "base_url": "http://e", "models": [
        "auto", { "id": "never", "replay_reasoning": false }, { "id": "always", "replay_reasoning": true },
    ] } }))
    .unwrap();
    let sent = |m: &str, history: &[&str]| {
        let mut req = request(m, None);
        req.messages.extend(history.iter().map(|t| answer(t)));
        let b = c.route(m).unwrap().body(req).unwrap();
        b["messages"].as_array().unwrap()[1..]
            .iter()
            .map(|m| {
                m.get("reasoning_content")
                    .map(|r| r.as_str().unwrap().to_owned())
            })
            .collect::<Vec<_>>()
    };
    let gap = Some("(reasoning not recorded)".to_owned());
    assert_eq!(sent("e/auto", &["why", ""]), [None, None]);
    assert_eq!(sent("e/never", &["why"]), [None]);
    assert_eq!(sent("e/always", &["why", ""]), [Some("why".into()), gap]);
}

#[test]
fn text_only_models_receive_a_note_instead_of_images() {
    let c = config(json!({ "e": { "base_url": "http://e", "models": ["sees", { "id": "blind", "vision": false }] } }))
        .unwrap();
    let sent = |m: &str| {
        let mut req = request(m, None);
        req.messages.push(ChatMessage::Tool {
            process: None,
            tool_call_id: "c".into(),
            tool_name: "read".into(),
            content: "Read image".into(),
            is_error: false,
            images: vec![ImageAttachment {
                mime_type: "image/png".into(),
                data: "AAAA".into(),
            }],
        });
        c.route(m).unwrap().body(req).unwrap()["messages"].to_string()
    };
    assert!(sent("e/sees").contains("image_url"));
    let blind = sent("e/blind");
    assert!(
        !blind.contains("image_url") && blind.contains("accepts text only"),
        "{blind}"
    );
}

#[test]
fn mistakes_in_the_file_are_named() {
    let ok = json!({ "base_url": "http://e" });
    let with = |key: &str, value: Value| {
        let mut e = ok.clone();
        e[key] = value;
        config(json!({ "e": e }))
            .map(|_| ())
            .map_err(|e| format!("{e:#}"))
    };
    assert!(config(json!({ "e": ok })).is_ok());
    for (key, value, expected) in [
        ("base_url", json!("e.example"), "must start with http"),
        ("api_keys", json!("x"), "unknown field `api_keys`"),
        (
            "models",
            json!(["a", { "id": "b", "effort": [] }]),
            "models[1]: unknown field `effort`",
        ),
        (
            "models",
            json!([{ "name": "x" }]),
            "models[0]: a model needs an id",
        ),
        (
            "models",
            json!([{ "id": "a", "efforts": ["turbo"] }]),
            "unknown effort level 'turbo'",
        ),
        (
            "models",
            json!([{ "id": "a", "max_tokens_field": "n" }]),
            "max_tokens_field must be",
        ),
        (
            "defaults",
            json!({ "extra_body": { "stream": false } }),
            "'stream' is set by gap-harness",
        ),
        (
            "defaults",
            json!({ "efforts": { "low": { "model": "x" } } }),
            "'model' is set by gap-harness",
        ),
        (
            "defaults",
            json!({ "context_window": 0 }),
            "context_window must be positive",
        ),
        (
            "headers",
            json!({ "bad header": "x" }),
            "invalid header name",
        ),
    ] {
        let error = with(key, value).unwrap_err();
        assert!(error.contains(expected), "{key}: {error}");
    }
    for name in ["codex", "custom", "a/b", "a b", ""] {
        assert!(config(json!({ name: ok })).is_err(), "{name}");
    }
    let both = json!({ "base_url": "http://e", "api_key": "k", "api_key_env": "K" });
    assert!(config(json!({ "e": both })).is_err());
}

#[test]
fn configured_headers_can_replace_the_bearer_token() {
    let c = config(json!({
        "key": { "base_url": "http://e", "api_key": " k1 ", "headers": { "X-Title": "t" } },
        "own": { "base_url": "http://e", "api_key": "k1", "headers": { "Authorization": "Token z" } },
        "none": { "base_url": "http://e" },
        "unset": { "base_url": "http://e", "api_key_env": "GAP_TEST_SURELY_UNSET" },
    }))
    .unwrap();
    let headers = |n: &str| c.endpoints[n].request_headers(n);
    let key = headers("key").unwrap();
    assert_eq!(
        (&key["authorization"], &key["x-title"]),
        (
            &HeaderValue::from_static("Bearer k1"),
            &HeaderValue::from_static("t")
        )
    );
    assert!(!format!("{key:?}").contains("k1"));
    assert_eq!(headers("own").unwrap()["authorization"], "Token z");
    assert!(headers("none").unwrap().is_empty());
    let unset = headers("unset").unwrap_err().to_string();
    assert!(
        unset.contains("GAP_TEST_SURELY_UNSET is not set"),
        "{unset}"
    );
}

#[test]
fn prompt_cache_key_defaults_to_session_id_and_can_opt_out() {
    let c = config(json!({
        "e": {
            "base_url": "http://e",
            "models": [
                { "id": "default_on" },
                { "id": "opt_out", "prompt_cache_key": false }
            ]
        }
    }))
    .unwrap();
    let mut req = request("e/default_on", None);
    req.session_id = "sess-42".into();
    let on_body = c.route("e/default_on").unwrap().body(req).unwrap();
    assert_eq!(on_body["prompt_cache_key"], "sess-42");

    let mut req2 = request("e/opt_out", None);
    req2.session_id = "sess-42".into();
    let off_body = c.route("e/opt_out").unwrap().body(req2).unwrap();
    assert!(off_body.get("prompt_cache_key").is_none());
}

#[test]
fn anthropic_protocol_sets_urls_headers_max_tokens_and_thinking() {
    let c = config(json!({
        "ds": {
            "protocol": "anthropic",
            "base_url": "https://api.deepseek.com/anthropic/",
            "api_key": "sk-ant-test",
            "models": [
                { "id": "deepseek-flash", "context_window": 1000000 }
            ]
        },
        "claude": {
            "protocol": "anthropic-messages",
            "base_url": "https://api.anthropic.com/v1/messages",
            "api_key": "sk-ant-2",
            "headers": { "anthropic-version": "2024-01-01" },
            "models": ["claude-sonnet"]
        }
    }))
    .unwrap();

    assert_eq!(
        c.endpoints["ds"].chat_url(),
        "https://api.deepseek.com/anthropic/v1/messages"
    );
    assert_eq!(
        c.endpoints["ds"].models_url(),
        "https://api.deepseek.com/anthropic/v1/models"
    );
    assert_eq!(
        c.endpoints["claude"].chat_url(),
        "https://api.anthropic.com/v1/messages"
    );

    let ds_headers = c.endpoints["ds"].request_headers("ds").unwrap();
    assert_eq!(ds_headers["x-api-key"], "sk-ant-test");
    assert_eq!(ds_headers["anthropic-version"], "2023-06-01");
    assert!(ds_headers.get("authorization").is_none());

    let claude_headers = c.endpoints["claude"].request_headers("claude").unwrap();
    assert_eq!(claude_headers["anthropic-version"], "2024-01-01");

    let mut req = request("ds/deepseek-flash", None);
    req.system_prompt = "sys".into();
    let default_body = c.route("ds/deepseek-flash").unwrap().body(req).unwrap();
    assert_eq!(default_body["model"], "deepseek-flash");
    assert_eq!(default_body["max_tokens"], 8192);
    assert_eq!(default_body["system"], "sys");
    assert!(default_body.get("prompt_cache_key").is_none());
    assert!(default_body.get("thinking").is_none());

    let high_body = body(&c, "ds/deepseek-flash", Some("high"));
    assert_eq!(
        high_body["thinking"],
        json!({ "type": "enabled", "budget_tokens": 16384 })
    );
    assert!(high_body["max_tokens"].as_u64().unwrap() > 16384);
}

#[test]
fn anthropic_capabilities_and_overrides() {
    let c=config(json!({
        "official":{"protocol":"anthropic","base_url":"https://api.anthropic.com",
          "models":["claude-opus-4-7","claude-sonnet-4-6","claude-haiku-4-5-20251001",
            {"id":"claude-opus-4-8","prompt_caching":false,"efforts":["high"]}]},
        "gateway":{"protocol":"anthropic","base_url":"https://api.anthropic.com.example",
          "models":[{"id":"alias","thinking_mode":"adaptive","prompt_caching":true,"efforts":{"high":"medium","low":null}},
            {"id":"small","max_output_tokens":1024},{"id":"limited","max_output_tokens":4096},
            {"id":"other","extra_body":{"cache_control":{"type":"ephemeral","ttl":"1h"}}}]}
    })).unwrap();
    let modern = body(&c, "official/claude-opus-4-7", Some("xhigh"));
    assert_eq!(modern["cache_control"], json!({"type":"ephemeral"}));
    assert_eq!(modern["thinking"], json!({"type":"adaptive"}));
    assert_eq!(modern["output_config"]["effort"], "xhigh");
    assert_eq!(modern["max_tokens"], 32768);
    let sonnet = body(&c, "official/claude-sonnet-4-6", Some("high"));
    assert_eq!(sonnet["thinking"]["type"], "adaptive");
    assert!(
        !c.route("official/claude-sonnet-4-6")
            .unwrap()
            .levels()
            .contains(&"xhigh".to_string())
    );
    let legacy = body(&c, "official/claude-haiku-4-5-20251001", Some("low"));
    assert_eq!(legacy["thinking"]["budget_tokens"], 2048);
    let list = body(&c, "official/claude-opus-4-8", Some("high"));
    assert_eq!(list["output_config"]["effort"], "high");
    assert!(list.get("reasoning_effort").is_none() && list.get("cache_control").is_none());
    let alias = body(&c, "gateway/alias", Some("high"));
    assert_eq!(alias["output_config"]["effort"], "medium");
    assert_eq!(alias["cache_control"]["type"], "ephemeral");
    assert_eq!(
        body(&c, "gateway/alias", Some("low"))["output_config"]["effort"],
        "low"
    );
    assert_eq!(
        body(&c, "gateway/other", None)["cache_control"]["ttl"],
        "1h"
    );
    let limited = body(&c, "gateway/limited", Some("high"));
    assert!(limited.get("cache_control").is_none());
    assert_eq!(limited["max_tokens"], 4096);
    assert_eq!(limited["thinking"]["budget_tokens"], 3072);
    let id = "gateway/small";
    assert!(
        c.route(id)
            .unwrap()
            .body(request(id, Some("high")))
            .is_err()
    );
}

#[test]
fn v5_opus_sonnet_and_fable_hide_off_and_clamp_off_to_low() {
    let c = config(json!({
        "a": {
            "protocol": "anthropic",
            "base_url": "https://api.anthropic.com",
            "models": [
                "claude-opus-5-5",
                "claude-opus-5-6",
                "claude-sonnet-5-5",
                "claude-sonnet-5-6",
                "claude-fable-5-2",
                "fable-5.2",
                "claude-opus-4-7",
            ]
        }
    }))
    .unwrap();
    for model in [
        "a/claude-opus-5-5",
        "a/claude-opus-5-6",
        "a/claude-sonnet-5-5",
        "a/claude-sonnet-5-6",
        "a/claude-fable-5-2",
        "a/fable-5.2",
    ] {
        let levels = c.route(model).unwrap().levels();
        assert!(!levels.contains(&"off".to_string()), "{model}: {levels:?}");
        assert!(levels.contains(&"low".to_string()), "{model}: {levels:?}");
        let req_off = body(&c, model, Some("off"));
        assert_eq!(req_off["thinking"], json!({"type": "adaptive"}), "{model}");
        assert_eq!(req_off["output_config"]["effort"], "low", "{model}");
    }
    // Earlier models still expose off and map it to disabled when requested.
    let older = c.route("a/claude-opus-4-7").unwrap().levels();
    assert!(older.contains(&"off".to_string()), "{older:?}");
    assert_eq!(
        body(&c, "a/claude-opus-4-7", Some("off"))["thinking"],
        json!({"type": "disabled"})
    );
}
