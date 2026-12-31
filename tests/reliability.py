"""Offline fault injection against the actual CLI. Run after cargo build --release."""
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from session_tui import EXE, make_fake_codex_auth


def text(value="COMPLETE"):
    return {"type": "response.output_text.delta", "delta": value}


def call(name, **args):
    return {"type": "response.output_item.done", "item": {
        "type": "function_call", "id": "fc", "call_id": "c", "name": name,
        "arguments": json.dumps(args)}}


def bash(cmd):
    return call("bash", command=cmd)


done = {"type": "response.completed", "response": {}}


def output(body):
    return [x["output"] for x in body["input"] if x.get("type") == "function_call_output"][-1]


class Mock(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        bodies.append(body)
        action = steps.pop(0) if steps else (500, "unexpected request")
        if isinstance(action, tuple):
            self.send_response(action[0])
            self.send_header("retry-after-ms", "10")
            self.end_headers()
            self.wfile.write(action[1].encode())
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in action:
            if event == "stall":
                stalled.set()
                time.sleep(4)
                return
            if "item" in event:
                event["item"]["call_id"] = f"c_{len(bodies)}_{action.index(event)}"
            self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
            self.wfile.flush()


def run(plan, expected=0, *, provider="codex", sid="case", recover=False, supervise=False, **options):
    steps[:] = plan
    bodies.clear()
    cmd = [binary, "-P", provider, "--session", sid]
    if provider == "custom":
        cmd += ["-m", "local/mock"]
    cmd += ["--supervise"] if supervise else ["--json"]
    cmd += ["--recover"] if recover else ["-p", "Continue the audit"]
    proc = subprocess.run(cmd, env={**env, **options}, cwd=wd, capture_output=True, text=True, timeout=25)
    assert proc.returncode == expected and not steps, (cmd, proc.returncode, proc.stderr, proc.stdout[-1000:], steps)
    if supervise:
        return proc.stdout
    if not proc.stdout.strip():
        assert expected, proc.stderr
        return
    result = json.loads(proc.stdout.splitlines()[-1])
    assert result["type"] == "done" and result["aborted"] == (expected != 0), result
    return result


def suite():
    ok = [text(), done]
    for provider in ("codex", "codebuddy"):
        success = ok if provider == "codex" else [
            {"choices": [{"delta": {"content": "COMPLETE"}, "finish_reason": "stop"}]}]
        result = run([(503, "outage"), success], provider=provider, GAP_NETWORK_RETRIES="1")
        assert result["text"] == "COMPLETE"
        span = result["telemetry"]["request_spans"][0]
        timing = span["network"]
        failed, recovered = timing["attempts"]
        assert failed["error"] == "http_transient" and recovered["error"] is None, timing
        assert timing["failed_attempt_ms"] == failed["duration_ms"]
        assert timing["backoff_ms"] == failed["backoff_ms"] > 0
        assert timing["success_ttft_ms"] + timing["generation_ms"] == recovered["duration_ms"]
        assert span["ttft_ms"] >= timing["backoff_ms"] + timing["success_ttft_ms"]
        assert recovered["connections"] and timing["tls_ms"] is None
        assert timing["connect_ms"] == sum(c["connect_ms"] for a in timing["attempts"] for c in a["connections"])
        journal = next((wd.parent / ".gap-harness" / "sessions").glob("*/case.jsonl"))
        last = json.loads(journal.read_text().splitlines()[-1])
        assert last["telemetry"]["request_spans"][0]["network"] == timing
        assert run([(429, "insufficient_quota")], 1, provider=provider, GAP_NETWORK_RETRIES="1")["status"] == "failed"
        assert run([(503, "unavailable")], 75, provider=provider)["status"] == "interrupted"
    config = wd.parent / "mock-providers.json"
    config.write_text(json.dumps({"providers": {"local": {"base_url": base, "models": ["mock"]}}}))
    success = [{"choices": [{"delta": {"content": "COMPLETE"}, "finish_reason": "stop"}]}]
    result = run([(503, "outage")] * 6 + [success], provider="custom", sid="network",
                 GAP_PROVIDERS_PATH=str(config), GAP_NETWORK_RETRIES="6")
    span = result["telemetry"]["request_spans"][0]
    timing = span["network"]
    attempts = timing["attempts"]
    assert len(attempts) == 7 and span["retries"] == 6
    assert all(a["error"] == "http_transient" for a in attempts[:-1])
    assert timing["backoff_ms"] == sum(a["backoff_ms"] for a in attempts) >= 60
    assert timing["failed_attempt_ms"] == sum(a["duration_ms"] for a in attempts[:-1])
    assert timing["success_ttft_ms"] == attempts[-1]["first_event_ms"]
    assert timing["generation_ms"] + timing["success_ttft_ms"] == attempts[-1]["duration_ms"]
    print("PASS custom provider: six failed attempts separated from successful response")
    assert run([[{"choices": [{"delta": {"content": "partial"}}]}]], 75, provider="codebuddy")["text"] == ""
    run([[{"choices": [{"delta": {"content": "cut"}, "finish_reason": "length"}]}]], 1, provider="codebuddy")
    print("PASS both providers: HTTP retries, quota, incomplete streams")

    assert run([[text("partial")]], 75)["text"] == ""
    run([[text("cut"), {"type": "response.incomplete"}]], 1)
    run([[text("partial"), "stall"]], 75, GAP_STREAM_IDLE_SECS="1")
    run([[{"type": "response.failed"}]], 1)
    run([[done]], 75)
    marker = wd / "marker"
    run([[bash("echo bad >> marker")], ok], GAP_NETWORK_RETRIES="1")
    assert not marker.exists()
    malformed = bash("true")
    malformed["item"]["arguments"] = "{"
    run([[bash("echo bad >> marker"), malformed, done]], 1)
    assert not marker.exists()
    print("PASS idle timeout, truncated stream, invalid tool batch without side effects")

    for mode in ("ok", "failed", "partial"):
        plan = [[bash("true"), done] for _ in range(3)] + [[bash("true"), bash("pwd"), done]]
        summary = {"ok": [text("SUMMARY"), done], "failed": (400, "rejected"), "partial": [text("PARTIAL")]}
        run(plan + [summary[mode], ok], sid="compact_" + mode, GAP_AUTO_COMPACT_TOKENS="1")
        inp = bodies[-1]["input"]
        calls = {i["call_id"] for i in inp if i.get("type") == "function_call"}
        outputs = {i["call_id"] for i in inp if i.get("type") == "function_call_output"}
        assert calls == outputs and calls, inp
        if mode == "ok":
            assert "SUMMARY" in str(inp)
        else:
            assert "Context recovery" not in str(inp)
            assert sum(i.get("type") == "function_call_output" for i in inp) == 5
        assert "PARTIAL" not in str(inp)
    run([[bash("printf '%05000d' 1"), done], (400, "context_length_exceeded"), ok], sid="overflow")
    assert "Context reduced" in output(bodies[-1])
    print("PASS compaction boundaries, failed/truncated summaries, context overflow")

    run([[bash("true"), done], [bash("echo blocked > marker"), done]],
        3, sid="turn_cap_attempt", GAP_MAX_TURN_TOOL_CALLS="1")
    assert not marker.exists()
    result = run([[bash("true"), done], [text("LIMIT"), done]],
                 3, sid="turn_cap_final", GAP_MAX_TURN_TOOL_CALLS="1")
    assert result["status"] == "budget_exhausted" and result["text"] == "LIMIT"
    assert bodies[-1].get("tool_choice") == "none" and bodies[-1].get("tools")
    assert bodies[-1]["input"][0] == bodies[-2]["input"][0]
    assert not marker.exists()
    print("PASS budget exhaustion permits a final answer without tools")

    run([[bash("echo once >> marker"), done], (503, "outage")], 75, sid="resume")
    run([ok], sid="resume", recover=True)
    assert marker.read_text() == "once\n" and "Harness recovery" in str(bodies[0])
    run([], 1, sid="resume", recover=True)
    run([["stall"]], 75, sid="transport", GAP_STREAM_IDLE_SECS="1")
    assert "COMPLETE" in run([(503, "one"), ok], sid="super", supervise=True)
    assert "Harness recovery" in str(bodies[-1])
    print("PASS durable recovery, completed run refusal and supervisor restart")

    for sig, sid in [(signal.SIGKILL, "crash"), (signal.SIGINT, "cancel")]:
        steps[:] = [["stall"]]
        stalled.clear()
        proc = subprocess.Popen([binary, "-P", "codex", "--session", sid, "-p", "audit"],
                                cwd=wd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        assert stalled.wait(5)
        proc.send_signal(sig)
        proc.communicate(timeout=5)
        if sig == signal.SIGINT:
            assert proc.returncode == 130
            run([], 1, sid=sid, recover=True)
        else:
            run([ok], sid=sid, recover=True)
    print("PASS killed process resumes, Ctrl+C stays cancelled")

    # Kill after a real side effect, before its tool result is journaled.
    steps[:] = [[bash("echo first >> uncertain; sleep 0.4"), done]]
    proc = subprocess.Popen([binary, "-P", "codex", "--session", "midtool", "-p", "audit"],
                            cwd=wd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    for _ in range(100):
        if (wd / "uncertain").exists():
            break
        time.sleep(.03)
    proc.kill()
    proc.communicate(timeout=5)
    run([ok], sid="midtool", recover=True)
    assert "outcome unknown" in output(bodies[-1])
    assert (wd / "uncertain").read_text() == "first\n"
    print("PASS uncertain tool outcome is reported without automatic replay")

    if Path("/proc/self/task").exists():
        stalled.clear()
        steps[:] = [[bash("echo once >> supervised"), done], ["stall"], ok]
        proc = subprocess.Popen([binary, "-P", "codex", "--session", "supercrash", "--supervise",
                                 "-p", "audit"], cwd=wd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        assert stalled.wait(5)
        children = Path(f"/proc/{proc.pid}/task/{proc.pid}/children").read_text().split()
        assert len(children) == 1, children
        os.kill(int(children[0]), signal.SIGKILL)
        stdout, stderr = proc.communicate(timeout=12)
        assert proc.returncode == 0 and b"COMPLETE" in stdout, stderr
        assert (wd / "supervised").read_text() == "once\n"
        assert "Harness recovery" in str(bodies[-1])
        print("PASS supervisor restarted a killed worker without repeating a completed write")

    run([[bash("echo step >> long"), done] for _ in range(75)] + [ok], sid="long")
    assert (wd / "long").read_text().splitlines() == ["step"] * 75
    # Check what the model saw after each command, including successful ones.
    assert len(bodies) == 76
    for body in bodies[1:]:
        assert output(body).strip() == "(no output)", output(body)
    print("PASS 75 consecutive real shell commands without background warnings")

    # Recovery notices must not displace the request on the reduced-context path.
    for attempt in range(3):
        run([(503, "outage")], 75, sid="multiple", recover=attempt > 0)
    run([[bash("true"), done] for _ in range(4)] + [(400, "context_length_exceeded"), ok],
        sid="multiple", recover=True)
    assert "Continue the audit" in str(bodies[-1]["input"])
    assert str(bodies[-1]["input"]).count("Harness recovery") <= 1
    print("PASS original request survives three recoveries and context fallback")

    run([[bash("true"), done], (503, "outage")],
        75, sid="capped_resume", GAP_MAX_TURN_TOOL_CALLS="1")
    assert bodies[-1].get("tool_choice") == "none"
    result = run([ok], 3, sid="capped_resume", recover=True)
    assert result["status"] == "budget_exhausted" and bodies[-1].get("tool_choice") == "none"
    run([[bash("true"), done], (503, "outage")],
        75, sid="partial_budget", GAP_MAX_TURN_TOOL_CALLS="2")
    run([[bash("echo one >> allowed"), done], ok], 3, sid="partial_budget", recover=True)
    assert (wd / "allowed").read_text() == "one\n"
    assert [body.get("tool_choice") for body in bodies] == ["auto", "none"]

    (wd / "test_evidence.py").write_text("import unittest\nclass TestEvidence(unittest.TestCase):\n    def test_ok(self): pass\n")
    run([[bash("python3 -m unittest"), done], (503, "outage")], 75, sid="evidence_resume")
    run([ok], sid="evidence_resume", recover=True)
    report = str(bodies[-1]["input"])
    assert "Unknown · passed" in report and "workspace continuity unknown after interruption" in report, report

    run([(503, "outage")], 75, sid="timed_budget", GAP_MAX_TURN_SECS="2")
    time.sleep(2)
    run([ok], 3, sid="timed_budget", recover=True)
    assert bodies[-1].get("tool_choice") == "none"
    run([ok], sid="timed_budget")
    assert bodies[-1].get("tool_choice") == "auto" and bodies[-1].get("tools"), (
        "A real new request must receive its own budget"
    )
    print("PASS recovery preserves turn limits, deadline, final-only state and historical evidence")

    if Path("/proc/self/task").exists():
        item = wd / "item"
        item.write_text("original")
        run([[call("edit", path="item", edits=[{"oldText": "original", "newText": "edited"}]), done], ok], sid="orphan")
        assert item.read_text() == "edited"
        run([[call("bg_task", action="start",
                   command="echo $PPID > helper; sleep 1.5; echo late > item"), done], ok], sid="orphan")
        job_id = json.loads(output(bodies[-1]))["id"]
        for _ in range(100):
            if (wd / "helper").exists() and (wd / "helper").read_text().strip():
                break
            time.sleep(.02)
        pid = int((wd / "helper").read_text())
        cmdline = Path(f"/proc/{pid}/cmdline").read_bytes()
        assert b"--job-worker" in cmdline and job_id.encode() in cmdline
        os.kill(pid, signal.SIGKILL)
        time.sleep(.1)
        run([[call("bg_task", action="status", id=job_id), done], ok], sid="orphan")
        assert json.loads(output(bodies[-1]))["status"] in ("draining", "interrupted")
        print("PASS worker death marks orphan job draining/interrupted cleanly")

        # A subprocess can close every inherited lease. Track the draining state
        # until the remaining process exits even when the worker is gone.
        command = """echo $PPID > owner; python3 -c 'import subprocess; subprocess.run(["bash","-c","touch child_ready; sleep 1.5"],close_fds=True)'"""
        run([[call("bg_task", action="start", command=command), done], ok], sid="closedfds")
        job_id = json.loads(output(bodies[-1]))["id"]
        for _ in range(100):
            if (wd / "child_ready").exists():
                break
            time.sleep(.02)
        assert (wd / "child_ready").exists()
        pid = int((wd / "owner").read_text())
        cmdline = Path(f"/proc/{pid}/cmdline").read_bytes()
        assert b"--job-worker" in cmdline and job_id.encode() in cmdline
        os.kill(pid, signal.SIGKILL)
        time.sleep(.1)
        run([[call("bg_task", action="status", id=job_id), done], ok], sid="closedfds")
        assert json.loads(output(bodies[-1]))["status"] == "draining"
        run([[call("bg_task", action="wait", id=job_id, timeout=4), done], ok], sid="closedfds")
        assert json.loads(output(bodies[-1]))["status"] == "interrupted"
        print("PASS orphan with closed descriptors remains tracked until exit")

    def job(action, **args):
        run([[call("bg_task", action=action, **args), done], ok], sid="jobs")
        return json.loads(output(bodies[-1]))

    # Job workers inherit public settings and a cancellation chain, but the
    # outer call marker must not outlive its tool. Check inside the actual shell.
    probe = (
        'test "$GAP_AUTO_COMPACT_TOKENS" = 240000 && test "$GAP_SUBAGENT" = 1 '
        '&& test -n "$GAP_LINKED_CANCEL" && test -z "$GAP_TOOL_CALL" '
        '&& test -n "$GAP_SESSION_ID" && test -f "$GAP_SESSION_FILE" || exit 91; '
    )
    job_id = job("start", command=probe + "sleep 0.5; head -c 100000 /dev/zero | tr '\\0' x; echo END")["id"]
    assert job("list")[0]["id"] == job_id
    record = job("wait", id=job_id, timeout=5)
    assert record["status"] == "completed" and record["output_bytes"] > 100000
    assert record["tail"].endswith("END\n") and len(record["tail"]) <= 24000
    job_id = job("start", command="sleep 60")["id"]
    assert job("status", id=job_id)["status"] == "running"
    assert job("cancel", id=job_id)["status"] == "cancelled"
    failed = job("start", command="echo ERR >&2; exit 7")["id"]
    record = job("wait", id=failed)
    assert record["status"] == "failed" and record["exit_code"] == 7 and "ERR" in record["tail"]
    job_id = job("start", command="sleep 60", timeout=1)["id"]
    assert job("wait", id=job_id, timeout=4)["status"] == "timed_out"
    print("PASS detached jobs across CLI exits, bounded tail, cancel and timeout")


if __name__ == "__main__":
    binary = Path(os.getenv("GAP_TEST_EXE", EXE)).resolve()
    steps, bodies, stalled = [], [], threading.Event()
    with tempfile.TemporaryDirectory() as home, ThreadingHTTPServer(("127.0.0.1", 0), Mock) as server:
        wd = Path(home) / "project"
        wd.mkdir()
        make_fake_codex_auth(Path(home))
        base = f"http://127.0.0.1:{server.server_port}"
        env = {k: v for k, v in os.environ.items()
               if not k.startswith(("GAP_", "CODEBUDDY_", "CODEX_", "PI_"))}
        env.update(HOME=home, CODEX_BASE_URL=base, CODEBUDDY_ENDPOINT=base,
                   CODEBUDDY_API_KEY="fake", GAP_NETWORK_RETRIES="0", GAP_AUTO_COMPACT="1",
                   NO_PROXY="127.0.0.1", GAP_AUTO_COMPACT_TOKENS="240000")
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            suite()
        finally:
            server.shutdown()
