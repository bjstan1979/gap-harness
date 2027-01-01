//! Keep provider credentials out of ordinary tool environments and output.
//! This does not isolate a hostile process running under the same account.
use crate::config::ConfigFile;
use std::{
    collections::BTreeSet,
    path::Path,
    process::Command,
    sync::{Arc, LazyLock, RwLock},
};

/// Minimum byte length for substring redaction in tool outputs and logs.
/// Shorter placeholders (e.g. `"r"`, `"ollama"`, `"EMPTY"`, `"none"`) and common
/// dummy values would corrupt ordinary text and JSON replies; env stripping and
/// credential file blocking still apply.
const MIN_REDACT_LEN: usize = 8;

fn is_placeholder(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    lower.len() < MIN_REDACT_LEN
        || matches!(
            lower.as_str(),
            "placeholder"
                | "not-needed"
                | "not_needed"
                | "not-required"
                | "not_required"
                | "no-api-key"
                | "no_api_key"
                | "sk-no-key"
                | "dummy-key"
                | "dummy_key"
                | "fake-key"
                | "fake_key"
                | "test-key"
                | "test_key"
                | "your-api-key"
                | "your_api_key"
                | "lm-studio"
                | "lmstudio"
                | "ollama-local"
                | "changeme"
                | "replace-me"
                | "replace_me"
        )
}

#[derive(Default, Clone)]
struct Secrets {
    names: BTreeSet<String>,
    values: Vec<String>,
}
static SECRETS: LazyLock<RwLock<Arc<Secrets>>> = LazyLock::new(Default::default);

fn collect_tokens(json: &serde_json::Value, out: &mut Vec<String>) {
    if let Some(obj) = json.as_object() {
        for (name, v) in obj {
            if matches!(
                name.as_str(),
                "access" | "refresh" | "access_token" | "refresh_token" | "api_key"
            ) && let Some(s) = v.as_str()
            {
                out.push(s.to_owned());
            } else if v.is_object() {
                collect_tokens(v, out);
            }
        }
    }
}

fn normalize_values(values: &mut Vec<String>) {
    values.retain(|s| !is_placeholder(s));
    values.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
    values.dedup();
}

pub fn refresh() {
    // Keep prior values protected across config edits and key rotation.
    let mut state = SECRETS.write().unwrap_or_else(|e| e.into_inner());
    let mut next = (**state).clone();
    for name in [
        "CODEBUDDY_API_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "DEEPSEEK_API_KEY",
        "OPENROUTER_API_KEY",
    ] {
        next.names.insert(name.into());
    }
    if let Some(config) = ConfigFile::PROVIDERS
        .path()
        .filter(|p| p.is_file())
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        && let Some(providers) = config["providers"].as_object()
    {
        for provider in providers.values() {
            if let Some(k) = provider["api_key_env"]
                .as_str()
                .filter(|k| !k.is_empty() && !k.contains(['=', '\0']))
            {
                next.names.insert(k.into());
            }
            if let Some(v) = provider["api_key"].as_str() {
                next.values.push(v.into());
            }
        }
    }
    if let Some(auth) = ConfigFile::AUTH
        .path()
        .filter(|p| p.is_file())
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
    {
        collect_tokens(&auth, &mut next.values);
    }
    next.values
        .extend(next.names.iter().filter_map(|k| std::env::var(k).ok()));
    normalize_values(&mut next.values);
    *state = Arc::new(next);
}
fn current() -> Arc<Secrets> {
    SECRETS.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn allowed(k: &str) -> bool {
    std::env::var("GAP_TOOL_ENV_ALLOW")
        .unwrap_or_default()
        .split(',')
        .any(|v| v.trim() == k)
}

pub fn check_reference(name: &str) -> anyhow::Result<()> {
    let name = name.trim();
    for k in &current().names {
        if k == name || (cfg!(windows) && k.eq_ignore_ascii_case(name)) {
            anyhow::ensure!(allowed(k), "Provider credential is not enabled for tools");
        }
    }
    Ok(())
}

pub fn strip(cmd: &mut Command) {
    for k in &current().names {
        if !allowed(k) {
            cmd.env_remove(k);
        }
    }
}

pub fn check_read(path: &Path) -> anyhow::Result<()> {
    let Ok(key) = path.canonicalize() else {
        return Ok(());
    };
    for file in [ConfigFile::AUTH, ConfigFile::PROVIDERS] {
        if file
            .path()
            .and_then(|p| p.canonicalize().ok())
            .is_some_and(|p| p == key)
        {
            anyhow::bail!("Direct read of a provider credential file is disabled");
        }
    }
    Ok(())
}

pub fn redact(text: &mut String) -> bool {
    let mut changed = false;
    for v in &current().values {
        if text.contains(v) {
            *text = text.replace(v, "[REDACTED]");
            changed = true;
        }
    }
    changed
}

/// Only hold back a suffix that could be the beginning of a credential.
/// This keeps live output responsive and covers secrets split across reads.
pub struct Filter {
    secrets: Arc<Secrets>,
    pending: Vec<u8>,
}
impl Filter {
    pub fn new() -> Self {
        Self {
            secrets: current(),
            pending: Vec::new(),
        }
    }
    pub fn push(&mut self, chunk: &[u8], end: bool) -> Vec<u8> {
        self.pending.extend_from_slice(chunk);
        let mut bytes = std::mem::take(&mut self.pending);
        for secret in &self.secrets.values {
            let key = secret.as_bytes();
            let mut pos = 0;
            while let Some(i) = bytes[pos..].iter().position(|c| *c == key[0]) {
                pos += i;
                if bytes[pos..].starts_with(key) {
                    bytes[pos..pos + key.len()].fill(b'*');
                    pos += key.len();
                } else {
                    pos += 1;
                }
            }
        }
        if !end {
            let mut keep = 0;
            for secret in &self.secrets.values {
                let key = secret.as_bytes();
                let start = bytes.len().saturating_sub(key.len() - 1);
                if let Some(i) = (start..bytes.len()).find(|i| key.starts_with(&bytes[*i..])) {
                    keep = keep.max(bytes.len() - i);
                }
            }
            self.pending = bytes.split_off(bytes.len() - keep);
        }
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_credentials_are_filtered_before_archiving() {
        let mut filter = Filter {
            secrets: Arc::new(Secrets {
                values: vec!["fixture-key".into()],
                ..Default::default()
            }),
            pending: vec![],
        };
        assert_eq!(filter.push(b"ok fixt", false), b"ok ");
        assert_eq!(filter.push(b"ure-key f", false), b"*********** ");
        assert_eq!(filter.push(b"", true), b"f");
    }

    #[test]
    fn short_placeholders_are_excluded_from_output_redaction() {
        let mut values = vec![
            String::new(),
            "r".into(),
            "ollama".into(),
            "EMPTY".into(),
            "none".into(),
            "fake".into(),
            "1234567".into(),
            "not-needed".into(),
            "LM-Studio".into(),
            "placeholder".into(),
            "your-api-key".into(),
            "sk-12345".into(),
            "sk-1234567890".into(),
            "sk-12345".into(),
        ];
        normalize_values(&mut values);
        assert_eq!(values, vec!["sk-1234567890", "sk-12345"]);
    }
}
