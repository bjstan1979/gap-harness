//! User-defined endpoints speaking OpenAI Chat Completions or Anthropic Messages.
//!
//! `~/.gap-harness/providers.json` names the endpoints; a model is addressed as
//! `<endpoint>/<model>`. The file is read again for every request, so an edit
//! takes effect without a restart.
use crate::model_default::{THINKING_LEVELS, clamp_to};
use crate::provider::anthropic_wire::{
    DEFAULT_ANTHROPIC_MAX_TOKENS, DEFAULT_ANTHROPIC_VERSION, anthropic_prefix_hash,
    build_anthropic_messages_body, parse_anthropic_sse_stream,
};
use crate::provider::chat_wire::{build_openai_completions_body, parse_openai_sse_stream};
use crate::provider::types::{ChatMessage, ChatRequest, ModelInfo, ProviderKind, StreamEvent};
use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::mpsc;

/// The harness depends on these; overriding them would break the conversation.
const RESERVED_FIELDS: [&str; 4] = ["model", "messages", "stream", "tools"];
const DEFAULT_MAX_OUTPUT_TOKENS: usize = 32_000;

type Fields = Map<String, Value>;

#[derive(Debug, Default)]
pub struct Config {
    endpoints: BTreeMap<String, Endpoint>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    providers: BTreeMap<String, RawEndpoint>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Protocol {
    #[default]
    #[serde(alias = "openai-completions", alias = "chat")]
    OpenAi,
    #[serde(alias = "anthropic-messages")]
    Anthropic,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEndpoint {
    base_url: String,
    #[serde(default)]
    protocol: Protocol,
    api_key: Option<String>,
    api_key_env: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    defaults: ModelSpec,
    models: Option<Vec<Value>>,
}

#[derive(Debug, Clone)]
struct Endpoint {
    base_url: String,
    protocol: Protocol,
    api_key: Option<String>,
    api_key_env: Option<String>,
    headers: BTreeMap<String, String>,
    defaults: ModelSpec,
    /// `None` asks the endpoint itself.
    models: Option<Vec<ModelSpec>>,
}

/// One model, or the `defaults` of an endpoint, which have no `id`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ModelSpec {
    id: String,
    name: Option<String>,
    context_window: Option<usize>,
    max_output_tokens: Option<u32>,
    max_tokens_field: Option<String>,
    efforts: Option<Efforts>,
    vision: Option<bool>,
    replay_reasoning: Option<bool>,
    prompt_cache_key: Option<bool>,
    prompt_caching: Option<bool>,
    thinking_mode: Option<ThinkingMode>,
    extra_body: Option<Fields>,
}

/// What each thinking level adds to the request, in canonical order.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(try_from = "Value")]
struct Efforts(Vec<(String, Effort)>);

#[derive(Debug, Clone, PartialEq)]
enum Effort {
    Level(String),
    Patch(Fields),
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum ThinkingMode {
    Adaptive,
    Budget,
}

struct AnthropicProfile {
    adaptive: bool,
    xhigh: bool,
    allow_off: bool,
    output: u32,
}

fn anthropic_profile(id: &str) -> AnthropicProfile {
    let normalized = id.to_ascii_lowercase().replace('.', "-");
    let name = normalized.rsplit('/').next().unwrap_or("");
    let tokens: Vec<&str> = name.split('-').collect();
    let (recognized, family, rest) = match tokens.as_slice() {
        ["claude", family, rest @ ..] => (true, *family, rest),
        [family @ ("opus" | "sonnet" | "haiku" | "fable"), rest @ ..] => (true, *family, rest),
        _ => (false, "", &[][..]),
    };
    let major = rest
        .first()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    let minor = rest
        .get(1)
        .filter(|v| v.len() <= 2)
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    let modern = recognized && (major >= 5 || (major == 4 && minor >= 7));
    let adaptive =
        modern || (recognized && matches!(family, "opus" | "sonnet") && (major, minor) == (4, 6));
    let v5_no_off = recognized
        && major >= 5
        && (family == "fable"
            || (matches!(family, "opus" | "sonnet") && (major > 5 || minor >= 5)));
    let output = if adaptive {
        32_768
    } else if recognized && major == 4 {
        16_384
    } else {
        DEFAULT_ANTHROPIC_MAX_TOKENS
    };
    AnthropicProfile {
        adaptive,
        xhigh: modern,
        allow_off: !v5_no_off,
        output,
    }
}

impl TryFrom<Value> for Efforts {
    type Error = anyhow::Error;

    /// Resolve level names only once the route and protocol are known.
    fn try_from(value: Value) -> Result<Self> {
        let mut given: BTreeMap<String, Effort> = BTreeMap::new();
        match value {
            Value::Array(levels) => {
                for level in levels {
                    let level = level
                        .as_str()
                        .context("efforts must be level names")?
                        .to_owned();
                    let fields = Effort::Level(level.clone());
                    given.insert(level, fields);
                }
            }
            Value::Object(map) => {
                for (level, spec) in map {
                    let fields = match spec {
                        Value::Object(fields) => {
                            check_fields(&fields)?;
                            Effort::Patch(fields)
                        }
                        Value::String(name) => Effort::Level(name),
                        Value::Null => Effort::Level(level.clone()),
                        _ => bail!("effort '{level}' must be a string, an object or null"),
                    };
                    given.insert(level, fields);
                }
            }
            _ => bail!("efforts must be a list of levels or an object"),
        }
        if let Some(bad) = given
            .keys()
            .find(|l| !THINKING_LEVELS.contains(&l.as_str()))
        {
            bail!(
                "unknown effort level '{bad}'; use {}",
                THINKING_LEVELS.join(", ")
            );
        }
        Ok(Self(
            THINKING_LEVELS
                .iter()
                .filter_map(|&l| given.remove_entry(l))
                .collect(),
        ))
    }
}

fn effort_fields(level: &str) -> Fields {
    if level == "off" {
        return Fields::new();
    }
    Fields::from_iter([("reasoning_effort".into(), json!(level))])
}

fn anthropic_effort_fields(level: &str, adaptive: bool, xhigh: bool, allow_off: bool) -> Fields {
    let effective = if level == "off" && !allow_off {
        "low"
    } else {
        level
    };
    if adaptive && effective != "off" {
        let effort = match effective {
            "minimal" => "low",
            "xhigh" if !xhigh => "high",
            v => v,
        };
        return Fields::from_iter([
            (
                "thinking".into(),
                json!({"type":"adaptive","budget_tokens":null}),
            ),
            ("output_config".into(), json!({"effort":effort})),
        ]);
    }
    let thinking = match effective {
        "off" => json!({ "type": "disabled" }),
        "minimal" | "low" => json!({ "type": "enabled", "budget_tokens": 2048 }),
        "medium" => json!({ "type": "enabled", "budget_tokens": 8192 }),
        "high" => json!({ "type": "enabled", "budget_tokens": 16384 }),
        "xhigh" | "max" => json!({ "type": "enabled", "budget_tokens": 32768 }),
        _ => return Fields::new(),
    };
    Fields::from_iter([("thinking".into(), thinking)])
}

fn check_fields(fields: &Fields) -> Result<()> {
    match RESERVED_FIELDS.iter().find(|f| fields.contains_key(**f)) {
        Some(field) => bail!("'{field}' is set by gap-harness and cannot be overridden"),
        None => Ok(()),
    }
}

fn check_spec(spec: &ModelSpec) -> Result<()> {
    if let Some(fields) = &spec.extra_body {
        check_fields(fields)?;
    }
    if let Some(field) = &spec.max_tokens_field {
        ensure!(
            matches!(field.as_str(), "max_tokens" | "max_completion_tokens"),
            "max_tokens_field must be max_tokens or max_completion_tokens"
        );
    }
    ensure!(
        spec.context_window != Some(0),
        "context_window must be positive"
    );
    ensure!(
        spec.max_output_tokens != Some(0),
        "max_output_tokens must be positive"
    );
    Ok(())
}

pub fn config_path() -> Result<PathBuf> {
    crate::config::ConfigFile::PROVIDERS
        .path()
        .context("Home directory unavailable")
}

impl Config {
    /// A missing file is an empty configuration.
    pub fn load() -> Result<Self> {
        let path = config_path()?;
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(anyhow!("Cannot read {}: {e}", path.display())),
        };
        Self::parse(&text).map_err(|e| anyhow!("Invalid {}: {e:#}", path.display()))
    }

    fn parse(text: &str) -> Result<Self> {
        let raw: RawConfig = serde_json::from_str(text)?;
        let mut endpoints = BTreeMap::new();
        for (name, raw) in raw.providers {
            let endpoint =
                Endpoint::from_raw(&name, raw).with_context(|| format!("provider '{name}'"))?;
            endpoints.insert(name, endpoint);
        }
        Ok(Self { endpoints })
    }

    pub fn is_empty(&self) -> bool {
        self.endpoints.is_empty()
    }

    /// Whether the endpoint of a model is still configured.
    pub fn knows(&self, model: &str) -> bool {
        self.route(model).is_ok()
    }

    /// The first model named in the file.
    pub fn first_model(&self) -> Option<String> {
        self.endpoints.iter().find_map(|(name, e)| {
            let first = e.models.as_ref()?.first()?;
            Some(format!("{name}/{}", first.id))
        })
    }

    fn route<'a>(&'a self, model: &'a str) -> Result<Route<'a>> {
        let (name, id) = model
            .trim()
            .split_once('/')
            .filter(|(name, id)| !name.is_empty() && !id.is_empty())
            .ok_or_else(|| {
                anyhow!("'{model}' is not a custom model; use <endpoint>/<model> or pick one with /model")
            })?;
        let endpoint = self.endpoints.get(name).ok_or_else(|| {
            let known: Vec<&str> = self.endpoints.keys().map(String::as_str).collect();
            anyhow!(
                "Unknown custom endpoint '{name}'. Configured: {}",
                if known.is_empty() {
                    "none".into()
                } else {
                    known.join(", ")
                }
            )
        })?;
        let spec = endpoint
            .models
            .iter()
            .flatten()
            .find(|m| m.id == id)
            .cloned()
            .unwrap_or_default();
        Ok(Route {
            name,
            id,
            endpoint,
            spec,
        })
    }
}

impl Endpoint {
    fn from_raw(name: &str, raw: RawEndpoint) -> Result<Self> {
        ensure!(
            !name.is_empty() && !name.contains('/') && !name.contains(char::is_whitespace),
            "the name must not be empty or contain '/' or spaces"
        );
        ensure!(
            !matches!(name, "custom" | "codex" | "codebuddy"),
            "this name belongs to a built-in provider"
        );
        let base_url = raw.base_url.trim().trim_end_matches('/');
        let base_url = match raw.protocol {
            Protocol::OpenAi => base_url
                .strip_suffix("/chat/completions")
                .unwrap_or(base_url),
            Protocol::Anthropic => base_url
                .strip_suffix("/v1/messages")
                .or_else(|| base_url.strip_suffix("/messages"))
                .unwrap_or(base_url),
        }
        .to_owned();
        ensure!(
            base_url.starts_with("http://") || base_url.starts_with("https://"),
            "base_url must start with http:// or https://"
        );
        ensure!(
            raw.api_key.is_none() || raw.api_key_env.is_none(),
            "use either api_key or api_key_env"
        );
        ensure!(
            raw.defaults.id.is_empty(),
            "defaults apply to every model and take no id"
        );
        check_spec(&raw.defaults).context("defaults")?;
        let models = raw
            .models
            .map(|list| {
                list.into_iter()
                    .enumerate()
                    .map(|(i, value)| parse_model(value).with_context(|| format!("models[{i}]")))
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()?;
        let endpoint = Self {
            base_url,
            protocol: raw.protocol,
            api_key: raw.api_key,
            api_key_env: raw.api_key_env,
            headers: raw.headers,
            defaults: raw.defaults,
            models,
        };
        endpoint.extra_headers()?;
        Ok(endpoint)
    }

    fn chat_url(&self) -> String {
        match self.protocol {
            Protocol::OpenAi => format!("{}/chat/completions", self.base_url),
            Protocol::Anthropic => {
                if self.base_url.ends_with("/v1") {
                    format!("{}/messages", self.base_url)
                } else {
                    format!("{}/v1/messages", self.base_url)
                }
            }
        }
    }

    fn models_url(&self) -> String {
        match self.protocol {
            Protocol::OpenAi => format!("{}/models", self.base_url),
            Protocol::Anthropic => {
                if self.base_url.ends_with("/v1") {
                    format!("{}/models", self.base_url)
                } else {
                    format!("{}/v1/models", self.base_url)
                }
            }
        }
    }

    fn extra_headers(&self) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        for (name, value) in &self.headers {
            headers.insert(
                HeaderName::from_bytes(name.as_bytes())
                    .map_err(|_| anyhow!("invalid header name '{name}'"))?,
                HeaderValue::from_str(value)
                    .map_err(|_| anyhow!("invalid value for header '{name}'"))?,
            );
        }
        Ok(headers)
    }

    /// Configured headers come last, so that they can replace `Authorization`.
    fn request_headers(&self, name: &str) -> Result<HeaderMap> {
        let key = match &self.api_key_env {
            Some(var) => Some(
                std::env::var(var)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .ok_or_else(|| anyhow!("{name}: environment variable {var} is not set"))?,
            ),
            None => self.api_key.clone(),
        };
        let mut headers = HeaderMap::new();
        match self.protocol {
            Protocol::OpenAi => {
                if let Some(key) = key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
                    let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
                        .map_err(|_| anyhow!("{name}: the API key contains invalid characters"))?;
                    value.set_sensitive(true);
                    headers.insert(AUTHORIZATION, value);
                }
            }
            Protocol::Anthropic => {
                headers.insert(
                    HeaderName::from_static("anthropic-version"),
                    HeaderValue::from_static(DEFAULT_ANTHROPIC_VERSION),
                );
                if let Some(key) = key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
                    let mut value = HeaderValue::from_str(key)
                        .map_err(|_| anyhow!("{name}: the API key contains invalid characters"))?;
                    value.set_sensitive(true);
                    headers.insert(HeaderName::from_static("x-api-key"), value);
                }
            }
        }
        headers.extend(self.extra_headers()?);
        Ok(headers)
    }

    fn info(&self, name: &str, spec: &ModelSpec, discovered_window: Option<usize>) -> ModelInfo {
        let route = Route {
            name,
            id: &spec.id,
            endpoint: self,
            spec: spec.clone(),
        };
        ModelInfo {
            id: format!("{name}/{}", spec.id),
            name: spec.name.clone().unwrap_or_else(|| spec.id.clone()),
            provider: ProviderKind::Custom,
            context_window: spec
                .context_window
                .or(discovered_window)
                .or(self.defaults.context_window)
                .unwrap_or_else(|| ProviderKind::Custom.default_context_window()),
            max_output_tokens: route.pick(|s| s.max_output_tokens).map_or_else(
                || {
                    if self.protocol == Protocol::Anthropic {
                        anthropic_profile(route.id).output as usize
                    } else {
                        DEFAULT_MAX_OUTPUT_TOKENS
                    }
                },
                |n| n as usize,
            ),
            supports_reasoning: route.levels().len() > 1,
        }
    }
}

fn parse_model(value: Value) -> Result<ModelSpec> {
    let spec = match value {
        Value::String(id) => ModelSpec {
            id,
            ..ModelSpec::default()
        },
        other => serde_json::from_value(other)?,
    };
    ensure!(!spec.id.trim().is_empty(), "a model needs an id");
    check_spec(&spec)?;
    Ok(spec)
}

/// Where a model is served and how it wants to be asked.
struct Route<'a> {
    name: &'a str,
    id: &'a str,
    endpoint: &'a Endpoint,
    spec: ModelSpec,
}

impl Route<'_> {
    fn pick<T>(&self, get: impl Fn(&ModelSpec) -> Option<T>) -> Option<T> {
        get(&self.spec).or_else(|| get(&self.endpoint.defaults))
    }

    fn efforts(&self) -> Vec<(String, Fields)> {
        let profile = anthropic_profile(self.id);
        let adaptive = self
            .pick(|s| s.thinking_mode)
            .map_or(profile.adaptive, |t| t == ThinkingMode::Adaptive);
        let anthropic = self.endpoint.protocol == Protocol::Anthropic;
        let entries = self
            .pick(|s| s.efforts.clone())
            .map(|e| e.0)
            .unwrap_or_else(|| {
                THINKING_LEVELS
                    .iter()
                    .copied()
                    .filter(|l| {
                        !(anthropic
                            && ((*l == "off" && !profile.allow_off)
                                || (adaptive
                                    && (*l == "minimal" || (*l == "xhigh" && !profile.xhigh)))))
                    })
                    .map(|l| (l.to_owned(), Effort::Level(l.to_owned())))
                    .collect()
            });
        entries
            .into_iter()
            .map(|(l, e)| {
                let fields = match e {
                    Effort::Patch(p) => p,
                    Effort::Level(v) if anthropic => {
                        anthropic_effort_fields(&v, adaptive, profile.xhigh, profile.allow_off)
                    }
                    Effort::Level(v) => effort_fields(&v),
                };
                (l, fields)
            })
            .collect()
    }

    fn levels(&self) -> Vec<String> {
        let levels: Vec<String> = self.efforts().into_iter().map(|(l, _)| l).collect();
        if levels.is_empty() {
            vec!["off".into()]
        } else {
            levels
        }
    }

    fn body(&self, mut req: ChatRequest) -> Result<Value> {
        let replay = self.pick(|s| s.replay_reasoning).unwrap_or(false);
        if self.pick(|s| s.vision) == Some(false) {
            drop_images(&mut req.messages);
        }
        let limit = self.pick(|s| s.max_output_tokens);
        let max_tokens = match (req.max_tokens.take(), limit) {
            (Some(wanted), Some(limit)) => Some(wanted.min(limit)),
            (wanted, limit) => wanted.or(limit),
        };
        let effort = req.reasoning_effort.take();

        let mut body = match self.endpoint.protocol {
            Protocol::OpenAi => {
                req.model = self.id.to_owned();
                let mut body = build_openai_completions_body(&req, replay);
                let cache_key = req.effective_prompt_cache_key().trim();
                if self.pick(|s| s.prompt_cache_key).unwrap_or(true) && !cache_key.is_empty() {
                    body["prompt_cache_key"] = json!(cache_key);
                }
                if let Some(n) = max_tokens {
                    let field = self.pick(|s| s.max_tokens_field.clone());
                    body[field.as_deref().unwrap_or("max_tokens")] = json!(n);
                }
                body
            }
            Protocol::Anthropic => {
                let effective_max = max_tokens.unwrap_or_else(|| anthropic_profile(self.id).output);
                let mut body = build_anthropic_messages_body(&req, effective_max, replay);
                body["model"] = json!(self.id);
                let automatic = self.pick(|s| s.prompt_caching).unwrap_or_else(|| {
                    reqwest::Url::parse(&self.endpoint.base_url).is_ok_and(|u| {
                        u.scheme() == "https" && u.host_str() == Some("api.anthropic.com")
                    })
                });
                if automatic {
                    body["cache_control"] = json!({"type":"ephemeral"});
                }
                body
            }
        };
        for spec in [&self.endpoint.defaults, &self.spec] {
            if let Some(fields) = &spec.extra_body {
                merge_patch(&mut body, fields);
            }
        }
        if let Some(effort) = effort
            .as_deref()
            .map(str::trim)
            .filter(|e| !matches!(*e, "" | "default"))
        {
            let level = clamp_to(&self.levels(), effort);
            if let Some((_, fields)) = self.efforts().iter().find(|(l, _)| *l == level) {
                merge_patch(&mut body, fields);
            }
        }
        if self.endpoint.protocol == Protocol::Anthropic {
            let mut max = body["max_tokens"]
                .as_u64()
                .filter(|n| *n > 0)
                .context("Anthropic max_tokens must be positive")?;
            if let Some(cap) = max_tokens {
                max = max.min(cap as u64);
            }
            let thinking = &body["thinking"];
            if thinking["type"] == "enabled" {
                let budget = thinking["budget_tokens"]
                    .as_u64()
                    .filter(|n| *n >= 1024)
                    .context("Anthropic budget_tokens must be at least 1024")?;
                if max <= budget
                    && max_tokens.is_none()
                    && ![&self.endpoint.defaults, &self.spec].iter().any(|s| {
                        s.extra_body
                            .as_ref()
                            .is_some_and(|f| f.contains_key("max_tokens"))
                    })
                {
                    max = budget
                        .checked_add(4096)
                        .context("thinking budget too large")?;
                }
                ensure!(
                    max > 1024,
                    "Anthropic max_tokens must exceed 1024 for budget thinking"
                );
                if max <= budget {
                    body["thinking"]["budget_tokens"] =
                        json!(budget.min(max.saturating_sub(1024).max(1024)));
                }
            } else {
                ensure!(
                    thinking.get("budget_tokens").is_none(),
                    "budget_tokens requires thinking.type=enabled"
                );
            }
            body["max_tokens"] = json!(max);
        }
        Ok(body)
    }
}

/// JSON Merge Patch (RFC 7396): objects merge, `null` removes a field.
fn merge_patch(target: &mut Value, patch: &Fields) {
    if !target.is_object() {
        *target = json!({});
    }
    let Some(target) = target.as_object_mut() else {
        return;
    };
    for (key, value) in patch {
        match value {
            Value::Null => {
                target.remove(key);
            }
            Value::Object(inner) => {
                merge_patch(target.entry(key.clone()).or_insert(Value::Null), inner)
            }
            other => {
                target.insert(key.clone(), other.clone());
            }
        }
    }
}

/// A text-only endpoint refuses every later request once an image is in the history.
fn drop_images(messages: &mut [ChatMessage]) {
    for message in messages {
        if let ChatMessage::Tool {
            content, images, ..
        }
        | ChatMessage::User { content, images } = message
            && !images.is_empty()
        {
            images.clear();
            content.push_str("\n[Image not shown: this model accepts text only.]");
        }
    }
}

/// Thinking levels of a model; the defaults apply while the file is unreadable.
pub fn thinking_levels(model: &str) -> Vec<String> {
    Config::load()
        .and_then(|c| c.route(model).map(|r| r.levels()))
        .unwrap_or_else(|_| THINKING_LEVELS.iter().copied().map(str::to_owned).collect())
}

/// A configured model uses the current endpoint defaults. For discovery-only
/// endpoints the saved window may be a more precise /models measurement.
pub fn context_window(model: &str, saved: Option<usize>) -> usize {
    let config = Config::load().unwrap_or_default();
    let route = config.route(model).ok();
    let configured = route.as_ref().and_then(|r| r.spec.context_window);
    let fallback = route
        .as_ref()
        .and_then(|r| r.endpoint.defaults.context_window);
    let discovered = route.as_ref().is_some_and(|r| r.endpoint.models.is_none());
    configured
        .or(if discovered {
            saved.or(fallback)
        } else {
            fallback.or(saved)
        })
        .unwrap_or_else(|| ProviderKind::Custom.default_context_window())
}

#[derive(Clone)]
pub struct CustomProvider {
    http: reqwest::Client,
}

impl CustomProvider {
    pub(crate) fn reasoning_replay(&self, model: &str) -> (bool, bool) {
        Config::load()
            .and_then(|c| {
                c.route(model).map(|r| {
                    let all = r.pick(|s| s.replay_reasoning).unwrap_or(false);
                    (r.endpoint.protocol == Protocol::Anthropic || all, all)
                })
            })
            .unwrap_or_default()
    }

    pub fn new() -> Result<Self> {
        let http = super::timing::http()
            .connect_timeout(Duration::from_secs(15))
            .tcp_keepalive(Some(Duration::from_secs(30)))
            .tcp_keepalive_interval(Some(Duration::from_secs(10)))
            .pool_idle_timeout(Some(Duration::from_secs(45)))
            .user_agent(concat!("gap-harness/", env!("CARGO_PKG_VERSION")))
            // A redirect turns POST into GET and may carry key headers elsewhere.
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self { http })
    }

    pub fn endpoints(&self) -> Result<Vec<String>> {
        let config = Config::load()?;
        if config.is_empty() {
            bail!(
                "No custom endpoints configured. Add one to {}",
                config_path()?.display()
            );
        }
        Ok(config.endpoints.into_keys().collect())
    }

    pub async fn list_endpoint(&self, name: &str) -> Result<Vec<ModelInfo>> {
        let config = Config::load()?;
        let endpoint = config.endpoints.get(name).context("no longer configured")?;
        match &endpoint.models {
            Some(models) => Ok(models
                .iter()
                .map(|m| endpoint.info(name, m, None))
                .collect()),
            None => self.discover(name, endpoint).await,
        }
    }

    async fn discover(&self, name: &str, endpoint: &Endpoint) -> Result<Vec<ModelInfo>> {
        let hint = "list the models in providers.json instead";
        let resp = self
            .http
            .get(endpoint.models_url())
            .headers(endpoint.request_headers(name)?)
            .timeout(Duration::from_secs(8))
            .send()
            .await?;
        let body: Value = super::check_status(resp)
            .await?
            .json()
            .await
            .map_err(|_| anyhow!("/models did not return JSON; {hint}"))?;
        let entries = body
            .get("data")
            .unwrap_or(&body)
            .as_array()
            .ok_or_else(|| anyhow!("/models returned no list; {hint}"))?;
        let models: Vec<ModelInfo> = entries
            .iter()
            .filter_map(|m| {
                let id = m.get("id")?.as_str().filter(|id| !id.is_empty())?;
                let spec = ModelSpec {
                    id: id.to_owned(),
                    name: m.get("name").and_then(Value::as_str).map(str::to_owned),
                    ..ModelSpec::default()
                };
                Some(endpoint.info(name, &spec, advertised_window(m)))
            })
            .collect();
        ensure!(!models.is_empty(), "/models returned an empty list; {hint}");
        Ok(models)
    }

    pub async fn stream_chat(
        &self,
        req: ChatRequest,
        tx: mpsc::UnboundedSender<StreamEvent>,
        probe: Option<&crate::provider::cache_trace::Probe>,
    ) -> Result<()> {
        let config = Config::load()?;
        let model = req.model.clone();
        let route = config.route(&model)?;
        crate::agent::secrets::refresh();
        let headers = route.endpoint.request_headers(route.name)?;
        let body = route.body(req)?;
        let prefix_hash = (route.endpoint.protocol == Protocol::Anthropic).then(|| {
            anthropic_prefix_hash(
                body.get("system"),
                body.get("tools"),
                body["messages"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            )
        });
        if let Some(probe) = probe {
            probe.observe(&body);
        }
        let url = route.endpoint.chat_url();
        let resp = self
            .http
            .post(&url)
            .headers(headers)
            .json(&body)
            .send()
            .await?;
        let resp = super::check_status(resp).await?;

        // A wrong base_url often answers 200 with a web page, and some gateways
        // report errors that way. Neither gets better by retrying.
        let kind = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if kind.starts_with("text/html") || kind.starts_with("application/json") {
            let text: String = resp
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(400)
                .collect();
            bail!(
                "{} did not answer with an event stream. Check base_url ({url}): {text}",
                route.name
            );
        }
        match route.endpoint.protocol {
            Protocol::OpenAi => parse_openai_sse_stream(resp, tx, route.name).await,
            Protocol::Anthropic => {
                parse_anthropic_sse_stream(resp, model.clone(), prefix_hash, tx, route.name).await
            }
        }
    }
}

/// Names used by OpenRouter, Groq, vLLM and LM Studio.
fn advertised_window(model: &Value) -> Option<usize> {
    [
        "context_length",
        "context_window",
        "max_model_len",
        "max_context_length",
    ]
    .iter()
    .find_map(|key| model.get(*key)?.as_u64())
    .filter(|&n| n > 0)
    .map(|n| n as usize)
}

#[cfg(test)]
#[path = "custom_tests.rs"]
mod tests;
