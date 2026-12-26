//! The slash command table behind completion and `/help`.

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
    pub takes_arg: bool,
    pub requires_arg: bool,
    pub subcommands: &'static [SlashSubcommand],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    pub label: String,
    pub usage: String,
    pub description: String,
    pub fill_text: String,
    pub run_text: String,
    pub submit_on_enter: bool,
    pub is_argument: bool,
    /// Replace from this character up to the cursor instead of everything.
    pub replaces_from: Option<usize>,
}

pub const SLASH_COMMANDS: &[SlashCommandSpec] = &[
    SlashCommandSpec {
        name: "/gap",
        usage: "[status|<goal|file>|clear]",
        description: "View, set (and send immediately), or clear persistent GAP goal",
        takes_arg: true,
        requires_arg: false,
        subcommands: &[
            SlashSubcommand {
                name: "status",
                description: "Show current GAP goal and review gate status",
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
        takes_arg: true,
        requires_arg: false,
        subcommands: &[SlashSubcommand {
            name: "list",
            description: "List undoable write/edit file snapshots",
        }],
    },
    SlashCommandSpec {
        name: "/compact",
        usage: "[focus]",
        description: "Manually compact older session history",
        takes_arg: true,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/compact-model",
        usage: "[id|status|clear]",
        description: "Select or clear model used for compaction",
        takes_arg: true,
        requires_arg: false,
        subcommands: &[
            SlashSubcommand {
                name: "status",
                description: "Show active compaction model and source",
            },
            SlashSubcommand {
                name: "clear",
                description: "Reset compaction model to follow active model",
            },
        ],
    },
    SlashCommandSpec {
        name: "/subagent-model",
        usage: "[id|worker|explore|status|clear]",
        description: "Pick subagent models (all, worker, explore; Ctrl+S saves)",
        takes_arg: true,
        requires_arg: false,
        subcommands: &[
            SlashSubcommand {
                name: "worker",
                description: "Open picker for worker subagent model",
            },
            SlashSubcommand {
                name: "explore",
                description: "Open picker for explore (fast) subagent model",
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
    SlashCommandSpec {
        name: "/worker-model",
        usage: "[id|parent|status|clear]",
        description: "Pick or set model for worker subagents (Ctrl+S saves)",
        takes_arg: true,
        requires_arg: false,
        subcommands: &[
            SlashSubcommand {
                name: "parent",
                description: "Pin worker subagents to the active parent model",
            },
            SlashSubcommand {
                name: "status",
                description: "Show active worker subagent model",
            },
            SlashSubcommand {
                name: "clear",
                description: "Reset worker model to inherit global subagent / active model",
            },
        ],
    },
    SlashCommandSpec {
        name: "/fast-model",
        usage: "[id|status|clear]",
        description: "Pick or set fast model for explore subagents (Ctrl+S saves)",
        takes_arg: true,
        requires_arg: false,
        subcommands: &[
            SlashSubcommand {
                name: "status",
                description: "Show active fast explore subagent model",
            },
            SlashSubcommand {
                name: "clear",
                description: "Reset fast model to inherit global subagent / GAP_FAST_MODEL",
            },
        ],
    },
    SlashCommandSpec {
        name: "/model",
        usage: "[id]",
        description: "Select model (Ctrl+S saves default)",
        takes_arg: true,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/theme",
        usage: "[id]",
        description: "Switch display theme (live preview)",
        takes_arg: true,
        requires_arg: false,
        subcommands: &[
            SlashSubcommand {
                name: "system",
                description: "System Default (follows terminal palette & background)",
            },
            SlashSubcommand {
                name: "tokyo-night",
                description: "Tokyo Night (dark · midnight indigo & cyan)",
            },
            SlashSubcommand {
                name: "vesper",
                description: "Vesper (OLED pure black · peppermint & peach)",
            },
            SlashSubcommand {
                name: "gruvbox-dark",
                description: "Gruvbox Dark (dark · warm earthy charcoal)",
            },
        ],
    },
    SlashCommandSpec {
        name: "/provider",
        usage: "<codebuddy|codex|custom>",
        description: "Switch active LLM provider",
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
        name: "/continue",
        usage: "",
        description: "Pick up an interrupted turn from its last completed step",
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/jobs",
        usage: "[<id>|cancel <id>|clear [id]]",
        description: "Open live background jobs window, or cancel/clear jobs",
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
        takes_arg: true,
        requires_arg: false,
        subcommands: &[SlashSubcommand {
            name: "list",
            description: "Show when alarms ring and what for",
        }],
    },
    SlashCommandSpec {
        name: "/diff",
        usage: "",
        description: "Show uncommitted changes in the workspace",
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/copy",
        usage: "",
        description: "Copy the last reply as Markdown",
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/effort",
        usage: "[model] [off|minimal|low|medium|high|xhigh|max|default]",
        description: "Set per-model thinking effort (Shift+Tab to cycle)",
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
        name: "/new",
        usage: "",
        description: "Start a fresh session in current directory",
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/resume",
        usage: "[id]",
        description: "Switch to a saved session (opens picker if empty)",
        takes_arg: true,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/session",
        usage: "",
        description: "Show current session info and resume command",
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/help",
        usage: "",
        description: "Show all slash commands",
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/hotkeys",
        usage: "",
        description: "Show all keyboard shortcuts",
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/quit",
        usage: "",
        description: "Exit gap-harness (alias: /exit)",
        takes_arg: false,
        requires_arg: false,
        subcommands: &[],
    },
    SlashCommandSpec {
        name: "/exit",
        usage: "",
        description: "Exit gap-harness",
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

pub fn help_text() -> String {
    let mut lines = vec!["Commands (type / for interactive autocomplete):".to_string()];
    for cmd in SLASH_COMMANDS {
        if cmd.name == "/exit" {
            continue;
        }
        let sig = if cmd.usage.is_empty() {
            cmd.name.to_string()
        } else {
            format!("{} {}", cmd.name, cmd.usage)
        };
        lines.push(format!("  {sig:<34} {}", cmd.description));
    }
    lines.push("  !<command> runs a shell command yourself; @ completes workspace files.\n  Tip: run /hotkeys to view all keyboard shortcuts.".into());
    lines.join("\n")
}
