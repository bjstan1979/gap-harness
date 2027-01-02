# Gap Harness

[中文指南](README.zh-CN.md) · [Changelog](CHANGELOG.md) · [Releases](https://github.com/bjstan1979/gap-harness/releases) · [Configuration](docs/configuration.en.md) · [Evidence](docs/evidence.md) · [Evaluation](evals/PLAN.md)

Gap Harness is a deterministic, high-signal Rust coding-agent harness (~16 MiB single binary, zero C parser dependencies) built to help capable models complete real engineering tasks faster and more accurately across the terminal, scripts, and ACP editors.

> **Agent-first by design**: Our primary user is the agent itself—only a harness that serves the agent well enables the agent to serve humans better.

## Philosophy & Goal

Instead of boxing models into rigid workflow graphs or repetitive nudges, Gap Harness puts engineering rigor into deterministic infrastructure—handing the model sharper tools, ground-truth observations, and a dependable execution core while keeping judgment and planning in the model's hands.

- **Efficient — Native Tooling Built for Agent Speed & Recall**:
  - **Purpose-built `gap-search` engine & high-signal `grep`**: Zero-fork pure Rust search combining linear-time `regex-automata`, linear NFA lookarounds, and a step-budgeted backtracker for backreferences/atomic groups/possessive quantifiers (ReDoS-safe), with explicit multiline matching (`\n` / `(?s)`, CRLF-aware) and comma-separated/`!` negated globs. Output is tailored to save agent turns: `path:N=` enclosing definition headers on matches, fair per-file hit sharing with definition summaries when capped, and `variants` alternative readings on misses (distinguishing unsearched/skipped paths from true misses).
  - **Surgical edits & low-noise execution**: Two-tier tool face (9 resident + 12 on-demand via `tool_search`) to preserve Turn-1 KV-cache; `edit` with inline `verify` and journal-backed draft `retry` (fix one field without resending code); parallel conflict-free tool waves, auto-yielding long commands (`yield_ms`), Codex WebSocket reuse & delta continuation, and in-process concurrent / DAG `subagent` workers with worktree-safe `ContextBroker` preloading.
- **Accurate — Synchronous, Ground-Truth Feedback**:
  - Deterministic `ProcessStatus` + Bash `PIPESTATUS` capture (catching masked pipeline failures and exit-code/output conflicts synchronously in the tool reply);
  - Hash-verified file views, atomic multi-file `edit` preflight, and in-memory local `undo`;
  - Quiet epistemic evidence tracking that speaks up only when a prior pass loses validity, conflicts with output, or loops, backed by durable JSONL session journaling, archive paging, and `--supervise` / `--recover` crash recovery.
- **Restrained Core, Open Extension Boundary**:
  - Leave judgment to the model: no rigid workflow state machines, no unrequested reasoning-effort downgrades, and no mid-turn history pruning.
  - Keep the core binary stable and cross-provider (Codex, CodeBuddy, custom OpenAI & Anthropic) across TUI, Headless, and ACP, while extending workflows and integrations out-of-process via Plugin v2 (stdio JSON-RPC 2.0 tools, hooks, commands, declarative UI, session persistence, and async wake-up).

## Run it

Download a Linux or Windows build from [Releases](https://github.com/bjstan1979/gap-harness/releases) and put the executable on your `PATH`. To build from source, use stable Rust and run `cargo build --release --locked` (the single binary is written to `target/release/`).

On Windows, put the GNU or MSVC `.exe` in a writable folder. The first launch creates `.gap-harness` beside the `.exe`, even when started from another directory. Sign in with `/login` or edit `providers.json`. Move the whole folder to keep your settings; share only the `.exe` with colleagues. Set `GAP_HOME` to your profile directory to keep using an existing profile.

**Use a trusted workspace.** By design, the agent executes commands and accesses files without interactive approval prompts. Use a restricted account, container, or `--sandbox workspace-write` for untrusted inputs or unattended runs. Session logs can contain sensitive tool output.

On Linux with bubblewrap, run `gap-harness --sandbox workspace-write` to restrict shell, background job and native file tool writes to the working directory (including `-C`). This still allows reads and network access. The existing `GAP_SHELL_WRITE_ROOT` setting now also covers `write`, `edit` and `undo`. See [scope and limitations](docs/configuration.en.md#workspace-writes).

Tool processes no longer inherit configured provider key variables by default. A nested CLI started through Bash may need an explicit opt-in such as `GAP_TOOL_ENV_ALLOW=MY_API_KEY`. This grants the variable to **all** tool processes for that run. Prefer in-process subagents when possible.

```sh
gap-harness --login codex
gap-harness -P codex --list-models
gap-harness -P codex "Find the cause of the failing test and verify the fix"
```

CodeBuddy supports `--login codebuddy`. For any OpenAI-compatible Chat Completions server, save the following as `~/.gap-harness/providers.json`, replace the URL and model ID, and set `MY_API_KEY` in your environment (see [docs/custom-providers.en.md](docs/custom-providers.en.md)):

```json
{
  "providers": {
    "team": {
      "base_url": "https://api.example.com/v1",
      "api_key_env": "MY_API_KEY",
      "models": [{"id": "example-model", "context_window": 128000}]
    }
  }
}
```

```sh
gap-harness -P custom -m team/example-model
```

For Anthropic Messages, add `"protocol": "anthropic"` alongside `base_url` in the provider entry. Set the URL to the service root or its `/v1` endpoint. The official Anthropic endpoint enables automatic prompt caching. Gateways can opt in with `"prompt_caching": true`. Gap selects adaptive thinking for Claude Opus and Sonnet 4.6 and Claude 4.7 or later. For aliases, set `thinking_mode` to `adaptive` or `budget` in the model entry.

Gap includes [project instructions](docs/configuration.en.md#project-instructions) from `AGENTS.md` in the system prompt at runtime startup. It reads up to 16 KiB from the Git root through the working directory, giving closer files priority. Review these files before opening unfamiliar projects.

## Work with a session

| Goal | Command |
|---|---|
| Continue in this directory | `gap-harness -c` |
| Inspect uncommitted changes in TUI | `/diff` |
| Set a persistent session goal | `/gap Preserve the public API` |
| Browse or delete earlier sessions | `/resume` (`Tab` switches scope; press `Delete` twice to remove in place) |
| Run headless and stream NDJSON events | `gap-harness --json -p "Run the tests and summarize failures"` |
| Answer without model tool calls | `gap-harness --no-tools -p "Explain this text"` |
| Run unattended with crash/outage restarts | `gap-harness --supervise --session id -p "Fix and verify tests"` |
| Recover an interrupted run | `gap-harness --session ID --recover` |
| Connect an ACP editor over stdio | `gap-harness --acp` |

A goal set with `/gap` or `--gap-goal` persists across compaction and resume (`/gap status` to inspect, `/gap clear` to remove). When a goal is active and tools are available, the main agent gets one final goal-check request before delivering its answer (subject to turn budget): it can continue with tools, revise the answer, or approve a complete draft verbatim without regenerating it.

During a turn in TUI:
- `Enter` queues a message; `Alt+M` steers immediately; `Alt+↑` pops queued text back to the editor; `Alt+X` clears the queue.
- `F2` cycles background job views (details → hide both → inline preview → hide preview); `/jobs` opens details directly.
- `F3` hides or shows the live subagent status panel without stopping workers.
- `Shift+Tab` cycles reasoning effort; `Ctrl+L` opens `/model`; `/hotkeys` lists all shortcuts; `/plugin` manages optional interactive turn plugins (see [plugins/README.md](plugins/README.md)).

## Tools and execution

To keep Turn-1 wire schemas lean and preserve prompt KV-cache stability, built-in tools use a two-tier face: **9 resident tools** on the wire from Turn 1, plus **12 deferred tools** named in the prompt and mounted on demand via `tool_search` (companion pairs auto-load together).

<!-- root-tools -->
| Purpose | Tools |
|---|---|
| Inspect files, images, repo skeleton and symbols | `read`, `grep`, `repo_map` |
| Create a file or replace its full contents | `write` |
| Patch existing files (with optional inline verify and retry) | `edit` |
| Run commands and manage background jobs | `bash`, `bg_task` |
| Delegate to in-process subagents | `subagent` |
| Load deferred tool schemas on demand | `tool_search` |
<!-- /root-tools -->

Deferred tools (`glob`, `history_ref`, `web_fetch`, `web_search`, `skill`, `mcp_search`, `mcp_call`, `tool_register`, `script_call`, `update_plan`, `undo`, `schedule`) load their full schemas via `tool_search` (or automatically if invoked directly). Set `GAP_ALL_TOOLS_RESIDENT=1` to mount all built-in schemas from Turn 1. Persistent MCP servers are loaded from `~/.gap-harness/connections.json` (fallback: `~/.mcporter/mcporter.json`; edits apply to the next call, and a broken entry is skipped and named in the tool result; stdio and HTTP `mcpServers` sent by an ACP editor are added for that session), direct-exec script tools live in `~/.gap-harness/tools.json`, and local `SKILL.md` skills are discovered progressively from `.agents/skills` / `~/.agents/skills` and compatible directories.

### Navigation, editing, and verification

- **Navigation** uses three tools. Call `repo_map` without `path` for the module layout or pass a file or directory to see declarations and line numbers. The model sees `path`, `offset`, and `limit` for `read`, which handles text, images, and directory summaries. For `grep`, the available modes are `matches` (default), `files`, and `count`. Use `after` for trailing context. Results flag skipped or unsearched files.
- **Search** with `grep` accepts lookaround, backreferences, atomic groups and possessive quantifiers ([engine](crates/gap-search/README.md)). Execution is bounded and undecided lines are reported. A pattern that names `\n` or uses `(?s)` matches across lines. Over the limit, hits are shared between files and the result gives totals and definitions. `path:N=` lines name the enclosing definition. A miss lists other readings that do match. `glob` takes comma-separated patterns, with `!` to exclude.
- **Compatibility** with older calls is preserved at runtime. The schemas sent to the model omit `read(mode="outline")` and `grep(mode="symbols")`. The former extracts declarations from files or directories, falling back to line-based scanning above 512 KiB per file. The latter matches declaration names by regex (512 KiB per file, 32 MiB total).
- **`write`**: Create one UTF-8 file or replace a fully read file (≤16 KiB and ≤120 lines, or ≤400 lines if session-created). Codex uses a raw custom tool by default; `GAP_RAW_WRITE=0` selects the JSON `path` + `content` interface used by other providers. Verify separately with `bash`. Writes and patches are separate operations, not a single transaction.
- **High-precision `edit`**: Patch existing files only. Use `edits` (`oldText` with optional `nearLine`, or freshly read line coordinates) for targeted patches, and `files` for up to 20 files preflight-validated before writing.
- **Generated changes**. Save a UTF-8 JSON array of full texts such as `[{"path":"a","before":"old","after":"new"}]` locally. Call `edit({"patchFile":"changes.json"})` for all 1–20 workspace targets or add `"files":[{"path":"a"}]` to select a subset. Set `dryRun:true` for a grouped preview. Samples group similar changed spans by ignoring digit runs and flag patterns seen once. Check the details with `history_ref` when exact values matter. Use the preview ID with `retry` and `dryRun:false` to apply the same manifest. Changes to the manifest or originals invalidate the preview. The batch checks each original, preserves BOM and uniform LF or CRLF, and supports preview, verification and undo. Use ordinary edits for mixed endings. Large successful batches return a summary with a history reference. Unknown verification retains its status and output.
- **Applying previews**. Submit distinct `patchFile` retry IDs together with `dryRun:false`, even after writing a report. Each manifest runs separately and rechecks its own inputs. Earlier successful writes remain if a later manifest fails. Submit other retries alone.
- **Exploration output**. The model can receive samples of large repetitive foreground Bash results or a reference to an identical result in the same turn. Values in skipped rows can differ. Search the stored output with `history_ref` or pass `fullOutput:true` to skip sampling. Existing capture and archive limits still apply. Failed commands, recognized checks, stderr and unified diffs keep their usual output.
- **Generated reports**. Create a new file with `write({"path":"report.json","sourceFile":"out.json"})`. For Codex raw write, use a first line of `*** Import: report.json` followed by the source path on the second line. Imported content grants no line coverage.
- **Inline `verify` & draft `retry`**: Pass top-level `verify` on `edit` (with optional `verify_timeout_sec`) to run a foreground check immediately after successful writes (Bash runs inline checks with `pipefail`; failed checks leave edits on disk). For a single failed operation, send `edit({"retry":"<id>","oldText":"correct text"})` or a fresh edit. Use indexed `fixes` for multiple corrections. Apply a preview with `dryRun:false` and its retry ID.
- **Deterministic shell & background jobs**: Every recognized check or pipeline returns structured `[process ...]` metadata (exit code, signal, interruption, `PIPESTATUS` rows, and verification verdict) directly in the tool reply, flagging contradictions when exit code is `0` while output reports test failures. Foreground `bash` defaults to 120s (installs 600s, transfers/clones 1200s, max 1200s). A trailing recognized check/build/install/transfer command in a batch yields a running `bg_task` ID after 10s (`yield_ms: 0` keeps it synchronous; `edit.verify` stays synchronous). Running jobs support `status` (200 ms live CPU/RSS/I/O sampling), `wait`, `extend` (up to `hard_timeout` / `GAP_BG_TASK_MAX_SECS`, max 7 days), and `cancel`.
- **Quiet evidence tracking**: Rather than nagging on every step, Gap keeps ordinary check results in the tool reply and only attaches a brief note when an earlier pass is invalidated externally, process status conflicts with output, or three identical foreground Bash cycles repeat. See [docs/evidence.md](docs/evidence.md).
- **Local `undo`**: `/undo` (or double-`Esc` on an empty prompt) reverts up to 64 in-memory file edits from the current runtime (snapshots up to 2 MiB; refuses overwrite after external modification unless forced). Commit or back up important work before large changes.

### Parallel waves, subagents, context, and reasoning

- **Conflict-free parallel waves**: Independent reads, non-overlapping writes, and parallel shell/subagent calls execute concurrently while persisting results in exact model order.
- **Native in-process `subagent`**: Supports 1–12 concurrent or dependency-ordered (`depends_on`) units in read-only `explore` or writable `worker` mode, synchronous (`run`) or async (`start`/`status`/`wait`/`cancel`), optional isolated Git worktrees with `auto_merge` and post-merge `verify`, and worktree-safe `ContextBroker` file preloading (so workers can edit preloaded files directly on Turn 1 without redundant re-reads). Set `GAP_DISABLE_SUBAGENTS=1` to disable delegation.
- With `auto_context` enabled (default), ContextBroker can also pass up to 16 task-matched numeric observations (1,600 bytes total) from recent successful parent Bash output in the current turn. These are historical hints with source IDs. Verify them before use. Separate worktrees and different working directories receive no observations. Set `auto_context: false` to disable both automatic file selection and observations while keeping explicit `context_files`.
- **Fixed reasoning effort**: `/effort status` and `Shift+Tab` control effort per model (Codex pulls live OAuth catalog levels including `ultra` / `persistent` when advertised; `default` omits `reasoning`). Effort stays fixed across steps and tool errors rather than auto-oscillating, and workers inherit it unless overridden.
- **Lossless history & bounded compaction**: Normal turns never prune active tool results or images. Auto-compaction checkpoints a turn at most once unless real window pressure and substantial new content accumulate; `/compact-model` selects a dedicated summarizer with automatic fallback to the active model. Truncated shell outputs and large edit diffs share 32 per-session archive slots (up to 8 MiB each), recallable by byte offset or regex filter via `history_ref`. Only a provider context overflow triggers temporary reduced-history retries.
- **Optional `@constraint` directives**: Start a prompt with consecutive `@constraint <session|turn> <all|root|worker|explore> <key> <value>` lines (use `-` to delete a slot) to pass structured user preferences across compaction, recovery, and subagent delegation without enforcing rigid tool rules.

### Network resilience & observability

- Shared provider retry loop (default 6 retries via `GAP_NETWORK_RETRIES`, fast-fail after 3 consecutive short connection failures via `GAP_FAST_CONNECT_RETRIES`, respecting `Retry-After`).
- `done.telemetry` records logical request spans, `ttft_ms` vs `success_ttft_ms`, connection/TLS/backoff breakdowns, WebSocket vs SSE transport (`ws_delta`), `cachedTokensReported`, and optional `GAP_CODEX_TIMING=1` / `GAP_CODEX_PING=1` / `GAP_CACHE_TRACE=1` diagnostics. See [docs/execution-timing.md](docs/execution-timing.md) and [docs/configuration.en.md](docs/configuration.en.md).

## Documentation

[Repository guide](docs/repository.en.md) covers source layout, offline checks and local build artifacts.

- [中文使用指南 (README.zh-CN.md)](README.zh-CN.md) — Complete Chinese guide covering TUI controls, recovery, background tasks, alarms, MCP, and CLI worktree orchestration
- [Configuration reference](docs/configuration.en.md) — Environment variables and config files. Run `gap-harness --config-sources` for startup limits and source labels without secret values or file paths.
- [Custom providers (OpenAI Chat Completions and Anthropic Messages)](docs/custom-providers.en.md) — `providers.json`, effort mapping, local endpoints
- [Evidence & verification model](docs/evidence.md) — `ProcessStatus`, validity states, and quiet feedback rules
- [Execution & network timing](docs/execution-timing.md) — Telemetry spans and cache trace diagnostics
- [Optional turn plugins](plugins/README.md) — Interactive TUI turn hooks and Speech Bridge adapter

## Verify a build

Source builds require Rust 1.91.0 or later. CI checks the declared minimum, runs macOS builds and tests, and audits Cargo.lock with `cargo audit`. Release packages currently target Linux and Windows.

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo build --release --locked
python3 -B tests/smoke.py
```

The smoke suite uses a local scripted endpoint. See [evals/PLAN.md](evals/PLAN.md) for live model trials.

## Releases

Record user-visible changes under `## [Unreleased]` in [CHANGELOG.md](CHANGELOG.md) with the change itself. Bump once per release, not per commit. Use `patch` for compatible fixes, `minor` for compatible features and `major` for breaking changes. Documentation-only edits normally need neither.

1. With Python 3.11+, run `python3 scripts/release.py bump patch` (or `minor` / `major`). This updates the root Cargo package, lockfile and dated changelog section. It does not commit, tag or publish.
2. Review the diff, run the checks above and `python3 scripts/release.py check vX.Y.Z` with the new version. Commit and push the release preparation.
3. After CI passes, tag that exact commit with `git tag -a vX.Y.Z -m "vX.Y.Z"` and push only that tag with `git push origin vX.Y.Z`. The release workflow packages Linux and Windows binaries with the changelog and publishes the matching section as GitHub release notes.

[MIT license](LICENSE)
