// Persist only account-specific reasoning levels and output verbosity.
use super::{AuthStore, DEFAULT_CODEX_BASE_URL, extract_chatgpt_account_id};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::PathBuf};

type Levels = BTreeMap<String, Vec<String>>;

fn path(kind: &str, base: &str, account: &str) -> Option<PathBuf> {
    let key = Sha256::digest(format!("{}\0{account}", base.trim_end_matches('/')));
    let key = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, key);
    Some(
        crate::agent::home_dir()?
            .join(".gap-harness")
            .join(format!("codex-{kind}-{key}.json")),
    )
}

fn current_path() -> Option<PathBuf> {
    let (_, cred) = AuthStore::default_path().ok()?.get_codex_oauth()?;
    let id = extract_chatgpt_account_id(&cred.access)
        .or_else(|| cred.extra.get("accountId")?.as_str().map(str::to_owned))?;
    let base = std::env::var("CODEX_BASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty());
    path(
        "efforts",
        base.as_deref().unwrap_or(DEFAULT_CODEX_BASE_URL),
        &id,
    )
}

pub(super) fn fresh() -> bool {
    current_path()
        .and_then(|p| std::fs::metadata(p).ok()?.modified().ok()?.elapsed().ok())
        .is_some_and(|age| age.as_secs() < 3600)
}

fn valid(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && !matches!(s, "default" | "off" | "clear" | "status")
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

fn parse(items: &[Value]) -> Levels {
    let mut map = Levels::new();
    for item in items {
        let Some(id) = item
            .get("slug")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Some(levels) = item["supported_reasoning_levels"].as_array() else {
            continue;
        };
        let mut out = Vec::new();
        for entry in levels {
            if let Some(s) = entry
                .get("effort")
                .unwrap_or(entry)
                .as_str()
                .filter(|s| valid(s))
                && !out.iter().any(|v| v == s)
            {
                out.push(s.to_owned());
            }
        }
        if !out.is_empty() || levels.is_empty() {
            map.insert(id.trim().to_owned(), out);
        }
    }
    map
}

pub(super) fn save(base: &str, account: &str, items: &[Value]) {
    let verbosity: BTreeMap<_, _> = items
        .iter()
        .filter_map(|item| {
            let id = item
                .get("slug")
                .or_else(|| item.get("id"))?
                .as_str()?
                .trim();
            let supported = item["support_verbosity"].as_bool()?;
            let level = item["default_verbosity"]
                .as_str()
                .filter(|s| supported && valid_level(s));
            Some((id, level))
        })
        .collect();
    if let Some(p) = path("verbosity", base, account)
        && let Ok(data) = serde_json::to_vec(&verbosity)
    {
        let _ = crate::agent::edit::atomic_write_checked(&p, &data, || Ok(()));
    }
    let map = parse(items);
    if !map.is_empty()
        && let Some(path) = path("efforts", base, account)
        && let Ok(data) = serde_json::to_vec(&map)
    {
        let _ = crate::agent::edit::atomic_write_checked(&path, &data, || Ok(()));
    }
}

fn valid_level(s: &str) -> bool {
    matches!(s, "low" | "medium" | "high")
}

pub(super) fn verbosity(base: &str, account: &str, model: &str) -> Option<String> {
    if let Ok(value) = std::env::var("GAP_VERBOSITY") {
        let value = value.trim().to_ascii_lowercase();
        if value == "off" || valid_level(&value) {
            return (value != "off").then_some(value);
        }
    }
    let model = model.trim();
    if let Some(p) = path("verbosity", base, account)
        && let Ok(data) = std::fs::read(p)
        && let Ok(mut levels) = serde_json::from_slice::<BTreeMap<String, Option<String>>>(&data)
        && let Some(level) = levels.remove(model)
    {
        return level.filter(|s| valid_level(s));
    }
    // Only models confirmed by the Codex 0.180.0 catalog.
    matches!(
        model,
        "gpt-6.3-astra"
            | "gpt-6.2-astra"
            | "gpt-6.2-sol"
            | "gpt-6.1-terra"
            | "gpt-6.1-sol"
            | "gpt-6-astra"
            | "gpt-6-sol"
            | "gpt-6-luna"
            | "gpt-5.6-luna"
    )
    .then(|| "low".into())
}

pub fn thinking_levels(model: &str) -> Vec<String> {
    let cached = current_path().and_then(|p| {
        let mut map: Levels = serde_json::from_slice(&std::fs::read(p).ok()?).ok()?;
        map.remove(model.trim())
            .filter(|v| v.iter().all(|s| valid(s)))
    });
    let mut out = vec!["default".to_owned()];
    out.extend(cached.unwrap_or_else(|| builtin(model)));
    out
}

fn builtin(model: &str) -> Vec<String> {
    let mut levels: Vec<_> = crate::model_default::THINKING_LEVELS
        .iter()
        .copied()
        .filter(|s| *s != "off" && super::catalog::accepts_effort(model, s))
        .map(str::to_owned)
        .collect();
    let id = model.trim().to_ascii_lowercase();
    if matches!(
        id.as_str(),
        "gpt-6.3-astra"
            | "gpt-6.2-sol"
            | "gpt-6.2-astra"
            | "gpt-6.1-terra"
            | "gpt-6.1-sol"
            | "gpt-6-astra"
            | "gpt-6-sol"
    ) {
        levels.push("ultra".into());
    }
    if id == "gpt-6.3-astra" {
        levels.push("persistent".into());
    }
    levels
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn catalog_preserves_order_and_distinguishes_missing_from_empty() {
        let map = parse(&serde_json::json!([
            {"slug":"a","supported_reasoning_levels":[{"effort":"low"},"future","low","bad\n","off"]},
            {"id":"b","supported_reasoning_levels":[]},{"slug":"c"},
            {"slug":"d","supported_reasoning_levels":[{}]}
        ]).as_array().unwrap()[..]);
        assert_eq!(map["a"], ["low", "future"]);
        assert!(map["b"].is_empty());
        assert_eq!(map.len(), 2);
        assert_eq!(builtin("gpt-6.3-astra").last().unwrap(), "persistent");
        assert_eq!(builtin("gpt-6.2-sol").last().unwrap(), "ultra");
    }
}
