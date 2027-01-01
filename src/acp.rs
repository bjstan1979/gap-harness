use crate::agent::image::{detect_supported_image_mime, process_image};
use crate::agent::mcp_hub::ClientServers;
use crate::agent::runner::{AgentEvent, AgentRuntime, UserMessage, classify_user_message};
use crate::agent::session::{RunStatus, SessionStore};
use crate::agent::shell::cancelled;
use crate::agent::tool::Tool;
use crate::gap::prompt::GapState;
use crate::model_default::{
    ModelDefault, ModelSettings, ModelThinkingLevels, apply_effort_command,
    supported_thinking_levels,
};
use crate::provider::auth_store::AuthStore;
use crate::provider::types::{ChatMessage, ImageAttachment, ModelInfo, ProviderKind};
use crate::provider::{ProviderClient, is_available};
use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, watch};

/// Config option IDs, as clients send them back.
const MODEL_OPTION: &str = "model";
const EFFORT_OPTION: &str = "thought_level";
/// The effort nobody has set: the server decides.
const DEFAULT_EFFORT: &str = "default";

struct AcpSession {
    runtime: Arc<Mutex<AgentRuntime>>,
    cancel_tx: Option<watch::Sender<bool>>,
    settings: Arc<std::sync::Mutex<Settings>>,
}

async fn load_runtime(
    sessions: &Mutex<HashMap<String, AcpSession>>,
    cwd: PathBuf,
    sid: &str,
    models: ModelSettings,
    initial_goal: Option<GapState>,
) -> Result<Arc<Mutex<AgentRuntime>>> {
    let path = SessionStore::find_by_id_or_prefix(&cwd, sid)?;
    let existing = {
        let open = sessions.lock().await;
        // Look up by resolved ID, so a prefix cannot replace a running session.
        let id = path
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or(sid);
        let entry = open.get(id);
        ensure!(
            entry.is_none_or(|s| s.cancel_tx.is_none()),
            "A prompt is running in this session. Cancel it before loading."
        );
        entry.map(|s| {
            (
                Arc::clone(&s.runtime),
                s.settings.lock().unwrap().provider.kind(),
            )
        })
    };
    let Some(path) = path else {
        // An ACP session just created in this process may not have a log yet.
        if let Some((runtime, kind)) = existing
            && runtime.lock().await.session.entries.is_empty()
        {
            stop_acp_session(&runtime, "switch", Some(kind.as_str())).await?;
            return Ok(runtime);
        }
        anyhow::bail!("Unknown sessionId: {sid}");
    };
    // Validate the replacement before touching the open session or its writer.
    let mut rt = AgentRuntime::open_session_at(cwd, models, path, None)?;
    if let Some((runtime, kind)) = existing {
        if runtime.lock().await.session.path == rt.session.path {
            stop_acp_session(&runtime, "switch", Some(kind.as_str())).await?;
            // Keep the live store: it includes entries emitted during shutdown.
            return Ok(runtime);
        }
    }
    if initial_goal.is_some() {
        rt.set_goal(initial_goal)?;
    }
    Ok(Arc::new(Mutex::new(rt)))
}

/// What the client has chosen. A running turn owns the runtime, so this is
/// kept apart from it and takes effect with the next prompt.
struct Settings {
    provider: Arc<ProviderClient>,
    current: ModelSettings,
    /// Known so far; servers are still being asked.
    models: Vec<ModelInfo>,
}

impl Settings {
    fn new(provider: Arc<ProviderClient>, model: String, saved: Option<&ModelDefault>) -> Self {
        Self {
            current: ModelSettings::load(provider.kind(), &model, saved, None),
            provider,
            models: Vec::new(),
        }
    }

    fn options(&self) -> Value {
        let kind = self.provider.kind();
        let current = format!("{}/{}", kind.as_str(), self.current.model);
        let mut models: Vec<Value> = self
            .models
            .iter()
            .map(|m| {
                let value = format!("{}/{}", m.provider.as_str(), m.id);
                json!({ "value": value, "name": m.name, "description": format!("{value} · {}k context", m.context_window / 1000) })
            })
            .collect();
        if !models.iter().any(|m| m["value"] == current.as_str()) {
            models.insert(0, json!({ "value": current, "name": self.current.model }));
        }
        let mut options = vec![json!({
            "id": MODEL_OPTION,
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": current,
            "options": models
        })];
        let levels = supported_thinking_levels(kind, &self.current.model);
        if levels.len() > 1 {
            let choices: Vec<Value> = std::iter::once(DEFAULT_EFFORT)
                .chain(
                    levels
                        .iter()
                        .map(String::as_str)
                        .filter(|s| *s != DEFAULT_EFFORT),
                )
                .map(|level| json!({ "value": level, "name": level }))
                .collect();
            options.push(json!({
                "id": EFFORT_OPTION,
                "name": "Thinking effort",
                "category": "thought_level",
                "type": "select",
                "currentValue": self.current.effort.as_deref().unwrap_or(DEFAULT_EFFORT),
                "options": choices
            }));
        }
        json!(options)
    }

    fn set(
        &mut self,
        option: &str,
        value: &str,
        auth_store: &AuthStore,
        saved: Option<&ModelDefault>,
    ) -> Result<()> {
        let options = self.options();
        let offered = options
            .as_array()
            .into_iter()
            .flatten()
            .find(|o| o["id"] == option)
            .with_context(|| format!("Unknown config option '{option}'"))?;
        ensure!(
            offered["options"]
                .as_array()
                .is_some_and(|all| all.iter().any(|o| o["value"] == value)),
            "'{value}' is not offered for '{option}'"
        );
        let kind = self.provider.kind();
        if option == EFFORT_OPTION {
            let outcome = apply_effort_command(
                kind,
                &self.current.model,
                self.current.effort.as_deref(),
                value,
                false,
            );
            self.current.effort = outcome
                .current_effort
                .with_context(|| outcome.message.clone())?;
            return Ok(());
        }
        let (next, model) = ProviderKind::split_qualified(value).context("Malformed model name")?;
        let known = self
            .models
            .iter()
            .find(|m| m.provider == next && m.id == model)
            .map(|m| m.context_window);
        if next != kind {
            self.provider = Arc::new(ProviderClient::new(next, auth_store.clone())?);
        }
        let mut chosen = ModelSettings::load(next, model, saved, None);
        if let Some(window) = known.filter(|&w| w > 0) {
            chosen.context_window = window;
        }
        if next == kind {
            // Choices for this session outlive a change of the main model.
            chosen.subagents = std::mem::take(&mut self.current.subagents);
        }
        self.current = chosen;
        Ok(())
    }
}

/// Lists models in the background and tells the client whenever more are known.
fn load_models(
    sid: &str,
    settings: &Arc<std::sync::Mutex<Settings>>,
    auth_store: &AuthStore,
    out_tx: &mpsc::UnboundedSender<String>,
) {
    let (sid, settings, store, tx) = (
        sid.to_owned(),
        Arc::clone(settings),
        auth_store.clone(),
        out_tx.clone(),
    );
    tokio::spawn(async move {
        let provider = Arc::clone(&settings.lock().unwrap().provider);
        provider
            .list_models(Some(&store), |models, notes| {
                for note in notes {
                    crate::headless::note(&format!("Failed to list models: {note}"));
                }
                let mut settings = settings.lock().unwrap();
                if settings.models != models {
                    if let Some(found) = models.iter().find(|m| {
                        m.provider == settings.provider.kind()
                            && m.id == settings.current.model
                            && m.context_window > 0
                    }) {
                        settings.current.context_window = found.context_window;
                    }
                    settings.models = models;
                    send_config_options(&tx, &sid, &settings);
                }
            })
            .await;
    });
}

fn send_config_options(tx: &mpsc::UnboundedSender<String>, sid: &str, settings: &Settings) {
    send_session_update(
        tx,
        sid,
        json!({ "sessionUpdate": "config_option_update", "configOptions": settings.options() }),
    );
}

pub async fn run_acp_server(
    default_cwd: PathBuf,
    auth_store: AuthStore,
    provider: Arc<ProviderClient>,
    default_model: String,
    initial_effort: Option<String>,
    initial_goal: Option<GapState>,
    plugin_options: crate::agent::plugins::PluginOptions,
) -> Result<()> {
    let with_effort = |mut settings: Settings| {
        if let Some(level) = initial_effort.as_deref()
            && settings.provider.kind() == provider.kind()
            && settings.current.model == default_model
        {
            settings.current.effort =
                ModelThinkingLevels::initial(provider.kind(), &default_model, Some(level));
        }
        settings
    };
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();

    let (gone_tx, mut gone_rx) = watch::channel(false);
    let writer_task = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(mut line) = out_rx.recv().await {
            line.push('\n');
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
                // Nobody reads the answers any more.
                gone_tx.send_replace(true);
                break;
            }
        }
    });

    let sessions: Arc<Mutex<HashMap<String, AcpSession>>> = Arc::new(Mutex::new(HashMap::new()));
    let saved_model = ModelDefault::load().ok().flatten();
    let mut active_tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    let stdin = tokio::io::stdin();
    // Bytes, not strings: a line that is not UTF-8 deserves an error reply and
    // must not end the server with every session in it.
    let mut lines = BufReader::new(stdin).split(b'\n');
    let mut input_error = None;

    loop {
        let line = tokio::select! {
            line = lines.next_segment() => match line {
                Ok(line) => line,
                Err(e) => {
                    input_error = Some(anyhow::Error::new(e).context("ACP input failed"));
                    None
                }
            },
            _ = cancelled(&mut gone_rx) => None,
        };
        let Some(line) = line else { break };
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_slice(trimmed) {
            Ok(v) => v,
            Err(e) => {
                send_error(&out_tx, Value::Null, -32700, format!("Parse error: {e}"));
                continue;
            }
        };

        let id = msg.get("id").cloned();
        let method = match msg.get("method").and_then(|v| v.as_str()) {
            Some(m) => m.to_string(),
            None => {
                if let Some(req_id) = id {
                    send_error(
                        &out_tx,
                        req_id,
                        -32600,
                        "Invalid Request: missing method".into(),
                    );
                }
                continue;
            }
        };
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        match method.as_str() {
            "initialize" => {
                if let Some(req_id) = id {
                    let result = build_initialize_result(&params);
                    send_result(&out_tx, req_id, result);
                }
            }
            "authenticate" => {
                if let Some(req_id) = id {
                    send_result(&out_tx, req_id, json!({}));
                }
            }
            "session/new" => {
                let Some(req_id) = id else { continue };
                let cwd = params
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| default_cwd.clone());
                let (session_provider, model) = match resolve_session_model(
                    params.get("model").and_then(|v| v.as_str()),
                    &provider,
                    &default_model,
                    &auth_store,
                ) {
                    Ok(pair) => pair,
                    Err(e) => {
                        send_error(&out_tx, req_id, -32000, e.to_string());
                        continue;
                    }
                };
                let settings = Settings::new(session_provider, model, saved_model.as_ref());
                let settings = with_effort(settings);
                match AgentRuntime::new(cwd, settings.current.clone(), initial_goal.clone()) {
                    Ok(mut rt) => {
                        let sid = rt.session.session_id.clone();
                        rt.mcp_servers = client_servers(&sid, &params);
                        let plugins = Arc::new(crate::agent::plugins::PluginHost::new(
                            crate::agent::plugins::PluginMode::Acp,
                            plugin_options.clone(),
                            crate::agent::plugins::PluginUiSink::stderr(),
                        ));
                        plugins.hydrate_session_entries(&rt.session.entries);
                        let pctx = rt.plugin_session_context(settings.provider.kind().as_str());
                        plugins.start_session("startup", &pctx).await;
                        rt.plugins = plugins;
                        let options = settings.options();
                        let settings = Arc::new(std::sync::Mutex::new(settings));
                        sessions.lock().await.insert(
                            sid.clone(),
                            AcpSession {
                                runtime: Arc::new(Mutex::new(rt)),
                                cancel_tx: None,
                                settings: Arc::clone(&settings),
                            },
                        );
                        send_result(
                            &out_tx,
                            req_id,
                            json!({ "sessionId": sid, "configOptions": options }),
                        );
                        emit_available_commands(&out_tx, &sid);
                        load_models(&sid, &settings, &auth_store, &out_tx);
                    }
                    Err(e) => send_error(&out_tx, req_id, -32000, e.to_string()),
                }
            }
            "session/load" | "session/resume" => {
                let Some(req_id) = id else { continue };
                let Some(sid) = params.get("sessionId").and_then(|v| v.as_str()) else {
                    send_error(&out_tx, req_id, -32602, "Missing params.sessionId".into());
                    continue;
                };
                let cwd = params
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| default_cwd.clone());
                // Replaced below, once the session says which model it used last.
                let models = Settings::new(
                    Arc::clone(&provider),
                    default_model.clone(),
                    saved_model.as_ref(),
                )
                .current;
                match load_runtime(&sessions, cwd, sid, models, initial_goal.clone()).await {
                    Ok(runtime) => {
                        let mut rt = runtime.lock().await;
                        rt.mcp_servers = client_servers(&rt.session.session_id, &params);
                        let settings = resumed_settings(
                            &rt,
                            &provider,
                            &default_model,
                            saved_model.as_ref(),
                            &auth_store,
                        );
                        let settings = with_effort(settings);
                        let plugins = Arc::new(crate::agent::plugins::PluginHost::new(
                            crate::agent::plugins::PluginMode::Acp,
                            plugin_options.clone(),
                            crate::agent::plugins::PluginUiSink::stderr(),
                        ));
                        plugins.hydrate_session_entries(&rt.session.entries);
                        let pctx = rt.plugin_session_context(settings.provider.kind().as_str());
                        plugins.start_session("resume", &pctx).await;
                        rt.plugins = plugins;
                        let options = settings.options();
                        let settings = Arc::new(std::sync::Mutex::new(settings));
                        let history: Vec<ChatMessage> = if method == "session/load" {
                            rt.session.transcript_messages().collect()
                        } else {
                            Vec::new()
                        };
                        let actual_sid = rt.session.session_id.clone();
                        drop(rt);
                        sessions.lock().await.insert(
                            actual_sid.clone(),
                            AcpSession {
                                runtime,
                                cancel_tx: None,
                                settings: Arc::clone(&settings),
                            },
                        );
                        for msg in history {
                            match msg {
                                // Written by the harness for the model, not by the user.
                                ChatMessage::User { content, .. }
                                    if matches!(
                                        classify_user_message(&content),
                                        UserMessage::Note(_)
                                    ) => {}
                                ChatMessage::User { content, images } => {
                                    send_session_update(
                                        &out_tx,
                                        &actual_sid,
                                        json!({
                                            "sessionUpdate": "user_message_chunk",
                                            "content": { "type": "text", "text": content }
                                        }),
                                    );
                                    for image in images {
                                        send_session_update(
                                            &out_tx,
                                            &actual_sid,
                                            json!({
                                                "sessionUpdate": "user_message_chunk",
                                                "content": { "type": "image", "mimeType": image.mime_type, "data": image.data }
                                            }),
                                        );
                                    }
                                }
                                ChatMessage::Assistant { content, .. } if !content.is_empty() => {
                                    send_session_update(
                                        &out_tx,
                                        &actual_sid,
                                        json!({
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": { "type": "text", "text": content }
                                        }),
                                    );
                                }
                                _ => {}
                            }
                        }
                        send_result(
                            &out_tx,
                            req_id,
                            json!({ "sessionId": actual_sid, "configOptions": options }),
                        );
                        emit_available_commands(&out_tx, &actual_sid);
                        load_models(&actual_sid, &settings, &auth_store, &out_tx);
                    }
                    Err(e) => send_error(&out_tx, req_id, -32000, e.to_string()),
                }
            }
            "session/set_config_option" => {
                let Some(req_id) = id else { continue };
                let text = |key: &str| params.get(key).and_then(Value::as_str).unwrap_or_default();
                let settings = sessions
                    .lock()
                    .await
                    .get(text("sessionId"))
                    .map(|s| Arc::clone(&s.settings));
                let Some(settings) = settings else {
                    send_error(
                        &out_tx,
                        req_id,
                        -32002,
                        format!("Unknown sessionId: {}", text("sessionId")),
                    );
                    continue;
                };
                let mut settings = settings.lock().unwrap();
                match settings.set(
                    text("configId"),
                    text("value"),
                    &auth_store,
                    saved_model.as_ref(),
                ) {
                    Ok(()) => send_result(
                        &out_tx,
                        req_id,
                        json!({ "configOptions": settings.options() }),
                    ),
                    Err(e) => send_error(&out_tx, req_id, -32602, format!("{e:#}")),
                }
            }
            "session/prompt" => {
                let Some(req_id) = id else { continue };
                let Some(sid) = params
                    .get("sessionId")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                else {
                    send_error(&out_tx, req_id, -32602, "Missing params.sessionId".into());
                    continue;
                };
                let (prompt_text, images) = extract_prompt(&params);
                if prompt_text.trim().is_empty() {
                    send_error(&out_tx, req_id, -32602, "Empty prompt content".into());
                    continue;
                }

                let (rt_arc, mut cancel_rx, settings) = {
                    let mut guard = sessions.lock().await;
                    let Some(entry) = guard.get_mut(&sid) else {
                        send_error(&out_tx, req_id, -32002, format!("Unknown sessionId: {sid}"));
                        continue;
                    };
                    // A second turn would take over the cancel handle of the first.
                    if entry.cancel_tx.is_some() {
                        send_error(
                            &out_tx,
                            req_id,
                            -32000,
                            "A prompt is already running in this session".into(),
                        );
                        continue;
                    }
                    let (ctx, crx) = watch::channel(false);
                    entry.cancel_tx = Some(ctx);
                    (Arc::clone(&entry.runtime), crx, Arc::clone(&entry.settings))
                };

                // Spawn turn so stdin loop remains responsive to session/cancel notifications.
                let (prov, models) = {
                    let settings = settings.lock().unwrap();
                    (Arc::clone(&settings.provider), settings.current.clone())
                };
                let tx_out = out_tx.clone();
                let sessions_ref = Arc::clone(&sessions);
                active_tasks.retain(|h| !h.is_finished());
                active_tasks.push(tokio::spawn(async move {
                    rt_arc.lock().await.apply_models(models);
                    // /compact calls the model, so it has to be cancellable too.
                    let slash = tokio::select! {
                        reply = try_handle_acp_slash(&rt_arc, &prov, &prompt_text) => reply,
                        _ = cancelled(&mut cancel_rx), if prompt_text.split_whitespace().next() == Some("/compact") => {
                            if let Some(s) = sessions_ref.lock().await.get_mut(&sid) {
                                s.cancel_tx = None;
                            }
                            send_result(&tx_out, req_id, json!({ "stopReason": "cancelled" }));
                            return;
                        }
                    };
                    if let Some(reply) = slash {
                        // These commands change the runtime. Keep the change, or
                        // the next prompt would apply the old settings again.
                        let (effort, subagents) = {
                            let rt = rt_arc.lock().await;
                            (rt.reasoning_effort.clone(), rt.subagent_models.clone())
                        };
                        {
                            let mut settings = settings.lock().unwrap();
                            match prompt_text.split_whitespace().next() {
                                Some("/effort") if settings.current.effort != effort => {
                                    settings.current.effort = effort;
                                    send_config_options(&tx_out, &sid, &settings);
                                }
                                // A concurrent provider switch installs its own defaults.
                                Some("/subagent-model" | "/worker-model" | "/fast-model")
                                    if Arc::ptr_eq(&settings.provider, &prov) =>
                                {
                                    settings.current.subagents = subagents;
                                }
                                _ => {}
                            }
                        }
                        send_session_update(
                            &tx_out,
                            &sid,
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": reply }
                            }),
                        );
                        if let Some(s) = sessions_ref.lock().await.get_mut(&sid) {
                            s.cancel_tx = None;
                        }
                        send_result(&tx_out, req_id, json!({ "stopReason": "end_turn" }));
                        return;
                    }

                    let acp_plugins = Arc::clone(&rt_arc.lock().await.plugins);
                    let prompt_text = match acp_plugins.on_input(&prompt_text, "acp").await {
                        crate::agent::plugins::InputOutcome::Handled => {
                            if let Some(s) = sessions_ref.lock().await.get_mut(&sid) {
                                s.cancel_tx = None;
                            }
                            send_result(&tx_out, req_id, json!({ "stopReason": "end_turn" }));
                            return;
                        }
                        crate::agent::plugins::InputOutcome::Continue(next) => next,
                    };

                    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
                    let tx_stream = tx_out.clone();
                    let sid_stream = sid.clone();
                    let forwarder = tokio::spawn(async move {
                        // ACP chunks are append-only. Don't publish provisional
                        // deltas until the runner has committed the whole step.
                        let mut pending = Vec::new();
                        let mut aborted = false;
                        while let Some(ev) = ev_rx.recv().await {
                            match ev {
                                AgentEvent::TextDelta(t) => pending.push(("agent_message_chunk", t)),
                                AgentEvent::ThinkingDelta(t) => pending.push(("agent_thought_chunk", t)),
                                AgentEvent::StepCommitted => {
                                    for (kind, text) in pending.drain(..) {
                                        send_session_update(&tx_stream, &sid_stream, json!({
                                            "sessionUpdate": kind,
                                            "content": { "type": "text", "text": text }
                                        }));
                                    }
                                }
                                AgentEvent::ToolCallStart { id, name, args, args_preview }
                                    if !args_preview.is_empty() =>
                                {
                                    send_session_update(
                                        &tx_stream,
                                        &sid_stream,
                                        json!({
                                            "sessionUpdate": "tool_call",
                                            "toolCallId": id,
                                            "title": name,
                                            "kind": Tool::parse(&name).map_or("other", |tool| tool.traits().acp_kind),
                                            "status": "in_progress",
                                            "rawInput": args
                                        }),
                                    );
                                }
                                AgentEvent::ToolCallStart { .. } => {}
                                AgentEvent::ToolCallEnd { id, name, is_error, output, output_preview, process } => {
                                    send_session_update(
                                        &tx_stream,
                                        &sid_stream,
                                        json!({
                                            "sessionUpdate": "tool_call_update",
                                            "toolCallId": id,
                                            "title": name,
                                            "status": if is_error { "failed" } else { "completed" },
                                            "content": [{
                                                "type": "content",
                                                "content": { "type": "text", "text": output }
                                            }],
                                            "rawOutput": output_preview, "_meta": {"process":process}
                                        }),
                                    );
                                }
                                AgentEvent::Error { message: e, .. } => {
                                    send_session_update(
                                        &tx_stream,
                                        &sid_stream,
                                        json!({
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": { "type": "text", "text": format!("\n[error] {e}\n") }
                                        }),
                                    );
                                }
                                AgentEvent::Retry(note) => {
                                    pending.clear();
                                    crate::headless::note(&format!("[retry] {note}"));
                                }
                                AgentEvent::Plan(plan) => {
                                    let entries: Vec<Value> = plan
                                        .map(|p| {
                                            p.steps
                                                .into_iter()
                                                .map(|s| {
                                                    json!({
                                                        "content": format!("{}: {}", s.id, s.goal),
                                                        "priority": "medium",
                                                        "status": s.status,
                                                    })
                                                })
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                    send_session_update(
                                        &tx_stream,
                                        &sid_stream,
                                        json!({
                                            "sessionUpdate": "plan",
                                            "entries": entries
                                        }),
                                    );
                                }
                                AgentEvent::TurnDone { status } => {
                                    aborted = status != RunStatus::Completed;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        aborted
                    });

                    let run_res = {
                        let mut rt = rt_arc.lock().await;
                        rt.attachments = images;
                        rt.run_turn(&prov, prompt_text, ev_tx, cancel_rx).await
                    };
                    let aborted = forwarder.await.unwrap_or(false);
                    if let Some(s) = sessions_ref.lock().await.get_mut(&sid) {
                        s.cancel_tx = None;
                    }

                    match run_res {
                        Ok(RunStatus::BudgetExhausted) => send_result(&tx_out, req_id, json!({"stopReason":"max_turn_requests"})),
                        Ok(_) => {
                            let stop_reason = if aborted { "cancelled" } else { "end_turn" };
                            send_result(&tx_out, req_id, json!({ "stopReason": stop_reason }));
                        }
                        Err(e) => {
                            send_error(&tx_out, req_id, -32000, e.to_string());
                        }
                    }
                }));
            }
            "session/cancel" => {
                if let Some(sid) = params.get("sessionId").and_then(|v| v.as_str()) {
                    if let Some(entry) = sessions.lock().await.get(sid) {
                        if let Some(ref ctx) = entry.cancel_tx {
                            let _ = ctx.send(true);
                        }
                    }
                }
            }
            "session/close" => {
                let mut close_error = None;
                if let Some(sid) = params.get("sessionId").and_then(|v| v.as_str()) {
                    let entry = sessions.lock().await.remove(sid);
                    if let Some(mut entry) = entry {
                        if let Some(ctx) = &entry.cancel_tx {
                            let _ = ctx.send(true);
                        }
                        let kind = entry.settings.lock().unwrap().provider.kind();
                        if let Err(e) =
                            stop_acp_session(&entry.runtime, "quit", Some(kind.as_str())).await
                        {
                            close_error = Some(format!("{e:#}"));
                            entry.cancel_tx = None;
                            sessions.lock().await.insert(sid.to_owned(), entry);
                        }
                    }
                    if close_error.is_none() {
                        crate::agent::mcp_hub::close_scope(sid).await;
                    }
                }
                if let Some(req_id) = id {
                    if let Some(error) = close_error {
                        send_error(&out_tx, req_id, -32000, error);
                    } else {
                        send_result(&out_tx, req_id, json!({}));
                    }
                } else if let Some(error) = close_error {
                    crate::headless::note(&error);
                }
            }
            _ => {
                if let Some(req_id) = id {
                    send_error(
                        &out_tx,
                        req_id,
                        -32601,
                        format!("Method not found: {method}"),
                    );
                }
            }
        }
    }

    // Scripts may pipe requests in, close the input and read on, so running
    // turns finish. Without a reader there is no one left to stop them.
    {
        let mut running = std::pin::pin!(futures::future::join_all(active_tasks));
        let abandoned = if input_error.is_some() {
            true
        } else {
            tokio::select! {
                _ = &mut running => false,
                _ = cancelled(&mut gone_rx) => true,
                _ = stdout_closed() => true,
            }
        };
        if abandoned {
            for session in sessions.lock().await.values() {
                if let Some(cancel) = &session.cancel_tx {
                    let _ = cancel.send(true);
                }
            }
            running.await;
        }
    }
    let remaining: Vec<Arc<Mutex<AgentRuntime>>> = sessions
        .lock()
        .await
        .drain()
        .map(|(_, s)| s.runtime)
        .collect();
    let mut shutdown_error = None;
    for rt in remaining {
        if let Err(e) = stop_acp_session(&rt, "quit", None).await {
            crate::headless::note(&format!("{e:#}"));
            if shutdown_error.is_none() {
                shutdown_error = Some(e);
            }
        }
    }
    drop(out_tx);
    let _ = writer_task.await;
    match (input_error, shutdown_error) {
        (Some(input), Some(shutdown)) => Err(input.context(format!("{shutdown:#}"))),
        (Some(err), _) | (_, Some(err)) => Err(err),
        (None, None) => Ok(()),
    }
}

async fn stop_acp_session(
    runtime: &Arc<Mutex<AgentRuntime>>,
    reason: &str,
    restart_provider: Option<&str>,
) -> Result<()> {
    let plugins = Arc::clone(&runtime.lock().await.plugins);
    plugins
        .shutdown_session(reason, std::time::Duration::from_millis(1_500))
        .await;
    let mut rt = runtime.lock().await;
    if let Err(e) = rt.flush_plugin_entries() {
        if let Some(provider) = restart_provider {
            let ctx = rt.plugin_session_context(provider);
            drop(rt);
            plugins.start_session("resume", &ctx).await;
        }
        return Err(e.context("Failed to save plugin entries on shutdown"));
    }
    Ok(())
}

/// Resolves once the reading end of our stdout is closed. A silent command
/// would otherwise hide that until something is written.
async fn stdout_closed() {
    #[cfg(unix)]
    loop {
        let mut fd = libc::pollfd {
            fd: libc::STDOUT_FILENO,
            events: 0,
            revents: 0,
        };
        // SAFETY: one valid pollfd and no waiting.
        let ready = unsafe { libc::poll(&mut fd, 1, 0) };
        if ready > 0 && fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    // Elsewhere the next failing write reports it.
    #[cfg(not(unix))]
    std::future::pending::<()>().await;
}

/// Resolve an optional `session/new` model parameter, accepting either a
/// qualified `<provider>/<model>` value (as advertised in `configOptions`) or a
/// bare model ID for the default provider.
fn resolve_session_model(
    raw: Option<&str>,
    default_provider: &Arc<ProviderClient>,
    default_model: &str,
    auth_store: &AuthStore,
) -> Result<(Arc<ProviderClient>, String)> {
    let Some(value) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok((Arc::clone(default_provider), default_model.to_owned()));
    };
    if let Some((kind, model)) = ProviderKind::split_qualified(value) {
        let client = if kind == default_provider.kind() {
            Arc::clone(default_provider)
        } else {
            Arc::new(ProviderClient::new(kind, auth_store.clone())?)
        };
        return Ok((client, model.to_owned()));
    }
    Ok((Arc::clone(default_provider), value.to_owned()))
}

/// A loaded session goes on with the model it used last, if that is possible.
fn resumed_settings(
    rt: &AgentRuntime,
    provider: &Arc<ProviderClient>,
    default_model: &str,
    saved: Option<&ModelDefault>,
    auth_store: &AuthStore,
) -> Settings {
    if let Some((kind, model)) = rt.session.last_model() {
        if is_available(kind, model, auth_store) {
            let client = if kind == provider.kind() {
                Ok(Arc::clone(provider))
            } else {
                ProviderClient::new(kind, auth_store.clone()).map(Arc::new)
            };
            if let Ok(client) = client {
                return Settings::new(client, model.to_owned(), saved);
            }
        }
        crate::headless::note(&format!(
            "Session {} last used {}/{model}, which is not available.",
            rt.session.session_id,
            kind.as_str()
        ));
    }
    Settings::new(Arc::clone(provider), default_model.to_owned(), saved)
}

/// The servers the editor wants in this session. They connect on first use.
fn client_servers(sid: &str, params: &Value) -> Arc<ClientServers> {
    let servers = ClientServers::from_acp(sid, &params["mcpServers"]);
    for problem in servers.problems() {
        crate::headless::note(problem);
    }
    Arc::new(servers)
}

fn build_initialize_result(params: &Value) -> Value {
    let client_ver = params
        .get("protocolVersion")
        .and_then(|v| v.as_u64())
        .unwrap_or(1);
    let negotiated = client_ver.min(1);
    json!({
        "protocolVersion": negotiated,
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": {
                "image": true,
                "audio": false,
                "embeddedContext": true
            },
            "mcpCapabilities": {
                "http": true,
                "sse": false
            },
            "sessionCapabilities": {
                "close": {},
                "resume": {}
            }
        },
        "agentInfo": {
            "name": "gap-harness",
            "title": "gap-harness",
            "version": env!("CARGO_PKG_VERSION")
        },
        "authMethods": []
    })
}

fn available_commands() -> Value {
    json!([
        { "name": "gap", "description": "View, set, or clear long-term goal (/gap status|<goal|file>|clear)" },
        { "name": "undo", "description": "Undo recent write/edit file changes (/undo [list|N|<path>|--force])" },
        { "name": "compact", "description": "Manually compact older session history (/compact [focus])" },
        { "name": "compact-model", "description": "View, set, or clear compaction model (/compact-model [id|status|clear])" },
        { "name": "subagent-model", "description": "View, set, or clear global subagent model (/subagent-model [id|status|clear|clear all])" },
        { "name": "worker-model", "description": "View, set, or clear worker subagent model (/worker-model [id|parent|status|clear])" },
        { "name": "fast-model", "description": "View, set, or clear lightweight fast model for explore subagents (/fast-model [id|status|clear])" },
        { "name": "effort", "description": "View or set thinking effort (/effort [status|off|minimal|low|medium|high|xhigh|max|ultra|persistent|default] | /effort <model> <level|default>)" }
    ])
}

fn emit_available_commands(out_tx: &mpsc::UnboundedSender<String>, sid: &str) {
    send_session_update(
        out_tx,
        sid,
        json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": available_commands()
        }),
    );
}

async fn try_handle_acp_slash(
    rt_arc: &Arc<Mutex<AgentRuntime>>,
    provider: &ProviderClient,
    text: &str,
) -> Option<String> {
    let trimmed = text.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let arg = parts.next().unwrap_or("").trim();

    match cmd {
        "/gap" => {
            let mut rt = rt_arc.lock().await;
            Some(rt.handle_gap_command(arg))
        }
        "/undo" => {
            let mut rt = rt_arc.lock().await;
            Some(rt.handle_undo_command(arg))
        }
        "/compact" => {
            let mut rt = rt_arc.lock().await;
            let focus = if arg.is_empty() { None } else { Some(arg) };
            Some(match rt.compact(provider, focus).await {
                Ok(msg) => msg,
                Err(e) => format!("Compact skipped: {e}"),
            })
        }
        "/compact-model" => {
            let mut rt = rt_arc.lock().await;
            let main = rt.model.clone();
            Some(
                crate::model_default::CompactionModel::command(
                    &mut rt.compaction_model,
                    provider.kind(),
                    &main,
                    arg,
                )
                .unwrap_or_else(|e| format!("{e:#}")),
            )
        }
        "/subagent-model" => {
            let mut rt = rt_arc.lock().await;
            Some(rt.handle_subagent_model_command(arg))
        }
        "/worker-model" => {
            let mut rt = rt_arc.lock().await;
            Some(rt.handle_worker_model_command(arg))
        }
        "/fast-model" => {
            let mut rt = rt_arc.lock().await;
            Some(rt.handle_fast_model_command(arg))
        }
        "/effort" => {
            let mut rt = rt_arc.lock().await;
            let outcome = apply_effort_command(
                provider.kind(),
                &rt.model,
                rt.reasoning_effort.as_deref(),
                arg,
                false,
            );
            if let Some(next) = outcome.current_effort {
                rt.reasoning_effort = next;
            }
            Some(outcome.message)
        }
        _ => None,
    }
}

/// Images go to the model as such; one that cannot be used leaves a note.
fn extract_prompt(params: &Value) -> (String, Vec<ImageAttachment>) {
    let mut text = extract_prompt_text(params);
    let mut images = Vec::new();
    for block in params
        .get("prompt")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let data = match block["type"].as_str() {
            Some("image") => &block["data"],
            Some("resource")
                if block["resource"]["mimeType"]
                    .as_str()
                    .is_some_and(|m| m.starts_with("image/")) =>
            {
                &block["resource"]["blob"]
            }
            _ => continue,
        };
        let image = base64::engine::general_purpose::STANDARD
            .decode(data.as_str().unwrap_or_default())
            .map_err(|e| format!("[Image omitted: invalid base64: {e}]"))
            .and_then(|bytes| {
                let mime = detect_supported_image_mime(&bytes)
                    .ok_or_else(|| "[Image omitted: unsupported format.]".to_owned())?;
                process_image(&bytes, mime)
            });
        match image {
            Ok(image) => images.push(image.attachment),
            Err(note) => text.push_str(&format!("\n{note}")),
        }
    }
    if text.trim().is_empty() && !images.is_empty() {
        text = "See the attached image.".into();
    }
    (text, images)
}

fn extract_prompt_text(params: &Value) -> String {
    let blocks = params
        .get("prompt")
        .or_else(|| params.get("content"))
        .and_then(|v| v.as_array());
    if let Some(arr) = blocks {
        let mut parts = Vec::new();
        for item in arr {
            match item.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                "text" => {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                        parts.push(t.to_string());
                    }
                }
                "resource" => {
                    if let Some(res) = item.get("resource") {
                        let uri = res.get("uri").and_then(|v| v.as_str()).unwrap_or("");
                        if let Some(text) = res.get("text").and_then(|v| v.as_str()) {
                            parts.push(format!("<resource uri=\"{uri}\">\n{text}\n</resource>"));
                        }
                    } else if let Some(uri) = item.get("uri").and_then(|v| v.as_str()) {
                        parts.push(format!("[resource: {uri}]"));
                    }
                }
                "resource_link" => {
                    if let Some(uri) = item.get("uri").and_then(|v| v.as_str()) {
                        parts.push(format!("[resource: {uri}]"));
                    }
                }
                _ => {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                        parts.push(t.to_string());
                    }
                }
            }
        }
        return parts.join("\n");
    }
    params
        .get("prompt")
        .or_else(|| params.get("text"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

fn send_result(tx: &mpsc::UnboundedSender<String>, id: Value, result: Value) {
    let payload = json!({ "jsonrpc": "2.0", "id": id, "result": result });
    let _ = tx.send(payload.to_string());
}

fn send_error(tx: &mpsc::UnboundedSender<String>, id: Value, code: i32, message: String) {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    });
    let _ = tx.send(payload.to_string());
}

fn send_session_update(tx: &mpsc::UnboundedSender<String>, session_id: &str, update: Value) {
    let payload = json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": update
        }
    });
    let _ = tx.send(payload.to_string());
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn shutdown_plugin_fixture(root: &std::path::Path) -> PathBuf {
        let plugin_dir = root.join("plugin");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("gap_plugin.py"),
            include_str!("../plugins/sdk/gap_plugin.py"),
        )
        .unwrap();
        std::fs::write(
            plugin_dir.join("plugin.json"),
            json!({
                "id": "shutdown-test", "api_version": 2, "transport": "stdio",
                "modes": ["acp", "tui", "headless"], "command": ["/usr/bin/python3", "-u", "plugin.py"],
                "capabilities": {"events": ["session.shutdown"], "session_entries": true}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            plugin_dir.join("plugin.py"),
            r#"
from gap_plugin import GapPlugin
plugin = GapPlugin("shutdown-test", "1")
@plugin.on("session.shutdown")
def on_shutdown(event):
    plugin.append_entry("memo", {"value": "from shutdown"})
    return {}
plugin.run()
"#,
        )
        .unwrap();
        plugin_dir
    }

    #[tokio::test]
    async fn reopening_same_session_flushes_shutdown_entries() {
        if !std::path::Path::new("/usr/bin/python3").is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = shutdown_plugin_fixture(dir.path());
        let auth = AuthStore::new(dir.path().join("auth.json"));
        let provider = Arc::new(ProviderClient::new(ProviderKind::Codex, auth).unwrap());
        let settings = Settings::new(provider, "test".into(), None);
        let models = settings.current.clone();
        let mut rt = AgentRuntime::new(dir.path().to_path_buf(), models.clone(), None).unwrap();
        rt.session
            .append(crate::agent::session::SessionPayload::Message {
                message: ChatMessage::user("hello"),
            })
            .unwrap();
        let sid = rt.session.session_id.clone();
        let path = rt.session.path.clone();
        let plugins = Arc::new(crate::agent::plugins::PluginHost::with_root(
            None,
            crate::agent::plugins::PluginMode::Acp,
            crate::agent::plugins::PluginOptions {
                extra_paths: vec![plugin_dir],
                disabled: false,
            },
            crate::agent::plugins::PluginUiSink::noop(),
        ));
        plugins
            .start_session("startup", &rt.plugin_session_context("codex"))
            .await;
        assert_eq!(plugins.snapshots().len(), 1);
        rt.plugins = plugins;
        let runtime = Arc::new(Mutex::new(rt));
        let sessions = Mutex::new(HashMap::from([(
            sid.clone(),
            AcpSession {
                runtime: Arc::clone(&runtime),
                cancel_tx: None,
                settings: Arc::new(std::sync::Mutex::new(settings)),
            },
        )]));
        let reopened = load_runtime(&sessions, dir.path().to_path_buf(), &sid, models, None)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&runtime, &reopened));
        let disk = SessionStore::open_at(path).unwrap();
        assert!(disk.entries.iter().any(|e| matches!(&e.payload,
            crate::agent::session::SessionPayload::PluginEntry { plugin_id, kind, data, .. }
            if plugin_id == "shutdown-test" && kind == "memo" && data["value"] == "from shutdown"
        )));
    }

    #[test]
    fn negotiates_initialize_and_extracts_prompt_blocks() {
        let init = build_initialize_result(&json!({ "protocolVersion": 1 }));
        assert_eq!(init["protocolVersion"], 1);
        assert_eq!(init["agentInfo"]["name"], "gap-harness");
        assert_eq!(init["agentCapabilities"]["loadSession"], true);

        let text = extract_prompt_text(&json!({
            "sessionId": "s1",
            "prompt": [
                { "type": "text", "text": "Fix bug" },
                { "type": "resource", "resource": { "uri": "file:///a.rs", "text": "fn main() {}" } }
            ]
        }));
        assert!(text.contains("Fix bug"));
        assert!(text.contains("file:///a.rs"));
        assert!(text.contains("fn main() {}"));

        let cmds = available_commands();
        let names: Vec<&str> = cmds
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c.get("name").and_then(Value::as_str))
            .collect();
        assert!(names.contains(&"effort"), "missing /effort in {names:?}");
    }

    #[test]
    fn resolve_session_model_parses_qualified_and_unqualified_names() {
        let auth_store = AuthStore::new(PathBuf::from("/tmp/gap-acp-test-auth.json"));
        let codex = Arc::new(ProviderClient::new(ProviderKind::Codex, auth_store.clone()).unwrap());

        let (p, m) =
            resolve_session_model(Some("codex/gpt-6.2-sol"), &codex, "default-m", &auth_store)
                .unwrap();
        assert_eq!(p.kind(), ProviderKind::Codex);
        assert_eq!(m, "gpt-6.2-sol");

        let (p, m) =
            resolve_session_model(Some("custom/alpha/think"), &codex, "default-m", &auth_store)
                .unwrap();
        assert_eq!(p.kind(), ProviderKind::Custom);
        assert_eq!(m, "alpha/think");
        let settings = Settings::new(p, m, None);
        let opts = settings.options();
        let current = opts
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["id"] == MODEL_OPTION)
            .unwrap()["currentValue"]
            .as_str()
            .unwrap();
        assert_eq!(current, "custom/alpha/think");

        let (p, m) =
            resolve_session_model(Some("gpt-6.2-sol"), &codex, "default-m", &auth_store).unwrap();
        assert_eq!(p.kind(), ProviderKind::Codex);
        assert_eq!(m, "gpt-6.2-sol");

        let (p, m) = resolve_session_model(None, &codex, "default-m", &auth_store).unwrap();
        assert_eq!(p.kind(), ProviderKind::Codex);
        assert_eq!(m, "default-m");
    }
}
