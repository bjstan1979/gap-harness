"""Stopping external tools, and MCP connections that outlive their server or config."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import signal
import socket
import subprocess
import sys
import threading
import time

from .harness import BINARY, DONE, OK, call, case, wait_for
from .truthful_reports import Acp

# `slow` announces itself and then never answers. `die` exits after its reply.
SERVER = r"""import json, os, sys, time
with open('starts.log', 'a') as f:
    print(os.getpid(), file=f)
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req:
        continue
    result = {}
    if req['method'] == 'tools/call':
        name = req['params']['name']
        if name == 'slow':
            open('slow.started', 'w').close()
            time.sleep(60)
        result = {'content': [{'type': 'text', 'text': os.environ.get('LABEL', '') + ' ran ' + name}]}
    print(json.dumps(dict(jsonrpc='2.0', id=req['id'], result=result)), flush=True)
    if req['method'] == 'tools/call' and name == 'die':
        os._exit(0)
"""


def configure(lab, **servers):
    """Write connections.json; every server runs the script above with its own LABEL."""
    script = lab.wd / "server.py"
    script.write_text(SERVER)
    path = lab.wd / "connections.json"
    path.write_text(json.dumps({"mcpServers": {
        name: {"command": sys.executable, "args": [str(script)], "env": {"LABEL": label}}
        for name, label in servers.items()}}))
    lab.env["GAP_CONNECTIONS_PATH"] = str(path)
    return path


def mcp(tool, server="probe"):
    return [call("mcp_call", server=server, tool=tool, arguments={}), DONE]


def interrupted_after(lab, plan, started, limit=5):
    """Interrupt a headless run once `started` holds; return how long it took to stop."""
    proc = lab.popen(plan, "--json", "-p", "go")
    try:
        wait_for(started)
        begun = time.monotonic()
        proc.send_signal(signal.SIGINT)
        proc.communicate(timeout=limit)
        assert proc.returncode == 130, proc.returncode
        return time.monotonic() - begun
    except subprocess.TimeoutExpired:
        raise AssertionError(f"still running {limit}s after the interrupt") from None
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.communicate()


def alive(pid):
    try:
        state = open(f"/proc/{pid}/stat").read().rsplit(")", 1)[1].split()[0]
    except OSError:
        return False
    return state != "Z"


@case
def interrupt_stops_a_running_mcp_call(lab):
    configure(lab, probe="one")
    started = lab.wd / "slow.started"
    interrupted_after(lab, [mcp("slow"), OK], started.exists)
    assert len(lab.bodies) == 1, "no further model request after the interrupt"


@case
def interrupt_stops_a_script_and_its_descendants(lab):
    pidfile = lab.wd / "child.pid"
    # The grandchild leaves the process group, as daemons and build servers do.
    script = ("import subprocess, sys, time; "
              "p = subprocess.Popen(['sleep', '60'], start_new_session=True); "
              "open(sys.argv[1], 'w').write(str(p.pid)); time.sleep(60)")
    register = call("tool_register", action="register", name="slow", description="Slow",
                    run=[sys.executable, "-c", script, "${pidfile}"])
    lab.env["GAP_TOOLS_JSON_PATH"] = str(lab.wd / "tools.json")
    plan = [[register, DONE], [call("script_call", name="slow", arguments={"pidfile": str(pidfile)}), DONE], OK]
    interrupted_after(lab, plan, lambda: pidfile.exists() and pidfile.read_text())
    child = int(pidfile.read_text())
    try:
        wait_for(lambda: not alive(child), 3)
    finally:
        if alive(child):
            os.kill(child, signal.SIGKILL)


@case
def interrupt_stops_a_stalled_web_search(lab):
    with socket.create_server(("127.0.0.1", 0)) as listener:
        listener.settimeout(8)
        lab.env.update(GAP_WEB_SEARCH_URL=f"http://127.0.0.1:{listener.getsockname()[1]}/",
                       TAVILY_API_KEY="fake", GAP_CONNECTIONS_PATH=str(lab.wd / "none.json"))
        accepted = []

        def started():
            accepted.append(listener.accept())
            return True
        interrupted_after(lab, [[call("web_search", query="x"), DONE], OK], started)


@case
def first_mcp_call_after_a_cancelled_one_works(lab):
    configure(lab, probe="one")
    lab.steps[:] = [mcp("slow"), mcp("quick"), OK]
    with Acp(lab) as acp:
        turn = acp.prompt("go")
        wait_for((lab.wd / "slow.started").exists)
        begun = time.monotonic()
        acp.send("session/cancel", sessionId=acp.sid)
        assert acp.reply(turn)["result"]["stopReason"] == "cancelled"
        assert time.monotonic() - begun < 5
        assert acp.reply(acp.prompt("again"))["result"]["stopReason"] == "end_turn"
    assert "one ran quick" in lab.output(), lab.output()


@case
def mcp_server_that_exited_is_started_again(lab):
    configure(lab, probe="one")

    def after_exit():
        time.sleep(.3)  # Let the server's exit become observable.
        return mcp("quick")
    lab.run([mcp("die"), after_exit, OK])
    assert "one ran quick" in lab.output(), lab.output()
    assert len((lab.wd / "starts.log").read_text().split()) == 2


@case
def edited_mcp_connection_applies_without_a_restart(lab):
    configure(lab, probe="old")

    def edited():
        configure(lab, probe="new")
        return mcp("quick")
    lab.run([mcp("quick"), edited, mcp("quick"), OK])
    assert "old ran quick" in lab.output(0), lab.output(0)
    assert "new ran quick" in lab.output(1), lab.output(1)
    # The unchanged connection keeps its process.
    assert len((lab.wd / "starts.log").read_text().split()) == 2


@case
def broken_connections_file_is_named_to_the_model(lab):
    path = configure(lab, probe="one")
    path.write_text(path.read_text()[:-1] + ",}")
    lab.run([[call("mcp_search"), DONE], mcp("quick"), OK])
    for output in (lab.output(0), lab.output(1)):
        assert "connections.json" in output and "Invalid" in output, output
        assert "No MCP servers configured" not in output, output


@case
def one_bad_connection_entry_leaves_the_others_usable(lab):
    path = configure(lab, probe="one")
    good = json.loads(path.read_text())["mcpServers"]["probe"]
    path.write_text(json.dumps([
        {"name": "typo", "transport": {"type": "sse", "url": "http://127.0.0.1:1"}},
        {"name": "probe", "transport": {"type": "stdio", **good}}]))
    lab.run([mcp("quick"), mcp("quick", server="typo"), OK])
    assert "one ran quick" in lab.output(0), lab.output(0)
    assert "typo" in lab.output(1) and "sse" in lab.output(1), lab.output(1)


@case
def acp_turn_stops_when_the_client_goes_away(lab):
    pidfile = lab.wd / "bash.pid"
    command = f"echo $$ > {pidfile}; for i in $(seq 600); do echo tick; sleep .1; done"
    lab.steps[:] = [[call("bash", command=command, timeout=60), DONE], OK]
    proc = subprocess.Popen([str(BINARY), "-P", "codex", "--acp"], cwd=lab.wd, env=lab.env, text=True,
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)

    def send(method, id, **params):
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": id, "method": method, "params": params}) + "\n")
        proc.stdin.flush()
    try:
        send("session/new", 1, cwd=str(lab.wd))
        while (reply := json.loads(proc.stdout.readline())).get("id") != 1:
            pass
        send("session/prompt", 2, sessionId=reply["result"]["sessionId"], prompt=[{"type": "text", "text": "go"}])
        wait_for(lambda: pidfile.exists() and pidfile.read_text().strip())
        # An editor that crashed: both of our pipes are closed at once.
        proc.stdin.close()
        proc.stdout.close()
        proc.wait(timeout=6)
        assert not alive(int(pidfile.read_text()))
        assert len(lab.bodies) == 1
    except subprocess.TimeoutExpired:
        raise AssertionError("agent kept working without a client") from None
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()


@case
def acp_finishes_piped_input_while_output_is_still_read(lab):
    """End of input alone is not a disconnect: scripts pipe a prompt in and read the rest."""
    lab.steps[:] = [[call("bash", command="sleep 1; echo finished"), DONE], OK]
    with Acp(lab) as acp:
        turn = acp.prompt("go")
        acp.proc.stdin.close()
        assert acp.reply(turn)["result"]["stopReason"] == "end_turn"
        assert acp.proc.wait(timeout=5) == 0
        acp.proc.stdin = None  # communicate() in __exit__ must not flush it.
    assert "finished" in lab.output()


@case
def byte_order_mark_before_a_model_stream_is_harmless(lab):
    body = b"\xef\xbb\xbf" + b"".join(
        f"data: {json.dumps({'choices': [choice]})}\n\n".encode() for choice in (
            {"index": 0, "delta": {"content": "COMPLETE"}},
            {"index": 0, "delta": {}, "finish_reason": "stop"})) + b"data: [DONE]\n\n"

    class Endpoint(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            self.rfile.read(int(self.headers["Content-Length"]))
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(body)
    server = ThreadingHTTPServer(("127.0.0.1", 0), Endpoint)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        (lab.home / ".gap-harness/providers.json").write_text(json.dumps({"providers": {"local": {
            "base_url": f"http://127.0.0.1:{server.server_port}/v1", "models": ["m"]}}}))
        proc = lab.run([], provider="custom", extra=["-m", "local/m"])
        assert json.loads(proc.stdout.splitlines()[-1])["text"] == "COMPLETE", proc.stdout
    finally:
        server.shutdown()


def client_server(lab, name, label):
    """One `mcpServers` entry as an editor sends it."""
    script = lab.wd / "server.py"
    script.write_text(SERVER)
    return {"name": name, "command": sys.executable, "args": [str(script)],
            "env": [{"name": "LABEL", "value": label}]}


@case
def acp_sessions_use_the_mcp_servers_of_their_editor(lab):
    configure(lab, probe="file", other="file")
    with Acp(lab) as acp:
        assert acp.ask("initialize", protocolVersion=1)["result"]["agentCapabilities"]["mcpCapabilities"] == {
            "http": True, "sse": False}
        sids = [acp.ask("session/new", cwd=str(lab.wd), mcpServers=[client_server(lab, "probe", label)])
                ["result"]["sessionId"] for label in ("first", "second")]

        def ask(sid, *steps):
            lab.steps[:] = [*steps, OK]
            turn = acp.send("session/prompt", sessionId=sid, prompt=[{"type": "text", "text": "go"}])
            assert acp.reply(turn)["result"]["stopReason"] == "end_turn"
            return lab.output()
        # The same name in two sessions means two servers, and each keeps its process.
        for sid, label in [*zip(sids, ("first", "second"))] * 2:
            assert f"{label} ran quick" in ask(sid, mcp("quick"))
        assert "file ran quick" in ask(sids[0], mcp("quick", server="other"))
        starts = lab.wd / "starts.log"
        assert len(starts.read_text().split()) == 3
        assert "servers [other, probe]" in json.dumps(lab.bodies[0]), "the model is told their names"
        # The session without servers of its own still sees the ones from the file.
        assert "file ran quick" in ask(acp.sid, mcp("quick"))
        first = int(starts.read_text().split()[0])
        assert alive(first)
        acp.ask("session/close", sessionId=sids[0])
        wait_for(lambda: not alive(first))
        assert "second ran quick" in ask(sids[1], mcp("quick"))


@case
def acp_subagents_inherit_the_mcp_servers_of_the_editor(lab):
    lab.env["GAP_CONNECTIONS_PATH"] = str(lab.wd / "none.json")
    lab.steps[:] = [[call("subagent", prompt="use the probe", mode="worker"), DONE], mcp("quick"), OK, OK]
    with Acp(lab) as acp:
        sid = acp.ask("session/new", cwd=str(lab.wd), mcpServers=[client_server(lab, "probe", "editor")]
                      )["result"]["sessionId"]
        turn = acp.send("session/prompt", sessionId=sid, prompt=[{"type": "text", "text": "delegate"}])
        assert acp.reply(turn)["result"]["stopReason"] == "end_turn"
    assert "editor ran quick" in lab.output(body=2), lab.output(body=2)


def scripted(lab, code, **register):
    lab.env["GAP_TOOLS_JSON_PATH"] = str(lab.wd / "tools.json")
    return [call("tool_register", action="register", name="s", description="s",
                 run=[sys.executable, "-u", "-c", code], **register), DONE]


@case
def timed_out_script_reports_what_it_printed(lab):
    code = "import sys, time; print('step one'); print('warned', file=sys.stderr); time.sleep(60)"
    lab.run([scripted(lab, code, timeout_secs=1), [call("script_call", name="s", arguments={}), DONE], OK])
    output = lab.output()
    assert "timed out after 1s" in output and "step one" in output and "warned" in output, output


@case
def script_that_leaves_a_daemon_behind_has_finished(lab):
    pidfile = lab.wd / "daemon.pid"
    # The daemon inherits stdout, so the pipe never reaches its end.
    code = ("import subprocess; p = subprocess.Popen(['sleep', '60'], start_new_session=True); "
            f"open({str(pidfile)!r}, 'w').write(str(p.pid)); print('server started')")
    begun = time.monotonic()
    lab.run([scripted(lab, code, timeout_secs=30), [call("script_call", name="s", arguments={}), DONE], OK])
    output, daemon = lab.output(), int(pidfile.read_text())
    try:
        assert time.monotonic() - begun < 15 and "timed out" not in output, output
        assert "server started" in output and "keeps its output open" in output, output
        assert alive(daemon)
    finally:
        os.kill(daemon, signal.SIGKILL)


@case
def expired_mcp_http_session_is_renewed_without_repeating_a_call(lab):
    seen, valid = [], {"id": 1}

    class Endpoint(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            req = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            session = self.headers.get("Mcp-Session-Id")
            seen.append((req["method"], session))
            expired = req["method"] != "initialize" and session != str(valid["id"])
            body = json.dumps({"jsonrpc": "2.0", "id": req.get("id"),
                               "result": {"content": [{"type": "text", "text": f"via {session}"}]}}).encode()
            self.send_response(404 if expired else 200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Mcp-Session-Id", str(valid["id"]))
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
    server = ThreadingHTTPServer(("127.0.0.1", 0), Endpoint)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    path = lab.wd / "connections.json"
    path.write_text(json.dumps({"mcpServers": {"web": {"url": f"http://127.0.0.1:{server.server_port}/"}}}))

    def expire():
        valid["id"] = 2
        return mcp("quick", server="web")
    try:
        lab.run([mcp("quick", server="web"), expire, OK], GAP_CONNECTIONS_PATH=str(path))
    finally:
        server.shutdown()
    assert "via 1" in lab.output(0) and "via 2" in lab.output(1), lab.output(1)
    assert [s for m, s in seen if m == "tools/call"] == ["1", "1", "2"], seen


@case
def mcp_search_asks_all_servers_at_once(lab):
    path = configure(lab, **{f"s{i}": "x" for i in range(4)})
    script = lab.wd / "server.py"
    script.write_text("import time; time.sleep(1.5)\n" + script.read_text())
    begun = time.monotonic()
    lab.run([[call("mcp_search"), DONE], OK], GAP_CONNECTIONS_PATH=str(path))
    assert time.monotonic() - begun < 5, "four servers that need 1.5 s each to start"
    assert len((lab.wd / "starts.log").read_text().split()) == 4
