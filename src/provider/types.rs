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

/// Ordered provider-native OpenAI Responses API items returned by an assistant
/// step so stateless (`store: false`) follow-ups can replay encrypted reasoning
/// items and item IDs without duplicating text or tool arguments in the journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResponsesReplayItem {
    /// Verbatim Responses `type: "reasoning"` item (`id`, `summary`, `encrypted_content`).
    Reasoning { item: Value },
    /// Assistant `type: "message"` item metadata (`id`, `phase`); text lives in
    /// `ChatMessage::Assistant.content` unless multiple message items were emitted.
    Message {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// Reference to a `ToolCall` in `ChatMessage::Assistant.tool_calls` plus its
    /// Responses item ID (`fc_...`) for same-model pairing.
    FunctionCall {
        call_id: String,
        // Older readers ignore this optional hint and see an ordinary edit.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        raw_write: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnthropicReplay {
    pub route: String,
    /// Signed blocks and text boundaries in stream order. Tool inputs live on ToolCall.
    pub blocks: Vec<Value>,
    /// SHA-256 hex digest of the wire `(system, tools, prior_messages)` prefix that produced `blocks`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponsesReplay {
    /// Model ID that produced these items; cross-model replays omit foreign
    /// `reasoning` items and `fc_...` IDs to avoid provider pairing validation errors.
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<ResponsesReplayItem>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        responses: Option<ResponsesReplay>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anthropic: Option<AnthropicReplay>,
    },
    Tool {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        process: Option<crate::gap::evidence::ProcessStatus>,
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
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub cached_tokens_reported: bool,
}

impl Usage {
    pub fn add(&mut self, other: &Self) {
        if other.input_tokens > 0 {
            self.cached_tokens_reported = (self.input_tokens == 0 || self.cached_tokens_reported)
                && other.cached_tokens_reported;
        }
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cached_tokens += other.cached_tokens;
        self.cache_creation_input_tokens += other.cache_creation_input_tokens;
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
    /// Optional cache-affinity routing key (`prompt_cache_key` on wire).
    /// Defaults to `session_id` when `None`. Subagents share a per-parent,
    /// per-mode key so parallel workers reuse the same static prefix KV-cache
    /// while keeping independent WebSocket sockets keyed by `session_id`.
    pub prompt_cache_key: Option<String>,
    pub model: String,
    pub system_prompt: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolSpec>,
    pub tool_choice: ToolChoice,
    pub max_tokens: Option<u32>,
    pub reasoning_effort: Option<String>,
}

impl ChatRequest {
    pub fn effective_prompt_cache_key(&self) -> &str {
        self.prompt_cache_key
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.session_id)
    }
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    CodexTiming(Value),
    Transport {
        name: &'static str,
        delta: Option<bool>,
    },
    ReasoningTokens(u64),
    FirstToolDelta,
    TextDelta(String),
    ThinkingDelta(String),
    /// Speculative mid-stream notification that a tool call's JSON arguments are complete
    /// before the full assistant message finishes streaming (enables streaming early dispatch).
    ToolCallReady(ToolCall),
    ToolCallDone(ToolCall),
    /// Provider-native Responses API replay envelope captured from the completed stream.
    ResponsesReplay(ResponsesReplay),
    AnthropicReplay(AnthropicReplay),
    Usage(Usage),
    Done {
        stop_reason: String,
    },
    Retry(String),
    AttemptStarted,
    AttemptTiming(super::timing::Attempt),
    AttemptFailed {
        class: &'static str,
        fast_limit: bool,
    },
    BackoffElapsed(u64),
}
