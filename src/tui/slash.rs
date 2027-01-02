//! The slash command table behind completion and `/help`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandCategory {
    Session,
    Model,
    Workspace,
    Interface,
    System,
}

impl CommandCategory {
    pub const ALL: [CommandCategory; 5] = [
        Self::Session,
        Self::Model,
        Self::Workspace,
        Self::Interface,
        Self::System,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Session => "Session",
            Self::Model => "Model & Auth",
            Self::Workspace => "Workspace & Agent",
            Self::Interface => "Interface",
            Self::System => "Help & System",
        }
    }

    pub fn short_tag(self) -> &'static str {
        match self {
            Self::Session => "Session",
            Self::Model => "Model",
            Self::Workspace => "Workspace",
            Self::Interface => "UI",
            Self::System => "System",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SlashSubcommand {
    pub name: &'static str,
    pub description: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct SlashCommandSpec {
    pub name: &'static str,
    pub usage: &'static str,
    pub description: &'static str,
    pub category: CommandCategory,
    pub takes_arg: bool,
    pub requires_arg: bool,
    pub subcommands: &'static [SlashSubcommand],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    pub label: String,
    pub usage: String,
    pub description: String,
    pub category: Option<CommandCategory>,
    pub fill_text: String,
    pub run_text: String,
    pub submit_on_enter: bool,
    pub is_argument: bool,
    /// Replace from this character up to the cursor instead of everything.
    pub replaces_from: Option<usize>,
}

pub const SLASH_COMMANDS: &[SlashCommandSpec] = &[
    // ── Session ──────────────────────────────────────────────────────────────
    SlashCommandSpec {
        name: "/new",
        usage: "",
        description: "Start a fresh session in current directory",
        category: CommandCategory::Session,
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/resume",
        usage: "[id]",
        description: "Switch to a saved session (opens picker if empty)",
        category: CommandCategory::Session,
        takes_arg: true,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/session",
        usage: "",
        description: "Show current session info and resume command",
        category: CommandCategory::Session,
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/compact",
        usage: "[focus]",
        description: "Manually compact older session history",
        category: CommandCategory::Session,
        takes_arg: true,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/continue",
        usage: "",
        description: "Pick up an interrupted turn from its last completed step",
        category: CommandCategory::Session,
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    // ── Model & Auth ─────────────────────────────────────────────────────────
    SlashCommandSpec {
        name: "/model",
        usage: "[id]",
        description: "Select model (Ctrl+S saves default)",
        category: CommandCategory::Model,
        takes_arg: true,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/effort",
        usage: "[model] [off|minimal|low|medium|high|xhigh|max|ultra|persistent|default]",
        description: "Set per-model thinking effort (Shift+Tab to cycle)",
        category: CommandCategory::Model,
        takes_arg: true,
        requires_arg: false,
        subcommands: &[
            SlashSubcommand {
                name: "off",
                description: "Disable thinking where supported",
            },
            SlashSubcommand {
                name: "minimal",
                description: "Fastest (clamped to low on GPT-6.x)",
            },
            SlashSubcommand {
                name: "low",
                description: "Light reasoning",
            },
            SlashSubcommand {
                name: "medium",
                description: "Balanced",
            },
            SlashSubcommand {
                name: "high",
                description: "Thorough",
            },
            SlashSubcommand {
                name: "xhigh",
                description: "Very thorough, where the model offers it",
            },
            SlashSubcommand {
                name: "max",
                description: "Maximum reasoning, where the model offers it",
            },
            SlashSubcommand {
                name: "default",
                description: "Let the provider decide",
            },
        ],
    },
    SlashCommandSpec {
        name: "/provider",
        usage: "<codebuddy|codex|custom>",
        description: "Switch active LLM provider",
        category: CommandCategory::Model,
        takes_arg: true,
        requires_arg: true,
        subcommands: &[
            SlashSubcommand {
                name: "codebuddy",
                description: "Use CodeBuddy OAuth provider",
            },
            SlashSubcommand {
                name: "codex",
                description: "Use OpenAI Codex OAuth provider",
            },
            SlashSubcommand {
                name: "custom",
                description: "Use OpenAI-compatible endpoints from providers.json",
            },
        ],
    },
    SlashCommandSpec {
        name: "/account",
        usage: "[name|list|rename|remove]",
        description: "Switch or manage saved accounts for the active provider",
        category: CommandCategory::Model,
        takes_arg: true,
        requires_arg: false,
        subcommands: &[
            SlashSubcommand {
                name: "list",
                description: "List saved accounts for the active provider",
            },
            SlashSubcommand {
                name: "rename",
                description: "Rename a saved account (/account rename <old> <new>)",
            },
            SlashSubcommand {
                name: "remove",
                description: "Delete a saved account (/account remove <name>)",
            },
        ],
    },
    SlashCommandSpec {
        name: "/login",
        usage: "[codebuddy|codex|codex-device] [name]",
        description: "Authenticate and save an OAuth account (supports multiple accounts)",
        category: CommandCategory::Model,
        takes_arg: true,
        requires_arg: false,
        subcommands: &[
            SlashSubcommand {
                name: "codebuddy",
                description: "CodeBuddy IOA OAuth browser login",
            },
            SlashSubcommand {
                name: "codex",
                description: "Codex PKCE browser OAuth login",
            },
            SlashSubcommand {
                name: "codex-device",
                description: "Codex Device Code login (headless/SSH)",
            },
        ],
    },
    SlashCommandSpec {
        name: "/compact-model",
        usage: "[id|status|clear]",
        description: "Save or clear the compaction model",
        category: CommandCategory::Model,
        takes_arg: true,
        requires_arg: false,
        subcommands: &[
            SlashSubcommand {
                name: "status",
                description: "Show active compaction model and source",
            },
            SlashSubcommand {
                name: "clear",
                description: "Clear saved model and use environment or active model",
            },
        ],
    },
    SlashCommandSpec {
        name: "/subagent-model",
        usage: "[id|worker|explore|status|clear]",
        description: "Pick or set subagent models (all, worker, explore; Ctrl+S saves)",
        category: CommandCategory::Model,
        takes_arg: true,
        requires_arg: false,
        subcommands: &[
            SlashSubcommand {
                name: "worker",
                description: "Pick or set worker subagent model (worker [id|parent|status|clear])",
            },
            SlashSubcommand {
                name: "explore",
                description: "Pick or set explore/fast subagent model (explore [id|status|clear])",
            },
            SlashSubcommand {
                name: "status",
                description: "Show effective models for all, worker, and explore subagents",
            },
            SlashSubcommand {
                name: "clear",
                description: "Reset global subagent model (use 'clear all' to reset all 3)",
            },
        ],
    },
    // ── Workspace & Agent ────────────────────────────────────────────────────
    SlashCommandSpec {
        name: "/gap",
        usage: "[status|<goal|file>|clear]",
        description: "View, set (and send immediately), or clear persistent GAP goal",
        category: CommandCategory::Workspace,
        takes_arg: true,
        requires_arg: false,
        subcommands: &[
            SlashSubcommand {
                name: "status",
                description: "Show current GAP goal and status",
            },
            SlashSubcommand {
                name: "clear",
                description: "Clear persistent long-term goal",
            },
        ],
    },
    SlashCommandSpec {
        name: "/undo",
        usage: "[list|<N>|<path>|--force]",
        description: "Undo recent write/edit file changes (opens picker if empty)",
        category: CommandCategory::Workspace,
        takes_arg: true,
        requires_arg: false,
        subcommands: &[SlashSubcommand {
            name: "list",
            description: "List undoable write/edit file snapshots",
        }],
    },
    SlashCommandSpec {
        name: "/diff",
        usage: "",
        description: "Show uncommitted changes in the workspace",
        category: CommandCategory::Workspace,
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/subagents",
        usage: "[<name|id>]",
        description: "Open live subagents detail panel (F3)",
        category: CommandCategory::Workspace,
        takes_arg: true,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/jobs",
        usage: "[<id>|cancel <id>|clear [id]]",
        description: "Open live background jobs window, or cancel/clear jobs",
        category: CommandCategory::Workspace,
        takes_arg: true,
        requires_arg: false,
        subcommands: &[
            SlashSubcommand {
                name: "list",
                description: "Open live background jobs window",
            },
            SlashSubcommand {
                name: "status",
                description: "Jump to a specific background job by ID or prefix",
            },
            SlashSubcommand {
                name: "cancel",
                description: "Cancel a running background job by ID or prefix",
            },
            SlashSubcommand {
                name: "clear",
                description: "Clear finished background jobs (all, or by ID/prefix)",
            },
        ],
    },
    SlashCommandSpec {
        name: "/schedule",
        usage: "[list|cancel <id|all>]",
        description: "Show or cancel the alarms the agent has set",
        category: CommandCategory::Workspace,
        takes_arg: true,
        requires_arg: false,
        subcommands: &[SlashSubcommand {
            name: "list",
            description: "Show when alarms ring and what for",
        }],
    },
    SlashCommandSpec {
        name: "/tools",
        usage: "",
        description: "Show tool face status, live/dormant state, and call counts",
        category: CommandCategory::Workspace,
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    // ── Interface ────────────────────────────────────────────────────────────
    SlashCommandSpec {
        name: "/plugin",
        usage: "[list|status|reload|logs <id>|enable <id>|disable <id>]",
        description: "Manage installed plugins",
        category: CommandCategory::Interface,
        takes_arg: true,
        requires_arg: false,
        subcommands: &[
            SlashSubcommand {
                name: "list",
                description: "Show installed plugins",
            },
            SlashSubcommand {
                name: "status",
                description: "Show active plugin states and events",
            },
            SlashSubcommand {
                name: "reload",
                description: "Reload plugin manifests and restart v2 plugins",
            },
            SlashSubcommand {
                name: "logs",
                description: "View captured stderr logs for a plugin",
            },
            SlashSubcommand {
                name: "enable",
                description: "Enable a trusted plugin by ID",
            },
            SlashSubcommand {
                name: "disable",
                description: "Disable a plugin by ID",
            },
        ],
    },
    SlashCommandSpec {
        name: "/theme",
        usage: "[id]",
        description: "Switch display theme (live preview)",
        category: CommandCategory::Interface,
        takes_arg: true,
        requires_arg: false,
        subcommands: &[
            SlashSubcommand {
                name: "system",
                description: "System Default (follows terminal palette & background)",
            },
            SlashSubcommand {
                name: "tokyo-night",
                description: "Tokyo Night (blue slate · clear blue focus)",
            },
            SlashSubcommand {
                name: "vesper",
                description: "Vesper (soft graphite · muted teal focus)",
            },
            SlashSubcommand {
                name: "gruvbox-dark",
                description: "Gruvbox Dark (warm charcoal · muted mauve focus)",
            },
        ],
    },
    SlashCommandSpec {
        name: "/copy",
        usage: "",
        description: "Copy the last reply as Markdown",
        category: CommandCategory::Interface,
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    // ── Help & System ────────────────────────────────────────────────────────
    SlashCommandSpec {
        name: "/help",
        usage: "",
        description: "Show all slash commands",
        category: CommandCategory::System,
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/hotkeys",
        usage: "",
        description: "Show all keyboard shortcuts",
        category: CommandCategory::System,
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/quit",
        usage: "",
        description: "Exit gap-harness (alias: /exit)",
        category: CommandCategory::System,
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/exit",
        usage: "",
        description: "Exit gap-harness",
        category: CommandCategory::System,
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
];

/// `/word` with an optional argument, as opposed to a path such as `/etc/hosts`.
pub fn is_command(text: &str) -> bool {
    text.strip_prefix('/').is_some_and(|rest| {
        let word = rest.split(char::is_whitespace).next().unwrap_or_default();
        !word.contains('/') && (!text.trim().contains('\n') || is_known(&format!("/{word}")))
    })
}

pub fn is_known(name: &str) -> bool {
    matches!(name, "/clear" | "/status") || SLASH_COMMANDS.iter().any(|c| c.name == name)
}
