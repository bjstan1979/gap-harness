"""Run after cargo build --release. Uses a private tmux server and synthetic sessions."""
import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shlex
import shutil
import struct
import subprocess
import tempfile
import threading
import time
import zlib

EXE = Path(os.getenv("GAP_TEST_EXE", Path(__file__).resolve().parents[1] / "target/release/gap-harness")).resolve()


def message(text):
    return dict(type="message", message=dict(role="user", content=text))


def make_1x1_png():
    def chunk(tag, data):
        return (
            struct.pack(">I", len(data))
            + tag
            + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
        )
    ihdr = struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0)
    idat = zlib.compress(b"\x00\xff\x00\x00")
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")


def make_fake_codex_auth(home: Path):
    payload = base64.urlsafe_b64encode(
        json.dumps({"https://api.openai.com/auth": {"chatgpt_account_id": "acct_test"}}).encode()
    ).decode().rstrip("=")
    jwt = f"hdr.{payload}.sig"
    auth_dir = home / ".gap-harness"
    auth_dir.mkdir(parents=True, exist_ok=True)
    (auth_dir / "auth.json").write_text(json.dumps({
        "openai-codex": {
            "type": "oauth",
            "access": jwt,
            "refresh": "r",
            "expires": 9_999_999_999_999,
        }
    }))


def seed(folder, name, *entries):
    folder.mkdir(parents=True, exist_ok=True)
    path = folder / (name + ".jsonl")
    path.write_text("".join(json.dumps({"id": f"e_{i}", "timestamp": "now", **row}) + "\n"
                            for i, row in enumerate(entries, 1)))
    return path


def audit(root):
    a, b = root / "ab-c", root / "ab_c"
    a.mkdir()
    b.mkdir()
    sessions = root / ".gap-harness/sessions"
    legacy = sessions / "".join(c if c.isalnum() else "_" for c in str(a)).strip("_")
    demo = seed(legacy, "demo", message("OLD_INPUT"))
    seed(legacy, "summary", message("ORIGINAL"),
         dict(type="compaction", summary="INTERNAL", kept_from_index=1, source_map="e_1"),
         message("RECENT"),
         dict(type="message", message=dict(role="harness", content="<channels>HIDDEN_FRAME</channels>")))

    seed(legacy, "pinned", message("EARLIER"),
         dict(type="message", timestamp="2026-12-22T07:30:05+00:00",
              message=dict(role="user", content="最近请求\n第二行")),
         dict(type="message", message=dict(role="assistant", content="answer\n" * 80)))

    def tm(*args):
        return subprocess.check_output(["tmux", "-S", str(root / "socket"), *args], text=True)

    def screen(expect, target="main"):
        for _ in range(60):
            text = tm("capture-pane", "-t", target, "-p")
            if expect in text.replace("\n", ""):
                return text
            time.sleep(.05)
        raise AssertionError((expect, text))

    def send(*keys, target="main"):
        tm("send-keys", "-t", target, *keys)
        time.sleep(.15)

    def start(wd, sid, target="main", options=()):
        if target == "main":
            tm("kill-session", "-t", "main")
        cmd = [str(EXE), "--session", sid] if sid else [str(EXE), "-c"]
        tm("new-session", "-d", "-s", target, "-c", str(wd), "-x", "120", "-y", "30",
           shlex.join([*cmd, *options]))
        screen("READY", target)

    # Keep the server alive between tests. No inherited user session directories.
    tm("new-session", "-d", "-s", "anchor", "sleep 120")
    tm("set-environment", "-g", "HOME", str(root))
    # The preview checks below inspect RGB escapes even on monochrome CI hosts.
    tm("set-environment", "-gu", "NO_COLOR")
    tm("new-session", "-d", "-s", "main", "sleep 120")
    try:
        config = root / ".gap-harness/default-model.json"
        start(a, "picker", options=("-P", "codex"))
        send("/model", "Enter")
        screen("Ctrl+S default")
        send("5.3", "C-s")
        screen("Default model set to codex/gpt-5.3-codex-spark")
        saved = json.loads(config.read_text())
        assert (saved["provider"], saved["id"]) == ("codex", "gpt-5.3-codex-spark")
        send("/model", "Enter")
        view = screen("gpt-5.3-codex-spark")
        assert any("gpt-5.3-codex-spark" in row and "default" in row for row in view.splitlines()), view
        send("Enter")
        screen("Switched model to codex/gpt-6.3-astra")
        send("/compact-model", "Enter")
        screen("Compaction model ·")
        send("C-s")
        assert "Compaction model ·" in screen("Compaction model ·")
        assert json.loads(config.read_text()) == saved
        start(b, "restart")
        screen("codex/gpt-5.3-codex-spark")
        start(b, "override", options=("-m", "gpt-6.2-sol"))
        screen("codex/gpt-6.2-sol")
        start(b, "provider", options=("-P", "codebuddy"))
        assert "gpt-5.3-codex-spark" not in screen("codebuddy/")
        assert json.loads(config.read_text()) == saved
        print("PASS filtered Ctrl+S, Enter, compaction isolation, restart and overrides")

        theme_cfg = root / ".gap-harness/theme.json"
        start(a, "themed")
        send("/theme", "Enter")
        picker = screen("System Default")
        for label in ("System Default", "Tokyo Night", "Vesper", "Gruvbox Dark"):
            assert label in picker
        # Live preview on Down (Tokyo Night), then Esc cancels back to System Default without writing theme.json
        send("Down")
        ansi_preview = tm("capture-pane", "-t", "main", "-e", "-p")
        assert "48;2;23;27;36" in ansi_preview
        send("Down")
        screen("/theme vesper")
        assert "48;2;32;34;37" in tm("capture-pane", "-t", "main", "-e", "-p")
        send("Escape")
        ansi_reverted = tm("capture-pane", "-t", "main", "-e", "-p")
        assert "48;2;32;34;37" not in ansi_reverted and not theme_cfg.exists()
        # Select Gruvbox Dark via picker (3x Down) and confirm persistence across restart
        send("/theme", "Enter")
        screen("Gruvbox Dark")
        send("Down", "Down", "Down", "Enter")
        screen("Theme set to Gruvbox Dark (gruvbox-dark)")
        assert json.loads(theme_cfg.read_text()) == {"theme": "gruvbox-dark"}
        start(b, "theme-restart")
        assert "Gruvbox Dark" in screen("READY")
        assert "48;2;36;34;31" in tm("capture-pane", "-t", "main", "-e", "-p")
        # Direct slug switch back to System Default
        send("/theme system", "Enter")
        screen("Theme set to System Default (system)")
        assert json.loads(theme_cfg.read_text()) == {"theme": "system"}
        assert "48;2;36;34;31" not in tm("capture-pane", "-t", "main", "-e", "-p")
        print("PASS /theme live preview, Esc cancel, persistence and system default")

        start(a, "pinned")
        view = screen("最近请求 第二行")
        top = view.splitlines()[0]
        assert "gap-harness" not in top and ":" in top
        assert "最近请求 第二行" in top and str(a) in view.splitlines()[-2]
        send("PageUp")
        assert screen("Back to bottom").splitlines()[0] == top
        tm("resize-window", "-t", "main", "-x", "36", "-y", "20")
        view = screen("Back to bottom")
        assert str(a) in view.splitlines()[-2]
        assert "最近请求" in view.splitlines()[0]
        print("PASS fixed last request and absolute HUD path on wide and narrow screens")

        start(a, "demo")
        screen("OLD_INPUT")
        send("/new", "Enter")
        send("Up")
        assert "OLD_INPUT" not in screen("Started a fresh session")
        start(a, "summary")
        send("Up", "Up")
        view = screen("Compacted session summary")
        assert "HIDDEN_FRAME" not in view
        assert "RECENT" in view.splitlines()[0]
        assert "RECENT" in view.split("╭ Message")[-1] and view.count("INTERNAL") == 1
        print("PASS new session and compaction history")

        start(a, "worker")
        send("!echo local", "Enter")
        screen("local")
        start(a, None)
        top = screen("READY").splitlines()[0]
        assert "gap-harness" not in top and "#worker" not in top
        send("/session", "Enter")
        screen("ID:         worker")
        start(b, None)
        send("/resume", "Enter")
        view = screen("Current Workspace")
        assert "No sessions here" in view and "OLD_INPUT" not in view
        send("Tab")
        view = screen("All Workspaces")
        assert "OLD_INPUT" in view and str(a) in view
        send("Tab")
        assert "OLD_INPUT" not in screen("Current Workspace")
        send("Tab", "OLD_INPUT", "Enter")
        screen("Resumed session")
        send("/session", "Enter")
        assert str(a) in screen("Workspace:").split("Workspace:")[-1].splitlines()[0]
        send("!echo foreignmark", "Enter")
        screen("foreignmark")
        assert "foreignmark" in demo.read_text()
        print("PASS workspace isolation, empty picker, Tab, source and cross-folder restoration")

        # Create an exact ID in B and a longer matching ID in A.
        start(b, "exact")
        send("!echo other", "Enter")
        screen("other")
        screen("READY")
        # Session IDs can repeat across workspaces. Only the open file is current.
        seed(legacy, "exact", message("OTHER_WORKSPACE"))
        send("/resume", "Enter")
        screen("Current Workspace")
        send("Tab", "exact")
        view = screen("OTHER_WORKSPACE")
        assert view.count("●exact") == 1, view
        assert str(b) in next(row for row in view.splitlines() if "●exact" in row)
        send("Escape")
        (legacy / "exact.jsonl").unlink()
        print("PASS current session marker for identical IDs across workspaces")

        send("/resume", "Enter")
        screen("1 msgs, 0 ckts")
        send("Delete")
        screen("Cannot delete the current session")
        send("Escape")

        doomed = seed(legacy, "delete-me", message("DELETE_TARGET"))
        send("/resume", "Enter")
        send("Tab", "DELETE_TARGET")
        screen("delete-m")
        send("Delete")
        armed = screen("Del again: permanently delete delete-me")
        assert "All Workspaces" in armed and "DELETE_TARGET" in armed
        assert doomed.exists()
        send("Escape")
        screen("delete-m")
        assert doomed.exists()
        send("Delete")
        screen("Del again: permanently delete delete-me")
        send("Delete")
        view = screen("Session history deleted")
        assert not doomed.exists() and "No matching sessions found" in view
        send("Escape")
        print("PASS current session protection, deletion confirmation, cancel and cross-workspace deletion")

        start(a, "exactlong")
        send("!echo local", "Enter")
        screen("local")
        start(a, "exact")
        send("/session", "Enter")
        assert str(b) in screen("Workspace:").split("Workspace:")[-1].splitlines()[0]
        send("/resume exa", "Enter")
        screen("Ambiguous session")
        b.rename(root / "moved")
        start(a, "worker")
        send("/resume exact", "Enter")
        screen("Session workspace unavailable")
        send("/session", "Enter")
        screen("ID:         worker")
        (root / "moved").rename(b)
        print("PASS exact ID priority, ambiguous prefixes and missing workspace")

        start(a, "demo")
        start(a, "demo", "second")
        send("!echo alpha", "Enter")
        screen("alpha")
        send("!echo beta", "Enter", target="second")
        screen("another writer", "second")
        tm("kill-session", "-t", "second")
        assert "beta" not in demo.read_text()
        print("PASS concurrent writers")

        for name, rows in [("tail", b'{"broken"'), ("middle", b'invalid\n{}\n')]:
            f = seed(legacy, name, message("VALID"))
            data = f.read_bytes() + rows
            f.write_bytes(data)
            send("/resume " + name, "Enter")
            screen(name + ".jsonl:2")
            assert f.read_bytes() == data
        print("PASS damaged records rejected without modification")

        def git(*args):
            subprocess.check_call(["git", "-C", str(a), *args])

        git("init", "-q", "-b", "before")
        git("-c", "user.name=Test", "-c", "user.email=a@example.org", "-c",
            "core.hooksPath=/dev/null", "commit", "-qm", "init", "--allow-empty")
        screen("(before)")
        git("branch", "-m", "after")
        screen("(after)")
        send("/session", "Enter")
        assert "(after)" in screen("Workspace:").split("Workspace:")[-1].splitlines()[0]
        tm("resize-window", "-t", "main", "-x", "80", "-y", "14")
        send("/hotkeys", "Enter")
        send("PageDown", "PageDown", "PageDown")
        screen("Ctrl+T / O")
        print("PASS idle HUD refresh and short-terminal hotkeys")

        # E2E: Alt+M immediate queued message steering (mid-stream) + multimodal read image
        make_fake_codex_auth(root)
        sample_png = a / "pic.png"
        sample_png.write_bytes(make_1x1_png())
        turn1_started = threading.Event()
        turn1_release = threading.Event()
        seen_bodies = []

        class MockCodexHandler(BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                pass

            def do_POST(self):
                n = int(self.headers.get("Content-Length", "0"))
                body = json.loads(self.rfile.read(n).decode())
                seen_bodies.append(body)
                inp = body.get("input", [])
                texts = []
                for item in inp:
                    if item.get("role") == "user":
                        for c in item.get("content", []):
                            if c.get("type") == "input_text":
                                texts.append(c.get("text", ""))
                last_user = texts[-1] if texts else ""
                has_tool_img = any(
                    item.get("type") == "function_call_output"
                    and isinstance(item.get("output"), list)
                    and any(p.get("type") == "input_image" and p.get("image_url", "").startswith("data:image/png;base64,")
                            for p in item.get("output", []))
                    for item in inp
                )
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()

                def emit(obj):
                    self.wfile.write(f"data: {json.dumps(obj)}\n\n".encode())
                    self.wfile.flush()

                if "CHECK_VALIDITY" in texts:
                    steps = [
                        ("write", {"path": "validity.test.js", "content": "// initial\n"}),
                        ("bash", {"command": "node --test validity.test.js"}),
                        ("edit", {"path": "validity.test.js", "edits": [{"oldText": "initial", "newText": "edited"}]}),
                        ("bash", {"command": "node --test validity.test.js"}),
                        ("bash", {"command": "printf '// shell-edited\\n' > validity.test.js"}),
                        ("bash", {"command": "node --test validity.test.js"}),
                    ]
                    count = sum(i.get("type") in ("function_call_output", "custom_tool_call_output")
                                and i.get("call_id", "").startswith("call_valid_") for i in inp)
                    if count < len(steps):
                        name, args = steps[count]
                        item = {"name": name, "call_id": f"call_valid_{count}"}
                        if name == "write":
                            item.update(type="custom_tool_call", status="completed", id="ctc_valid_0",
                                        input=f"*** File: {args['path']}\n{args['content']}")
                        else:
                            item.update(type="function_call", id=f"fc_valid_{count}", arguments=json.dumps(args))
                        emit({"type": "response.output_item.done", "item": item})
                    else:
                        emit({"type": "response.output_text.delta", "delta": "VALIDITY_CAPTURED"})
                    emit({"type": "response.completed", "response": {}})
                elif last_user == "HOLD_TURN_1":
                    emit({"type": "response.output_text.delta", "delta": "working..."})
                    turn1_started.set()
                    # Block until test finishes or client disconnects due to Alt+M steering
                    turn1_release.wait(timeout=15)
                    try:
                        emit({"type": "response.completed", "response": {}})
                    except BrokenPipeError:
                        pass
                elif last_user == "URGENT_STEER":
                    emit({"type": "response.output_text.delta", "delta": "STEERED_REPLY_OK"})
                    emit({"type": "response.completed", "response": {}})
                elif last_user == "LONG_BASH" and not any(
                    item.get("type") == "function_call_output" and item.get("call_id") == "call_sleep_1"
                    for item in inp
                ):
                    emit({
                        "type": "response.output_item.done",
                        "item": {
                            "type": "function_call",
                            "id": "fc_sleep",
                            "call_id": "call_sleep_1",
                            "name": "bash",
                            "arguments": json.dumps({"command": "sleep 30", "timeout": 30}),
                        },
                    })
                    emit({"type": "response.completed", "response": {}})
                elif last_user == "AFTER_ABORT":
                    # Verify session has no dangling function_call without matching function_call_output
                    call_ids = {i.get("call_id") for i in inp if i.get("type") == "function_call"}
                    out_ids = {i.get("call_id") for i in inp if i.get("type") == "function_call_output"}
                    assert call_ids <= out_ids, f"dangling tool calls: {call_ids - out_ids}"
                    emit({"type": "response.output_text.delta", "delta": "RECOVERED_AFTER_ESC_OK"})
                    emit({"type": "response.completed", "response": {}})
                elif last_user == "INSPECT_PIC" and not has_tool_img:
                    emit({
                        "type": "response.output_item.done",
                        "item": {
                            "type": "function_call",
                            "id": "fc_1",
                            "call_id": "call_pic_1",
                            "name": "read",
                            "arguments": json.dumps({"path": "pic.png"}),
                        },
                    })
                    emit({"type": "response.completed", "response": {}})
                elif has_tool_img:
                    emit({"type": "response.output_text.delta", "delta": "VISION_READ_OK"})
                    emit({"type": "response.completed", "response": {}})
                else:
                    emit({"type": "response.output_text.delta", "delta": "OK"})
                    emit({"type": "response.completed", "response": {}})

        server = ThreadingHTTPServer(("127.0.0.1", 0), MockCodexHandler)
        port = server.server_address[1]
        t = threading.Thread(target=server.serve_forever, daemon=True)
        t.start()
        try:
            tm("set-environment", "-g", "CODEX_BASE_URL", f"http://127.0.0.1:{port}")
            if shutil.which("node"):
                start(a, "validity", options=("-P", "codex"))
                before = len(seen_bodies)
                send("CHECK_VALIDITY", "Enter")
                screen("VALIDITY_CAPTURED")
                status = [str(body["input"][-1]) for body in seen_bodies[before:]]
                assert '"verification":"passed"' in status[-5], status
                assert "[evidence]" not in status[-4], status
                assert '"verification":"passed"' in status[-3], status
                assert "Stale (explicit input changed: validity.test.js)" in status[-2], status
                assert '"verification":"passed"' in status[-1], status
                print("PASS live evidence reports a passing check, quiet direct edit, shell invalidation and exact rerun")
            start(a, "steer-vision", options=("-P", "codex"))
            send("HOLD_TURN_1", "Enter")
            assert turn1_started.wait(timeout=5), "turn 1 never started"
            screen("working...")
            # With no subagents, F3 must leave the active turn alone.
            send("F3")
            assert "Turn stopped." not in screen("working...")
            # Queue a message while Turn 1 is still blocked mid-stream
            send("URGENT_STEER", "Enter")
            screen("Queue (1)")
            # Press Alt+M to send the queued message IMMEDIATELY without waiting for Turn 1
            send("M-m")
            view = screen("STEERED_REPLY_OK")
            assert "URGENT_STEER" in view.splitlines()[0]
            assert not turn1_release.is_set()
            turn1_release.set()

            # Now test multimodal image reading via read tool -> input_image payload
            send("INSPECT_PIC", "Enter")
            screen("VISION_READ_OK")
            assert any(
                item.get("type") == "function_call_output"
                and isinstance(item.get("output"), list)
                and any(p.get("type") == "input_image" for p in item.get("output", []))
                for b in seen_bodies
                for item in b.get("input", [])
            )
            # Test Esc kills a long-running bash tool immediately (< 2s) and next turn succeeds cleanly
            send("LONG_BASH", "Enter")
            screen("TOOL:bash")
            t0 = time.monotonic()
            send("Escape")
            screen("Turn stopped.")
            elapsed = time.monotonic() - t0
            assert elapsed < 3.0, f"Esc abort during bash took {elapsed:.2f}s"
            send("AFTER_ABORT", "Enter")
            screen("RECOVERED_AFTER_ESC_OK")
            print("PASS Alt+M immediate steering, Esc bash process-tree abort, and multimodal read image")
        finally:
            turn1_release.set()
            server.shutdown()
            server.server_close()
    finally:
        tm("kill-server")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        for key in list(os.environ):
            if key.startswith(("GAP_", "CODEBUDDY_", "CODEX_", "PI_")):
                del os.environ[key]
        os.environ["HOME"] = tmp
        audit(Path(tmp))
