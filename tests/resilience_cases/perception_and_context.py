from pathlib import Path
import base64
import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
import time

from .harness import BINARY, DONE, OK, bash, call, case, text, wait_for

# --- Perception: what a tool result tells the model -------------------------

@case
def timeout_keeps_the_output_already_produced(lab):
    lab.run([[bash("echo CLUE-42; echo ERR-43 >&2; sleep 30", timeout=1), DONE], OK])
    out = lab.output()
    assert "timed out" in out and "CLUE-42" in out and "ERR-43" in out, out
    assert "1200s" in out and "bg_task" not in out, out


@case
def leftover_child_holding_the_pipe_keeps_output(lab):
    lab.run([[bash("echo RESULT-77; sleep 5 &"), DONE], OK])
    assert "RESULT-77" in lab.output(), lab.output()


@case
def edit_leaves_untouched_line_endings_alone(lab):
    file = lab.wd / "mixed.txt"
    file.write_bytes(b"one\ntwo\r\nthree\nfour\n")
    lab.run([[call("edit", path="mixed.txt", edits=[{"oldText": "three", "newText": "THREE"}]), DONE], OK])
    assert file.read_bytes() == b"one\ntwo\r\nTHREE\nfour\n", file.read_bytes()


@case
def edit_accepts_a_unique_fragment_of_a_line(lab):
    file = lab.wd / "a.rs"
    file.write_text("fn main() { let port = 80; }\n")
    lab.run([[call("edit", path="a.rs", edits=[{"oldText": "port = 80", "newText": "port = 8080"}]), DONE], OK])
    assert file.read_text() == "fn main() { let port = 8080; }\n", lab.output()


@case
def edit_does_not_make_the_rest_of_a_file_read(lab):
    path = lab.wd / "partial.txt"
    path.write_text("first\nsecond\nprotected\n")
    def edit(**op):
        return [call("edit", path=path.name, edits=[op]), DONE]

    lab.run([[call("read", path=path.name, limit=1), DONE],
             edit(startLine=1, newText="FIRST"),
             edit(startLine=3, newText="BLIND"),
             [call("read", path=path.name, offset=3, limit=1), DONE],
             edit(startLine=3, newText="verified"),
             edit(startLine=1, newText="again"), OK])
    assert "Unread or truncated" in lab.output(-4), lab.output(-4)
    assert path.read_text() == "again\nsecond\nverified\n"


@case
def blind_overwrite_is_reported_and_recoverable(lab):
    file = lab.wd / "cfg"
    file.write_text("seen\n")
    lab.run([[call("read", path="cfg"), DONE], [bash("echo HUMAN > cfg"), DONE],
             [call("write", path="cfg", content="mine\n"), DONE],
             [call("read", path="cfg"), DONE],
             [call("write", path="cfg", content="mine\n"), DONE],
             [call("undo", action="undo", path="cfg"), DONE], OK], GAP_RAW_WRITE="0")
    outputs = [x["output"] for x in lab.bodies[-1]["input"] if x.get("type") == "function_call_output"]
    assert "changed since" in outputs[-4], outputs[-4]
    assert "restored" in outputs[-1], outputs[-1]
    assert file.read_text() == "HUMAN\n"


@case
def truncated_shell_output_can_be_recalled_without_rerunning(lab):
    (lab.wd / "payload").write_text("a" * 40000 + "MIDDLE-ONLY" + "b" * 40000)

    def recall():
        preview = lab.output()
        assert "MIDDLE-ONLY" not in preview
        assert "history_ref" not in {tool["name"] for tool in lab.bodies[-1]["tools"]}
        args, _ = json.JSONDecoder().raw_decode(preview.split("history_ref(", 1)[1])
        return [call("history_ref", entryId=args["entryId"], offset=40000), DONE]

    lab.run([[bash("cat payload; rm payload"), DONE], recall, OK])
    assert "history_ref" in {tool["name"] for tool in lab.bodies[-1]["tools"]}
    assert not (lab.wd / "payload").exists()
    assert "MIDDLE-ONLY" in lab.output()


@case
def edit_rejects_unsafe_guesses_and_replaces_literal_fragments(lab):
    path = lab.wd / "sample"
    original = "def f():\n    if ok:\n        work()\na\na = a\nold"
    path.write_text(original)
    invalid = [dict(oldText="old"), dict(oldText="old", newText=None),
               dict(oldText="old", newText="b", startLine=1),
               dict(oldText="old", newText="b\x00"),
               dict(oldText="if ok:\n  work()", newText="if ok:\n  other()")]
    lab.run([[call("edit", path=path.name, edits=[dict(oldText="def f():", newText="bad"), op]), DONE]
             for op in invalid] + [OK])
    assert path.read_text() == original
    assert all(
        "Error:" in lab.output(-i) or "Nothing written." in lab.output(-i)
        for i in range(1, len(invalid) + 1)
    )
    lab.run([[call("edit", path=path.name, edits=[dict(oldText="a", newText="b", replaceAll=True),
              dict(oldText="old", newText="new\n")]), DONE], OK], sid="good")
    assert path.read_text() == original.replace("a", "b").replace("old", "new\n")


@case
def edit_large_diff_recall_does_not_mark_a_hidden_line_as_read(lab):
    path = lab.wd / "big"
    path.write_text("x" * 20000 + "MIDDLE-ONLY" + "x" * 20000 + "MARK\n")

    def recall():
        preview = lab.output()
        assert len(preview) < 10000 and "MIDDLE-ONLY" not in preview
        assert "history_ref" not in {tool["name"] for tool in lab.bodies[-1]["tools"]}
        args, _ = json.JSONDecoder().raw_decode(preview.split("history_ref(", 1)[1])
        assert args["entryId"].startswith("edit-output:")
        return [call("history_ref", entryId=args["entryId"], offset=19000), DONE]

    lab.run([[call("edit", path=path.name, edits=[dict(oldText="MARK", newText="NEW")]), DONE],
             recall, [call("edit", path=path.name, edits=[dict(startLine=1, newText="blind")]), DONE], OK])
    assert "history_ref" in {tool["name"] for tool in lab.bodies[-1]["tools"]}
    assert "MIDDLE-ONLY" in lab.output(-2)
    assert "Unread or truncated" in lab.output(), lab.output()[:200]
    assert path.read_text().endswith("NEW\n")


@case
def huge_line_cannot_flood_the_context(lab):
    (lab.wd / "min.js").write_text("x" * 3_000_000)
    lab.run([[call("read", path="min.js"), DONE], OK])
    assert len(lab.output()) < 100_000 and "truncated" in lab.output(), len(lab.output())


@case
def reading_a_fifo_does_not_hang(lab):
    os.mkfifo(lab.wd / "pipe")
    lab.run([[call("read", path="pipe"), DONE], OK], timeout=8)
    assert "regular file" in lab.output(), lab.output()


@case
def jobs_say_what_they_are_running(lab):
    lab.run([[call("bg_task", action="start", command="sleep 1; echo NIGHTLY"), DONE], OK])
    lab.run([[call("bg_task", action="list"), DONE], OK])
    record = json.loads(lab.output())[0]
    assert "NIGHTLY" in record["command"] and record["cwd"] and record["started_at"], record


# --- Evidence ----------------------------------------------------------------

def recovered_checks(lab, *steps, **env):
    lab.run([[*step, DONE] for step in steps] + [(503, "down")], 75, **env)
    lab.run([OK], recover=True)
    return "\n".join(part["text"] for item in lab.bodies[-1]["input"]
                     if item.get("role") == "user" for part in item["content"]
                     if part.get("type") == "input_text" and "GAP evidence update" in part["text"])


@case
def check_behind_cd_prefix_is_observed(lab):
    sub = lab.wd / "sub"
    sub.mkdir()
    (sub / "test_ok.py").write_text("import unittest\nclass T(unittest.TestCase):\n    def test_a(self): pass\n")
    out = recovered_checks(lab, [bash("cd sub && python3 -m unittest 2>&1")])
    assert "Unknown · passed" in out and "python3 -m unittest" in out and "[cwd " in out, out


@case
def timed_out_check_is_not_reported_as_failed(lab):
    bindir = lab.wd / "bin"
    bindir.mkdir()
    (bindir / "pytest").write_text("#!/bin/sh\nsleep 20\n")
    (bindir / "pytest").chmod(0o755)
    out = recovered_checks(lab, [bash("pytest", timeout=1)],
                           PATH=f"{bindir}:{os.environ['PATH']}", BASH_ENV="/dev/null")
    line = next(l for l in out.splitlines() if "pytest" in l)
    assert "unknown" in line and "failed" not in line, out


@case
def background_check_counts_as_evidence(lab):
    (lab.wd / "test_ok.py").write_text("import unittest\nclass T(unittest.TestCase):\n    def test_a(self): pass\n")
    def wait_for_job():
        return [call("bg_task", action="wait", id=json.loads(lab.output())["id"], timeout=10), DONE]

    lab.run([[call("bg_task", action="start", command="python3 -m unittest"), DONE],
             wait_for_job, (503, "down")], 75)
    lab.run([OK], recover=True)
    seen = str(lab.bodies[-1]["input"])
    assert "Unknown · passed (ran in background; files may have changed meanwhile) · python3 -m unittest" in seen, seen


# --- Context -----------------------------------------------------------------

@case
def upgraded_catalog_window_and_explicit_threshold(lab):
    # The old Ctrl+S snapshot predates a window upgrade on the same ID.
    model = "future-model"
    (lab.home / ".gap-harness/default-model.json").write_text(json.dumps(
        {"provider": "codex", "id": model, "context_window": 128000}))
    catalog = lab.home / ".pi/agent"
    catalog.mkdir(parents=True, exist_ok=True)
    (catalog / "models.json").write_text(json.dumps({"providers": {"openai-codex": {
        "models": [{"id": model, "contextWindow": 1000000}]}}}))
    lab.env.pop("GAP_AUTO_COMPACT_TOKENS", None)
    (lab.wd / "note").write_text("keep me")
    def warm():
        usage = {"type": "response.completed", "response": {
            "usage": {"input_tokens": 320000, "output_tokens": 32}}}
        return [[call("read", path="note"), usage] for _ in range(4)]

    lab.run(warm() + [OK], extra=("--effort", "max", "--timeout", "90"))
    assert len(lab.bodies) == 5 and all(b.get("tools") for b in lab.bodies)
    assert all(b["model"] == model and b["reasoning"]["effort"] == "max" for b in lab.bodies)
    assert all("verbosity" not in b.get("text", {}) for b in lab.bodies)
    assert "Hard timeout" in str(lab.bodies[0]["input"])
    lab.run(warm() + [[text("SUMMARY"), DONE], OK], sid="override", GAP_AUTO_COMPACT_TOKENS="240000")
    assert "SUMMARY" in str(lab.bodies[-1]["input"])


@case
def request_survives_compaction_verbatim(lab):
    prompt = "Audit the parser. " + "detail " * 2000 + "MIDDLE-RULE" + "detail " * 2000 + "FINAL-CONSTRAINT: never touch vendor/"
    plan = [[bash(f"echo step{i}"), DONE] for i in range(4)] + [[text("SUMMARY"), DONE], OK]
    lab.run(plan, prompt=prompt, GAP_AUTO_COMPACT_TOKENS="1", GAP_VERBOSITY="low")
    assert "text" not in lab.bodies[-2] and lab.bodies[-1]["text"] == {"verbosity": "low"}
    assert "SUMMARY" in str(lab.bodies[-1]["input"])
    for body in lab.bodies[-2:]:
        assert prompt in str(body["input"]), "original request shortened before or after compaction"


@case
def compactor_sees_the_commands_that_ran(lab):
    plan = [[bash(f"echo out{i}; : MARK-{i}"), DONE] for i in range(4)] + [[text("SUMMARY"), DONE], OK]
    lab.run(plan, GAP_AUTO_COMPACT_TOKENS="1")
    assert "MARK-0" in str(lab.bodies[-2]["input"]), "summarizer never saw the command"


@case
def failed_compaction_is_not_retried_every_step(lab):
    warm = [[bash("true"), DONE] for _ in range(4)]
    plan = warm + [(400, "summarizer rejected")]
    plan += [[bash(f"echo s{i}"), DONE] for i in range(3)] + [OK]
    lab.run(plan, GAP_AUTO_COMPACT_TOKENS="1")
    assert not lab.steps and len(lab.bodies) == len(plan)




@case
def tiny_threshold_keeps_recent_results_after_summary(lab):
    warm = [[bash(f"echo keep-{i}"), DONE] for i in range(4)]
    more = [[bash(f"echo new-{i}"), DONE] for i in range(4)]
    lab.run(warm + [[text("SUMMARY"), DONE]] + more + [OK], GAP_AUTO_COMPACT_TOKENS="1")
    last = str(lab.bodies[-1]["input"])
    assert "keep-1" in last and "new-0" in last and "new-3" in last
    assert "temporarily reduced" not in last
    assert len(lab.bodies) == 10


@case
def tiny_threshold_does_not_resummarize_same_turn(lab):
    # Even enough fresh data to exceed the old cooldown must not buy another
    # summary. Check the returned range, not the much larger requested limit.
    (lab.wd / "log.txt").write_text("one\ntwo\nthree\n")
    warm = [[call("read", path="log.txt", offset=2, limit=100), DONE]]
    warm += [[bash("echo small"), DONE] for _ in range(3)]
    more = [[bash("printf '%08000d' 1"), DONE] for _ in range(8)]
    lab.run(warm + [[text("FIRST"), DONE]] + more + [OK], GAP_AUTO_COMPACT_TOKENS="1")
    assert len(lab.bodies) == 14
    last = str(lab.bodies[-1]["input"])
    assert "FIRST" in last and "Read progress this turn" in last
    assert "log.txt (3 lines, showing 2..3)" in last
    assert "temporarily reduced" not in last


@case
def provider_overflow_still_reduces_after_early_summary(lab):
    warm = [[bash(f"echo step-{i}"), DONE] for i in range(4)]
    lab.run(warm + [[text("SUMMARY"), DONE], (400, "context_length_exceeded"), OK],
            GAP_AUTO_COMPACT_TOKENS="1")
    assert "temporarily reduced" not in str(lab.bodies[-2]["input"])
    assert "temporarily reduced" in str(lab.bodies[-1]["input"])


@case
def full_history_keeps_old_outputs_images_and_edit_views(lab):
    # Cross the former 24k protected tail and 14k batch without hitting the window.
    (lab.wd / 'pixel.png').write_bytes(base64.b64decode(
        'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII='))
    original = ''.join(f'{i:03d} ' + 'a' * 94 + '\n' for i in range(240))
    (lab.wd / 'lines.txt').write_text(original)
    plan = [[call('read', path='lines.txt', limit=240), DONE]]
    plan += [[call('read', path='pixel.png'), DONE] for _ in range(4)]
    plan += [[bash(f"printf '%07500d middle-{i} %07500d' 1 2"), DONE] for i in range(14)]
    lab.run(plan + [[call('edit', path='lines.txt', edits=[dict(startLine=120, newText='changed')]), DONE], OK])
    assert len(lab.bodies) == len(plan) + 2
    assert (lab.wd / 'lines.txt').read_text().splitlines()[119] == 'changed'
    assert '119 ' + 'a'*94 in lab.output(0, -2)
    assert any(p['type'] == 'input_image' for p in lab.output(1, -2))
    for i in range(len(plan)):
        assert lab.output(i, i+1) == lab.output(i, -2), i
    assert 'middle-0' in lab.output(5, -2)
    assert 'temporarily reduced' not in str(lab.bodies[-2]['input'])

@case
def edit_preview_retry_accepts_alias_but_refuses_ambiguous_flags(lab):
    for index, flags in enumerate([{"dry_run": False}, {"dryRun": False, "dry_run": True}]):
        name = f"preview-{index}"
        (lab.wd / name).write_text("old")
        lab.run([[call("edit", path=name, edits=[dict(oldText="old", newText="ok")], dry_run=True), DONE],
                 [call("edit", retry="c_1_0", **flags), DONE], OK], sid=name)
        if index:
            assert "Specify only one" in lab.output() and (lab.wd / name).read_text() == "old"
        else:
            assert (lab.wd / name).read_text() == "ok"


@case
def mcp_dead_list_reconnects_and_answers_ping(lab):
    src = lab.wd / "server.py"
    src.write_text("""import json, pathlib, sys
starts = pathlib.Path(__file__).with_name('starts')
starts.write_text((starts.read_text() if starts.exists() else '') + 'x')
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req:
        continue
    if req['method'] == 'tools/list':
        if starts.read_text() == 'x':
            break
        print(json.dumps(dict(jsonrpc='2.0', id=req['id'], method='ping')), flush=True)
        assert json.loads(sys.stdin.readline())['result'] == {}
    print(json.dumps(dict(jsonrpc='2.0', id=req['id'], result={'tools':[{'name':'ping','inputSchema':{}}]})), flush=True)
""")
    cfg = lab.wd / "connections.json"
    transport = dict(type="stdio", command=sys.executable, args=[str(src)])
    cfg.write_text(json.dumps({"connections": [dict(name="probe", timeout_secs=3, transport=transport)]}))
    proc = lab.run([[call("mcp_search", query="ping"), DONE] for _ in range(2)] + [OK],
                   GAP_CONNECTIONS_PATH=str(cfg))
    assert [e["isError"] for e in map(json.loads, proc.stdout.splitlines()) if e["type"] == "tool_end"] == [True, False]
    assert (lab.wd / "starts").read_text() == "xx" and 'server="probe" tool="ping"' in lab.output()


@case
def repeated_413_preserves_current_image_and_stops(lab):
    lab.run([OK])
    log = lab.log()
    entries = [json.loads(x) for x in log.read_text().splitlines()]
    for i, entry in enumerate(entries):
        msg = entry.get("message", {})
        if msg.get("role") == "user":
            msg["images"] = [dict(mime_type="image/png", data="iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")]
        if msg.get("role") == "assistant":
            break
    log.write_text("".join(json.dumps(e) + "\n" for e in entries[:i]))
    proc = lab.run([(413, "context_length_exceeded")] * 4, expected=1, recover=True)
    assert len(lab.bodies) == 2 and all("input_image" in str(b) for b in lab.bodies)
    assert "Resize the image" in proc.stdout + proc.stderr


@case
def web_fetch_refuses_nonpublic_targets(lab):
    for index, url in enumerate(["http://localhost./", "http://[::ffff:127.0.0.1]/"]):
        proc = lab.run([[call("web_fetch", url=url), DONE], OK], sid=f"blocked-{index}")
        assert "Refusing to fetch" in lab.output()
        assert any(e.get("isError") for e in map(json.loads, proc.stdout.splitlines()) if e["type"] == "tool_end")


@case
def web_fetch_routes_each_hop_through_environment_proxy(lab):
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    # A public IP literal passes destination validation without external DNS.
    # The stub proxy records these requests and never forwards them.
    host = "1.1.1.1"
    origin = f"http://{host}"
    seen = []

    class Proxy(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_CONNECT(self):
            seen.append(self.path)
            self.send_error(502)

        def do_GET(self):
            seen.append(self.path)
            destinations = {
                f"{origin}/start": "/ok",
                f"{origin}/private": "http://127.0.0.1/",
                f"{origin}/bypass": "http://direct.invalid/",
            }
            if self.path in destinations:
                self.send_response(302)
                self.send_header("Location", destinations[self.path])
                self.end_headers()
            else:
                self.send_response(200)
                self.send_header("Content-Type", "text/plain")
                self.end_headers()
                self.wfile.write(b"proxy reached")

    with ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            proxy = f"http://localhost:{server.server_port}"
            for key in list(lab.env):
                if key.lower() in ("http_proxy", "https_proxy", "all_proxy", "no_proxy"):
                    del lab.env[key]
            routes = dict(HTTP_PROXY=proxy, HTTPS_PROXY=proxy, NO_PROXY="127.0.0.1,direct.invalid")
            urls = [f"{origin}/{path}" for path in ("start", "private", "bypass")]
            urls += [f"https://{host}/", "http://fetch.invalid/"]
            lab.run([[call("web_fetch", url=url), DONE] for url in urls] + [OK], **routes)
            assert seen == [urls[0], f"{origin}/ok", *urls[1:3], f"{host}:443"], seen
            assert "proxy reached" in lab.output(0)
            assert "Refusing to fetch" in lab.output(1)
            assert "proxy reached" not in lab.output(2)
            assert "proxy reached" not in lab.output(4)
            lab.run([[call("web_fetch", url=urls[0]), DONE], OK], sid="fallback",
                    all_proxy=proxy, no_proxy="127.0.0.1")
            assert "proxy reached" in lab.output()
        finally:
            server.shutdown()


@case
def write_requires_full_read_and_does_not_create_an_edit_draft(lab):
    target = lab.wd / "stub"
    target.write_text("old\nmore\n")
    payload = "implementation\n" * 400
    lab.run([[call("write", path="created", content=payload), DONE],
             [call("write", path="stub", content="new\n"), DONE],
             [call("read", path="stub"), DONE],
             [call("write", path="stub", content="new\n"), DONE], OK], GAP_RAW_WRITE="0")
    assert 'full read' in lab.output(-3) and '[edit draft' not in lab.output(-3)
    assert target.read_text() == "new\n" and (lab.wd / "created").read_text() == payload


@case
def edit_retry_after_independent_write(lab):
    (lab.wd / "stub").write_text("old")
    lab.run([[call("write", path="created", content="keep"), DONE],
             [call("edit", path="stub", edits=[dict(oldText="missing", newText="fixed")]), DONE],
             [call("edit", retry="c_2_0", fixes=[dict(file=1, op=1, oldText="old")]), DONE], OK],
            GAP_RAW_WRITE="0")
    assert (lab.wd / "stub").read_text() == "fixed" and (lab.wd / "created").read_text() == "keep"


@case
def oversized_write_can_switch_to_local_patch(lab):
    target = lab.wd / "large"
    target.write_text("unchanged\n" * 120 + "old\n")
    lab.run([[call("write", path="created", content="keep"), DONE],
             [call("write", path="large", content="unsafe"), DONE],
             [call("edit", path="large", edits=[dict(oldText="old", newText="new")]), DONE], OK],
            GAP_RAW_WRITE="0")
    assert 'exceeds 120 lines' in lab.output(-2)
    assert target.read_text() == "unchanged\n" * 120 + "new\n"
    assert (lab.wd / "created").read_text() == "keep"


@case
def mcp_discovery_separates_names_without_retrying_calls(lab):
    src = lab.wd / "catalog.py"
    src.write_text(r"""import json, sys
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req:
        continue
    reply = dict(jsonrpc='2.0', id=req['id'], result={})
    method = req['method']
    if method == 'tools/list':
        names = ['status', 'probe.real', 'real', 'a', 'b', 'c', 'd']
        schema = {'type':'object', 'properties': {'limit':{'type':'integer'}, 'pattern':{'type':'string'},
                  'mode':{'enum':['raw','text']}, 'paths':{'type':'array','items':{'type':'string'}}},
                  'required':['pattern']}
        reply['result'] = {'tools': [{'name': n, 'inputSchema': schema if n == 'real' else {}} for n in names]}
    if method == 'tools/call':
        name = req['params']['name']
        if name == 'real':
            if 'glob' in req['params']['arguments']:
                reply['result'] = {'isError':True,'content':[{'type':'text','text':'invalid args'}]}
            else:
                del reply['result']
                reply['error'] = {'code':-32602,'message':'invalid params'}
        elif name == 'probe.status':
            del reply['result']
            reply['error'] = {'code': -32602, 'message': 'Tool probe.status not found'}
        else:
            reply['result'] = {'content': [{'type': 'text', 'text': 'called ' + name}]}
        method = name
    with open('rpc.log', 'a') as f:
        print(method, file=f)
    print(json.dumps(reply), flush=True)
""")
    cfg = lab.wd / "connections.json"
    cfg.write_text(json.dumps({"mcpServers": {"probe": {"command": sys.executable, "args": [str(src)]}}}))
    calls = [{"tool": name} for name in ("probe.status", "probe.real", "status")]
    lab.run([[call("mcp_search", server="probe"), DONE],
             [call("mcp_call", server="probe", calls=calls, stop_on_error=False), DONE],
             [call("mcp_call", server="probe", tool="real", arguments={"glob":"*"}), DONE],
             [call("mcp_call", server="probe", tool="real", arguments={}), DONE],
             [call("mcp_call", server="probe", calls=[{"tool":"status"}, {"tool":"real","args":{}}]), DONE],
             [call("mcp_call", server="probe", tool="real", arguments="{}"), DONE],
             [call("mcp_call", server="probe", tool="real", glob="*"), DONE], OK],
            GAP_CONNECTIONS_PATH=str(cfg))
    listing = lab.output(body=1)
    assert 'server="probe" tool="status"' in listing and "  schema:" not in listing
    assert 'server="probe" tool="probe.real"' in listing
    signature = "pattern*:string, limit:integer, mode:raw|text, paths:string[]"
    assert signature in listing, listing
    assert 'Use server="probe" tool="status"' in lab.output(body=2)
    assert "called probe.real" in lab.output(body=2)
    for i in (3, 4):
        assert signature in lab.output(body=i) and "invalid" in lab.output(body=i)
    assert "calls[1]" in lab.output(body=5) and "arguments" in lab.output(body=5)
    assert "arguments must be a JSON object" in lab.output(body=6)
    assert "glob" in lab.output() and "arguments" in lab.output()
    assert len(lab.bodies) == 8
    assert (lab.wd / "rpc.log").read_text().splitlines() == [
        "initialize", "tools/list", "probe.status", "probe.real", "status", "real", "real"]


@case
def script_parameters_follow_actual_placeholders(lab):
    reg = call("tool_register", action="register", name="display", description="Display label",
               run=[sys.executable, "-c", "import sys; print(sys.argv[1])", "${label}-${count}"],
               parameters={"count": {"type": "integer"}, "unused": {"type": "string"}})
    lab.run([[reg, DONE], [call("tool_register", action="list"), DONE],
             [call("script_call", name="display", args={"count": 2}), DONE],
             [call("script_call", name="display", arguments=[]), DONE],
             [call("script_call", name="display", arguments={"label": "result", "count": 2}), DONE],
             OK], GAP_TOOLS_JSON_PATH=str(lab.wd / "tools.json"))
    for i in (1, 2):
        assert "Required arguments: count:integer, label:scalar" in lab.output(body=i), lab.output(body=i)
    assert "inside arguments" in lab.output(body=3)
    assert "arguments must be a JSON object" in lab.output(body=4)
    assert "result-2" in lab.output()


@case
def edit_mixed_draft_preview_commit_and_undo(lab):
    module = lab.wd / "module"
    module.write_text("old\n")
    lab.run([[call("edit", path="module", edits=[dict(oldText="missing", newText="new")], dryRun=True), DONE],
             [call("edit", retry="c_1_0", fixes=[dict(file=1, op=1, oldText="old")]), DONE],
             [call("edit", retry="c_2_0", dryRun=False, verify="printf x >> checks"), DONE],
             [call("undo", action="undo", path="module"), DONE],
             [call("write", path="nested/README", content="中文🧪"), DONE], OK], GAP_RAW_WRITE="0")
    assert module.read_text() == "old\n"
    assert (lab.wd / "checks").read_text() == "x"
    assert (lab.wd / "nested/README").read_text() == "中文🧪"

@case
def edit_conflicts_never_publish_earlier_files_or_verify(lab):
    path = lab.wd / "target"
    original = "aaaa\nkey\nxx\nuse(key)\nend\n"
    path.write_text(original)
    (lab.wd / "first").write_text("safe")
    invalid = [
        [dict(oldText="aaa", newText="x")],
        [dict(oldText="key", nearLine=3, newText="wrong")],
        [dict(oldText="end\n", newText="x"), dict(oldText="\n", nearLine=5, newText="z")],
        [dict(startLine=2, nearLine=4, newText="wrong")],
    ]
    lab.run([[call("read", path=path.name), DONE]] + [
        [call("edit", files=[dict(path="first", edits=[dict(oldText="safe", newText="leak")]),
                             dict(path=path.name, edits=ops)], verify="touch verified"), DONE]
        for ops in invalid] + [OK])
    for i in range(1, len(invalid) + 1):
        assert "Nothing written" in lab.output(-i), lab.output(-i)
    assert path.read_text() == original
    assert (lab.wd / "first").read_text() == "safe" and not (lab.wd / "verified").exists()


@case
def edit_preview_recheck_after_external_change(lab):
    path = lab.wd / "config"
    path.write_text("title\noriginal\n")
    (lab.wd / "new").write_text("safe")

    def change_and_reread():
        path.write_text("external\ntitle\noriginal\n")
        return [call("read", path=path.name), DONE]

    lab.run([[call("read", path=path.name), DONE],
             [call("edit", files=[dict(path="new", edits=[dict(oldText="safe", newText="leak")]),
                                  dict(path=path.name, edits=[dict(startLine=2, newText="bad")])],
                   dryRun=True), DONE],
             change_and_reread,
             [call("edit", retry="c_2_0", dryRun=False, verify="touch verified"), DONE], OK])
    assert "changed since preview" in lab.output(), lab.output()
    assert path.read_text() == "external\ntitle\noriginal\n"
    assert (lab.wd / "new").read_text() == "safe" and not (lab.wd / "verified").exists()


@case
def goal_check_survives_automatic_compaction(lab):
    goal = "Review both stages and verify the final result"
    plan = [[bash(f"echo step{i}"), DONE] for i in range(4)]
    plan += [[text("SUMMARY_WITHOUT_THE_OBJECTIVE"), DONE], [text("PROPOSED_STOP"), DONE],
             [bash("touch verified"), DONE], OK, [text("VERIFIED_FINAL"), DONE]]
    result = lab.run(plan, extra=("--gap-goal=" + goal,), GAP_AUTO_COMPACT_TOKENS="1")
    assert "VERIFIED_FINAL" in result.stdout and (lab.wd / "verified").exists()
    assert "PROPOSED_STOP" in str(lab.bodies[6]["input"])
    for request in lab.bodies[5:]:
        assert "SUMMARY_WITHOUT_THE_OBJECTIVE" in str(request["input"])
        assert goal in str(request["input"][0])


@case
def environment_and_delegation_on_wire(lab):
    tools = lab.home / "bin-probe"
    tools.mkdir()
    for name in ["clang", "ld.lld", "x86_64-w64-mingw32-gcc"]:
        path = tools / name
        path.write_text("#!/bin/sh\nexit 1\n")
        path.chmod(0o755)
    lab.run([OK], GAP_ALL_TOOLS_RESIDENT="1", PATH=str(tools))
    request = lab.bodies[0]
    prompt = request["input"][0]["content"][0]["text"]
    assert "在投入大量时间或资源前" in prompt and str(lab.wd) in prompt
    assert "Available parallelism" in prompt and "x86_64-w64-mingw32-gcc" in prompt
    specs = {t["name"]: t for t in request["tools"]}
    assert "read-only" in specs["subagent"]["description"] and "mode=worker" in specs["subagent"]["description"]
    props = specs["bg_task"]["parameters"]["properties"]
    assert "extend" in props["action"]["enum"] and "hard_timeout" in props
    lab.run([OK], PATH=str(lab.wd))
    assert "x86_64-w64-mingw32-gcc" not in lab.bodies[0]["input"][0]["content"][0]["text"]


@case
def compacted_checks_are_reused_and_invalidated(lab):
    for name in ("first", "second"):
        (lab.wd / f"{name}.py").write_text("import unittest\nclass T(unittest.TestCase):\n def test_ok(self): pass\n")
    plan = [[bash(f"python3 -B -m unittest {name}.py"), DONE] for name in ("first", "second")]
    plan.extend([[bash("echo padding"), DONE], [bash("echo extra"), DONE]])
    plan += [[text("SUMMARY_OMITTING_TESTS"), DONE], [bash("echo unchanged"), DONE],
             [bash("echo '# change' >> first.py"), DONE], OK]
    lab.run(plan, GAP_AUTO_COMPACT_TOKENS="1")
    def last(i):
        return str(lab.bodies[i]["input"][-1])
    assert "Recent checks" in last(5) and "first.py" in last(5) and "second.py" in last(5), last(5)
    assert "latest check" not in last(5) and last(5).count("Current") >= 2, last(5)
    assert "Current" in last(5) and "Recent checks" not in last(6), last(6)
    assert "Stale" in last(7) and "explicit input changed" in last(7), last(7)
    assert "Unknown" in last(7) and "Recent checks" not in last(7), last(7)


@case
def exploration_recall_and_exact_repeat(lab):
    rows = [f"batch {i} repeated long measurement counter = {i*7}" for i in range(250)]
    rows[140] = "warning 140: different result"
    (lab.wd / "rows").write_text("\n".join(rows) + "\n")
    def recall():
        result = lab.output()
        assert "Sampled repetitive" in result and "warning 140" in result
        assert rows[110] not in result and rows[-1] in result
        ref, _ = json.JSONDecoder().raw_decode(result.split("history_ref(")[1])
        return [call("history_ref", entryId=ref["entryId"], pattern="batch 110 "), DONE]
    lab.run([[bash("cat rows"), DONE], recall, [bash("cat rows"), DONE],
             [bash("cat rows", fullOutput=True), DONE], OK])
    assert rows[110] in lab.output(body=2)
    assert "Same " in lab.output(body=3) and "history_ref" in lab.output(body=3)
    assert rows[110] in lab.output()
    assert rows[110] in lab.log().read_text()
    assert lab.output(index=0) == lab.output(body=1)


@case
def exploration_protects_signals(lab):
    rows = [f"batch {i} repeated long measurement counter = {i*7}" for i in range(250)]
    (lab.wd / "rows").write_text("\n".join(rows) + "\n")
    lab.run([[bash("cat rows; exit 1"), DONE], [bash("cat rows; echo warning >&2"), DONE],
             [bash("echo 'diff --git a/a b/a'; cat rows"), DONE], OK])
    for i in range(3):
        assert rows[110] in lab.output(index=i)
