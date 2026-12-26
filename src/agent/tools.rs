use crate::agent::context_broker::ContextBroker;
use crate::agent::edit::{EditOp, FileViewTracker, lock_file, lock_read, prepare_edits};
use crate::agent::fs_tools::{exec_glob, exec_grep, extract_outline};
use crate::agent::image::{detect_supported_image_mime, process_image};
use crate::agent::runner::AgentEvent;
use crate::agent::session::{SessionPayload, SessionStore};
use crate::agent::shell;
use crate::agent::subagent::ParentSubagentCtx;
use crate::agent::undo::{FileUndoStack, UndoOutcome};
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

const MAX_READ_LINES: usize = 500;
const MAX_READ_CHARS: usize = 60_000;
const MAX_LINE_CHARS: usize = 2_000;
const MAX_READ_BYTES: u64 = 64 * 1024 * 1024;

#[path = "tool_specs.rs"]
mod specs;
pub use specs::builtin_tool_specs;

pub struct ToolOutput {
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
        if let Some(home) = crate::agent::home_dir() {
            return home;
        }
    } else if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        if let Some(home) = crate::agent::home_dir() {
            return home.join(rest);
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
fn parse_posix_drive_path(raw: &str) -> Option<(char, &str)> {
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
fn try_posix_to_windows_path(raw: &str) -> Option<PathBuf> {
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
}

/// Exclusive mutable context for session-mutating barrier tools.
pub struct ExclusiveToolContext<'a> {
    pub call_id: &'a str,
    pub cwd: &'a Path,
    pub views: &'a Arc<Mutex<FileViewTracker>>,
    pub undo: &'a Arc<Mutex<FileUndoStack>>,
    pub gate: &'a mut GapGate,
    pub session: &'a mut SessionStore,
    pub cancel_rx: &'a mut watch::Receiver<bool>,
    pub events: Option<&'a mpsc::UnboundedSender<AgentEvent>>,
}

/// Execute a side-effect-free read-only tool speculatively during SSE streaming
/// (owned handles so it can run on a background Tokio task while the LLM streams).
pub async fn execute_early_readonly_tool(name: String, args: Value, cwd: PathBuf) -> ToolOutput {
    let res: anyhow::Result<String> = match name.as_str() {
        "glob" => match tokio::task::spawn_blocking(move || exec_glob(&args, &cwd)).await {
            Ok(r) => r,
            Err(e) => Err(anyhow::anyhow!("glob task panicked: {e}")),
        },
        "grep" => match tokio::task::spawn_blocking(move || exec_grep(&args, &cwd)).await {
            Ok(r) => r,
            Err(e) => Err(anyhow::anyhow!("grep task panicked: {e}")),
        },
        _ => Err(anyhow::anyhow!(
            "Tool '{name}' is not eligible for early readonly dispatch"
        )),
    };
    match res {
        Ok(content) => ToolOutput {
            content,
            images: Vec::new(),
            is_error: false,
        },
        Err(e) => ToolOutput {
            content: format!("Error: {e:#}"),
            images: Vec::new(),
            is_error: true,
        },
    }
}

/// Execute a tool that does not mutate `SessionStore` or `GapGate` directly.
/// Safe to run concurrently across a wave with `futures::future::join_all`.
pub async fn execute_concurrent_tool(
    call_id: &str,
    name: &str,
    args: &Value,
    env: &SharedToolEnv<'_>,
    mut cancel_rx: watch::Receiver<bool>,
) -> ToolOutput {
    if *cancel_rx.borrow() {
        return ToolOutput {
            content: "Error: Command aborted".into(),
            images: Vec::new(),
            is_error: true,
        };
    }
    let mut images: Vec<ImageAttachment> = Vec::new();
    let res: anyhow::Result<String> = match name {
        "read" => {
            let args = args.clone();
            let cwd = env.cwd.to_path_buf();
            let views = Arc::clone(env.views);
            let broker = env.context_broker.cloned();
            match tokio::task::spawn_blocking(move || {
                let mut imgs = Vec::new();
                let res = exec_read(&args, &cwd, &views, broker.as_ref(), &mut imgs);
                (res, imgs)
            })
            .await
            {
                Ok((r, imgs)) => {
                    images = imgs;
                    r
                }
                Err(e) => Err(anyhow::anyhow!("read task panicked: {e}")),
            }
        }
        "glob" => {
            let args = args.clone();
            let cwd = env.cwd.to_path_buf();
            match tokio::task::spawn_blocking(move || exec_glob(&args, &cwd)).await {
                Ok(r) => r,
                Err(e) => Err(anyhow::anyhow!("glob task panicked: {e}")),
            }
        }
        "grep" => {
            let args = args.clone();
            let cwd = env.cwd.to_path_buf();
            match tokio::task::spawn_blocking(move || exec_grep(&args, &cwd)).await {
                Ok(r) => r,
                Err(e) => Err(anyhow::anyhow!("grep task panicked: {e}")),
            }
        }
        "write" => {
            let args = args.clone();
            let cwd = env.cwd.to_path_buf();
            let views = Arc::clone(env.views);
            let undo = Arc::clone(env.undo);
            match tokio::task::spawn_blocking(move || exec_write(&args, &cwd, &views, &undo)).await
            {
                Ok(r) => r,
                Err(e) => Err(anyhow::anyhow!("write task panicked: {e}")),
            }
        }
        "edit" => {
            let args = args.clone();
            let cwd = env.cwd.to_path_buf();
            let views = Arc::clone(env.views);
            let undo = Arc::clone(env.undo);
            match tokio::task::spawn_blocking(move || exec_edit(&args, &cwd, &views, &undo)).await {
                Ok(r) => r,
                Err(e) => Err(anyhow::anyhow!("edit task panicked: {e}")),
            }
        }
        "bash" => exec_bash(call_id, args, env, &mut cancel_rx).await,
        "bg_task" => {
            if args["action"] == "start" {
                match super::jobs::start(args, env.cwd, env.session) {
                    Ok(path) => super::jobs::await_start(&path).await,
                    Err(e) => Err(e),
                }
            } else {
                super::jobs::inspect(&super::jobs::root(env.session), args, &mut cancel_rx).await
            }
        }
        "subagent" => match env.subagent_ctx.as_ref() {
            Some(parent) => {
                super::subagent::execute(call_id, args, env.cwd, parent, cancel_rx, env.events)
                    .await
            }
            None => Err(anyhow::anyhow!(
                "subagent tool is unavailable without an active provider context"
            )),
        },
        "history_ref" => exec_history_ref(args, env.session),
        "undo" => {
            // Only read-only list runs in concurrent path; mutating undo runs exclusively.
            let stack = env.undo.lock().unwrap_or_else(|e| e.into_inner());
            Ok(stack.format_list(env.cwd))
        }
        _ => Err(anyhow::anyhow!("Unknown tool: {name}")),
    };

    match res {
        Ok(content) => ToolOutput {
            content,
            images,
            is_error: false,
        },
        Err(e) => ToolOutput {
            content: format!("Error: {e:#}"),
            images: Vec::new(),
            is_error: true,
        },
    }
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
                content: "Error: Command aborted".into(),
                images: Vec::new(),
                is_error: true,
            },
            Vec::new(),
        );
    }
    let mut undone_paths = Vec::new();
    let res = match name {
        "gap_review" => {
            for escalation in crate::gap::gate::parse_escalations(args) {
                let _ = ctx.session.append(SessionPayload::Escalation {
                    escalation: escalation.clone(),
                });
                ctx.gate.record_escalation(escalation);
            }
            let mut review = ctx.gate.invoke_gap_review(ctx.cwd);
            if ctx.gate.enable_evidence {
                review.push_str(&recent_observations(ctx.session));
            }
            if let Ok(mut jobs) = super::jobs::list(&super::jobs::root(ctx.session)) {
                jobs.retain(|j| super::jobs::active(j) || j["needs_attention"] == true);
                if !jobs.is_empty() {
                    review.push_str(&format!(
                        "\nBackground tasks ({} active or with recorded issues; past failures may already be addressed):\n{}",
                        jobs.len(),
                        super::jobs::summary(&jobs[jobs.len().saturating_sub(10)..])
                    ));
                }
            }
            Ok(review)
        }
        "schedule" => super::schedule::execute(args, ctx.session),
        "update_plan" => super::plan::execute(ctx.call_id, args, ctx.session),
        "undo" => {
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
            };
            let out =
                execute_concurrent_tool(ctx.call_id, name, args, &env, ctx.cancel_rx.clone()).await;
            return (out, Vec::new());
        }
    };

    let output = match res {
        Ok(content) => ToolOutput {
            content,
            images: Vec::new(),
            is_error: false,
        },
        Err(e) => ToolOutput {
            content: format!("Error: {e:#}"),
            images: Vec::new(),
            is_error: true,
        },
    };
    (output, undone_paths)
}

/// Apply post-execution evidence tracking, boundary event logging, and review notes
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
    gate.on_tool_result(name, evidence_args, output.is_error, &output.content, cwd);
    if let Some(mut event) =
        crate::gap::evidence::detect_boundary_event(name, evidence_args, output.is_error, cwd)
    {
        event.time_ms = crate::gap::gate::now_ms();
        persist_boundary(event.clone());
        gate.record_boundary_event(event);
    }
    if gate.reviewing
        && gate.enable_evidence
        && name != "gap_review"
        && let Some(update) = gate.tracker.review_update(cwd)
    {
        output.content.push_str("\n\n");
        output.content.push_str(&update);
    }
    if let Some(note) = gate.budget_note() {
        output.content.push_str(&format!("\n\n{note}"));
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

    if let Some(mime) = detect_supported_image_mime(&bytes) {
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
        views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(&path, &bytes);
        return Ok(format!("File: {} (0 lines, empty)\n", raw_path));
    }
    let start_idx = (offset - 1).min(total);
    if start_idx >= total {
        return Ok(format!(
            "File: {} ({total} lines; offset {offset} exceeds file length)\n",
            raw_path
        ));
    }
    let mut end_idx = start_idx.saturating_add(limit).min(total);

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
    views
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record_ranges(
            &path,
            &bytes,
            total,
            &clean_ranges,
            start_idx == 0 && end_idx == total && !any_line_truncated,
        );
    let mut out = format!(
        "File: {} ({total} lines, showing {}..{}{format_suffix})\n{body}",
        raw_path,
        start_idx + 1,
        end_idx
    );
    if end_idx < total {
        out.push_str(&format!(
            "… ({} more lines; call read with offset={})\n",
            total - end_idx,
            end_idx + 1
        ));
    }
    Ok(out)
}

fn exec_write(
    args: &Value,
    cwd: &Path,
    views: &Arc<Mutex<FileViewTracker>>,
    undo: &Arc<Mutex<FileUndoStack>>,
) -> anyhow::Result<String> {
    let raw_path = args
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("write requires a non-empty 'path'"))?;
    validate_file_target_path(raw_path, "write")?;
    let content = args
        .get("content")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("write requires 'content'"))?;
    let path = resolve_path(cwd, raw_path);
    // Lock order: runtime undo stack, process-wide file lock(s), runtime views.
    let mut undo = undo.lock().unwrap_or_else(|e| e.into_inner());
    let file = lock_file(&path)?;
    let unseen: Option<(String, u64)> = match fs::metadata(&path) {
        Ok(m) if m.is_file() && m.len() <= MAX_READ_BYTES => fs::read(&path)
            .ok()
            .filter(|old| old != content.as_bytes())
            .and_then(|old| {
                let guard = views.lock().unwrap_or_else(|e| e.into_inner());
                let why = guard.mismatch(&path, &old)?;
                Some((why.to_string(), old.len() as u64))
            }),
        Ok(m) if m.is_file() => Some((
            "was too large (>64 MiB) to verify against read views".to_string(),
            m.len(),
        )),
        _ => None,
    };
    let warn = undo.write_and_record_locked(&path, content.as_bytes(), None, "write", &file)?;
    views
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record(&path, content.as_bytes());
    let lines = content.lines().count();
    let mut msg = format!(
        "Wrote {} ({} bytes, {} lines).",
        raw_path,
        content.len(),
        lines
    );
    if let Some((why, size)) = unseen {
        let advice = if warn.is_some() {
            "cannot undo this write"
        } else {
            "use undo if unintentional"
        };
        msg.push_str(&format!(
            "\n[note: the {size} bytes replaced here {why}; {advice}]"
        ));
    }
    if let Some(w) = warn {
        msg.push_str(&format!("\n[note: {w}]"));
    }
    Ok(msg)
}

fn exec_edit(
    args: &Value,
    cwd: &Path,
    views: &Arc<Mutex<FileViewTracker>>,
    undo: &Arc<Mutex<FileUndoStack>>,
) -> anyhow::Result<String> {
    let raw_path = args
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("edit requires a non-empty 'path'"))?;
    validate_file_target_path(raw_path, "edit")?;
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
    let edits_val = args
        .get("edits")
        .ok_or_else(|| anyhow::anyhow!("edit requires 'edits' array"))?;
    let edits: Vec<EditOp> = serde_json::from_value(edits_val.clone())?;
    let path = resolve_path(cwd, raw_path);
    let mut undo = (!dry_run).then(|| undo.lock().unwrap_or_else(|e| e.into_inner()));
    let file = (!dry_run).then(|| lock_file(&path)).transpose()?;
    let view = views
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .snapshot(&path);
    let mut prepared = prepare_edits(&path, &edits, dry_run, view)?;
    if let (Some(undo), Some(file)) = (&mut undo, file) {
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
    Ok(prepared.diff)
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

    let mut undo = undo.lock().unwrap_or_else(|e| e.into_inner());
    let outcome = undo.undo(target.as_deref(), steps, force);
    if let Some(completed) = UndoOutcome::completed(&outcome) {
        views.lock().unwrap_or_else(|e| e.into_inner()).clear();
        undone_paths.extend(completed.touched_paths().map(Path::to_path_buf));
    }
    Ok(outcome?.format_summary())
}

async fn exec_bash(
    call_id: &str,
    args: &Value,
    env: &SharedToolEnv<'_>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> anyhow::Result<String> {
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
    let timeout = args
        .get("timeout")
        .and_then(|v| v.as_u64())
        .filter(|&n| n > 0)
        .unwrap_or(shell::DEFAULT_TIMEOUT_SECS)
        .clamp(1, shell::MAX_TIMEOUT_SECS);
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
    let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    session.deref_history_ref(entry_id, tool_call_id, offset)
}

/// Reference actual stored outputs, not model-authored summaries.
fn recent_observations(session: &SessionStore) -> String {
    let mut counts = std::collections::HashMap::new();
    let mut refs = Vec::new();
    let mut n = 0;
    for entry in session.entries.iter().rev() {
        match &entry.payload {
            SessionPayload::Run { status, .. }
                if !matches!(
                    status,
                    crate::agent::session::RunStatus::Running
                        | crate::agent::session::RunStatus::Interrupted
                ) =>
            {
                break;
            }
            SessionPayload::Message {
                message:
                    crate::provider::types::ChatMessage::Tool {
                        tool_name,
                        is_error,
                        ..
                    },
            } if refs.len() < 6
                && matches!(
                    tool_name.as_str(),
                    "bg_task" | "bash" | "edit" | "write" | "undo"
                ) =>
            {
                refs.push(format!("{} {tool_name} is_error={is_error}", entry.id));
            }
            SessionPayload::Message {
                message: crate::provider::types::ChatMessage::Assistant { tool_calls, .. },
            } => {
                for call in tool_calls.iter().rev().take(30 - n) {
                    *counts
                        .entry((&call.name, &call.arguments))
                        .or_insert(0usize) += 1;
                    n += 1;
                }
                if n == 30 {
                    break;
                }
            }
            _ => {}
        }
    }
    format!(
        "\nLast {n} requested calls: {} duplicate name+arguments. Tool outputs (history_ref entryId; not proof of current validity): {}",
        n - counts.len(),
        refs.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn tool_definitions_stay_clean_ascii_and_compact() {
        const TOTAL: usize = 16_000;
        const EACH: usize = 2_800;
        let sizes: Vec<(String, usize)> = builtin_tool_specs()
            .into_iter()
            .map(|t| {
                let raw = serde_json::to_string(&t).unwrap();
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
                "write" | "edit" | "undo" => {
                    if role == "undo" {
                        exec_write(
                            &json!({"path":"other.txt", "content":"also saved\n"}),
                            &cwd,
                            &views,
                            &undo,
                        )?;
                        exec_write(
                            &json!({"path":"shared.txt", "content":"saved\n"}),
                            &cwd,
                            &views,
                            &undo,
                        )?;
                    }
                    mark(&cwd, "waiter-ready")?;
                    until_mark(&cwd, "waiter-go")?;
                    mark(&cwd, "waiter-attempt")?;
                    match role.as_str() {
                        "write" => exec_write(
                            &json!({"path":"shared.txt", "content":"written\n"}),
                            &cwd,
                            &views,
                            &undo,
                        )?,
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
            ("write", "original\n", "written\n"),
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
    fn concurrent_edits_do_not_lose_successful_updates() {
        use std::sync::Barrier;
        use std::thread;

        const WORKERS: usize = 24;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let path = cwd.join("shared.txt");
        let original: String = (0..WORKERS).map(|i| format!("before-{i}\n")).collect();
        for _ in 0..6 {
            fs::write(&path, &original).unwrap();
            let start = Barrier::new(WORKERS);
            thread::scope(|scope| {
                let handles: Vec<_> = (0..WORKERS)
                    .map(|i| {
                        let start = &start;
                        scope.spawn(move || {
                            // Separate agents share a workspace, not their undo histories.
                            let views = Default::default();
                            let undo = Default::default();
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
        let views = Default::default();
        let stacks = thread::scope(|scope| {
            let handles: Vec<_> = (0..WORKERS)
                .map(|i| {
                    let start = &start;
                    let views = &views;
                    scope.spawn(move || {
                        let undo = Default::default();
                        start.wait();
                        exec_write(
                            &json!({"path": if i % 2 == 0 { alias } else { "nested/file" },
                                "content": i.to_string()}),
                            cwd,
                            views,
                            &undo,
                        )
                        .unwrap();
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
                let older = Default::default();
                let newer = Default::default();
                let views = Default::default();
                exec_write(
                    &json!({"path":"file", "content":"older"}),
                    cwd,
                    &views,
                    &older,
                )
                .unwrap();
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
                    exec_write(
                        &json!({"path":"file", "content":"newer"}),
                        cwd,
                        &views,
                        &newer,
                    )
                    .unwrap();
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
    fn overwrite_advice_matches_actual_undo_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample");
        for extra in [0, 1] {
            let original = vec![b'x'; 2 * 1024 * 1024 + extra];
            fs::write(&path, &original).unwrap();
            let undo = Arc::new(Mutex::new(FileUndoStack::default()));
            let msg = exec_write(
                &json!({"path":"sample","content":"new"}),
                dir.path(),
                &Default::default(),
                &undo,
            )
            .unwrap();
            assert_eq!(msg.contains("use undo"), extra == 0);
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
        exec_write(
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

        exec_write(
            &json!({"path": file.to_string_lossy(), "content": "bad\n"}),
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
        if let Some(home) = crate::agent::home_dir() {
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

        assert!(
            exec_read(&json!({"path": ""}), dir.path(), &views, None, &mut images)
                .unwrap_err()
                .to_string()
                .contains("non-empty")
        );
        assert!(
            exec_write(
                &json!({"path": "  ", "content": "x"}),
                dir.path(),
                &views,
                &undo
            )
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
            exec_write(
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
        let write_note = exec_write(
            &json!({"path": "long.txt", "content": "replaced\n"}),
            dir.path(),
            &views,
            &undo,
        )
        .unwrap();
        assert!(write_note.contains("partially read"), "{write_note}");
    }
}
