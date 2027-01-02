use crate::agent::edit::atomic_write_checked;
use crate::provider::custom;
use crate::provider::types::{ModelInfo, ProviderKind};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

#[derive(Debug, Serialize, Deserialize)]
pub struct ModelDefault {
    pub provider: ProviderKind,
    pub id: String,
    #[serde(default)]
    pub context_window: usize,
}

impl ModelDefault {
    // Resolve once so request headers and bodies use the model shown in the HUD.
    pub fn for_provider(saved: Option<&Self>, provider: ProviderKind) -> String {
        if let Some(m) = saved.filter(|m| m.provider == provider) {
            return m.id.clone();
        }
        match provider {
            ProviderKind::CodeBuddy => std::env::var("CODEBUDDY_MODEL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "auto".into()),
            ProviderKind::Codex => "gpt-6.2-sol".into(),
            // Empty when every endpoint is asked for its models instead.
            ProviderKind::Custom => custom::Config::load()
                .ok()
                .and_then(|c| c.first_model())
                .unwrap_or_default(),
        }
    }

    pub fn context_window_for(saved: Option<&Self>, provider: ProviderKind, model: &str) -> usize {
        let saved = saved
            .filter(|m| m.provider == provider && m.id == model && m.context_window > 0)
            .map(|m| m.context_window);
        // Ctrl+S snapshots the advertised size. Prefer the current catalog when
        // a provider upgrades or reduces the window behind the same model ID.
        match provider {
            ProviderKind::Codex => {
                let raw = crate::provider::codex::context_window_for(model)
                    .or(saved)
                    .unwrap_or_else(|| provider.default_context_window());
                crate::provider::codex::cap_context_window(model, raw)
            }
            ProviderKind::CodeBuddy => crate::provider::codebuddy::context_window_for(model)
                .or(saved)
                .unwrap_or_else(|| provider.default_context_window()),
            ProviderKind::Custom => custom::context_window(model, saved),
        }
    }

    fn path() -> Result<PathBuf> {
        Ok(crate::agent::home_dir()
            .context("Home directory unavailable")?
            .join(".gap-harness")
            .join("default-model.json"))
    }

    pub fn load() -> Result<Option<Self>> {
        let path = Self::path()?;
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| path.display().to_string()),
        };
        let saved: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("Invalid model default in {}", path.display()))?;
        ensure!(!saved.id.trim().is_empty(), "Empty default model ID");
        Ok(Some(saved))
    }

    pub fn save(model: &ModelInfo) -> Result<Self> {
        ensure!(!model.id.trim().is_empty(), "Empty model ID");
        let saved = Self {
            provider: model.provider,
            id: model.id.clone(),
            context_window: model.context_window,
        };
        let path = Self::path()?;
        atomic_write_checked(&path, &serde_json::to_vec_pretty(&saved)?, || Ok(()))
            .with_context(|| format!("Cannot save default model to {}", path.display()))?;
        Ok(saved)
    }
}

pub struct CompactionModel;

impl CompactionModel {
    fn path() -> Result<PathBuf> {
        Ok(crate::agent::home_dir()
            .context("Home directory unavailable")?
            .join(".gap-harness")
            .join("compaction-model.json"))
    }

    pub fn load() -> Option<String> {
        let bytes = fs::read(Self::path().ok()?).ok()?;
        serde_json::from_slice::<String>(&bytes)
            .ok()
            .filter(|m| ProviderKind::split_qualified(m).is_some())
    }

    pub fn resolve(saved: Option<&str>, main: &str) -> (String, &'static str) {
        if let Some(m) = saved.filter(|m| !m.is_empty()) {
            return (m.to_owned(), "saved (/compact-model)");
        }
        if let Ok(m) = std::env::var("GAP_COMPACTION_MODEL")
            && !m.trim().is_empty()
        {
            return (m.trim().to_owned(), "env (GAP_COMPACTION_MODEL)");
        }
        (main.to_owned(), "active model")
    }

    pub fn command(
        saved: &mut Option<String>,
        provider: ProviderKind,
        main: &str,
        arg: &str,
    ) -> Result<String> {
        let arg = arg.trim();
        if matches!(arg, "" | "status") {
            let (model, source) = Self::resolve(saved.as_deref(), main);
            return Ok(format!("Compaction model: {model} ({source})"));
        }
        let path = Self::path()?;
        if matches!(arg, "clear" | "reset" | "default" | "off") {
            match fs::remove_file(&path) {
                Ok(()) => (),
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(e) => {
                    return Err(e).with_context(|| format!("Cannot clear {}", path.display()));
                }
            }
            *saved = None;
            let (model, source) = Self::resolve(None, main);
            return Ok(format!(
                "Cleared custom compaction model; now using {model} ({source})."
            ));
        }
        let qualified = if ProviderKind::split_qualified(arg).is_some() {
            arg.to_owned()
        } else {
            format!("{}/{arg}", provider.as_str())
        };
        atomic_write_checked(&path, &serde_json::to_vec(&qualified)?, || Ok(()))
            .with_context(|| format!("Cannot save compaction model to {}", path.display()))?;
        let notice = format!("Compaction model set to {qualified} (saved)");
        *saved = Some(qualified);
        Ok(notice)
    }
}

/// Canonical thinking levels in Pi's `EXTENDED_THINKING_LEVELS` order.
pub const THINKING_LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

pub fn is_valid_thinking_level(provider: ProviderKind, model: &str, level: &str) -> bool {
    THINKING_LEVELS.contains(&level.trim())
        || (provider == ProviderKind::Codex
            && supported_thinking_levels(provider, model)
                .iter()
                .any(|v| v == level.trim()))
}

/// Supported thinking levels for `(provider, model)` matching Pi's model capabilities.
pub fn supported_thinking_levels(provider: ProviderKind, model: &str) -> Vec<String> {
    match provider {
        ProviderKind::Codex => crate::provider::codex::thinking_levels(model),
        ProviderKind::CodeBuddy => {
            if let Some(levels) = codebuddy_cached_efforts(model) {
                return levels;
            }
            if !crate::provider::codebuddy::supports_reasoning(model) {
                return vec!["off".to_owned()];
            }
            THINKING_LEVELS.iter().copied().map(str::to_owned).collect()
        }
        ProviderKind::Custom => custom::thinking_levels(model),
    }
}

fn codebuddy_cached_efforts(model: &str) -> Option<Vec<String>> {
    let path = crate::provider::codebuddy::pi_models_cache_path()?;
    let bytes = fs::read(path).ok()?;
    let root: Value = serde_json::from_slice(&bytes).ok()?;
    let entry = root
        .get("remote")?
        .as_array()?
        .iter()
        .find(|m| m.get("id").and_then(Value::as_str) == Some(model))?;
    let reasoning = entry.get("reasoning")?;
    if reasoning == &Value::Bool(false) {
        return Some(vec!["off".to_owned()]);
    }
    let obj = reasoning.as_object()?;
    let can_disable = obj
        .get("canDisableThinking")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supported: Vec<&str> = obj
        .get("supportedEfforts")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if supported.is_empty() {
        return None;
    }
    let mut levels = Vec::new();
    if can_disable {
        levels.push("off".to_owned());
    }
    for &lvl in THINKING_LEVELS {
        if lvl != "off" && supported.contains(&lvl) {
            levels.push(lvl.to_owned());
        }
    }
    if levels.is_empty() {
        None
    } else {
        Some(levels)
    }
}

/// Clamp a requested thinking level to the nearest level supported by `(provider, model)`,
/// matching Pi's `clampThinkingLevel` (preferring the next higher supported level, then lower).
pub fn clamp_thinking_level(provider: ProviderKind, model: &str, requested: &str) -> String {
    let levels = supported_thinking_levels(provider, model);
    if provider == ProviderKind::Codex {
        match requested.trim() {
            "off" | "default" => return "default".into(),
            "ultra" | "persistent" if !levels.iter().any(|v| v == requested.trim()) => {
                return levels.last().cloned().unwrap_or_default();
            }
            _ => {}
        }
    }
    clamp_to(&levels, requested)
}

pub fn clamp_to(available: &[String], requested: &str) -> String {
    let req = requested.trim();
    if available.iter().any(|l| l == req) {
        return req.to_owned();
    }
    let Some(idx) = THINKING_LEVELS.iter().position(|&l| l == req) else {
        return available.first().cloned().unwrap_or_else(|| "off".into());
    };
    for &cand in &THINKING_LEVELS[idx..] {
        if available.iter().any(|l| l == cand) {
            return cand.to_owned();
        }
    }
    for &cand in THINKING_LEVELS[..idx].iter().rev() {
        if available.iter().any(|l| l == cand) {
            return cand.to_owned();
        }
    }
    available.first().cloned().unwrap_or_else(|| "off".into())
}

/// Default reasoning effort for compaction summarization: prefer `"low"` on
/// models with adjustable thinking levels, while returning `None` for models
/// that do not support reasoning or only expose a single fixed effort level.
pub fn compaction_reasoning_effort(provider: ProviderKind, model: &str) -> Option<String> {
    let levels = supported_thinking_levels(provider, model);
    compaction_reasoning_effort_from_levels(&levels)
}

fn compaction_reasoning_effort_from_levels(levels: &[String]) -> Option<String> {
    let adjustable = levels
        .iter()
        .filter(|l| !matches!(l.as_str(), "" | "off" | "default"))
        .count();
    if adjustable == 0 || levels.len() <= 1 {
        return None;
    }
    let clamped = clamp_to(levels, "low");
    if matches!(clamped.as_str(), "" | "off" | "default") {
        None
    } else {
        Some(clamped)
    }
}

/// Cycle to the next supported thinking level for `(provider, model)` on Shift+Tab.
/// Returns `None` if the model has at most one fixed thinking level.
pub fn cycle_thinking_level(
    provider: ProviderKind,
    model: &str,
    current: Option<&str>,
) -> Option<String> {
    let levels = supported_thinking_levels(provider, model);
    if levels.len() <= 1 {
        return None;
    }
    let next_idx = match current.map(str::trim).filter(|s| !s.is_empty()) {
        Some(cur) => {
            let effective = clamp_thinking_level(provider, model, cur);
            let idx = levels.iter().position(|l| l == &effective).unwrap_or(0);
            (idx + 1) % levels.len()
        }
        // With no capability restrictions, keep the first Shift+Tab at low.
        // Explicit /effort minimal remains available, as does cycling past off.
        None if levels == THINKING_LEVELS => levels.iter().position(|l| l == "low")?,
        None => levels
            .iter()
            .position(|l| !matches!(l.as_str(), "off" | "default"))
            .unwrap_or(0),
    };
    Some(levels[next_idx].clone())
}

/// Per-model thinking effort overrides stored in `~/.gap-harness/model-thinking-levels.json`,
/// with read-only fallback to Pi's `~/.pi/agent/settings.json` `modelThinkingLevels`.
pub struct ModelThinkingLevels;

impl ModelThinkingLevels {
    pub fn key(provider: ProviderKind, model: &str) -> String {
        format!("{}/{}", provider.as_str(), model.trim())
    }

    fn path() -> Result<PathBuf> {
        Ok(crate::agent::home_dir()
            .context("Home directory unavailable")?
            .join(".gap-harness")
            .join("model-thinking-levels.json"))
    }

    pub fn load_all() -> BTreeMap<String, String> {
        let Ok(path) = Self::path() else {
            return BTreeMap::new();
        };
        Self::load_all_from(&path)
    }

    fn load_all_from(path: &Path) -> BTreeMap<String, String> {
        let Ok(bytes) = fs::read(path) else {
            return BTreeMap::new();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    fn pi_fallback(provider: ProviderKind, model: &str) -> Option<String> {
        let path = crate::agent::home_dir()?
            .join(".pi")
            .join("agent")
            .join("settings.json");
        let bytes = fs::read(path).ok()?;
        let root: Value = serde_json::from_slice(&bytes).ok()?;
        let map = root.get("modelThinkingLevels")?.as_object()?;
        let model = model.trim();
        let candidates: Vec<String> = match provider {
            ProviderKind::Codex => vec![
                format!("codex/{model}"),
                format!("openai-codex/{model}"),
                format!("openai/{model}"),
            ],
            ProviderKind::CodeBuddy => vec![format!("codebuddy/{model}")],
            ProviderKind::Custom => Vec::new(),
        };
        candidates
            .into_iter()
            .find_map(|k| map.get(&k).and_then(Value::as_str).map(str::to_owned))
    }

    pub fn initial(provider: ProviderKind, model: &str, requested: Option<&str>) -> Option<String> {
        requested
            .map(|level| clamp_thinking_level(provider, model, level))
            .or_else(|| Self::resolve(provider, model))
    }

    pub fn resolve(provider: ProviderKind, model: &str) -> Option<String> {
        let key = Self::key(provider, model);
        let raw = Self::load_all()
            .get(&key)
            .cloned()
            .or_else(|| Self::pi_fallback(provider, model))?;
        is_valid_thinking_level(provider, model, &raw)
            .then(|| clamp_thinking_level(provider, model, &raw))
    }

    pub fn set(provider: ProviderKind, model: &str, level: &str) -> Result<String> {
        let path = Self::path()?;
        Self::set_at(&path, provider, model, level)
    }

    fn set_at(path: &Path, provider: ProviderKind, model: &str, level: &str) -> Result<String> {
        ensure!(!model.trim().is_empty(), "Empty model ID");
        ensure!(
            is_valid_thinking_level(provider, model, level),
            "Invalid thinking level '{level}'"
        );
        let clamped = clamp_thinking_level(provider, model, level);
        let mut map = Self::load_all_from(path);
        map.insert(Self::key(provider, model), clamped.clone());
        atomic_write_checked(path, &serde_json::to_vec_pretty(&map)?, || Ok(()))
            .with_context(|| format!("Cannot save model thinking levels to {}", path.display()))?;
        Ok(clamped)
    }

    fn clear_at(path: &Path, provider: ProviderKind, model: &str) -> Result<bool> {
        let mut map = Self::load_all_from(path);
        let removed = map.remove(&Self::key(provider, model)).is_some();
        if removed {
            atomic_write_checked(path, &serde_json::to_vec_pretty(&map)?, || Ok(())).with_context(
                || format!("Cannot save model thinking levels to {}", path.display()),
            )?;
        }
        Ok(removed)
    }
}

/// Result of handling `/effort` across TUI and ACP frontends.
#[derive(Debug, PartialEq, Eq)]
pub struct EffortCommandOutcome {
    pub message: String,
    /// `Some(next)` when the active session's `reasoning_effort` should be updated to `next`.
    pub current_effort: Option<Option<String>>,
}

const EFFORT_USAGE: &str = "Usage: /effort [status|off|minimal|low|medium|high|xhigh|max|ultra|persistent|default] or /effort <model> <level|default>";

pub fn apply_effort_command(
    provider: ProviderKind,
    model: &str,
    current: Option<&str>,
    arg: &str,
    include_shift_tab_hint: bool,
) -> EffortCommandOutcome {
    let path = match ModelThinkingLevels::path() {
        Ok(p) => p,
        Err(e) => {
            return EffortCommandOutcome {
                message: format!("Failed to resolve thinking levels path: {e:#}"),
                current_effort: None,
            };
        }
    };
    apply_effort_command_at(
        &path,
        provider,
        model,
        current,
        arg,
        include_shift_tab_hint,
        ModelThinkingLevels::resolve,
    )
}

fn apply_effort_command_at(
    path: &Path,
    provider: ProviderKind,
    model: &str,
    current: Option<&str>,
    arg: &str,
    include_shift_tab_hint: bool,
    fallback_resolver: impl FnOnce(ProviderKind, &str) -> Option<String>,
) -> EffortCommandOutcome {
    let parts: Vec<&str> = arg.split_whitespace().collect();
    if parts.is_empty() || (parts.len() == 1 && parts[0] == "status") {
        let now = current.unwrap_or("default");
        let available = supported_thinking_levels(provider, model);
        let hint = if include_shift_tab_hint {
            "Press Shift+Tab to cycle, or use /effort <level> / /effort <model> <level>."
        } else {
            "Use /effort <level> or /effort <model> <level>."
        };
        let mut msg = format!(
            "Thinking effort for {}/{}: {now} (supported: {}). {hint}",
            provider.as_str(),
            model,
            available.join(", ")
        );
        let saved = ModelThinkingLevels::load_all_from(path);
        if !saved.is_empty() {
            let list: Vec<String> = saved.iter().map(|(k, v)| format!("{k}={v}")).collect();
            msg.push_str(&format!("\nSaved per-model overrides: {}", list.join(", ")));
        }
        return EffortCommandOutcome {
            message: msg,
            current_effort: None,
        };
    }

    let (target_provider, target_model, raw_level) = if parts.len() == 1 {
        (provider, model.to_owned(), parts[0])
    } else if parts.len() == 2 {
        let (prov, model_id) = match parts[0].split_once('/') {
            // `openai/gpt-x` is an endpoint of the user here, not Codex.
            Some(_) if provider == ProviderKind::Custom => {
                let (kind, id) =
                    ProviderKind::split_qualified(parts[0]).unwrap_or((provider, parts[0]));
                (kind, id.to_owned())
            }
            Some((p, m)) => match ProviderKind::parse(p) {
                Some(kind) if !m.trim().is_empty() => (kind, m.trim().to_owned()),
                _ => {
                    return EffortCommandOutcome {
                        message: format!(
                            "Unknown provider in '{}'. Use codebuddy/<model>, codex/<model> or custom/<endpoint>/<model>.",
                            parts[0]
                        ),
                        current_effort: None,
                    };
                }
            },
            None => (provider, parts[0].to_owned()),
        };
        (prov, model_id, parts[1])
    } else {
        return EffortCommandOutcome {
            message: EFFORT_USAGE.into(),
            current_effort: None,
        };
    };

    let is_current = target_provider == provider && target_model == model;
    let model_label = ModelThinkingLevels::key(target_provider, &target_model);

    if matches!(raw_level, "default" | "clear") {
        if let Err(e) = ModelThinkingLevels::clear_at(path, target_provider, &target_model) {
            return EffortCommandOutcome {
                message: format!("Failed to clear thinking effort: {e:#}"),
                current_effort: None,
            };
        }
        let current_effort = is_current.then(|| fallback_resolver(target_provider, &target_model));
        return EffortCommandOutcome {
            message: format!("Cleared saved thinking effort for {model_label}"),
            current_effort,
        };
    }

    if !is_valid_thinking_level(target_provider, &target_model, raw_level) {
        return EffortCommandOutcome {
            message: EFFORT_USAGE.into(),
            current_effort: None,
        };
    }

    let saved = match ModelThinkingLevels::set_at(path, target_provider, &target_model, raw_level) {
        Ok(level) => level,
        Err(e) => {
            return EffortCommandOutcome {
                message: format!("Failed to save thinking effort: {e:#}"),
                current_effort: None,
            };
        }
    };
    let clamp_note = if saved != raw_level {
        format!(" (clamped from {raw_level})")
    } else {
        String::new()
    };
    EffortCommandOutcome {
        message: format!("Thinking effort for {model_label} set to {saved}{clamp_note}"),
        current_effort: is_current.then_some(Some(saved)),
    }
}

/// Which subagent role a saved model default applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentRole {
    /// Global fallback for all subagents (`Explore` and `Worker`).
    Subagent,
    /// Dedicated model for `Worker` subagents.
    Worker,
    /// Dedicated fast model for `Explore` subagents.
    Fast,
}

impl SubagentRole {
    pub fn label(self) -> &'static str {
        match self {
            Self::Subagent => "Subagent (all)",
            Self::Worker => "Worker",
            Self::Fast => "Explore (fast)",
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSubagentModels {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_effort: Option<String>,
}

impl ProviderSubagentModels {
    pub fn get(&self, role: SubagentRole) -> Option<&str> {
        match role {
            SubagentRole::Subagent => self.subagent.as_deref(),
            SubagentRole::Worker => self.worker.as_deref(),
            SubagentRole::Fast => self.fast.as_deref(),
        }
        .map(str::trim)
        .filter(|s| !s.is_empty())
    }

    pub fn set_role(&mut self, role: SubagentRole, value: Option<String>) {
        let cleaned = value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        match role {
            SubagentRole::Subagent => self.subagent = cleaned,
            SubagentRole::Worker => self.worker = cleaned,
            SubagentRole::Fast => self.fast = cleaned,
        }
    }

    pub fn effort(&self, role: SubagentRole) -> Option<&str> {
        match role {
            SubagentRole::Subagent => self.subagent_effort.as_deref(),
            SubagentRole::Worker => self.worker_effort.as_deref(),
            SubagentRole::Fast => self.fast_effort.as_deref(),
        }
        .map(str::trim)
        .filter(|s| !s.is_empty())
    }

    pub fn set_effort(&mut self, role: SubagentRole, value: Option<String>) {
        let cleaned = value
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty() && s != "inherit");
        match role {
            SubagentRole::Subagent => self.subagent_effort = cleaned,
            SubagentRole::Worker => self.worker_effort = cleaned,
            SubagentRole::Fast => self.fast_effort = cleaned,
        }
    }

    pub fn effective_effort(&self, mode: crate::agent::runner::SubagentMode) -> Option<&str> {
        match mode {
            crate::agent::runner::SubagentMode::Worker => self
                .effort(SubagentRole::Worker)
                .or_else(|| self.effort(SubagentRole::Subagent)),
            crate::agent::runner::SubagentMode::Explore => self
                .effort(SubagentRole::Fast)
                .or_else(|| self.effort(SubagentRole::Subagent)),
            crate::agent::runner::SubagentMode::Root => self.effort(SubagentRole::Subagent),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.subagent.is_none()
            && self.worker.is_none()
            && self.fast.is_none()
            && self.subagent_effort.is_none()
            && self.worker_effort.is_none()
            && self.fast_effort.is_none()
    }
}

/// Cycle a subagent role's thinking effort through `None` (inherit) -> supported
/// levels for `model` -> `None` (inherit).
pub fn cycle_subagent_thinking_level(
    provider: ProviderKind,
    model: &str,
    current: Option<&str>,
) -> Option<String> {
    let levels = supported_thinking_levels(provider, model);
    if levels.is_empty() {
        return None;
    }
    let Some(cur) = current.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(levels[0].clone());
    };
    let clamped = clamp_thinking_level(provider, model, cur);
    match levels.iter().position(|l| l == &clamped) {
        Some(idx) if idx + 1 < levels.len() => Some(levels[idx + 1].clone()),
        Some(_) => None,
        None => Some(levels[0].clone()),
    }
}

/// The models and effort a session runs with. Every way to open a session
/// takes one, so that no front end can leave part of it out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSettings {
    pub model: String,
    pub context_window: usize,
    pub effort: Option<String>,
    pub subagents: ProviderSubagentModels,
}

impl ModelSettings {
    /// What the user has saved for `model`. A given `effort` takes precedence.
    pub fn load(
        provider: ProviderKind,
        model: &str,
        saved: Option<&ModelDefault>,
        effort: Option<&str>,
    ) -> Self {
        Self {
            model: model.to_owned(),
            context_window: ModelDefault::context_window_for(saved, provider, model),
            effort: ModelThinkingLevels::initial(provider, model, effort),
            subagents: SubagentModelDefaults::load_for(provider),
        }
    }
}

/// Persistent per-provider subagent model defaults stored in
/// `~/.gap-harness/subagent-models.json`.
pub struct SubagentModelDefaults;

impl SubagentModelDefaults {
    fn path() -> Result<PathBuf> {
        Ok(crate::agent::home_dir()
            .context("Home directory unavailable")?
            .join(".gap-harness")
            .join("subagent-models.json"))
    }

    fn load_all_from(path: &Path) -> BTreeMap<String, ProviderSubagentModels> {
        let Ok(bytes) = fs::read(path) else {
            return BTreeMap::new();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    pub fn load_for(provider: ProviderKind) -> ProviderSubagentModels {
        Self::path()
            .ok()
            .map(|p| Self::load_for_from(&p, provider))
            .unwrap_or_default()
    }

    fn load_for_from(path: &Path, provider: ProviderKind) -> ProviderSubagentModels {
        Self::load_all_from(path)
            .remove(provider.as_str())
            .unwrap_or_default()
    }

    pub fn set(
        provider: ProviderKind,
        role: SubagentRole,
        model: &str,
    ) -> Result<ProviderSubagentModels> {
        let path = Self::path()?;
        Self::set_at(&path, provider, role, model)
    }

    fn set_at(
        path: &Path,
        provider: ProviderKind,
        role: SubagentRole,
        model: &str,
    ) -> Result<ProviderSubagentModels> {
        let trimmed = model.trim();
        ensure!(!trimmed.is_empty(), "Empty model ID");
        let mut map = Self::load_all_from(path);
        let entry = map.entry(provider.as_str().to_owned()).or_default();
        entry.set_role(role, Some(trimmed.to_owned()));
        let updated = entry.clone();
        atomic_write_checked(path, &serde_json::to_vec_pretty(&map)?, || Ok(()))
            .with_context(|| format!("Cannot save subagent models to {}", path.display()))?;
        Ok(updated)
    }

    pub fn clear(provider: ProviderKind, role: SubagentRole) -> Result<ProviderSubagentModels> {
        let path = Self::path()?;
        Self::clear_at(&path, provider, role)
    }

    fn clear_at(
        path: &Path,
        provider: ProviderKind,
        role: SubagentRole,
    ) -> Result<ProviderSubagentModels> {
        let mut map = Self::load_all_from(path);
        let entry = map.entry(provider.as_str().to_owned()).or_default();
        entry.set_role(role, None);
        let updated = entry.clone();
        if entry.is_empty() {
            map.remove(provider.as_str());
        }
        if path.exists() || !map.is_empty() {
            atomic_write_checked(path, &serde_json::to_vec_pretty(&map)?, || Ok(()))
                .with_context(|| format!("Cannot save subagent models to {}", path.display()))?;
        }
        Ok(updated)
    }

    pub fn set_effort(
        provider: ProviderKind,
        role: SubagentRole,
        effort: &str,
    ) -> Result<ProviderSubagentModels> {
        let path = Self::path()?;
        Self::set_effort_at(&path, provider, role, effort)
    }

    fn set_effort_at(
        path: &Path,
        provider: ProviderKind,
        role: SubagentRole,
        effort: &str,
    ) -> Result<ProviderSubagentModels> {
        let trimmed = effort.trim().to_ascii_lowercase();
        ensure!(!trimmed.is_empty(), "Empty thinking level");
        let mut map = Self::load_all_from(path);
        let entry = map.entry(provider.as_str().to_owned()).or_default();
        entry.set_effort(role, Some(trimmed));
        let updated = entry.clone();
        if entry.is_empty() {
            map.remove(provider.as_str());
        }
        if path.exists() || !map.is_empty() {
            atomic_write_checked(path, &serde_json::to_vec_pretty(&map)?, || Ok(()))
                .with_context(|| format!("Cannot save subagent models to {}", path.display()))?;
        }
        Ok(updated)
    }

    pub fn clear_effort(
        provider: ProviderKind,
        role: SubagentRole,
    ) -> Result<ProviderSubagentModels> {
        let path = Self::path()?;
        Self::clear_effort_at(&path, provider, role)
    }

    fn clear_effort_at(
        path: &Path,
        provider: ProviderKind,
        role: SubagentRole,
    ) -> Result<ProviderSubagentModels> {
        let mut map = Self::load_all_from(path);
        let entry = map.entry(provider.as_str().to_owned()).or_default();
        entry.set_effort(role, None);
        let updated = entry.clone();
        if entry.is_empty() {
            map.remove(provider.as_str());
        }
        if path.exists() || !map.is_empty() {
            atomic_write_checked(path, &serde_json::to_vec_pretty(&map)?, || Ok(()))
                .with_context(|| format!("Cannot save subagent models to {}", path.display()))?;
        }
        Ok(updated)
    }

    pub fn clear_all(provider: ProviderKind) -> Result<ProviderSubagentModels> {
        let path = Self::path()?;
        Self::clear_all_at(&path, provider)
    }

    fn clear_all_at(path: &Path, provider: ProviderKind) -> Result<ProviderSubagentModels> {
        let mut map = Self::load_all_from(path);
        if map.remove(provider.as_str()).is_some() {
            atomic_write_checked(path, &serde_json::to_vec_pretty(&map)?, || Ok(()))
                .with_context(|| format!("Cannot save subagent models to {}", path.display()))?;
        }
        Ok(ProviderSubagentModels::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_model_does_not_inherit_older_effort_limits() {
        for model in ["gpt-6.future", "new-family"] {
            for level in ["minimal", "max"] {
                assert_eq!(
                    clamp_thinking_level(ProviderKind::Codex, model, level),
                    level
                );
            }
        }
    }

    #[test]
    fn clamps_and_cycles_thinking_levels_like_pi() {
        assert_eq!(
            clamp_thinking_level(ProviderKind::Codex, "gpt-6.3-astra", "minimal"),
            "low"
        );
        assert_eq!(
            clamp_thinking_level(ProviderKind::Codex, "gpt-5.5", "max"),
            "xhigh"
        );
        assert_eq!(
            cycle_thinking_level(ProviderKind::Codex, "gpt-6.3-astra", None),
            Some("low".into())
        );
        assert_eq!(
            cycle_thinking_level(ProviderKind::Codex, "gpt-6.3-astra", Some("max")),
            Some("ultra".into())
        );
        assert_eq!(
            cycle_thinking_level(ProviderKind::Codex, "gpt-5.5", Some("off")),
            Some("low".into())
        );
    }

    #[test]
    fn effort_command_reads_model_names_as_the_active_provider_does() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("levels.json");
        let set = |provider, model: &str| {
            apply_effort_command_at(
                &path,
                provider,
                "local/a",
                None,
                &format!("{model} high"),
                false,
                |_, _| None,
            )
        };
        // While custom is active `openai/...` is an endpoint, not an alias of Codex.
        assert!(
            set(ProviderKind::Custom, "openai/gpt")
                .message
                .contains("custom/openai/gpt set to high")
        );
        assert!(
            set(ProviderKind::Custom, "codex/gpt-5.5")
                .message
                .contains("codex/gpt-5.5 set to high")
        );
        assert_eq!(
            set(ProviderKind::Custom, "custom/local/a").current_effort,
            Some(Some("high".into()))
        );
        assert!(
            set(ProviderKind::Codex, "custom/local/b/c")
                .message
                .contains("custom/local/b/c set to high")
        );
        assert!(
            set(ProviderKind::Codex, "local/a")
                .message
                .contains("Unknown provider")
        );
    }

    #[test]
    fn effort_command_handles_status_clamping_cross_model_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model-thinking-levels.json");

        let status = apply_effort_command_at(
            &path,
            ProviderKind::Codex,
            "gpt-6.2-sol",
            None,
            "status",
            false,
            |_, _| None,
        );
        assert!(status.message.contains("codex/gpt-6.2-sol: default"));
        assert!(!status.message.contains("Shift+Tab"));
        assert_eq!(status.current_effort, None);

        // Minimal clamps to low on gpt-6.2-sol and updates current session effort.
        let clamped = apply_effort_command_at(
            &path,
            ProviderKind::Codex,
            "gpt-6.2-sol",
            None,
            "minimal",
            false,
            |_, _| None,
        );
        assert!(
            clamped
                .message
                .contains("set to low (clamped from minimal)")
        );
        assert_eq!(clamped.current_effort, Some(Some("low".into())));

        // Updating another model persists without altering active session effort.
        let other = apply_effort_command_at(
            &path,
            ProviderKind::Codex,
            "gpt-6.2-sol",
            Some("low"),
            "codebuddy/hy4flash-free high",
            false,
            |_, _| None,
        );
        assert!(
            other
                .message
                .contains("codebuddy/hy4flash-free set to high")
        );
        assert_eq!(other.current_effort, None);

        // Clearing active model resets current session effort via fallback resolver.
        let cleared = apply_effort_command_at(
            &path,
            ProviderKind::Codex,
            "gpt-6.2-sol",
            Some("low"),
            "default",
            false,
            |_, _| None,
        );
        assert!(cleared.message.contains("Cleared saved thinking effort"));
        assert_eq!(cleared.current_effort, Some(None));
        let saved = ModelThinkingLevels::load_all_from(&path);
        assert!(!saved.contains_key("codex/gpt-6.2-sol"));
        assert_eq!(
            saved.get("codebuddy/hy4flash-free").map(String::as_str),
            Some("high")
        );

        // Invalid level leaves state untouched.
        let bad = apply_effort_command_at(
            &path,
            ProviderKind::Codex,
            "gpt-6.2-sol",
            Some("high"),
            "bogus",
            false,
            |_, _| None,
        );
        assert!(bad.message.contains("Usage: /effort"));
        assert_eq!(bad.current_effort, None);
    }

    #[test]
    fn subagent_model_defaults_persist_and_isolate_by_provider() {
        let dir = std::env::temp_dir().join(format!(
            "gap_harness_subagent_defaults_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("subagent-models.json");

        let saved = SubagentModelDefaults::set_at(
            &path,
            ProviderKind::Custom,
            SubagentRole::Subagent,
            "sudocode/gpt-6.2-mini",
        )
        .unwrap();
        assert_eq!(saved.subagent.as_deref(), Some("sudocode/gpt-6.2-mini"));
        SubagentModelDefaults::set_at(
            &path,
            ProviderKind::Custom,
            SubagentRole::Worker,
            "sudocode/gpt-6.2-sol",
        )
        .unwrap();
        SubagentModelDefaults::set_at(
            &path,
            ProviderKind::Custom,
            SubagentRole::Fast,
            "sudocode/gpt-6.2-nano",
        )
        .unwrap();
        SubagentModelDefaults::set_at(
            &path,
            ProviderKind::Codex,
            SubagentRole::Fast,
            "gpt-5.3-codex-spark",
        )
        .unwrap();

        let custom = SubagentModelDefaults::load_for_from(&path, ProviderKind::Custom);
        assert_eq!(custom.subagent.as_deref(), Some("sudocode/gpt-6.2-mini"));
        assert_eq!(custom.worker.as_deref(), Some("sudocode/gpt-6.2-sol"));
        assert_eq!(custom.fast.as_deref(), Some("sudocode/gpt-6.2-nano"));

        let codex = SubagentModelDefaults::load_for_from(&path, ProviderKind::Codex);
        assert_eq!(codex.subagent, None);
        assert_eq!(codex.fast.as_deref(), Some("gpt-5.3-codex-spark"));

        let after_clear =
            SubagentModelDefaults::clear_at(&path, ProviderKind::Custom, SubagentRole::Worker)
                .unwrap();
        assert_eq!(after_clear.worker, None);
        assert_eq!(
            after_clear.subagent.as_deref(),
            Some("sudocode/gpt-6.2-mini")
        );

        let after_all = SubagentModelDefaults::clear_all_at(&path, ProviderKind::Custom).unwrap();
        assert!(after_all.is_empty());
        assert_eq!(
            SubagentModelDefaults::load_for_from(&path, ProviderKind::Codex)
                .fast
                .as_deref(),
            Some("gpt-5.3-codex-spark")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compaction_effort_defaults_to_low_and_skips_unadjustable_models() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            compaction_reasoning_effort_from_levels(&s(&["off", "low", "medium", "high"])),
            Some("low".into())
        );
        assert_eq!(
            compaction_reasoning_effort_from_levels(&s(&["medium", "high"])),
            Some("medium".into())
        );
        assert_eq!(compaction_reasoning_effort_from_levels(&s(&["off"])), None);
        assert_eq!(compaction_reasoning_effort_from_levels(&s(&["high"])), None);
        assert_eq!(compaction_reasoning_effort_from_levels(&[]), None);
        assert_eq!(
            compaction_reasoning_effort(ProviderKind::Codex, "gpt-6.2-sol"),
            Some("low".into())
        );
    }

    #[test]
    fn subagent_effort_persists_and_cycles() {
        let dir = std::env::temp_dir().join(format!(
            "gap_harness_subagent_effort_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("subagent-models.json");

        let saved = SubagentModelDefaults::set_effort_at(
            &path,
            ProviderKind::Codex,
            SubagentRole::Subagent,
            "medium",
        )
        .unwrap();
        assert_eq!(saved.effort(SubagentRole::Subagent), Some("medium"));
        assert_eq!(
            saved.effective_effort(crate::agent::runner::SubagentMode::Worker),
            Some("medium")
        );

        let saved = SubagentModelDefaults::set_effort_at(
            &path,
            ProviderKind::Codex,
            SubagentRole::Worker,
            "low",
        )
        .unwrap();
        assert_eq!(
            saved.effective_effort(crate::agent::runner::SubagentMode::Worker),
            Some("low")
        );
        assert_eq!(
            saved.effective_effort(crate::agent::runner::SubagentMode::Explore),
            Some("medium")
        );

        let reloaded = SubagentModelDefaults::load_for_from(&path, ProviderKind::Codex);
        assert_eq!(reloaded.effort(SubagentRole::Worker), Some("low"));
        assert_eq!(reloaded.effort(SubagentRole::Subagent), Some("medium"));

        let cleared = SubagentModelDefaults::clear_effort_at(
            &path,
            ProviderKind::Codex,
            SubagentRole::Worker,
        )
        .unwrap();
        assert_eq!(cleared.effort(SubagentRole::Worker), None);
        assert_eq!(
            cleared.effective_effort(crate::agent::runner::SubagentMode::Worker),
            Some("medium")
        );

        let levels = supported_thinking_levels(ProviderKind::Codex, "gpt-6.2-sol");
        assert!(
            levels.len() >= 2,
            "expected multiple Codex levels: {levels:?}"
        );
        assert_eq!(levels[0], "default");
        // Verify full cycle on Codex including saving `"default"` without resetting to None.
        let mut cur: Option<String> = None;
        for expected in &levels {
            let next =
                cycle_subagent_thinking_level(ProviderKind::Codex, "gpt-6.2-sol", cur.as_deref());
            assert_eq!(next.as_deref(), Some(expected.as_str()));
            let persisted = SubagentModelDefaults::set_effort_at(
                &path,
                ProviderKind::Codex,
                SubagentRole::Fast,
                expected,
            )
            .unwrap();
            assert_eq!(
                persisted.effort(SubagentRole::Fast),
                Some(expected.as_str())
            );
            cur = persisted.effort(SubagentRole::Fast).map(str::to_owned);
        }
        let wrap =
            cycle_subagent_thinking_level(ProviderKind::Codex, "gpt-6.2-sol", cur.as_deref());
        assert_eq!(wrap, None);

        let _ = fs::remove_dir_all(&dir);
    }
}
