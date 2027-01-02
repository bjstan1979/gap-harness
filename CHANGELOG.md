# Changelog

User-visible changes are grouped by release. Add new entries under **Unreleased**
using `### Added`, `### Changed`, `### Fixed` or `### Security` as needed.

See [release instructions](README.md#releases) · [中文发布流程](README.zh-CN.md#发布).

## [Unreleased]

### Added

- Support `*** Apply Patch File: <path>` in Codex Lark `edit` patches to apply
  locally generated `.patch` files or JSON `{path, before, after}` manifests
  (with `"before": null` for creating new files) atomically inside the
  workspace without retranscribing bulk or generated outputs through model
  tokens; Turn-0 workspace snapshots on large repositories also include a
  bounded 2-level directory file-count summary.
- Apply locally generated changes with `edit.patchFile` (1..20 workspace targets,
  with concurrent waves for disjoint patch batches) and import generated reports
  into new files with `write.sourceFile`. Both support per-file undo.
- Support optional inline `verify` (and `verify_timeout_sec`) on `write`,
  including `*** Verify: cmd` in Codex raw write mode, so newly created scripts
  can be written and verified in a single model turn.

### Changed

- Raised subagent default call budgets to 90 (`explore`) and 150 (`worker`)
  with top-level `max_calls` overrides up to 300, while reporting call budgets
  only when entering the low-remaining zone instead of announcing full headroom
  on turn 1.
- Clarified leaf subagent prompts and `<parent_request>` framing so subagents
  ignore parent orchestration directives (such as spawning nested subagents)
  and know workspace layout and preloaded files are already in context, removed
  prescriptive `repo_map` and `bash` workflow nudges from environment/tool
  descriptions, omitted `mcp_search`/`mcp_call` from subagent schemas when no
  MCP servers are configured, clarified `subagent` wait behavior, and prevented
  concurrent `worktree: false` workers from attributing sibling or parent
  workspace edits to their own `modified_files` and `outlines`.
- Restored `glob` and `history_ref` as resident tools, and restored
  `read.mode="outline"` and `grep.mode="symbols"` in advertised tool schemas
  and capability descriptions.
- Reverted `agent-speech-bridge` to emit summaries via its `<gap-speech>`
  output tag on completed turns instead of requiring an extra
  `submit_speech_summary` tool turn.
- Removed `edit.dryRun` preview mode, automatic repetitive Bash row sampling
  (`bash.fullOutput`), parent-request ContextBroker priority overrides, and
  automatic Bash numeric summary inheritance.
- Restored the earlier system instructions for exploration and editing.
- Large successful edit batches send compact receipts to the model. Detailed
  changes remain available through history. An unknown verification result
  keeps its status and output while the successful edit summary stays compact.
- The built-in tool definition budget increased by 50% to 27,000 characters
  total and 6,000 per tool.
- Inline edit checks now distinguish a failed command from a failed check,
  flag earlier nonzero steps observed in Bash, and report edit and verification
  errors separately in turn statistics.
- Repository maps and subagent prompts show top-level entries including docs.
- Sibling subagents now keep shared contracts, top-level `context_files`, and
  contract-referenced files ahead of task-specific files and per-worktree
  workspace paths, and use relative `AGENTS.md` scopes in subagent system
  prompts so sibling worktree turns share a consistent prompt prefix.

### Fixed

- Compact successful multi-file and large single-file Lark `edit` patch receipts
  just like JSON batch edits, keeping full diffs recoverable via `history_ref`
  and preserving verification output and warnings verbatim.
- Enforce configured subagent concurrency caps and event-driven sibling warmup
  on `subagent(action="start")` batches (matching `action="run"`), pre-dial and
  recycle route-affined Codex WebSocket connections across subagents, suppress
  unchanged declaration outlines, cap batch-wide subagent outline payload size,
  and guide 0-token turn completion when awaiting background workers.
- Tighten `auto_context` subagent inheritance to skip explicitly excluded or
  unrelated files and remind subagents not to re-read preloaded files; align
  root system prompt edit guidance with the active wire edit format (Lark patch
  vs JSON edit), encourage same-turn `*** Verify:` checks and parallel worker
  overlap for large separable components, and prevent git pathspec exclusions
  and session-authored verification scripts from triggering false unknown
  evidence notices.
- Removed `mcp_search` from read-only `explore` subagents (which do not have
  `mcp_call`) while keeping `web_search`/`web_fetch` available to explore
  subagents and `mcp_search`/`mcp_call` available to `worker` subagents when
  MCP servers are configured.
- Reduced low-call-budget `<channels>` notices to two tiers (entering low zone
  and entering critical <=5 zone) instead of repeating every turn.
- Bounded `pipelines` in `[process ...]` shell headers to 16 entries (with
  `pipelines_omitted` and failure preservation) so shell loops containing
  hundreds of pipes do not flood tool output with repeated exit arrays.
- Deduplicated repeated outside-cwd boundary notices per target path in live
  `<channels>` feedback so working in a temporary directory outside the repo
  warns once instead of repeating on every command.
- Turn statistics count rejected edit retries and malformed edit arguments
  even when the edit never reaches execution.

## [2.2.0] - 2027-01-01

### Added

- Plugin v2: long-lived stdio JSON-RPC plugins, tools, slash commands, hooks,
  dialogs, session storage, wake-ups and Python/JavaScript SDKs. Speech Bridge
  now supports `/speech`; Herdr can report state and session resume arguments.
- `grep` now uses gap-search for lookarounds, backreferences and multiline
  matches, with enclosing definitions, match summaries and diagnostics for misses.
- Custom providers can use the Anthropic Messages protocol. Root and child
  agents can load scoped repository instructions from `AGENTS.md`.

### Changed

- Use `write` for new files and `edit` for existing files. Line edits can bind
  to visible reads automatically. `glob` and `history_ref` are now deferred tools.
- Subagents have higher default call limits and report their remaining budget.
  Turn usage totals include successful in-process subagent calls.

### Fixed

- Preserve plugin entry IDs and timestamps on resume, retry failed saves and
  flush shutdown entries before switching sessions. Queued next-turn context
  no longer carries over to a different session.
- Plugin commands can wait for dialogs without blocking the TUI. Herdr retries
  undelivered state reports after a disconnect.
- Match explicit line breaks in folded regex alternatives and character classes,
  including mixed LF and CRLF patterns.
- Correct Anthropic thinking replay, effort selection and prompt caching.

### Security

- Keep matching tool gates closed when a configured gate plugin becomes unavailable.
- Improve credential redaction and enforce workspace boundaries for writes.

## [2.1.0] - 2027-01-01

### Changed

- Unified session model settings and centralized built-in tool dispatch.

### Fixed

- Escape dismisses completions before interrupting a running turn.
- Late ACP subagent command results no longer affect a newly selected provider.

[Unreleased]: https://github.com/bjstan1979/gap-harness/compare/v2.2.0...HEAD
[2.2.0]: https://github.com/bjstan1979/gap-harness/compare/v2.1.0...v2.2.0
[2.1.0]: https://github.com/bjstan1979/gap-harness/releases/tag/v2.1.0
