"""Crash, outage and perception fault injection against the actual CLI.

Every case states a gap between what the model is told and what is really on
disk, on the wire or in the process table. Run after cargo build --release, or
set GAP_TEST_EXE. Pass case names to run a subset; --report never stops early.
"""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import base64
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time

from session_tui import EXE, make_fake_codex_auth

BINARY = Path(os.getenv("GAP_TEST_EXE", EXE)).resolve()
DONE = {"type": "response.completed", "response": {}}
CASES = []


def case(fn):
    CASES.append(fn)
    return fn


def text(value="COMPLETE"):
    return {"type": "response.output_text.delta", "delta": value}


def call(name, /, **args):
    return {"type": "response.output_item.done", "item": {
        "type": "function_call", "id": "fc", "call_id": "c", "name": name,
        "arguments": json.dumps(args)}}


def bash(cmd, **args):
    return call("bash", command=cmd, **args)


OK = [text(), DONE]


class Lab:
    """One temporary HOME, workspace and scripted model per case."""

    def __init__(self, root):
        self.home = Path(root)
        self.wd = self.home / "project"
        self.wd.mkdir()
        make_fake_codex_auth(self.home)
        self.steps, self.bodies, self.token_posts, self.times = [], [], [], []
        self.stalled = threading.Event()
        self.request = threading.local()  # `.body`, for steps that answer parallel agents
        lab = self

        class Mock(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                raw = self.rfile.read(int(self.headers["Content-Length"] or 0))
                if "refresh" in self.path:
                    lab.token_posts.append(self.headers["Authorization"])
                    status, body = lab.on_refresh(self.headers["Authorization"])
                    self.send_response(status)
                    self.end_headers()
                    self.wfile.write(body.encode())
                    return
                lab.times.append(time.time())
                lab.request.body = json.loads(raw)
                lab.bodies.append(lab.request.body)
                action = lab.steps.pop(0) if lab.steps else (400, "unexpected request")
                if callable(action):  # Something happens while the model thinks.
                    action = action()
                if isinstance(action, tuple):
                    self.send_response(action[0])
                    for key, value in (action[2] if len(action) > 2 else {"retry-after-ms": "10"}).items():
                        self.send_header(key, value)
                    self.end_headers()
                    self.wfile.write(action[1].encode())
                    return
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()
                for i, event in enumerate(action):
                    if event == "stall":
                        lab.stalled.set()
                        time.sleep(4)
                        return
                    if "item" in event:
                        event["item"]["call_id"] = f"c_{len(lab.bodies)}_{i}"
                    self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
                    self.wfile.flush()

        self.on_refresh = lambda auth: (500, "no refresh scripted")
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Mock)
        base = f"http://127.0.0.1:{self.server.server_port}"
        # Keep host harness state, budgets, model caches and credentials out of
        # the temporary HOME (especially when tests run inside gap-harness bash).
        self.env = {k: v for k, v in os.environ.items()
                    if not k.startswith(("GAP_", "CODEBUDDY_", "CODEX_", "PI_"))}
        self.env.update(HOME=root, GAP_HOME=root, CODEX_BASE_URL=base, CODEBUDDY_ENDPOINT=base,
                        CODEBUDDY_API_KEY="fake", GAP_NETWORK_RETRIES="0",
                        NO_PROXY="127.0.0.1", GAP_AUTO_COMPACT_TOKENS="240000")
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def cmd(self, *args, sid="case", provider="codex"):
        return [str(BINARY), "-P", provider, "--session", sid, *args]

    def run(self, plan, expected=0, *, sid="case", provider="codex", recover=False,
            supervise=False, prompt="Do the audit", timeout=40, extra=(), **env):
        self.steps[:] = plan
        self.bodies.clear()
        self.times.clear()
        cmd = self.cmd("--supervise" if supervise else "--json", sid=sid, provider=provider)
        cmd += extra
        if prompt or recover:
            cmd += ["--recover"] if recover else ["-p", prompt]
        proc = subprocess.run(cmd, cwd=self.wd, env={**self.env, **env}, capture_output=True,
                              text=True, timeout=timeout)
        assert proc.returncode == expected, (proc.returncode, proc.stderr[-800:], proc.stdout[-800:])
        return proc

    def popen(self, plan, *args, sid="case", **env):
        self.steps[:] = plan
        self.bodies.clear()
        self.stalled.clear()
        return subprocess.Popen(self.cmd(*args, sid=sid), cwd=self.wd, env={**self.env, **env},
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE)

    def output(self, index=-1, body=-1):
        return [x["output"] for x in self.bodies[body]["input"]
                if x.get("type") == "function_call_output"][index]

    def log(self, sid="case"):
        return next((self.home / ".gap-harness/sessions").glob(f"*/{sid}.jsonl"))


def wait_for(check, seconds=8):
    end = time.time() + seconds
    while time.time() < end:
        if check():
            return
        time.sleep(.02)
    raise AssertionError("condition not reached")
