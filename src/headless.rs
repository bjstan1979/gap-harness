//! Turns without a terminal: signals in, text or NDJSON out, exit code as verdict.
use crate::agent::jobs;
use crate::agent::runner::{AgentEvent, AgentRuntime, Recovery};
use crate::agent::schedule;
use crate::agent::session::RunStatus;
use crate::agent::shell::cancelled;
use crate::provider::ProviderClient;
use crate::provider::types::Usage;
use anyhow::Result;
use serde_json::{Value, json};
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

/// The run stopped but its session can continue with `--recover`.
pub const EXIT_INTERRUPTED: i32 = 75;
pub const EXIT_TIMEOUT: i32 = 124;
pub const EXIT_CANCELLED: i32 = 130;

pub enum Start {
    Prompt(String),
    Recover,
    /// Nothing to do yet; only sensible with `stay`.
    Wait,
}

pub struct RunOptions {
    pub json_mode: bool,
    pub result_only: bool,
    pub stay: bool,
    pub timeout_secs: Option<u64>,
    pub plugins: crate::agent::plugins::PluginOptions,
}

/// Returns the process exit code. With `stay` the process remains after a turn
/// for as long as an alarm or a background job is going to wake the agent.
pub async fn run(
    runtime: AgentRuntime,
    client: &ProviderClient,
    start: Start,
    options: RunOptions,
) -> Result<i32> {
    run_with_root(
        crate::agent::plugins::root().ok(),
        runtime,
        client,
        start,
        options,
    )
    .await
}

async fn run_with_root(
    root: Option<std::path::PathBuf>,
    mut runtime: AgentRuntime,
    client: &ProviderClient,
    start: Start,
    options: RunOptions,
) -> Result<i32> {
    if let Some(text) = runtime.session.torn_notice() {
        note(&format!("[session] {text}"));
    }
    let (wake_tx, wake_rx) = mpsc::unbounded_channel::<String>();
    let sink = crate::agent::plugins::PluginUiSink::from_fn(move |ev| match ev {
        crate::agent::plugins::PluginUiEvent::Notify {
            plugin_id,
            level,
            message,
        } => {
            let tag = match level {
                crate::agent::plugins::UiNotifyLevel::Info => "info",
                crate::agent::plugins::UiNotifyLevel::Warning => "warn",
                crate::agent::plugins::UiNotifyLevel::Error => "error",
            };
            note(&format!("[plugin:{plugin_id}:{tag}] {message}"));
        }
        crate::agent::plugins::PluginUiEvent::Dialog(req) => {
            req.respond(crate::agent::plugins::PluginDialogResponse::Cancelled);
        }
        crate::agent::plugins::PluginUiEvent::SendMessage(msg) if msg.trigger_turn => {
            let _ = wake_tx.send(msg.content);
        }
        _ => {}
    });
    let plugins = Arc::new(crate::agent::plugins::PluginHost::with_root(
        root,
        crate::agent::plugins::PluginMode::Headless,
        options.plugins,
        sink,
    ));
    plugins.hydrate_session_entries(&runtime.session.entries);
    let ctx = runtime.plugin_session_context(client.kind().as_str());
    plugins.start_session("startup", &ctx).await;
    runtime.plugins = Arc::clone(&plugins);
    let code = run_inner(
        &mut runtime,
        client,
        start,
        options.json_mode,
        options.result_only,
        options.stay,
        options.timeout_secs,
        wake_rx,
    )
    .await;
    plugins
        .shutdown_session("quit", Duration::from_secs(5))
        .await;
    let flush = runtime
        .flush_plugin_entries()
        .map_err(|e| e.context("Failed to save plugin entries on shutdown"));
    match (code, flush) {
        (Err(run_err), Err(flush_err)) => Err(run_err.context(format!("{flush_err:#}"))),
        (Err(err), _) | (_, Err(err)) => Err(err),
        (Ok(code), Ok(())) => Ok(code),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_inner(
    runtime: &mut AgentRuntime,
    client: &ProviderClient,
    start: Start,
    json_mode: bool,
    result_only: bool,
    stay: bool,
    timeout_secs: Option<u64>,
    mut plugin_wake_rx: mpsc::UnboundedReceiver<String>,
) -> Result<i32> {
    if stay {
        schedule::process_will_wake();
        // Two processes must not both wait for the same alarms.
        runtime.session.begin_write()?;
    }
    let mut work = match start {
        Start::Prompt(prompt) => Some(Recovery::Continue(prompt)),
        // A restarted worker may have died while it was only waiting.
        Start::Recover
            if stay
                && !matches!(
                    runtime.last_run(),
                    Some(RunStatus::Running | RunStatus::Interrupted)
                ) =>
        {
            None
        }
        Start::Recover => Some(runtime.recovery_prompt(client.kind())?),
        Start::Wait => {
            if matches!(
                runtime.last_run(),
                Some(RunStatus::Running | RunStatus::Interrupted)
            ) {
                note(
                    "[session] the last turn did not finish and is left as it is; add --recover to continue it",
                );
            }
            None
        }
    };
    if json_mode && !result_only {
        line(&json!({
            "type": "session",
            "sessionId": runtime.session.session_id,
            "provider": client.kind().as_str(),
            "model": runtime.model,
            "cwd": runtime.cwd.display().to_string()
        }));
    }
    let timed_out = Arc::new(AtomicBool::new(false));
    runtime.headless_deadline = timeout_secs
        .filter(|&s| s > 0)
        .and_then(|s| std::time::Instant::now().checked_add(Duration::from_secs(s)));
    let mut cancel = watch_signals(
        Arc::clone(&runtime.shutdown),
        timeout_secs,
        Arc::clone(&timed_out),
    );
    loop {
        if let Some(work) = work.take() {
            let code = turn(
                runtime,
                client,
                work,
                json_mode,
                result_only,
                cancel.clone(),
                Arc::clone(&timed_out),
            )
            .await;
            // A wake-up is a separate turn. It must not hide a failure or run
            // before an interrupted turn has been recovered.
            if !stay || code != 0 || runtime.session.is_write_failed() {
                return Ok(code);
            }
        }
        match next_wake(runtime, &mut cancel, &mut plugin_wake_rx).await {
            Wait::Ring(prompt) => work = Some(Recovery::Continue(prompt)),
            Wait::NothingLeft => return Ok(0),
            Wait::Stopped => {
                return Ok(if timed_out.load(Ordering::Relaxed) {
                    EXIT_TIMEOUT
                } else if runtime.shutdown.load(Ordering::Relaxed) {
                    EXIT_INTERRUPTED
                } else {
                    EXIT_CANCELLED
                });
            }
        }
    }
}

enum Wait {
    Ring(String),
    NothingLeft,
    Stopped,
}

async fn next_wake(
    runtime: &mut AgentRuntime,
    cancel: &mut watch::Receiver<bool>,
    plugin_wake_rx: &mut mpsc::UnboundedReceiver<String>,
) -> Wait {
    let mut announced = None;
    loop {
        if *cancel.borrow() {
            return Wait::Stopped;
        }
        if let Ok(prompt) = plugin_wake_rx.try_recv() {
            note(&format!("\n[plugin] {prompt}"));
            return Wait::Ring(prompt);
        }
        if let Some(prompt) = runtime.take_alarm() {
            note(&format!("\n{prompt}"));
            return Wait::Ring(prompt);
        }
        // An unreadable job directory says nothing about work to wait for.
        let records = jobs::monitor(&jobs::root(&runtime.session)).unwrap_or_default();
        if let Some(prompt) = jobs::pending(&runtime.session, &records) {
            note(&format!("\n{prompt}"));
            return Wait::Ring(prompt);
        }
        let running = records
            .iter()
            .filter(|job| jobs::active(job) && job["callback"] == true)
            .count();
        let next = runtime.alarms().first().map(|a| a.due);
        if next.is_none() && running == 0 {
            return Wait::NothingLeft;
        }
        if announced != Some((next, running)) {
            announced = Some((next, running));
            let alarm = next.map_or("none".into(), schedule::show);
            note(&format!(
                "[waiting] next alarm: {alarm} · background jobs: {running}"
            ));
        }
        // The clock is read again each time: it may be set, or have slept.
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            Some(prompt) = plugin_wake_rx.recv() => {
                note(&format!("\n[plugin] {prompt}"));
                return Wait::Ring(prompt);
            }
            _ = cancelled(cancel) => return Wait::Stopped,
        }
    }
}

async fn turn(
    runtime: &mut AgentRuntime,
    client: &ProviderClient,
    work: Recovery,
    json_mode: bool,
    result_only: bool,
    cancel: watch::Receiver<bool>,
    timed_out: Arc<AtomicBool>,
) -> i32 {
    let session_id = runtime.session.session_id.clone();
    let (tx, rx) = mpsc::unbounded_channel();
    let printer = tokio::spawn(async move {
        if json_mode {
            print_json(rx, &session_id, result_only).await;
        } else {
            print_text(rx).await;
        }
    });
    let needs_manual_recovery = matches!(&work, Recovery::Uncertain(_));
    let result = match work {
        Recovery::Continue(prompt) => match runtime.plugins.on_input(&prompt, "headless").await {
            crate::agent::plugins::InputOutcome::Handled => {
                let _ = tx.send(AgentEvent::TurnDone {
                    status: RunStatus::Completed,
                });
                Ok(RunStatus::Completed)
            }
            crate::agent::plugins::InputOutcome::Continue(next_prompt) => {
                runtime.run_turn(client, next_prompt, tx, cancel).await
            }
        },
        Recovery::AlreadyAnswered(answer, status) => {
            let _ = tx.send(AgentEvent::TextDelta(answer));
            let _ = tx.send(AgentEvent::StepCommitted);
            let _ = tx.send(AgentEvent::TurnDone { status });
            Ok(status)
        }
        Recovery::Uncertain(message) => {
            let _ = tx.send(AgentEvent::Error {
                kind: crate::agent::runner::ErrorKind::Other,
                message,
            });
            let _ = tx.send(AgentEvent::TurnDone {
                status: RunStatus::Interrupted,
            });
            Ok(RunStatus::Interrupted)
        }
    };
    // The verdict belongs to the run. A reader that went away does not change it.
    let _ = printer.await;
    if timed_out.load(Ordering::Relaxed) {
        return EXIT_TIMEOUT;
    }
    // Unlike a transient interruption, missing worker state won't be fixed
    // by repeatedly invoking --recover (e.g. from --supervise).
    if needs_manual_recovery {
        return 1;
    }
    match result {
        Ok(RunStatus::Completed) => 0,
        Ok(RunStatus::Cancelled) => EXIT_CANCELLED,
        Ok(RunStatus::BudgetExhausted) => 3,
        Ok(RunStatus::Interrupted) => EXIT_INTERRUPTED,
        Err(ref e) if crate::provider::retryable(e) => EXIT_INTERRUPTED,
        _ => 1,
    }
}

/// Ctrl+C is the user's decision and final. SIGTERM comes from a service
/// manager or a shutdown, so the run is left recoverable. Optional wall-clock
/// timeout cancels cleanly so headless JSON mode still flushes its `done` event.
fn watch_signals(
    shutdown: Arc<AtomicBool>,
    timeout_secs: Option<u64>,
    timed_out: Arc<AtomicBool>,
) -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        let timer = async move {
            match timeout_secs.filter(|&s| s > 0) {
                Some(secs) => tokio::time::sleep(Duration::from_secs(secs)).await,
                None => std::future::pending::<()>().await,
            }
        };
        let code = stop_reason(tokio::signal::ctrl_c(), terminated(), timer).await;
        if code == EXIT_TIMEOUT {
            timed_out.store(true, Ordering::Relaxed);
        }
        if code != EXIT_CANCELLED {
            shutdown.store(true, Ordering::Relaxed);
        }
        let _ = tx.send(true);
        // Keep the channel open: its closing is not a cancellation.
        std::future::pending::<()>().await;
    });
    rx
}

async fn stop_reason(
    ctrl_c: impl Future<Output = std::io::Result<()>>,
    terminated: impl Future<Output = ()>,
    timeout: impl Future<Output = ()>,
) -> i32 {
    tokio::select! {
        // A registration error disables only this branch, not the whole select.
        Ok(()) = ctrl_c => EXIT_CANCELLED,
        _ = terminated => EXIT_INTERRUPTED,
        _ = timeout => EXIT_TIMEOUT,
    }
}

pub async fn terminated() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        if term.recv().await.is_some() {
            return;
        }
    }
    // No SIGTERM on Windows. If registration fails, keep other stop sources live.
    std::future::pending::<()>().await;
}

// Output may go to a closed pipe or a terminal that hung up. `println!` would
// panic there and take a healthy unattended run down with it.
pub(crate) fn line(value: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

pub fn note(text: &str) {
    let _ = writeln!(std::io::stderr(), "{text}");
}

async fn print_text(mut rx: mpsc::UnboundedReceiver<AgentEvent>) {
    let mut mid_line = false;
    while let Some(ev) = rx.recv().await {
        // Tool notes go to stderr, so remarks between calls would run together.
        if mid_line && matches!(ev, AgentEvent::ToolCallStart { .. }) {
            let _ = writeln!(std::io::stdout());
            mid_line = false;
        }
        match ev {
            AgentEvent::TextDelta(t) => {
                mid_line = !t.ends_with('\n');
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(t.as_bytes());
                let _ = out.flush();
            }
            AgentEvent::ToolCallStart {
                name, args_preview, ..
            } if !args_preview.is_empty() => {
                note(&format!("\n[tool] {name} {args_preview}"));
            }
            AgentEvent::ToolCallEnd { name, is_error, .. } => {
                note(&format!(
                    "[tool] {name} -> {}",
                    if is_error { "error" } else { "ok" }
                ));
            }
            AgentEvent::Retry(text) => note(&format!("\n[retry] {text}")),
            AgentEvent::Error { message: e, .. } => note(&format!("\n[error] {e}")),
            AgentEvent::TurnDone { .. } => {
                let _ = writeln!(std::io::stdout());
                break;
            }
            _ => {}
        }
    }
}

async fn print_json(
    mut rx: mpsc::UnboundedReceiver<AgentEvent>,
    session_id: &str,
    result_only: bool,
) {
    // The answer, not the remarks made on the way to it: what a recovered run
    // reports, and the same whether or not a request had to be retried.
    let mut draft = String::new();
    let mut answer = String::new();
    // A caller that reads only the last line still learns what the run used.
    let mut total = Usage::default();
    let mut requests = 0;
    let mut error: Option<String> = None;
    let mut telemetry: Option<Value> = None;
    while let Some(ev) = rx.recv().await {
        let value = match ev {
            AgentEvent::TextDelta(t) => {
                draft.push_str(&t);
                json!({ "type": "text_delta", "text": t })
            }
            AgentEvent::ThinkingDelta(t) => json!({ "type": "thinking_delta", "text": t }),
            AgentEvent::ToolCallStart { args_preview, .. } if args_preview.is_empty() => continue,
            AgentEvent::ToolCallStart {
                id,
                name,
                args_preview,
                ..
            } => {
                draft.clear();
                answer.clear();
                json!({ "type": "tool_start", "id": id, "name": name, "args": args_preview })
            }
            AgentEvent::ToolCallEnd {
                id,
                name,
                is_error,
                process,
                output_preview,
                ..
            } => json!({
                "type": "tool_end",
                "process": process,
                "id": id,
                "name": name,
                "isError": is_error,
                "output": output_preview
            }),
            AgentEvent::ExecutionTiming {
                phase,
                tool_id,
                elapsed_us,
            } => json!({
                "type": "execution_timing",
                "phase": phase,
                "toolId": tool_id,
                "elapsedUs": elapsed_us,
            }),
            AgentEvent::Usage {
                usage,
                est_context_tokens,
            } => {
                // An empty one only announces a new context size.
                if usage != Usage::default() {
                    total.add(&usage);
                    requests += 1;
                }
                json!({
                    "type": "usage",
                    "inputTokens": usage.input_tokens,
                    "outputTokens": usage.output_tokens,
                    "cachedTokens": usage.cached_tokens,
                    "cachedTokensReported": usage.cached_tokens_reported,
                    "cacheCreationInputTokens": usage.cache_creation_input_tokens,
                    "estContextTokens": est_context_tokens,
                    "prunedCount": 0
                })
            }
            AgentEvent::CompactionUsage(usage) => {
                total.add(&usage);
                requests += 1;
                json!({
                    "type": "compaction_usage",
                    "inputTokens": usage.input_tokens,
                    "outputTokens": usage.output_tokens,
                    "cachedTokens": usage.cached_tokens
                })
            }
            AgentEvent::ToolProgress { .. } => continue,
            AgentEvent::SubagentUpdate(act) => {
                if result_only {
                    continue;
                }
                json!({
                    "type": "subagent_update",
                    "id": act.id,
                    "name": act.name,
                    "mode": act.mode,
                    "model": act.model,
                    "status": act.status.as_str(),
                    "action": act.action,
                    "tool_calls": act.tool_calls,
                    "elapsed_ms": act.elapsed_ms,
                })
            }
            AgentEvent::StepCommitted => {
                answer = std::mem::take(&mut draft);
                continue;
            }
            AgentEvent::Alarms(alarms) => json!({
                "type": "alarms",
                "count": alarms.len(),
                "next": alarms.first().map(|a| a.due)
            }),
            AgentEvent::Plan(plan) => match plan {
                Some(p) => json!({
                    "type": "plan",
                    "completed": p.completed_count(),
                    "total": p.steps.len(),
                    "steps": p.steps,
                    "progress": p.progress
                }),
                None => json!({
                    "type": "plan",
                    "completed": 0,
                    "total": 0,
                    "steps": []
                }),
            },
            AgentEvent::GapStatus(s) => json!({ "type": "gap_status", "status": s }),
            AgentEvent::Steered(text) => json!({ "type": "steered", "text": text }),
            AgentEvent::Error { message: e, .. } => {
                error = Some(e.clone());
                if result_only {
                    continue;
                }
                json!({ "type": "error", "message": e })
            }
            AgentEvent::Retry(text) => {
                draft.clear();
                json!({ "type": "retry", "message": text })
            }
            AgentEvent::Telemetry(t) => {
                telemetry = Some(t);
                continue;
            }
            AgentEvent::TurnDone { status } => {
                print_done(
                    Some(session_id),
                    status,
                    &answer,
                    &total,
                    requests,
                    error,
                    telemetry,
                );
                break;
            }
        };
        if !result_only {
            line(&value);
        }
    }
}

pub fn startup_failure(session_id: Option<&str>, err: &anyhow::Error) {
    print_done(
        session_id,
        RunStatus::Failed,
        "",
        &Usage::default(),
        0,
        Some(format!("{err:#}")),
        None,
    );
}

pub(crate) fn build_done_usage(
    parent: &Usage,
    parent_requests: u64,
    telemetry: Option<&Value>,
) -> Value {
    let sub_requests = telemetry
        .and_then(|t| t["subagent_successful_requests"].as_u64())
        .unwrap_or(0);
    let sub_input = telemetry
        .and_then(|t| t["subagent_input_tokens"].as_u64())
        .unwrap_or(0);
    let sub_output = telemetry
        .and_then(|t| t["subagent_output_tokens"].as_u64())
        .unwrap_or(0);
    let sub_cached = telemetry
        .and_then(|t| t["subagent_cached_tokens"].as_u64())
        .unwrap_or(0);
    let mut usage = json!({
        "requests": parent_requests.saturating_add(sub_requests),
        "inputTokens": parent.input_tokens.saturating_add(sub_input),
        "outputTokens": parent.output_tokens.saturating_add(sub_output),
        "cachedTokens": parent.cached_tokens.saturating_add(sub_cached),
    });
    if telemetry.is_some_and(|t| t["subagent_requests"].as_u64().unwrap_or(0) > 0) {
        usage["parent"] = json!({
            "requests": parent_requests,
            "inputTokens": parent.input_tokens,
            "outputTokens": parent.output_tokens,
            "cachedTokens": parent.cached_tokens,
        });
        usage["subagents"] = json!({
            "requests": sub_requests,
            "inputTokens": sub_input,
            "outputTokens": sub_output,
            "cachedTokens": sub_cached,
        });
    }
    usage
}

fn print_done(
    session_id: Option<&str>,
    status: RunStatus,
    answer: &str,
    total: &Usage,
    requests: u64,
    error: Option<String>,
    telemetry: Option<Value>,
) {
    let answered = matches!(status, RunStatus::Completed | RunStatus::BudgetExhausted);
    let usage = build_done_usage(total, requests, telemetry.as_ref());
    let mut done = json!({
        "type": "done",
        "aborted": status != RunStatus::Completed,
        "status": status,
        "sessionId": session_id,
        "text": if answered { answer } else { "" },
        "usage": usage,
    });
    if let Some(t) = telemetry {
        done["telemetry"] = t;
    }
    if let Some(err) = error {
        done["error"] = Value::String(err);
    }
    line(&done);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{pending, ready};

    #[tokio::test]
    async fn shutdown_entries_are_saved_and_write_errors_reported() {
        if !std::path::Path::new("/usr/bin/python3").is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let plugin = crate::acp::tests::shutdown_plugin_fixture(dir.path());
        let auth = crate::provider::auth_store::AuthStore::new(dir.path().join("auth.json"));
        let client =
            ProviderClient::new(crate::provider::types::ProviderKind::Codex, auth).unwrap();
        let models = crate::model_default::ModelSettings::load(client.kind(), "test", None, None);
        let options = || RunOptions {
            json_mode: false,
            result_only: false,
            stay: false,
            timeout_secs: None,
            plugins: crate::agent::plugins::PluginOptions {
                extra_paths: vec![plugin.clone()],
                disabled: false,
            },
        };
        let rt = AgentRuntime::new(dir.path().to_path_buf(), models.clone(), None).unwrap();
        let path = rt.session.path.clone();
        assert_eq!(
            run_with_root(None, rt, &client, Start::Wait, options())
                .await
                .unwrap(),
            0
        );
        let saved = crate::agent::session::SessionStore::open_at(path).unwrap();
        assert!(saved.entries.iter().any(|e| matches!(&e.payload,
            crate::agent::session::SessionPayload::PluginEntry { plugin_id, kind, .. }
            if plugin_id == "shutdown-test" && kind == "memo"
        )));
        let mut rt = AgentRuntime::new(dir.path().to_path_buf(), models, None).unwrap();
        rt.session.path = dir.path().to_path_buf();
        let err = run_with_root(None, rt, &client, Start::Wait, options())
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("Failed to save plugin entries"));
    }

    #[test]
    fn done_usage_aggregates_subagents_and_splits_breakdown() {
        let parent = Usage {
            input_tokens: 1000,
            output_tokens: 200,
            cached_tokens: 800,
            cache_creation_input_tokens: 0,
            cached_tokens_reported: true,
        };
        // Without subagents: exact 4-key object (backward compatible).
        let single = build_done_usage(&parent, 3, Some(&json!({"subagent_requests": 0})));
        assert_eq!(
            single,
            json!({
                "requests": 3,
                "inputTokens": 1000,
                "outputTokens": 200,
                "cachedTokens": 800,
            })
        );
        // With subagents: top-level is total (parent + subagents) with parent/subagents split.
        let telemetry = json!({
            "subagent_requests": 6,
            "subagent_successful_requests": 5,
            "subagent_input_tokens": 2500,
            "subagent_output_tokens": 600,
            "subagent_cached_tokens": 2000,
        });
        let combined = build_done_usage(&parent, 3, Some(&telemetry));
        assert_eq!(combined["requests"], 8);
        assert_eq!(combined["inputTokens"], 3500);
        assert_eq!(combined["outputTokens"], 800);
        assert_eq!(combined["cachedTokens"], 2800);
        assert_eq!(combined["parent"]["inputTokens"], 1000);
        assert_eq!(combined["subagents"]["inputTokens"], 2500);
        assert_eq!(combined["subagents"]["requests"], 5);
    }

    #[tokio::test]
    async fn failed_ctrl_c_registration_leaves_other_stop_branches_live() {
        let failed = || ready(Err(std::io::Error::other("registration failed")));
        for (term, timer, expected) in
            [(false, true, EXIT_TIMEOUT), (true, false, EXIT_INTERRUPTED)]
        {
            let event = |enabled| async move {
                // Force Ctrl+C to be polled (and rejected) before the other signal.
                if enabled {
                    tokio::task::yield_now().await;
                } else {
                    pending::<()>().await;
                }
            };
            let code = tokio::time::timeout(
                Duration::from_secs(1),
                stop_reason(failed(), event(term), event(timer)),
            )
            .await
            .unwrap();
            assert_eq!(code, expected);
        }
        assert_eq!(
            stop_reason(ready(Ok(())), pending(), pending()).await,
            EXIT_CANCELLED
        );
    }
}
