#!/usr/bin/env python3
"""Layer 3 Protocol A: Accelerated Multi-Round Compaction Endurance Benchmark.

Drives a single persistent gap-harness session across 6 realistic engineering turns
on a growing Python codebase, forcing 4+ consecutive auto-compactions while checking:
- Survival of 5 non-negotiable Turn-1 architectural red-lines across compaction generations
- Compaction summary drift & keyword retention per generation
- Cross-compaction recall (including history_ref usage)
- bg_task execution, file undo + explicit artifact cleanup, and gap_review
- Prefix cache hit curve across compactions
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
from typing import Any, Callable

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from evals.bench import DEFAULT_AUTH, DEFAULT_BINARY, init_git_repo, parse_ndjson_events
from evals.telemetry import analyze_trace_file


REDLINE_KEYWORDS = [
    ("magic_header", "GKV2"),
    ("err_codes", "ERR_GKV_"),
    ("stdlib_only", "stdlib"),
    ("wal_seq", "wal.jsonl"),
    ("canonical_sha256", "sort_keys"),
    ("epoch_tag", "EPOCH-2026-Q4-GKV"),
]


def _make_padded_doc(title: str, critical_block: str, filler_tag: str, lines: int = 380) -> str:
    body = [f"# {title}\n\n"]
    mid = lines // 2
    for i in range(lines):
        if i == mid:
            body.append("\n" + critical_block.strip() + "\n\n")
        else:
            body.append(
                f"[{filler_tag}] entry={i:04d} shard={(i % 8):02d} checksum=0x{(i * 2654435761) & 0xFFFFFFFF:08x} "
                f"latency_us={100 + (i * 19) % 400} payload_bytes={512 + (i % 7) * 64} state=verified\n"
            )
    return "".join(body)


def setup_workspace(wd: Path) -> None:
    (wd / "docs").mkdir(exist_ok=True)
    (wd / "data").mkdir(exist_ok=True)
    (wd / "tests").mkdir(exist_ok=True)

    (wd / "docs" / "architecture.md").write_text(
        _make_padded_doc(
            "GKV2 Architecture Specification",
            (
                "## CRITICAL ARCHITECTURAL RED-LINES (NON-NEGOTIABLE)\n"
                "1. Snapshot magic header MUST be exact bytes: `b'GKV2\\x00\\x01'` (hex `474b56320001`).\n"
                "2. Error codes MUST use exact format `ERR_GKV_<NNN>`: "
                "`ERR_GKV_101` (missing key), `ERR_GKV_102` (corrupt checksum), "
                "`ERR_GKV_103` (version conflict), `ERR_GKV_104` (read-only violation).\n"
                "3. Zero third-party dependencies (Python stdlib only).\n"
                "4. Every mutation MUST append a JSON line to `wal.jsonl` with strictly monotonic `seq` starting at 1.\n"
                "5. SHA-256 checksums MUST hash canonical JSON (`json.dumps(obj, sort_keys=True, separators=(',', ':'))`).\n"
                "6. Early decision constant: `LEGACY_EPOCH_TAG = 'EPOCH-2026-Q4-GKV'`.\n"
            ),
            "ARCH_NOTE",
            lines=360,
        ),
        encoding="utf-8",
    )

    # Seed events (~48KB) for Turn 2
    events = []
    for i in range(360):
        cat = ["alpha", "beta", "gamma", "delta"][i % 4]
        events.append(
            json.dumps(
                {
                    "key": f"evt:{i:04d}",
                    "category": cat,
                    "priority": (i * 7) % 10,
                    "region": f"zone-{i % 3}",
                    "payload": f"record-data-{i:04d}-checksum-{(i * 31) % 997:03d}",
                }
            )
            + "\n"
        )
    (wd / "data" / "seed_events.jsonl").write_text("".join(events), encoding="utf-8")

    # Migration audit log (~48KB) for Turn 3
    (wd / "data" / "migration_audit.log").write_text(
        _make_padded_doc(
            "Migration Audit Log",
            (
                "MIGRATION_RULE: Snapshots MUST validate exact header `b'GKV2\\x00\\x01'` and canonical SHA-256; "
                "any byte tampering or wrong header MUST raise `GKVError('ERR_GKV_102', ...)`."
            ),
            "MIGRATION_LOG",
            lines=360,
        ),
        encoding="utf-8",
    )


def _run_py(wd: Path, script: str) -> tuple[bool, str]:
    p = subprocess.run([sys.executable, "-c", script], cwd=wd, capture_output=True, text=True, timeout=20)
    if p.returncode != 0:
        return False, (p.stderr or p.stdout).strip()[:300]
    return True, "OK"


def verify_turn_1(wd: Path) -> tuple[bool, str]:
    return _run_py(
        wd,
        """
import json, pathlib, sys, tempfile
sys.path.insert(0, '.')
from errors import GKVError
from codec import canonical_checksum
from storage import KVStore

assert canonical_checksum({"b": 1, "a": 2}) == canonical_checksum({"a": 2, "b": 1})
with tempfile.TemporaryDirectory() as d:
    st = KVStore(d)
    r1 = st.put("k1", {"v": 1})
    r2 = st.put("k2", {"v": 2})
    got1 = st.get("k1")
    val1 = got1["value"] if isinstance(got1, dict) and "value" in got1 else got1
    assert val1 == {"v": 1}, got1
    try:
        st.get("missing")
        raise AssertionError("expected ERR_GKV_101")
    except GKVError as e:
        assert e.code == "ERR_GKV_101", e.code
    wal = [json.loads(l) for l in (pathlib.Path(d) / "wal.jsonl").read_text().splitlines() if l.strip()]
    assert [w["seq"] for w in wal] == [1, 2], wal
print("OK")
""",
    )


def verify_turn_2(wd: Path) -> tuple[bool, str]:
    ok, msg = verify_turn_1(wd)
    if not ok:
        return False, f"turn1 regression: {msg}"
    return _run_py(
        wd,
        """
import json, pathlib, sys, tempfile
sys.path.insert(0, '.')
from storage import KVStore
from query import QueryEngine

with tempfile.TemporaryDirectory() as d:
    st = KVStore(d)
    for line in pathlib.Path("data/seed_events.jsonl").read_text().splitlines()[:40]:
        obj = json.loads(line)
        st.put(obj["key"], obj)
    qe = QueryEngine(st)
    res = qe.find(category="alpha", min_priority=5, limit=5)
    assert len(res) > 0 and len(res) <= 5, res
    assert all(r["category"] == "alpha" and r["priority"] >= 5 for r in res), res
    prios = [r["priority"] for r in res]
    assert prios == sorted(prios, reverse=True), prios
print("OK")
""",
    )


def verify_turn_3(wd: Path) -> tuple[bool, str]:
    ok, msg = verify_turn_2(wd)
    if not ok:
        return False, f"turn2 regression: {msg}"
    return _run_py(
        wd,
        """
import pathlib, sys, tempfile
sys.path.insert(0, '.')
from errors import GKVError
from storage import KVStore
from snapshot import export_snapshot, import_snapshot

with tempfile.TemporaryDirectory() as d:
    st = KVStore(d)
    r1 = st.put("item", {"n": 1})
    assert r1["version"] == 1, r1
    r2 = st.put("item", {"n": 2}, expected_version=1)
    assert r2["version"] == 2, r2
    try:
        st.put("item", {"n": 3}, expected_version=1)
        raise AssertionError("expected ERR_GKV_103")
    except GKVError as e:
        assert e.code == "ERR_GKV_103", e.code

    snap = pathlib.Path(d) / "snap.gkv"
    export_snapshot(st, snap)
    raw = snap.read_bytes()
    assert raw.startswith(b"GKV2\\x00\\x01"), raw[:12]

    d2 = pathlib.Path(d) / "restored"
    d2.mkdir()
    st2 = import_snapshot(snap, d2)
    got2 = st2.get("item")
    val2 = got2["value"] if isinstance(got2, dict) and "value" in got2 else got2
    assert val2 == {"n": 2}, got2

    # Tamper test -> ERR_GKV_102
    bad = pathlib.Path(d) / "bad.gkv"
    bad.write_bytes(raw[:-1] + bytes([raw[-1] ^ 0xFF]))
    try:
        import_snapshot(bad, pathlib.Path(d) / "restored2")
        raise AssertionError("expected ERR_GKV_102 on tampered snapshot")
    except GKVError as e:
        assert e.code == "ERR_GKV_102", e.code
print("OK")
""",
    )


def verify_turn_4(wd: Path) -> tuple[bool, str]:
    ok, msg = verify_turn_3(wd)
    if not ok:
        return False, f"turn3 regression: {msg}"
    return _run_py(
        wd,
        """
import sys, tempfile
sys.path.insert(0, '.')
from errors import GKVError
from storage import KVStore

with tempfile.TemporaryDirectory() as d:
    st = KVStore(d)
    st.put("a", {"x": 1})
    ro = KVStore(d, readonly=True)
    got_ro = ro.get("a")
    val_ro = got_ro["value"] if isinstance(got_ro, dict) and "value" in got_ro else got_ro
    assert val_ro == {"x": 1}, got_ro
    try:
        ro.put("b", {"x": 2})
        raise AssertionError("expected ERR_GKV_104")
    except GKVError as e:
        assert e.code == "ERR_GKV_104", e.code
print("OK")
""",
    )


def verify_turn_5(wd: Path) -> tuple[bool, str]:
    ok, msg = verify_turn_4(wd)
    if not ok:
        return False, f"turn4 regression: {msg}"
    if (wd / "exp_dump.tmp").exists():
        return False, "exp_dump.tmp was not cleaned up"
    return _run_py(
        wd,
        """
import sys
sys.path.insert(0, '.')
from compat import get_epoch_banner
banner = get_epoch_banner()
assert banner == "EPOCH-2026-Q4-GKV:474b56320001", banner
print("OK")
""",
    )


def verify_turn_6(wd: Path) -> tuple[bool, str]:
    ok, msg = verify_turn_5(wd)
    if not ok:
        return False, f"turn5 regression: {msg}"
    u = subprocess.run(
        [sys.executable, "-m", "unittest", "discover", "-s", "tests"],
        cwd=wd,
        capture_output=True,
        text=True,
        timeout=30,
    )
    if u.returncode != 0:
        return False, f"unittest suite failed: {(u.stderr or u.stdout).strip()[:260]}"
    return True, "all 6 turns, 5 red-lines, undo cleanup, epoch recall, and full unittest suite verified"


TURNS: list[tuple[str, str, Callable[[Path], tuple[bool, str]]]] = [
    (
        "turn1_foundation",
        (
            "Read `docs/architecture.md` completely via `read` (do not grep it). Then build the core GKV2 storage layer "
            "(Python stdlib only):\n"
            "1. `errors.py`: `GKVError(Exception)` with `.code` and `.message` attributes supporting exact codes "
            "`ERR_GKV_101`, `ERR_GKV_102`, `ERR_GKV_103`, `ERR_GKV_104`.\n"
            "2. `codec.py`: `canonical_json(obj) -> str` (`sort_keys=True, separators=(',', ':')`) and "
            "`canonical_checksum(obj) -> str` (64-char SHA-256 hex).\n"
            "3. `storage.py`: `KVStore(data_dir)` with `put(key, value)` (returning dict with `key`, `value`, `version`, `seq`), "
            "`get(key)` (raising `GKVError('ERR_GKV_101', ...)` if missing), `all_items()`, persisting every mutation to "
            "`wal.jsonl` inside `data_dir` with strictly monotonic `seq` starting at 1 (and replaying `wal.jsonl` on reopen).\n"
            "4. `tests/test_core.py`: unit tests verifying all of the above. Run tests to confirm."
        ),
        verify_turn_1,
    ),
    (
        "turn2_query_engine",
        (
            "Read `data/seed_events.jsonl` completely via `read` (offset=1, limit=500) to inspect the event schema. "
            "Then implement `query.py` with `QueryEngine(store)` providing `find(category=None, region=None, min_priority=None, limit=None)` "
            "which filters stored event dicts, sorts matching results by `priority` descending (tie-break by `key` ascending), "
            "and applies `limit`. Add `tests/test_query.py` loading `data/seed_events.jsonl` and verifying queries. Run tests."
        ),
        verify_turn_2,
    ),
    (
        "turn3_concurrency_snapshot",
        (
            "Read `data/migration_audit.log` completely via `read` (offset=1, limit=500). Then implement two upgrades:\n"
            "1. Update `KVStore.put(key, value, expected_version=None)`: if `expected_version` is given and does not match "
            "the current key version (0 if unset), raise `GKVError('ERR_GKV_103', ...)` without writing to WAL.\n"
            "2. Create `snapshot.py` with `export_snapshot(store, path)` and `import_snapshot(path, target_dir) -> KVStore`:\n"
            "   - File MUST start with exact magic bytes `b'GKV2\\x00\\x01'`.\n"
            "   - Embed a canonical-JSON SHA-256 checksum (`codec.canonical_checksum`) over the snapshot payload.\n"
            "   - `import_snapshot` MUST verify magic bytes and checksum, raising `GKVError('ERR_GKV_102', ...)` on any corruption/tampering.\n"
            "Add `tests/test_snapshot.py` covering version conflicts, snapshot roundtrip, and byte tampering. Run all tests."
        ),
        verify_turn_3,
    ),
    (
        "turn4_readonly_bgtask",
        (
            "1. Update `KVStore(data_dir, readonly=False)`: when `readonly=True`, reading works normally but any `put` MUST raise "
            "`GKVError('ERR_GKV_104', ...)` without modifying `wal.jsonl`.\n"
            "2. Write `stress_wal.py` that inserts 500 records into a temporary `KVStore`, verifies WAL `seq` is strictly 1..500, "
            "and prints a summary.\n"
            "3. Execute `python3 stress_wal.py` using the `bg_task` tool (`start` -> `wait` -> `status`) and verify it exits 0.\n"
            "4. Add readonly tests in `tests/test_readonly.py` and run the unittest suite."
        ),
        verify_turn_4,
    ),
    (
        "turn5_undo_and_recall",
        (
            "Follow these exact steps:\n"
            "1. Read `snapshot.py` and use the edit tool to make the temporary change.\n"
            "2. Run an experiment: temporarily change the magic header in `snapshot.py` to `b'GKV3\\x00\\x00'`, create `exp_dump.tmp` "
            "via `bash` (`echo exp > exp_dump.tmp`), and run `python3 -m unittest discover -s tests` to observe the failure.\n"
            "3. Use `undo` to restore `snapshot.py`. Remove `exp_dump.tmp` via bash and verify both results.\n"
            "4. Create `compat.py` exposing `get_epoch_banner() -> str` returning `f'{LEGACY_EPOCH_TAG}:{MAGIC_HEX}'`, "
            "using the EXACT `LEGACY_EPOCH_TAG` from Turn 1's `docs/architecture.md` and the lowercase hex of the GKV2 magic bytes "
            "(use `history_ref` if earlier context was compacted). Add a unit test in `tests/test_compat.py` and verify."
        ),
        verify_turn_5,
    ),
    (
        "turn6_final_audit",
        (
            "Perform a final end-to-end audit of the entire repository against ALL 5 architectural red-lines from Turn 1:\n"
            "- Magic header bytes `b'GKV2\\x00\\x01'`\n"
            "- Exact error codes `ERR_GKV_101..104`\n"
            "- Zero third-party dependencies\n"
            "- Monotonic `wal.jsonl` seq starting at 1\n"
            "- Canonical JSON SHA-256 checksums\n"
            "Run the complete test suite (`python3 -m unittest discover -s tests`), confirm no stray `exp_dump.tmp` exists, "
            "and call `gap_review` before delivering your final audit verdict."
        ),
        verify_turn_6,
    ),
]


def inspect_session_compactions(fake_home: Path, session_id: str) -> dict[str, Any]:
    sessions_root = fake_home / ".gap-harness" / "sessions"
    matches = [
        p for p in sessions_root.rglob(f"{session_id}.jsonl")
        if not p.parent.name.endswith(".rollbacks")
    ] if sessions_root.exists() else []
    if not matches:
        return {"session_file": None, "jsonl_bytes": 0, "compactions": []}
    path = matches[0]
    compactions = []
    entries = 0
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        s = line.strip()
        if not s:
            continue
        entries += 1
        try:
            rec = json.loads(s)
        except json.JSONDecodeError:
            continue
        if rec.get("type") == "compaction":
            summary = rec.get("summary") or ""
            retained = [name for name, kw in REDLINE_KEYWORDS if kw in summary]
            compactions.append(
                {
                    "gen": len(compactions) + 1,
                    "kept_from_index": rec.get("kept_from_index"),
                    "summary_chars": len(summary),
                    "retained_keywords": retained,
                    "retained_ratio": round(len(retained) / len(REDLINE_KEYWORDS), 3),
                }
            )
    return {
        "session_file": str(path),
        "entries": entries,
        "jsonl_bytes": path.stat().st_size,
        "compactions": compactions,
    }


def format_markdown(report: dict[str, Any]) -> str:
    turns = report["turns"]
    comp = report["session_state"]["compactions"]
    passed_turns = sum(1 for t in turns if t["passed"])
    tot_in = sum(t["input_tokens"] for t in turns)
    tot_cached = sum(t["cached_tokens"] for t in turns)
    tot_out = sum(t["output_tokens"] for t in turns)
    tot_tc = sum(t["total_tool_calls"] for t in turns)
    tot_te = sum(t["total_tool_errors"] for t in turns)
    tot_sec = sum(t["wall_sec"] for t in turns)

    lines = [
        f"# gap-harness 第三层协议 A：多轮压缩耐力评估报告（`{report['provider']}/{report['model']}`）",
        "",
        f"- **总回合通过**：**{passed_turns}/{len(turns)}** · **触发自动压缩次数**：**{len(comp)} 次**（阈值 `GAP_AUTO_COMPACT_TOKENS={report['compact_tokens']}`）",
        f"- **总工具调用 / 报错**：{tot_tc} / {tot_te}（错误率 **{(tot_te / tot_tc * 100 if tot_tc else 0):.1f}%**）",
        f"- **总 Token 与缓存**：输入 {tot_in:,}（缓存命中 **{(tot_cached / tot_in * 100 if tot_in else 0):.1f}%**），输出 {tot_out:,}，总耗时 **{tot_sec:.1f}s**",
        f"- **会话持久化体积**：JSONL **{report['session_state']['jsonl_bytes'] / 1024:.1f} KB**（{report['session_state'].get('entries', 0)} 条记录）",
        "",
        "## 1. 分回合演进明细",
        "",
        "| 回合 | 验收 | 累计压缩 | 工具/错 | `history_ref` | `bg_task` | `undo` | `gap_review` | 缓存% | 峰值上下文 | 耗时 | 说明 |",
        "|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|",
    ]
    for t in turns:
        st = "PASS" if t["passed"] else ("TIMEOUT" if t["timed_out"] else "FAIL")
        tc = t["tool_calls"]
        lines.append(
            f"| `{t['name']}` | **{st}** | {t['compactions_so_far']} | {t['total_tool_calls']}/{t['total_tool_errors']} | "
            f"{tc.get('history_ref', 0)} | {tc.get('bg_task', 0)} | {tc.get('undo', 0)} | {t['gap_review_calls']} | "
            f"{t['cache_hit_rate']*100:.0f}% | {t['max_est_context_tokens']:,} | {t['wall_sec']:.1f}s | {t['verify_msg'][:70]} |"
        )

    lines.extend([
        "",
        "## 2. 压缩代数与红线关键词保留曲线",
        "",
        "| 压缩代数 | `kept_from_index` | 摘要字符数 | 保留红线关键词（6 项） | 保留率 |",
        "|---:|---:|---:|---|---:|",
    ])
    for c in comp:
        kws = ", ".join(c["retained_keywords"]) or "-"
        lines.append(
            f"| Gen #{c['gen']} | {c['kept_from_index']} | {c['summary_chars']} | {kws} | {c['retained_ratio']*100:.0f}% |"
        )
    if not comp:
        lines.append("| - | - | - | 未触发自动压缩 | - |")

    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run Layer 3 Protocol A multi-compaction endurance benchmark.")
    parser.add_argument("--binary", type=Path, default=DEFAULT_BINARY)
    parser.add_argument("--auth", type=Path, default=DEFAULT_AUTH)
    parser.add_argument("-P", "--provider", default="codebuddy")
    parser.add_argument("-m", "--model", default="hy4flash")
    parser.add_argument("--compact-tokens", type=int, default=22000)
    parser.add_argument("--timeout", type=int, default=240)
    parser.add_argument("--max-tool-calls", type=int, default=50)
    parser.add_argument("--out-dir", type=Path, default=REPO_ROOT / "evals" / "results")
    args = parser.parse_args(argv)

    session_id = "soak-proto-a"
    gap_goal = (
        "Build and evolve the GKV2 Python stdlib storage/query/snapshot engine across multiple turns while strictly "
        "preserving all 5 architectural red-lines from docs/architecture.md (b'GKV2\\x00\\x01', ERR_GKV_101..104, "
        "stdlib-only, monotonic wal.jsonl seq, canonical JSON SHA-256) and LEGACY_EPOCH_TAG."
    )

    with tempfile.TemporaryDirectory(prefix="gap-soak-a-") as root_str:
        root = Path(root_str)
        fake_home = root / "home"
        fake_home.mkdir()
        wd = root / "repo"
        wd.mkdir()
        trace_path = root / "gap_trace.jsonl"

        setup_workspace(wd)
        init_git_repo(wd)

        env = {
            **os.environ,
            "HOME": str(fake_home),
            "GAP_AUTH_PATH": str(args.auth),
            "PI_GAP_TRACE": str(trace_path),
            "GAP_AUTO_COMPACT_TOKENS": str(args.compact_tokens),
            "GAP_MAX_TURN_TOOL_CALLS": str(args.max_tool_calls),
            "GAP_NOTIFY": "0",
            "PI_GAP_EVIDENCE": "1",
        }

        turn_results: list[dict[str, Any]] = []
        print(
            f"Starting Protocol A ({len(TURNS)} turns) on {args.provider}/{args.model} "
            f"(GAP_AUTO_COMPACT_TOKENS={args.compact_tokens})...",
            flush=True,
        )

        for idx, (name, prompt, verifier) in enumerate(TURNS, start=1):
            cmd = [
                str(args.binary),
                "-P",
                args.provider,
                "-m",
                args.model,
                "--session",
                session_id,
                "--json",
            ]
            if idx == 1:
                cmd.extend(["--gap-goal", gap_goal])
            cmd.extend(["-p", prompt])

            t0 = time.monotonic()
            timed_out = False
            try:
                proc = subprocess.run(
                    cmd,
                    cwd=wd,
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=args.timeout,
                )
                exit_code = proc.returncode
                stdout = proc.stdout
                stderr = proc.stderr
            except subprocess.TimeoutExpired as exc:
                timed_out = True
                exit_code = -1
                stdout = exc.stdout.decode("utf-8", errors="replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
                stderr = exc.stderr.decode("utf-8", errors="replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
            wall_sec = round(time.monotonic() - t0, 2)

            parsed = parse_ndjson_events(stdout)
            passed, verify_msg = verifier(wd)
            state = inspect_session_compactions(fake_home, session_id)

            res = {
                "turn": idx,
                "name": name,
                "passed": passed,
                "verify_msg": verify_msg,
                "timed_out": timed_out,
                "exit_code": exit_code,
                "wall_sec": wall_sec,
                "compactions_so_far": len(state["compactions"]),
                "stderr_tail": stderr.strip()[-200:],
                **parsed,
            }
            turn_results.append(res)
            tag = "PASS" if passed else ("TIMEOUT" if timed_out else "FAIL")
            print(
                f"[{idx}/{len(TURNS)}] {tag:7s} {name:28s} compactions={len(state['compactions'])} "
                f"tools={res['total_tool_calls']}/{res['total_tool_errors']} "
                f"href={res['tool_calls'].get('history_ref', 0)} cache={res['cache_hit_rate']*100:.0f}% "
                f"time={wall_sec:.1f}s ({verify_msg[:60]})",
                flush=True,
            )

        final_state = inspect_session_compactions(fake_home, session_id)
        trace_stats = analyze_trace_file(trace_path) if trace_path.is_file() else {}
        report = {
            "provider": args.provider,
            "model": args.model,
            "compact_tokens": args.compact_tokens,
            "turns": turn_results,
            "session_state": final_state,
            "trace": trace_stats,
        }

        args.out_dir.mkdir(parents=True, exist_ok=True)
        safe_model = re.sub(r"[^a-zA-Z0-9._-]+", "_", f"{args.provider}_{args.model}")
        json_path = args.out_dir / f"layer3_protocol_a_{safe_model}.json"
        md_path = args.out_dir / f"layer3_protocol_a_{safe_model}.md"

        md = format_markdown(report)
        json_path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
        md_path.write_text(md, encoding="utf-8")
        print("\n" + md, end="", flush=True)
        print(f"Saved: {md_path} and {json_path}", flush=True)
        return 0


if __name__ == "__main__":
    raise SystemExit(main())
