use crate::provider::types::{ModelInfo, ProviderKind};
use serde_json::Value;

/// Release timestamp of the shipped Codex model baseline (2026-12-11, Pi 1.10.0).
/// Entries in `~/.pi/agent/models-store.json` newer than this override baseline metadata.
pub(super) const BUILTIN_CATALOG_MS: u64 = 1_796_947_200_000;

fn codex_model(id: &str, name: &str, context_window: usize) -> ModelInfo {
    ModelInfo {
        id: id.into(),
        name: name.into(),
        provider: ProviderKind::Codex,
        context_window,
        max_output_tokens: 128_000,
        supports_reasoning: true,
    }
}

const BUILTIN_MODELS: &[(&str, &str, usize)] = &[
    ("gpt-6.3-astra", "GPT-6.3 Astra", 272_000),
    ("gpt-6.2-sol", "GPT-6.2 Sol", 500_000),
    ("gpt-6.2-astra", "GPT-6.2 Astra", 272_000),
    ("gpt-6.1-sol", "GPT-6.1 Sol", 500_000),
    ("gpt-6.1-terra", "GPT-6.1 Terra", 500_000),
    ("gpt-6-astra", "GPT-6 Astra", 272_000),
    ("gpt-6-sol", "GPT-6 Sol", 272_000),
    ("gpt-6-luna", "GPT-6 Luna", 272_000),
    ("gpt-5.6-sol", "GPT-5.6 Sol", 272_000),
    ("gpt-5.6-terra", "GPT-5.6 Terra", 272_000),
    ("gpt-5.6-luna", "GPT-5.6 Luna", 272_000),
    ("gpt-5.5", "GPT-5.5", 272_000),
    ("gpt-5.3-codex-spark", "GPT-5.3 Codex Spark", 128_000),
];

pub(super) fn builtin_codex_models() -> Vec<ModelInfo> {
    BUILTIN_MODELS
        .iter()
        .map(|&(id, name, window)| codex_model(id, name, window))
        .collect()
}

fn pi_agent_dir() -> Option<std::path::PathBuf> {
    if let Ok(dir) = std::env::var("PI_CODING_AGENT_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Some(std::path::PathBuf::from(trimmed));
        }
    }
    Some(crate::agent::home_dir()?.join(".pi").join("agent"))
}

fn parse_pi_model(entry: &Value) -> Option<ModelInfo> {
    let id = entry.get("id")?.as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    if let Some(kind) = entry.get("type").and_then(Value::as_str)
        && kind != "chat"
    {
        return None;
    }
    if let Some(api) = entry.get("api").and_then(Value::as_str)
        && api != "openai-codex-responses"
    {
        return None;
    }
    let name = entry
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(id)
        .to_string();
    let context_window = entry
        .get("contextWindow")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .map(|v| v as usize)
        .unwrap_or(272_000);
    let max_output_tokens = entry
        .get("maxTokens")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
        .map(|v| v as usize)
        .unwrap_or(128_000);
    let supports_reasoning = entry
        .get("reasoning")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    Some(ModelInfo {
        id: id.to_string(),
        name,
        provider: ProviderKind::Codex,
        context_window,
        max_output_tokens,
        supports_reasoning,
    })
}

pub(super) fn merge_codex_catalogs(
    baseline: Vec<ModelInfo>,
    store_json: Option<&Value>,
    config_json: Option<&Value>,
) -> Vec<ModelInfo> {
    let mut models = baseline;
    if let Some(entry) = store_json.and_then(|v| v.get("openai-codex")) {
        let store_newer = entry
            .get("lastModified")
            .and_then(Value::as_u64)
            .is_some_and(|ts| ts > BUILTIN_CATALOG_MS);
        let mut newly_added = Vec::new();
        if let Some(arr) = entry.get("models").and_then(Value::as_array) {
            for raw in arr {
                let Some(m) = parse_pi_model(raw) else {
                    continue;
                };
                if let Some(existing) = models.iter_mut().find(|e| e.id == m.id) {
                    if store_newer {
                        *existing = m;
                    }
                } else if store_newer {
                    newly_added.push(m);
                } else {
                    models.push(m);
                }
            }
        }
        if !newly_added.is_empty() {
            newly_added.extend(models);
            models = newly_added;
        }
    }
    if let Some(cfg) = config_json.and_then(|v| v.pointer("/providers/openai-codex")) {
        if let Some(arr) = cfg.get("models").and_then(Value::as_array) {
            for raw in arr {
                let Some(m) = parse_pi_model(raw) else {
                    continue;
                };
                if let Some(existing) = models.iter_mut().find(|e| e.id == m.id) {
                    *existing = m;
                } else {
                    models.insert(0, m);
                }
            }
        }
        if let Some(overrides) = cfg.get("modelOverrides").and_then(Value::as_object) {
            for (id, ov) in overrides {
                let Some(existing) = models.iter_mut().find(|e| e.id == *id) else {
                    continue;
                };
                if let Some(name) = ov
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    existing.name = name.to_string();
                }
                if let Some(ctx) = ov
                    .get("contextWindow")
                    .and_then(Value::as_u64)
                    .filter(|&v| v > 0)
                {
                    existing.context_window = ctx as usize;
                }
                if let Some(max) = ov
                    .get("maxTokens")
                    .and_then(Value::as_u64)
                    .filter(|&v| v > 0)
                {
                    existing.max_output_tokens = max as usize;
                }
                if let Some(reasoning) = ov.get("reasoning").and_then(Value::as_bool) {
                    existing.supports_reasoning = reasoning;
                }
            }
        }
    }
    models
}

/// Look up the known context window for a Codex model ID, including Pi's local catalog.
pub fn context_window_for(model_id: &str) -> Option<usize> {
    list_codex_models()
        .into_iter()
        .find(|m| m.id == model_id)
        .map(|m| m.context_window)
}

pub fn list_codex_models() -> Vec<ModelInfo> {
    let dir = pi_agent_dir();
    let read_json = |name: &str| -> Option<Value> {
        let path = dir.as_ref()?.join(name);
        let bytes = std::fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    };
    let store = read_json("models-store.json");
    let config = read_json("models.json");
    merge_codex_catalogs(builtin_codex_models(), store.as_ref(), config.as_ref())
}

/// Only apply compatibility exceptions to known models. An unfamiliar ID
/// does not imply a ceiling on the effort a user can explicitly request.
pub fn accepts_effort(model: &str, level: &str) -> bool {
    let Some(&(id, _, _)) = BUILTIN_MODELS
        .iter()
        .find(|(id, _, _)| id.eq_ignore_ascii_case(model.trim()))
    else {
        return true;
    };
    match level {
        "minimal" => !(id.starts_with("gpt-6") || id.starts_with("gpt-5.")),
        "max" => !id.starts_with("gpt-5."),
        _ => true,
    }
}

pub(super) fn normalize_reasoning_effort<'a>(model: &str, effort: &'a str) -> Option<&'a str> {
    let id = model.trim().to_ascii_lowercase();
    let rejects_none = id == "gpt-6.3-astra"
        || id == "gpt-6.2-astra"
        || id == "gpt-6.2-sol"
        || id == "gpt-6.1-sol"
        || id == "gpt-6-astra";
    match effort.trim() {
        "" | "off" | "default" => None,
        "none" if rejects_none && !super::thinking_levels(&id).iter().any(|l| l == "none") => None,
        "minimal" if !super::thinking_levels(&id).iter().any(|l| l == "minimal") => Some("low"),
        other => Some(other),
    }
}
