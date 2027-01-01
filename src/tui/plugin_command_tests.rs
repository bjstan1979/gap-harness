use super::*;
use crate::agent::plugins::{
    CommandOutcome, PluginDialogResponse, PluginHost, PluginMode, PluginOptions, PluginUiEvent,
    PluginUiSink, SessionContext,
};
use std::time::Duration;

async fn frontend(
    dir: &std::path::Path,
    plugins: Arc<PluginHost>,
    ui_tx: mpsc::UnboundedSender<UiAsyncMsg>,
) -> Frontend {
    let kind = ProviderKind::Codex;
    let mut app = AppState::new(dir.to_owned(), kind, "test".into(), "OFF".into());
    let mut rt = AgentRuntime::new(dir.to_owned(), app.settings(), None).unwrap();
    rt.plugins = Arc::clone(&plugins);
    app.session_id = rt.session.session_id.clone();
    app.attach(&rt);
    let auth_store = AuthStore::new(dir.join("auth.json"));
    Frontend {
        app,
        runtime: Arc::new(Mutex::new(rt)),
        plugins,
        ui_prompt_active: false,
        active_dialog: None,
        dialog_queue: Default::default(),
        pending_config: Default::default(),
        provider: Arc::new(ProviderClient::new(kind, auth_store.clone()).unwrap()),
        auth_store,
        agent_tx: mpsc::unbounded_channel().0,
        ui_tx,
        cancel_tx: watch::channel(false).0,
        steer_tx: None,
        probing: false,
        probing_jobs: false,
        jobs_delivery_pending: false,
        listing_files: false,
        files_at: None,
        session_lists: Default::default(),
        #[cfg(windows)]
        paste_burst: paste_burst::PasteBurst::default(),
    }
}

#[tokio::test]
async fn command_completion_is_confined_to_its_session_generation() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, _) = mpsc::unbounded_channel();
    let mut ui = frontend(dir.path(), Arc::new(PluginHost::disabled()), tx).await;
    let old_generation = ui.app.session_generation;
    // Reopening the very same session must invalidate results too.
    {
        let rt = ui.runtime.lock().await;
        ui.app.attach(&rt);
    }
    ui.app.busy = true;
    let blocks_before = ui.app.blocks.len();
    let stale = UiAsyncMsg::PluginCommandFinished {
        generation: old_generation,
        cmd: "/test".into(),
        result: Some(Ok(CommandOutcome {
            notice: Some("old notice".into()),
            prompt: Some("old prompt".into()),
        })),
    };
    assert!(!ui.on_message(stale).await);
    assert_eq!(ui.app.blocks.len(), blocks_before);
    assert!(ui.app.follow_up_queue.is_empty());

    let current = UiAsyncMsg::PluginCommandFinished {
        generation: ui.app.session_generation,
        cmd: "/test".into(),
        result: Some(Ok(CommandOutcome {
            notice: Some("new notice".into()),
            prompt: Some("new prompt".into()),
        })),
    };
    assert!(ui.on_message(current).await);
    assert_eq!(ui.app.blocks.len(), blocks_before + 1);
    assert_eq!(
        ui.app.follow_up_queue.pop_front().as_deref(),
        Some("new prompt")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn slash_command_can_wait_for_confirm_without_blocking_the_ui() {
    if !std::path::Path::new("/usr/bin/python3").exists() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("confirm-plugin");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(
        plugin_dir.join("plugin.json"),
        serde_json::json!({
            "id": "confirm-test", "api_version": 2, "transport": "stdio",
            "command": ["/usr/bin/python3", "-u", "plugin.py"],
            "startup_timeout_ms": 5000, "request_timeout_ms": 5000,
            "capabilities": {"ui": ["dialog"], "commands": true}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        plugin_dir.join("plugin.py"),
        r#"import json, sys
def send(msg):
    print(json.dumps(msg), flush=True)
for line in sys.stdin:
    msg = json.loads(line)
    method, req_id = msg.get("method"), msg.get("id")
    if method == "initialize":
        send({"jsonrpc":"2.0", "id":req_id, "result":{"commands":[{"name":"ask","description":"Ask"}]}})
    elif method == "command/execute":
        send({"jsonrpc":"2.0","id":"confirm","method":"ui/confirm","params":{"title":"Proceed?","message":"Continue?"}})
        for response in sys.stdin:
            reply = json.loads(response)
            if reply.get("id") == "confirm":
                send({"jsonrpc":"2.0","id":req_id,"result":{"notice":"answered","prompt":"follow up"}})
                break
    elif method == "shutdown":
        send({"jsonrpc":"2.0","id":req_id,"result":{}})
        break
    elif req_id is not None:
        send({"jsonrpc":"2.0","id":req_id,"result":{}})
"#,
    )
    .unwrap();

    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink_tx = tx.clone();
    let sink = PluginUiSink::from_fn(move |event| {
        if let PluginUiEvent::Dialog(req) = event {
            let _ = sink_tx.send(UiAsyncMsg::PluginDialog(req));
        }
    });
    let plugins = Arc::new(PluginHost::with_root(
        Some(dir.path().to_owned()),
        PluginMode::Tui,
        PluginOptions {
            extra_paths: vec![plugin_dir],
            disabled: false,
        },
        sink,
    ));
    let mut ui = frontend(dir.path(), Arc::clone(&plugins), tx).await;
    let ctx = SessionContext {
        cwd: ui.app.cwd.clone(),
        session_id: ui.app.session_id.clone(),
        session_file: ui.app.session_path.clone(),
        model: ui.app.model.clone(),
        provider: ui.app.provider.as_str().into(),
    };
    plugins.start_session("startup", &ctx).await;
    assert!(plugins.find_command("/ask").is_some());

    tokio::time::timeout(Duration::from_secs(2), ui.run_command("/ask"))
        .await
        .expect("command must return control to the event loop");
    let dialog = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("dialog should arrive")
        .expect("UI channel open");
    assert!(matches!(&dialog, UiAsyncMsg::PluginDialog(_)));
    ui.on_message(dialog).await;
    assert!(matches!(ui.app.overlay, Some(Overlay::PluginDialog(_))));
    ui.app.busy = true;
    ui.on_action(KeyAction::ResolvePluginDialog(
        PluginDialogResponse::Confirmed(true),
    ))
    .await;

    let completed = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("command should complete")
        .expect("UI channel open");
    assert!(matches!(
        &completed,
        UiAsyncMsg::PluginCommandFinished { .. }
    ));
    assert!(ui.on_message(completed).await);
    assert_eq!(
        ui.app.follow_up_queue.pop_front().as_deref(),
        Some("follow up")
    );
    assert!(ui.app.blocks.iter().any(|block| {
        matches!(block, UiBlock::System { text, .. } if text.contains("answered"))
    }));
    plugins
        .shutdown_session("test", Duration::from_secs(1))
        .await;
}
