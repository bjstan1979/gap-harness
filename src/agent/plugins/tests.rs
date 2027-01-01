use super::*;

fn sample_ctx(dir: &Path) -> SessionContext {
    SessionContext {
        cwd: dir.to_path_buf(),
        session_id: "sess-test-1".into(),
        session_file: dir.join("sess-test-1.jsonl"),
        model: "test-model".into(),
        provider: "codex".into(),
    }
}

fn fixture_v1() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("plugins/agent-speech-bridge");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plugin.json"),
        include_str!("../../../plugins/agent-speech-bridge/plugin.json"),
    )
    .unwrap();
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
    assert!(notices.lock().unwrap().iter().any(|m| m.contains("broken-a")));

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
        include_str!("../../../plugins/agent-speech-bridge/plugin.json")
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
    assert_eq!(chunk2, "\n<gap-speech>example</gap-speech>\nContinuing answer ");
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
    assert!(recorded.iter().any(|v| {
        v["method"] == "event/session_start" && v["params"]["reason"] == "reload"
    }));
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
#[ignore = "requires Python from the sample manifest; mocks playback"]
async fn plugin_process_round_trip() {
    let tmp = fixture_v1();
    let root = tmp.path();
    let dir = root.join("plugins/agent-speech-bridge");
    fs::write(
        dir.join("adapter.py"),
        include_str!("../../../plugins/agent-speech-bridge/plugin.py"),
    )
    .unwrap();
    fs::write(
        dir.join("plugin.py"),
        r#"import subprocess, runpy, json, sys, io
from pathlib import Path
payload = json.load(sys.stdin)
assert payload['output'] == {'speech':'完成。'}
sys.stdin = io.StringIO(json.dumps(payload))
def fake(args, **kwargs):
    assert args[-6:] == ['speak','--stdin','--title','gap-harness','--client','gap-harness']
    Path('received').write_bytes(kwargs['input'])
    return subprocess.CompletedProcess(args,0,b'{"ok":true}')
subprocess.run = fake
runpy.run_path('adapter.py',run_name='__main__')
"#,
    )
    .unwrap();

    let host = PluginHost::with_root(
        Some(root.to_path_buf()),
        PluginMode::Tui,
        PluginOptions::default(),
        PluginUiSink::from_fn(|ev| {
            if let PluginUiEvent::Notify { message, .. } = ev {
                panic!("{message}");
            }
        }),
    );
    let ctx = sample_ctx(root);
    host.start_session("startup", &ctx).await;
    let turn = uuid::Uuid::new_v4();
    host.dispatch_settled(SettledEvent {
        turn_id: turn,
        session_id: ctx.session_id.clone(),
        status: RunStatus::Completed,
        final_text: "ok".into(),
        outputs: Outputs::new(),
    })
    .await;
    assert!(!dir.join("received").exists());
    let outputs = Outputs::from([
        ("speech".into(), "完成。".into()),
        ("other".into(), "private".into()),
    ]);
    host.dispatch_settled(SettledEvent {
        turn_id: turn,
        session_id: ctx.session_id,
        status: RunStatus::Completed,
        final_text: "ok".into(),
        outputs,
    })
    .await;
    assert_eq!(fs::read_to_string(dir.join("received")).unwrap(), "完成。");
}
