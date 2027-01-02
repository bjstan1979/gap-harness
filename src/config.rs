//! Shared parsing primitives. Each domain owns its fallback and validation policy.
use std::path::PathBuf;

const AUTO_COMPACT: &str = "GAP_AUTO_COMPACT";
const AUTO_COMPACT_TOKENS: &str = "GAP_AUTO_COMPACT_TOKENS";
const LOGIN_SHELL: &str = "GAP_LOGIN_SHELL";
const MAX_CONCURRENT_SUBAGENTS: &str = "GAP_MAX_CONCURRENT_SUBAGENTS";
const MAX_TURN_TOOL_CALLS: &str = "GAP_MAX_TURN_TOOL_CALLS";
const MAX_TURN_REQUESTS: &str = "GAP_MAX_TURN_REQUESTS";
const MAX_TURN_SECS: &str = "GAP_MAX_TURN_SECS";

pub(crate) fn trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|v| !v.is_empty())
}

pub(crate) fn positive(value: Option<&str>) -> Option<usize> {
    trimmed(value)?.parse().ok().filter(|&n| n > 0)
}

#[derive(Clone, Copy)]
pub(crate) struct ConfigFile {
    pub key: &'static str,
    name: &'static str,
}

impl ConfigFile {
    pub const AUTH: Self = Self {
        key: "GAP_AUTH_PATH",
        name: "auth.json",
    };
    pub const PROVIDERS: Self = Self {
        key: "GAP_PROVIDERS_PATH",
        name: "providers.json",
    };
    pub const PROFILE: Self = Self {
        key: "GAP_USER_PROFILE_PATH",
        name: "user.md",
    };
    pub const CONNECTIONS: Self = Self {
        key: "GAP_CONNECTIONS_PATH",
        name: "connections.json",
    };
    pub const TOOLS: Self = Self {
        key: "GAP_TOOLS_JSON_PATH",
        name: "tools.json",
    };

    pub fn path(self) -> Option<PathBuf> {
        self.resolve(
            std::env::var(self.key).ok().as_deref(),
            crate::agent::home_dir,
        )
    }

    fn resolve(
        self,
        value: Option<&str>,
        home: impl FnOnce() -> Option<PathBuf>,
    ) -> Option<PathBuf> {
        trimmed(value)
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".gap-harness").join(self.name)))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ContextConfig {
    pub enabled: bool,
    pub override_tokens: Option<usize>,
}

impl ContextConfig {
    pub fn from_env() -> Self {
        Self::parse(
            std::env::var(AUTO_COMPACT).ok().as_deref(),
            std::env::var(AUTO_COMPACT_TOKENS).ok().as_deref(),
        )
    }
    fn parse(enabled: Option<&str>, tokens: Option<&str>) -> Self {
        Self {
            enabled: trimmed(enabled) != Some("0"),
            override_tokens: positive(tokens),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ExecutionConfig {
    pub login_shell: bool,
    pub concurrency: usize,
}

impl ExecutionConfig {
    pub fn from_env() -> Self {
        Self::parse(
            std::env::var(LOGIN_SHELL).ok().as_deref(),
            std::env::var(MAX_CONCURRENT_SUBAGENTS).ok().as_deref(),
        )
    }
    fn parse(login: Option<&str>, units: Option<&str>) -> Self {
        // Default kept conservative (4) to avoid upstream TTFT tail spikes under burst fan-out.
        Self {
            login_shell: matches!(trimmed(login), Some("1" | "true" | "yes")),
            concurrency: positive(units).unwrap_or(4).min(8),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TurnLimits {
    pub calls: u64,
    pub requests: u64,
    pub seconds: i64,
}

impl TurnLimits {
    pub fn from_env() -> anyhow::Result<Self> {
        Self::read(|key| std::env::var(key))
    }
    fn read(env: impl Fn(&str) -> Result<String, std::env::VarError>) -> anyhow::Result<Self> {
        use anyhow::Context;
        let limit = |key: &str| -> anyhow::Result<u64> {
            match env(key) {
                Ok(value) => value
                    .trim()
                    .parse()
                    .with_context(|| format!("Invalid {key}")),
                Err(std::env::VarError::NotPresent) => Ok(0),
                Err(e) => Err(e.into()),
            }
        };
        Ok(Self {
            calls: limit(MAX_TURN_TOOL_CALLS)?,
            requests: limit(MAX_TURN_REQUESTS)?,
            seconds: i64::try_from(limit(MAX_TURN_SECS)?)?,
        })
    }
}

/// Only emit fixed labels and parsed numbers/booleans. Paths, provider
/// settings and raw environment values must never be serialized here.
pub(crate) fn sources() -> anyhow::Result<serde_json::Value> {
    use serde_json::json;
    let root = if std::env::var_os("GAP_HOME").is_some_and(|v| !v.is_empty()) {
        "GAP_HOME"
    } else if cfg!(windows) {
        "portable"
    } else if std::env::var_os("HOME").is_some_and(|v| !v.is_empty()) {
        "HOME"
    } else {
        "system"
    };
    let mut files = serde_json::Map::new();
    for file in [
        ConfigFile::AUTH,
        ConfigFile::PROVIDERS,
        ConfigFile::PROFILE,
        ConfigFile::TOOLS,
        ConfigFile::CONNECTIONS,
    ] {
        let source = if trimmed(std::env::var(file.key).ok().as_deref()).is_some() {
            file.key
        } else {
            root
        };
        files.insert(file.name.into(), json!(source));
    }
    let context = ContextConfig::from_env();
    let execution = ExecutionConfig::from_env();
    let limits = TurnLimits::from_env()?;
    let setting = |key: &str, value: serde_json::Value| {
        let source = if std::env::var(key).is_ok() {
            key
        } else {
            "default"
        };
        json!({"source":source,"value":value})
    };
    let numeric = |key: &str, value: serde_json::Value| {
        if let Ok(raw) = std::env::var(key)
            && positive(Some(&raw)).is_none()
        {
            json!({"source":"default","ignored":key,"value":value})
        } else {
            setting(key, value)
        }
    };
    Ok(json!({
        "files":files,
        "web_search_key_source":crate::agent::web_tools::search_key_source(),
        "auto_compact":setting(AUTO_COMPACT,json!(context.enabled)),
        "compact_override_tokens":numeric(AUTO_COMPACT_TOKENS,json!(context.override_tokens)),
        "login_shell":setting(LOGIN_SHELL,json!(execution.login_shell)),
        "max_concurrent_subagents":numeric(MAX_CONCURRENT_SUBAGENTS,json!(execution.concurrency)),
        "turn_tool_calls":setting(MAX_TURN_TOOL_CALLS,json!(limits.calls)),
        "turn_requests":setting(MAX_TURN_REQUESTS,json!(limits.requests)),
        "turn_seconds":setting(MAX_TURN_SECS,json!(limits.seconds))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn switches_preserve_distinct_legacy_spellings() {
        assert!(!ContextConfig::parse(Some(" 0 "), None).enabled);
        let config = ContextConfig::parse(Some("false"), Some(" 22000 "));
        assert!(config.enabled);
        assert_eq!(config.override_tokens, Some(22000));
        assert_eq!(ExecutionConfig::parse(None, Some("0")).concurrency, 4);
        assert!(!ExecutionConfig::parse(Some("TRUE"), None).login_shell);
        let exec = ExecutionConfig::parse(Some(" yes "), Some("99"));
        assert!(exec.login_shell);
        assert_eq!(exec.concurrency, 8);
    }

    #[test]
    fn missing_limits_are_unbounded_but_malformed_limits_fail() {
        let missing = TurnLimits::read(|_| Err(std::env::VarError::NotPresent)).unwrap();
        assert_eq!(
            (missing.calls, missing.requests, missing.seconds),
            (0, 0, 0)
        );
        for invalid in ["", "-1", "9223372036854775808"] {
            assert!(
                TurnLimits::read(|key| Ok(
                    if key == MAX_TURN_SECS { invalid } else { " 2 " }.to_owned()
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn paths_keep_relative_overrides_and_defer_home_lookup() {
        for (file, name) in [
            (ConfigFile::AUTH, "auth.json"),
            (ConfigFile::PROVIDERS, "providers.json"),
            (ConfigFile::PROFILE, "user.md"),
            (ConfigFile::CONNECTIONS, "connections.json"),
            (ConfigFile::TOOLS, "tools.json"),
        ] {
            assert_eq!(
                file.resolve(Some(" local path "), || panic!()),
                Some("local path".into())
            );
            assert_eq!(
                file.resolve(Some("  "), || Some("home".into())),
                Some(PathBuf::from("home").join(".gap-harness").join(name))
            );
            assert_eq!(file.resolve(None, || None), None);
        }
    }

    #[test]
    fn positive_numbers_ignore_zero_invalid_and_overflow() {
        for value in ["", "0", "-1", "1.5", "18446744073709551616"] {
            assert_eq!(positive(Some(value)), None);
        }
        assert_eq!(positive(Some(" 42 ")), Some(42));
    }
}
