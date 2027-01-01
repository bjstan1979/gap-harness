from contextlib import contextmanager
from pathlib import Path
import base64
import hashlib
import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import threading
import time

from .harness import BINARY, DONE, OK, bash, call, case, text, wait_for

# --- Network -----------------------------------------------------------------

@case
def codex_verbosity_catalog_and_override(lab):
    model = 'gpt-6.2-sol'
    extra = ['-m', model]
    lab.run([OK], extra=extra)
    assert lab.bodies[0]['text'] == {'verbosity': 'low'}
    key = hashlib.sha256((lab.env['CODEX_BASE_URL'] + '\0acct_test').encode()).digest()
    suffix = base64.urlsafe_b64encode(key).decode().rstrip('=')
    cache = lab.home / '.gap-harness' / f'codex-verbosity-{suffix}.json'
    cache.write_text(json.dumps({model: 'high', 'gpt-6.1-sol': None}))
    lab.run([[call('subagent', prompt='look', mode='explore'), DONE], OK, OK], sid='child', extra=extra)
    assert [b.get('text') for b in lab.bodies] == [{'verbosity': 'high'}] * 3
    for i, (name, setting, expected) in enumerate([
        (model, 'off', None), (model, 'medium', 'medium'), ('gpt-6.1-sol', '', None), ('unknown-model', '', None),
    ]):
        lab.run([OK], sid=f'override{i}', extra=['-m', name], GAP_VERBOSITY=setting)
        assert lab.bodies[0].get('text') == ({'verbosity': expected} if expected else None)


@case
def codex_verbosity_rejection_before_output_only(lab):
    error = {'type': 'error', 'error': {'type': 'invalid_request_error', 'param': 'text.verbosity',
                                      'code': 'unsupported_parameter', 'message': 'Unsupported parameter'}}
    for i, reject in enumerate([(400, json.dumps(error)), [error]]):
        lab.run([reject, [bash('echo fine'), DONE], OK], sid=f'reject{i}', GAP_VERBOSITY='low')
        assert ['text' in b for b in lab.bodies] == [True, False, False]
    child = call('subagent', prompt='look', mode='explore', model='gpt-6.1-sol')
    lab.run([[error], [child, DONE], OK, OK], sid='switch', extra=['-m', 'gpt-6.2-sol'])
    assert [(b['model'], 'text' in b) for b in lab.bodies] == [
        ('gpt-6.2-sol', True), ('gpt-6.2-sol', False), ('gpt-6.1-sol', True), ('gpt-6.2-sol', False),
    ]
    unrelated = {'error': {'type': 'invalid_request_error', 'message': 'Invalid verbosity report'}}
    for i, reject in enumerate([(400, json.dumps(unrelated)), [text('partial'), error]]):
        lab.run([reject], sid=f'stop{i}', expected=1, GAP_VERBOSITY='low')
        assert len(lab.bodies) == 1


@case
def overloaded_and_gateway_statuses_are_retried(lab):
    proc = lab.run([(529, "overloaded"), (520, "edge"), OK], GAP_NETWORK_RETRIES="3")
    events = [json.loads(line) for line in proc.stdout.splitlines()]
    retries = [e["message"] for e in events if e["type"] == "retry"]
    assert len(retries) == 2 and "529" in retries[0] and "520" in retries[1], retries
    tel = events[-1]["telemetry"]
    assert tel["network"]["errors"] == {"http_transient": 2}, tel
    assert tel["network"]["attempts"] == 3 and tel["network"]["backoff_ms"] > 0, tel
    assert tel["retries"] == 2 and "520" in tel["last_retry"], tel


@case
def empty_model_response_caps_retries_and_uses_correction(lab):
    # First attempt and its single blind retry return empty; runner then sends
    # one corrective prompt that recovers instead of burning 6 identical retries.
    proc = lab.run([[DONE], [DONE], OK], GAP_NETWORK_RETRIES="6")
    assert len(lab.bodies) == 3, len(lab.bodies)
    assert "no visible text or tool calls" in str(lab.bodies[-1]["input"][-1]), lab.bodies[-1]["input"][-1]
    events = [json.loads(line) for line in proc.stdout.splitlines()]
    retries = [e["message"] for e in events if e["type"] == "retry"]
    assert any("Empty model response" in r and "retry 1/1" in r for r in retries), retries
    assert events[-1]["telemetry"]["retries"] == 1, events[-1]["telemetry"]


@case
def malformed_tool_batch_is_corrected_not_fatal(lab):
    bad = bash("true")
    bad["item"]["arguments"] = "{"
    lab.run([[bash("echo no > marker"), bad, DONE], OK], GAP_NETWORK_RETRIES="3")
    assert not (lab.wd / "marker").exists()
    assert "discarded" in str(lab.bodies[-1]["input"][-1])


@case
def truncated_output_is_corrected_not_fatal(lab):
    cut = {"type": "response.incomplete", "response": {"incomplete_details": {"reason": "max_output_tokens"}}}
    lab.run([[text("half"), cut], OK], GAP_NETWORK_RETRIES="3")
    assert "smaller" in str(lab.bodies[-1]["input"][-1])


@case
def rejected_stream_cannot_run_shell_or_authorize_line_edits(lab):
    def partial(event):
        yield event
        time.sleep(.4)  # Allow speculative work to finish before the rejection.
        yield {"type": "response.incomplete", "response": {"incomplete_details": {"reason": "max_output_tokens"}}}

    target = lab.wd / "file"
    target.write_text("original\n")
    (lab.wd / "input").write_text("overwritten\n")
    lab.run([partial(bash("uniq input file")), OK], GAP_NETWORK_RETRIES="3")
    assert target.read_text() == "original\n"
    edit = call("edit", path="file", edits=[{"startLine": 1, "endLine": 1, "newText": "changed"}])
    lab.run([partial(call("read", path="file")), [edit, DONE], OK], sid="read", GAP_NETWORK_RETRIES="3")
    out = lab.output()
    assert target.read_text() == "original\n" and (
        "Stale or missing read view" in out or "No current read covers these lines" in out
    ), out


def expire_codebuddy(lab, margin_ms):
    payload = base64.urlsafe_b64encode(b"{}").decode().rstrip("=")
    path = lab.home / ".gap-harness/auth.json"
    auth = json.loads(path.read_text())
    auth["codebuddy"] = {"type": "oauth", "access": f"h.{payload}.old", "refresh": "R0",
                         "expires": int(time.time() * 1000) + margin_ms}
    path.write_text(json.dumps(auth))
    lab.env.pop("CODEBUDDY_API_KEY")


CB_OK = [{"choices": [{"delta": {"content": "COMPLETE"}, "finish_reason": "stop"}]}]


@case
def token_refresh_outage_is_retried(lab):
    expire_codebuddy(lab, -1000)
    good = json.dumps({"code": 0, "data": {"accessToken": "h.e30.new", "refreshToken": "R1", "expiresIn": 3600}})
    replies = [(503, "down"), (200, good)]
    lab.on_refresh = lambda auth: replies.pop(0)
    lab.run([CB_OK], provider="codebuddy", GAP_NETWORK_RETRIES="3")


@case
def parallel_agents_refresh_a_rotating_token_once(lab):
    expire_codebuddy(lab, -1000)
    lock, current = threading.Lock(), ["R0"]

    def rotate(auth):
        time.sleep(.4)
        with lock:
            if auth != f"Bearer {current[0]}":
                return 200, json.dumps({"code": 401, "msg": "refresh token reused"})
            current[0] += "x"
            return 200, json.dumps({"code": 0, "data": {
                "accessToken": "h.e30.new", "refreshToken": current[0], "expiresIn": 3600}})

    lab.on_refresh = rotate
    lab.steps[:] = [CB_OK] * 4
    procs = [subprocess.Popen(lab.cmd("--json", "-p", "go", sid=f"p{i}", provider="codebuddy"), cwd=lab.wd,
                              env=lab.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) for i in range(4)]
    codes = [(p.communicate(timeout=20), p.returncode)[1] for p in procs]
    assert codes == [0] * 4 and len(lab.token_posts) == 1, (codes, lab.token_posts)


# --- Interruption and unattended runs ---------------------------------------

@case
def generated_session_survives_cross_workspace_recovery(lab):
    def cli(cwd, plan, *args, expected=0):
        lab.steps[:] = plan
        proc = subprocess.run([BINARY, '-P', 'codex', '--json', *args], cwd=cwd,
                              env=lab.env, capture_output=True, text=True, timeout=30)
        assert proc.returncode == expected, (proc.stderr[-800:], proc.stdout[-800:])
        return json.loads(proc.stdout.splitlines()[-1])['sessionId']

    record = 'printf "%s\\n" "$GAP_SESSION_FILE" "$GAP_SESSION_DIR" "$GAP_SESSION_ID" >> visits'
    sid = cli(lab.wd, [[bash(record), DONE], (503, 'outage')], '-p', 'start', expected=75)
    assert re.fullmatch(r'\d{6}-\d{6}-[a-f0-9]{6}', sid), sid
    log = lab.log(sid)
    assert re.fullmatch(r'project-[a-f0-9]{8}', log.parent.name), log
    original = log.read_bytes()
    assert cli(lab.home, [[bash(record), DONE], OK], '--recover', '--session', sid) == sid
    assert log.read_bytes().startswith(original)
    assert (lab.wd / 'visits').read_text().splitlines() == [str(log), str(log.parent), sid] * 2
    assert cli(lab.wd, [OK], '-c', '-p', 'continue') == sid
    assert cli(lab.home, [OK], '--session', sid[:18], '-p', 'prefix') == sid
    other = cli(lab.wd, [OK], '--supervise', '-p', 'supervised')
    assert other != sid and re.fullmatch(r'\d{6}-\d{6}-[a-f0-9]{6}', other), other
    assert lab.log(other).parent == log.parent
    assert cli(lab.wd, [(503, 'outage')], '--session', other, '-p', 'interrupt', expected=75) == other
    assert cli(lab.home, [OK], '--supervise', '--recover', '--session', other[:19]) == other


@case
def torn_final_record_does_not_block_recovery(lab):
    lab.run([[bash("echo one >> once"), DONE], (503, "outage")], 75)
    log = lab.log()
    whole = log.read_bytes()
    log.write_bytes(whole + b'{"id":"e_99","timestamp":"2026-12-22T00:00:00Z","type":"mess')
    proc = lab.run([OK], recover=True)
    assert "case.jsonl:" in proc.stderr and "set aside" in str(lab.bodies[0]["input"][-1])
    assert (lab.wd / "once").read_text() == "one\n"
    assert log.read_bytes().startswith(whole)
    torn = list(log.parent.glob("case.torn-*"))
    assert len(torn) == 1 and torn[0].read_bytes().endswith(b'"mess'), torn


@case
def full_disk_leaves_a_loadable_log(lab):
    lab.steps[:] = [[bash("printf '%0900d' 1"), DONE] for _ in range(12)]
    cmd = "trap '' XFSZ; ulimit -f 8; exec " + " ".join(lab.cmd("--json", "-p", "go"))
    proc = subprocess.run(["bash", "-c", cmd], cwd=lab.wd, env=lab.env, capture_output=True, timeout=20)
    assert proc.returncode == 1, proc.returncode
    assert lab.log().read_bytes().endswith(b"\n"), "partial record left behind"
    lab.run([OK], prompt="Space is back, go on")


@case
def killed_worker_leaves_no_shell_writing_behind(lab):
    proc = lab.popen([[bash("echo up > up; (sleep 1.5; echo LATE > late); true"), DONE]], "-p", "go")
    wait_for((lab.wd / "up").exists)
    proc.kill()
    proc.communicate(timeout=5)
    lab.run([OK], recover=True)
    time.sleep(1.8)
    assert not (lab.wd / "late").exists(), "orphaned shell kept editing after recovery"
    assert "outcome unknown" in lab.output()


@case
def competing_writer_cannot_kill_the_active_sessions_shell(lab):
    command = "echo started > record; while [ ! -f release ]; do sleep .05; done; echo finished >> record"
    owner = lab.popen([[bash(command, timeout=12), DONE], OK], "--json", "-p", "run")
    record = lab.wd / "record"
    try:
        wait_for(record.exists)
        other = subprocess.run(lab.cmd("--json", "--result-only", "-p", "compete"),
                               cwd=lab.wd, env=lab.env, capture_output=True, text=True, timeout=5)
    finally:
        (lab.wd / "release").touch()
        stdout, stderr = owner.communicate(timeout=15)
    assert other.returncode == 1 and "another writer" in json.loads(other.stdout)["error"], other
    assert owner.returncode == 0, stderr
    assert record.read_text().splitlines() == ["started", "finished"], stdout[-900:]
    assert len(lab.bodies) == 2, "competing writer reached the provider"


@case
def daemon_from_a_finished_command_survives_recovery(lab):
    lab.run([[bash("nohup sleep 6 >/dev/null 2>&1 & echo $! > pid"), DONE], (503, "outage")], 75)
    pid = int((lab.wd / "pid").read_text())
    lab.run([OK], recover=True)
    os.kill(pid, 0)
    os.kill(pid, signal.SIGKILL)


@case
def sigterm_is_recoverable_and_stops_the_shell(lab):
    proc = lab.popen([[bash("echo up > up; sleep 1.5; echo LATE > late"), DONE]], "-p", "go")
    wait_for((lab.wd / "up").exists)
    proc.send_signal(signal.SIGTERM)
    proc.communicate(timeout=5)
    assert proc.returncode == 75, proc.returncode
    time.sleep(1.8)
    assert not (lab.wd / "late").exists()
    lab.run([OK], recover=True)


@case
def saved_final_answer_is_delivered_after_a_crash(lab):
    lab.run([OK])
    log = lab.log()
    rows = log.read_text().splitlines()
    assert '"completed"' in rows[-1]
    log.write_text("\n".join(rows[:-1]) + "\n")
    proc = lab.run([], recover=True)
    assert "COMPLETE" in proc.stdout and not lab.bodies, proc.stdout


@case
def supervisor_preserves_leading_hyphens_and_literal_stdin_dash(lab):
    for prompt, args, stdin in [
        ("- hello\nsecond line", ["--prompt=- hello\nsecond line", "--gap-goal=- goal"], None),
        ("-", ["-p", "-"], "-"),
    ]:
        # Both invocations use the same session and its persistent goal.
        expected = 2
        lab.steps[:] = [OK] * expected
        lab.bodies.clear()
        proc = subprocess.run(lab.cmd("--supervise", *args), cwd=lab.wd, env=lab.env,
                              input=stdin, capture_output=True, text=True, timeout=10)
        assert proc.returncode == 0, proc.stderr
        assert len(lab.bodies) == expected
        assert lab.bodies[0]["input"][-1]["content"][0]["text"] == prompt


@case
def supervisor_outlasts_more_than_three_outages(lab):
    lab.run([[bash("echo a >> steps"), DONE], (503, "x"), [bash("echo b >> steps"), DONE], (503, "x"),
             [bash("echo c >> steps"), DONE], (503, "x"), [bash("echo d >> steps"), DONE], (503, "x"),
             [bash("echo e >> steps"), DONE], (503, "x"), OK], supervise=True, timeout=60)
    assert (lab.wd / "steps").read_text().split() == list("abcde")


@case
def supervisor_forwards_sigterm(lab):
    proc = lab.popen([["stall"]], "--supervise", "-p", "go")
    assert lab.stalled.wait(5)
    kids = Path(f"/proc/{proc.pid}/task/{proc.pid}/children").read_text().split()
    proc.send_signal(signal.SIGTERM)
    proc.communicate(timeout=6)
    time.sleep(.2)
    assert kids and not any(Path(f"/proc/{k}").exists() for k in kids), "worker outlived its supervisor"
    lab.run([OK], recover=True)


@case
def supervised_run_survives_terminal_hangup(lab):
    proc = lab.popen([[bash("sleep 1; echo fin > fin"), DONE], OK], "--supervise", "-p", "go")
    wait_for(lambda: lab.bodies)
    kids = Path(f"/proc/{proc.pid}/task/{proc.pid}/children").read_text().split()
    proc.stdout.close()
    proc.stderr.close()
    for pid in [proc.pid, *map(int, kids)]:
        os.kill(pid, signal.SIGHUP)
    assert proc.wait(timeout=10) == 0 and (lab.wd / "fin").exists()


@contextmanager
def acp_client(lab, *args, **env):
    proc = subprocess.Popen([str(BINARY), "-P", "codex", "--acp", *args], cwd=lab.wd,
                            env={**lab.env, **env}, text=True, stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    with proc:
        timer = threading.Timer(20, proc.kill)
        timer.start()
        next_id = 0

        def rpc(method, **params):
            nonlocal next_id
            next_id += 1
            proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": next_id,
                                         "method": method, "params": params}) + "\n")
            proc.stdin.flush()
            updates = []
            for line in proc.stdout:
                msg = json.loads(line)
                if msg.get("id") == next_id:
                    return msg, updates
                if msg.get("method") == "session/update":
                    updates.append(msg["params"]["update"])
            raise AssertionError(f"ACP process closed stdout before replying to {method}")

        try:
            yield rpc
        finally:
            timer.cancel()
            proc.kill()


@case
def acp_does_not_load_missing_sessions(lab):
    with acp_client(lab) as rpc:
        for method in ("session/load", "session/resume"):
            reply, _ = rpc(method, sessionId="no-such-session", cwd=str(lab.wd))
            assert "Unknown sessionId" in reply["error"]["message"], reply
            reply, _ = rpc("session/prompt", sessionId="no-such-session", prompt=[{"type": "text", "text": "go"}])
            assert reply["error"]["code"] == -32002, reply
        assert not lab.bodies


@case
def acp_failed_load_leaves_existing_session_usable(lab):
    lab.steps[:] = [OK] * 6
    prompt = [{"type": "text", "text": "go"}]
    with acp_client(lab, "--gap-goal=test goal") as rpc:
        new, _ = rpc("session/new", cwd=str(lab.wd))
        sid = new["result"]["sessionId"]
        reply, _ = rpc("session/prompt", sessionId=sid, prompt=prompt)
        assert reply["result"]["stopReason"] == "end_turn", reply
        reply, _ = rpc("session/load", sessionId=sid, cwd=str(lab.wd / "missing"))
        assert "error" in reply, reply
        reply, _ = rpc("session/prompt", sessionId=sid, prompt=prompt)
        assert reply["result"]["stopReason"] == "end_turn", reply
        reply, updates = rpc("session/load", sessionId=sid[:18], cwd=str(lab.wd))
        assert reply["result"]["sessionId"] == sid, reply
        assert any(u.get("content", {}).get("text") == "COMPLETE" for u in updates), updates
        reply, _ = rpc("session/prompt", sessionId=sid, prompt=prompt)
        assert reply["result"]["stopReason"] == "end_turn" and len(lab.bodies) == 6, reply


@case
def acp_retries_only_publish_committed_steps(lab):
    thought = lambda delta: {"type": "response.reasoning_summary_text.delta", "delta": delta}
    lab.steps[:] = [[text("Before tool"), bash("true"), DONE],
                    [thought("discarded thought"), text("half a reply")],
                    [thought("accepted thought"), text("Final reply"), DONE]]
    with acp_client(lab, GAP_NETWORK_RETRIES="1") as rpc:
        new, _ = rpc("session/new", cwd=str(lab.wd))
        sid = new["result"]["sessionId"]
        reply, updates = rpc("session/prompt", sessionId=sid, prompt=[{"type": "text", "text": "go"}])
        assert reply["result"]["stopReason"] == "end_turn" and len(lab.bodies) == 3, reply
        visible = [(u["sessionUpdate"], u.get("content", {}).get("text")) for u in updates
                   if u["sessionUpdate"] in {"agent_message_chunk", "agent_thought_chunk", "tool_call"}]
        assert visible == [("agent_message_chunk", "Before tool"), ("tool_call", None),
                           ("agent_thought_chunk", "accepted thought"), ("agent_message_chunk", "Final reply")], updates


@case
def acp_second_prompt_cannot_steal_cancellation(lab):
    lab.steps[:] = [["stall"]]
    proc = subprocess.Popen([str(BINARY), "-P", "codex", "--acp"], cwd=lab.wd, env=lab.env, text=True,
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    threading.Timer(10, proc.kill).start()  # Turns a missing reply into a failure.

    def send(method, id=None, **params):
        proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": id, "method": method, "params": params}) + "\n")
        proc.stdin.flush()

    def reply(id):
        while True:
            msg = json.loads(proc.stdout.readline())
            if msg.get("id") == id:
                return msg

    send("session/new", 1, cwd=str(lab.wd))
    sid = reply(1)["result"]["sessionId"]
    prompt = [{"type": "text", "text": "go"}]
    send("session/prompt", 2, sessionId=sid, prompt=prompt)
    assert lab.stalled.wait(5)
    send("session/prompt", 3, sessionId=sid, prompt=prompt)
    send("session/cancel", sessionId=sid)
    began = time.time()
    seen = {}
    while len(seen) < 2:
        msg = json.loads(proc.stdout.readline())
        if msg.get("id") in (2, 3):
            seen[msg["id"]] = msg
    proc.stdin.close()
    proc.wait(timeout=10)
    assert time.time() - began < 2 and seen[2]["result"]["stopReason"] == "cancelled", seen
    assert "already running" in seen[3]["error"]["message"], seen


@case
def recovery_ignores_errors_from_earlier_completed_turns(lab):
    lab.run([(400, "ANCIENT_TURN1_ERROR")], expected=1, prompt="turn 1")
    lab.run([OK], prompt="turn 2")
    proc = lab.popen([[bash("sleep 20"), DONE]], "--json", "-p", "turn 3")
    try:
        wait_for(lambda: len(lab.bodies) >= 1, seconds=5)
        time.sleep(0.3)
        proc.kill()
        proc.wait(timeout=5)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
    lab.run([OK], recover=True)
    assert "ANCIENT_TURN1_ERROR" not in str(lab.bodies[0]), lab.bodies[0]


@case
def supervised_json_recovery_and_permanent_error(lab):
    lab.run([[bash("echo first >> steps"), DONE], (503, "outage")], expected=75)
    flags = ["--json", "--result-only"]
    proc = lab.run([OK], recover=True, supervise=True, extra=flags)
    result = json.loads(proc.stdout)
    assert result["status"] == "completed" and result["text"] == "COMPLETE"
    assert (lab.wd / "steps").read_text().splitlines() == ["first"]
    proc = lab.run([], expected=1, recover=True, supervise=True, extra=flags)
    assert "recover" in json.loads(proc.stdout)["error"]
    proc = lab.run([(400, "permanent")], expected=1, supervise=True, extra=["--json"])
    events = list(map(json.loads, proc.stdout.splitlines()))
    assert events[-1]["status"] == "failed" and len(lab.bodies) == 1
    assert not any(e["type"] == "retry" for e in events)


@case
def supervised_json_crash_keeps_stream_and_flags_partial_metrics(lab):
    if not Path("/proc/self/task").exists():
        return
    proc = lab.popen([[bash("echo marker >> steps"), DONE], ["stall"], OK],
                     "--supervise", "--json", "-p", "go")
    assert lab.stalled.wait(8)
    children = Path(f"/proc/{proc.pid}/task/{proc.pid}/children").read_text().split()
    assert len(children) == 1, children
    os.kill(int(children[0]), signal.SIGKILL)
    stdout, stderr = proc.communicate(timeout=15)
    assert proc.returncode == 0, stderr
    events = list(map(json.loads, stdout.splitlines()))
    assert sum(e["type"] == "done" for e in events) == 1
    assert sum(e["type"] == "session" for e in events) == 1
    assert events[-1]["supervisor"] == {"restarts": 1, "metricsIncomplete": True}
    assert events[-1]["text"] == "COMPLETE"
    assert (lab.wd / "steps").read_text().splitlines() == ["marker"]

@case
def goal_stop_check_respects_limits_and_blockers(lab):
    goal = ("--gap-goal=verify result",)
    lab.run([OK], extra=goal, GAP_MAX_TURN_REQUESTS="1")
    assert len(lab.bodies) == 1
    lab.run([OK], extra=(*goal, "--no-tools"), sid="textonly")
    assert len(lab.bodies) == 1
    result = lab.run([[text("DRAFT_ONLY"), DONE], [text("BLOCKED_FINAL"), DONE]],
                     extra=goal, sid="blocked")
    assert len(lab.bodies) == 2
    assert "BLOCKED_FINAL" in result.stdout and "DRAFT_ONLY" not in result.stdout
    assert "DRAFT_ONLY" not in lab.log("blocked").read_text()


@case
def goal_approval_keeps_only_original_text(lab):
    goal = ("--gap-goal=deliver the checked answer",)
    marker = "[[GAP_APPROVE]]"
    draft = "原文\n  保留缩进\n" + "verified result. " * 100
    reply = lab.run([[text(draft), DONE], [text(" [[GAP_"), text("APPROVE]]\n"), DONE]], extra=goal)
    assert len(lab.bodies) == 2 and marker in str(lab.bodies[1]["input"][-1])
    assert marker not in reply.stdout and marker not in lab.log().read_text()
    events = [json.loads(line) for line in reply.stdout.splitlines()]
    assert events[-1]["text"] == draft, str(events[-1])[:150]
    lab.run([OK, OK])
    assert draft in json.dumps(lab.bodies[0], ensure_ascii=False).replace("\\n", "\n")
    assert marker not in str(lab.bodies[0])
    for i, parts in enumerate([["[[GAP_", "APPROVE]] plus a correction"], ["[[GA"], ["updated"]]):
        revised = lab.run([[text("DRAFT_OLD"), DONE], [*map(text, parts), DONE]], extra=goal, sid=f"edit{i}")
        assert json.loads(revised.stdout.splitlines()[-1])["text"] == "".join(parts), revised.stdout
        assert "DRAFT_OLD" not in revised.stdout
    result = lab.run([[text("DRAFT_OLD"), DONE], [text(marker), bash("touch continued"), DONE],
                      [text("FINAL_RESULT"), DONE], [text(marker), DONE]], extra=goal, sid="resume")
    assert (lab.wd / "continued").exists()
    assert marker not in result.stdout and "DRAFT_OLD" not in result.stdout
    assert json.loads(result.stdout.splitlines()[-1])["text"] == "FINAL_RESULT"


@case
def refused_connections_have_a_separate_budget(lab):
    import socket
    # Reserve a loopback port without listening so no external service is hit.
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        url = f"http://127.0.0.1:{sock.getsockname()[1]}/private-marker"
        config = lab.home / ".gap-harness/providers.json"
        config.write_text(json.dumps({"providers": {"local": {"base_url": url, "models": ["mini"]}}}))
        for total, extra, expected in [(6, {}, 4), (0, {}, 1), (6, {"GAP_FAST_CONNECT_RETRIES": "1"}, 2)]:
            p = lab.run([], expected=75, sid=f"refused-{expected}",
                        provider="custom", extra=("-m", "local/mini"),
                        GAP_NETWORK_RETRIES=str(total), **extra)
            assert "private-marker" not in p.stdout + p.stderr
            event = json.loads(p.stdout.splitlines()[-1])
            stats = event["telemetry"]["network"]
            assert stats["errors"] == {"connection_refused": expected}, stats
            assert stats["attempts"] == expected, stats
            assert stats["fast_limit_hits"] == int(total > 0), stats
            assert (stats["backoff_ms"] > 0) == (expected > 1), stats


@case
def fast_limit_does_not_override_retry_after(lab):
    p = lab.run([(429, "busy", {"retry-after-ms": "150"}), OK],
                GAP_NETWORK_RETRIES="1", GAP_FAST_CONNECT_RETRIES="0")
    stats = json.loads(p.stdout.splitlines()[-1])["telemetry"]["network"]
    assert stats["errors"] == {"rate_limit": 1} and stats["attempts"] == 2, stats
    assert stats["backoff_ms"] >= 145 and not stats["fast_limit_hits"], stats
