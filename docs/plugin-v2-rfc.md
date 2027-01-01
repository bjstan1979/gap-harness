# Gap Harness Plugin System v2 RFC

Status: **Phase 1–3 Implemented** (v1 backwards compatible)

## 1. Goals and Non-Goals

Gap Harness is a standalone single-binary Rust coding-agent harness (~14 MiB, Linux + Windows portable) built around **Thin Harness, Thick Model**, **KV-cache stability**, and **explicit opt-in trust**.

This RFC evolves Gap Harness's v1 plugin hook (`turn.completed` one-shot subprocess) into a Pi-inspired, language-agnostic extension system without embedding a JS/WASM runtime or breaking single-binary portability.

### Goals
- **100% v1 backwards compatibility**: Existing `api_version: 1` one-shot plugins (e.g. `agent-speech-bridge`) continue working unchanged.
- **Long-lived bidirectional JSON-RPC 2.0 (`api_version: 2`)**: Language-agnostic (`Python`, `Node`, `Rust`, `Go`, etc.) over LF-delimited JSONL stdio, inspired by LSP, MCP, and Pi's RPC mode.
- **Zero overhead on hot paths**: Manifest-first capability & event routing — unsubscribed events never trigger IPC.
- **Cross-mode architecture**: Unified `PluginHost` owned by `AgentRuntime`, working across **TUI**, **Headless** (`-p` / `--json` / `--supervise` / `--stay`), and **ACP** (`--acp`), gated per plugin via `modes`.
- **Fault isolation & observability**: One broken manifest or crashed plugin never disables healthy plugins; per-plugin `stderr` ring buffer viewable via `/plugin logs <id>`.
- **KV-cache and security discipline**: Structured prompt section injection instead of arbitrary static-prefix mutation; `secrets::strip` by default with explicit `${ENV:VAR}` opt-in; no silent workspace auto-execution.

### Explicit Non-Goals (vs. Pi)
- **No in-process JS/TS runtime or native Rust ABI `.so`/`.dll` plugins**.
- **No arbitrary cross-process TUI widget trees or custom Vim editors** (`ctx.ui.custom`, `setEditorComponent`, `setFooter`). Instead, expose a clean declarative UI protocol (`notify`, `status`, `widget`, `confirm`, `select`, `input`, `pager`) similar to Pi's RPC Extension UI.
- **No per-token streaming IPC hooks** (`message_update`, `provider_stream_event`). Use `GAP_CACHE_TRACE=1` / `GAP_CODEX_TIMING=1` for wire debugging.
- **No silent shadowing of built-in tools** (avoiding tool-name races). Use `tool.before_call` / `tool.after_result` hooks by default.

---

## 2. Discovery, Configuration, and CLI

### Locations & Enablement
- User plugin directory: `<root>/plugins/<id>/plugin.json` (where `<root>` is `${GAP_HOME:-$HOME}/.gap-harness`, or portable `.gap-harness` beside `gap-harness.exe` on Windows).
- Configuration file: `<root>/plugins.json`. Supports both formats:
  - **v1 array format** (preserved):
    ```json
    ["agent-speech-bridge", "herdr-agent-state"]
    ```
  - **v2 object format** (adds per-plugin config):
    ```json
    {
      "enabled": ["agent-speech-bridge", "herdr-agent-state"],
      "config": {
        "agent-speech-bridge": { "windows_user": "Administrator" }
      }
    }
    ```
- **CLI flags**:
  - `--plugin <PATH>` (repeatable): Load an explicit plugin directory or `plugin.json` path for this run without copying it into `<root>/plugins/`.
  - `--no-plugins`: Disable all plugins for this run (safe mode).

### Fault Isolation
- Each enabled or CLI-specified plugin is validated and loaded independently.
- If plugin A has a malformed manifest, missing executable, or crashes at runtime, plugin A is marked `errored` with a human-readable diagnostic and notice, while healthy plugin B continues normally.
- Enabling a healthy plugin via `/plugin enable <id>` validates only the target plugin and checks for conflicts against currently valid enabled plugins (never blocked by another broken plugin).

---

## 3. Manifest Schema (`plugin.json`)

### `api_version: 1` (One-shot — preserved)
Unchanged from v1 (`event: "turn.completed"`, optional `output` trailer field, `command` / `windows_command`, `timeout_ms`). Also accepts optional `modes` (defaults to `["tui"]` for v1 backwards compatibility).

### `api_version: 2` (Long-lived stdio JSON-RPC 2.0)

```json
{
  "id": "herdr-agent-state",
  "api_version": 2,
  "transport": "stdio",
  "description": "Report agent working/blocked/idle state to Herdr",
  "modes": ["tui", "headless", "acp"],
  "command": ["/usr/bin/python3", "-u", "plugin.py"],
  "windows_command": ["${USERPROFILE}/AppData/Local/Programs/Python/Python311/python.exe", "-u", "plugin.py"],
  "env": {
    "HERDR_ENV": "${ENV:HERDR_ENV}",
    "HERDR_SOCKET_PATH": "${ENV:HERDR_SOCKET_PATH}",
    "HERDR_PANE_ID": "${ENV:HERDR_PANE_ID}"
  },
  "startup_timeout_ms": 5000,
  "request_timeout_ms": 10000,
  "capabilities": {
    "events": [
      "session.start",
      "session.shutdown",
      "before_turn",
      "agent.settled",
      "ui_prompt.start",
      "ui_prompt.end"
    ],
    "ui": ["notify", "status"],
    "tools": false,
    "commands": false,
    "session_entries": false,
    "send_message": false
  },
  "output": {
    "name": "speech",
    "max_chars": 400,
    "instruction": "Optional final trailer instruction..."
  }
}
```

Field notes:
- `id`: 1–64 chars `[a-z0-9-]`, must match directory name when installed under `<root>/plugins/<id>/`.
- `transport`: `"stdio"` (default for v2) or `"oneshot"`.
- `modes`: subset of `["tui", "headless", "acp"]`. Defaults to `["tui", "headless", "acp"]` for v2, `["tui"]` for v1.
- `env`: Optional map of extra env vars. Values must be `${ENV:VAR}` references (resolved at spawn time; missing optional env refs with `${ENV?:VAR}` are skipped cleanly rather than failing startup). Provider credentials remain stripped via `secrets::strip`.
- `capabilities.events`: List of subscribed event names (or `{ "name": "tool.before_call", "tools": ["bash", "edit"] }` filter objects in Phase 2).
- `startup_timeout_ms`: 500–30000 (default 5000).
- `request_timeout_ms`: 500–60000 (default 10000).
- `output`: Optional v1-style structured trailer field still supported in v2 when desired.

---

## 4. Wire Protocol (v2 `stdio` JSON-RPC 2.0)

### Framing
- Strict **JSONL**: one UTF-8 JSON object per line terminated by `\n` (LF). Optional trailing `\r` stripped on read.
- Maximum single message size: **4 MiB**.
- `stdout` is strictly reserved for protocol JSONL messages.
- `stderr` is captured asynchronously by the host into a per-plugin ring buffer (last 200 lines, 64 KiB cap), inspectable via `/plugin logs <id>`.

### Message Types
Standard JSON-RPC 2.0 (`"jsonrpc": "2.0"`):
- **Request** (expects response): `{"jsonrpc":"2.0","id":1,"method":"...","params":{...}}`
- **Response (ok)**: `{"jsonrpc":"2.0","id":1,"result":{...}}`
- **Response (error)**: `{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"..."}}`
- **Notification** (no `id`, fire-and-forget): `{"jsonrpc":"2.0","method":"...","params":{...}}`

Request IDs are namespaced by sender (`host` uses numeric IDs `1, 2, ...`; `plugin` uses string IDs `"p-1", ...` or numeric IDs tracked on separate tables) so host and plugin can initiate bidirectional calls concurrently without collision.

---

## 5. Lifecycle & Method Reference

### 5.1 Host → Plugin (Phase 1 — Implemented)

#### `initialize` (Request)
Sent once right after spawning the child process.
```json
// Params
{
  "api_version": 2,
  "host": { "name": "gap-harness", "version": "2.1.0" },
  "plugin_id": "herdr-agent-state",
  "mode": "tui",
  "has_ui": true,
  "cwd": "/path/to/workspace",
  "session_id": "uuid",
  "session_file": "/path/to/session.jsonl",
  "config": {}
}

// Result
{
  "ok": true,
  "name": "Herdr Agent State",
  "version": "1.0.0",
  "events": ["session.start", "before_turn", "agent.settled", "session.shutdown"]
}
```
If `events` is returned, it must be a subset of `capabilities.events` (or narrows the manifest list).

#### `event/session_start` (Request)
Fired when a session begins, resumes, switches, or reloads.
```json
// Params
{
  "reason": "startup",
  "cwd": "/path/to/workspace",
  "session_id": "uuid",
  "session_file": "/path/to/session.jsonl",
  "mode": "tui",
  "model": "gpt-5.4",
  "provider": "codex"
}
// Result: {} (or null)
```

#### `event/before_turn` (Request — Actionable)
Fired before the model request loop begins for a user turn.
```json
// Params
{
  "turn_id": "uuid",
  "session_id": "uuid",
  "cwd": "/path/to/workspace",
  "model": "gpt-5.4",
  "provider": "codex",
  "prompt": "user message text"
}

// Result (all fields optional)
{
  "prompt_sections": [
    { "tag": "herdr-rules", "content": "Do not poll with sleep..." }
  ],
  "message": "Optional additional turn context"
}
```
Host appends returned `prompt_sections` deterministically (bounded to 8 KiB per plugin) and/or injects turn context without rewriting the static core harness prefix.

#### `event/agent_settled` (Request — Notification)
Fired after a turn fully settles (completed, cancelled, interrupted, failed, or budget_exhausted) — corresponding to Pi's `agent_settled`, upgrading v1 `turn.completed`.
```json
// Params
{
  "turn_id": "uuid",
  "session_id": "uuid",
  "status": "completed",
  "aborted": false,
  "final_text": "Assistant final answer text...",
  "outputs": { "speech": "Optional extracted trailer value" }
}
// Result: { "ok": true } (or {})
```
Note: `v1` plugins still receive the legacy `{"api_version":1,"event":"turn.completed","turn_id":"...","output":{...}}` payload only when `status == "completed"`.

#### `event/ui_prompt_start` / `event/ui_prompt_end` (Notification)
Fired when the UI enters/leaves a blocking user prompt (e.g., overlay picker or Phase 2 plugin dialog), allowing status plugins like `herdr-agent-state` to report `blocked` vs `working` / `idle`.
```json
// Params (start)
{ "kind": "picker", "title": "Select model" }
// Params (end)
{}
```

#### `event/session_shutdown` (Request)
Fired on exit, `/plugin reload`, or session switch with a bounded graceful drain budget (default 1500 ms).
```json
// Params
{ "reason": "quit", "session_id": "uuid" }
// Result: {}
```

#### `shutdown` (Request)
Sent before closing child `stdin`. Host waits briefly for exit, then terminates the process (`kill_on_drop`).

---

### 5.2 Plugin → Host (Phase 1 — Implemented)

#### `ui/notify` (Notification)
Requires `capabilities.ui` to include `"notify"`.
```json
{
  "jsonrpc": "2.0",
  "method": "ui/notify",
  "params": { "level": "info", "message": "Connected to Herdr" }
}
```
- `level`: `"info" | "warning" | "error"`.
- TUI pushes a system notice; Headless logs to `stderr` (or NDJSON event if applicable); ACP logs to `stderr`.

#### `ui/status` (Notification)
Requires `capabilities.ui` to include `"status"`.
```json
{
  "jsonrpc": "2.0",
  "method": "ui/status",
  "params": { "key": "herdr", "text": "watch:2" }
}
```
- Setting `text` to `null` or `""` clears that key's HUD status badge.
- Rendered compactly in the TUI HUD bar (clipped to keep HUD within terminal width).

---

### 5.3 Phase 2 Methods (Implemented — Tools, Gates, Commands, Dialogs)

- **Tool Registration**: `initialize` returns `tools: [{ name, description, parameters, tier: "deferred"|"resident", prompt_snippet, prompt_guidelines, concurrency: "parallel"|"sequential" }]` → registered into `ToolFaceState` (`tool_search`). Built-in tool shadowing is rejected.
- **Tool Execution**: `tool/execute` receives `{ turn_id, tool_call_id, name, arguments }`. Use the host-provided `turn_id` to correlate calls with `agent.settled`. The tool request supports `$/cancelRequest` & `tool/progress` notifications, and returns `{ content, is_error?, terminate? }`.
- **Tool Interception**:
  - `event/tool_before_call`: `{ tool_call_id, tool_name, input }` → `{ block: true, reason, terminate? }` or `{ input: patched }`. **Fail-closed on timeout/error.** Disables speculative execution for subscribed tools and runs sequentially in preflight.
  - `event/tool_after_result`: `{ tool_call_id, tool_name, input, content, is_error, process? }` → partial patch `{ content?, is_error?, process? }` preserving `process` unless explicitly replaced.
- **Input Interception**: `event/input` (`{ text, source }`) → `{ action: "continue" | "transform" | "handled", text? }`.
- **Slash Commands**: `initialize` returns `commands: [{ name, description, usage, takes_arg?, requires_arg?, subcommands }]` (colliding names auto-suffixed like `/cmd:2` to protect built-ins); host invokes `command/execute` returning `{ notice?, prompt? }`.
- **Declarative UI**: `ui/widget` (lines above editor, auto-cleared on reload/shutdown/crash), blocking `ui/confirm` / `ui/select` / `ui/input` (with optional `timeout_ms`, returning `{ cancelled: true }` when `has_ui == false`).

### 5.4 Phase 3 Methods (Implemented — Persistence, Async Wake-up, Compaction/Context, SDK)

- **Session Persistence** (`capabilities.session_entries: true`):
  - `session/append_entry` (`{ kind, data }`, data ≤ 64 KiB) → queues a `PluginEntry` for the session JSONL (never enters LLM context, survives compaction & resume). The returned `id` and `timestamp` are preserved independently of the journal row identity. Acknowledgement means accepted in memory, not yet synced to disk. Failed writes retain pending entries for retry; shutdown hooks run before the final flush.
  - `session/get_entries` (`{ kind?, limit? }`) → returns plugin-owned entries from the active session (rehydrated automatically on startup and session switch).
- **Async Wake-up** (`capabilities.send_message: true`):
  - `agent/send_message` (`{ content, deliver_as: "steer" | "follow_up" | "next_turn", trigger_turn?: bool }`):
    - `"next_turn"` queues into the next user turn's `[Plugin context]` without interrupting or triggering. The queue survives a plugin reload but is discarded on session switch.
    - `"steer"` / `"follow_up"` wires into TUI `steer_tx` / `follow_up_queue` / idle `launch`, and wakes Headless `--stay` immediately when `trigger_turn: true`.
- **Actionable Settle & Context / Compaction / Model Events**:
  - `event/turn_before_settle`: `{ turn_id, session_id, cwd, model, provider, final_text, continuation_count, continue, message }` → `{ continue?: bool, message?: string }` (hard capped at 3 continuations per turn).
  - `event/session_before_compact`: `{ reason, messages_to_summarize, total_active_messages, custom_instructions, first_id, last_id }` → `{ cancel: true, reason? }` or `{ summary: "..." }` (skips built-in summarizer LLM).
  - `event/session_compacted`: notification `{ reason, summary, kept_from_index, from_plugin }`.
  - `event/context_transform`: `{ messages }` → `{ messages }` (non-destructive projection right before provider request; system prompt and tool declarations stay owned by harness).
  - `event/model_changed` & `event/effort_changed`: notifications on model / reasoning effort changes.
- **Zero-Dependency SDKs**: Single-file helpers shipped at `plugins/sdk/gap_plugin.py` (Python 3 stdlib) and `plugins/sdk/gap_plugin.mjs` (Node.js ESM).
