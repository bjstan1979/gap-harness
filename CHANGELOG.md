# Changelog

User-visible changes are grouped by release. Add new entries under **Unreleased**
using `### Added`, `### Changed`, `### Fixed` or `### Security` as needed.
See [release instructions](README.md#releases) · [中文发布流程](README.zh-CN.md#发布).

## [Unreleased]

### Changed

- Inline edit checks now distinguish a failed command from a failed check,
  flag earlier nonzero steps observed in Bash, and report edit and verification
  errors separately in turn statistics.
- Repository maps and subagent prompts show top-level entries including docs.
  Automatic context prioritizes files the parent read and named in the request.
- Speech Bridge now stages a spoken summary through a tool and plays it only
  after the turn succeeds. Update the host and plugin together.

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
