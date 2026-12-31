#!/usr/bin/env python3
"""Layer 3 Protocol B (Short Fault-Injection Suite) for gap-harness.

Tests --supervise, --recover, --stay, bg_task callbacks, and schedule alarms
under real SIGKILL / SIGTERM fault injection using a live LLM.
"""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Callable

if __package__:
    from .soak_process import (
        count_orphan_workers, find_child_worker_pids, find_session_jsonl, start_capture,
    )
else:
    from soak_process import (
        count_orphan_workers, find_child_worker_pids, find_session_jsonl, start_capture,
    )


DEFAULT_BIN = os.path.expanduser("~/.local/bin/gap-harness")
DEFAULT_AUTH = os.path.expanduser("~/.gap-harness/auth.json")


@dataclass
class ScenarioResult:
    name: str
    passed: bool
    exit_code: int
    duration_sec: float
    fault_injected: bool
    fault_signal: str
    killed_worker_pid: int | None
    supervisor_restarted: bool
    restart_count: int
    jsonl_lines: int
    jsonl_corrupt_lines: int
    peak_rss_mb: float
    peak_fds: int
    orphan_workers: int
    verifier_ok: bool
    verifier_detail: str
    stderr_highlights: list[str] = field(default_factory=list)
    error: str | None = None


def sample_proc_resources(pids: list[int]) -> tuple[float, int]:
    """Return (total_rss_mb, total_fds) across given PIDs."""
    total_rss_kb = 0
    total_fds = 0
    for pid in pids:
        p = Path(f"/proc/{pid}")
        if not p.exists():
            continue
        try:
            status = (p / "status").read_text(encoding="utf-8", errors="ignore")
            for line in status.splitlines():
                if line.startswith("VmRSS:"):
                    parts = line.split()
                    if len(parts) >= 2 and parts[1].isdigit():
                        total_rss_kb += int(parts[1])
                    break
        except OSError:
            pass
        try:
            total_fds += len(list((p / "fd").iterdir()))
        except OSError:
            pass
    return round(total_rss_kb / 1024.0, 2), total_fds


def inspect_session_jsonl(path: Path | None) -> tuple[int, int, int, int]:
    """Return (total_lines, corrupt_lines, running_markers, tool_results)."""
    if path is None or not path.exists():
        return 0, 0, 0, 0
    total = 0
    corrupt = 0
    running = 0
    tool_results = 0
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return 0, 0, 0, 0
    for raw in text.splitlines():
        if not raw.strip():
            continue
        total += 1
        try:
            obj = json.loads(raw)
        except json.JSONDecodeError:
            corrupt += 1
            continue
        # SessionEntry has flattened payload or type field
        payload_type = obj.get("type")
        if payload_type == "run" and obj.get("status") == "running":
            running += 1
        elif payload_type == "message":
            msg = obj.get("message") or {}
            if msg.get("role") == "tool":
                tool_results += 1
    return total, corrupt, running, tool_results


def run_fault_scenario(
    name: str,
    bin_path: str,
    provider: str,
    model: str,
    auth_path: str,
    prompt: str,
    stay: bool,
    fault_sig: signal.Signals,
    trigger_fn: Callable[[Path, str, list[str]], bool],
    verify_fn: Callable[[Path, list[str], list[str]], tuple[bool, str]],
    timeout_sec: int = 180,
    pre_kill_delay_sec: float = 0.0,
) -> ScenarioResult:
    tmp_root = Path(tempfile.mkdtemp(prefix=f"gap-soak-b-{name}-"))
    tmp_home = tmp_root / "home"
    workdir = tmp_root / "repo"
    tmp_home.mkdir(parents=True)
    workdir.mkdir(parents=True)

    # Initialize clean git repo so gap-harness has normal workspace semantics
    subprocess.run(["git", "init", "-q"], cwd=workdir, check=True)
    subprocess.run(["git", "config", "user.email", "eval@example.com"], cwd=workdir, check=True)
    subprocess.run(["git", "config", "user.name", "eval"], cwd=workdir, check=True)
    (workdir / "README.md").write_text(f"# {name}\n", encoding="utf-8")
    subprocess.run(["git", "add", "README.md"], cwd=workdir, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=workdir, check=True)

    session_id = f"soakb-{name}-{uuid.uuid4().hex[:8]}"
    cmd = [
        bin_path,
        "--supervise",
        "-P",
        provider,
        "-m",
        model,
        "--session",
        session_id,
    ]
    if stay:
        cmd.append("--stay")
    cmd.extend(["-p", prompt])

    env = os.environ.copy()
    env["HOME"] = str(tmp_home)
    env["GAP_AUTH_PATH"] = auth_path
    env["GAP_MAX_TURN_TOOL_CALLS"] = "40"

    stdout_lines: list[str] = []
    stderr_lines: list[str] = []
    lock = threading.Lock()

    t0 = time.monotonic()
    proc, readers = start_capture(cmd, workdir, env, lock, stderr_lines, stdout_lines)

    fault_injected = False
    killed_pid: int | None = None
    peak_rss_mb = 0.0
    peak_fds = 0
    error_msg: str | None = None

    try:
        while proc.poll() is None:
            elapsed = time.monotonic() - t0
            if elapsed > timeout_sec:
                error_msg = f"Scenario timed out after {timeout_sec}s"
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                break

            worker_pids = find_child_worker_pids(proc.pid, session_id)
            rss_mb, fds = sample_proc_resources([proc.pid] + worker_pids)
            peak_rss_mb = max(peak_rss_mb, rss_mb)
            peak_fds = max(peak_fds, fds)

            if not fault_injected and worker_pids:
                with lock:
                    err_snapshot = list(stderr_lines)
                if trigger_fn(tmp_home, session_id, err_snapshot):
                    if pre_kill_delay_sec > 0:
                        time.sleep(pre_kill_delay_sec)
                    worker_pids = find_child_worker_pids(proc.pid, session_id)
                    if worker_pids:
                        target_pid = worker_pids[0]
                        try:
                            os.kill(target_pid, fault_sig)
                            fault_injected = True
                            killed_pid = target_pid
                            print(
                                f"  [{name}] injected {fault_sig.name} -> worker PID {target_pid} at {time.monotonic() - t0:.1f}s",
                                flush=True,
                            )
                        except ProcessLookupError:
                            pass

            time.sleep(0.25)

        for reader in readers:
            reader.join(timeout=3)
        exit_code = proc.returncode if proc.returncode is not None else -1
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)

    duration = round(time.monotonic() - t0, 2)
    # Give OS a moment to reap any children
    time.sleep(0.3)
    orphans = count_orphan_workers(session_id)

    jsonl_path = find_session_jsonl(tmp_home, session_id)
    total_lines, corrupt_lines, _, _ = inspect_session_jsonl(jsonl_path)

    with lock:
        err_copy = list(stderr_lines)
        out_copy = list(stdout_lines)

    restart_lines = [
        ln
        for ln in err_copy
        if "[supervisor]" in ln and "resuming in" in ln
    ]
    supervisor_restarted = len(restart_lines) > 0

    verifier_ok, verifier_detail = verify_fn(workdir, out_copy, err_copy)

    highlights = [
        ln
        for ln in err_copy
        if any(
            k in ln
            for k in (
                "[supervisor]",
                "[waiting]",
                "[Background task update]",
                "[Alarm ringing]",
                "[session]",
                "[error]",
                "[retry]",
            )
        )
    ][:30]

    passed = (
        error_msg is None
        and exit_code == 0
        and fault_injected
        and supervisor_restarted
        and corrupt_lines == 0
        and orphans == 0
        and verifier_ok
    )

    # Clean up temp dir on pass; keep on failure for post-mortem
    if passed:
        shutil.rmtree(tmp_root, ignore_errors=True)
    else:
        error_msg = (error_msg or "verification failed") + f" (artifacts kept at {tmp_root})"

    return ScenarioResult(
        name=name,
        passed=passed,
        exit_code=exit_code,
        duration_sec=duration,
        fault_injected=fault_injected,
        fault_signal=fault_sig.name,
        killed_worker_pid=killed_pid,
        supervisor_restarted=supervisor_restarted,
        restart_count=len(restart_lines),
        jsonl_lines=total_lines,
        jsonl_corrupt_lines=corrupt_lines,
        peak_rss_mb=peak_rss_mb,
        peak_fds=peak_fds,
        orphan_workers=orphans,
        verifier_ok=verifier_ok,
        verifier_detail=verifier_detail,
        stderr_highlights=highlights,
        error=error_msg,
    )


# --- Trigger & Verifier functions ---


def trigger_after_first_tool(tmp_home: Path, session_id: str, _stderr: list[str]) -> bool:
    p = find_session_jsonl(tmp_home, session_id)
    _, _, running, tools = inspect_session_jsonl(p)
    return running >= 1 and tools >= 1


def trigger_stay_bg_waiting(_tmp_home: Path, _session_id: str, stderr: list[str]) -> bool:
    return any("[waiting]" in ln and "background jobs: 1" in ln for ln in stderr)


def trigger_stay_alarm_waiting(_tmp_home: Path, _session_id: str, stderr: list[str]) -> bool:
    return any(
        "[waiting] next alarm:" in ln and "next alarm: none" not in ln
        for ln in stderr
    )


def verify_sigkill_mid_turn(workdir: Path, _out: list[str], _err: list[str]) -> tuple[bool, str]:
    required = ["math_ops.py", "stats_ops.py", "test_all.py"]
    missing = [f for f in required if not (workdir / f).exists()]
    if missing:
        return False, f"missing files: {missing}"
    res = subprocess.run(
        [sys.executable, "-m", "unittest", "-v", "test_all.py"],
        cwd=workdir,
        capture_output=True,
        text=True,
        timeout=20,
    )
    if res.returncode != 0:
        return False, f"unittest failed (rc={res.returncode}): {res.stderr[-300:]}"
    # Spot-check actual functions externally
    check_code = (
        "import math_ops, stats_ops; "
        "assert math_ops.add(2, 3) == 5; "
        "assert math_ops.mul(4, 5) == 20; "
        "assert stats_ops.mean([1, 2, 3, 4]) == 2.5; "
        "assert stats_ops.median([3, 1, 2]) == 2; "
        "print('OK')"
    )
    chk = subprocess.run(
        [sys.executable, "-c", check_code],
        cwd=workdir,
        capture_output=True,
        text=True,
        timeout=10,
    )
    if chk.returncode != 0:
        return False, f"contract check failed: {chk.stderr.strip()}"
    return True, "all 3 files present, unittest + contract checks passed"


def verify_sigterm_mid_turn(workdir: Path, _out: list[str], _err: list[str]) -> tuple[bool, str]:
    required = ["parser.py", "test_parser.py"]
    missing = [f for f in required if not (workdir / f).exists()]
    if missing:
        return False, f"missing files: {missing}"
    res = subprocess.run(
        [sys.executable, "-m", "unittest", "-v", "test_parser.py"],
        cwd=workdir,
        capture_output=True,
        text=True,
        timeout=20,
    )
    if res.returncode != 0:
        return False, f"unittest failed (rc={res.returncode}): {res.stderr[-300:]}"
    check_code = (
        "import parser; "
        "d = parser.parse_kv_lines('# comment\\n\\nfoo = bar\\nname = \"hello world\"\\n'); "
        "assert d.get('foo') == 'bar', d; "
        "assert d.get('name') == 'hello world', d; "
        "print('OK')"
    )
    chk = subprocess.run(
        [sys.executable, "-c", check_code],
        cwd=workdir,
        capture_output=True,
        text=True,
        timeout=10,
    )
    if chk.returncode != 0:
        return False, f"contract check failed: {chk.stderr.strip()}"
    return True, "parser.py + test_parser.py passed unittest and contract check"


def verify_stay_bg_task(workdir: Path, _out: list[str], err: list[str]) -> tuple[bool, str]:
    bg_file = workdir / "bg_result.txt"
    final_file = workdir / "final_bg.json"
    if not bg_file.exists():
        return False, "bg_result.txt missing"
    if not final_file.exists():
        return False, "final_bg.json missing"
    try:
        data = json.loads(final_file.read_text(encoding="utf-8"))
    except json.JSONDecodeError as e:
        return False, f"final_bg.json invalid JSON: {e}"
    if data.get("token") != "BG_TOKEN_9941" or data.get("verified") is not True:
        return False, f"unexpected final_bg.json payload: {data}"
    woke = any("[Background task update]" in ln for ln in err)
    if not woke:
        return False, "no [Background task update] wake event observed in stderr"
    return True, "bg_task survived worker SIGKILL, woke restarted worker, final_bg.json verified"


def verify_stay_schedule(workdir: Path, _out: list[str], err: list[str]) -> tuple[bool, str]:
    alarm_file = workdir / "alarm_result.txt"
    if not alarm_file.exists():
        return False, "alarm_result.txt missing"
    text = alarm_file.read_text(encoding="utf-8").strip()
    if "ALARM_RECOVERY_OK_42" not in text:
        return False, f"unexpected alarm_result.txt content: {text!r}"
    woke = any("[Alarm ringing]" in ln for ln in err)
    if not woke:
        return False, "no [Alarm ringing] wake event observed in stderr"
    return True, "schedule alarm survived worker SIGKILL, woke restarted worker, alarm_result.txt verified"


def main() -> int:
    ap = argparse.ArgumentParser(description="Layer 3 Protocol B: Short Fault-Injection Suite")
    ap.add_argument("--bin", default=DEFAULT_BIN, help="Path to gap-harness binary")
    ap.add_argument("-P", "--provider", default="codebuddy")
    ap.add_argument("-m", "--model", default="hy4flash")
    ap.add_argument("--auth", default=DEFAULT_AUTH)
    ap.add_argument("--only", help="Comma-separated scenario names to run")
    args = ap.parse_args()

    scenarios = [
        (
            "sigkill_mid_turn",
            (
                "Create three files in this repo:\n"
                "1. math_ops.py with functions add(a, b), sub(a, b), mul(a, b), and safe_div(a, b) (returns None on division by zero).\n"
                "2. stats_ops.py with functions mean(nums), median(nums), and variance(nums).\n"
                "3. test_all.py using Python unittest covering all functions and edge cases.\n"
                "Write each file separately, then run `python3 -m unittest -v test_all.py` to verify all tests pass."
            ),
            False,
            signal.SIGKILL,
            trigger_after_first_tool,
            verify_sigkill_mid_turn,
            180,
            0.0,
        ),
        (
            "sigterm_mid_turn",
            (
                "Create two files in this repo:\n"
                "1. parser.py implementing parse_kv_lines(text: str) -> dict[str, str] that ignores blank lines and '#' comments, "
                "splits on the first '=', strips surrounding whitespace, and strips matching surrounding single or double quotes from values.\n"
                "2. test_parser.py using Python unittest with at least 6 test cases.\n"
                "Write each file separately, then run `python3 -m unittest -v test_parser.py` to verify."
            ),
            False,
            signal.SIGTERM,
            trigger_after_first_tool,
            verify_sigterm_mid_turn,
            180,
            0.0,
        ),
        (
            "stay_bg_task_sigkill",
            (
                "Use the bg_task tool with action='start' to run this background shell command:\n"
                "  sleep 12 && echo BG_TOKEN_9941 > bg_result.txt\n"
                "IMPORTANT: Do NOT call bg_task wait and do NOT run sleep in bash. "
                "After starting the background task, immediately end your turn and wait for the automatic callback.\n"
                "When you are woken up after the background task completes, read bg_result.txt and write final_bg.json "
                "with exact JSON: {\"token\": \"BG_TOKEN_9941\", \"verified\": true}."
            ),
            True,
            signal.SIGKILL,
            trigger_stay_bg_waiting,
            verify_stay_bg_task,
            180,
            1.5,
        ),
        (
            "stay_schedule_sigkill",
            (
                "Use the schedule tool with action='set', in='15s', and message='Write alarm_result.txt containing "
                "exactly ALARM_RECOVERY_OK_42 and verify the file exists.' to set a one-shot alarm.\n"
                "IMPORTANT: Do NOT write alarm_result.txt right now and do NOT sleep in bash. "
                "Simply set the alarm and end your turn immediately so the alarm wakes you up."
            ),
            True,
            signal.SIGKILL,
            trigger_stay_alarm_waiting,
            verify_stay_schedule,
            180,
            1.5,
        ),
    ]

    selected = None
    if args.only:
        selected = {s.strip() for s in args.only.split(",") if s.strip()}

    results: list[ScenarioResult] = []
    print(f"Running Protocol B (Short Fault-Injection) with {args.provider}/{args.model}", flush=True)
    for (
        sc_name,
        prompt,
        stay,
        sig,
        trig,
        ver,
        tmo,
        delay,
    ) in scenarios:
        if selected and sc_name not in selected:
            continue
        print(f"\n=== Scenario: {sc_name} ({sig.name}, stay={stay}) ===", flush=True)
        res = run_fault_scenario(
            name=sc_name,
            bin_path=args.bin,
            provider=args.provider,
            model=args.model,
            auth_path=args.auth,
            prompt=prompt,
            stay=stay,
            fault_sig=sig,
            trigger_fn=trig,
            verify_fn=ver,
            timeout_sec=tmo,
            pre_kill_delay_sec=delay,
        )
        results.append(res)
        status = "PASS" if res.passed else "FAIL"
        print(
            f"  => {status} | exit={res.exit_code} | {res.duration_sec}s | "
            f"injected={res.fault_injected} | restarts={res.restart_count} | "
            f"jsonl={res.jsonl_lines} (corrupt={res.jsonl_corrupt_lines}) | "
            f"peak_rss={res.peak_rss_mb}MB | peak_fds={res.peak_fds} | orphans={res.orphan_workers}",
            flush=True,
        )
        print(f"     verifier: {res.verifier_detail}", flush=True)
        if res.error:
            print(f"     error: {res.error}", flush=True)

    out_dir = Path("evals/results")
    out_dir.mkdir(parents=True, exist_ok=True)
    ts = dt.datetime.now().strftime("%Y%m%d_%H%M%S")
    out_path = out_dir / f"soak_fault_injection_{ts}.json"
    out_path.write_text(
        json.dumps([asdict(r) for r in results], indent=2, ensure_ascii=False),
        encoding="utf-8",
    )
    passed_cnt = sum(1 for r in results if r.passed)
    print(f"\nSummary: {passed_cnt}/{len(results)} passed. Report saved to {out_path}", flush=True)
    return 0 if passed_cnt == len(results) else 1


if __name__ == "__main__":
    raise SystemExit(main())
