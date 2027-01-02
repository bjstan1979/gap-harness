//! What the harness needs to know about each built-in tool, in one table.
//!
//! Dispatch, permissions and the front ends used to keep their own lists of
//! tool names, and a tool missing from one of them went unnoticed. A new entry
//! here must fill in every field, and matches on `Tool` have to cover it.
//!
//! The table holds facts that are the same for every call. What depends on the
//! arguments, such as whether a shell command only reads, stays with the code
//! that examines them.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolTier {
    /// Its schema is sent from the first turn.
    Resident,
    /// Named in the prompt; `tool_search` sends the schema.
    Deferred,
}

/// The most a call can change. Whatever only has to know that nothing was
/// modified derives it from here instead of listing names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// Reads local files or the session.
    Observe,
    /// Reads from another machine or process.
    Fetch,
    /// Changes the conversation's own state and nothing else.
    Session,
    /// May change files, processes or other services.
    Change,
}

/// What happens to a running call when the user interrupts the turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnCancel {
    /// Nothing depends on the rest of the work, so the wait simply ends.
    StopWaiting,
    /// The tool gets the signal and ends what it has started.
    CleanUp,
    /// Local and brief. It completes, so that nothing is left half done.
    Finish,
}

#[derive(Debug)]
pub struct ToolTraits {
    pub name: &'static str,
    pub tier: ToolTier,
    /// One line for the roster in the system prompt.
    pub capability: &'static str,
    /// Always used together: loading one loads the other.
    pub companion: Option<Tool>,
    pub effect: Effect,
    pub on_cancel: OnCancel,
    /// May start before the model has finished its response. Such a call must
    /// not even record what it has read.
    pub speculative: bool,
    /// Offered to read-only sub-agents.
    pub explore: bool,
    /// Offered to sub-agents that may write.
    pub worker: bool,
    pub icon: &'static str,
    /// Tool kind of the Agent Client Protocol.
    pub acp_kind: &'static str,
}

macro_rules! tools {
    ($($tool:ident = $name:literal { $($field:ident: $value:expr),+ $(,)? })+) => {
        // The variants are named after the tools, two of which are `tool_*`.
        #[allow(clippy::enum_variant_names)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum Tool {
            $($tool),+
        }

        impl Tool {
            /// The order is part of the system prompt. Changing it invalidates
            /// every prompt cache.
            pub const ALL: &[Tool] = &[$(Tool::$tool),+];

            pub const fn traits(self) -> &'static ToolTraits {
                match self {
                    $(Tool::$tool => &ToolTraits { name: $name, $($field: $value),+ }),+
                }
            }
        }
    };
}

use Effect::{Change, Fetch, Observe, Session};
use OnCancel::{CleanUp, Finish, StopWaiting};
use ToolTier::{Deferred, Resident};

tools! {
    Read = "read" {
        tier: Resident,
        capability: "read a text file (with line numbers or outline), image or directory summary",
        companion: None,
        effect: Observe,
        on_cancel: StopWaiting,
        speculative: false, // It records the lines that edits may refer to.
        explore: true,
        worker: true,
        icon: "◈",
        acp_kind: "read",
    }
    Glob = "glob" {
        tier: Resident,
        capability: "find workspace files by glob pattern",
        companion: None,
        effect: Observe,
        on_cancel: StopWaiting,
        speculative: true,
        explore: true,
        worker: true,
        icon: "⌕",
        acp_kind: "search",
    }
    Grep = "grep" {
        tier: Resident,
        capability: "search text or declaration names by regex or literal text",
        companion: None,
        effect: Observe,
        on_cancel: StopWaiting,
        speculative: true,
        explore: true,
        worker: true,
        icon: "⌕",
        acp_kind: "search",
    }
    RepoMap = "repo_map" {
        tier: Resident,
        capability: "inspect directory skeleton or per-file symbol map",
        companion: None,
        effect: Observe,
        on_cancel: StopWaiting,
        speculative: true,
        explore: true,
        worker: true,
        icon: "⚙",
        acp_kind: "search",
    }
    Write = "write" {
        tier: Resident,
        capability: "create a file or rewrite a small fully read file",
        companion: None,
        effect: Change,
        on_cancel: Finish,
        speculative: false,
        explore: false,
        worker: true,
        icon: "＋",
        acp_kind: "edit",
    }
    Edit = "edit" {
        tier: Resident,
        capability: "patch existing files, optionally run verification",
        companion: None,
        effect: Change,
        on_cancel: Finish,
        speculative: false,
        explore: false,
        worker: true,
        icon: "✎",
        acp_kind: "edit",
    }
    Bash = "bash" {
        tier: Resident,
        capability: "run shell commands (foreground or background=true)",
        companion: None,
        effect: Change,
        on_cancel: CleanUp,
        speculative: false,
        explore: false,
        worker: true,
        icon: "❯",
        acp_kind: "execute",
    }
    BgTask = "bg_task" {
        tier: Resident,
        capability: "manage background shell jobs (start, list, status, wait, extend, cancel)",
        companion: None,
        effect: Change,
        on_cancel: CleanUp,
        speculative: false,
        explore: false,
        worker: true,
        icon: "⚙",
        acp_kind: "execute",
    }
    ToolSearch = "tool_search" {
        tier: Resident,
        capability: "load schemas for deferred tools on demand",
        companion: None,
        effect: Session,
        on_cancel: Finish,
        speculative: false,
        explore: false,
        worker: false,
        icon: "⚙",
        acp_kind: "other",
    }
    HistoryRef = "history_ref" {
        tier: Resident,
        capability: "recover historical text or archived shell and edit output",
        companion: None,
        effect: Observe,
        on_cancel: Finish,
        speculative: false,
        explore: true,
        worker: true,
        icon: "↺",
        acp_kind: "read",
    }
    WebFetch = "web_fetch" {
        tier: Deferred,
        capability: "fetch an http/https web page as clean plain text (auto-loads web_search too)",
        companion: Some(Tool::WebSearch),
        effect: Fetch,
        on_cancel: StopWaiting,
        speculative: false,
        explore: true,
        worker: true,
        icon: "⚙",
        acp_kind: "fetch",
    }
    WebSearch = "web_search" {
        tier: Deferred,
        capability: "search the web concurrently for up-to-date facts and URLs (auto-loads web_fetch too)",
        companion: Some(Tool::WebFetch),
        effect: Fetch,
        on_cancel: StopWaiting,
        speculative: false,
        explore: true,
        worker: true,
        icon: "⚙",
        acp_kind: "search",
    }
    Skill = "skill" {
        tier: Deferred,
        capability: "list, search, or load local SKILL.md instructions on demand",
        companion: None,
        effect: Observe,
        on_cancel: StopWaiting,
        speculative: false,
        explore: false,
        worker: true,
        icon: "⚙",
        acp_kind: "read",
    }
    McpSearch = "mcp_search" {
        tier: Deferred,
        capability: "search configured persistent MCP servers and inspect schemas (auto-loads mcp_call too)",
        companion: Some(Tool::McpCall),
        effect: Fetch,
        on_cancel: StopWaiting,
        speculative: false,
        explore: false,
        worker: true,
        icon: "⚙",
        acp_kind: "search",
    }
    McpCall = "mcp_call" {
        tier: Deferred,
        capability: "invoke 1..8 tool calls on persistent in-process MCP servers (auto-loads mcp_search too)",
        companion: Some(Tool::McpSearch),
        effect: Change,
        on_cancel: CleanUp,
        speculative: false,
        explore: false,
        worker: true,
        icon: "⚙",
        acp_kind: "other",
    }
    ToolRegister = "tool_register" {
        tier: Deferred,
        capability: "register, list, or remove direct-exec script tools (auto-loads script_call too)",
        companion: Some(Tool::ScriptCall),
        effect: Change,
        on_cancel: Finish,
        speculative: false,
        explore: false,
        worker: false,
        icon: "⚙",
        acp_kind: "other",
    }
    ScriptCall = "script_call" {
        tier: Deferred,
        capability: "run a registered script tool directly via argv without bash (auto-loads tool_register too)",
        companion: Some(Tool::ToolRegister),
        effect: Change,
        on_cancel: CleanUp,
        speculative: false,
        explore: false,
        worker: true,
        icon: "⚙",
        acp_kind: "execute",
    }
    Subagent = "subagent" {
        tier: Resident,
        capability: "run 1..12 concurrent subagents (default read-only explore; mode=worker for edits)",
        companion: None,
        effect: Change,
        on_cancel: CleanUp,
        speculative: false,
        explore: false,
        worker: false,
        icon: "⑂",
        acp_kind: "other",
    }
    UpdatePlan = "update_plan" {
        tier: Deferred,
        capability: "track working plan steps and progress",
        companion: None,
        effect: Session,
        on_cancel: Finish,
        speculative: false,
        explore: false,
        worker: false,
        icon: "≡",
        acp_kind: "think",
    }
    Undo = "undo" {
        tier: Deferred,
        capability: "revert recent file changes",
        companion: None,
        effect: Change,
        on_cancel: Finish,
        speculative: false,
        explore: false,
        worker: true,
        icon: "↶",
        acp_kind: "edit",
    }
    Schedule = "schedule" {
        tier: Deferred,
        capability: "set, list, or cancel delayed or repeating session alarms",
        companion: None,
        effect: Change, // An alarm starts turns later on.
        on_cancel: Finish,
        speculative: false,
        explore: false,
        worker: false,
        icon: "◷",
        acp_kind: "other",
    }
}

impl Tool {
    /// `None` for a name the model made up and for tools of earlier versions,
    /// which old session logs still contain.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|tool| tool.name() == name)
    }

    pub const fn name(self) -> &'static str {
        self.traits().name
    }

    /// Nothing outside the conversation is modified, whatever the arguments.
    pub fn is_harmless(self) -> bool {
        self.traits().effect != Change
    }
}

/// `Tool::is_harmless` for a name. An unknown tool counts as harmful.
pub fn is_harmless(name: &str) -> bool {
    Tool::parse(name).is_some_and(Tool::is_harmless)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Relations between the fields that the compiler cannot check.
    #[test]
    fn traits_are_consistent() {
        for &tool in Tool::ALL {
            let traits = tool.traits();
            assert_eq!(Tool::parse(traits.name), Some(tool));
            if let Some(partner) = traits.companion {
                assert_eq!(partner.traits().companion, Some(tool), "{tool:?}");
                assert_eq!(partner.traits().tier, traits.tier, "{tool:?}");
            }
            if traits.speculative || traits.explore {
                assert!(tool.is_harmless(), "{tool:?} may change something");
            }
            if traits.speculative {
                assert_eq!(traits.on_cancel, StopWaiting, "{tool:?}");
            }
            // Leaving a change half done behind the user's back is never right.
            if traits.on_cancel == StopWaiting {
                assert!(tool.is_harmless(), "{tool:?}");
            }
            // The kinds the protocol defines.
            assert!(
                [
                    "read", "edit", "delete", "move", "search", "execute", "think", "fetch",
                    "other"
                ]
                .contains(&traits.acp_kind),
                "{tool:?}"
            );
        }
        assert_eq!(Tool::parse("write"), Some(Tool::Write));
        assert!(!is_harmless("write"));
    }
}
