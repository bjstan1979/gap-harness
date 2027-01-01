# Configuration reference

[中文](configuration.md)

Gap runs with defaults. Use `0` to turn a Boolean switch off.

## Inspect startup settings

Run `gap-harness --config-sources` on its own for JSON without starting tools or a model. Windows still initializes the portable directory. The `files` entries identify the source of five file locations without disclosing paths or validating contents. `web_search_key_source` reports the winning source, including merged connections, or null.

Compaction, shell, concurrency and turn limits include parsed values and their sources. Invalid positive overrides are marked ignored. A null threshold uses the model window. Invalid budgets are errors. This report excludes session usage, CLI caps and runtime switches. Use `/subagent-model status` for current role settings.

## Files

Linux and macOS use `~/.gap-harness/`. On Windows, GNU and MSVC builds create `.gap-harness` beside the executable regardless of the working directory or HOME. First launch seeds instructions in Chinese, preference and provider examples and empty settings without replacing files. Move the executable to a writable directory if needed.

Individual path overrides take precedence over `GAP_HOME`, then platform defaults. Explicit `GAP_HOME` uses its `.gap-harness` subdirectory without portable templates. Set `$env:GAP_HOME = $env:USERPROFILE` in PowerShell to use an older Windows profile. Credentials are never imported automatically.

| File | Purpose |
|---|---|
| `auth.json` | CodeBuddy and Codex credentials |
| `providers.json` | [Custom endpoints](custom-providers.en.md) |
| `default-model.json` | Default saved with Ctrl+S in `/model` |
| `compaction-model.json` | Selection from `/compact-model` |
| `model-thinking-levels.json` | Per-model effort |
| `theme.json` | Interface theme |
| `user.md` | Personal preferences sent to the model. Keep secrets out |
| `sessions/` | Potentially sensitive journals |

## Project instructions

At runtime creation, including for in-process subagents, Gap reads `AGENTS.md` files from the nearest Git root through the working directory. Outside Git it checks only the working directory. Closer guidance takes precedence and gets first use of the shared 16 KiB input budget. Symlinks pointing inside the repository root (such as `AGENTS.md -> CLAUDE.md`) are followed and deduplicated; external or broken symlinks are skipped with a notice. Incomplete reads include a notice. Restart the runtime to pick up changes. Content is included in the system prompt sent to the selected provider. Review unfamiliar repositories first.

## Paths and providers

| Variable | Default | Purpose |
|---|---|---|
| `GAP_HOME` | Home or Windows executable directory | Parent of the application directory |
| `GAP_AUTH_PATH` | auth.json | Credential path |
| `GAP_PROVIDERS_PATH` | providers.json | Custom endpoints |
| `GAP_USER_PROFILE_PATH` | user.md | Preferences |
| `GAP_WINDOWS_SHELL` | auto | Select git-bash, powershell or cmd on Windows |
| `GAP_GIT_BASH` | auto | Windows bash.exe path |
| `GAP_POWERSHELL` | auto | Windows pwsh.exe or powershell.exe path |
| `CODEBUDDY_API_KEY` | unset | Required for API key authentication |
| `CODEBUDDY_AUTH` | auto | Force api or oauth |
| `CODEBUDDY_MODEL` | auto | Fallback when no matching default exists |
| `CODEBUDDY_NETWORK` | internal | internal and ioa use internal service, other values select www.codebuddy.ai |
| `CODEBUDDY_ENDPOINT` | network dependent | Override service URL |
| `CODEBUDDY_TENANT_ID`, `CODEBUDDY_ENTERPRISE_ID`, `CODEBUDDY_USER_ID` | login token | Override OAuth identity headers |
| `CODEBUDDY_STABLE_CONVERSATION` | on | Reuse the conversation ID per session. Set 0 to rotate per request |
| `CODEBUDDY_CONVERSATION_MAP_MAX` | 1000 | Positive mapping capacity |
| `CODEBUDDY_TRANSIENT_400_RETRIES` | 4 | Retry HTTP 400/11133 up to four times |
| `CODEX_BASE_URL` | https://chatgpt.com/backend-api | Trusted Codex service root |
| `PI_CODING_AGENT_DIR` | ~/.pi/agent | Read-only Codex catalog cache |
| `GAP_OAUTH_CALLBACK_HOST` | 127.0.0.1 | Codex callback host, tries PI_OAUTH_CALLBACK_HOST before default |
| `GAP_CODEX_TRANSPORT` | auto | sse/http for SSE, ws/websocket/websocket-cached for WebSocket |

## Network and unattended operation

| Variable | Default | Purpose |
|---|---|---|
| `GAP_NETWORK_RETRIES` | 6 | Extra retries per request, 0–30 |
| `GAP_RETRY_AFTER_MAX_SECS` | 900 | Cap server Retry-After delays |
| `GAP_STREAM_IDLE_SECS` | 180 | Idle stream timeout, 1–3600 seconds |
| `GAP_STREAM_TOTAL_SECS` | 0 | Total timeout per attempt, disabled at zero. Earlier timeout triggers normal retry policy |
| `GAP_SUPERVISE_OUTAGE_SECS` | 7200 | Cumulative outage wait. Zero allows up to three resumptions |
| `GAP_SUPERVISE_STALL_SECS` | off | Restart stalled supervised workers |
| `GAP_FAST_CONNECT_RETRIES` | 3 | Nonnegative fast retries within the overall cap |

## Context and evidence

| Variable | Default | Purpose |
|---|---|---|
| `GAP_AUTO_COMPACT` | on | Only trimmed 0 disables this, even false leaves it on |
| `GAP_AUTO_COMPACT_TOKENS` | window dependent | Large windows use 80%. Overrides cannot exceed the window. Repeated compaction requires pressure, new content and reclaimable space |
| `GAP_COMPACTION_MODEL` | current | Optional provider/model |
| `GAP_SUBAGENT_EFFORT` | inherited | Child effort unless explicitly selected |
| `PI_GAP_EVIDENCE` | on | Track verification evidence |
| `PI_GAP_TRACE` | unset | Append automatically observed boundary events as JSONL |

`--effort` overrides the initial model in TUI, ACP, headless and supervised modes without changing saved settings. Otherwise the main model uses `/effort`. `GAP_ADAPTIVE_EFFORT` has no effect. Providers choose the default.

### Tool credentials

Foreground and background shells, inline verification and scripts lose provider `api_key_env` variables and the standard keys `CODEBUDDY_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `GEMINI_API_KEY`, `GOOGLE_API_KEY`, `DEEPSEEK_API_KEY` and `OPENROUTER_API_KEY`. MCP can inject explicitly configured variables separately.

`GAP_TOOL_ENV_ALLOW` is an empty-by-default comma-separated list. A nested CLI might need `GAP_TOOL_ENV_ALLOW=MYAPI_KEY`. This grants access to all tool processes for the run.

`read` refuses direct access to the active credential and provider files. Known raw values are masked in tool text, shell archives and job logs. This cannot protect historical logs, user input, transformed values, images, login scripts or other programs' files. Same-account processes can still access credentials. Use a restricted account or container for untrusted work.

### Workspace writes

By default Gap warns about possible writes outside the session directory. A built-in lexical scanner looks for literal Bash redirections and destinations of common commands including tee, cp, mv and mkdir. At most one event is recorded per call. Evidence notices and delivery snapshots can flag candidates. Variables, scripts, changing directories and other syntax can hide writes or cause false positives.

On Linux use `gap-harness --sandbox workspace-write` for the startup directory or `-C` target. Alternatively set `GAP_SHELL_WRITE_ROOT` to an existing absolute directory. Both settings must agree. The filesystem root is refused. Isolation needs /usr/bin/bwrap, mount namespaces and /proc. Failed launches never fall back to host execution.

- The former shell-only variable now also covers native `write`, `edit` (including retries and batch preflight) and `undo` even when forced. Subagents and supervised workers inherit the boundary. External worktrees and registry modifications are disabled.
- Shells, background jobs, inline verification, scripts and local stdio MCP processes mount the host read-only with a writable workspace and separate /dev. TMPDIR points to the workspace. External caches and fixed /tmp paths may fail.
- Framework sessions, configuration, logs, plugins and remote services are outside this policy. Reads, network access and host services remain available.

### Process status

`--json` tool_end events, session tool records and background status JSON can carry `process` for Bash, edit.verify and individual jobs. Running jobs may lack a result. A null `exit_code` indicates no normal exit. Inspect `signal` and `interruption` if present. Optional `pipelines` lists stage statuses left to right. Recognized checks have a `verification` of passed, failed or unknown. Other commands use null. Empty suites, interruptions, timeouts or insufficient evidence cannot establish success. Freshness is tracked separately.

For example, `python3 -m unittest 2>&1 | tail -30` can produce `{"exit_code":0,"pipelines":[[1,0]],"verification":"failed"}`. Inspect isError, exit_code and verification separately. Bash keeps ordinary exit semantics. Inline edit checks enable pipefail and leave edits in place on failure.

Linux and macOS Bash and Windows Git Bash use a temporary file for outer PIPESTATUS. DEBUG/EXIT overrides, exec, nested shells, capture limits and unavailable files can hide stages. PowerShell and cmd report available process status. Older journals use legacy evidence parsing.

## Background tasks and interface

| Variable | Default | Purpose |
|---|---|---|
| `GAP_JOB_RETENTION_DAYS` | 7 | Background log retention |
| `GAP_NOTIFY` | on | Completion bell and desktop notification |
| `GAP_BG_TASK_MAX_SECS` | 604800 | Hard ceiling in seconds, 1–604800. Lower job limits win, invalid values fail |
| `GAP_WINDOWS_TERMINAL` | auto | Set 0 to disable automatic terminal handoff |

On Windows an elevated Explorer launch without arguments in a separate legacy console tries the current user's wt.exe alias in the same directory. The original exits after confirmation of terminal and elevation. Missing aliases, semicolons in paths or no confirmation within five seconds keep the original console. Terminal launches, redirected streams and explicit arguments skip handoff. Shell selection is independent.

## Turn budgets and recovery

Use nonnegative decimal integers. Zero or unset adds no limit. Empty, negative and overflowing values fail. Recovery keeps the stricter saved or new limit, spent counts and original deadline. CLI caps can only tighten budgets. Separate tasks and processes do not share a total.

- `GAP_MAX_TURN_TOOL_CALLS` reserves each dispatch, including failed or interrupted calls. At the cap only the final report remains.
- `GAP_MAX_TURN_REQUESTS` counts logical main-model requests including the final report, excluding compaction and network retries. Exhaustion stops the turn.
- `GAP_MAX_TURN_SECS` limits new tool starts including offline time. It leaves running operations alone.

For an isolated systemd user service, verify the task still needs recovery and replace paths and session ID. Avoid resubmitting the original prompt on restart.

```ini
[Unit]
Description=Recover one gap-harness session
StartLimitIntervalSec=3600
StartLimitBurst=3
[Service]
WorkingDirectory=%h/project
Environment=GAP_MAX_TURN_TOOL_CALLS=300 GAP_MAX_TURN_REQUESTS=350 GAP_STREAM_TOTAL_SECS=900 GAP_SUPERVISE_STALL_SECS=1800
ExecStart=%h/.local/bin/gap-harness --session SESSION_ID --supervise --recover
Restart=on-abnormal
RestartSec=30
[Install]
WantedBy=default.target
```

### Subagent model selection

An explicit task model wins. Otherwise take the first nonblank value in each row, trimming whitespace.

| Role | Runtime setting | Environment in order | Fallback |
|---|---|---|---|
| Worker | /worker-model | `GAP_WORKER_MODEL` | Global |
| Explore | /fast-model | `GAP_FAST_MODEL`, `GAP_EXPLORE_MODEL` | Global |
| Global | /subagent-model | `GAP_SUBAGENT_MODEL` | Parent |

Worker-specific parent (case insensitive) bypasses global settings. Inspect sources with `/subagent-model status`. Custom routes qualify bare names with the parent endpoint.

## Other settings

| Variable | Default | Purpose |
|---|---|---|
| `GAP_CONNECTIONS_PATH` | connections.json | MCP config. Blank uses default |
| `GAP_TOOLS_JSON_PATH` | tools.json | Script registry. Blank uses default |
| `GAP_MAX_CONCURRENT_SUBAGENTS` | 6 | Batch concurrency capped at 8. Zero or invalid selects default |
| `GAP_LOGIN_SHELL` | off | Force login Bash with case-sensitive 1, true or yes |
| `GAP_WEB_SEARCH_KEY` | unset | Enabled Tavily connection first, then this variable, then TAVILY_API_KEY |
| `GAP_WEB_SEARCH_URL` | https://api.tavily.com/search | Receives the key. Use trusted endpoints only |
| `GAP_DISABLE_SUBAGENTS` | off | 1 disables subagent |
| `GAP_ALL_TOOLS_RESIDENT` | off | 1, true or yes, case insensitive, mounts all schemas |
| `GAP_RAW_WRITE` | on for Codex | Custom grammar uses `*** File: path`, LF then literal UTF-8 without added newline. Zero selects JSON write(path, content), always used by other providers. Both support undo and require a full fresh read and size checks for replacement |
| `GAP_VERBOSITY` | catalog | Codex tool requests accept low, medium, high or off. Account/server catalog fallback is low only for verified built-ins. On explicit pre-output rejection retry once without it and remember per account/model for the provider instance. Compaction is unaffected |

### Diagnostics and internal variables

Enable `GAP_CACHE_TRACE`, `GAP_CODEX_TIMING` or `GAP_CODEX_PING` individually with 1. All default off. Connection probes also enable timing.

Leave runtime-managed names unset globally. `GAP_SESSION_FILE`, `GAP_SESSION_DIR` and `GAP_SESSION_ID` identify the session. `GAP_HARNESS_EXE` and `GAP_TOOL_CALL` identify the executable and command. `GAP_LINKED_CANCEL` and `GAP_SUBAGENT` carry cancellation and child state. `GAP_WORKER_JOB` associates Windows jobs.
