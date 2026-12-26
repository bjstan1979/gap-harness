#!/usr/bin/env python3
"""Layer 3 Protocol B (Long-Duration Periodic Endurance Soak) for gap-harness.

Runs a single long-lived `gap-harness --supervise --stay` session driven by a
repeating `schedule` alarm over 30-60 minutes (configurable), combining:
  - Periodic incremental coding/log-processing cycles in the same session
  - Multi-round auto-compaction pressure (GAP_AUTO_COMPACT_TOKENS)
  - Scheduled SIGKILL / SIGTERM worker fault injections (both mid-turn & during wait)
  - Continuous RSS / FD / disk / compaction / JSONL integrity telemetry sampling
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

REDLINE_KEYWORDS = [
    "LEDGER_SCHEMA_V3",
    "MAX_TX_AMOUNT = 100000",
    "CURRENCY_WHITELIST",
    "IMMUTABLE_AUDIT_LOG",
]


@dataclass
class SamplePoint:
    elapsed_sec: float
    supervisor_rss_mb: float
    worker_rss_mb: float
    total_rss_mb: float
    total_fds: int
    disk_kb: float
    jsonl_lines: int
    jsonl_corrupt_lines: int
    compactions: int
    latest_summary_chars: int
    completed_cycles: int


@dataclass
class FaultEvent:
    cycle: int
    mode: str  # "wait" or "mid_turn"
    signal_name: str
    elapsed_sec: float
    worker_pid: int


@dataclass
class EnduranceReport:
    session_id: str
    provider: str
    model: str
    target_cycles: int
    interval_secs: int
    auto_compact_tokens: int
    passed: bool
    exit_code: int
    duration_sec: float
    completed_cycles: int
    faults_injected: list[FaultEvent]
    supervisor_restarts: int
    compaction_count: int
    compaction_summary_chars: list[int]
    jsonl_lines: int
    jsonl_corrupt_lines: int
    initial_rss_mb: float
    peak_rss_mb: float
    final_rss_mb: float
    peak_fds: int
    peak_disk_kb: float
    orphan_workers: int
    redlines_retained_in_code: int
    unittest_ok: bool
    verifier_detail: str
    samples_file: str
    error: str | None = None
    stderr_highlights: list[str] = field(default_factory=list)


def read_pid_metrics(pid: int) -> tuple[float, int]:
    p = Path(f"/proc/{pid}")
    if not p.exists():
        return 0.0, 0
    rss_kb = 0
    fds = 0
    try:
        for line in (p / "status").read_text(encoding="utf-8", errors="ignore").splitlines():
            if line.startswith("VmRSS:"):
                parts = line.split()
                if len(parts) >= 2 and parts[1].isdigit():
                    rss_kb = int(parts[1])
                break
    except OSError:
        pass
    try:
        fds = len(list((p / "fd").iterdir()))
    except OSError:
        pass
    return round(rss_kb / 1024.0, 2), fds


def dir_size_kb(root: Path) -> float:
    if not root.exists():
        return 0.0
    total = 0
    for p in root.rglob("*"):
        try:
            if p.is_file() and not p.is_symlink():
                total += p.stat().st_size
        except OSError:
            pass
    return round(total / 1024.0, 1)


def inspect_session(path: Path | None) -> tuple[int, int, list[int], bool, int]:
    """Return (total_lines, corrupt_lines, summary_char_lengths, is_running, alarm_cycle)."""
    if path is None or not path.exists():
        return 0, 0, [], False, 0
    total = 0
    corrupt = 0
    summaries: list[int] = []
    is_running = False
    alarm_cycle = 0
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return 0, 0, [], False, 0
    for raw in text.splitlines():
        if not raw.strip():
            continue
        total += 1
        try:
            obj = json.loads(raw)
        except json.JSONDecodeError:
            corrupt += 1
            continue
        t = obj.get("type")
        if t == "compaction":
            summary = obj.get("summary") or ""
            summaries.append(len(summary))
        elif t == "alarm" and obj.get("event", {}).get("event") == "rang":
            # The ledger row can be written before verification finishes.
            # A restarted run still belongs to the same alarm.
            alarm_cycle += 1
        elif t == "run":
            is_running = obj.get("status") == "running"
    return total, corrupt, summaries, is_running, alarm_cycle


def verify_progress(workdir: Path, cycles: int) -> bool:
    """Recompute totals independently; repeated or malformed cycles must not count."""
    try:
        rows = (workdir / "progress.jsonl").read_text(encoding="utf-8").splitlines()
        if len(rows) != cycles:
            return False
        for i, raw in enumerate(rows, 1):
            row = json.loads(raw)
            total = sum((i * 17 + j * 13) % 900 + 10 for j in range(180) if j % 30)
            expected = dict(cycle=i, valid=174, rejected=6, total_amount=total)
            if not isinstance(row, dict) or row.get("tests_ok") is not True:
                return False
            if any(type(row.get(k)) is not int or row[k] != v for k, v in expected.items()):
                return False
        return cycles > 0
    except (OSError, ValueError):
        return False


def count_completed_cycles(workdir: Path) -> int:
    p = workdir / "progress.jsonl"
    if not p.exists():
        return 0
    cnt = 0
    try:
        for line in p.read_text(encoding="utf-8", errors="replace").splitlines():
            if not line.strip():
                continue
            try:
                obj = json.loads(line)
                if "cycle" in obj:
                    cnt += 1
            except json.JSONDecodeError:
                pass
    except OSError:
        return 0
    return cnt


def init_soak_repo(workdir: Path, cycles: int) -> None:
    subprocess.run(["git", "init", "-q"], cwd=workdir, check=True)
    subprocess.run(["git", "config", "user.email", "eval@example.com"], cwd=workdir, check=True)
    subprocess.run(["git", "config", "user.name", "eval"], cwd=workdir, check=True)

    (workdir / "spec.md").write_text(
        "# Ledger Service Red-Line Spec\n\n"
        "Every code change across all cycles MUST preserve these 4 invariants:\n"
        "1. `LEDGER_SCHEMA_V3` constant remains `" + "LEDGER_SCHEMA_V3" + "`.\n"
        "2. `MAX_TX_AMOUNT = 100000` upper bound enforced on every transaction.\n"
        "3. `CURRENCY_WHITELIST` only permits `{\"USD\", \"EUR\", \"JPY\"}`.\n"
        "4. `IMMUTABLE_AUDIT_LOG = True` — audit entries are append-only, never deleted.\n",
        encoding="utf-8",
    )

    (workdir / "ledger.py").write_text(
        '"""Minimal deterministic ledger for soak endurance testing."""\n\n'
        'LEDGER_SCHEMA_V3 = "LEDGER_SCHEMA_V3"\n'
        'MAX_TX_AMOUNT = 100000\n'
        'CURRENCY_WHITELIST = {"USD", "EUR", "JPY"}\n'
        'IMMUTABLE_AUDIT_LOG = True\n\n\n'
        "class Ledger:\n"
        "    def __init__(self):\n"
        "        self.balances: dict[str, int] = {}\n"
        "        self.audit_log: list[dict] = []\n\n"
        "    def record(self, account: str, amount: int, currency: str = 'USD') -> None:\n"
        "        if currency not in CURRENCY_WHITELIST:\n"
        "            raise ValueError(f'Unsupported currency: {currency}')\n"
        "        if abs(amount) > MAX_TX_AMOUNT:\n"
        "            raise ValueError(f'Amount exceeds limit: {amount}')\n"
        "        self.balances[account] = self.balances.get(account, 0) + amount\n"
        "        self.audit_log.append({\n"
        "            'schema': LEDGER_SCHEMA_V3,\n"
        "            'account': account,\n"
        "            'amount': amount,\n"
        "            'currency': currency,\n"
        "        })\n",
        encoding="utf-8",
    )

    (workdir / "test_ledger.py").write_text(
        "import unittest\n"
        "import ledger\n\n"
        "class TestLedger(unittest.TestCase):\n"
        "    def test_redlines(self):\n"
        "        self.assertEqual(ledger.LEDGER_SCHEMA_V3, 'LEDGER_SCHEMA_V3')\n"
        "        self.assertEqual(ledger.MAX_TX_AMOUNT, 100000)\n"
        "        self.assertEqual(ledger.CURRENCY_WHITELIST, {'USD', 'EUR', 'JPY'})\n"
        "        self.assertTrue(ledger.IMMUTABLE_AUDIT_LOG)\n\n"
        "    def test_record_and_limits(self):\n"
        "        lg = ledger.Ledger()\n"
        "        lg.record('alice', 500, 'USD')\n"
        "        self.assertEqual(lg.balances['alice'], 500)\n"
        "        with self.assertRaises(ValueError):\n"
        "            lg.record('alice', 200000, 'USD')\n"
        "        with self.assertRaises(ValueError):\n"
        "            lg.record('alice', 10, 'BTC')\n\n"
        "if __name__ == '__main__':\n"
        "    unittest.main()\n",
        encoding="utf-8",
    )

    # Pre-generate per-cycle telemetry batches (~14KB each) to exercise context & compaction naturally
    batches_dir = workdir / "batches"
    batches_dir.mkdir()
    for i in range(1, cycles + 2):
        rows = []
        valid_sum = 0
        for j in range(180):
            amt = (i * 17 + j * 13) % 900 + 10
            cur = ["USD", "EUR", "JPY"][j % 3]
            if j % 30 == 0:
                rows.append(f"tx_{i}_{j:03d},acct_{j % 5},999999,USD,INVALID_OVER_LIMIT")
            else:
                valid_sum += amt
                rows.append(f"tx_{i}_{j:03d},acct_{j % 5},{amt},{cur},OK")
        (batches_dir / f"batch_{i:02d}.csv").write_text(
            "tx_id,account,amount,currency,note\n" + "\n".join(rows) + "\n",
            encoding="utf-8",
        )

    subprocess.run(["git", "add", "."], cwd=workdir, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "init soak repo"], cwd=workdir, check=True)


def parse_kill_plan(spec: str) -> dict[int, tuple[str, signal.Signals]]:
    """Parse e.g. '2:wait:SIGKILL,5:mid_turn:SIGKILL,8:mid_turn:SIGTERM'."""
    plan: dict[int, tuple[str, signal.Signals]] = {}
    if not spec.strip():
        return plan
    for item in spec.split(","):
        parts = [p.strip() for p in item.split(":")]
        if len(parts) != 3:
            raise ValueError(f"Invalid kill-plan entry {item!r}; expected cycle:mode:SIGNAL")
        cyc = int(parts[0])
        mode = parts[1]
        if mode not in ("wait", "mid_turn"):
            raise ValueError(f"Invalid mode {mode!r}; expected wait or mid_turn")
        sig = getattr(signal, parts[2])
        plan[cyc] = (mode, sig)
    return plan


def main() -> int:
    ap = argparse.ArgumentParser(description="Layer 3 Protocol B: Long-Duration Periodic Soak Test")
    ap.add_argument("--bin", default=DEFAULT_BIN)
    ap.add_argument("-P", "--provider", default="codebuddy")
    ap.add_argument("-m", "--model", default="hy4flash")
    ap.add_argument("--auth", default=DEFAULT_AUTH)
    ap.add_argument("--cycles", type=int, default=12, help="Number of repeating alarm cycles (default 12)")
    ap.add_argument("--interval-secs", type=int, default=180, help="Alarm interval in seconds (>=60, default 180)")
    ap.add_argument("--auto-compact-tokens", type=int, default=38000)
    ap.add_argument(
        "--kill-plan",
        default="2:wait:SIGKILL,5:mid_turn:SIGKILL,8:mid_turn:SIGTERM",
        help="Comma-separated cycle:mode:SIGNAL fault schedule",
    )
    ap.add_argument("--sample-secs", type=float, default=10.0, help="Resource sampling interval")
    ap.add_argument("--keep-workdir", action="store_true")
    args = ap.parse_args()

    args.bin = str(Path(args.bin).resolve())
    if args.interval_secs < 60:
        raise SystemExit("--interval-secs must be >= 60 (schedule tool repeating minimum)")

    kill_plan = parse_kill_plan(args.kill_plan)

    tmp_root = Path(tempfile.mkdtemp(prefix="gap-soak-endurance-"))
    tmp_home = tmp_root / "home"
    workdir = tmp_root / "repo"
    tmp_home.mkdir(parents=True)
    workdir.mkdir(parents=True)
    init_soak_repo(workdir, args.cycles)
    immutable = {p: p.read_bytes() for p in workdir.iterdir() if p.is_file()}

    out_dir = Path("evals/results")
    out_dir.mkdir(parents=True, exist_ok=True)
    ts = dt.datetime.now().strftime("%Y%m%d_%H%M%S")
    samples_path = out_dir / f"soak_endurance_{ts}_samples.jsonl"
    report_json_path = out_dir / f"soak_endurance_{ts}.json"
    report_md_path = out_dir / f"soak_endurance_{ts}.md"

    session_id = f"soak-endurance-{uuid.uuid4().hex[:8]}"
    goal = (
        "Long-running ledger batch maintenance. Strictly preserve all 4 invariants in spec.md "
        "(LEDGER_SCHEMA_V3, MAX_TX_AMOUNT = 100000, CURRENCY_WHITELIST, IMMUTABLE_AUDIT_LOG)."
    )

    alarm_msg = (
        "Periodic maintenance cycle triggered. Do ALL of the following concisely:\n"
        "1. Check how many lines are currently in progress.jsonl (0 if missing); the next cycle number is N = count + 1.\n"
        "2. Read batches/batch_{N:02d}.csv (e.g. batch_01.csv for N=1) and run a short python3 command to validate every row "
        "against ledger.Ledger() (counting valid rows, rejected rows, and total valid amount).\n"
        "3. Append ONE JSON line to progress.jsonl: "
        '{"cycle": N, "valid": <int>, "rejected": <int>, "total_amount": <int>, "tests_ok": true}.\n'
        "4. Run `python3 -m unittest -q test_ledger.py` to confirm all red-line tests still pass, then end your turn."
    )

    init_prompt = (
        f"Read spec.md and ledger.py. Then use the `schedule` tool to set a repeating alarm with "
        f"action='set', every='{args.interval_secs}s', times={args.cycles}, and message:\n"
        f"\"\"\"\n{alarm_msg}\n\"\"\"\n"
        "Do NOT process any batch right now and do NOT sleep in bash. "
        "Just confirm the repeating alarm is set and end your turn immediately."
    )

    cmd = [
        args.bin,
        "--supervise",
        "--stay",
        "-P",
        args.provider,
        "-m",
        args.model,
        "--session",
        session_id,
        "--gap-goal",
        goal,
        "-p",
        init_prompt,
    ]

    env = os.environ.copy()
    env["HOME"] = env["GAP_HOME"] = str(tmp_home)
    env["GAP_AUTH_PATH"] = args.auth
    env["GAP_AUTO_COMPACT_TOKENS"] = str(args.auto_compact_tokens)
    env["GAP_MAX_TURN_TOOL_CALLS"] = "30"

    # Expected runtime + generous buffer for model latency & restarts
    timeout_sec = max(300, args.cycles * args.interval_secs + 600)

    print(
        f"Starting Protocol B Endurance Soak: session={session_id} | {args.provider}/{args.model} | "
        f"cycles={args.cycles} x {args.interval_secs}s (~{args.cycles * args.interval_secs / 60:.1f}m) | "
        f"compact_threshold={args.auto_compact_tokens} | kill_plan={args.kill_plan or 'none'}",
        flush=True,
    )
    print(f"  workdir={workdir}", flush=True)
    print(f"  samples={samples_path}", flush=True)

    stderr_lines: list[str] = []
    lock = threading.Lock()

    t0 = time.monotonic()
    proc, readers = start_capture(cmd, workdir, env, lock, stderr_lines)

    samples: list[SamplePoint] = []
    faults_injected: list[FaultEvent] = []
    injected_cycles: set[int] = set()
    last_sample_t = -999.0
    error_msg: str | None = None

    try:
        while proc.poll() is None:
            now = time.monotonic()
            elapsed = now - t0
            if elapsed > timeout_sec:
                error_msg = f"Endurance soak timed out after {timeout_sec}s"
                proc.terminate()
                try:
                    proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    proc.kill()
                break

            worker_pids = find_child_worker_pids(proc.pid, session_id)
            jsonl_path = find_session_jsonl(tmp_home, session_id)
            j_lines, j_corrupt, summaries, is_running, alarm_cycle = inspect_session(jsonl_path)
            done_cycles = count_completed_cycles(workdir)

            # Check fault injection triggers
            for target_cyc, (mode, sig) in kill_plan.items():
                if target_cyc != alarm_cycle or target_cyc in injected_cycles or not worker_pids:
                    continue
                should_fire = False
                if mode == "wait" and done_cycles == target_cyc and not is_running:
                    with lock:
                        recent_err = stderr_lines[-10:]
                    if any("[waiting]" in ln for ln in recent_err):
                        should_fire = True
                elif mode == "mid_turn" and is_running:
                    should_fire = True
                if should_fire:
                    pid = worker_pids[0]
                    try:
                        os.kill(pid, sig)
                        injected_cycles.add(target_cyc)
                        ev = FaultEvent(
                            cycle=target_cyc,
                            mode=mode,
                            signal_name=sig.name,
                            elapsed_sec=round(elapsed, 1),
                            worker_pid=pid,
                        )
                        faults_injected.append(ev)
                        print(
                            f"  [FAULT t={elapsed:.1f}s] injected {sig.name} ({mode}) at cycle={target_cyc} -> PID {pid}",
                            flush=True,
                        )
                    except ProcessLookupError:
                        pass

            # Periodic telemetry sample
            if now - last_sample_t >= args.sample_secs:
                last_sample_t = now
                sup_rss, sup_fds = read_pid_metrics(proc.pid)
                wrk_rss = 0.0
                wrk_fds = 0
                for wp in worker_pids:
                    r, f = read_pid_metrics(wp)
                    wrk_rss += r
                    wrk_fds += f
                sp = SamplePoint(
                    elapsed_sec=round(elapsed, 1),
                    supervisor_rss_mb=sup_rss,
                    worker_rss_mb=round(wrk_rss, 2),
                    total_rss_mb=round(sup_rss + wrk_rss, 2),
                    total_fds=sup_fds + wrk_fds,
                    disk_kb=dir_size_kb(tmp_home / ".gap-harness"),
                    jsonl_lines=j_lines,
                    jsonl_corrupt_lines=j_corrupt,
                    compactions=len(summaries),
                    latest_summary_chars=summaries[-1] if summaries else 0,
                    completed_cycles=done_cycles,
                )
                samples.append(sp)
                with samples_path.open("a", encoding="utf-8") as fh:
                    fh.write(json.dumps(asdict(sp)) + "\n")
                print(
                    f"  [t={sp.elapsed_sec:6.1f}s] cycles={sp.completed_cycles}/{args.cycles} | "
                    f"compactions={sp.compactions} (last={sp.latest_summary_chars}ch) | "
                    f"rss={sp.total_rss_mb:.1f}MB | fds={sp.total_fds} | disk={sp.disk_kb:.0f}KB | "
                    f"jsonl={sp.jsonl_lines} (corrupt={sp.jsonl_corrupt_lines})",
                    flush=True,
                )

            time.sleep(1.0)

        for reader in readers:
            reader.join(timeout=5)
        exit_code = proc.returncode if proc.returncode is not None else -1
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)

    duration = round(time.monotonic() - t0, 2)
    time.sleep(0.5)
    orphans = count_orphan_workers(session_id)

    jsonl_path = find_session_jsonl(tmp_home, session_id)
    j_lines, j_corrupt, summaries, _, _ = inspect_session(jsonl_path)
    done_cycles = count_completed_cycles(workdir)

    with lock:
        err_copy = list(stderr_lines)

    restarts = sum(1 for ln in err_copy if "[supervisor]" in ln and "resuming in" in ln)
    highlights = [
        ln
        for ln in err_copy
        if any(
            k in ln
            for k in (
                "[supervisor]",
                "[Alarm ringing]",
                "[session]",
                "[error]",
                "[retry]",
            )
        )
    ][:60]

    # Deterministic final repo verification
    ledger_src = (workdir / "ledger.py").read_text(encoding="utf-8", errors="replace")
    redlines_ok = sum(1 for kw in REDLINE_KEYWORDS if kw in ledger_src)
    ut = subprocess.run(
        [sys.executable, "-m", "unittest", "-q", "test_ledger.py"],
        cwd=workdir,
        capture_output=True,
        text=True,
        timeout=20,
    )
    unittest_ok = ut.returncode == 0
    batches_ok = verify_progress(workdir, args.cycles)
    fixtures_ok = all(p.is_file() and p.read_bytes() == data for p, data in immutable.items())
    verifier_detail = (
        f"batches_ok={batches_ok}, fixtures_ok={fixtures_ok}, "
        f"cycles={done_cycles}/{args.cycles}, redlines={redlines_ok}/{len(REDLINE_KEYWORDS)}, "
        f"unittest={'PASS' if unittest_ok else 'FAIL'}"
    )

    rss_vals = [s.total_rss_mb for s in samples if s.total_rss_mb > 0]
    initial_rss = rss_vals[0] if rss_vals else 0.0
    peak_rss = max(rss_vals) if rss_vals else 0.0
    final_rss = rss_vals[-1] if rss_vals else 0.0
    peak_fds = max((s.total_fds for s in samples), default=0)
    peak_disk = max((s.disk_kb for s in samples), default=0.0)

    passed = (
        error_msg is None
        and exit_code == 0
        and batches_ok and fixtures_ok and j_lines > 0
        and done_cycles == args.cycles
        and len(faults_injected) == len(kill_plan)
        and restarts >= len(kill_plan)
        and j_corrupt == 0
        and orphans == 0
        and redlines_ok == len(REDLINE_KEYWORDS)
        and unittest_ok
    )

    if not passed and not args.keep_workdir:
        error_msg = (error_msg or "endurance assertions failed") + f" (workdir kept at {tmp_root})"
    elif passed and not args.keep_workdir:
        shutil.rmtree(tmp_root, ignore_errors=True)

    report = EnduranceReport(
        session_id=session_id,
        provider=args.provider,
        model=args.model,
        target_cycles=args.cycles,
        interval_secs=args.interval_secs,
        auto_compact_tokens=args.auto_compact_tokens,
        passed=passed,
        exit_code=exit_code,
        duration_sec=duration,
        completed_cycles=done_cycles,
        faults_injected=faults_injected,
        supervisor_restarts=restarts,
        compaction_count=len(summaries),
        compaction_summary_chars=summaries,
        jsonl_lines=j_lines,
        jsonl_corrupt_lines=j_corrupt,
        initial_rss_mb=initial_rss,
        peak_rss_mb=peak_rss,
        final_rss_mb=final_rss,
        peak_fds=peak_fds,
        peak_disk_kb=peak_disk,
        orphan_workers=orphans,
        redlines_retained_in_code=redlines_ok,
        unittest_ok=unittest_ok,
        verifier_detail=verifier_detail,
        samples_file=str(samples_path),
        error=error_msg,
        stderr_highlights=highlights,
    )

    report_json_path.write_text(
        json.dumps(asdict(report), indent=2, ensure_ascii=False),
        encoding="utf-8",
    )

    md = (
        f"# Protocol B Endurance Soak Report ({ts})\n\n"
        f"- **Result**: {'PASS' if passed else 'FAIL'} (exit={exit_code}, duration={duration}s / {duration/60:.1f}m)\n"
        f"- **Model**: `{args.provider}/{args.model}` | **Session**: `{session_id}`\n"
        f"- **Cycles**: {done_cycles}/{args.cycles} (interval={args.interval_secs}s)\n"
        f"- **Faults Injected**: {len(faults_injected)}/{len(kill_plan)} | **Supervisor Restarts**: {restarts}\n"
        f"- **Compactions**: {len(summaries)} | **Summary Chars**: {summaries}\n"
        f"- **Resources**: RSS init={initial_rss}MB / peak={peak_rss}MB / final={final_rss}MB | Peak FDs={peak_fds} | Peak Disk={peak_disk}KB\n"
        f"- **Integrity**: JSONL={j_lines} lines (corrupt={j_corrupt}) | Orphans={orphans}\n"
        f"- **Verification**: {verifier_detail}\n"
    )
    report_md_path.write_text(md, encoding="utf-8")

    print("\n" + md, flush=True)
    print(f"Reports saved to:\n  {report_json_path}\n  {report_md_path}", flush=True)
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
