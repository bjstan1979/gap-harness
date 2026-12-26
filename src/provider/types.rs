use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    CodeBuddy,
    Codex,
    /// Any endpoint from `providers.json`; the model ID names which one.
    Custom,
}

impl ProviderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CodeBuddy => "codebuddy",
            Self::Codex => "codex",
            Self::Custom => "custom",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "codebuddy" | "cb" => Some(Self::CodeBuddy),
            "codex" | "openai-codex" | "openai" => Some(Self::Codex),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }

    /// Splits `codex/<model>` or `custom/<endpoint>/<model>` as the interface
    /// shows them. Only full names count: an endpoint may be called `openai`.
    pub fn split_qualified(raw: &str) -> Option<(Self, &str)> {
        let (prefix, model) = raw.trim().split_once('/')?;
        [Self::CodeBuddy, Self::Codex, Self::Custom]
            .into_iter()
            .find(|kind| kind.as_str() == prefix && !model.is_empty())
            .map(|kind| (kind, model))
    }

    pub fn default_context_window(self) -> usize {
        match self {
            Self::CodeBuddy => 168_000,
            Self::Codex => 272_000,
            Self::Custom => 128_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub provider: ProviderKind,
    pub context_window: usize,
    pub max_output_tokens: usize,
    pub supports_reasoning: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    pub mime_type: String,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum ChatMessage {
    /// Model-visible runtime observations, never an initiating user request.
    Harness { content: String },
    User {
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
    },
    Assistant {
        #[serde(default)]
        content: String,
        #[serde(default)]
        thinking: String,
        #[serde(default)]
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        tool_call_id: String,
        tool_name: String,
        content: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
    },
}

impl ChatMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self::User {
            content: content.into(),
            images: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
}

impl Usage {
    pub fn add(&mut self, other: &Self) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cached_tokens += other.cached_tokens;
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
}

impl ToolChoice {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub session_id: String,
    pub model: String,
    pub system_prompt: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolSpec>,
    pub tool_choice: ToolChoice,
    pub max_tokens: Option<u32>,
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    TextDelta(String),
    ThinkingDelta(String),
    /// Speculative mid-stream notification that a tool call's JSON arguments are complete
    /// before the full assistant message finishes streaming (enables streaming early dispatch).
    ToolCallReady(ToolCall),
    ToolCallDone(ToolCall),
    Usage(Usage),
    Done {
        stop_reason: String,
    },
    Retry(String),
}
