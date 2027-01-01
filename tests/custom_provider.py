"""Custom OpenAI-compatible endpoints against the actual CLI and TUI.

Run after cargo build --release, or set GAP_TEST_EXE. Needs tmux. Two scripted
servers stand in for the endpoints; HOME is temporary.
"""
import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shlex
import socket
import subprocess
import tempfile
import threading
import time

from session_tui import EXE, make_1x1_png, make_fake_codex_auth

BINARY = Path(os.getenv("GAP_TEST_EXE", EXE)).resolve()


def delta(finish=None, **fields):
    return {"choices": [{"index": 0, "delta": fields, "finish_reason": finish}]}


def tool(name, /, index=0, call_id="c1", **args):
    return delta(tool_calls=[{**({} if index is None else {"index": index}), "id": call_id, "type": "function",
                              "function": {"name": name, "arguments": json.dumps(args)}}])


OK = [delta(content="COMPLETE"), delta("stop"),
      {"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 5, "prompt_cache_hit_tokens": 64}}]


class Endpoint:
    """Answers from `steps`, then with OK. Records what it was sent."""

    def __init__(self, models=None):
        self.models, self.steps, self.seen = models, [], []
        me = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def reply(self, status, kind, body, **headers):
                self.send_response(status)
                self.send_header("Content-Type", kind)
                for key, value in headers.items():
                    self.send_header(key.replace("_", "-"), value)
                self.end_headers()
                self.wfile.write(body.encode())

            def do_GET(self):
                me.seen.append(("GET", self.path, dict(self.headers), None))
                if me.models is None:
                    self.reply(404, "text/plain", "no such route")
                else:
                    self.reply(200, "application/json", json.dumps({"object": "list", "data": me.models}))

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                me.seen.append(("POST", self.path, dict(self.headers), body))
                step = me.steps.pop(0) if me.steps else OK
                if callable(step):
                    step = step(body)
                if isinstance(step, tuple):
                    self.reply(*step)
                else:
                    text = "".join(f"data: {json.dumps(e)}\n\n" for e in step) + "data: [DONE]\n\n"
                    self.reply(200, "text/event-stream", text)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_port}/v1"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def bodies(self):
        return [body for method, _, _, body in self.seen if method == "POST"]


class Lab:
    def __init__(self, root):
        self.home = Path(root)
        self.wd = self.home / "project"
        self.wd.mkdir()
        self.alpha = Endpoint()
        self.beta = Endpoint([{"id": "vendor/big", "context_length": 200000}, {"id": "small"}])
        self.config = self.home / ".gap-harness/providers.json"
        self.config.parent.mkdir()
        self.write({
            "alpha": {
                "base_url": self.alpha.url, "api_key_env": "ALPHA_KEY", "headers": {"X-Title": "gap"},
                "models": [
                    {"id": "think", "name": "Thinker", "context_window": 64000, "max_output_tokens": 9000,
                     "vision": False, "replay_reasoning": True,
                     "efforts": {"off": {"thinking": {"type": "disabled"}}, "high": None, "max": None}},
                    {"id": "fixed", "efforts": []},
                ],
            },
            "beta": {"base_url": self.beta.url, "defaults": {"context_window": 32000}},
        })
        self.env = {k: v for k, v in os.environ.items() if not k.startswith(("GAP_", "CODEBUDDY_", "CODEX_", "PI_"))}
        self.env.update(CODEX_BASE_URL=self.alpha.url, HOME=root, GAP_HOME=root, ALPHA_KEY="sk-alpha", GAP_NETWORK_RETRIES="0", NO_PROXY="127.0.0.1")

    def write(self, providers):
        self.config.write_text(json.dumps({"providers": providers}))

    def cli(self, *args, expected=0, **env):
        proc = subprocess.run([str(BINARY), *args], cwd=self.wd, env={**self.env, **env},
                              capture_output=True, text=True, timeout=40)
        assert proc.returncode == expected, (args, proc.returncode, proc.stderr[-900:], proc.stdout[-900:])
        return proc

    def ask(self, model, *args, sid="s", **kw):
        out = self.cli("-P", "custom", "-m", model, "--session", sid, "--json", "-p", "go", *args, **kw)
        return [json.loads(line) for line in out.stdout.splitlines()]


def thinking_provider(body):
    """Refuses what DeepSeek refuses: a history with tools but without reasoning."""
    if any(m["role"] == "assistant" and not m.get("reasoning_content") for m in body["messages"]):
        return 400, "application/json", '{"error":{"message":"The `reasoning_content` must be passed back"}}'
    return OK


def headless(lab):
    lab.alpha.steps = [
        [delta(reasoning_content="let me "), delta(reasoning_content="look"),
         tool("bash", command="echo from-tool"), delta("tool_calls")],
        thinking_provider,
    ]
    events = lab.ask("alpha/think")
    done = events[-1]
    assert (done["type"], done["text"]) == ("done", "COMPLETE"), done
    assert any(e.get("cachedTokens") == 64 or e.get("usage", {}).get("cachedTokens") == 64 for e in events), events
    first, second = lab.alpha.bodies()
    _, path, headers, _ = lab.alpha.seen[0]
    assert (path, headers["authorization"], headers["x-title"]) == ("/v1/chat/completions", "Bearer sk-alpha", "gap")
    assert first["model"] == "think" and first["max_tokens"] == 9000 and first["tools"]
    assert "reasoning_effort" not in first and "thinking" not in first
    assistant = next(m for m in second["messages"] if m["role"] == "assistant")
    assert assistant["reasoning_content"] == "let me look"
    assert "from-tool" in second["messages"][-1]["content"]
    # A later process continues the same session, reasoning included.
    lab.alpha.steps = [thinking_provider]
    assert lab.ask("alpha/think")[-1]["text"] == "COMPLETE"
    print("PASS headless turn: auth, headers, limits, tool call, reasoning replay, new process")

    lab.beta.steps = [[tool("bash", None, "x1", command="echo ONE"), tool("bash", None, "x2", command="echo TWO"),
                       delta("tool_calls")]]
    lab.ask("beta/vendor/big", sid="b")
    first, second = lab.beta.bodies()
    assert first["model"] == "vendor/big" and "max_tokens" not in first
    assert "Authorization" not in lab.beta.seen[-1][2] and "authorization" not in lab.beta.seen[-1][2]
    results = [m["content"] for m in second["messages"] if m["role"] == "tool"]
    assert len(results) == 2 and "ONE" in results[0] and "TWO" in results[1], results
    assert all("reasoning_content" not in m for m in second["messages"])
    print("PASS keyless endpoint, slash in model id, parallel calls without index")

    primary = delta("stop", content="PRIMARY")
    alternate = tool("write", path="wrong-choice", content="do not apply")["choices"][0]
    alternate["index"] = 1
    primary["choices"].insert(0, alternate)
    lab.beta.steps = [[primary]]
    answer = lab.ask("beta/small", sid="choice")[-1]
    assert answer["text"] == "PRIMARY" and not (lab.wd / "wrong-choice").exists(), answer
    print("PASS alternate choices cannot execute tools")

    # A new call ID must not inherit arguments from an earlier call in the slot.
    changed = delta(tool_calls=[{"index": 0, "id": "new"}])
    lab.beta.steps = [[tool("write", path="wrong-slot", content="no"), changed, delta("tool_calls")]]
    result = lab.ask("beta/small", sid="slot", expected=1)[-1]
    assert "changed call IDs" in str(result) and not (lab.wd / "wrong-slot").exists(), result
    print("PASS conflicting streamed call IDs reject the batch")

    # Without indexes, repeated IDs still identify interleaved argument chunks.
    def fragment(key, args, name=""):
        return delta(tool_calls=[{"id": key, "function": {"name": name, "arguments": args}}])

    lab.beta.seen.clear()
    lab.beta.steps = [[fragment("x1", '{"command":"echo ', "bash"),
                       fragment("x2", '{"command":"echo ', "bash"),
                       fragment("x1", 'FIRST"}'), fragment("x2", 'SECOND"}'),
                       delta("tool_calls")]]
    lab.ask("beta/vendor/big", sid="interleaved")
    results = [(m["tool_call_id"], m["content"].strip())
               for m in lab.beta.bodies()[1]["messages"] if m["role"] == "tool"]
    assert results == [("x1", "FIRST"), ("x2", "SECOND")], results
    print("PASS interleaved calls without indexes retain IDs and arguments")

    lab.beta.seen.clear()
    lab.beta.steps = [[delta(reasoning_content="visible"), tool("bash", command="true"), delta("tool_calls")]]
    events = lab.ask("beta/small", sid="no-replay")
    lab.ask("beta/small", sid="no-replay")
    assert any(e["type"] == "thinking_delta" and e["text"] == "visible" for e in events)
    assert all("reasoning_content" not in m for b in lab.beta.bodies() for m in b["messages"])
    print("PASS reasoning_content displayed but omitted by default across tools and resume")

    # Endpoints that use the other field name must not get reasoning_content back.
    lab.beta.seen.clear()
    lab.beta.steps = [[delta(reasoning="hmm", content=""), tool("bash", command="true"), delta("tool_calls")]]
    events = lab.ask("beta/small", sid="r")
    assert any(e["type"] == "thinking_delta" and e["text"] == "hmm" for e in events)
    assert all("reasoning_content" not in m for m in lab.beta.bodies()[1]["messages"])
    print("PASS `reasoning` is shown and not replayed under another name")

    (lab.wd / "p.png").write_bytes(make_1x1_png())
    lab.alpha.seen.clear()
    lab.alpha.steps = [[tool("read", path="p.png"), delta("tool_calls")]]
    lab.ask("alpha/think", sid="img")
    assert "image_url" not in json.dumps(lab.alpha.bodies()[1]) and "text only" in json.dumps(lab.alpha.bodies()[1])
    print("PASS text-only model gets a note instead of an image")

    # Runtime observations are user-level content only on the wire; they keep
    # the same position after a tool round and after a process restart.
    def cancel_job(body):
        result = next(m for m in body["messages"] if m["role"] == "tool")
        job = json.loads(result["content"])["id"]
        return [tool("bg_task", call_id="cancel", action="cancel", id=job), delta("tool_calls")]

    lab.beta.seen.clear()
    lab.beta.steps = [[tool("bg_task", action="start", command="sleep 15"), delta("tool_calls")],
                      cancel_job, OK]
    lab.ask("beta/small", sid="channels")
    lab.ask("beta/small", sid="channels")
    initial, started, cancelled, resumed = [b["messages"] for b in lab.beta.bodies()]
    for before, after in [(initial, started), (started, cancelled), (cancelled, resumed)]:
        assert len(after) > len(before) and after[:len(before)] == before
    assert started[-1]["role"] == "user" and "[runtime]" in started[-1]["content"]
    assert "no active bg_tasks" in cancelled[-1]["content"]
    print("PASS Chat Completions runtime prefix across tool round and restart")


def deadline_prefix(lab):
    lab.beta.seen.clear()
    (lab.wd / "prefix.txt").write_text("before")
    lab.beta.steps = [
        [tool("edit", call_id="create", path="prefix.txt", edits=[dict(oldText="before", newText="ok")], verify="sleep 1"), delta("tool_calls")],
        [tool("read", call_id="view", path="prefix.txt"), delta("tool_calls")],
        OK,
    ]
    lab.ask("beta/small", "--timeout", "30", sid="deadline")
    first, second, last = lab.beta.bodies()
    for before, after in [(first, second), (second, last)]:
        prefix = before["messages"]
        assert after["messages"][:len(prefix)] == prefix
        assert after["tools"] == before["tools"]
    deadlines = [m["content"] for m in last["messages"]
                 if m["role"] == "user" and "Hard timeout in" in m["content"]]
    remaining = [int(line.split("Hard timeout in ")[1].split("s")[0]) for line in deadlines]
    assert len(remaining) >= 2 and remaining[0] > remaining[1]
    print("PASS deadline and edit verification preserve request prefix")


def resident_history(lab):
    def recall(body):
        preview = next(m["content"] for m in body["messages"] if m["role"] == "tool")
        assert "hidden-middle" not in preview
        args, _ = json.JSONDecoder().raw_decode(preview.split("history_ref(", 1)[1])
        return [tool("history_ref", call_id="recover", **args), delta("tool_calls")]

    lab.beta.seen.clear()
    (lab.wd / "large.txt").write_text("before\n")
    payload = "a" * 7000 + "hidden-middle" + "b" * 3000
    lab.beta.steps = [
        [tool("edit", call_id="large", path="large.txt", edits=[dict(oldText="before", newText=payload)]), delta("tool_calls")],
        recall, OK,
    ]
    lab.ask("beta/small", sid="resident")
    first, archived, recovered = lab.beta.bodies()
    assert not any(t["function"]["name"] == "history_ref" for t in first["tools"])
    assert first["tools"] == archived["tools"]
    assert any(t["function"]["name"] == "history_ref" for t in recovered["tools"])
    result = next(m for m in recovered["messages"] if m.get("tool_call_id") == "recover")
    assert "hidden-middle" in result["content"]
    print("PASS deferred history_ref auto-mounts and recovers truncated edits")


def cache_reports(lab):
    for label, fields, expected in [
        ("absent", {}, False),
        ("zero", {"prompt_tokens_details": {"cached_tokens": 0}}, True),
        ("hit", {"prompt_cache_hit_tokens": 64}, True),
    ]:
        lab.beta.steps = [[delta(content="ok"), delta("stop"), {"choices": [], "usage": {
            "prompt_tokens": 100, "completion_tokens": 5, **fields}}]]
        events = lab.ask("beta/small", sid="cache-" + label)
        usage = next(e for e in events if e["type"] == "usage" and e["inputTokens"])
        assert usage["cachedTokensReported"] is expected
        assert usage["cachedTokens"] == (64 if label == "hit" else 0)
    print("PASS absent cache metrics are distinct from explicit zero")


def stale_preview(lab):
    untouched = lab.wd / 'untouched.txt'
    untouched.write_text('before')
    for batch in (False, True):
        path = lab.wd / "watched.txt"
        path.write_text("old\n")
        patch = dict(path=path.name, edits=[dict(startLine=1, newText="new")])
        other = dict(path=untouched.name, edits=[dict(oldText='before', newText='never')])
        args = dict(files=[other, patch]) if batch else patch

        def refresh(body):
            assert path.read_text() == "old\n"
            assert untouched.read_text() == 'before'
            path.write_text("external\nold\n")
            return [tool("read", call_id="refresh", path=path.name), delta("tool_calls")]

        lab.beta.steps = [
            [tool("read", call_id="view", path=path.name), delta("tool_calls")],
            [tool("edit", call_id="preview", dryRun=True, **args), delta("tool_calls")],
            refresh,
            [tool("edit", call_id="apply", retry="preview", dryRun=False), delta("tool_calls")],
            OK,
        ]
        events = lab.ask("beta/small", sid="stale-" + str(batch))
        edits = [e for e in events if e["type"] == "tool_end" and e["name"] == "edit"]
        assert [e["isError"] for e in edits] == [False, True], edits
        assert "changed since preview" in edits[1]["output"]
        assert path.read_text() == "external\nold\n"
        assert untouched.read_text() == 'before'
    print("PASS preview retry cannot overwrite intervening changes even after a fresh read")


def padded_edit(lab):
    path = lab.wd / "padded.txt"
    path.write_text("before\n")
    lab.beta.seen.clear()
    lab.beta.steps = [
        [tool("edit", path=path.name, retry="", fixes=[],
              verify="", verify_timeout_sec=120, edits=[dict(oldText="before", newText="after")]),
         delta("tool_calls")],
        OK,
    ]
    events = lab.ask("beta/small", sid="padded")
    results = [e for e in events if e["type"] == "tool_end"]
    assert len(results) == 1 and not results[0]["isError"], results
    assert path.read_text() == "after\n"
    print("PASS empty retry and placeholder fields apply a fresh edit once")


def edit_drafts(lab):
    # A shell listing does not grant a read view. Retry the identical edit
    # after a read without sending its payload to the provider a second time.
    path = lab.wd / "draft.txt"
    path.write_text("old\n")
    payload = "unique replacement " * 200
    (lab.wd / "new-draft").write_text("before")
    lab.alpha.steps = [
        [tool("edit", call_id="draft", retry="", fixes=[], path=path.name,
              edits=[dict(startLine=1, newText=payload)], verify="echo verified"), delta("tool_calls")],
        [tool("read", call_id="view", path=path.name), delta("tool_calls")],
        [tool("edit", call_id="apply", retry="draft"), delta("tool_calls")],
        [tool("edit", call_id="create", path="new-draft", edits=[dict(oldText="before", newText="created")], verify="exit 1"), delta("tool_calls")],
        [tool("edit", call_id="reject", retry="create", verify="touch invalid-replay"), delta("tool_calls")],
    ]
    events = lab.ask("alpha/think", sid="drafts")
    edits = [e for e in events if e["type"] == "tool_end" and e["name"] == "edit"]
    assert [e["isError"] for e in edits] == [True, False, True, True], edits
    assert "verified" in edits[1]["output"] and "Verification command failed" in edits[2]["output"], edits
    assert path.read_text() == payload + "\n"
    assert (lab.wd / "new-draft").read_text() == "created"
    assert not (lab.wd / "invalid-replay").exists()
    sent = lab.alpha.bodies()[-1]["messages"]
    args = [json.loads(c["function"]["arguments"]) for m in sent for c in m.get("tool_calls", [])]
    assert args[2] == {"retry": "draft"}, args[2]


def failures(lab):
    assert "ALPHA_KEY is not set" in lab.cli("-P", "custom", "-m", "alpha/think", "-p", "x", expected=1, ALPHA_KEY="").stderr
    assert "Unknown custom endpoint 'nope'" in lab.cli("-P", "custom", "-m", "nope/x", "-p", "x", expected=1).stderr
    lab.beta.steps = [(200, "text/html", "<html>login</html>")]
    assert "Check base_url" in lab.cli("-P", "custom", "-m", "beta/small", "-p", "x", expected=1).stderr
    lab.beta.steps = [(401, "application/json", '{"error":"bad key"}')]
    assert "401" in lab.cli("-P", "custom", "-m", "beta/small", "-p", "x", expected=1).stderr
    lab.beta.seen.clear()
    lab.beta.steps = [(302, "text/plain", "", )]
    assert "302" in lab.cli("-P", "custom", "-m", "beta/small", "-p", "x", expected=1).stderr
    # Temporary failures are retried and otherwise reported as an interruption.
    lab.beta.steps = [(503, "text/plain", "busy"), OK]
    assert lab.ask("beta/small", sid="retry", GAP_NETWORK_RETRIES="1")[-1]["text"] == "COMPLETE"
    lab.beta.steps = [[delta(content="half")]]
    lab.ask("beta/small", sid="half", expected=75)
    assert lab.cli("-P", "custom", "--session", "half", "--recover", "-m", "beta/small").stdout.strip() == "COMPLETE"
    print("PASS configuration, HTTP and stream failures; retry and --recover")

    good = lab.config.read_text()
    lab.config.write_text('{"providers": {"x": {"base_url": "http://h", "modles": []}}}')
    assert "unknown field `modles`" in lab.cli("-P", "custom", "-p", "x", expected=1).stderr
    # A broken file concerns nobody who does not use it.
    lab.cli("-P", "codex", "--list-models")
    lab.config.write_text(json.dumps({"providers": {"beta": {"base_url": lab.beta.url}}}))
    assert "Pass -m" in lab.cli("-P", "custom", "-p", "x", expected=1).stderr
    lab.config.write_text(good)

    out = lab.cli("-P", "custom", "--list-models")
    assert "custom/alpha/think\tThinker\tctx=64k" in out.stdout and "custom/beta/vendor/big\tvendor/big\tctx=200k" in out.stdout, out
    assert "custom/beta/small\tsmall\tctx=32k" in out.stdout
    # No login anywhere: the configured endpoint is used without -P.
    assert lab.cli("-p", "x").stdout.strip() == "COMPLETE"
    assert lab.alpha.bodies()[-1]["model"] == "think"
    print("PASS file errors, model list with discovery, automatic provider and model")


def effort_overrides(lab):
    for level, flags in [("max", []), ("minimal", []), ("xhigh", ["--supervise"])]:
        lab.cli("-P", "custom", "-m", "beta/small", "-p", "probe", "--effort", level, *flags)
        assert lab.beta.bodies()[-1]["reasoning_effort"] == level
    lab.ask("beta/small", sid="defaults")
    assert "reasoning_effort" not in lab.beta.bodies()[-1]
    print("PASS explicit effort reaches the endpoint without changing defaults")


def compaction(lab):
    lab.alpha.seen.clear()
    for i in range(5):
        lab.ask("alpha/think", sid="long")
    lab.alpha.seen.clear()
    summary = [delta(content="## Progress\n- SUMMARY"), delta("stop")]
    lab.alpha.steps = [summary]
    lab.ask("alpha/think", sid="long", GAP_AUTO_COMPACT_TOKENS="1")
    compact = lab.alpha.bodies()[0]
    # The compactor asks for 16k tokens; the model accepts 9k.
    assert compact["max_tokens"] == 9000 and "tools" not in compact, compact
    for _ in range(5):
        lab.ask("alpha/think", sid="fallback")
    pref = lab.config.with_name("compaction-model.json")
    pref.write_text(json.dumps("custom/beta/small"))
    try:
        lab.alpha.seen.clear()
        lab.beta.seen.clear()
        lab.beta.steps = [(404, "application/json", '{"error":{"message":"model unavailable"}}')]
        lab.alpha.steps = [summary]
        lab.ask("alpha/think", sid="fallback", GAP_AUTO_COMPACT_TOKENS="1")
        assert [b["model"] for b in lab.beta.bodies()] == ["small"]
        fallback, turn = lab.alpha.bodies()
        assert fallback["model"] == "think" and fallback["max_tokens"] == 9000
        assert "SUMMARY" in str(turn["messages"])
        assert json.loads(pref.read_text()) == "custom/beta/small"
    finally:
        pref.unlink()
    print("PASS compaction runs on the custom endpoint within its output limit")


def resume(lab):
    lab.ask("beta/small", sid="mine")
    asked = lambda: (len(lab.alpha.bodies()), len(lab.beta.bodies()))
    before = asked()
    lab.cli("--session", "mine", "-p", "again")
    lab.cli("-c", "-p", "again")
    lab.cli("-P", "custom", "--session", "mine", "-p", "again")
    assert asked() == (before[0], before[1] + 3), "a session goes on with its own model"
    # An explicit choice wins and is what the session then remembers.
    lab.cli("-P", "custom", "-m", "alpha/think", "--session", "mine", "-p", "again")
    lab.cli("--session", "mine", "-p", "again")
    assert asked() == (before[0] + 2, before[1] + 3)
    # An interrupted run needs its model to recover; nobody has to look it up.
    lab.beta.steps = [[delta(content="half")]]
    lab.ask("beta/small", sid="cut", expected=75)
    assert lab.cli("--session", "cut", "--recover").stdout.strip() == "COMPLETE"
    good = lab.config.read_text()
    config = json.loads(good)["providers"]
    del config["beta"]
    lab.write(config)
    out = lab.cli("--session", "cut", "-p", "x")
    assert "last used custom/beta/small, which is not available. Continuing with custom/alpha/think" in out.stderr, out.stderr
    lab.config.write_text(good)
    print("PASS a resumed session keeps its model, explicit choice and missing endpoint")


def overflow(lab):
    refusal = (400, "application/json", '{"error":{"code":"1261","message":"Prompt exceeds max length"}}')
    lab.beta.steps = [refusal, OK]
    events = lab.ask("beta/small", sid="long-context")
    assert events[-1]["text"] == "COMPLETE" and any("reduced history" in e.get("message", "") for e in events), events
    print("PASS a differently worded context overflow is retried with less history")


class Acp:
    """A client that keeps every line the server sent."""

    def __init__(self, lab, *args):
        self.proc = subprocess.Popen([str(BINARY), "--acp", *args], cwd=lab.wd, env=lab.env, text=True,
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        self.lines, self.count = [], 0
        threading.Thread(target=lambda: [self.lines.append(json.loads(x)) for x in self.proc.stdout], daemon=True).start()

    def send(self, method, **params):
        self.count += 1
        self.proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.count, "method": method, "params": params}) + "\n")
        self.proc.stdin.flush()
        return self.count

    def wait(self, check):
        for _ in range(400):
            found = [x for x in list(self.lines) if check(x)]
            if found:
                return found[-1]
            time.sleep(.02)
        raise AssertionError(("nothing matched", self.lines[-5:]))

    def call(self, method, **params):
        number = self.send(method, **params)
        reply = self.wait(lambda x: x.get("id") == number)
        assert "result" in reply, reply
        return reply["result"]

    def updates(self, kind):
        return [x["params"]["update"] for x in self.lines if x.get("params", {}).get("update", {}).get("sessionUpdate") == kind]


def option(options, name):
    return next((o for o in options if o["id"] == name), None)


def values(options, name):
    return [o["value"] for o in option(options, name)["options"]]


def acp(lab):
    make_fake_codex_auth(lab.home)
    client = Acp(lab, "-P", "custom", "--effort", "high")
    try:
        caps = client.call("initialize", protocolVersion=1)["agentCapabilities"]
        assert caps["promptCapabilities"]["image"] is True
        new = client.call("session/new", cwd=str(lab.wd), mcpServers=[])
        sid, options = new["sessionId"], new["configOptions"]
        # Usable at once; the models found by asking the servers follow.
        assert option(options, "model")["currentValue"] == "custom/alpha/think"
        assert values(options, "thought_level") == ["default", "off", "high", "max"]
        assert option(options, "thought_level")["currentValue"] == "high"
        client.wait(lambda x: "custom/beta/vendor/big" in json.dumps(x) and "codex/gpt-5.5" in json.dumps(x))
        listed = values(client.updates("config_option_update")[-1]["configOptions"], "model")
        assert listed[0] == "custom/alpha/think" and len(listed) == len(set(listed)), listed

        choose = lambda name, value: client.call("session/set_config_option", sessionId=sid, configId=name, value=value)["configOptions"]
        say = lambda *blocks: client.call("session/prompt", sessionId=sid, prompt=[
            {"type": "text", "text": b} if isinstance(b, str) else b for b in blocks])
        assert option(choose("thought_level", "max"), "thought_level")["currentValue"] == "max"
        assert say("hello")["stopReason"] == "end_turn"
        assert lab.alpha.bodies()[-1]["reasoning_effort"] == "max"
        # Typed or chosen, both ways stay in step.
        say("/effort high")
        assert option(client.updates("config_option_update")[-1]["configOptions"], "thought_level")["currentValue"] == "high"
        choose("thought_level", "default")
        say("hello")
        assert "reasoning_effort" not in lab.alpha.bodies()[-1]
        for name, value in (("model", "custom/nope/x"), ("thought_level", "low"), ("speed", "fast")):
            number = client.send("session/set_config_option", sessionId=sid, configId=name, value=value)
            assert client.wait(lambda x: x.get("id") == number)["error"]["code"] == -32602
        assert option(choose("model", "custom/alpha/fixed"), "thought_level") is None
        print("PASS ACP config options: models, thinking effort, dependent and invalid values")

        # Chosen while a turn runs: that turn ends where it began.
        release = threading.Event()
        lab.alpha.steps = [lambda body: release.wait(20) and OK]
        number, before = client.send("session/prompt", sessionId=sid, prompt=[{"type": "text", "text": "slow"}]), len(lab.beta.bodies())
        while lab.alpha.bodies()[-1]["messages"][-1]["content"] != "slow":
            time.sleep(.02)
        assert option(choose("model", "custom/beta/small"), "model")["currentValue"] == "custom/beta/small"
        release.set()
        client.wait(lambda x: x.get("id") == number)
        assert len(lab.beta.bodies()) == before

        png = {"type": "image", "mimeType": "image/png", "data": base64.b64encode(make_1x1_png()).decode()}
        say("what is this", png, {"type": "image", "mimeType": "image/png", "data": "bm8="})
        sent = lab.beta.bodies()[-1]["messages"][-1]["content"]
        assert sent[0]["text"].startswith("what is this\n[Image omitted") and len(sent) == 2, sent
        assert sent[1]["image_url"]["url"].startswith("data:image/png;base64,")
        say(png)
        assert lab.beta.bodies()[-1]["messages"][-1]["content"][0]["text"] == "See the attached image."
        choose("model", "custom/alpha/think")
        say("and now")
        assert "image_url" not in json.dumps(lab.alpha.bodies()[-1]) and "text only" in json.dumps(lab.alpha.bodies()[-1])
        print("PASS ACP switches during a turn, images, unusable image, text-only model")
        choose("model", "custom/beta/small")
        say("last")
    finally:
        client.proc.kill()
        client.proc.wait()
    client = Acp(lab, "-P", "codex")
    try:
        client.call("initialize", protocolVersion=1)
        loaded = client.call("session/load", sessionId=sid, cwd=str(lab.wd), mcpServers=[])
        assert option(loaded["configOptions"], "model")["currentValue"] == "custom/beta/small"
        assert [u["content"]["type"] for u in client.updates("user_message_chunk")].count("image") == 2
        client.call("session/prompt", sessionId=sid, prompt=[{"type": "text", "text": "more"}])
        assert lab.beta.bodies()[-1]["messages"][-1]["content"] == "more"
        assert json.dumps(lab.beta.bodies()[-1]).count("image_url\": {") == 2, "images stay in the history"
    finally:
        client.proc.kill()
    (lab.home / ".gap-harness/auth.json").unlink()
    print("PASS ACP session/load brings back model and images")


def tui(lab):
    make_fake_codex_auth(lab.home)
    sock = str(lab.home / "sock")
    model_filter = "Filter by model name or ID"

    def tm(*args):
        return subprocess.check_output(["tmux", "-S", sock, *args], text=True)

    def screen(*expect, absent=()):
        for _ in range(100):
            text = tm("capture-pane", "-t", "main", "-p")
            flat = text.replace("\n", "")
            if all(e in flat for e in expect) and not any(a in flat for a in absent):
                return text
            time.sleep(.05)
        raise AssertionError((expect, absent, text))

    def send(*keys):
        tm("send-keys", "-t", "main", *keys)
        time.sleep(.2)

    def start(*args):
        subprocess.run(["tmux", "-S", sock, "kill-session", "-t", "main"], capture_output=True)
        env = [f"{k}={lab.env[k]}" for k in ("HOME", "ALPHA_KEY", "GAP_NETWORK_RETRIES", "NO_PROXY", "CODEX_BASE_URL")]
        tm("new-session", "-d", "-s", "main", "-c", str(lab.wd), "-x", "130", "-y", "36",
           shlex.join(["env", *env, str(BINARY), *args]))
        screen("READY")

    levels = lab.home / ".gap-harness/model-thinking-levels.json"
    saved_levels = lambda: json.loads(levels.read_text())

    def ask():
        """Send a message and return the request body it caused."""
        count = len(lab.alpha.bodies())
        send("hello", "Enter")
        for _ in range(100):
            if len(lab.alpha.bodies()) > count:
                screen("READY")
                return lab.alpha.bodies()[-1]
            time.sleep(.05)
        raise AssertionError("no request arrived")

    tm("new-session", "-d", "-s", "anchor", "sleep 300")
    try:
        lab.ask("beta/small", sid="mine2")
        start("-P", "codex", "-m", "gpt-5.5")
        send("/model", "Enter")
        # Current provider first, then the endpoints, listed or discovered.
        screen("codex/gpt-6.3-astra")
        send("beta")
        view = screen("custom/beta/vendor/big", "200k", "custom/beta/small", absent=["codex/gpt-6"])
        assert any("custom/beta/vendor/big" in line and "200k" in line for line in view.splitlines()), view
        send("BSpace", "BSpace", "BSpace", "BSpace")
        send("thinker")
        view = screen("custom/alpha/think", "64k")
        assert any("custom/alpha/think" in line and "64k" in line for line in view.splitlines()), view
        send("Enter")
        screen("Switched model to custom/alpha/think", "· custom/alpha/think ·")
        print("PASS /model lists configured and discovered models and switches provider")

        send("/subagent-model", "Enter")
        screen("All: inherit", "Worker: inherit", "Explore: inherit")
        send("alpha/think", "Enter")
        screen("All: alpha/think", "Worker: inherit")
        send("Tab", *(["BSpace"] * len("alpha/think")), "beta/small", "Enter")
        screen("All: alpha/think", "Worker: beta/small", "Explore: inherit")
        send("Tab", *(["BSpace"] * len("beta/small")), "vendor/big", "Enter")
        screen("All: alpha/think", "Worker: beta/small", "Explore: beta/vendor/big")
        send("Escape")
        screen("READY", absent=["Subagent Models", "Explore: beta/vendor/big"])
        print("PASS /subagent-model applies all three roles without closing until Esc")

        body = ask()
        assert "thinking" not in body and "reasoning_effort" not in body, body
        send("BTab")
        screen("Thinking level: high", "custom/alpha/think high")
        assert ask()["reasoning_effort"] == "high"
        send("BTab")
        screen("custom/alpha/think max")
        assert ask()["reasoning_effort"] == "max"
        send("BTab")
        screen("custom/alpha/think off")
        body = ask()
        assert body["thinking"] == {"type": "disabled"} and "reasoning_effort" not in body, body
        send("BTab")
        screen("custom/alpha/think high")
        assert saved_levels()["custom/alpha/think"] == "high"
        print("PASS Shift+Tab cycles the configured levels and changes the request")

        send("/model custom/alpha/fixed", "Enter")
        screen("Model set to custom/alpha/fixed")
        send("BTab")
        screen("Thinking fixed: off")
        send("/model beta/small", "Enter")
        screen("· custom/beta/small ·")
        send("BTab")
        screen("custom/beta/small low")
        send("/effort alpha/think max", "Enter")
        screen("Thinking effort for custom/alpha/think set to max")
        print("PASS fixed and default levels, /effort for another custom model")

        # Switching during a turn: the running one ends where it began.
        release = threading.Event()
        lab.beta.steps = [lambda body: release.wait(20) and OK]
        send("slow", "Enter")
        screen("WORKING")
        send("/model alpha/think", "Enter")
        screen("Model set to alpha/think (thinking: max)")
        release.set()
        screen("READY")
        assert lab.beta.bodies()[-1]["messages"][-1]["content"] == "slow"
        assert ask()["reasoning_effort"] == "max"
        print("PASS switching while a turn runs")

        send("/model", "Enter")
        screen(model_filter)
        send("thinker")
        send("C-s")
        screen("Default model set to custom/alpha/think")
        start()
        screen("custom/alpha/think max")
        print("PASS default model and level survive a restart")

        send("/compact-model", "Enter")
        screen("Compaction model ·", "custom/beta/small", "codex/gpt-6")
        send("small", "Enter")
        screen("Compaction model set to custom/beta/small")
        start()
        screen("custom/alpha/think max", "(compact:custom/beta/small)")
        send("/model", "Enter")
        screen(model_filter)
        send("5.5")
        screen("codex/gpt-5.5")  # Provider catalogs arrive independently.
        send("Enter")
        screen("Switched model to codex/gpt-5.5", "(compact:custom/beta/small)")
        send("/provider custom", "Enter")
        screen("Switched provider to custom (model=alpha/think", "(compact:custom/beta/small)")
        send("/compact-model clear", "Enter")
        screen("Cleared custom compaction model", absent=["(compact:custom/beta/small)"])
        send("/login", "Enter")
        screen("Custom endpoints use API keys")
        print("PASS compaction model, way back to Codex, /provider and /login")

        # /resume goes back to the model of that session.
        send("/provider codex", "Enter")
        screen("Switched provider to codex")
        send("/resume mine2", "Enter")
        screen("Switched to custom/beta/small, the model this session used last", "· custom/beta/small")
        start("--session", "mine2")
        screen("· custom/beta/small")
        print("PASS /resume and --session bring back the model")

        # A server that never answers does not hold up the others.
        silent = socket.socket()
        silent.bind(("127.0.0.1", 0))
        silent.listen(5)
        config = json.loads(lab.config.read_text())["providers"]
        lab.write({**config, "aaa": {"base_url": f"http://127.0.0.1:{silent.getsockname()[1]}/v1"}})
        started = time.time()
        send("/model", "Enter")
        screen(model_filter, "loading…", "custom/alpha/think", "custom/beta/small")
        assert time.time() - started < 3
        send("thinker", "Enter")
        screen("Switched model to custom/alpha/think")
        silent.close()
        lab.write(config)
        print("PASS /model opens before a silent server gives up")

        # An edit applies at once, and one dead endpoint does not hide the others.
        config = json.loads(lab.config.read_text())["providers"]
        config["gone"] = {"base_url": "http://127.0.0.1:9/v1"}
        config["beta"]["models"] = ["added-later"]
        lab.write(config)
        send("/model", "Enter")
        screen("beta/added-later")
        send("Escape")
        screen("Failed to list models: gone:")
        lab.write({"beta": {"base_url": lab.beta.url}})
        send("/provider codex", "Enter")
        screen("Switched provider to codex")
        (lab.home / ".gap-harness/default-model.json").unlink()
        start("-P", "custom")
        send("/provider custom", "Enter")
        screen(model_filter, "beta/vendor/big")
        send("Escape")
        lab.config.unlink()
        start("-P", "codex")
        send("/model", "Enter")
        screen("gpt-6.3-astra", absent=["codex/gpt-6.3-astra", "custom/"])
        print("PASS live edits, unreachable endpoint, discovery-only provider, unchanged without a file")
    finally:
        subprocess.run(["tmux", "-S", sock, "kill-server"], capture_output=True)


def main():
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        for part in (headless, failures, resume, overflow, compaction, effort_overrides, acp, deadline_prefix, resident_history, cache_reports, stale_preview, padded_edit, edit_drafts, tui):
            part(lab)
    print("ALL PASS")


if __name__ == "__main__":
    main()
