#!/usr/bin/env python3
"""Layer 3 Protocol C: Real-Model HTTP/SSE Network Chaos & Provider Fault-Injection Suite.

Starts a local transparent reverse proxy in front of a real custom OpenAI-compatible
endpoint (chosen with --endpoint and --model from ~/.gap-harness/providers.json) and
injects realistic upstream network/provider failures:
  1. HTTP 429 Too Many Requests with Retry-After header
  2. HTTP 502/503 outage storm escalating from worker retries to --supervise --recover
  3. Mid-stream SSE truncation (abrupt TCP drop before finish_reason / [DONE])
  4. Mid-stream SSE idle hang triggering GAP_STREAM_IDLE_SECS
  5. Silent upstream stall triggering GAP_SUPERVISE_STALL_SECS watchdog restart
"""

from __future__ import annotations

import argparse
import datetime as dt
import http.client
import json
import os
import shutil
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import uuid
from dataclasses import asdict, dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Callable

if __package__:
    from .soak_process import find_session_jsonl, start_capture
else:
    from soak_process import find_session_jsonl, start_capture


DEFAULT_BIN = os.path.expanduser("~/.local/bin/gap-harness")
DEFAULT_PROVIDERS = os.path.expanduser("~/.gap-harness/providers.json")


@dataclass
class ProxyEvent:
    req_num: int
    action: str
    detail: str
    elapsed_sec: float


@dataclass
class NetworkScenarioResult:
    name: str
    passed: bool
    exit_code: int
    duration_sec: float
    total_requests: int
    faults_injected: int
    retry_events: int
    supervisor_restarts: int
    jsonl_lines: int
    jsonl_corrupt_lines: int
    verifier_ok: bool
    verifier_detail: str
    proxy_events: list[ProxyEvent] = field(default_factory=list)
    stderr_highlights: list[str] = field(default_factory=list)
    error: str | None = None


class ChaosProxyServer(ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True

    def __init__(
        self,
        upstream_base_url: str,
        api_key: str,
        policy_fn: Callable[[int], tuple[str, dict]],
    ):
        super().__init__(("127.0.0.1", 0), ChaosProxyHandler)
        parsed = urllib.parse.urlparse(upstream_base_url.rstrip("/"))
        self.upstream_scheme = parsed.scheme
        self.upstream_host = parsed.hostname or ""
        self.upstream_port = parsed.port or (443 if parsed.scheme == "https" else 80)
        self.upstream_base_path = parsed.path.rstrip("/")
        self.api_key = api_key
        self.policy_fn = policy_fn
        self.lock = threading.Lock()
        self.req_counter = 0
        self.t0 = time.monotonic()
        self.events: list[ProxyEvent] = []
        self.stop_event = threading.Event()

    def next_req(self) -> tuple[int, str, dict]:
        with self.lock:
            self.req_counter += 1
            n = self.req_counter
            action, params = self.policy_fn(n)
            self.events.append(
                ProxyEvent(
                    req_num=n,
                    action=action,
                    detail=json.dumps(params, ensure_ascii=False),
                    elapsed_sec=round(time.monotonic() - self.t0, 2),
                )
            )
            return n, action, params


class ChaosProxyHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format: str, *args) -> None:
        return  # suppress noisy default stderr logging

    def _open_upstream(self) -> http.client.HTTPConnection:
        srv: ChaosProxyServer = self.server  # type: ignore[assignment]
        if srv.upstream_scheme == "https":
            ctx = ssl.create_default_context()
            return http.client.HTTPSConnection(srv.upstream_host, srv.upstream_port, timeout=90, context=ctx)
        return http.client.HTTPConnection(srv.upstream_host, srv.upstream_port, timeout=90)

    def _forward_path(self) -> str:
        srv: ChaosProxyServer = self.server  # type: ignore[assignment]
        # Incoming path is e.g. /v1/chat/completions; map onto upstream_base_path
        rel = self.path
        if rel.startswith("/v1/"):
            rel = rel[3:]
        elif rel == "/v1":
            rel = ""
        return f"{srv.upstream_base_path}{rel}"

    def _write_json_error(self, code: int, body_obj: dict, extra_headers: dict[str, str] | None = None) -> None:
        raw = json.dumps(body_obj).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Connection", "close")
        if extra_headers:
            for k, v in extra_headers.items():
                self.send_header(k, v)
        self.end_headers()
        self.wfile.write(raw)
        self.wfile.flush()

    def do_POST(self) -> None:
        srv: ChaosProxyServer = self.server  # type: ignore[assignment]
        content_len = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(content_len) if content_len > 0 else b""

        req_num, action, params = srv.next_req()
        print(f"    [proxy] req #{req_num} -> {action} {params or ''}", flush=True)

        if action == "http_error":
            code = int(params["code"])
            extra = {}
            if "retry_after" in params:
                extra["Retry-After"] = str(params["retry_after"])
            self._write_json_error(
                code,
                {"error": {"message": params.get("message", f"Injected HTTP {code}"), "type": "chaos_proxy"}},
                extra_headers=extra,
            )
            return

        if action == "silent_stall":
            secs = float(params.get("secs", 25))
            srv.stop_event.wait(timeout=secs)
            try:
                self._write_json_error(504, {"error": {"message": "Injected stall timeout"}})
            except OSError:
                pass
            return

        if action == "sse_idle_hang":
            secs = float(params.get("secs", 15))
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream; charset=utf-8")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "close")
            self.end_headers()
            try:
                chunk = (
                    'data: {"id":"chaos-hang","object":"chat.completion.chunk",'
                    '"choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}\n\n'
                ).encode("utf-8")
                self.wfile.write(chunk)
                self.wfile.flush()
                srv.stop_event.wait(timeout=secs)
            except OSError:
                pass
            return

        # Forward to real upstream (either pass-through or mid-stream truncation)
        conn = self._open_upstream()
        try:
            fwd_headers = {
                "Authorization": f"Bearer {srv.api_key}",
                "Content-Type": self.headers.get("Content-Type", "application/json"),
                "Accept": self.headers.get("Accept", "text/event-stream"),
                "User-Agent": "gap-harness-chaos-proxy/0.1",
            }
            conn.request("POST", self._forward_path(), body=body, headers=fwd_headers)
            resp = conn.getresponse()

            self.send_response(resp.status, resp.reason)
            ctype = resp.getheader("Content-Type", "application/octet-stream")
            self.send_header("Content-Type", ctype)
            self.send_header("Connection", "close")
            self.end_headers()

            if action == "truncate_sse":
                max_events = int(params.get("after_events", 5))
                seen = 0
                while not srv.stop_event.is_set():
                    line = resp.readline()
                    if not line:
                        break
                    self.wfile.write(line)
                    self.wfile.flush()
                    if line.startswith(b"data:"):
                        seen += 1
                        if seen >= max_events:
                            # Abruptly drop connection mid-stream without [DONE]
                            self.close_connection = True
                            break
                return

            # Clean pass-through streaming
            while not srv.stop_event.is_set():
                line = resp.readline()
                if not line:
                    break
                try:
                    self.wfile.write(line)
                    self.wfile.flush()
                except OSError:
                    break
        except Exception as e:
            try:
                self._write_json_error(502, {"error": {"message": f"Proxy upstream error: {e}"}})
            except OSError:
                pass
        finally:
            conn.close()


def inspect_jsonl(path: Path | None) -> tuple[int, int]:
    if path is None or not path.exists():
        return 0, 0
    total = 0
    corrupt = 0
    for raw in path.read_text(encoding="utf-8", errors="replace").splitlines():
        if not raw.strip():
            continue
        total += 1
        try:
            json.loads(raw)
        except json.JSONDecodeError:
            corrupt += 1
    return total, corrupt


def load_real_provider(providers_path: str, provider_name: str, model_id: str) -> tuple[str, str, dict]:
    cfg = json.loads(Path(providers_path).read_text(encoding="utf-8"))
    prov = (cfg.get("providers") or {}).get(provider_name)
    if not prov:
        raise SystemExit(f"Provider '{provider_name}' not found in {providers_path}")
    api_key = prov.get("api_key")
    if not api_key and prov.get("api_key_env"):
        api_key = os.environ.get(prov["api_key_env"], "")
    if not api_key:
        raise SystemExit(f"No api_key available for provider '{provider_name}'")
    model_cfg = next(
        (m for m in (prov.get("models") or []) if isinstance(m, dict) and m.get("id") == model_id),
        {"id": model_id, "context_window": 270000, "max_output_tokens": 128000, "efforts": ["off", "low", "medium", "high"]},
    )
    return prov["base_url"], api_key, model_cfg


def run_network_scenario(
    name: str,
    bin_path: str,
    upstream_base_url: str,
    api_key: str,
    model_cfg: dict,
    policy_fn: Callable[[int], tuple[str, dict]],
    prompt: str,
    verify_fn: Callable[[Path, list[str], list[ProxyEvent]], tuple[bool, str]],
    supervise: bool = False,
    extra_env: dict[str, str] | None = None,
    timeout_sec: int = 180,
) -> NetworkScenarioResult:
    tmp_root = Path(tempfile.mkdtemp(prefix=f"gap-net-chaos-{name}-"))
    tmp_home = tmp_root / "home"
    workdir = tmp_root / "repo"
    tmp_home.mkdir(parents=True)
    workdir.mkdir(parents=True)

    subprocess.run(["git", "init", "-q"], cwd=workdir, check=True)
    subprocess.run(["git", "config", "user.email", "eval@example.com"], cwd=workdir, check=True)
    subprocess.run(["git", "config", "user.name", "eval"], cwd=workdir, check=True)
    (workdir / "README.md").write_text(f"# {name}\n", encoding="utf-8")
    subprocess.run(["git", "add", "README.md"], cwd=workdir, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=workdir, check=True)

    proxy = ChaosProxyServer(upstream_base_url, api_key, policy_fn)
    port = proxy.server_address[1]
    proxy_thread = threading.Thread(target=proxy.serve_forever, daemon=True)
    proxy_thread.start()

    # Temporary providers.json pointing at our local chaos proxy (no real secret written here)
    providers_file = tmp_root / "providers.json"
    providers_file.write_text(
        json.dumps(
            {
                "providers": {
                    "chaos": {
                        "base_url": f"http://127.0.0.1:{port}/v1",
                        "api_key": "local-proxy-dummy",
                        "defaults": {"max_tokens_field": "max_tokens"},
                        "models": [model_cfg],
                    }
                }
            },
            indent=2,
        ),
        encoding="utf-8",
    )

    session_id = f"netchaos-{name}-{uuid.uuid4().hex[:8]}"
    cmd = [bin_path]
    if supervise:
        cmd.append("--supervise")
    cmd.extend([
        "-P",
        "custom",
        "-m",
        f"chaos/{model_cfg['id']}",
        "--session",
        session_id,
        "-p",
        prompt,
    ])

    env = os.environ.copy()
    env["HOME"] = str(tmp_home)
    env["GAP_PROVIDERS_PATH"] = str(providers_file)
    env["GAP_MAX_TURN_TOOL_CALLS"] = "30"
    if extra_env:
        env.update(extra_env)

    stderr_lines: list[str] = []
    lock = threading.Lock()

    t0 = time.monotonic()
    error_msg: str | None = None
    proc, readers = start_capture(cmd, workdir, env, lock, stderr_lines)

    try:
        exit_code = proc.wait(timeout=timeout_sec)
    except subprocess.TimeoutExpired:
        error_msg = f"Timed out after {timeout_sec}s"
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
        exit_code = -1
    finally:
        proxy.stop_event.set()
        proxy.shutdown()
        proxy.server_close()
        for reader in readers:
            reader.join(timeout=3)

    duration = round(time.monotonic() - t0, 2)
    jsonl_path = find_session_jsonl(tmp_home, session_id)
    j_lines, j_corrupt = inspect_jsonl(jsonl_path)

    with lock:
        err_copy = list(stderr_lines)

    retry_events = sum(1 for ln in err_copy if "[retry]" in ln)
    sup_restarts = sum(1 for ln in err_copy if "[supervisor]" in ln and ("resuming in" in ln or "restarting" in ln))
    faults_injected = sum(1 for ev in proxy.events if ev.action != "pass")

    verifier_ok, verifier_detail = verify_fn(workdir, err_copy, proxy.events)

    highlights = [
        ln
        for ln in err_copy
        if any(k in ln for k in ("[retry]", "[supervisor]", "[error]", "[session]"))
    ][:30]

    passed = (
        error_msg is None
        and exit_code == 0
        and faults_injected > 0
        and j_corrupt == 0
        and verifier_ok
    )

    if passed:
        shutil.rmtree(tmp_root, ignore_errors=True)
    else:
        error_msg = (error_msg or "verification failed") + f" (kept at {tmp_root})"

    return NetworkScenarioResult(
        name=name,
        passed=passed,
        exit_code=exit_code,
        duration_sec=duration,
        total_requests=proxy.req_counter,
        faults_injected=faults_injected,
        retry_events=retry_events,
        supervisor_restarts=sup_restarts,
        jsonl_lines=j_lines,
        jsonl_corrupt_lines=j_corrupt,
        verifier_ok=verifier_ok,
        verifier_detail=verifier_detail,
        proxy_events=proxy.events,
        stderr_highlights=highlights,
        error=error_msg,
    )


def verify_python_module(workdir: Path, mod: str, test_file: str, check_expr: str) -> tuple[bool, str]:
    for f in (f"{mod}.py", test_file):
        if not (workdir / f).exists():
            return False, f"missing {f}"
    ut = subprocess.run(
        [sys.executable, "-m", "unittest", "-q", test_file],
        cwd=workdir,
        capture_output=True,
        text=True,
        timeout=20,
    )
    if ut.returncode != 0:
        return False, f"unittest failed: {ut.stderr[-250:]}"
    chk = subprocess.run(
        [sys.executable, "-c", check_expr],
        cwd=workdir,
        capture_output=True,
        text=True,
        timeout=10,
    )
    if chk.returncode != 0:
        return False, f"contract failed: {chk.stderr.strip()}"
    return True, f"{mod}.py + {test_file} passed unittest and contract"


def main() -> int:
    ap = argparse.ArgumentParser(description="Layer 3 Protocol C: Network Chaos Fault-Injection Suite")
    ap.add_argument("--bin", default=DEFAULT_BIN)
    ap.add_argument("--providers", default=DEFAULT_PROVIDERS)
    ap.add_argument("--endpoint", required=True)
    ap.add_argument("--model", required=True)
    ap.add_argument("--only", help="Comma-separated scenario names")
    args = ap.parse_args()

    upstream_url, api_key, model_cfg = load_real_provider(args.providers, args.endpoint, args.model)

    def make_ver(mod: str, tf: str, expr: str, req_retry: bool = False, req_sup: bool = False, req_stall: bool = False):
        def _v(workdir: Path, err: list[str], _events: list[ProxyEvent]) -> tuple[bool, str]:
            ok, detail = verify_python_module(workdir, mod, tf, expr)
            if not ok:
                return False, detail
            if req_retry and not any("[retry]" in ln for ln in err):
                return False, "expected [retry] event in stderr"
            if req_sup and not any("[supervisor]" in ln and "resuming in" in ln for ln in err):
                return False, "expected supervisor resuming event in stderr"
            if req_stall and not any("stalled" in ln for ln in err):
                return False, "expected supervisor stall detection in stderr"
            return True, detail
        return _v

    scenarios = [
        (
            "rate_limit_429_retry_after",
            lambda n: (
                ("http_error", {"code": 429, "retry_after": 1, "message": "Rate limit exceeded"})
                if n in (1, 2)
                else ("pass", {})
            ),
            (
                "Create calc.py with add(a, b) and factorial(n) (raising ValueError for negative n), "
                "and test_calc.py with unittest cases. Run `python3 -m unittest -q test_calc.py` to verify."
            ),
            make_ver(
                "calc",
                "test_calc.py",
                "import calc; assert calc.add(3, 4) == 7; assert calc.factorial(5) == 120",
                req_retry=True,
            ),
            False,
            {"GAP_NETWORK_RETRIES": "4"},
        ),
        (
            "http_502_503_outage_supervise",
            lambda n: (
                ("http_error", {"code": 503 if n % 2 == 0 else 502, "message": "Upstream gateway unavailable"})
                if n in (2, 3, 4, 5)
                else ("pass", {})
            ),
            (
                "Create textutil.py with slugify(s: str) -> str (lowercase, alphanumeric + single hyphens) "
                "and word_count(s: str) -> int, then create test_textutil.py and run `python3 -m unittest -q test_textutil.py`."
            ),
            make_ver(
                "textutil",
                "test_textutil.py",
                "import textutil; assert textutil.slugify('Hello, World! 2026') == 'hello-world-2026'; assert textutil.word_count('a b  c') == 3",
                req_retry=True,
                req_sup=True,
            ),
            True,
            {"GAP_NETWORK_RETRIES": "2"},
        ),
        (
            "mid_stream_sse_truncation",
            lambda n: (
                ("truncate_sse", {"after_events": 6})
                if n in (1, 3)
                else ("pass", {})
            ),
            (
                "Create ringbuf.py implementing RingBuffer(capacity) with push(item), pop(), and items() -> list, "
                "plus test_ringbuf.py with unittest cases, and run `python3 -m unittest -q test_ringbuf.py`."
            ),
            make_ver(
                "ringbuf",
                "test_ringbuf.py",
                "import ringbuf; rb = ringbuf.RingBuffer(2); rb.push(1); rb.push(2); rb.push(3); assert rb.items() == [2, 3]",
                req_retry=True,
            ),
            False,
            {"GAP_NETWORK_RETRIES": "4"},
        ),
        (
            "sse_stream_idle_hang",
            lambda n: (
                ("sse_idle_hang", {"secs": 25})
                if n == 1
                else ("pass", {})
            ),
            (
                "Create roman.py implementing to_roman(n: int) -> str for 1..3999, "
                "plus test_roman.py with unittest cases, and run `python3 -m unittest -q test_roman.py`."
            ),
            make_ver(
                "roman",
                "test_roman.py",
                "import roman; assert roman.to_roman(1994) == 'MCMXCIV'; assert roman.to_roman(42) == 'XLII'",
                req_retry=True,
            ),
            False,
            {"GAP_STREAM_IDLE_SECS": "12", "GAP_NETWORK_RETRIES": "3"},
        ),
        (
            "supervisor_stall_watchdog",
            lambda n: (
                ("silent_stall", {"secs": 45})
                if n == 2
                else ("pass", {})
            ),
            (
                "Create semver.py implementing parse_semver(s: str) -> tuple[int, int, int] and compare_semver(a, b) -> int (-1/0/1), "
                "plus test_semver.py with unittest cases, and run `python3 -m unittest -q test_semver.py`."
            ),
            make_ver(
                "semver",
                "test_semver.py",
                "import semver; assert semver.parse_semver('1.2.10') == (1, 2, 10); assert semver.compare_semver('1.2.9', '1.2.10') == -1",
                req_sup=True,
                req_stall=True,
            ),
            True,
            {"GAP_SUPERVISE_STALL_SECS": "14", "GAP_STREAM_IDLE_SECS": "60", "GAP_NETWORK_RETRIES": "2"},
        ),
    ]

    selected = {s.strip() for s in args.only.split(",") if s.strip()} if args.only else None
    results: list[NetworkScenarioResult] = []

    print(
        f"Running Protocol C (Network Chaos Fault Injection) via proxy -> {args.endpoint}/{args.model}",
        flush=True,
    )
    for sc_name, policy_fn, prompt, ver_fn, sup, env_map in scenarios:
        if selected and sc_name not in selected:
            continue
        print(f"\n=== Scenario: {sc_name} (supervise={sup}) ===", flush=True)
        res = run_network_scenario(
            name=sc_name,
            bin_path=args.bin,
            upstream_base_url=upstream_url,
            api_key=api_key,
            model_cfg=model_cfg,
            policy_fn=policy_fn,
            prompt=prompt,
            verify_fn=ver_fn,
            supervise=sup,
            extra_env=env_map,
        )
        results.append(res)
        status = "PASS" if res.passed else "FAIL"
        print(
            f"  => {status} | exit={res.exit_code} | {res.duration_sec}s | "
            f"reqs={res.total_requests} (faults={res.faults_injected}) | "
            f"retries={res.retry_events} | sup_restarts={res.supervisor_restarts} | "
            f"jsonl={res.jsonl_lines} (corrupt={res.jsonl_corrupt_lines})",
            flush=True,
        )
        print(f"     verifier: {res.verifier_detail}", flush=True)
        if res.error:
            print(f"     error: {res.error}", flush=True)

    out_dir = Path("evals/results")
    out_dir.mkdir(parents=True, exist_ok=True)
    ts = dt.datetime.now().strftime("%Y%m%d_%H%M%S")
    out_path = out_dir / f"soak_network_faults_{ts}.json"
    out_path.write_text(
        json.dumps([asdict(r) for r in results], indent=2, ensure_ascii=False),
        encoding="utf-8",
    )
    passed_cnt = sum(1 for r in results if r.passed)
    print(f"\nSummary: {passed_cnt}/{len(results)} passed. Report saved to {out_path}", flush=True)
    return 0 if passed_cnt == len(results) else 1


if __name__ == "__main__":
    raise SystemExit(main())
