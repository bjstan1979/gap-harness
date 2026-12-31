"""Offline transport faults through the custom-provider release CLI."""

import json
import os
import subprocess
import tempfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread

from custom_provider import BINARY, OK, delta, tool


def exercise(root, count, faults, *flags, expected=0, trace=False):
    sent = []
    steps = list(faults)
    position = 0

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            nonlocal position
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            sent.append(body)
            fault = steps.pop(0)[1] if steps and steps[0][0] == position + 1 else None
            if fault == "disconnect":
                self.close_connection = True
                return
            if fault == "busy":
                self.send_response(503)
                self.send_header("retry-after-ms", "10")
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            if fault == "partial":
                event = tool("bash", call_id="lost", command="echo lost >> steps")
                self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
                return
            position += 1
            events = (
                OK
                if position == count
                else [
                    tool(
                        "bash",
                        call_id=f"k{position}",
                        command=f"echo {position} >> steps",
                    ),
                    delta("tool_calls"),
                ]
            )
            if position != count:
                events.append(OK[-1])  # a metered response before and after each outage
            for event in events:
                self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
            self.wfile.write(b"data: [DONE]\n\n")

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    Thread(target=server.serve_forever, daemon=True).start()
    home = root / ".gap-harness"
    home.mkdir()
    provider = {
        "base_url": f"http://127.0.0.1:{server.server_port}/v1",
        "models": ["mini"],
    }
    (home / "providers.json").write_text(json.dumps({"providers": {"local": provider}}))
    env = {k: v for k, v in os.environ.items() if not k.startswith("GAP_")}
    env.update(GAP_HOME=str(root), HOME=str(root), NO_PROXY="127.0.0.1")
    if trace:
        env["GAP_CACHE_TRACE"] = "1"
    try:
        p = subprocess.run(
            [
                BINARY,
                "-P",
                "custom",
                "-m",
                "local/mini",
                "--session",
                "long",
                *flags,
                "-p",
                "run",
            ],
            cwd=root,
            env=env,
            capture_output=True,
            text=True,
            timeout=120,
            check=False,
        )
    finally:
        server.shutdown()
        server.server_close()
    print(
        flags,
        "exit",
        p.returncode,
        "http",
        len(sent),
        "responses",
        position,
        flush=True,
    )
    assert p.returncode == expected, (p.stderr[-450:], p.stdout[-400:])
    assert not steps
    assert len(list((home / "sessions").glob("*/long.jsonl"))) == 1
    if not expected:
        assert position == count and "COMPLETE" in p.stdout
        assert (root / "steps").read_text().splitlines() == list(
            map(str, range(1, count))
        )
        assert len(sent) == count + len(faults)
    else:
        assert position == 1 and len(sent) == 8
        assert (root / "steps").read_text().splitlines() == ["1"]
    return sent, p


def run(*args, **kwargs):
    with tempfile.TemporaryDirectory() as d:
        return exercise(Path(d), *args, **kwargs)


if __name__ == "__main__":
    run(3, [], "--json")
    sent, _ = run(3, [(2, "disconnect"), (3, "partial")], "--json")
    assert sent[1] == sent[2] and sent[3] == sent[4]
    _, quiet = run(3, [(2, "busy")] * 7, "--supervise", "--json", "--result-only")
    final = json.loads(quiet.stdout)
    assert final["type"] == "done" and final["usage"]["inputTokens"] == 300
    assert final["telemetry"]["total_requests"] == 4
    # The failed dispatch reserves a logical request across --recover.
    _, long = run(
        200,
        [(106, "disconnect")] + [(155, "busy")] * 7,
        "--supervise",
        "--json",
        "--max-requests",
        "201",
        trace=True,
    )
    events = list(map(json.loads, long.stdout.splitlines()))
    kinds = [e["type"] for e in events]
    assert kinds.count("session") == kinds.count("done") == 1
    assert kinds.count("usage") == 200
    assert kinds.count("tool_start") == kinds.count("tool_end") == 199
    assert sum(e.get("phase") == "model_wait" for e in events) == 201
    assert sum(e.get("source") == "supervisor" for e in events) == 1
    final = events[-1]
    assert final["status"] == "completed" and final["sessionId"] == "long"
    assert final["usage"] == {
        "requests": 200,
        "inputTokens": 20000,
        "outputTokens": 1000,
        "cachedTokens": 12800,
    }
    assert final["telemetry"]["total_requests"] == 201
    trace = final["telemetry"]["cache_trace"]
    assert len(trace) == 201
    assert sum(r["success"] for r in trace) == 200
    assert sum("first" in r["changes"] for r in trace) == 2
    assert sum(r["cached"] or 0 for r in trace) == 12800
    assert final["telemetry"]["parent_tool_calls"] == 199
    assert final["telemetry"]["wall_s"] >= 2
    assert final["supervisor"] == {"restarts": 1, "metricsIncomplete": False}
    _, limited = run(
        3, [(2, "busy")] * 7, "--supervise", "--json", "--max-requests", "2", expected=3
    )
    assert json.loads(limited.stdout.splitlines()[-1])["status"] == "budget_exhausted"
    _, stopped = run(
        3, [(2, "busy")] * 7, "--supervise", "--json", "--timeout", "1", expected=124
    )
    verdicts = [
        e for e in map(json.loads, stopped.stdout.splitlines()) if e["type"] == "done"
    ]
    assert len(verdicts) == 1 and verdicts[0]["status"] == "interrupted"
    assert verdicts[0]["usage"]["requests"] == 1
