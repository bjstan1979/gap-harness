"""Gap Harness Plugin v2 (stdio JSON-RPC 2.0) for the listen-hotkey speech tray.

Self-contained zero-dependency Python 3 runtime (compatible with `python -I`).
One completed turn with a valid `<gap-speech>` trailer -> one queued report.
No automatic retry or tray startup.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys
from typing import Any

VERSION = "2.0.0"
MAX_SPEECH_CHARS = 400
DEFAULT_TITLE = "gap-harness"
DEFAULT_CLIENT = "gap-harness"


def send(obj: dict[str, Any]) -> None:
    raw = json.dumps(obj, ensure_ascii=False) + "\n"
    sys.stdout.write(raw)
    sys.stdout.flush()


def log(msg: str) -> None:
    sys.stderr.write(f"[agent-speech-bridge] {msg}\n")
    sys.stderr.flush()


def notify(message: str, level: str = "info") -> None:
    send({"jsonrpc": "2.0", "method": "ui/notify", "params": {"level": level, "message": message}})


def set_status(key: str, text: str | None) -> None:
    send({"jsonrpc": "2.0", "method": "ui/status", "params": {"key": key, "text": text}})


class SpeechBridge:
    def __init__(self) -> None:
        self.muted = False
        self.title = DEFAULT_TITLE
        self.client = DEFAULT_CLIENT
        self.bridge_override: str | None = None
        self.windows_user: str | None = None
        self.last_text: str | None = None
        self.last_message_id: str | None = None

    def configure(self, cfg: dict[str, Any]) -> None:
        self.muted = bool(cfg.get("muted", False))
        title = str(cfg.get("title") or "").strip()
        if title:
            self.title = title[:64]
        client = str(cfg.get("client") or "").strip()
        if client:
            self.client = client[:64]
        bridge = cfg.get("bridge")
        self.bridge_override = str(bridge).strip() if isinstance(bridge, str) and bridge.strip() else None
        win_user = cfg.get("windows_user")
        self.windows_user = str(win_user).strip() if isinstance(win_user, str) and win_user.strip() else None

    def bridge_cmd(self) -> list[str]:
        override = self.bridge_override or os.getenv("GAP_SPEECH_BRIDGE")
        if override:
            path = Path(override)
            if not path.is_absolute():
                raise ValueError("Expected an absolute bridge path")
            if path.suffix.lower() == ".py":
                return [sys.executable, "-X", "utf8", str(path)]
            return [str(path)]
        if os.name == "nt":
            home = Path(os.environ["USERPROFILE"])
            cli = home / "Tools/listen-hotkey/dist/listen_cli.py"
            return [sys.executable, "-X", "utf8", str(cli)]
        user = self.windows_user or os.getenv("GAP_SPEECH_WINDOWS_USER", "Administrator")
        python = f"/mnt/c/Users/{user}/AppData/Local/Programs/Python/Python311/python.exe"
        cli = rf"C:\Users\{user}\Tools\listen-hotkey\dist\listen_cli.py"
        return [python, "-X", "utf8", str(cli)]

    def invoke(
        self, args: list[str], *, stdin_bytes: bytes | None = None, timeout: float = 6.0
    ) -> tuple[bool, dict[str, Any], str]:
        try:
            result = subprocess.run(
                self.bridge_cmd() + args,
                input=stdin_bytes,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=timeout,
                creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            )
        except subprocess.TimeoutExpired:
            return False, {}, f"bridge timed out after {int(timeout)}s"
        except (OSError, ValueError) as exc:
            return False, {}, str(exc)

        raw_out = result.stdout.decode("utf-8", errors="replace").strip()
        payload: dict[str, Any] = {}
        if raw_out:
            try:
                parsed = json.loads(raw_out)
                if isinstance(parsed, dict):
                    payload = parsed
            except json.JSONDecodeError:
                pass
        if result.returncode == 0 and payload.get("ok") is True:
            return True, payload, ""
        err = (
            payload.get("error")
            or payload.get("message")
            or result.stderr.decode("utf-8", errors="replace").strip()
            or f"exit code {result.returncode}"
        )
        return False, payload, str(err)

    def speak(self, text: str) -> tuple[bool, str]:
        ok, payload, err = self.invoke(
            ["speak", "--stdin", "--title", self.title, "--client", self.client],
            stdin_bytes=text.encode("utf-8"),
            timeout=6.0,
        )
        if ok:
            self.last_text = text
            msg_id = payload.get("message_id") or payload.get("id")
            self.last_message_id = str(msg_id) if msg_id is not None else None
            return True, ""
        return False, err

    def sync_status_badge(self) -> None:
        set_status("mode", "speech:muted" if self.muted else None)

    def handle_settled(self, params: dict[str, Any]) -> dict[str, Any]:
        if self.muted:
            return {"ok": True, "skipped": "muted"}
        if params.get("status") != "completed" or params.get("aborted"):
            return {"ok": True, "skipped": "not_completed"}
        outputs = params.get("outputs") or {}
        raw = outputs.get("speech")
        if not isinstance(raw, str):
            return {"ok": True, "skipped": "no_speech"}
        text = raw.strip()
        if not text or len(text) > MAX_SPEECH_CHARS:
            return {"ok": True, "skipped": "invalid_length"}
        ok, err = self.speak(text)
        if not ok:
            log(f"speak failed: {err}")
            notify(f"Speech bridge delivery not confirmed: {err}", level="warning")
        return {"ok": ok}

    def handle_command(self, args: str) -> dict[str, Any]:
        parts = args.strip().split(None, 1)
        sub = parts[0].lower() if parts else "status"
        rest = parts[1].strip() if len(parts) > 1 else ""

        if sub in ("status", ""):
            state = "muted" if self.muted else "active"
            ok, payload, err = self.invoke(["status"], timeout=4.0)
            if ok:
                tray_state = payload.get("state") or payload.get("status") or "ready"
                return {"notice": f"Speech bridge: {state} (tray: {tray_state})"}
            return {"notice": f"Speech bridge: {state} (tray unreachable: {err})"}

        if sub in ("mute", "off"):
            self.muted = True
            self.sync_status_badge()
            return {"notice": "Speech bridge muted for this session."}

        if sub in ("unmute", "on"):
            self.muted = False
            self.sync_status_badge()
            return {"notice": "Speech bridge unmuted."}

        if sub == "stop":
            ok, _, err = self.invoke(["stop"], timeout=4.0)
            if ok:
                return {"notice": "Stopped speech playback."}
            return {"notice": f"Failed to stop playback: {err}"}

        if sub == "replay":
            if self.last_message_id:
                ok, _, err = self.invoke(["replay", self.last_message_id], timeout=6.0)
                if ok:
                    return {"notice": "Replaying last speech summary."}
                return {"notice": f"Replay failed: {err}"}
            if self.last_text:
                ok, err = self.speak(self.last_text)
                if ok:
                    return {"notice": "Replaying last speech summary."}
                return {"notice": f"Replay failed: {err}"}
            return {"notice": "Nothing to replay yet."}

        if sub == "say":
            if not rest:
                return {"notice": "Usage: /speech say <text>"}
            if len(rest) > MAX_SPEECH_CHARS:
                return {"notice": f"Text exceeds {MAX_SPEECH_CHARS} characters."}
            ok, err = self.speak(rest)
            if ok:
                return {"notice": "Queued speech."}
            return {"notice": f"Speech failed: {err}"}

        return {"notice": "Usage: /speech [status|mute|unmute|stop|replay|say <text>]"}


def main() -> None:
    bridge = SpeechBridge()
    buf = sys.stdin.buffer

    while True:
        raw = buf.readline()
        if not raw:
            break
        line = raw.rstrip(b"\r\n")
        if not line:
            continue
        try:
            msg = json.loads(line.decode("utf-8"))
        except Exception as exc:
            log(f"ignored malformed JSON-RPC line: {exc}")
            continue
        if not isinstance(msg, dict) or "method" not in msg:
            continue

        req_id = msg.get("id")
        method = msg.get("method", "")
        params = msg.get("params") or {}

        try:
            if method == "initialize":
                bridge.configure(params.get("config") or {})
                result: dict[str, Any] = {
                    "ok": True,
                    "name": "agent-speech-bridge",
                    "version": VERSION,
                    "commands": [
                        {
                            "name": "speech",
                            "description": "Control speech bridge (status, mute, unmute, stop, replay, say)",
                            "usage": "[status|mute|unmute|stop|replay|say <text>]",
                            "takes_arg": True,
                            "requires_arg": False,
                            "subcommands": [
                                {"name": "status", "description": "Show mute state and tray status"},
                                {"name": "mute", "description": "Mute speech for this session"},
                                {"name": "unmute", "description": "Unmute speech for this session"},
                                {"name": "stop", "description": "Stop current speech playback"},
                                {"name": "replay", "description": "Replay last spoken summary"},
                                {"name": "say", "description": "Speak custom text immediately"},
                            ],
                        }
                    ],
                }
                if req_id is not None:
                    send({"jsonrpc": "2.0", "id": req_id, "result": result})
            elif method == "shutdown":
                if req_id is not None:
                    send({"jsonrpc": "2.0", "id": req_id, "result": {"ok": True}})
                break
            elif method == "event/session_start":
                bridge.sync_status_badge()
                if req_id is not None:
                    send({"jsonrpc": "2.0", "id": req_id, "result": {"ok": True}})
            elif method == "event/agent_settled":
                out = bridge.handle_settled(params)
                if req_id is not None:
                    send({"jsonrpc": "2.0", "id": req_id, "result": out})
            elif method == "command/execute":
                out = bridge.handle_command(str(params.get("args") or ""))
                if req_id is not None:
                    send({"jsonrpc": "2.0", "id": req_id, "result": out})
            elif req_id is not None:
                send({"jsonrpc": "2.0", "id": req_id, "result": {}})
        except Exception as exc:
            log(f"error handling {method}: {exc}")
            if req_id is not None:
                send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32000, "message": str(exc)}})


if __name__ == "__main__":
    main()
