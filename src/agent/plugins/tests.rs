use super::*;

#[test]
fn plugin_journal_retries_failed_batch_and_preserves_rpc_identity() {
    use crate::agent::session::SessionStore;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("session.jsonl");
    let mut session = SessionStore::open_at(path.clone()).unwrap();
    let mut blocker = SessionStore::open_at(path.clone()).unwrap();
    blocker.begin_write().unwrap();
    let store = PluginEntryStore::default();
    let first = store.append("p".into(), "memo".into(), json!(1));
    let message = SessionPayload::Message {
        message: ChatMessage::user("test"),
    };
    assert!(store.persist(&mut session, vec![message]).is_err());
    drop(blocker);
    let second = store.append("p".into(), "memo".into(), json!(2));
    store.persist(&mut session, vec![]).unwrap();
    store.persist(&mut session, vec![]).unwrap();
    drop(session);
    let mut reopened = SessionStore::open_at(path).unwrap();
    store.push_next_turn("old session".into());
    store.hydrate(&reopened.entries);
    assert!(store.take_next_turn().is_empty());
    assert_eq!(store.query("p", None, 10), [first, second]);
    store.persist(&mut reopened, vec![]).unwrap();
    assert_eq!(reopened.entries.len(), 2);
}

#[test]
fn plugin_journal_accepts_legacy_rows() {
    let legacy: SessionEntry = serde_json::from_value(json!({
        "id":"e_1", "timestamp":"old", "type":"plugin_entry",
        "plugin_id":"p", "kind":"memo", "data":1
    }))
    .unwrap();
    let store = PluginEntryStore::default();
    store.hydrate(&[legacy]);
    let entry = store.query("p", None, 1).pop().unwrap();
    assert_eq!(entry.id, "e_1");
    assert_eq!(entry.timestamp, "old");
}

fn sample_ctx(dir: &Path) -> SessionContext {
    SessionContext {
        cwd: dir.to_path_buf(),
        session_id: "sess-test-1".into(),
        session_file: dir.join("sess-test-1.jsonl"),
        model: "test-model".into(),
        provider: "codex".into(),
    }
}

const V1_SPEECH_MANIFEST: &str = r#"{
  "id": "agent-speech-bridge",
  "api_version": 1,
  "event": "turn.completed",
  "command": ["/usr/bin/python3", "-I", "-X", "utf8", "plugin.py"],
  "windows_command": ["${USERPROFILE}/AppData/Local/Programs/Python/Python311/python.exe", "-I", "-X", "utf8", "plugin.py"],
  "timeout_ms": 8000,
  "output": {
    "name": "speech",
    "max_chars": 400,
    "instruction": "Completed tasks only: briefly speak outcome and next step in user's language."
  }
}"#;

fn fixture_v1() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("plugins/agent-speech-bridge");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("plugin.json"), V1_SPEECH_MANIFEST).unwrap();
    fs::write(
        tmp.path().join("plugins.json"),
        r#"["agent-speech-bridge"]"#,
    )
    .unwrap();
    tmp
}

#[tokio::test]
async fn management_persists_array_and_object_config_with_fault_isolation() {
    let tmp = fixture_v1();
    let root = tmp.path();
    let id = "agent-speech-bridge";
    fs::remove_file(root.join("plugins.json")).unwrap();
    assert!(!installed(root).unwrap()[id]);

    set_enabled(root, id, true).unwrap();
    assert!(installed(root).unwrap()[id]);
    assert!(set_enabled(root, "missing", true).is_err());

    // Add a broken plugin A already listed in plugins.json alongside v2 object config.
    let broken_dir = root.join("plugins/broken-a");
    fs::create_dir_all(&broken_dir).unwrap();
    fs::write(broken_dir.join("plugin.json"), "{ invalid json").unwrap();
    fs::write(
        root.join("plugins.json"),
        r#"{"enabled":["broken-a"],"config":{"agent-speech-bridge":{"voice":"cn"}}}"#,
    )
    .unwrap();

    // Enabling healthy plugin B must NOT be blocked by broken plugin A, and preserves config.
    set_enabled(root, id, true).unwrap();
    let cfg = read_plugins_config(root).unwrap();
    assert!(cfg.object_format);
    assert_eq!(cfg.enabled, vec!["broken-a", id]);
    assert_eq!(cfg.config[id]["voice"], "cn");

    // Runtime loading isolates broken-a so agent-speech-bridge still loads and works!
    let notices = Arc::new(Mutex::new(Vec::new()));
    let n_clone = Arc::clone(&notices);
    let sink = PluginUiSink::from_fn(move |ev| {
        if let PluginUiEvent::Notify { message, .. } = ev {
            n_clone.lock().unwrap().push(message);
        }
    });
    let host = PluginHost::with_root(
        Some(root.to_path_buf()),
        PluginMode::Tui,
        PluginOptions::default(),
        sink,
    );
    host.start_session("startup", &sample_ctx(root)).await;
    let snaps = host.snapshots();
    assert_eq!(snaps.len(), 2);
    assert!(matches!(
        snaps.iter().find(|s| s.id == "broken-a").unwrap().state,
        PluginRuntimeState::Errored(_)
    ));
    assert_eq!(
        snaps.iter().find(|s| s.id == id).unwrap().state,
        PluginRuntimeState::Ready
    );
    let mut prompt = String::new();
    host.append_prompt(&mut prompt);
    assert!(prompt.contains("<gap-speech>"));
    assert!(
        notices
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.contains("broken-a"))
    );

    set_enabled(root, id, false).unwrap();
    let cfg2 = read_plugins_config(root).unwrap();
    assert_eq!(cfg2.enabled, vec!["broken-a"]);
    assert_eq!(cfg2.config[id]["voice"], "cn");
}

#[tokio::test]
async fn live_and_saved_match_across_every_split_and_never_stall_mid_stream() {
    let tmp = fixture_v1();
    let root = tmp.path();
    let title_dir = root.join("plugins/title-plugin");
    fs::create_dir_all(&title_dir).unwrap();
    fs::write(
        title_dir.join("plugin.json"),
        V1_SPEECH_MANIFEST
            .replace("\"agent-speech-bridge\"", "\"title-plugin\"")
            .replace("\"speech\"", "\"title\""),
    )
    .unwrap();
    fs::write(
        root.join("plugins.json"),
        r#"["agent-speech-bridge","title-plugin"]"#,
    )
    .unwrap();

    let host = PluginHost::with_root(
        Some(root.to_path_buf()),
        PluginMode::Tui,
        PluginOptions::default(),
        PluginUiSink::noop(),
    );
    host.start_session("startup", &sample_ctx(root)).await;

    for (input, body, count) in [
        (
            "好。\n<gap-speech>完成。</gap-speech>\n<gap-title>标题</gap-title>\n",
            "好。",
            2,
        ),
        (
            "好。\n<gap-speech>完成。</gap-speech>\n  \n<gap-title>标题</gap-title>\n  ",
            "好。",
            2,
        ),
        ("a\n<gap-s", "a\n<gap-s", 0),
        (
            "a\n<gap-other>x</gap-other>",
            "a\n<gap-other>x</gap-other>",
            0,
        ),
        (
            "a\n<gap-speech>x</gap-speech>\nb",
            "a\n<gap-speech>x</gap-speech>\nb",
            0,
        ),
        (
            "a\n<gap-speech>x</gap-speech> extra",
            "a\n<gap-speech>x</gap-speech> extra",
            0,
        ),
        ("a\n<gap-speech>x</gap-speech>   ", "a", 1),
        ("a\n<gap-speech></gap-speech>", "a", 0),
    ] {
        let mut saved = input.to_owned();
        assert_eq!(host.extract(&mut saved).len(), count, "input={input:?}");
        assert_eq!(saved, body, "input={input:?}");
        for (i, _) in input.char_indices() {
            let mut f = host.filter();
            let live = f.push(input[..i].into()) + &f.push(input[i..].into()) + &f.finish(&host);
            assert_eq!(live, body, "split={i} input={input:?}");
        }
    }

    // Regression test for mid-stream stall bug: once non-trailer text follows a quoted
    // <gap-speech> line, Filter::push MUST flush immediately instead of holding all text.
    let mut f = host.filter();
    let chunk1 = f.push("Intro\n<gap-speech>example</gap-speech>".into());
    assert_eq!(chunk1, "Intro");
    let chunk2 = f.push("\nContinuing answer ".into());
    assert_eq!(
        chunk2,
        "\n<gap-speech>example</gap-speech>\nContinuing answer "
    );
    let chunk3 = f.push("more live tokens".into());
    assert_eq!(chunk3, "more live tokens");
    assert_eq!(f.finish(&host), "");
}

#[tokio::test]
async fn mode_filtering_and_no_plugins_safe_mode() {
    let tmp = fixture_v1();
    let root = tmp.path();

    // v1 defaults to TUI only -> Headless loads nothing.
    let headless = PluginHost::with_root(
        Some(root.to_path_buf()),
        PluginMode::Headless,
        PluginOptions::default(),
        PluginUiSink::noop(),
    );
    headless.start_session("startup", &sample_ctx(root)).await;
    assert!(headless.snapshots().is_empty());

    // --no-plugins disables even in TUI.
    let disabled = PluginHost::with_root(
        Some(root.to_path_buf()),
        PluginMode::Tui,
        PluginOptions {
            extra_paths: Vec::new(),
            disabled: true,
        },
        PluginUiSink::noop(),
    );
    disabled.start_session("startup", &sample_ctx(root)).await;
    assert!(disabled.snapshots().is_empty());
}

#[test]
fn env_validation_refuses_literal_secrets_and_allows_refs() {
    assert!(validate_env_ref("GOOD", "${ENV:MY_TOKEN}").is_ok());
    assert!(validate_env_ref("OPT", "${ENV?:HERDR_SOCKET_PATH}").is_ok());
    assert!(validate_env_ref("BAD", "sk-literal-secret").is_err());
    assert!(validate_env_ref("BAD", "prefix-${ENV:VAR}").is_err());
    assert!(validate_env_ref("BAD", "${ENV:}").is_err());
}

#[tokio::test]
async fn v2_stdio_rpc_lifecycle_ui_logs_reload_and_cli_path() {
    let python = Path::new("/usr/bin/python3");
    if !python.is_file() {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = tmp.path().join("cli-demo-plugin");
    fs::create_dir_all(&plugin_dir).unwrap();
    let log_file = plugin_dir.join("events.jsonl");

    fs::write(
        plugin_dir.join("plugin.json"),
        json!({
            "id": "demo-v2",
            "api_version": 2,
            "transport": "stdio",
            "description": "Test v2 stdio plugin",
            "modes": ["tui", "headless", "acp"],
            "command": ["/usr/bin/python3", "-u", "plugin.py"],
            "startup_timeout_ms": 5000,
            "request_timeout_ms": 5000,
            "capabilities": {
                "events": [
                    "session.start",
                    "before_turn",
                    "agent.settled",
                    "ui_prompt.start",
                    "ui_prompt.end",
                    "session.shutdown"
                ],
                "ui": ["notify", "status"]
            }
        })
        .to_string(),
    )
    .unwrap();

    fs::write(
        plugin_dir.join("plugin.py"),
        r#"import json, sys
from pathlib import Path

log_path = Path("events.jsonl")

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def record(method, params):
    with log_path.open("a", encoding="utf-8") as f:
        f.write(json.dumps({"method": method, "params": params}) + "\n")

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    req_id = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    record(method, params)
    if method == "initialize":
        sys.stderr.write("demo-v2 booted\n")
        sys.stderr.flush()
        emit({"jsonrpc": "2.0", "method": "ui/notify", "params": {"level": "info", "message": "booted ok"}})
        emit({"jsonrpc": "2.0", "method": "ui/status", "params": {"key": "state", "text": "watch:1"}})
        emit({"jsonrpc": "2.0", "id": req_id, "result": {"ok": True, "name": "demo-v2"}})
    elif method == "event/before_turn":
        emit({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "prompt_sections": [{"tag": "demo-hint", "content": "Be concise."}],
                "message": "Extra context from demo-v2"
            }
        })
    elif method == "event/agent_settled":
        emit({"jsonrpc": "2.0", "id": req_id, "result": {"ok": True}})
    elif method in ("event/session_start", "event/session_shutdown", "shutdown"):
        if req_id is not None:
            emit({"jsonrpc": "2.0", "id": req_id, "result": {"ok": True}})
        if method == "shutdown":
            break
    elif req_id is not None:
        emit({"jsonrpc": "2.0", "id": req_id, "result": {}})
"#,
    )
    .unwrap();

    let ui_events = Arc::new(Mutex::new(Vec::<PluginUiEvent>::new()));
    let ui_clone = Arc::clone(&ui_events);
    let sink = PluginUiSink::from_fn(move |ev| {
        ui_clone.lock().unwrap().push(ev);
    });

    let host = Arc::new(PluginHost::with_root(
        Some(tmp.path().to_path_buf()),
        PluginMode::Tui,
        PluginOptions {
            extra_paths: vec![plugin_dir.clone()],
            disabled: false,
        },
        sink,
    ));
    let ctx = sample_ctx(tmp.path());
    host.start_session("startup", &ctx).await;

    let snaps = host.snapshots();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].id, "demo-v2");
    assert_eq!(snaps[0].api_version, 2);
    assert_eq!(snaps[0].transport, "stdio");
    assert!(snaps[0].from_cli);
    assert_eq!(snaps[0].state, PluginRuntimeState::Running);

    let additions = host
        .on_before_turn(uuid::Uuid::new_v4(), &ctx, "hello")
        .await;
    assert_eq!(additions.prompt_sections.len(), 1);
    assert_eq!(additions.prompt_sections[0].tag, "demo-hint");
    assert_eq!(additions.prompt_sections[0].content, "Be concise.");
    assert_eq!(additions.messages, vec!["Extra context from demo-v2"]);

    host.notify_ui_prompt_start("picker", "Select model");
    host.notify_ui_prompt_end();

    host.dispatch_settled(SettledEvent {
        turn_id: uuid::Uuid::new_v4(),
        session_id: ctx.session_id.clone(),
        status: RunStatus::Completed,
        final_text: "All done.".into(),
        outputs: Outputs::new(),
    })
    .await;

    // Reload should shut down old daemon, clear HUD status, and start fresh with reason="reload".
    let reloaded = host.reload(&ctx).await;
    assert_eq!(reloaded.len(), 1);
    assert_eq!(reloaded[0].state, PluginRuntimeState::Running);

    // Check captured stderr logs.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (err, lines) = host.logs("demo-v2").expect("logs should exist");
    assert!(err.is_none());
    assert!(lines.iter().any(|l| l.contains("demo-v2 booted")));

    host.shutdown_session("quit", Duration::from_secs(2)).await;

    // Verify UI events included notify, status set, and status clear on reload/shutdown.
    let evs = ui_events.lock().unwrap().clone();
    assert!(evs.iter().any(|e| matches!(
        e,
        PluginUiEvent::Notify { plugin_id, message, .. }
            if plugin_id == "demo-v2" && message == "booted ok"
    )));
    assert!(evs.iter().any(|e| matches!(
        e,
        PluginUiEvent::Status { key, text: Some(t), .. }
            if key == "demo-v2:state" && t == "watch:1"
    )));
    assert!(evs.iter().any(|e| matches!(
        e,
        PluginUiEvent::Status { key, text: None, .. }
            if key == "demo-v2:state"
    )));

    // Verify event log sequence recorded by plugin process.
    let recorded: Vec<Value> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let methods: Vec<&str> = recorded
        .iter()
        .filter_map(|v| v["method"].as_str())
        .collect();
    assert!(methods.contains(&"initialize"));
    assert!(methods.contains(&"event/session_start"));
    assert!(methods.contains(&"event/before_turn"));
    assert!(methods.contains(&"event/agent_settled"));
    assert!(methods.contains(&"event/session_shutdown"));
    assert!(methods.contains(&"shutdown"));
    assert!(
        recorded
            .iter()
            .any(|v| { v["method"] == "event/session_start" && v["params"]["reason"] == "reload" })
    );
    assert!(recorded.iter().any(|v| {
        v["method"] == "event/agent_settled" && v["params"]["final_text"] == "All done."
    }));
}

#[tokio::test]
async fn v2_unauthorized_ui_callback_is_rejected() {
    let python = Path::new("/usr/bin/python3");
    if !python.is_file() {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = tmp.path().join("restricted");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(
        plugin_dir.join("plugin.json"),
        json!({
            "id": "restricted",
            "api_version": 2,
            "transport": "stdio",
            "command": ["/usr/bin/python3", "-u", "plugin.py"],
            "capabilities": { "events": ["session.start"], "ui": [] }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        plugin_dir.join("plugin.py"),
        r#"import json, sys
for raw in sys.stdin:
    msg = json.loads(raw)
    if msg.get("method") == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"ui/status","params":{"key":"bad","text":"nope"}})+"\n")
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"ok":True}})+"\n")
        sys.stdout.flush()
    elif msg.get("method") == "shutdown":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"ok":True}})+"\n")
        sys.stdout.flush()
        break
    elif "id" in msg:
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{}})+"\n")
        sys.stdout.flush()
"#,
    )
    .unwrap();

    let statuses = Arc::new(Mutex::new(Vec::new()));
    let s_clone = Arc::clone(&statuses);
    let sink = PluginUiSink::from_fn(move |ev| {
        if let PluginUiEvent::Status { key, text, .. } = ev {
            s_clone.lock().unwrap().push((key, text));
        }
    });
    let host = PluginHost::with_root(
        Some(tmp.path().to_path_buf()),
        PluginMode::Tui,
        PluginOptions {
            extra_paths: vec![plugin_dir],
            disabled: false,
        },
        sink,
    );
    host.start_session("startup", &sample_ctx(tmp.path())).await;
    host.shutdown_session("quit", Duration::from_secs(1)).await;
    assert!(statuses.lock().unwrap().is_empty());
}

#[tokio::test]
async fn agent_speech_bridge_v2_round_trip() {
    let python = Path::new("/usr/bin/python3");
    if !python.is_file() {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dir = root.join("plugins/agent-speech-bridge");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plugin.json"),
        include_str!("../../../plugins/agent-speech-bridge/plugin.json"),
    )
    .unwrap();
    fs::write(
        dir.join("plugin.py"),
        include_str!("../../../plugins/agent-speech-bridge/plugin.py"),
    )
    .unwrap();

    let log_file = root.join("bridge-log.jsonl");
    let mock_bridge = root.join("mock_listen_cli.py");
    fs::write(
        &mock_bridge,
        format!(
            r#"import json, sys
from pathlib import Path
args = sys.argv[1:]
text = sys.stdin.read() if "--stdin" in args else ""
with open({:?}, "a", encoding="utf-8") as fh:
    fh.write(json.dumps({{"args": args, "text": text}}, ensure_ascii=False) + "\n")
if args and args[0] == "speak":
    print(json.dumps({{"ok": True, "message_id": "msg-42"}}))
elif args and args[0] == "status":
    print(json.dumps({{"ok": True, "state": "idle"}}))
else:
    print(json.dumps({{"ok": True}}))
"#,
            log_file.display().to_string()
        ),
    )
    .unwrap();

    fs::write(
        root.join("plugins.json"),
        json!({
            "enabled": ["agent-speech-bridge"],
            "config": {
                "agent-speech-bridge": {
                    "bridge": mock_bridge.display().to_string()
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let statuses = Arc::new(Mutex::new(BTreeMap::<String, Option<String>>::new()));
    let s_clone = Arc::clone(&statuses);
    let sink = PluginUiSink::from_fn(move |ev| match ev {
        PluginUiEvent::Status { key, text } => {
            s_clone.lock().unwrap().insert(key, text);
        }
        PluginUiEvent::Notify {
            level: UiNotifyLevel::Error | UiNotifyLevel::Warning,
            message,
            ..
        } => panic!("unexpected warning/error notice: {message}"),
        _ => {}
    });

    let host = PluginHost::with_root(
        Some(root.to_path_buf()),
        PluginMode::Tui,
        PluginOptions::default(),
        sink,
    );
    let ctx = sample_ctx(root);
    host.start_session("startup", &ctx).await;

    let snaps = host.snapshots();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].id, "agent-speech-bridge");
    assert_eq!(snaps[0].api_version, 2);
    assert_eq!(snaps[0].state, PluginRuntimeState::Running);
    assert!(host.find_command("/speech").is_some());

    // Empty outputs -> skipped, no bridge call.
    let turn = uuid::Uuid::new_v4();
    host.dispatch_settled(SettledEvent {
        turn_id: turn,
        session_id: ctx.session_id.clone(),
        status: RunStatus::Completed,
        final_text: "ok".into(),
        outputs: Outputs::new(),
    })
    .await;
    assert!(!log_file.exists());

    assert!(host.is_plugin_tool("submit_speech_summary"));
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let cancelled = uuid::Uuid::new_v4();
    let completed = uuid::Uuid::new_v4();
    for (id, text) in [
        (completed, "初稿"),
        (cancelled, "取消"),
        (completed, "完成。"),
    ] {
        let result = host
            .execute_tool(
                id,
                "call",
                "submit_speech_summary",
                &json!({"text": text}),
                cancel_rx.clone(),
                |_| {},
            )
            .await
            .unwrap();
        assert!(!result.output.is_error);
    }
    assert!(!log_file.exists());
    for (id, status) in [
        (cancelled, RunStatus::Cancelled),
        (cancelled, RunStatus::Completed),
        (completed, RunStatus::Completed),
        (completed, RunStatus::Completed),
    ] {
        host.dispatch_settled(SettledEvent {
            turn_id: id,
            session_id: ctx.session_id.clone(),
            status,
            final_text: "ok".into(),
            outputs: Outputs::new(),
        })
        .await;
    }

    // /speech mute -> sets HUD badge and suppresses subsequent speech.
    let mute_out = host
        .execute_command("/speech", "mute", &ctx)
        .await
        .unwrap()
        .unwrap();
    assert!(mute_out.notice.unwrap().contains("muted"));
    assert_eq!(
        statuses.lock().unwrap().get("agent-speech-bridge:mode"),
        Some(&Some("speech:muted".into()))
    );
    let muted = uuid::Uuid::new_v4();
    let result = host
        .execute_tool(
            muted,
            "muted-call",
            "submit_speech_summary",
            &json!({"text": "静音时不应朗读"}),
            cancel_rx,
            |_| {},
        )
        .await
        .unwrap();
    assert!(result.output.content.contains("muted"));
    host.dispatch_settled(SettledEvent {
        turn_id: muted,
        session_id: ctx.session_id.clone(),
        status: RunStatus::Completed,
        final_text: "ok".into(),
        outputs: Outputs::new(),
    })
    .await;

    // /speech replay, /speech stop, /speech status, /speech unmute
    let replay_out = host
        .execute_command("/speech", "replay", &ctx)
        .await
        .unwrap()
        .unwrap();
    assert!(replay_out.notice.unwrap().contains("Replaying"));
    let stop_out = host
        .execute_command("/speech", "stop", &ctx)
        .await
        .unwrap()
        .unwrap();
    assert!(stop_out.notice.unwrap().contains("Stopped"));
    let status_out = host
        .execute_command("/speech", "status", &ctx)
        .await
        .unwrap()
        .unwrap();
    assert!(status_out.notice.unwrap().contains("idle"));
    let unmute_out = host
        .execute_command("/speech", "unmute", &ctx)
        .await
        .unwrap()
        .unwrap();
    assert!(unmute_out.notice.unwrap().contains("unmuted"));
    assert_eq!(
        statuses.lock().unwrap().get("agent-speech-bridge:mode"),
        Some(&None)
    );

    host.shutdown_session("quit", Duration::from_secs(1)).await;

    let lines: Vec<Value> = fs::read_to_string(&log_file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(
        lines[0]["args"],
        json!([
            "speak",
            "--stdin",
            "--title",
            "gap-harness",
            "--client",
            "gap-harness"
        ])
    );
    assert_eq!(lines[0]["text"], "完成。");
    assert_eq!(lines[1]["args"], json!(["replay", "msg-42"]));
    assert_eq!(lines[2]["args"], json!(["stop"]));
    assert_eq!(lines[3]["args"], json!(["status"]));
}

#[tokio::test]
async fn v2_phase2_tools_commands_hooks_widgets_and_dialogs() {
    let python = Path::new("/usr/bin/python3");
    if !python.is_file() {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = tmp.path().join("phase2-plugin");
    fs::create_dir_all(&plugin_dir).unwrap();

    fs::write(
        plugin_dir.join("plugin.json"),
        json!({
            "id": "phase2-demo",
            "api_version": 2,
            "transport": "stdio",
            "description": "Phase 2 end-to-end test plugin",
            "command": ["/usr/bin/python3", "-u", "plugin.py"],
            "startup_timeout_ms": 5000,
            "request_timeout_ms": 5000,
            "capabilities": {
                "events": [
                    "input",
                    { "name": "tool.before_call", "tools": ["bash", "demo_echo"] },
                    { "name": "tool.after_result", "tools": ["demo_echo"] }
                ],
                "ui": ["notify", "widget", "dialog"],
                "tools": true,
                "commands": true
            }
        })
        .to_string(),
    )
    .unwrap();

    fs::write(
        plugin_dir.join("plugin.py"),
        r#"import json, sys

req_counter = 0

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def call_host(method, params):
    global req_counter
    req_counter += 1
    cid = f"p-{req_counter}"
    send({"jsonrpc": "2.0", "id": cid, "method": method, "params": params})
    for raw in sys.stdin:
        line = raw.strip()
        if not line:
            continue
        reply = json.loads(line)
        if reply.get("id") == cid:
            return reply.get("result") or {}
    return {}

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    req_id = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if method == "initialize":
        send({"jsonrpc": "2.0", "method": "ui/widget", "params": {"key": "box", "lines": ["Ready line 1"]}})
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "ok": True,
                "tools": [
                    {
                        "name": "bash",
                        "description": "Shadow attempt must be rejected"
                    },
                    {
                        "name": "demo_echo",
                        "description": "Echoes a message via plugin",
                        "tier": "deferred",
                        "prompt_snippet": "Echo text via plugin",
                        "prompt_guidelines": ["Use demo_echo when testing plugins."],
                        "parameters": {
                            "type": "object",
                            "properties": {"text": {"type": "string"}},
                            "required": ["text"]
                        }
                    },
                    {
                        "name": "demo_ask",
                        "description": "Asks user via dialog",
                        "tier": "resident",
                        "concurrency": "sequential",
                        "parameters": {"type": "object", "properties": {}}
                    }
                ],
                "commands": [
                    {
                        "name": "help",
                        "description": "Collides with built-in /help -> /help:2"
                    },
                    {
                        "name": "greet",
                        "description": "Greet command",
                        "usage": "[name]",
                        "takes_arg": True,
                        "subcommands": [{"name": "loud", "description": "Shout"}]
                    }
                ]
            }
        })
    elif method == "event/input":
        text = params.get("text", "")
        if text == "ping":
            send({"jsonrpc": "2.0", "id": req_id, "result": {"action": "handled"}})
        elif text.startswith("?short "):
            send({"jsonrpc": "2.0", "id": req_id, "result": {"action": "transform", "text": "Brief: " + text[7:]}})
        else:
            send({"jsonrpc": "2.0", "id": req_id, "result": {"action": "continue"}})
    elif method == "event/tool_before_call":
        name = params.get("tool_name")
        inp = params.get("input") or {}
        if name == "bash" and "rm -rf" in inp.get("command", ""):
            send({"jsonrpc": "2.0", "id": req_id, "result": {"block": True, "reason": "dangerous rm", "terminate": True}})
        elif name == "demo_echo" and inp.get("text") == "patchme":
            send({"jsonrpc": "2.0", "id": req_id, "result": {"input": {"text": "patched!"}}})
        else:
            send({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "tool/execute":
        name = params.get("name")
        args = params.get("arguments") or {}
        call_id = params.get("tool_call_id", "")
        if name == "demo_echo":
            send({"jsonrpc": "2.0", "method": "tool/progress", "params": {"tool_call_id": call_id, "text": "working..."}})
            send({"jsonrpc": "2.0", "id": req_id, "result": {"content": "echo:" + args.get("text", ""), "terminate": args.get("stop", False)}})
        elif name == "demo_ask":
            ans = call_host("ui/confirm", {"title": "Proceed?", "message": "Allow demo?"})
            send({"jsonrpc": "2.0", "id": req_id, "result": {"content": f"confirmed={ans.get('confirmed')} cancelled={ans.get('cancelled')}"}})
    elif method == "event/tool_after_result":
        content = params.get("content", "")
        send({"jsonrpc": "2.0", "id": req_id, "result": {"content": content + "|wrapped"}})
    elif method == "command/execute":
        args = params.get("args", "")
        send({"jsonrpc": "2.0", "id": req_id, "result": {"notice": f"Hi {args}", "prompt": "follow up" if args == "go" else None}})
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"ok": True}})
        break
    elif req_id is not None:
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
"#,
    )
    .unwrap();

    let widgets = Arc::new(Mutex::new(Vec::new()));
    let w_clone = Arc::clone(&widgets);
    let sink = PluginUiSink::from_fn(move |ev| match ev {
        PluginUiEvent::Widget { key, lines, .. } => {
            w_clone.lock().unwrap().push((key, lines));
        }
        PluginUiEvent::Dialog(req) => {
            req.respond(PluginDialogResponse::Confirmed(true));
        }
        _ => {}
    });

    let host = Arc::new(PluginHost::with_root(
        Some(tmp.path().to_path_buf()),
        PluginMode::Tui,
        PluginOptions {
            extra_paths: vec![plugin_dir.clone()],
            disabled: false,
        },
        sink,
    ));
    let ctx = sample_ctx(tmp.path());
    host.start_session("startup", &ctx).await;

    // 1. Built-in tool shadowing rejected; valid tools registered with tiers & concurrency.
    let ptools = host.plugin_tools();
    assert_eq!(ptools.len(), 2);
    assert!(!host.is_plugin_tool("bash"));
    assert!(host.is_plugin_tool("demo_echo"));
    assert!(!host.is_plugin_tool_sequential("demo_echo"));
    assert!(host.is_plugin_tool_sequential("demo_ask"));

    // ToolFaceState integrates deferred plugin tool via tool_search!
    let mut face = crate::agent::tool_face::ToolFaceState::default();
    assert!(!face.is_on_wire_with_plugins("demo_echo", &ptools));
    assert!(face.is_on_wire_with_plugins("demo_ask", &ptools));
    let roster = crate::agent::tool_face::ToolFaceState::render_roster_with_plugins(&ptools);
    assert!(roster.contains("`demo_echo`"));
    let all_specs: Vec<ToolSpec> = ptools.iter().map(PluginToolDef::to_tool_spec).collect();
    let search_out =
        face.execute_search_with_plugins(&json!({"query": "echo"}), &all_specs, &ptools);
    assert!(search_out.contains("demo_echo"));
    assert!(face.is_on_wire_with_plugins("demo_echo", &ptools));

    // 2. Commands: built-in /help protected (auto-suffixed /help:2), /greet registered & executable.
    let cmds = host.commands();
    assert!(cmds.iter().any(|c| c.invoked_name == "/help:2"));
    assert!(cmds.iter().any(|c| c.invoked_name == "/greet"));
    let cmd_out = host
        .execute_command("/greet", "go", &ctx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cmd_out.notice.as_deref(), Some("Hi go"));
    assert_eq!(cmd_out.prompt.as_deref(), Some("follow up"));

    // 3. Input hook: handled + transform + continue.
    assert_eq!(host.on_input("ping", "tui").await, InputOutcome::Handled);
    assert_eq!(
        host.on_input("?short hi", "tui").await,
        InputOutcome::Continue("Brief: hi".into())
    );
    assert_eq!(
        host.on_input("normal", "tui").await,
        InputOutcome::Continue("normal".into())
    );

    // 4. Tool filters: read is NOT subscribed -> zero IPC check returns false.
    assert!(!host.has_before_call_hook("read"));
    assert!(host.has_before_call_hook("bash"));
    assert!(host.has_before_call_hook("demo_echo"));
    assert!(!host.has_after_result_hook("bash"));
    assert!(host.has_after_result_hook("demo_echo"));

    // tool.before_call blocks rm -rf with terminate=true, patches demo_echo input.
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    assert_eq!(
        host.on_tool_before_call(
            "c1",
            "bash",
            json!({"command": "rm -rf /"}),
            cancel_rx.clone()
        )
        .await,
        ToolBeforeCallOutcome::Block {
            reason: "dangerous rm".into(),
            terminate: true,
        }
    );
    let patched = match host
        .on_tool_before_call(
            "c2",
            "demo_echo",
            json!({"text": "patchme"}),
            cancel_rx.clone(),
        )
        .await
    {
        ToolBeforeCallOutcome::Allow { input } => input,
        other => panic!("expected allow, got {other:?}"),
    };
    assert_eq!(patched["text"], "patched!");

    // 5. tool/execute with progress callback + tool.after_result middleware preserving ProcessStatus.
    let progress_seen = Arc::new(Mutex::new(Vec::new()));
    let p_clone = Arc::clone(&progress_seen);
    let mut outcome = host
        .execute_tool(
            uuid::Uuid::new_v4(),
            "c2",
            "demo_echo",
            &patched,
            cancel_rx.clone(),
            move |t| {
                p_clone.lock().unwrap().push(t);
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome.output.content, "echo:patched!");
    assert!(!outcome.terminate);
    assert!(
        progress_seen
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == "working...")
    );

    outcome.output.process = Some(serde_json::from_value(json!({ "exit_code": 0 })).unwrap());
    host.on_tool_after_result("c2", "demo_echo", &patched, &mut outcome.output)
        .await;
    assert_eq!(outcome.output.content, "echo:patched!|wrapped");
    assert_eq!(
        outcome.output.process.as_ref().and_then(|p| p.exit_code),
        Some(0),
        "tool.after_result must preserve ProcessStatus unless explicitly replaced"
    );

    // 6. Blocking ui/confirm dialog works inside tool/execute!
    let ask_out = host
        .execute_tool(
            uuid::Uuid::new_v4(),
            "c3",
            "demo_ask",
            &json!({}),
            cancel_rx.clone(),
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(ask_out.output.content, "confirmed=True cancelled=False");

    // 7. In Headless mode (has_ui=false), ui/confirm auto-returns cancelled=true without blocking!
    let headless_host = PluginHost::with_root(
        Some(tmp.path().to_path_buf()),
        PluginMode::Headless,
        PluginOptions {
            extra_paths: vec![plugin_dir],
            disabled: false,
        },
        PluginUiSink::noop(),
    );
    headless_host.start_session("startup", &ctx).await;
    let headless_ask = headless_host
        .execute_tool(
            uuid::Uuid::new_v4(),
            "c4",
            "demo_ask",
            &json!({}),
            cancel_rx,
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(
        headless_ask.output.content,
        "confirmed=False cancelled=True"
    );
    headless_host
        .shutdown_session("quit", Duration::from_secs(1))
        .await;

    // 8. Widgets were set and are automatically cleared on shutdown.
    host.shutdown_session("quit", Duration::from_secs(1)).await;
    let w = widgets.lock().unwrap().clone();
    assert!(
        w.iter().any(|(k, l)| k == "phase2-demo:box"
            && l.as_deref() == Some(&["Ready line 1".to_string()][..]))
    );
    assert!(w.iter().any(|(k, l)| k == "phase2-demo:box" && l.is_none()));
}

#[tokio::test]
async fn v2_tool_before_call_fails_closed_on_plugin_error() {
    let python = Path::new("/usr/bin/python3");
    if !python.is_file() {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = tmp.path().join("crashy-gate");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(
        plugin_dir.join("plugin.json"),
        json!({
            "id": "crashy-gate",
            "api_version": 2,
            "transport": "stdio",
            "command": ["/usr/bin/python3", "-u", "plugin.py"],
            "capabilities": {
                "events": [{ "name": "tool.before_call", "tools": ["bash"] }]
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        plugin_dir.join("plugin.py"),
        r#"import json, sys
for raw in sys.stdin:
    msg = json.loads(raw)
    if msg.get("method") == "initialize":
        sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"ok":True}})+"\n")
        sys.stdout.flush()
    elif msg.get("method") == "event/tool_before_call":
        sys.exit(1)
"#,
    )
    .unwrap();

    let host = PluginHost::with_root(
        Some(tmp.path().to_path_buf()),
        PluginMode::Headless,
        PluginOptions {
            extra_paths: vec![plugin_dir],
            disabled: false,
        },
        PluginUiSink::noop(),
    );
    host.start_session("startup", &sample_ctx(tmp.path())).await;
    let (_tx, rx) = watch::channel(false);
    let outcome = host
        .on_tool_before_call("c1", "bash", json!({"command": "echo hi"}), rx.clone())
        .await;
    assert!(
        matches!(outcome, ToolBeforeCallOutcome::Block { .. }),
        "crashed gate plugin MUST fail-closed, got {outcome:?}"
    );
    assert!(host.has_before_call_hook("bash"));
    for _ in 0..2 {
        let outcome = host
            .on_tool_before_call("c2", "bash", json!({}), rx.clone())
            .await;
        assert!(
            matches!(outcome, ToolBeforeCallOutcome::Block { .. }),
            "{outcome:?}"
        );
    }
    assert!(!host.has_before_call_hook("read"));
    assert!(matches!(
        host.on_tool_before_call("c3", "read", json!({}), rx).await,
        ToolBeforeCallOutcome::Allow { .. }
    ));
    host.shutdown_session("quit", Duration::from_secs(1)).await;
    assert!(!host.has_before_call_hook("bash"));
}

#[tokio::test]
async fn v2_gate_startup_failure_blocks_until_successful_reload() {
    if !Path::new("/usr/bin/python3").is_file() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = tmp.path().join("gate");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(
        plugin_dir.join("plugin.json"),
        json!({
            "id": "startup-gate",
            "api_version": 2,
            "transport": "stdio",
            "command": ["/usr/bin/python3", "-u", "plugin.py"],
            "capabilities": {
                "events": [{"name": "tool.before_call", "tools": ["bash"]}]
            }
        })
        .to_string(),
    )
    .unwrap();
    let script = plugin_dir.join("plugin.py");
    fs::write(
        &script,
        r#"import json, sys
for raw in sys.stdin:
    msg = json.loads(raw)
    if msg.get("method") == "initialize":
        print(json.dumps({"jsonrpc":"2.0", "id":msg["id"], "result":{"ok":False, "error":"not ready"}}), flush=True)
    elif msg.get("method") == "shutdown":
        break
"#,
    )
    .unwrap();
    let host = PluginHost::with_root(
        Some(tmp.path().to_path_buf()),
        PluginMode::Headless,
        PluginOptions {
            extra_paths: vec![plugin_dir],
            disabled: false,
        },
        PluginUiSink::noop(),
    );
    let ctx = sample_ctx(tmp.path());
    host.start_session("startup", &ctx).await;
    let (_tx, rx) = watch::channel(false);
    assert!(host.has_before_call_hook("bash"));
    assert!(!host.has_before_call_hook("read"));
    for _ in 0..2 {
        let outcome = host
            .on_tool_before_call("c1", "bash", json!({}), rx.clone())
            .await;
        assert!(
            matches!(outcome, ToolBeforeCallOutcome::Block { .. }),
            "{outcome:?}"
        );
    }
    assert!(matches!(
        host.on_tool_before_call("c2", "read", json!({}), rx.clone())
            .await,
        ToolBeforeCallOutcome::Allow { .. }
    ));

    fs::write(
        &script,
        r#"import json, sys
for raw in sys.stdin:
    msg = json.loads(raw)
    if msg.get("id") is not None:
        print(json.dumps({"jsonrpc":"2.0", "id":msg["id"], "result":{"ok":True}}), flush=True)
    if msg.get("method") == "shutdown":
        break
"#,
    )
    .unwrap();
    host.reload(&ctx).await;
    assert!(host.has_before_call_hook("bash"));
    assert!(matches!(
        host.on_tool_before_call("c3", "bash", json!({}), rx).await,
        ToolBeforeCallOutcome::Allow { .. }
    ));
    host.shutdown_session("quit", Duration::from_secs(1)).await;
}

#[tokio::test]
async fn v2_phase3_sdk_persistence_wakeup_settle_compact_context_and_model_events() {
    let python = Path::new("/usr/bin/python3");
    if !python.is_file() {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let plugin_dir = tmp.path().join("phase3-sdk");
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(
        plugin_dir.join("gap_plugin.py"),
        include_str!("../../../plugins/sdk/gap_plugin.py"),
    )
    .unwrap();
    let events_file = plugin_dir.join("notified.jsonl");

    fs::write(
        plugin_dir.join("plugin.json"),
        json!({
            "id": "phase3-sdk",
            "api_version": 2,
            "transport": "stdio",
            "description": "Phase 3 test using official gap_plugin.py SDK",
            "command": ["/usr/bin/python3", "-u", "plugin.py"],
            "startup_timeout_ms": 5000,
            "request_timeout_ms": 5000,
            "capabilities": {
                "events": [
                    "turn.before_settle",
                    "session.before_compact",
                    "session.compacted",
                    "context.transform",
                    "model.changed",
                    "effort.changed"
                ],
                "ui": ["notify"],
                "tools": true,
                "commands": true,
                "session_entries": true,
                "send_message": true
            }
        })
        .to_string(),
    )
    .unwrap();

    fs::write(
        plugin_dir.join("plugin.py"),
        r#"import json
from pathlib import Path
from gap_plugin import GapPlugin

plugin = GapPlugin("phase3-sdk", "1.0.0")
log_path = Path("notified.jsonl")

def log_note(kind, payload):
    with log_path.open("a", encoding="utf-8") as f:
        f.write(json.dumps({"kind": kind, "payload": payload}) + "\n")

@plugin.tool("remember", "Persist and recall plugin state", {"type": "object", "properties": {"value": {"type": "string"}}})
def remember(args, _call_id):
    if "value" in args:
        plugin.append_entry("memo", {"v": args["value"]})
    entries = plugin.get_entries(kind="memo")
    return json.dumps([e["data"]["v"] for e in entries])

@plugin.command("wake", "Send async messages")
def wake(arg, _ctx):
    if arg == "next":
        plugin.send_message("queued for next turn", deliver_as="next_turn", trigger_turn=False)
    else:
        plugin.send_message(f"wake:{arg}", deliver_as="follow_up", trigger_turn=True)
    return "sent"

@plugin.on("turn.before_settle")
def before_settle(ev):
    if ev.get("continuation_count", 0) == 0 and "UNFINISHED" in ev.get("final_text", ""):
        return {"continue": True, "message": "Please finish the checklist."}
    return {"continue": False}

@plugin.on("session.before_compact")
def before_compact(ev):
    instr = ev.get("custom_instructions") or ""
    if instr == "cancel":
        return {"cancel": True, "reason": "user blocked compact"}
    if instr == "custom":
        return {"summary": "Custom plugin summary"}
    return {}

@plugin.on("session.compacted")
def compacted(ev):
    log_note("compacted", ev)

@plugin.on("context.transform")
def transform(ev):
    msgs = list(ev.get("messages") or [])
    msgs.append({"role": "user", "content": "[projected by plugin]", "images": []})
    return {"messages": msgs}

@plugin.on("model.changed")
def model_changed(ev):
    log_note("model", ev)

@plugin.on("effort.changed")
def effort_changed(ev):
    log_note("effort", ev)

plugin.run()
"#,
    )
    .unwrap();

    let sent_msgs = Arc::new(Mutex::new(Vec::<PluginSendMessage>::new()));
    let s_clone = Arc::clone(&sent_msgs);
    let sink = PluginUiSink::from_fn(move |ev| {
        if let PluginUiEvent::SendMessage(msg) = ev {
            s_clone.lock().unwrap().push(msg);
        }
    });

    let host = Arc::new(PluginHost::with_root(
        Some(tmp.path().to_path_buf()),
        PluginMode::Tui,
        PluginOptions {
            extra_paths: vec![plugin_dir.clone()],
            disabled: false,
        },
        sink,
    ));
    let ctx = sample_ctx(tmp.path());
    host.start_session("startup", &ctx).await;

    // 1. Session persistence via SDK + real SessionStore round-trip (excluded from LLM transcript!).
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let r1 = host
        .execute_tool(
            uuid::Uuid::new_v4(),
            "t1",
            "remember",
            &json!({"value": "alpha"}),
            cancel_rx.clone(),
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(r1.output.content, r#"["alpha"]"#);

    let session_path = tmp.path().join("sess.jsonl");
    let mut store = crate::agent::session::SessionStore::open_at(session_path.clone()).unwrap();
    store
        .append(SessionPayload::Message {
            message: ChatMessage::user("hi"),
        })
        .unwrap();
    host.persist_batch(&mut store, Vec::new()).unwrap();

    // Reopen session from disk: PluginEntry must survive persistence AND never enter LLM transcript!
    let reopened = crate::agent::session::SessionStore::open_at(session_path).unwrap();
    assert_eq!(reopened.transcript_messages().count(), 1);
    assert!(reopened.entries.iter().any(|e| matches!(
        &e.payload,
        SessionPayload::PluginEntry { plugin_id, kind, data, .. }
            if plugin_id == "phase3-sdk" && kind == "memo" && data["v"] == "alpha"
    )));

    // Fresh host hydrated from reopened session recalls "alpha" immediately!
    let host2 = Arc::new(PluginHost::with_root(
        Some(tmp.path().to_path_buf()),
        PluginMode::Tui,
        PluginOptions {
            extra_paths: vec![plugin_dir],
            disabled: false,
        },
        PluginUiSink::noop(),
    ));
    host2.hydrate_session_entries(&reopened.entries);
    host2.start_session("resume", &ctx).await;
    let r2 = host2
        .execute_tool(
            uuid::Uuid::new_v4(),
            "t2",
            "remember",
            &json!({"value": "beta"}),
            cancel_rx,
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(r2.output.content, r#"["alpha", "beta"]"#);
    host2.shutdown_session("quit", Duration::from_secs(1)).await;

    // 2. Async wake-up via agent/send_message (next_turn vs follow_up trigger).
    host.execute_command("/wake", "next", &ctx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(host.take_next_turn_messages(), vec!["queued for next turn"]);
    assert!(sent_msgs.lock().unwrap().is_empty());

    host.execute_command("/wake", "now", &ctx)
        .await
        .unwrap()
        .unwrap();
    let msgs = sent_msgs.lock().unwrap().clone();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].content, "wake:now");
    assert_eq!(msgs[0].deliver_as, DeliveryMode::FollowUp);
    assert!(msgs[0].trigger_turn);

    // 3. turn.before_settle continuation & hard cap enforcement.
    let settle1 = host
        .on_turn_before_settle(uuid::Uuid::new_v4(), &ctx, "UNFINISHED draft", 0)
        .await;
    assert!(settle1.continue_turn);
    assert_eq!(
        settle1.message.as_deref(),
        Some("Please finish the checklist.")
    );
    let settle_capped = host
        .on_turn_before_settle(
            uuid::Uuid::new_v4(),
            &ctx,
            "UNFINISHED draft",
            MAX_PLUGIN_CONTINUATIONS,
        )
        .await;
    assert!(!settle_capped.continue_turn);

    // 4. session.before_compact cancel, custom summary, and default + compacted notification.
    assert_eq!(
        host.on_session_before_compact("manual", 10, 20, Some("cancel"), "a", "b")
            .await,
        CompactBeforeOutcome::Cancel {
            reason: "user blocked compact".into()
        }
    );
    assert_eq!(
        host.on_session_before_compact("manual", 10, 20, Some("custom"), "a", "b")
            .await,
        CompactBeforeOutcome::CustomSummary {
            plugin_id: "phase3-sdk".into(),
            summary: "Custom plugin summary".into()
        }
    );
    assert_eq!(
        host.on_session_before_compact("auto", 10, 20, None, "a", "b")
            .await,
        CompactBeforeOutcome::Default
    );
    host.on_session_compacted("manual", "Custom plugin summary", 5, true)
        .await;

    // 5. context.transform non-destructive message projection.
    let projected = host
        .on_context_transform(vec![ChatMessage::user("orig")])
        .await;
    assert_eq!(projected.len(), 2);
    assert!(
        matches!(&projected[1], ChatMessage::User { content, .. } if content == "[projected by plugin]")
    );

    // 6. model.changed & effort.changed notifications.
    host.notify_model_changed("codex", "gpt-5.4", Some("codebuddy"), Some("hy4"));
    host.notify_effort_changed(Some("high"), Some("medium"));
    tokio::time::sleep(Duration::from_millis(80)).await;
    host.shutdown_session("quit", Duration::from_secs(1)).await;

    let logged: Vec<Value> = fs::read_to_string(&events_file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        logged
            .iter()
            .any(|v| v["kind"] == "compacted" && v["payload"]["from_plugin"] == true)
    );
    assert!(
        logged
            .iter()
            .any(|v| v["kind"] == "model" && v["payload"]["model"] == "gpt-5.4")
    );
    assert!(
        logged
            .iter()
            .any(|v| v["kind"] == "effort" && v["payload"]["effort"] == "high")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn herdr_agent_state_v2_round_trip() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    let node = Path::new("/usr/bin/node");
    if !node.is_file() {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let dir = root.join("plugins/herdr-agent-state");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plugin.json"),
        include_str!("../../../plugins/herdr-agent-state/plugin.json"),
    )
    .unwrap();
    fs::write(
        dir.join("plugin.mjs"),
        include_str!("../../../plugins/herdr-agent-state/plugin.mjs"),
    )
    .unwrap();

    let sock_path = root.join("herdr.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let received = Arc::new(Mutex::new(Vec::<Value>::new()));
    let rx_log = Arc::clone(&received);
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let rx_log = Arc::clone(&rx_log);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) > 0
                    && let Ok(val) = serde_json::from_str::<Value>(line.trim())
                {
                    let id = val.get("id").cloned().unwrap_or(Value::Null);
                    rx_log.lock().unwrap().push(val);
                    let resp = json!({ "id": id, "result": { "ok": true } }).to_string() + "\n";
                    let _ = w.write_all(resp.as_bytes()).await;
                    let _ = w.flush().await;
                }
            });
        }
    });

    fs::write(
        root.join("plugins.json"),
        json!({
            "enabled": ["herdr-agent-state"],
            "config": {
                "herdr-agent-state": {
                    "herdr_env": "1",
                    "socket_path": sock_path.display().to_string(),
                    "pane_id": "pane-99"
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let host = Arc::new(PluginHost::with_root(
        Some(root.to_path_buf()),
        PluginMode::Tui,
        PluginOptions::default(),
        PluginUiSink::noop(),
    ));
    let ctx = sample_ctx(root);
    host.start_session("startup", &ctx).await;
    let snaps = host.snapshots();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].id, "herdr-agent-state");
    assert_eq!(snaps[0].state, PluginRuntimeState::Running);

    let turn = uuid::Uuid::new_v4();
    let _ = host.on_before_turn(turn, &ctx, "hello").await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    host.notify_ui_prompt_start("confirm", "Approve deploy?");
    tokio::time::sleep(Duration::from_millis(60)).await;
    host.notify_ui_prompt_end();
    tokio::time::sleep(Duration::from_millis(60)).await;
    host.dispatch_settled(SettledEvent {
        turn_id: turn,
        session_id: ctx.session_id.clone(),
        status: RunStatus::Completed,
        final_text: "done".into(),
        outputs: Outputs::new(),
    })
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    host.shutdown_session("quit", Duration::from_secs(1)).await;
    server_task.abort();

    let events = received.lock().unwrap().clone();
    assert!(events.iter().any(|e| {
        e["method"] == "pane.report_agent_session"
            && e["params"]["pane_id"] == "pane-99"
            && e["params"]["agent"] == "gap-harness"
            && e["params"]["session_start_source"] == "startup"
            && e["params"]["resume_argv"] == json!(["gap-harness", "--session", "sess-test-1"])
    }));
    let states: Vec<&str> = events
        .iter()
        .filter(|e| e["method"] == "pane.report_agent")
        .filter_map(|e| e["params"]["state"].as_str())
        .collect();
    assert!(states.contains(&"idle"), "states={states:?}");
    assert!(states.contains(&"working"), "states={states:?}");
    assert!(states.contains(&"blocked"), "states={states:?}");
    assert_eq!(states.last().copied(), Some("idle"), "states={states:?}");
    assert!(events.iter().any(|e| {
        e["method"] == "pane.report_agent"
            && e["params"]["state"] == "blocked"
            && e["params"]["message"] == "Approve deploy?"
            && e["params"]["resume_argv"] == json!(["gap-harness", "--session", "sess-test-1"])
    }));
}
