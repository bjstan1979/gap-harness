"""Zero-dependency single-file Python 3 SDK for Gap Harness Plugin v2 (stdio JSON-RPC 2.0)."""
from __future__ import annotations

import json
import queue
import sys
import threading
from typing import Any, Callable


class GapPlugin:
    """Ergonomic Plugin v2 runtime mirroring Pi's event/tool/command/UI style."""

    def __init__(self, name: str = "", version: str = "0.1.0") -> None:
        self.name = name
        self.version = version
        self.init_context: dict[str, Any] = {}
        self._events: dict[str, Callable[[dict[str, Any]], Any]] = {}
        self._tools: dict[str, tuple[dict[str, Any], Callable[[dict[str, Any], str], Any]]] = {}
        self._commands: dict[str, tuple[dict[str, Any], Callable[[str, dict[str, Any]], Any]]] = {}
        self._write_lock = threading.Lock()
        self._pending_lock = threading.Lock()
        self._pending: dict[str, queue.Queue[dict[str, Any]]] = {}
        self._req_seq = 0
        self._incoming: queue.Queue[dict[str, Any] | None] = queue.Queue()

    def on(self, event: str) -> Callable[[Callable[[dict[str, Any]], Any]], Callable[[dict[str, Any]], Any]]:
        """Subscribe to a lifecycle event (e.g. 'session.start', 'tool.before_call')."""
        method = event if event.startswith("event/") else f"event/{event.replace('.', '_')}"

        def decorator(fn: Callable[[dict[str, Any]], Any]) -> Callable[[dict[str, Any]], Any]:
            self._events[method] = fn
            return fn

        return decorator

    def tool(
        self,
        name: str,
        description: str,
        parameters: dict[str, Any] | None = None,
        *,
        tier: str = "deferred",
        prompt_snippet: str | None = None,
        prompt_guidelines: list[str] | None = None,
        concurrency: str = "parallel",
    ) -> Callable[[Callable[[dict[str, Any], str], Any]], Callable[[dict[str, Any], str], Any]]:
        """Register a custom tool exposed to the model (default tier='deferred')."""
        spec: dict[str, Any] = {
            "name": name,
            "description": description,
            "parameters": parameters or {"type": "object", "properties": {}},
            "tier": tier,
            "concurrency": concurrency,
        }
        if prompt_snippet:
            spec["prompt_snippet"] = prompt_snippet
        if prompt_guidelines:
            spec["prompt_guidelines"] = prompt_guidelines

        def decorator(fn: Callable[[dict[str, Any], str], Any]) -> Callable[[dict[str, Any], str], Any]:
            self._tools[name] = (spec, fn)
            return fn

        return decorator

    def command(
        self,
        name: str,
        description: str,
        *,
        usage: str = "",
        takes_arg: bool | None = None,
        requires_arg: bool = False,
        subcommands: list[dict[str, str]] | None = None,
    ) -> Callable[[Callable[[str, dict[str, Any]], Any]], Callable[[str, dict[str, Any]], Any]]:
        """Register a custom /slash command."""
        spec: dict[str, Any] = {
            "name": name.lstrip("/"),
            "description": description,
            "usage": usage,
            "requires_arg": requires_arg,
        }
        if takes_arg is not None:
            spec["takes_arg"] = takes_arg
        if subcommands:
            spec["subcommands"] = subcommands

        def decorator(fn: Callable[[str, dict[str, Any]], Any]) -> Callable[[str, dict[str, Any]], Any]:
            self._commands[spec["name"]] = (spec, fn)
            return fn

        return decorator

    # ── Plugin -> Host helpers ───────────────────────────────────────────────

    def _send(self, obj: dict[str, Any]) -> None:
        raw = json.dumps(obj, ensure_ascii=False) + "\n"
        with self._write_lock:
            sys.stdout.write(raw)
            sys.stdout.flush()

    def _call_host(self, method: str, params: dict[str, Any], timeout: float = 65.0) -> dict[str, Any]:
        with self._pending_lock:
            self._req_seq += 1
            cid = f"py-{self._req_seq}"
            waiter: queue.Queue[dict[str, Any]] = queue.Queue(maxsize=1)
            self._pending[cid] = waiter
        self._send({"jsonrpc": "2.0", "id": cid, "method": method, "params": params})
        try:
            reply = waiter.get(timeout=timeout)
        finally:
            with self._pending_lock:
                self._pending.pop(cid, None)
        if "error" in reply:
            raise RuntimeError(reply["error"].get("message", "host error"))
        return reply.get("result") or {}

    def notify(self, message: str, level: str = "info") -> None:
        self._send({"jsonrpc": "2.0", "method": "ui/notify", "params": {"level": level, "message": message}})

    def set_status(self, key: str, text: str | None) -> None:
        self._send({"jsonrpc": "2.0", "method": "ui/status", "params": {"key": key, "text": text}})

    def set_widget(self, key: str, lines: list[str] | None) -> None:
        self._send({"jsonrpc": "2.0", "method": "ui/widget", "params": {"key": key, "lines": lines}})

    def progress(self, tool_call_id: str, text: str) -> None:
        self._send({"jsonrpc": "2.0", "method": "tool/progress", "params": {"tool_call_id": tool_call_id, "text": text}})

    def confirm(self, title: str, message: str, timeout_ms: int | None = None) -> dict[str, Any]:
        params: dict[str, Any] = {"title": title, "message": message}
        if timeout_ms is not None:
            params["timeout_ms"] = timeout_ms
        return self._call_host("ui/confirm", params)

    def select(self, title: str, items: list[str], timeout_ms: int | None = None) -> dict[str, Any]:
        params: dict[str, Any] = {"title": title, "items": items}
        if timeout_ms is not None:
            params["timeout_ms"] = timeout_ms
        return self._call_host("ui/select", params)

    def input(
        self, title: str, placeholder: str = "", initial: str = "", timeout_ms: int | None = None
    ) -> dict[str, Any]:
        params: dict[str, Any] = {"title": title, "placeholder": placeholder, "initial": initial}
        if timeout_ms is not None:
            params["timeout_ms"] = timeout_ms
        return self._call_host("ui/input", params)

    def append_entry(self, kind: str, data: Any) -> dict[str, Any]:
        return self._call_host("session/append_entry", {"kind": kind, "data": data})

    def get_entries(self, kind: str | None = None, limit: int = 200) -> list[dict[str, Any]]:
        params: dict[str, Any] = {"limit": limit}
        if kind is not None:
            params["kind"] = kind
        return self._call_host("session/get_entries", params).get("entries", [])

    def send_message(self, content: str, *, deliver_as: str = "follow_up", trigger_turn: bool = True) -> dict[str, Any]:
        return self._call_host(
            "agent/send_message",
            {"content": content, "deliver_as": deliver_as, "trigger_turn": trigger_turn},
        )

    # ── Main loop ────────────────────────────────────────────────────────────

    def _reader_loop(self) -> None:
        buf = sys.stdin.buffer
        while True:
            raw = buf.readline()
            if not raw:
                self._incoming.put(None)
                return
            line = raw.rstrip(b"\r\n")
            if not line:
                continue
            try:
                msg = json.loads(line.decode("utf-8"))
            except Exception:
                continue
            if "method" not in msg and "id" in msg:
                cid = str(msg["id"])
                with self._pending_lock:
                    waiter = self._pending.get(cid)
                if waiter is not None:
                    waiter.put(msg)
                    continue
            self._incoming.put(msg)

    def run(self) -> None:
        reader = threading.Thread(target=self._reader_loop, daemon=True)
        reader.start()
        while True:
            msg = self._incoming.get()
            if msg is None:
                break
            req_id = msg.get("id")
            method = msg.get("method", "")
            params = msg.get("params") or {}
            try:
                if method == "initialize":
                    self.init_context = params
                    result: dict[str, Any] = {
                        "ok": True,
                        "name": self.name or params.get("plugin_id", "plugin"),
                        "version": self.version,
                    }
                    if self._tools:
                        result["tools"] = [spec for spec, _ in self._tools.values()]
                    if self._commands:
                        result["commands"] = [spec for spec, _ in self._commands.values()]
                    if req_id is not None:
                        self._send({"jsonrpc": "2.0", "id": req_id, "result": result})
                elif method == "shutdown":
                    if req_id is not None:
                        self._send({"jsonrpc": "2.0", "id": req_id, "result": {"ok": True}})
                    break
                elif method == "tool/execute":
                    tool_name = params.get("name", "")
                    if tool_name not in self._tools:
                        raise ValueError(f"Unknown tool: {tool_name}")
                    _, handler = self._tools[tool_name]
                    out = handler(params.get("arguments") or {}, params.get("tool_call_id", ""))
                    if isinstance(out, str):
                        out = {"content": out}
                    if req_id is not None:
                        self._send({"jsonrpc": "2.0", "id": req_id, "result": out or {"content": ""}})
                elif method == "command/execute":
                    cmd_name = params.get("name", "")
                    if cmd_name not in self._commands:
                        raise ValueError(f"Unknown command: {cmd_name}")
                    _, handler = self._commands[cmd_name]
                    out = handler(params.get("args", ""), params)
                    if isinstance(out, str):
                        out = {"notice": out}
                    if req_id is not None:
                        self._send({"jsonrpc": "2.0", "id": req_id, "result": out or {}})
                elif method in self._events:
                    out = self._events[method](params)
                    if req_id is not None:
                        self._send({"jsonrpc": "2.0", "id": req_id, "result": out if out is not None else {}})
                elif req_id is not None:
                    self._send({"jsonrpc": "2.0", "id": req_id, "result": {}})
            except Exception as exc:
                if req_id is not None:
                    self._send(
                        {
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": {"code": -32000, "message": str(exc)},
                        }
                    )
