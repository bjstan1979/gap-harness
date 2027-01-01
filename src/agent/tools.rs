use crate::agent::context_broker::ContextBroker;
use crate::agent::edit::{EditOp, EditPlan, FileViewTracker, lock_file, lock_read, plan_checked};
use crate::agent::fs_tools::{exec_glob, exec_grep, exec_repo_map, extract_outline};
use crate::agent::image::{detect_supported_image_mime, process_image};
use crate::agent::mcp_hub::{ClientServers, exec_mcp_call, exec_mcp_search};
use crate::agent::runner::AgentEvent;
use crate::agent::script_tools::exec_script_call;
#[cfg(test)]
use crate::agent::session::SessionPayload;
use crate::agent::session::SessionStore;
use crate::agent::shell;
use crate::agent::skill_tools::exec_skill;
use crate::agent::subagent::ParentSubagentCtx;
use crate::agent::tool::{OnCancel, Tool};
use crate::agent::undo::{FileUndoStack, UndoOutcome};
use crate::agent::web_tools::{exec_web_fetch, exec_web_search};
use crate::gap::gate::GapGate;
use crate::provider::types::ImageAttachment;
use anyhow::Context as _;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch};

const MAX_READ_LINES: usize = 250;
const MAX_READ_CHARS: usize = 24_000;
const MAX_LINE_CHARS: usize = 2_000;
const MAX_READ_BYTES: u64 = 64 * 1024 * 1024;

#[path = "tool_specs.rs"]
mod specs;
pub use specs::builtin_tool_specs;

pub struct ToolOutput {
    pub process: Option<crate::gap::evidence::ProcessStatus>,
    pub content: String,
    pub images: Vec<ImageAttachment>,
    pub is_error: bool,
}

fn validate_file_target_path(raw_path: &str, tool: &str) -> anyhow::Result<()> {
    let trimmed = raw_path.trim();
    if trimmed == "."
        || trimmed == ".."
        || trimmed == "~"
        || trimmed.ends_with('/')
        || trimmed.ends_with('\\')
        || trimmed.ends_with("/.")
        || trimmed.ends_with("/..")
        || trimmed.ends_with("\\.")
        || trimmed.ends_with("\\..")
    {
        anyhow::bail!("{tool} 'path' must name a file, not a directory: {raw_path}");
    }
    Ok(())
}

pub(crate) fn resolve_path(cwd: &Path, raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    #[cfg(not(windows))]
    if let Some(wsl_path) = try_windows_to_wsl_path(trimmed) {
        return wsl_path;
    }
    #[cfg(windows)]
    if let Some(win_path) = try_posix_to_windows_path(trimmed) {
        return win_path;
    }
    if trimmed == "~" {
        if let Some(home) = crate::agent::host_home_dir() {
            return home;
        }
    } else if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        if let Some(home) = crate::agent::host_home_dir() {
            return home.join(rest.trim_start_matches(std::path::is_separator));
        }
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

/// Convert `C:\foo\bar` or `C:/foo/bar` to `/mnt/c/foo/bar` when `/mnt/<drive>` exists (WSL only).
#[cfg(not(windows))]
fn try_windows_to_wsl_path(raw: &str) -> Option<PathBuf> {
    let bytes = raw.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || !matches!(bytes[2], b'\\' | b'/')
    {
        return None;
    }
    let drive = (bytes[0] as char).to_ascii_lowercase();
    let mount = PathBuf::from(format!("/mnt/{drive}"));
    if !mount.is_dir() {
        return None;
    }
    let rest = raw[3..].replace('\\', "/");
    let rest = rest.trim_start_matches('/');
    if rest.is_empty() {
        Some(mount)
    } else {
        Some(mount.join(rest))
    }
}

/// Parse a Git Bash / MSYS2 drive path like `/c/Users/foo` or `/c` into `('C', "Users/foo")`.
#[cfg(any(windows, test))]
pub(crate) fn parse_posix_drive_path(raw: &str) -> Option<(char, &str)> {
    let bytes = raw.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'/' || !bytes[1].is_ascii_alphabetic() {
        return None;
    }
    if bytes.len() == 2 {
        return Some(((bytes[1] as char).to_ascii_uppercase(), ""));
    }
    if bytes[2] != b'/' {
        return None;
    }
    Some((
        (bytes[1] as char).to_ascii_uppercase(),
        raw[3..].trim_start_matches('/'),
    ))
}

/// Convert Git Bash / MSYS2 paths like `/c/Users/foo` to `C:\Users\foo` on Windows
/// when `<DRIVE>:\` exists.
#[cfg(windows)]
pub(crate) fn try_posix_to_windows_path(raw: &str) -> Option<PathBuf> {
    let (drive, rest) = parse_posix_drive_path(raw)?;
    let root = PathBuf::from(format!("{drive}:\\"));
    if !root.is_dir() {
        return None;
    }
    if rest.is_empty() {
        Some(root)
    } else {
        Some(root.join(rest.replace('/', "\\")))
    }
}

/// Shared read-only handles used by concurrent tool execution waves.
pub struct SharedToolEnv<'a> {
    pub cwd: &'a Path,
    pub views: &'a Arc<Mutex<FileViewTracker>>,
    pub undo: &'a Arc<Mutex<FileUndoStack>>,
    pub session: &'a SessionStore,
    pub events: Option<&'a mpsc::UnboundedSender<AgentEvent>>,
    pub subagent_ctx: Option<ParentSubagentCtx>,
    pub context_broker: Option<&'a ContextBroker>,
    pub mcp_servers: &'a ClientServers,
}

/// Exclusive mutable context for session-mutating barrier tools.
pub struct ExclusiveToolContext<'a> {
    pub call_id: &'a str,
    pub cwd: &'a Path,
    pub views: &'a Arc<Mutex<FileViewTracker>>,
    pub undo: &'a Arc<Mutex<FileUndoStack>>,
    #[cfg(test)]
    pub gate: &'a mut GapGate,
    pub session: &'a mut SessionStore,
    pub cancel_rx: &'a mut watch::Receiver<bool>,
    pub events: Option<&'a mpsc::UnboundedSender<AgentEvent>>,
    pub mcp_servers: &'a ClientServers,
}

fn tool_result(result: anyhow::Result<String>) -> ToolOutput {
    let is_error = result.is_err();
    ToolOutput {
        process: None,
        content: result.unwrap_or_else(|e| format!("Error: {e:#}")),
        images: Vec::new(),
        is_error,
    }
}

/// Keeps file system work off the threads that serve the interface.
async fn blocking<T: Send + 'static>(
    tool: Tool,
    work: impl FnOnce(&Value, &Path) -> anyhow::Result<T> + Send + 'static,
    args: &Value,
    cwd: &Path,
) -> anyhow::Result<T> {
    let (args, cwd) = (args.clone(), cwd.to_path_buf());
    tokio::task::spawn_blocking(move || work(&args, &cwd))
        .await
        .unwrap_or_else(|e| Err(anyhow::anyhow!("{} task panicked: {e}", tool.name())))
}

/// Starts a call before the model's response is complete. It gets nothing it
/// could leave a trace in, because the response may yet be discarded.
pub(super) async fn run_speculative(tool: Tool, args: &Value, cwd: &Path) -> ToolOutput {
    tool_result(match tool {
        Tool::Glob => blocking(tool, exec_glob, args, cwd).await,
        Tool::Grep => blocking(tool, exec_grep, args, cwd).await,
        Tool::RepoMap => blocking(tool, exec_repo_map, args, cwd).await,
        _ => Err(anyhow::anyhow!(
            "Tool '{}' cannot run speculatively",
            tool.name()
        )),
    })
}

/// Execute a tool that does not mutate `SessionStore` or `GapGate` directly.
/// Safe to run concurrently across a wave with `futures::future::join_all`.
///
/// Every call passes through here, so the table alone decides what an
/// interrupt does to it.
pub async fn execute_concurrent_tool(
    call_id: &str,
    name: &str,
    args: &Value,
    env: &SharedToolEnv<'_>,
    cancel_rx: watch::Receiver<bool>,
) -> ToolOutput {
    let aborted = || tool_result(Err(anyhow::anyhow!("Command aborted")));
    if *cancel_rx.borrow() {
        return aborted();
    }
    let Some(tool) = Tool::parse(name) else {
        return tool_result(Err(anyhow::anyhow!("Unknown tool: {name}")));
    };
    let mut interrupted = cancel_rx.clone();
    let work = run_tool(tool, call_id, args, env, cancel_rx);
    match tool.traits().on_cancel {
        OnCancel::StopWaiting => tokio::select! {
            biased;
            _ = shell::cancelled(&mut interrupted) => aborted(),
            out = work => out,
        },
        // These see the signal themselves, or are over before it matters.
        OnCancel::CleanUp | OnCancel::Finish => work.await,
    }
}

async fn run_tool(
    tool: Tool,
    call_id: &str,
    args: &Value,
    env: &SharedToolEnv<'_>,
    mut cancel_rx: watch::Receiver<bool>,
) -> ToolOutput {
    let result = match tool {
        Tool::Glob | Tool::Grep | Tool::RepoMap => {
            return run_speculative(tool, args, env.cwd).await;
        }
        Tool::Read => {
            let views = Arc::clone(env.views);
            let broker = env.context_broker.cloned();
            let read = move |args: &Value, cwd: &Path| {
                let mut images = Vec::new();
                let content = exec_read(args, cwd, &views, broker.as_ref(), &mut images)?;
                Ok((content, images))
            };
            match blocking(tool, read, args, env.cwd).await {
                Ok((content, images)) => {
                    return ToolOutput {
                        images,
                        ..tool_result(Ok(content))
                    };
                }
                Err(e) => Err(e),
            }
        }
        Tool::Edit => return run_edit(call_id, args, env).await,
        Tool::Bash => match exec_bash(call_id, args, env, &mut cancel_rx).await {
            Ok(out) => {
                return ToolOutput {
                    is_error: out.process.exit_code.is_none(),
                    process: Some(out.process),
                    ..tool_result(Ok(out.text))
                };
            }
            Err(e) => Err(e),
        },
        Tool::BgTask => {
            let result = run_bg_task(args, env, &mut cancel_rx).await;
            let process = result.as_ref().ok().and_then(|content| {
                let status: Value = serde_json::from_str(content).ok()?;
                serde_json::from_value(status.get("process")?.clone()).ok()
            });
            return ToolOutput {
                process,
                ..tool_result(result)
            };
        }
        Tool::HistoryRef => exec_history_ref(args, env.session),
        Tool::WebFetch => exec_web_fetch(args).await,
        Tool::WebSearch => exec_web_search(args).await,
        Tool::Skill => blocking(tool, exec_skill, args, env.cwd).await,
        Tool::McpSearch => exec_mcp_search(args, env.cwd, env.mcp_servers).await,
        Tool::McpCall => {
            let session = &env.session.path;
            return exec_mcp_call(args, env.cwd, session, env.mcp_servers, &mut cancel_rx)
                .await
                .unwrap_or_else(|e| tool_result(Err(e)));
        }
        Tool::ScriptCall => {
            exec_script_call(args, env.cwd, &env.session.path, &mut cancel_rx).await
        }
        Tool::Subagent => match env.subagent_ctx.as_ref() {
            Some(parent) => {
                return super::subagent::execute(
                    call_id, args, env.cwd, parent, cancel_rx, env.events,
                )
                .await
                .unwrap_or_else(|e| tool_result(Err(e)));
            }
            None => Err(anyhow::anyhow!(
                "subagent tool is unavailable without an active provider context"
            )),
        },
        Tool::Undo => {
            // Only read-only list runs in concurrent path; mutating undo runs exclusively.
            let stack = env.undo.lock().unwrap_or_else(|e| e.into_inner());
            Ok(stack.format_list(env.cwd))
        }
        // They change the runtime or the session, which are only shared here.
        Tool::ToolSearch | Tool::ToolRegister | Tool::UpdatePlan | Tool::Schedule => Err(
            anyhow::anyhow!("{} needs exclusive access to the session", tool.name()),
        ),
    };
    tool_result(result)
}

async fn run_bg_task(
    args: &Value,
    env: &SharedToolEnv<'_>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> anyhow::Result<String> {
    if args["action"] != "start" {
        return super::jobs::inspect(&super::jobs::root(env.session), args, cancel_rx).await;
    }
    let path = super::jobs::start(args, env.cwd, env.session)?;
    super::jobs::await_start(&path, args["yield_ms"].as_u64().unwrap_or(0), cancel_rx).await
}

async fn run_edit(call_id: &str, original: &Value, env: &SharedToolEnv<'_>) -> ToolOutput {
    let args = original.clone();
    let cwd = env.cwd.to_path_buf();
    let views = Arc::clone(env.views);
    let undo = Arc::clone(env.undo);
    let result =
        match tokio::task::spawn_blocking(move || exec_edit(&args, &cwd, &views, &undo)).await {
            Ok(Ok(diff))
                if original["dryRun"]
                    .as_bool()
                    .or_else(|| original["dry_run"].as_bool())
                    == Some(true) =>
            {
                Ok(super::edit_retry::preview(call_id, &diff))
            }
            Ok(Err(e)) if e.is::<EditPreflight>() => {
                let problem = e.downcast::<EditPreflight>().unwrap();
                let mut content =
                    super::edit_retry::hint(call_id, original, problem.file, &problem.to_string());
                // Publish only after the entire batch has been checked.
                // A later hard error or a truncated report must never
                // authorize edits to lines the model didn't receive.
                if !problem.pending.is_empty() {
                    if content.len() <= super::shell::EDIT_PREVIEW_BYTES {
                        for (path, gap) in problem.pending {
                            gap.publish(&path, env.views);
                        }
                    } else {
                        content.insert_str(
                            content.find(']').map_or(0, |n| n + 1),
                            " Report too long. Read missing ranges explicitly before retrying.",
                        );
                    }
                }
                return ToolOutput {
                    process: None,
                    content,
                    images: Vec::new(),
                    is_error: true,
                };
            }
            Ok(r) => r,
            Err(e) => Err(anyhow::anyhow!("edit task panicked: {e}")),
        };
    tool_result(result)
}

/// Execute a barrier tool that mutates `SessionStore`, `GapGate`, or undo state.
/// Returns `(output, undone_paths)` so the caller can invalidate evidence cleanly.
pub async fn execute_exclusive_tool(
    name: &str,
    args: &Value,
    ctx: &mut ExclusiveToolContext<'_>,
) -> (ToolOutput, Vec<PathBuf>) {
    if *ctx.cancel_rx.borrow() {
        return (
            ToolOutput {
                process: None,
                content: "Error: Command aborted".into(),
                images: Vec::new(),
                is_error: true,
            },
            Vec::new(),
        );
    }
    let mut undone_paths = Vec::new();
    let res = match Tool::parse(name) {
        Some(Tool::Schedule) => super::schedule::execute(args, ctx.session),
        Some(Tool::UpdatePlan) => super::plan::execute(ctx.call_id, args, ctx.session),
        Some(Tool::Undo) => {
            let args = args.clone();
            let cwd = ctx.cwd.to_path_buf();
            let views = Arc::clone(ctx.views);
            let undo = Arc::clone(ctx.undo);
            match tokio::task::spawn_blocking(move || {
                let mut paths = Vec::new();
                let result = exec_undo(&args, &cwd, &views, &undo, &mut paths);
                (result, paths)
            })
            .await
            {
                Ok((result, paths)) => {
                    undone_paths = paths;
                    result
                }
                Err(e) => Err(anyhow::anyhow!("undo task panicked: {e}")),
            }
        }
        _ => {
            let env = SharedToolEnv {
                cwd: ctx.cwd,
                views: ctx.views,
                undo: ctx.undo,
                session: ctx.session,
                events: ctx.events,
                subagent_ctx: None,
                context_broker: None,
                mcp_servers: ctx.mcp_servers,
            };
            let out =
                execute_concurrent_tool(ctx.call_id, name, args, &env, ctx.cancel_rx.clone()).await;
            return (out, Vec::new());
        }
    };

    (tool_result(res), undone_paths)
}

/// Apply post-execution evidence tracking and boundary event logging
/// in deterministic original `tool_calls` order.
pub fn finalize_tool_result(
    name: &str,
    args: &Value,
    output: &mut ToolOutput,
    undone_paths: &[PathBuf],
    cwd: &Path,
    gate: &mut GapGate,
    mut persist_boundary: impl FnMut(crate::gap::evidence::BoundaryEvent),
) {
    if !undone_paths.is_empty() {
        gate.tracker.on_files_undone(undone_paths, cwd);
    }
    let mut normalized;
    let evidence_args = if name == "bash"
        && gate.armed
        && gate.enable_evidence
        && let Some(dir) = args
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
    {
        normalized = args.clone();
        normalized["cwd"] = Value::String(resolve_path(cwd, dir).to_string_lossy().into_owned());
        &normalized
    } else {
        args
    };
    gate.on_tool_result(
        name,
        evidence_args,
        output.is_error,
        &output.content,
        cwd,
        output.process.as_ref(),
    );
    if let Some(mut event) =
        crate::gap::evidence::detect_boundary_event(name, evidence_args, output.is_error, cwd)
    {
        event.time_ms = crate::gap::gate::now_ms();
        persist_boundary(event.clone());
        gate.record_boundary_event(event);
    }
}

/// Convenience single-call entry point (used by tests).
#[cfg(test)]
pub async fn execute_tool(
    name: &str,
    args: &Value,
    mut ctx: ExclusiveToolContext<'_>,
) -> ToolOutput {
    if name == "bash" && ctx.gate.armed && ctx.gate.enable_evidence {
        ctx.gate.tracker.before_shell(args, ctx.cwd);
    }
    let (mut output, undone_paths) = execute_exclusive_tool(name, args, &mut ctx).await;
    finalize_tool_result(
        name,
        args,
        &mut output,
        &undone_paths,
        ctx.cwd,
        ctx.gate,
        |event| {
            let _ = ctx.session.append(SessionPayload::BoundaryEvent { event });
        },
    );
    output
}

fn exec_read(
    args: &Value,
    cwd: &Path,
    views: &Arc<Mutex<FileViewTracker>>,
    context_broker: Option<&ContextBroker>,
    images: &mut Vec<ImageAttachment>,
) -> anyhow::Result<String> {
    let raw_path = args
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("read requires a non-empty 'path'"))?;
    let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("lines");
    anyhow::ensure!(
        matches!(mode, "lines" | "outline"),
        "read 'mode' must be 'lines' or 'outline'"
    );
    let path = resolve_path(cwd, raw_path);
    // Don't let a read publish its old view after a cooperating writer publishes
    // the new one. Reads need no undo lock.
    let _file = lock_read(&path);
    let meta = fs::metadata(&path).with_context(|| format!("Cannot read {}", path.display()))?;
    if meta.is_dir() {
        drop(_file);
        let summary = super::fs_tools::directory_summary(&path, mode == "outline")?;
        return Ok(format!("Directory: {raw_path}\n{summary}"));
    }
    anyhow::ensure!(
        meta.is_file(),
        "{} is not a regular file; inspect it with glob or bash",
        path.display()
    );
    anyhow::ensure!(
        meta.len() <= MAX_READ_BYTES,
        "{} has {} bytes; use grep or bash to read a part of it",
        path.display(),
        meta.len()
    );
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_READ_BYTES) as usize);
    fs::File::open(&path)?
        .take(MAX_READ_BYTES + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_READ_BYTES,
        "{} exceeds {} bytes while reading; use grep or bash to read a part of it",
        path.display(),
        MAX_READ_BYTES
    );

    let mime = detect_supported_image_mime(&bytes);
    if super::edit::stable::enabled() && (mode == "outline" || mime.is_some() || bytes.contains(&0))
    {
        views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .observe(&path, &bytes);
    }
    if let Some(mime) = mime {
        return match process_image(&bytes, mime) {
            Ok(processed) => {
                images.push(processed.attachment);
                Ok(processed.text_note)
            }
            Err(note) => anyhow::bail!("Cannot decode image [{mime}] {}: {note}", path.display()),
        };
    }

    if bytes.contains(&0) {
        anyhow::bail!(
            "File appears to be binary (contains NUL bytes): {}",
            path.display()
        );
    }
    let raw_text = std::str::from_utf8(&bytes).map_err(|_| {
        anyhow::anyhow!(
            "File is not valid UTF-8 or a supported image: {}",
            path.display()
        )
    })?;
    let has_bom = raw_text.starts_with('\u{feff}');
    let text = raw_text.strip_prefix('\u{feff}').unwrap_or(raw_text);

    if let Some(broker) = context_broker {
        broker.record_read(cwd, &path, &bytes);
    }

    if mode == "outline" {
        let total = text.lines().count();
        let outline = extract_outline(text, &path);
        return Ok(format!(
            "File: {} ({total} lines, outline)\n{outline}\n",
            raw_path
        ));
    }

    let mut format_tags: Vec<&str> = Vec::new();
    if has_bom {
        format_tags.push("BOM");
    }
    let crlf_count = text.matches("\r\n").count();
    if crlf_count > 0 {
        let lf_count = text.matches('\n').count();
        if crlf_count == lf_count {
            format_tags.push("CRLF");
        } else {
            format_tags.push("mixed EOL");
        }
    }
    if !text.is_empty() && !text.ends_with('\n') {
        format_tags.push("no final newline");
    }
    let format_suffix = if format_tags.is_empty() {
        String::new()
    } else {
        format!(", {}", format_tags.join(", "))
    };

    let offset = match args.get("offset") {
        None | Some(Value::Null) => 1usize,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("read 'offset' must be a non-negative integer"))?;
            usize::try_from(n.max(1)).unwrap_or(usize::MAX)
        }
    };
    let explicit_limit =
        matches!(args.get("limit"), Some(v) if !v.is_null() && v.as_u64() != Some(0));
    let limit = match args.get("limit") {
        None | Some(Value::Null) => MAX_READ_LINES,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("read 'limit' must be a non-negative integer"))?;
            if n == 0 {
                MAX_READ_LINES
            } else {
                n.min(2000) as usize
            }
        }
    };

    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if total == 0 {
        let mut guard = views.lock().unwrap_or_else(|e| e.into_inner());
        guard.record_ranges(&path, &bytes, 0, &[], true);
        let tag = guard.issue_view(&path, raw_path, &[], true, "");
        return Ok(format!("File: {raw_path} (0 lines, empty{tag})\n"));
    }
    let start_idx = (offset - 1).min(total);
    if start_idx >= total {
        if super::edit::stable::enabled() {
            views
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .observe(&path, &bytes);
        }
        return Ok(format!(
            "File: {} ({total} lines; offset {offset} exceeds file length)\n",
            raw_path
        ));
    }
    let mut end_idx = start_idx.saturating_add(limit).min(total);
    if !explicit_limit && total > end_idx && total - end_idx <= 25 {
        end_idx = total;
    }

    let mut body = String::new();
    let mut used = 0;
    let mut any_line_truncated = false;
    let mut clean_ranges: Vec<(usize, usize)> = Vec::new();
    let mut run_start: Option<usize> = None;
    for (i, line) in lines[start_idx..end_idx].iter().enumerate() {
        let length = line.chars().count();
        if used > 0 && used + length.min(MAX_LINE_CHARS) > MAX_READ_CHARS {
            end_idx = start_idx + i;
            break;
        }
        used += length.min(MAX_LINE_CHARS);
        let line_no = start_idx + 1 + i;
        body.push_str(&format!("{:>5} | ", line_no));
        if length > MAX_LINE_CHARS {
            any_line_truncated = true;
            if let Some(rs) = run_start.take() {
                clean_ranges.push((rs, line_no - 1));
            }
            body.extend(line.chars().take(MAX_LINE_CHARS));
            body.push_str(&format!(
                "… [line truncated: {length} chars; use bash cut -c for the rest]"
            ));
        } else {
            run_start.get_or_insert(line_no);
            body.push_str(line);
        }
        body.push('\n');
    }
    if let Some(rs) = run_start.take()
        && rs <= end_idx
    {
        clean_ranges.push((rs, end_idx));
    }
    let mut guard = views.lock().unwrap_or_else(|e| e.into_inner());
    guard.record_ranges(
        &path,
        &bytes,
        total,
        &clean_ranges,
        start_idx == 0 && end_idx == total && !any_line_truncated,
    );
    if end_idx < total {
        body.push_str(&format!(
            "… ({} more lines; call read with offset={} or mode='outline')\n",
            total - end_idx,
            end_idx + 1
        ));
    }
    let tag = guard.issue_view(&path, raw_path, &clean_ranges, false, &body);
    drop(guard);
    Ok(format!(
        "File: {raw_path} ({total} lines, showing {}..{end_idx}{format_suffix}{tag})\n{body}",
        start_idx + 1
    ))
}

// Attach only before the first write. A commit or verification error must
// never offer to repeat operations that may already be on disk.
#[derive(Debug)]
struct EditPreflight {
    file: usize,
    message: String,
    pending: Vec<(PathBuf, super::edit::gap::ReadGap)>,
}

impl EditPreflight {
    fn new(file: usize, message: String) -> Self {
        Self {
            file,
            message,
            pending: Vec::new(),
        }
    }
    fn problem(file: usize, path: &Path, error: anyhow::Error) -> Self {
        let mut pending = Vec::new();
        let message = super::edit::gap::ReadGap::report(error, path, &mut pending);
        Self {
            file,
            message,
            pending,
        }
    }
    fn at(mut self, path: &str) -> Self {
        self.message = format!("{path}: {}", self.message);
        self
    }
}
impl std::error::Error for EditPreflight {}
impl std::fmt::Display for EditPreflight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "file {}: {}", self.file, self.message)
    }
}

fn parse_edit_ops(value: &serde_json::Value, file: usize) -> Result<Vec<EditOp>, EditPreflight> {
    let ops = value
        .as_array()
        .ok_or_else(|| EditPreflight::new(file, "Expected edits array".into()))?;
    ops.iter()
        .enumerate()
        .map(|(i, op)| {
            serde_json::from_value(op.clone())
                .map_err(|err| EditPreflight::new(file, format!("Edit #{}: {err}", i + 1)))
        })
        .collect()
}

fn check_preview(args: &Value, base: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        args["_preview_base"].is_null() || args["_preview_base"] == base,
        "Files changed since preview. Nothing written. Read the current files and send a fresh edit."
    );
    Ok(())
}

fn exec_edit(
    args: &Value,
    cwd: &Path,
    views: &Arc<Mutex<FileViewTracker>>,
    undo: &Arc<Mutex<FileUndoStack>>,
) -> anyhow::Result<String> {
    let fields = args
        .as_object()
        .context("edit requires an argument object")?;
    let receipt = if let Some(value) = fields.get("view") {
        anyhow::ensure!(
            super::edit::stable::explicit(),
            "Stable views disabled. Read the file and send a fresh edit."
        );
        anyhow::ensure!(
            !fields.contains_key("files") && !fields.contains_key("content"),
            "view requires single-path line edits only"
        );
        Some(value.as_str().context("Expected a read view ID")?)
    } else {
        None
    };
    for key in fields.keys() {
        anyhow::ensure!(
            matches!(
                key.as_str(),
                "path"
                    | "files"
                    | "content"
                    | "edits"
                    | "retry"
                    | "fixes"
                    | "verify"
                    | "verify_timeout_sec"
                    | "dryRun"
                    | "dry_run"
                    | "_preview_base"
                    | "view"
                    | "_create_only"
            ),
            "Unknown edit field '{key}'. Use dryRun for preview and put operations inside edits."
        );
    }
    anyhow::ensure!(
        args["dryRun"].is_null() || args["dry_run"].is_null(),
        "Specify only one of dryRun or dry_run"
    );
    anyhow::ensure!(
        args["retry"].is_null() && args["fixes"].is_null(),
        "Use fixes only with a draft retry ID. For a fresh edit send path and edits=[{{...}}]."
    );
    let dry_run = match args
        .get("dryRun")
        .filter(|v| !v.is_null())
        .or_else(|| args.get("dry_run").filter(|v| !v.is_null()))
    {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| anyhow::anyhow!("edit 'dryRun' must be a boolean"))?,
    };
    if !args["verify"].is_null() {
        anyhow::ensure!(
            !dry_run
                && args["verify"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty()),
            "verify requires a nonempty command and cannot accompany dryRun"
        );
    }
    anyhow::ensure!(
        args["verify_timeout_sec"].is_null()
            || (!args["verify"].is_null()
                && args["verify_timeout_sec"].as_u64().is_some_and(|n| n > 0)),
        "verify_timeout_sec requires verify and a positive integer"
    );
    if fields.contains_key("_create_only") {
        anyhow::ensure!(
            args["_create_only"] == true
                && fields.len() == 3
                && args["path"].is_string()
                && args["content"].is_string(),
            "Create-only requires exactly path and content"
        );
    }
    if let Some(files_val) = args.get("files").filter(|v| !v.is_null()) {
        anyhow::ensure!(
            ["path", "content", "edits"]
                .iter()
                .all(|key| args[*key].is_null()),
            "use files or path, not both"
        );
        return exec_edit_batch(args, files_val, dry_run, cwd, views, undo);
    }
    if !args["content"].is_null() {
        let files = serde_json::json!([{"path":args["path"],"content":args["content"],"edits":args["edits"]}]);
        return exec_edit_batch(args, &files, dry_run, cwd, views, undo);
    }
    let raw_path = args
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("edit requires a non-empty 'path' (or 'files' array)"))?;
    validate_file_target_path(raw_path, "edit")?;
    let edits_val = args
        .get("edits")
        .ok_or_else(|| anyhow::anyhow!("edit requires 'edits' array"))?;
    let edits = parse_edit_ops(edits_val, 1)?;
    let path = resolve_path(cwd, raw_path);
    let undo = (!dry_run).then(|| undo.lock().unwrap_or_else(|e| e.into_inner()).clone());
    let file = (!dry_run).then(|| lock_file(&path)).transpose()?;
    let (view, strict, explicit_view) = {
        let guard = views.lock().unwrap_or_else(|e| e.into_inner());
        let line_op = |op: &EditOp| op.old_text.as_deref().is_none_or(str::is_empty);
        let line_ops: Vec<EditOp> = edits.iter().filter(|op| line_op(op)).cloned().collect();
        let auto = guard.auto_lines && !line_ops.is_empty();
        if receipt.is_some() {
            for op in edits_val.as_array().unwrap() {
                anyhow::ensure!(
                    [
                        "oldText",
                        "old_text",
                        "replaceAll",
                        "replace_all",
                        "nearLine",
                        "near_line"
                    ]
                    .iter()
                    .all(|k| op.get(k).is_none()),
                    "view cannot accompany oldText, replaceAll or nearLine"
                );
            }
        }
        if receipt.is_some() {
            (
                Some(guard.bind_lines(&path, raw_path, receipt, &edits)?),
                true,
                true,
            )
        } else if auto {
            (
                Some(
                    guard
                        .bind_lines(&path, raw_path, None, &line_ops)
                        .map_err(|e| EditPreflight::new(1, e.to_string()))?,
                ),
                true,
                false,
            )
        } else {
            (guard.snapshot(&path), false, false)
        }
    };
    let mut prepared = match plan_checked(
        &path,
        &edits,
        dry_run,
        view,
        super::edit::format::edition(args, cwd, &path),
        Some(views),
        strict,
    )
    .map_err(|e| {
        if explicit_view {
            e
        } else {
            EditPreflight::problem(1, &path, e).into()
        }
    })? {
        EditPlan::Changed(edit) => edit,
        EditPlan::Unchanged { .. } => {
            return Err(
                EditPreflight::new(1, "All edits are no-ops; nothing written.".into()).into(),
            );
        }
    };
    check_preview(args, &prepared.base)?;
    if dry_run {
        return Ok(format!(
            "Preview base: {}\n{}",
            prepared.base, prepared.diff
        ));
    }
    if let (Some(undo), Some(file)) = (undo, file) {
        let warn = undo.write_and_record_locked(
            &path,
            prepared.content.as_bytes(),
            Some(&prepared.base),
            "edit",
            &file,
        )?;
        {
            let mut guard = views.lock().unwrap_or_else(|e| e.into_inner());
            prepared.record_view(&path, &mut guard);
        }
        if let Some(w) = warn {
            prepared.diff.push_str(&format!("\n[note: {w}]"));
        }
    }
    if receipt.is_some() {
        prepared.diff.push_str("\n[Read view expired after edit.]");
    }
    Ok(prepared.diff)
}

fn require_new_file(path: &Path) -> anyhow::Result<()> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
        Ok(_) => anyhow::bail!(
            "{} already exists. File appeared during creation. Read it before editing.",
            path.display()
        ),
    }
}

fn exec_edit_batch(
    args: &Value,
    files_val: &Value,
    dry_run: bool,
    cwd: &Path,
    views: &Arc<Mutex<FileViewTracker>>,
    undo: &Arc<Mutex<FileUndoStack>>,
) -> anyhow::Result<String> {
    let entries = files_val
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("edit 'files' must be an array"))?;
    anyhow::ensure!(
        !entries.is_empty() && entries.len() <= 20,
        "edit 'files' must contain 1..=20 entries"
    );

    enum BatchItem {
        Unchanged {
            raw_path: String,
            path: PathBuf,
            base: String,
        },
        Edit {
            raw_path: String,
            path: PathBuf,
            prepared: crate::agent::edit::PreparedEdit,
        },
        Write {
            raw_path: String,
            path: PathBuf,
            content: String,
        },
    }
    let mut seen = std::collections::HashSet::new();
    let mut items = Vec::with_capacity(entries.len());
    let mut bases = String::new();
    let mut prepare_file = |file_index: usize, entry: &Value| -> anyhow::Result<()> {
        let fields = entry
            .as_object()
            .context("each edit.files entry must be an object")?;
        let raw_path = entry
            .get("path")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("each edit.files entry requires a non-empty 'path'"))?
            .to_owned();
        validate_file_target_path(&raw_path, "edit")?;
        let path = resolve_path(cwd, &raw_path);
        let key = super::edit::file_key(&path);
        // A missing suffix cannot be canonicalized. Compare it using the
        // same case convention as Windows write locks, even in previews.
        #[cfg(windows)]
        let key = PathBuf::from(key.to_string_lossy().to_lowercase());
        anyhow::ensure!(seen.insert(key), "duplicate path in edit.files: {raw_path}");
        anyhow::ensure!(
            fields
                .keys()
                .all(|k| matches!(k.as_str(), "path" | "content" | "edits")),
            "Only path, content and edits belong in files. Put verify or dryRun on edit, outside files"
        );
        // A nonempty operation list and empty content, or
        // content and an empty operation list, are padded union variants.
        let has_edits = !entry["edits"].is_null()
            && !(entry["content"].is_string()
                && entry["edits"].as_array().is_some_and(Vec::is_empty));
        let has_content = !entry["content"].is_null()
            && !(entry["content"] == ""
                && entry["edits"].as_array().is_some_and(|ops| !ops.is_empty()));
        anyhow::ensure!(
            has_edits ^ has_content,
            "edit.files entry for '{raw_path}' must specify exactly one of 'edits' or 'content'"
        );
        if !args["files"].is_null() {
            // Bind each batch hash (or missing file) to its original path.
            bases.push_str(&format!("{}:{raw_path}:", raw_path.len()));
        }
        if has_edits {
            let edits =
                parse_edit_ops(&entry["edits"], file_index + 1).map_err(|e| e.at(&raw_path))?;
            let (view, strict) = {
                let guard = views.lock().unwrap_or_else(|e| e.into_inner());
                let line_op = |op: &EditOp| op.old_text.as_deref().is_none_or(str::is_empty);
                let line_ops: Vec<EditOp> =
                    edits.iter().filter(|op| line_op(op)).cloned().collect();
                if guard.auto_lines && !line_ops.is_empty() {
                    (
                        Some(
                            guard
                                .bind_lines(&path, &raw_path, None, &line_ops)
                                .map_err(|e| {
                                    EditPreflight::new(file_index + 1, e.to_string()).at(&raw_path)
                                })?,
                        ),
                        true,
                    )
                } else {
                    (guard.snapshot(&path), false)
                }
            };
            let prepared = match plan_checked(
                &path,
                &edits,
                dry_run,
                view,
                super::edit::format::edition(args, cwd, &path),
                Some(views),
                strict,
            )
            .map_err(|e| EditPreflight::problem(file_index + 1, &path, e).at(&raw_path))?
            {
                EditPlan::Changed(edit) => edit,
                EditPlan::Unchanged { base } => {
                    // Preserve preview and race checks, but never publish or record an undo.
                    bases.push_str(&base);
                    items.push(BatchItem::Unchanged {
                        raw_path,
                        path,
                        base,
                    });
                    return Ok(());
                }
            };
            bases.push_str(&prepared.base);
            items.push(BatchItem::Edit {
                raw_path,
                path,
                prepared,
            });
        } else {
            let preflight = |reason: String| {
                EditPreflight::new(file_index + 1, format!("{raw_path}: {reason}"))
            };
            let content = entry["content"]
                .as_str()
                .ok_or_else(|| preflight("content must be a string".into()))?;
            if content.contains('\0') || content.len() as u64 > super::edit::MAX_EDIT_BYTES {
                return Err(preflight(
                    "Content contains NUL bytes or exceeds edit size limit".into(),
                )
                .into());
            }
            // Never promote a raw creation to a rewrite, even after a full read.
            // BatchItem::Write publishes via atomic no-replace under the file lock.
            if args["_create_only"] != true && fs::symlink_metadata(&path).is_ok() {
                let view = views
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .snapshot(&path);
                let prepared =
                    super::edit::prepare_rewrite(&path, content.to_owned(), dry_run, view)
                        .map_err(|e| preflight(e.to_string()))?;
                // Preview identity depends on the original file, even if fixes switch to edits.
                bases.push_str(&prepared.base);
                items.push(BatchItem::Edit {
                    raw_path,
                    path,
                    prepared,
                });
                return Ok(());
            }
            require_new_file(&path)?;
            bases.push_str("missing");
            let content = content.to_owned();
            items.push(BatchItem::Write {
                raw_path,
                path,
                content,
            });
        }
        Ok(())
    };
    let mut issues = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        if let Err(err) = prepare_file(index, entry) {
            // Structural errors (e.g. duplicate paths) are not replayable.
            issues.push(err.downcast::<EditPreflight>()?);
            if issues.len() == 6 {
                break;
            }
        }
    }
    if !issues.is_empty() {
        let mut iter = issues.into_iter();
        let mut first = iter.next().unwrap();
        for other in iter {
            first
                .message
                .push_str(&format!("\n[also file {}] {}", other.file, other.message));
            first.pending.extend(other.pending);
        }
        return Err(first.into());
    }

    if items
        .iter()
        .all(|item| matches!(item, BatchItem::Unchanged { .. }))
    {
        return Err(EditPreflight::new(1, "All edits are no-ops; nothing written.".into()).into());
    }
    for key in &seen {
        anyhow::ensure!(
            !key.ancestors().skip(1).any(|p| seen.contains(p)),
            "batch path is inside another file: {}",
            key.display()
        );
    }
    let base = if args["files"].is_null() && bases.len() == 64 {
        bases
    } else {
        super::edit::sha256_hex(bases.as_bytes())
    };
    check_preview(args, &base)?;
    let undo_handle = (!dry_run).then(|| undo.lock().unwrap_or_else(|e| e.into_inner()).clone());
    let mut out_parts = Vec::with_capacity(items.len());
    let locks = if dry_run {
        out_parts.push(format!("Preview base: {base}"));
        Vec::new()
    } else {
        // Resolve missing parents before publishing any file: a missing
        // directory can hide an invalid final component during preflight.
        for item in &items {
            if let BatchItem::Write { path, .. } = item {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                require_new_file(path)?;
            }
        }
        // Use the original paths for filesystem operations, not comparison keys.
        let locks = super::edit::lock_files(items.iter().map(|item| match item {
            BatchItem::Edit { path, .. }
            | BatchItem::Write { path, .. }
            | BatchItem::Unchanged { path, .. } => path.as_path(),
        }))?;
        // Validate all targets under the same ordered locks. Per-file
        // publication still checks for changes made by external writers.
        for item in &items {
            match item {
                BatchItem::Edit {
                    path,
                    prepared: super::edit::PreparedEdit { base, .. },
                    ..
                }
                | BatchItem::Unchanged { path, base, .. } => {
                    anyhow::ensure!(
                        fs::symlink_metadata(path)?.is_file()
                            && fs::metadata(path)?.len() <= super::edit::MAX_EDIT_BYTES
                            && super::edit::sha256_hex(&fs::read(path)?) == *base,
                        "File changed while preparing batch: {}",
                        path.display()
                    );
                }
                BatchItem::Write { path, .. } => require_new_file(path)?,
            }
        }
        locks
    };
    for item in items {
        match item {
            BatchItem::Unchanged { raw_path, .. } => {
                out_parts.push(format!("=== {raw_path} ===\nUnchanged (no-op skipped)."));
            }
            BatchItem::Edit {
                raw_path,
                path,
                mut prepared,
            } => {
                if let Some(ref undo_h) = undo_handle {
                    let file = super::edit::WriteGuard::for_path(&locks, &path)?;
                    let warn = undo_h.write_and_record_locked(
                        &path,
                        prepared.content.as_bytes(),
                        Some(&prepared.base),
                        "edit",
                        file,
                    )?;
                    {
                        let mut guard = views.lock().unwrap_or_else(|e| e.into_inner());
                        prepared.retain_known_ranges();
                        prepared.record_view(&path, &mut guard);
                    }
                    if let Some(w) = warn {
                        prepared.diff.push_str(&format!("\n[note: {w}]"));
                    }
                }
                out_parts.push(format!("=== {raw_path} ===\n{}", prepared.diff));
            }
            BatchItem::Write {
                raw_path,
                path,
                content,
            } => {
                if let Some(ref undo_h) = undo_handle {
                    let file = super::edit::WriteGuard::for_path(&locks, &path)?;
                    require_new_file(&path)?;
                    let _ = undo_h.write_and_record_locked(
                        &path,
                        content.as_bytes(),
                        None,
                        "create",
                        file,
                    )?;
                    views
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .record_created(&path, content.as_bytes());
                }
                let lines = content.lines().count();
                out_parts.push(format!(
                    "=== {raw_path} ===\n{} {raw_path} ({} bytes, {lines} lines).",
                    if dry_run {
                        "[dryRun] Would create"
                    } else {
                        "Wrote"
                    },
                    content.len()
                ));
            }
        }
    }
    Ok(out_parts.join("\n\n"))
}

fn exec_undo(
    args: &Value,
    cwd: &Path,
    views: &Arc<Mutex<FileViewTracker>>,
    undo: &Arc<Mutex<FileUndoStack>>,
    undone_paths: &mut Vec<PathBuf>,
) -> anyhow::Result<String> {
    // A malformed selector must never fall back to undoing an unrelated file.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct UndoArgs {
        action: Option<String>,
        path: Option<String>,
        steps: Option<u64>,
        force: Option<bool>,
    }
    anyhow::ensure!(args.is_object(), "undo requires an argument object");
    let args: UndoArgs = serde_json::from_value(args.clone())?;
    let action = args.action.as_deref().unwrap_or("undo");
    if action == "list" {
        let stack = undo.lock().unwrap_or_else(|e| e.into_inner());
        return Ok(stack.format_list(cwd));
    }
    anyhow::ensure!(
        action == "undo",
        "Unknown undo action '{action}'. Use 'undo' or 'list'."
    );
    let target = args
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| resolve_path(cwd, raw));
    let steps = args.steps.unwrap_or(1);
    anyhow::ensure!((1..=20).contains(&steps), "undo 'steps' must be 1 to 20");
    let steps = steps as usize;
    let force = args.force.unwrap_or(false);

    let undo = undo.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let outcome = undo.undo_with(
        target.as_deref(),
        steps,
        force,
        |completed: &UndoOutcome| {
            views.lock().unwrap_or_else(|e| e.into_inner()).clear();
            undone_paths.extend(completed.touched_paths().map(Path::to_path_buf));
        },
    );
    Ok(outcome?.format_summary())
}

async fn exec_bash(
    call_id: &str,
    args: &Value,
    env: &SharedToolEnv<'_>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> anyhow::Result<shell::ShellResult> {
    anyhow::ensure!(
        args["background"].is_null()
            || args["background"] == false
            || (args["background"] == "false" && args.get("action").is_none()),
        "Invalid bash arguments. Omit background for foreground execution or use a boolean. Do not pass action to bash. Nothing was run."
    );
    let command = args
        .get("command")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("bash requires 'command'"))?;
    let dir = match args.get("cwd").and_then(|v| v.as_str()) {
        Some(raw) if !raw.trim().is_empty() => resolve_path(env.cwd, raw),
        _ => env.cwd.to_path_buf(),
    };
    let timeout = shell::foreground_timeout(command, args["timeout"].as_u64());
    let marker = shell::call_marker(&env.session.path, call_id);
    let report = env.events.map(|events| {
        let (events, id) = (events.clone(), call_id.to_owned());
        move |tail| {
            let _ = events.send(AgentEvent::ToolProgress {
                id: id.clone(),
                tail,
            });
        }
    });
    shell::run(
        command,
        &dir,
        timeout,
        &marker,
        env.session,
        cancel_rx,
        report
            .as_ref()
            .map(|f| f as &(dyn Fn(String) + Send + Sync)),
    )
    .await
}

fn exec_history_ref(args: &Value, session: &SessionStore) -> anyhow::Result<String> {
    let entry_id = args
        .get("entryId")
        .or_else(|| args.get("entry_id"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("history_ref requires 'entryId'"))?;
    let tool_call_id = args
        .get("toolCallId")
        .or_else(|| args.get("tool_call_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    let pattern = args
        .get("pattern")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let context = match args.get("context") {
        None | Some(Value::Null) => 2,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("history_ref 'context' must be a non-negative integer"))?
            .min(10) as usize,
    };
    if entry_id.starts_with(shell::output::PREFIX)
        || entry_id.starts_with(shell::output::EDIT_PREFIX)
        || entry_id.starts_with(shell::output::TOOL_PREFIX)
    {
        anyhow::ensure!(
            tool_call_id.is_none(),
            "Archived output references do not take toolCallId"
        );
        let offset = match args.get("offset") {
            Some(value) => value.as_u64().ok_or_else(|| {
                anyhow::anyhow!("Archived output offset must be a non-negative byte offset")
            })?,
            None => 0,
        };
        if let Some(pat) = pattern {
            return shell::output::search_archive(&session.path, entry_id, pat, offset, context);
        }
        return shell::output::read_page(&session.path, entry_id, offset);
    }
    let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    if let Some(pat) = pattern {
        return session.search_history_ref(entry_id, tool_call_id, pat, offset, context);
    }
    session.deref_history_ref(entry_id, tool_call_id, offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn tool_definitions_stay_clean_ascii_and_compact() {
        const TOTAL: usize = 18_000;
        const EACH: usize = 4_000;
        let sizes: Vec<(String, usize)> = builtin_tool_specs()
            .iter()
            .map(|t| {
                let raw = serde_json::to_string(t).unwrap();
                assert!(
                    raw.is_ascii(),
                    "tool schema '{}' must stay pure English ASCII: {raw}",
                    t.name
                );
                (t.name.clone(), raw.chars().count())
            })
            .collect();
        let total: usize = sizes.iter().map(|(_, n)| n).sum();
        assert!(
            total <= TOTAL,
            "{total} characters in total, limit {TOTAL}: {sizes:?}"
        );
        assert!(
            sizes.iter().all(|(_, n)| *n <= EACH),
            "limit for one tool is {EACH}: {sizes:?}"
        );
    }

    #[test]
    fn partial_undo_reports_only_completed_paths_and_retries_failed_removal() {
        let dir = tempfile::tempdir().unwrap();
        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let undo = Arc::new(Mutex::new(FileUndoStack::default()));
        let blocked = dir.path().join("blocked");
        let done = dir.path().join("done");
        for path in [&blocked, &done] {
            undo.lock()
                .unwrap()
                .write_and_record(path, b"new", None, "write")
                .unwrap();
        }
        let canonical = fs::canonicalize(&done).unwrap();
        fs::remove_file(&blocked).unwrap();
        fs::create_dir(&blocked).unwrap();
        let mut undone = Vec::new();
        let err = exec_undo(
            &json!({"steps": 2, "force": true}),
            dir.path(),
            &views,
            &undo,
            &mut undone,
        )
        .unwrap_err();
        let report = format!("{err:#}");
        assert!(
            report.contains("Partial undo") && report.contains(&canonical.display().to_string())
        );
        assert!(report.contains("blocked"));
        assert_eq!(undone, vec![canonical]);
        assert!(!done.exists());
        assert_eq!(undo.lock().unwrap().len(), 1);
        fs::remove_dir(&blocked).unwrap();
        fs::write(&blocked, "new").unwrap();
        undo.lock().unwrap().undo(None, 1, false).unwrap();
        assert!(!blocked.exists());
    }

    #[test]
    fn killed_workspace_writer_unblocks_tools_with_live_descendant() -> anyhow::Result<()> {
        use crate::agent::edit::lock_test::{self, TestChild, command, mark, until_mark};

        const TEST: &str = concat!(
            module_path!(),
            "::killed_workspace_writer_unblocks_tools_with_live_descendant"
        );
        if let Some(role) = lock_test::role() {
            let cwd = std::env::current_dir()?;
            let path = cwd.join("shared.txt");
            let views = Default::default();
            let undo = Default::default();
            match role.as_str() {
                "descendant" => return lock_test::descendant(&cwd),
                "holder" => {
                    let guard = lock_file(&path)?;
                    let _descendant = TestChild::spawn(&mut command(&cwd, TEST, "descendant")?)?;
                    mark(&cwd, "holder-ready")?;
                    until_mark(&cwd, "holder-stop")?;
                    drop(guard);
                }
                "edit" | "undo" => {
                    if role == "undo" {
                        exec_edit(
                            &json!({"path":"other.txt", "content":"also saved\n"}),
                            &cwd,
                            &views,
                            &undo,
                        )?;
                        exec_edit(
                            &json!({"path":"shared.txt", "edits":[{"oldText":"original", "newText":"saved"}]}),
                            &cwd,
                            &views,
                            &undo,
                        )?;
                    }
                    mark(&cwd, "waiter-ready")?;
                    until_mark(&cwd, "waiter-go")?;
                    mark(&cwd, "waiter-attempt")?;
                    match role.as_str() {
                        "edit" => exec_edit(
                            &json!({"path":"shared.txt", "edits":[{"oldText":"original", "newText":"edited"}]}),
                            &cwd,
                            &views,
                            &undo,
                        )?,
                        "undo" => {
                            exec_undo(&json!({"steps":2}), &cwd, &views, &undo, &mut Vec::new())?
                        }
                        _ => unreachable!(),
                    };
                    mark(&cwd, "waiter-done")?;
                }
                _ => anyhow::bail!("unknown crash-lock role: {role}"),
            }
            return Ok(());
        }

        for (tool, blocked, final_text) in [
            ("edit", "original\n", "edited\n"),
            ("undo", "saved\n", "original\n"),
        ] {
            let dir = tempfile::tempdir()?;
            let cwd = dir.path();
            let path = cwd.join("shared.txt");
            fs::write(&path, "original\n")?;
            let mut waiter = TestChild::spawn(&mut command(cwd, TEST, tool)?)?;
            until_mark(cwd, "waiter-ready")?;
            let mut holder = TestChild::spawn(&mut command(cwd, TEST, "holder")?)?;
            until_mark(cwd, "holder-ready")?;
            until_mark(cwd, "descendant-ready")?;
            mark(cwd, "waiter-go")?;
            until_mark(cwd, "waiter-attempt")?;
            waiter.remains_running()?;
            assert!(!cwd.join("waiter-done").try_exists()?, "{tool}");
            assert_eq!(fs::read_to_string(&path)?, blocked, "{tool}");
            let other = cwd.join("other.txt");
            if tool == "undo" {
                assert_eq!(fs::read_to_string(&other)?, "also saved\n");
            }
            holder.kill_holder()?;
            assert!(waiter.wait()?.success(), "{tool}");
            assert!(cwd.join("waiter-done").try_exists()?, "{tool}");
            assert_eq!(fs::read_to_string(&path)?, final_text, "{tool}");
            assert!(!other.try_exists()?);
            mark(cwd, "descendant-stop")?;
            until_mark(cwd, "descendant-done")?;
        }
        Ok(())
    }

    #[test]
    fn parallel_cli_edits_preserve_every_committed_line() -> anyhow::Result<()> {
        const CHILD: &str = "GAP_TEST_EDIT_PROCESS_INDEX";
        if let Ok(i) = std::env::var(CHILD) {
            let cwd = std::env::current_dir()?;
            fs::write(format!("ready-{i}"), [])?;
            let start = std::time::Instant::now();
            while !cwd.join("go").exists() {
                anyhow::ensure!(start.elapsed().as_secs() < 30, "parent did not signal");
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            for j in 0..8 {
                exec_edit(
                    &json!({"path":"shared.txt", "edits":[{
                        "oldText": format!("old-{i}-{j}"), "newText": format!("new-{i}-{j}")
                    }]}),
                    &cwd,
                    &Default::default(),
                    &Default::default(),
                )?;
            }
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("shared.txt");
        let original: String = (0..12)
            .flat_map(|i| (0..8).map(move |j| format!("old-{i}-{j}\n")))
            .collect();
        fs::write(&path, &original)?;
        let mut children = Vec::new();
        for i in 0..12 {
            children.push(
                std::process::Command::new(std::env::current_exe()?)
                    .current_dir(dir.path())
                    .arg("parallel_cli_edits_preserve_every_committed_line")
                    .env(CHILD, i.to_string())
                    .env("GAP_HOME", dir.path())
                    .stdout(std::process::Stdio::piped())
                    .spawn()?,
            );
        }
        let start = std::time::Instant::now();
        while !(0..12).all(|i| dir.path().join(format!("ready-{i}")).exists())
            && start.elapsed().as_secs() < 20
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        fs::write(dir.path().join("go"), [])?;
        let outputs = children
            .into_iter()
            .map(std::process::Child::wait_with_output)
            .collect::<std::io::Result<Vec<_>>>()?;
        for out in outputs {
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
        assert_eq!(fs::read_to_string(path)?, original.replace("old-", "new-"));
        Ok(())
    }

    #[test]
    fn blocked_file_does_not_stall_other_edits_and_writes_in_the_same_runtime() {
        use crate::agent::edit::{file_key, sha256_hex};
        use std::sync::mpsc;

        // Existing workspace locks are striped. Select distinct stripes so that
        // this test checks the runtime's undo lock, not a workspace collision.
        fn stripe(path: &Path) -> String {
            let key = file_key(path);
            #[cfg(windows)]
            let key = key.to_string_lossy().to_lowercase();
            #[cfg(windows)]
            let bytes = key.as_bytes();
            #[cfg(not(windows))]
            let bytes = key.as_os_str().as_encoded_bytes();
            sha256_hex(bytes)[..2].to_owned()
        }

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let blocked = cwd.join("blocked");
        let blocked_stripe = stripe(&blocked);
        let independent = (0..256)
            .map(|i| format!("independent-{i}"))
            .find(|name| stripe(&cwd.join(name)) != blocked_stripe)
            .unwrap();
        let views = Default::default();
        let undo = Default::default();
        for block_edit in [false, true] {
            fs::write(&blocked, "original\n").unwrap();
            fs::write(cwd.join(&independent), "original\n").unwrap();
            exec_read(&json!({"path":"blocked"}), cwd, &views, None, &mut vec![]).unwrap();
            exec_read(
                &json!({"path":&independent}),
                cwd,
                &views,
                None,
                &mut vec![],
            )
            .unwrap();
            let file = lock_file(&blocked).unwrap();
            let (started_tx, started_rx) = mpsc::channel();
            let (blocked_tx, blocked_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            std::thread::scope(|scope| {
                let mutate = |path: &str, edit| {
                    if edit {
                        exec_edit(
                            &json!({"path":path,"edits":[{"oldText":"original","newText":"updated"}]}),
                            cwd,
                            &views,
                            &undo,
                        )
                    } else {
                        exec_edit(
                            &json!({"path":path,"content":"updated\n"}),
                            cwd,
                            &views,
                            &undo,
                        )
                    }
                };
                let blocked_op = scope.spawn(move || {
                    started_tx.send(()).unwrap();
                    blocked_tx.send(mutate("blocked", block_edit)).unwrap();
                });
                started_rx.recv().unwrap();
                let waiting = blocked_rx.recv_timeout(Duration::from_millis(150));
                let independent_op = scope.spawn({
                    let independent = &independent;
                    move || done_tx.send(mutate(independent, !block_edit)).unwrap()
                });
                let progress = done_rx.recv_timeout(Duration::from_secs(5));
                drop(file);
                blocked_op.join().unwrap();
                independent_op.join().unwrap();
                assert!(matches!(waiting, Err(mpsc::RecvTimeoutError::Timeout)));
                progress
                    .expect("independent file waited for the blocked file")
                    .unwrap();
                blocked_rx.recv().unwrap().unwrap();
            });
            assert_eq!(
                fs::read_to_string(cwd.join(&independent)).unwrap(),
                "updated\n"
            );
        }
        assert_eq!(undo.lock().unwrap().len(), 4);
    }

    #[test]
    fn concurrent_edits_do_not_lose_successful_updates() {
        use std::sync::Barrier;
        use std::thread;

        const WORKERS: usize = 24;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let path = cwd.join("shared.txt");
        let original: String = (0..WORKERS).map(|i| format!("before-{i}\n")).collect();
        for round in 0..6 {
            fs::write(&path, &original).unwrap();
            let start = Barrier::new(WORKERS);
            let shared = Arc::new(Mutex::new(FileUndoStack::default()));
            thread::scope(|scope| {
                let handles: Vec<_> = (0..WORKERS)
                    .map(|i| {
                        let start = &start;
                        // Exercise both one runtime and agents sharing only the workspace.
                        let undo = if round % 2 == 0 {
                            Arc::clone(&shared)
                        } else {
                            Default::default()
                        };
                        scope.spawn(move || {
                            let views = Default::default();
                            start.wait();
                            exec_edit(
                                &json!({"path": "./shared.txt", "edits": [{
                                    "oldText": format!("before-{i}"),
                                    "newText": format!("after-{i}")
                                }]}),
                                cwd,
                                &views,
                                &undo,
                            )
                        })
                    })
                    .collect();
                let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
                let final_text = fs::read_to_string(&path).unwrap();
                for (i, result) in results.into_iter().enumerate() {
                    result.unwrap();
                    assert_eq!(
                        final_text.lines().nth(i).unwrap(),
                        format!("after-{i}"),
                        "successful edit {i} was lost"
                    );
                }
            });
            if round % 2 == 0 {
                assert_eq!(shared.lock().unwrap().len(), WORKERS);
                shared.lock().unwrap().undo(None, WORKERS, false).unwrap();
                assert_eq!(fs::read_to_string(&path).unwrap(), original);
            }
        }
    }

    #[test]
    fn concurrent_writes_capture_each_predecessor() {
        use std::sync::Barrier;
        use std::thread;

        const WORKERS: usize = 24;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let path = cwd.join("nested/file");
        #[cfg(unix)]
        std::os::unix::fs::symlink(cwd, cwd.join("alias")).unwrap();
        #[cfg(unix)]
        let alias = "alias/nested/./file";
        #[cfg(not(unix))]
        let alias = "nested/./file";
        let start = Barrier::new(WORKERS);
        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let stacks = thread::scope(|scope| {
            let handles: Vec<_> = (0..WORKERS)
                .map(|i| {
                    let start = &start;
                    let views = &views;
                    scope.spawn(move || {
                        let undo = Arc::new(Mutex::new(FileUndoStack::default()));
                        let raw_path = if i % 2 == 0 { alias } else { "nested/file" };
                        let target = resolve_path(cwd, raw_path);
                        let content = i.to_string();
                        start.wait();
                        let file = lock_file(&target).unwrap();
                        let handle = undo.lock().unwrap().clone();
                        handle
                            .write_and_record_locked(
                                &target,
                                content.as_bytes(),
                                None,
                                "edit",
                                &file,
                            )
                            .unwrap();
                        views.lock().unwrap().record(&target, content.as_bytes());
                        undo
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });

        // The last committed write also owns the last published view.
        assert!(
            views
                .lock()
                .unwrap()
                .is_fresh(&path, &fs::read(&path).unwrap())
        );

        // Every successful write must have captured the immediately previous
        // version. Unwinding in commit order must visit all 24 then remove it.
        for _ in 0..WORKERS {
            let writer: usize = fs::read_to_string(&path).unwrap().parse().unwrap();
            exec_undo(
                &json!({"path": alias}),
                cwd,
                &Default::default(),
                &stacks[writer],
                &mut Vec::new(),
            )
            .unwrap();
        }
        assert!(!path.exists());
    }

    #[test]
    fn concurrent_undo_never_clobbers_newer_write() {
        use std::sync::Barrier;
        use std::thread;

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let path = cwd.join("file");
        // Both restoring a prior snapshot and removing a created file race
        // against an overwrite in another runtime.
        for original in [None, Some("original".repeat(16 * 1024))] {
            for _ in 0..16 {
                if let Some(original) = &original {
                    fs::write(&path, original).unwrap();
                }
                let older = Arc::new(Mutex::new(FileUndoStack::default()));
                let newer = Arc::new(Mutex::new(FileUndoStack::default()));
                let views = Default::default();
                let locked_write = |text: &str, stack: &Arc<Mutex<FileUndoStack>>| {
                    let file = lock_file(&path).unwrap();
                    let handle = stack.lock().unwrap().clone();
                    handle
                        .write_and_record_locked(&path, text.as_bytes(), None, "edit", &file)
                        .unwrap();
                };
                locked_write("older", &older);
                let start = Barrier::new(2);
                let result = thread::scope(|scope| {
                    let undo = scope.spawn(|| {
                        start.wait();
                        exec_undo(
                            &json!({"path":"file"}),
                            cwd,
                            &views,
                            &older,
                            &mut Vec::new(),
                        )
                    });
                    start.wait();
                    locked_write("newer", &newer);
                    undo.join().unwrap()
                });
                assert_eq!(fs::read_to_string(&path).unwrap(), "newer");
                exec_undo(&json!({}), cwd, &views, &newer, &mut Vec::new()).unwrap();
                match result {
                    Ok(_) => match &original {
                        Some(original) => assert_eq!(&fs::read_to_string(&path).unwrap(), original),
                        None => assert!(!path.exists()),
                    },
                    Err(err) => {
                        assert!(
                            err.to_string().contains("modified outside write/edit"),
                            "{err:#}"
                        );
                        assert_eq!(fs::read_to_string(&path).unwrap(), "older");
                        exec_undo(&json!({}), cwd, &views, &older, &mut Vec::new()).unwrap();
                    }
                }
            }
        }
    }

    #[test]
    fn undo_snapshot_warning_matches_actual_undo_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample");
        for extra in [0, 1] {
            let original = vec![b'x'; 2 * 1024 * 1024 + extra];
            fs::write(&path, &original).unwrap();
            let undo = Arc::new(Mutex::new(FileUndoStack::default()));
            let file = lock_file(&path).unwrap();
            let warn = undo
                .lock()
                .unwrap()
                .clone()
                .write_and_record_locked(&path, b"new", None, "edit", &file)
                .unwrap();
            drop(file);
            assert_eq!(warn.is_none(), extra == 0);
            let result = undo.lock().unwrap().undo(None, 1, false);
            assert_eq!(result.is_ok(), extra == 0);
            assert_eq!(
                fs::read(&path).unwrap(),
                if extra == 0 {
                    original
                } else {
                    b"new".to_vec()
                }
            );
        }
    }

    #[test]
    fn malformed_undo_cannot_revert_the_latest_file_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let undo = Arc::new(Mutex::new(FileUndoStack::default()));
        exec_edit(
            &json!({"path":"a", "content":"keep"}),
            dir.path(),
            &views,
            &undo,
        )
        .unwrap();
        for args in [
            json!([]),
            json!({"path":["other"]}),
            json!({"paths":"other"}),
            json!({"steps":-1}),
            json!({"steps":0}),
            json!({"steps":21}),
            json!({"action":42}),
            json!({"force":"false"}),
        ] {
            assert!(
                exec_undo(&args, dir.path(), &views, &undo, &mut Vec::new()).is_err(),
                "{args}"
            );
        }
        assert_eq!(fs::read(dir.path().join("a")).unwrap(), b"keep");
        assert_eq!(undo.lock().unwrap().len(), 1);
    }

    #[test]
    fn undo_tool_reverts_write_and_edit_without_touching_bash() {
        let dir = tempfile::tempdir().unwrap();
        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let undo = Arc::new(Mutex::new(FileUndoStack::default()));
        let file = dir.path().join("demo.txt");
        fs::write(&file, "good\n").unwrap();

        exec_edit(
            &json!({
                "path": file.to_string_lossy(),
                "edits": [{"oldText": "good", "newText": "bad"}]
            }),
            dir.path(),
            &views,
            &undo,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "bad\n");

        let mut undone = Vec::new();
        let listed = exec_undo(
            &json!({"action": "list"}),
            dir.path(),
            &views,
            &undo,
            &mut undone,
        )
        .unwrap();
        assert!(listed.contains("demo.txt"));
        assert!(undone.is_empty());

        let ok = exec_undo(
            &json!({"action": "undo"}),
            dir.path(),
            &views,
            &undo,
            &mut undone,
        )
        .unwrap();
        assert!(ok.contains("restored"));
        assert_eq!(undone.len(), 1);
        assert_eq!(fs::read_to_string(&file).unwrap(), "good\n");
    }

    #[tokio::test]
    async fn read_tool_reads_png_and_converts_bmp_to_image_attachment() {
        use ::image::{DynamicImage, ImageFormat, Rgb, RgbImage};
        use base64::Engine as _;

        let dir = tempfile::tempdir().unwrap();
        let mut session = SessionStore::open_at(dir.path().join("s.jsonl")).unwrap();
        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let undo = Arc::new(Mutex::new(FileUndoStack::default()));
        let mut gate = GapGate::from_env();

        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(12, 10, Rgb([20, 140, 220])));
        let png_path = dir.path().join("sample.png");
        img.save_with_format(&png_path, ImageFormat::Png).unwrap();
        let bmp_path = dir.path().join("legacy.bmp");
        img.save_with_format(&bmp_path, ImageFormat::Bmp).unwrap();

        let (_cancel_tx, mut cancel_rx) = watch::channel(false);
        let png_out = execute_tool(
            "read",
            &json!({"path": "sample.png"}),
            ExclusiveToolContext {
                call_id: "c",
                cwd: dir.path(),
                views: &views,
                undo: &undo,
                gate: &mut gate,
                session: &mut session,
                cancel_rx: &mut cancel_rx,
                events: None,
                mcp_servers: &ClientServers::default(),
            },
        )
        .await;
        assert!(!png_out.is_error);
        assert!(png_out.content.contains("Read image file [image/png]"));
        assert_eq!(png_out.images.len(), 1);
        assert_eq!(png_out.images[0].mime_type, "image/png");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&png_out.images[0].data)
            .unwrap();
        assert!(decoded.starts_with(b"\x89PNG\r\n\x1a\n"));

        let bmp_out = execute_tool(
            "read",
            &json!({"path": "legacy.bmp"}),
            ExclusiveToolContext {
                call_id: "c",
                cwd: dir.path(),
                views: &views,
                undo: &undo,
                gate: &mut gate,
                session: &mut session,
                cancel_rx: &mut cancel_rx,
                events: None,
                mcp_servers: &ClientServers::default(),
            },
        )
        .await;
        assert!(!bmp_out.is_error);
        assert!(
            bmp_out
                .content
                .contains("converted from image/bmp to image/png")
        );
        assert_eq!(bmp_out.images.len(), 1);
        assert_eq!(bmp_out.images[0].mime_type, "image/png");
    }

    #[tokio::test]
    async fn bash_tool_aborts_process_tree_immediately_on_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = SessionStore::open_at(dir.path().join("s.jsonl")).unwrap();
        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let undo = Arc::new(Mutex::new(FileUndoStack::default()));
        let mut gate = GapGate::from_env();
        let (cancel_tx, mut cancel_rx) = watch::channel(false);

        let started = std::time::Instant::now();
        let stopper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let _ = cancel_tx.send(true);
        });
        let out = execute_tool(
            "bash",
            &json!({"command": "sleep 30", "timeout": 30}),
            ExclusiveToolContext {
                call_id: "c",
                cwd: dir.path(),
                views: &views,
                undo: &undo,
                gate: &mut gate,
                session: &mut session,
                cancel_rx: &mut cancel_rx,
                events: None,
                mcp_servers: &ClientServers::default(),
            },
        )
        .await;
        let _ = stopper.await;
        assert!(out.is_error);
        assert!(out.content.contains("aborted"), "got: {}", out.content);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "abort took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn resolves_tilde_and_wsl_windows_drive_paths() {
        let cwd = Path::new("/tmp/work");
        if let Some(home) = crate::agent::host_home_dir() {
            assert_eq!(resolve_path(cwd, "~/foo/bar"), home.join("foo/bar"));
        }
        #[cfg(not(windows))]
        if Path::new("/mnt/c").is_dir() {
            assert_eq!(
                resolve_path(cwd, r"C:\Users\ExampleUser\Desktop\test.png"),
                PathBuf::from("/mnt/c/Users/ExampleUser/Desktop/test.png")
            );
        }
        #[cfg(windows)]
        {
            assert_eq!(
                resolve_path(cwd, r"C:\Users\ExampleUser\Desktop\test.png"),
                PathBuf::from(r"C:\Users\ExampleUser\Desktop\test.png")
            );
            assert_eq!(
                resolve_path(cwd, "/c/Users/ExampleUser/Desktop/test.png"),
                PathBuf::from(r"C:\Users\ExampleUser\Desktop\test.png")
            );
        }
    }

    #[test]
    fn parses_git_bash_posix_drive_paths() {
        assert_eq!(
            parse_posix_drive_path("/c/Users/user"),
            Some(('C', "Users/user"))
        );
        assert_eq!(parse_posix_drive_path("/D/"), Some(('D', "")));
        assert_eq!(parse_posix_drive_path("/c"), Some(('C', "")));
        assert_eq!(parse_posix_drive_path("/mnt/c/Users"), None);
        assert_eq!(parse_posix_drive_path("C:\\Users"), None);
        assert_eq!(parse_posix_drive_path("/"), None);
    }

    #[test]
    fn optional_zero_and_empty_tool_args_fall_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = SessionStore::open_at(dir.path().join("s.jsonl")).unwrap();
        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let undo = Arc::new(Mutex::new(FileUndoStack::default()));
        let file = dir.path().join("a.txt");
        fs::write(&file, "line1\nline2\n").unwrap();

        let mut images = Vec::new();
        let read_out = exec_read(
            &json!({"path": "a.txt", "offset": 0, "limit": 0}),
            dir.path(),
            &views,
            None,
            &mut images,
        )
        .unwrap();
        assert!(
            read_out.contains("line1") && read_out.contains("line2"),
            "{read_out}"
        );

        let entry = session
            .append(SessionPayload::Message {
                message: crate::provider::types::ChatMessage::user("remember me"),
            })
            .unwrap();
        let recovered = exec_history_ref(
            &json!({"entryId": entry.id, "toolCallId": "", "offset": 0}),
            &session,
        )
        .unwrap();
        assert_eq!(recovered, "remember me");

        let searched_entry = exec_history_ref(
            &json!({"entryId": entry.id, "pattern": "remember", "context": 0}),
            &session,
        )
        .unwrap();
        assert!(
            searched_entry.contains("1 matching line(s)") && searched_entry.contains("remember me"),
            "{searched_entry}"
        );

        let (bash_id, _) =
            shell::output::save_bash(&session.path, "ok\nFAILED test_x\ndetail\n").unwrap();
        let searched_archive = exec_history_ref(
            &json!({"entryId": bash_id, "pattern": "FAILED", "context": 1}),
            &session,
        )
        .unwrap();
        assert!(
            searched_archive.contains("1 matching line(s)")
                && searched_archive.contains("FAILED test_x")
                && searched_archive.contains("detail"),
            "{searched_archive}"
        );
        assert!(
            exec_history_ref(
                &json!({"entryId": bash_id, "pattern": "FAILED", "context": -1}),
                &session,
            )
            .is_err()
        );

        assert!(
            exec_read(&json!({"path": ""}), dir.path(), &views, None, &mut images)
                .unwrap_err()
                .to_string()
                .contains("non-empty")
        );
        assert!(
            exec_edit(&json!({"path": "", "edits": []}), dir.path(), &views, &undo)
                .unwrap_err()
                .to_string()
                .contains("non-empty")
        );
    }

    #[test]
    fn read_directory_layout_and_scoped_outline() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(dir.path().join("src/info.txt"), "notes").unwrap();
        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let read = |args: Value| exec_read(&args, dir.path(), &views, None, &mut vec![]).unwrap();
        let layout = read(json!({"path":"src/"}));
        assert!(
            layout.contains("main.rs")
                && layout.contains("info.txt")
                && layout.contains("Repository layout"),
            "{layout}"
        );
        let outline = read(json!({"path":"src","mode":"outline"}));
        assert!(outline.contains("fn main()  (L1)"), "{outline}");
    }

    #[test]
    fn round1_read_write_edit_validation_regressions() {
        let dir = tempfile::tempdir().unwrap();
        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let undo = Arc::new(Mutex::new(FileUndoStack::default()));
        let mut images = Vec::new();

        let empty = dir.path().join("empty.txt");
        fs::write(&empty, "").unwrap();
        let out_empty = exec_read(
            &json!({"path": "empty.txt"}),
            dir.path(),
            &views,
            None,
            &mut images,
        )
        .unwrap();
        assert!(out_empty.contains("0 lines, empty"), "{out_empty}");
        assert!(!out_empty.contains("1..0"), "{out_empty}");

        let short = dir.path().join("short.txt");
        fs::write(&short, "one\ntwo\n").unwrap();
        let out_past = exec_read(
            &json!({"path": "short.txt", "offset": 50}),
            dir.path(),
            &views,
            None,
            &mut images,
        )
        .unwrap();
        assert!(out_past.contains("exceeds file length"), "{out_past}");

        let unread = dir.path().join("unread.txt");
        fs::write(&unread, "alpha\nbeta\n").unwrap();
        assert!(
            exec_read(
                &json!({"path": "unread.txt", "offset": -1}),
                dir.path(),
                &views,
                None,
                &mut images
            )
            .is_err()
        );
        assert!(!views.lock().unwrap().is_fresh(&unread, b"alpha\nbeta\n"));
        let _ = exec_read(
            &json!({"path": "unread.txt", "offset": 1}),
            dir.path(),
            &views,
            None,
            &mut images,
        )
        .unwrap();
        assert!(views.lock().unwrap().is_fresh(&unread, b"alpha\nbeta\n"));

        let nul_file = dir.path().join("nul.bin");
        fs::write(&nul_file, b"hello\x00world\x00").unwrap();
        let err = exec_read(
            &json!({"path": "nul.bin"}),
            dir.path(),
            &views,
            None,
            &mut images,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("binary"), "{err}");

        let target = dir.path().join("dry.txt");
        fs::write(&target, "foo\n").unwrap();
        assert!(
            exec_edit(
                &json!({"path": "dry.txt", "dryRun": "true", "edits": [{"oldText": "foo", "newText": "bar"}]}),
                dir.path(),
                &views,
                &undo,
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "foo\n");

        let dry_res = exec_edit(
            &json!({"path": "dry.txt", "dryRun": null, "dry_run": true, "edits": [{"oldText": "foo", "newText": "bar"}]}),
            dir.path(),
            &views,
            &undo,
        )
        .unwrap();
        assert!(dry_res.contains("[dryRun]"), "{dry_res}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "foo\n");

        assert!(
            exec_edit(
                &json!({"path": "newdir/", "content": "x"}),
                dir.path(),
                &views,
                &undo
            )
            .is_err()
        );
        assert!(!dir.path().join("newdir").exists());

        let long_file = dir.path().join("long.txt");
        fs::write(&long_file, "l1\nl2\nl3\nl4\nl5").unwrap();
        let partial_out = exec_read(
            &json!({"path": "long.txt", "offset": 1, "limit": 2}),
            dir.path(),
            &views,
            None,
            &mut images,
        )
        .unwrap();
        assert!(partial_out.contains("no final newline"), "{partial_out}");
        let err_unread = exec_edit(
            &json!({"path": "long.txt", "edits": [{"startLine": 5, "endLine": 5, "newText": "FIVE"}]}),
            dir.path(),
            &views,
            &undo,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err_unread.contains("Unread or truncated lines"),
            "{err_unread}"
        );
        let err_partial_rewrite = exec_edit(
            &json!({"path": "long.txt", "content": "replaced\n"}),
            dir.path(),
            &views,
            &undo,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err_partial_rewrite.contains("full read before replacement"),
            "{err_partial_rewrite}"
        );
    }

    #[test]
    fn whole_content_requires_a_current_complete_read_and_undo_restores_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let p = cwd.join("a");
        let original = "\u{feff}one\r\ntwo\r\n";
        fs::write(&p, original).unwrap();
        let views = Default::default();
        let undo = Default::default();
        let args = json!({"path":"a","content":"new\nend\n"});
        let apply = |a: &Value| exec_edit(a, cwd, &views, &undo);
        let read = |a: &Value| exec_read(a, cwd, &views, None, &mut vec![]).unwrap();
        assert!(apply(&args).is_err());
        read(&json!({"path":"a","limit":1}));
        assert!(apply(&args).is_err());
        read(&json!({"path":"a"}));
        let mut preview = args.clone();
        preview["dryRun"] = json!(true);
        let result = apply(&preview).unwrap();
        assert!(result.contains("-one") || result.contains("-\u{feff}one"));
        assert_eq!(fs::read_to_string(&p).unwrap(), original);
        assert!(undo.lock().unwrap().is_empty());
        assert!(apply(&json!({"path":"a","content":""})).is_err());
        apply(&args).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "\u{feff}new\r\nend\r\n");
        exec_undo(&json!({"path":"a"}), cwd, &views, &undo, &mut vec![]).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), original);
        read(&json!({"path":"a"}));
        fs::write(&p, "human").unwrap();
        assert!(apply(&args).is_err());
        read(&json!({"path":"a"}));
        preview["dryRun"] = json!(false);
        preview["_preview_base"] = json!(
            result
                .lines()
                .next()
                .unwrap()
                .strip_prefix("Preview base: ")
                .unwrap()
        );
        assert!(
            apply(&preview)
                .unwrap_err()
                .to_string()
                .contains("changed since preview")
        );
        assert_eq!(fs::read_to_string(&p).unwrap(), "human");
        for large in [
            "x\n".repeat(121),
            "x".repeat(4000),
            format!("{}\n", "x".repeat(800)).repeat(21),
        ] {
            fs::write(&p, &large).unwrap();
            read(&json!({"path":"a"}));
            assert!(apply(&args).is_err());
            assert_eq!(fs::read_to_string(&p).unwrap(), large);
        }
    }

    #[test]
    fn retry_rewrite_as_fragments_and_keep_eof_coverage() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let views = Default::default();
        let undo = Default::default();
        fs::write(cwd.join("a"), "ab\n").unwrap();
        exec_read(&json!({"path":"a"}), cwd, &views, None, &mut vec![]).unwrap();
        let preview = exec_edit(
            &json!({"path":"a","content":"X\n","dryRun":true}),
            cwd,
            &views,
            &undo,
        )
        .unwrap();
        let base = preview
            .lines()
            .next()
            .unwrap()
            .strip_prefix("Preview base: ")
            .unwrap();
        exec_edit(&json!({"path":"a","_preview_base":base,"edits":[{"oldText":"a","newText":"X\n"},{"oldText":"b\n","newText":""},{"afterLine":1,"newText":"Y"}]}),cwd,&views,&undo).unwrap();
        assert_eq!(fs::read_to_string(cwd.join("a")).unwrap(), "X\nY\n");
    }

    #[test]
    fn empty_bom_file_remains_fully_viewed() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let views = Default::default();
        let undo = Default::default();
        fs::write(cwd.join("a"), "\u{feff}abc\n").unwrap();
        exec_read(&json!({"path":"a"}), cwd, &views, None, &mut vec![]).unwrap();
        for op in [
            json!({"startLine":1,"endLine":1,"newText":""}),
            json!({"afterLine":0,"newText":"new\n"}),
        ] {
            exec_edit(&json!({"path":"a","edits":[op]}), cwd, &views, &undo).unwrap();
        }
        assert_eq!(fs::read_to_string(cwd.join("a")).unwrap(), "\u{feff}new\n");
    }

    #[test]
    fn mixed_rewrite_batch_preflights_all_and_undo_is_per_file() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let views = Default::default();
        let undo = Default::default();
        fs::write(cwd.join("a"), "stub").unwrap();
        fs::write(cwd.join("b"), "old").unwrap();
        let args = json!({"files":[{"path":"new","content":"added"},{"path":"a","content":"implementation"},{"path":"b","edits":[{"oldText":"old","newText":"patched"}]}]});
        assert!(exec_edit(&args, cwd, &views, &undo).is_err());
        assert!(!cwd.join("new").exists());
        exec_read(&json!({"path":"a"}), cwd, &views, None, &mut vec![]).unwrap();
        exec_edit(&args, cwd, &views, &undo).unwrap();
        for (file, want) in [("new", "added"), ("a", "implementation"), ("b", "patched")] {
            assert_eq!(fs::read_to_string(cwd.join(file)).unwrap(), want);
            exec_undo(&json!({"path":file}), cwd, &views, &undo, &mut vec![]).unwrap();
        }
        assert!(!cwd.join("new").exists());
        assert_eq!(fs::read_to_string(cwd.join("a")).unwrap(), "stub");
        assert_eq!(fs::read_to_string(cwd.join("b")).unwrap(), "old");
    }

    #[test]
    fn create_only_and_legacy_overwrite_guards() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let original = "line\n".repeat(61);
        fs::write(&path, &original).unwrap();
        let views = Default::default();
        let undo = Default::default();
        let args = json!({"path":"file","content":"replacement"});
        for request in [
            args.clone(),
            json!({"files":[{"path":"other","content":"x"},args]}),
            json!({"files":[{"path":"other","content":"x"},{"path":"other/child","content":"y"}]}),
            json!({"files":[{"path":"other","content":"x"},{"path":"./other","content":"y"}]}),
        ] {
            assert!(exec_edit(&request, dir.path(), &views, &undo).is_err());
            assert!(!dir.path().join("other").exists());
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
            assert!(undo.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn unsafe_batch_inputs_and_preview_typos_never_publish_files() {
        let dir = tempfile::tempdir().unwrap();
        let views = Default::default();
        let undo = Default::default();
        let path = dir.path().join("a");
        fs::write(&path, "old").unwrap();
        let patch = json!({"path":"a","edits":[{"oldText":"old","newText":"new"}]});
        let mut preview = patch.clone();
        preview["dryrun"] = json!(true);
        for args in [
            preview,
            json!({"files":[patch,{"path":"z","content":"a\u{0}b"}]}),
            json!({"files":[patch,{"path":"z","content":"bad","dryrun":true}]}),
            json!({"files":[patch,{"path":format!("nested/{}", "x".repeat(300)), "content":"x"}]}),
            json!({"files":[patch,{"path":"z","content":"x"}],"dryRun":false,"dry_run":true}),
        ] {
            assert!(exec_edit(&args, dir.path(), &views, &undo).is_err());
            assert_eq!(fs::read(&path).unwrap(), b"old");
            assert!(!dir.path().join("z").exists());
            assert!(undo.lock().unwrap().is_empty());
        }
        let padded = json!({"files":[{"path":"a","content":"","edits":patch["edits"]},{"path":"z","content":"","edits":[]}]});
        exec_edit(&padded, dir.path(), &views, &undo).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert!(fs::read(dir.path().join("z")).unwrap().is_empty());
    }

    #[test]
    fn competing_batches_do_not_split_the_winning_update() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        for _ in 0..12 {
            for name in ["a", "b"] {
                fs::write(cwd.join(name), "old").unwrap();
            }
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                let run = |names: [&str; 2], value: &str| {
                    let files = names.map(
                        |path| json!({"path":path,"edits":[{"oldText":"old","newText":value}]}),
                    );
                    barrier.wait();
                    exec_edit(
                        &json!({"files":files}),
                        cwd,
                        &Default::default(),
                        &Default::default(),
                    )
                    .is_ok()
                };
                let other = scope.spawn(move || run(["b", "a"], "two"));
                let first = run(["a", "b"], "one");
                assert_ne!(first, other.join().unwrap());
                for name in ["a", "b"] {
                    assert_eq!(
                        fs::read_to_string(cwd.join(name)).unwrap(),
                        if first { "one" } else { "two" }
                    );
                }
            });
        }
    }

    #[cfg(windows)]
    #[test]
    fn batch_rejects_case_aliases_before_creating_any_files_or_directories() {
        for (first, second, error) in [
            ("Same.txt", "same.TXT", "duplicate path"),
            ("Dir", "dir/child", "inside another file"),
            ("nested/Child", "NESTED", "inside another file"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            for preview in [true, false] {
                let args = json!({"dryRun":preview,"files":[
                    {"path":"earlier","content":"must not leak"},
                    {"path":first,"content":"one"},
                    {"path":second,"content":"two"}
                ]});
                let err = exec_edit(&args, dir.path(), &Default::default(), &Default::default())
                    .unwrap_err();
                assert!(err.to_string().contains(error), "{err}");
                assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
            }
        }
    }

    #[test]
    fn mixed_batch_skips_validated_noops_without_writing_or_undoing_them() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let views = Default::default();
        let undo = Default::default();
        for file in ["a", "b", "c"] {
            fs::write(cwd.join(file), "one\ntwo\n").unwrap();
        }
        let mut args = json!({"files":[
            {"path":"a","edits":[{"afterLine":1,"newText":""}]},
            {"path":"b","edits":[{"startLine":1,"endLine":2,"newText":"one\ntwo"}]},
            {"path":"c","edits":[{"oldText":"two","newText":"three"}]},
            {"path":"new","content":"created"}
        ]});
        // Even a no-op must not bypass the read guard.
        assert!(exec_edit(&args, cwd, &views, &undo).is_err());
        for file in ["a", "b"] {
            exec_read(&json!({"path":file}), cwd, &views, None, &mut vec![]).unwrap();
        }
        let only = json!({"files":&args["files"].as_array().unwrap()[..2]});
        assert!(
            exec_edit(&only, cwd, &views, &undo)
                .unwrap_err()
                .to_string()
                .contains("no-ops")
        );
        args["dryRun"] = json!(true);
        let preview = exec_edit(&args, cwd, &views, &undo).unwrap();
        assert_eq!(preview.matches("no-op skipped").count(), 2);
        assert!(undo.lock().unwrap().is_empty());
        assert!(!cwd.join("new").exists());
        args["dryRun"] = json!(false);
        args["_preview_base"] = json!(
            preview
                .lines()
                .next()
                .unwrap()
                .strip_prefix("Preview base: ")
                .unwrap()
        );
        // The insert is still a no-op, but its source changed since preview.
        fs::write(cwd.join("a"), "other\n").unwrap();
        exec_read(&json!({"path":"a"}), cwd, &views, None, &mut vec![]).unwrap();
        assert!(
            exec_edit(&args, cwd, &views, &undo)
                .unwrap_err()
                .to_string()
                .contains("changed since preview")
        );
        assert!(!cwd.join("new").exists());
        args["_preview_base"] = Value::Null;
        let out = exec_edit(&args, cwd, &views, &undo).unwrap();
        assert_eq!(out.matches("no-op skipped").count(), 2);
        assert_eq!(undo.lock().unwrap().len(), 2);
        assert_eq!(fs::read_to_string(cwd.join("a")).unwrap(), "other\n");
        assert_eq!(fs::read_to_string(cwd.join("b")).unwrap(), "one\ntwo\n");
        assert_eq!(fs::read_to_string(cwd.join("c")).unwrap(), "one\nthree\n");
        assert_eq!(fs::read_to_string(cwd.join("new")).unwrap(), "created");
    }

    #[test]
    fn batch_edit_prevalidates_updates_and_creates_files() {
        let dir = tempfile::tempdir().unwrap();
        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let undo = Arc::new(Mutex::new(FileUndoStack::default()));
        fs::write(dir.path().join("a.py"), "x = 1\ny = 2\n").unwrap();
        fs::write(dir.path().join("b.py"), "z = 3\n").unwrap();

        // Validation failure in second file must leave first file untouched.
        let err = exec_edit(
            &json!({
                "files": [
                    {"path": "a.py", "edits": [{"oldText": "x = 1", "newText": "x = 10"}]},
                    {"path": "b.py", "edits": [{"oldText": "NO_MATCH", "newText": "z = 30"}]}
                ]
            }),
            dir.path(),
            &views,
            &undo,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("b.py"), "{err}");
        assert_eq!(
            fs::read_to_string(dir.path().join("a.py")).unwrap(),
            "x = 1\ny = 2\n"
        );

        // Multi-file edit + new file creation in one call.
        let out = exec_edit(
            &json!({
                "files": [
                    {"path": "a.py", "edits": [{"oldText": "x = 1", "newText": "x = 10"}]},
                    {"path": "b.py", "edits": [{"oldText": "z = 3", "newText": "z = 30"}]},
                    {"path": "sub/c.py", "content": "w = 40\n"}
                ]
            }),
            dir.path(),
            &views,
            &undo,
        )
        .unwrap();
        assert!(out.contains("=== a.py ==="), "{out}");
        assert!(out.contains("=== b.py ==="), "{out}");
        assert!(out.contains("=== sub/c.py ==="), "{out}");
        assert_eq!(
            fs::read_to_string(dir.path().join("a.py")).unwrap(),
            "x = 10\ny = 2\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("b.py")).unwrap(),
            "z = 30\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("sub/c.py")).unwrap(),
            "w = 40\n"
        );
    }

    #[test]
    fn freshly_created_small_file_allows_immediate_content_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let undo = Arc::new(Mutex::new(FileUndoStack::default()));

        // Create via edit(path, content), then immediately rewrite twice without reading.
        exec_edit(
            &json!({"path": "small.py", "content": "v = 1\n"}),
            dir.path(),
            &views,
            &undo,
        )
        .unwrap();
        exec_edit(
            &json!({"path": "small.py", "content": "v = 2\n"}),
            dir.path(),
            &views,
            &undo,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("small.py")).unwrap(),
            "v = 2\n"
        );

        // External edit invalidates the view and blocks content rewrite.
        fs::write(dir.path().join("small.py"), "v = 999\n").unwrap();
        let err = exec_edit(
            &json!({"path": "small.py", "content": "v = 3\n"}),
            dir.path(),
            &views,
            &undo,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("File changed since read"), "{err}");

        // Preloading a small existing file (as ContextBroker does for child workers)
        // allows immediate whole-file edit(content) while preserving hash staleness checks.
        let preloaded = dir.path().join("preloaded.py");
        fs::write(&preloaded, "old = 1\n").unwrap();
        views
            .lock()
            .unwrap()
            .record_preloaded(&preloaded, b"old = 1\n", "test");
        exec_edit(
            &json!({"path": "preloaded.py", "content": "new = 2\n"}),
            dir.path(),
            &views,
            &undo,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&preloaded).unwrap(), "new = 2\n");

        fs::write(&preloaded, "external = 9\n").unwrap();
        let err2 = exec_edit(
            &json!({"path": "preloaded.py", "content": "new = 3\n"}),
            dir.path(),
            &views,
            &undo,
        )
        .unwrap_err()
        .to_string();
        assert!(err2.contains("File changed since read"), "{err2}");
    }

    #[tokio::test]
    async fn ghost_write_tool_is_rejected_as_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let session = SessionStore::open_at(dir.path().join("session.jsonl")).unwrap();
        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let undo = Arc::new(Mutex::new(FileUndoStack::default()));
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let env = SharedToolEnv {
            cwd: dir.path(),
            views: &views,
            undo: &undo,
            session: &session,
            events: None,
            subagent_ctx: None,
            context_broker: None,
            mcp_servers: &ClientServers::default(),
        };
        let out = execute_concurrent_tool(
            "call_ghost",
            "write",
            &json!({"path": "ghost.txt", "content": "nope"}),
            &env,
            cancel_rx,
        )
        .await;
        assert!(out.is_error);
        assert!(
            out.content.contains("Unknown tool: write"),
            "{}",
            out.content
        );
        assert!(!dir.path().join("ghost.txt").exists());
    }

    #[test]
    fn default_read_absorbs_small_eof_tail_without_overriding_explicit_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tail.py");
        let content: String = (1..=265).map(|i| format!("line_{i} = {i}\n")).collect();
        fs::write(&path, &content).unwrap();
        let views = Arc::new(Mutex::new(FileViewTracker::default()));
        let mut images = Vec::new();

        let full = exec_read(
            &json!({"path": "tail.py"}),
            dir.path(),
            &views,
            None,
            &mut images,
        )
        .unwrap();
        assert!(full.contains("showing 1..265"), "{full}");
        assert!(!full.contains("more lines; call read"), "{full}");

        let capped = exec_read(
            &json!({"path": "tail.py", "limit": 250}),
            dir.path(),
            &views,
            None,
            &mut images,
        )
        .unwrap();
        assert!(capped.contains("showing 1..250"), "{capped}");
        assert!(capped.contains("15 more lines; call read"), "{capped}");
    }
}
