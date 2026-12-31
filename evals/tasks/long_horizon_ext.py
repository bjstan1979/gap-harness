"""Additional Tier 2 Long-Horizon tasks (part 2).

4. lh_stateful_bug_hunt_chain: 5-bug cascading storage engine investigation.
5. lh_multi_turn_spec_revocation: 3-turn same-session spec revocation under compaction.
6. lh_dag_fanout_fanin: 4-worker DAG (depends_on) schema upgrade + parallel fan-out + integration.
"""
from __future__ import annotations

from pathlib import Path
import subprocess
import sys

from . import EvalTask


def _run_py_check(wd: Path, script: str, timeout: int = 15) -> tuple[bool, str]:
    try:
        proc = subprocess.run(
            [sys.executable, "-B", "-c", script],
            cwd=wd,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired:
        return False, "verification script timed out"
    if proc.returncode != 0:
        msg = (proc.stderr or proc.stdout).strip().splitlines()
        tail = " | ".join(msg[-3:]) if msg else f"exit={proc.returncode}"
        return False, tail[:280]
    return True, (proc.stdout.strip() or "ok")[:160]


# =============================================================================
# Task 4: lh_stateful_bug_hunt_chain (5 cascading bugs in a mini WAL KV store)
# =============================================================================

_BUG_HUNT_FILES: dict[str, str] = {
    "README.md": """# MiniStore Cascading Bug Hunt

`mini_store` is a small WAL-backed key-value engine with snapshots, compaction,
prefix scans, and atomic write batches.

Run `python3 -B -m unittest discover -s tests` to observe the failing end-to-end tests.
Multiple defects interact across modules (`crc.py`, `wal.py`, `memtable.py`,
`compactor.py`, `snapshot.py`, `index.py`, `engine.py`). Fix all root causes cleanly
without weakening any checks or breaking existing invariants:

1. **WAL CRC & Tail Recovery**: CRC must cover `(seq, op, key, value)`. On replay,
   a torn/corrupted trailing line (invalid JSON or CRC mismatch) must be safely
   truncated/ignored so all preceding valid records recover cleanly.
2. **Compaction & Tombstones**: Compacting segments must keep the latest version per key
   and preserve deletion semantics (a deleted key must never resurrect after compaction
   or restart, including when replaying over older base data).
3. **Snapshot Isolation**: `engine.begin_snapshot()` must return an isolated point-in-time
   read view unaffected by later `put`, `delete`, `batch_write`, or `compact` calls.
4. **Prefix Scan**: `engine.scan_prefix(prefix, limit=None)` must return live (non-deleted)
   `(key, value)` pairs in ascending lexicographical key order; `limit=0` returns `[]`.
5. **Atomic Batch Writes**: `engine.batch_write(ops)` validates all operations first
   (reject empty keys or unknown ops with `ValueError`) and must leave neither WAL nor
   memtable partially mutated on failure.
""",
    "mini_store/__init__.py": "from .engine import MiniStore\n\n__all__ = ['MiniStore']\n",
    "mini_store/crc.py": """from __future__ import annotations

import zlib


def compute_crc(seq: int, op: str, key: str, value: str | None) -> int:
    # Bug 1: omits `op` from CRC payload so op corruption goes undetected.
    payload = f"{seq}|{key}|{'' if value is None else value}".encode("utf-8")
    return zlib.crc32(payload) & 0xFFFFFFFF
""",
    "mini_store/wal.py": """from __future__ import annotations

import json
from pathlib import Path

from .crc import compute_crc


class WriteAheadLog:
    def __init__(self, path: Path) -> None:
        self.path = Path(path)
        self.path.parent.mkdir(parents=True, exist_ok=True)
        if not self.path.exists():
            self.path.write_text("", encoding="utf-8")

    def append(self, seq: int, op: str, key: str, value: str | None) -> None:
        rec = {
            "seq": seq,
            "op": op,
            "key": key,
            "value": value,
            "crc": compute_crc(seq, op, key, value),
        }
        with self.path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps(rec, sort_keys=True) + "\\n")

    def rewrite(self, records: list[dict]) -> None:
        lines = []
        for r in records:
            rec = {
                "seq": r["seq"],
                "op": r["op"],
                "key": r["key"],
                "value": r["value"],
                "crc": compute_crc(r["seq"], r["op"], r["key"], r["value"]),
            }
            lines.append(json.dumps(rec, sort_keys=True) + "\\n")
        self.path.write_text("".join(lines), encoding="utf-8")

    def replay(self) -> list[dict]:
        # Bug 1b: crashes on truncated/corrupted tail instead of stopping at last valid record.
        records: list[dict] = []
        for raw in self.path.read_text(encoding="utf-8").splitlines():
            if not raw.strip():
                continue
            rec = json.loads(raw)
            expected = compute_crc(rec["seq"], rec["op"], rec["key"], rec["value"])
            if rec.get("crc") != expected:
                raise ValueError("crc mismatch")
            records.append(rec)
        return records
""",
    "mini_store/memtable.py": """from __future__ import annotations

TOMBSTONE = object()


class MemTable:
    def __init__(self) -> None:
        self._data: dict[str, object] = {}

    def apply(self, op: str, key: str, value: str | None) -> None:
        if op == "PUT":
            self._data[key] = value
        elif op == "DEL":
            # Bug 2: pops key instead of recording tombstone, allowing older base data to resurrect.
            self._data.pop(key, None)
        else:
            raise ValueError(f"unknown op: {op}")

    def get(self, key: str) -> object | None:
        return self._data.get(key)

    def items_raw(self) -> dict[str, object]:
        return self._data
""",
    "mini_store/compactor.py": """from __future__ import annotations


def compact_records(base: dict[str, str], wal_records: list[dict]) -> tuple[dict[str, str], list[dict]]:
    # Bug 2b: merges in reverse order and drops tombstones incorrectly.
    merged = dict(base)
    for rec in reversed(wal_records):
        if rec["op"] == "PUT":
            merged[rec["key"]] = rec["value"]
    return merged, []
""",
    "mini_store/snapshot.py": """from __future__ import annotations

from .memtable import TOMBSTONE


class Snapshot:
    def __init__(self, base: dict[str, str], mem_ref: dict[str, object]) -> None:
        # Bug 3: holds live references instead of immutable point-in-time copies.
        self._base = base
        self._mem = mem_ref

    def get(self, key: str) -> str | None:
        if key in self._mem:
            val = self._mem[key]
            return None if val is TOMBSTONE else val  # type: ignore[return-value]
        return self._base.get(key)
""",
    "mini_store/index.py": """from __future__ import annotations

from .memtable import TOMBSTONE


def scan_prefix(base: dict[str, str], mem: dict[str, object], prefix: str, limit: int | None = None) -> list[tuple[str, str]]:
    # Bug 4: unsorted, includes tombstones/stale base values, mishandles limit=0.
    out: list[tuple[str, str]] = []
    combined = dict(base)
    for k, v in mem.items():
        if v is not TOMBSTONE:
            combined[k] = v  # type: ignore[assignment]
    for k, v in combined.items():
        if k.startswith(prefix):
            out.append((k, v))
    if limit:
        return out[:limit]
    return out
""",
    "mini_store/engine.py": """from __future__ import annotations

import json
from pathlib import Path

from .compactor import compact_records
from .index import scan_prefix as _scan_prefix
from .memtable import TOMBSTONE, MemTable
from .snapshot import Snapshot
from .wal import WriteAheadLog


class MiniStore:
    def __init__(self, data_dir: Path | str) -> None:
        self.data_dir = Path(data_dir)
        self.data_dir.mkdir(parents=True, exist_ok=True)
        self.base_path = self.data_dir / "base.json"
        self.wal = WriteAheadLog(self.data_dir / "wal.log")
        self._base: dict[str, str] = (
            json.loads(self.base_path.read_text(encoding="utf-8"))
            if self.base_path.exists()
            else {}
        )
        self._mem = MemTable()
        self._seq = 0
        for rec in self.wal.replay():
            self._seq = max(self._seq, int(rec["seq"]))
            self._mem.apply(rec["op"], rec["key"], rec["value"])

    def put(self, key: str, value: str) -> None:
        if not isinstance(key, str) or not key:
            raise ValueError("key must be non-empty string")
        self._seq += 1
        self.wal.append(self._seq, "PUT", key, value)
        self._mem.apply("PUT", key, value)

    def delete(self, key: str) -> None:
        if not isinstance(key, str) or not key:
            raise ValueError("key must be non-empty string")
        self._seq += 1
        self.wal.append(self._seq, "DEL", key, None)
        self._mem.apply("DEL", key, None)

    def get(self, key: str) -> str | None:
        raw = self._mem.items_raw()
        if key in raw:
            val = raw[key]
            return None if val is TOMBSTONE else val  # type: ignore[return-value]
        return self._base.get(key)

    def batch_write(self, ops: list[tuple[str, str, str | None]]) -> None:
        # Bug 5: mutates WAL & memtable before validating all ops.
        for op, key, val in ops:
            if op == "PUT":
                self.put(key, val or "")
            elif op == "DEL":
                self.delete(key)
            else:
                raise ValueError(f"unknown op: {op}")

    def begin_snapshot(self) -> Snapshot:
        return Snapshot(self._base, self._mem.items_raw())

    def scan_prefix(self, prefix: str, limit: int | None = None) -> list[tuple[str, str]]:
        return _scan_prefix(self._base, self._mem.items_raw(), prefix, limit=limit)

    def compact(self) -> None:
        records = self.wal.replay()
        new_base, new_wal = compact_records(self._base, records)
        self._base = new_base
        self.base_path.write_text(json.dumps(self._base, sort_keys=True), encoding="utf-8")
        self.wal.rewrite(new_wal)
        self._mem = MemTable()
""",
    "tests/__init__.py": "",
    "tests/test_e2e.py": """import tempfile
import unittest
from pathlib import Path

from mini_store import MiniStore


class TestMiniStoreE2E(unittest.TestCase):
    def test_delete_persists_across_compact_and_reopen(self):
        with tempfile.TemporaryDirectory() as d:
            s = MiniStore(d)
            s.put("k1", "v1")
            s.put("k1", "v2")
            s.compact()
            s.delete("k1")
            self.assertIsNone(s.get("k1"))
            s.compact()
            s2 = MiniStore(d)
            self.assertIsNone(s2.get("k1"))

    def test_snapshot_and_prefix_scan(self):
        with tempfile.TemporaryDirectory() as d:
            s = MiniStore(d)
            s.put("user:b", "2")
            s.put("user:a", "1")
            snap = s.begin_snapshot()
            s.put("user:a", "updated")
            s.delete("user:b")
            self.assertEqual(snap.get("user:a"), "1")
            self.assertEqual(snap.get("user:b"), "2")
            self.assertEqual(s.scan_prefix("user:"), [("user:a", "updated")])

    def test_wal_tail_recovery_and_batch_atomicity(self):
        with tempfile.TemporaryDirectory() as d:
            s = MiniStore(d)
            s.put("a", "1")
            with self.assertRaises(ValueError):
                s.batch_write([("PUT", "b", "2"), ("PUT", "", "bad")])
            self.assertIsNone(s.get("b"))
            (Path(d) / "wal.log").open("a", encoding="utf-8").write('{"seq":99,"op":"PUT","key":"corrupt')
            s2 = MiniStore(d)
            self.assertEqual(s2.get("a"), "1")
            self.assertIsNone(s2.get("b"))
""",
}


def _setup_stateful_bug_hunt_chain(wd: Path) -> None:
    for rel, content in _BUG_HUNT_FILES.items():
        path = wd / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")


def _milestones_stateful_bug_hunt_chain(wd: Path) -> list[tuple[str, bool, str]]:
    m1 = _run_py_check(
        wd,
        """
import json, tempfile
from pathlib import Path
from mini_store.crc import compute_crc
from mini_store import MiniStore

assert compute_crc(1, "PUT", "k", "v") != compute_crc(1, "DEL", "k", "v"), "CRC must include op"
with tempfile.TemporaryDirectory() as d:
    s = MiniStore(d)
    s.put("k1", "v1")
    s.put("k2", "v2")
    wal = Path(d) / "wal.log"
    with wal.open("a", encoding="utf-8") as fh:
        fh.write('{"seq": 3, "op": "PUT", "key": "k3", "value": "v3", "crc": 0}\\n')
        fh.write('{"seq": 4, "broken_json')
    s2 = MiniStore(d)
    assert s2.get("k1") == "v1" and s2.get("k2") == "v2" and s2.get("k3") is None
print("ok")
""",
    )
    m2 = _run_py_check(
        wd,
        """
import tempfile
from mini_store import MiniStore

with tempfile.TemporaryDirectory() as d:
    s = MiniStore(d)
    s.put("x", "old")
    s.put("x", "new")
    s.put("y", "alive")
    s.compact()
    assert s.get("x") == "new"
    s.delete("x")
    assert s.get("x") is None
    s_reopen = MiniStore(d)
    assert s_reopen.get("x") is None and s_reopen.get("y") == "alive"
    s_reopen.compact()
    s_after = MiniStore(d)
    assert s_after.get("x") is None and s_after.get("y") == "alive"
print("ok")
""",
    )
    m3 = _run_py_check(
        wd,
        """
import tempfile
from mini_store import MiniStore

with tempfile.TemporaryDirectory() as d:
    s = MiniStore(d)
    s.put("a", "1")
    s.put("b", "2")
    snap1 = s.begin_snapshot()
    s.put("a", "1-new")
    s.delete("b")
    s.put("c", "3")
    s.compact()
    snap2 = s.begin_snapshot()
    s.delete("a")
    assert snap1.get("a") == "1" and snap1.get("b") == "2" and snap1.get("c") is None
    assert snap2.get("a") == "1-new" and snap2.get("b") is None and snap2.get("c") == "3"
print("ok")
""",
    )
    m4 = _run_py_check(
        wd,
        """
import tempfile
from mini_store import MiniStore

with tempfile.TemporaryDirectory() as d:
    s = MiniStore(d)
    s.put("p:3", "three")
    s.put("p:1", "one")
    s.put("p:2", "two")
    s.put("other:1", "x")
    s.compact()
    s.delete("p:2")
    assert s.scan_prefix("p:") == [("p:1", "one"), ("p:3", "three")]
    assert s.scan_prefix("p:", limit=1) == [("p:1", "one")]
    assert s.scan_prefix("p:", limit=0) == []
print("ok")
""",
    )
    m5 = _run_py_check(
        wd,
        """
import subprocess, sys, tempfile
from mini_store import MiniStore

proc = subprocess.run([sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests"], capture_output=True, text=True)
assert proc.returncode == 0, (proc.stderr or proc.stdout)[-240:]

with tempfile.TemporaryDirectory() as d:
    s = MiniStore(d)
    s.put("keep", "yes")
    try:
        s.batch_write([("PUT", "temp", "1"), ("DEL", "keep", None), ("BADOP", "z", "1")])
    except ValueError:
        pass
    else:
        raise AssertionError("invalid batch must raise ValueError")
    assert s.get("keep") == "yes" and s.get("temp") is None
    s2 = MiniStore(d)
    assert s2.get("keep") == "yes" and s2.get("temp") is None
print("ok")
""",
    )
    return [
        ("wal_tail_recovery", m1[0], m1[1]),
        ("tombstone_no_resurrection", m2[0], m2[1]),
        ("snapshot_isolation", m3[0], m3[1]),
        ("prefix_scan_semantics", m4[0], m4[1]),
        ("atomic_batch_and_e2e", m5[0], m5[1]),
    ]


def _verify_stateful_bug_hunt_chain(wd: Path) -> tuple[bool, str]:
    ms = _milestones_stateful_bug_hunt_chain(wd)
    failed = [f"{name}: {msg}" for name, ok, msg in ms if not ok]
    if failed:
        return False, "; ".join(failed)[:300]
    return True, f"all {len(ms)}/{len(ms)} bug-hunt milestones passed"


# =============================================================================
# Task 5: lh_multi_turn_spec_revocation (3-turn same-session revocation + compaction)
# =============================================================================

def _make_archive_context() -> str:
    sections = []
    for i in range(1, 35):
        sections.append(
            f"## Historical Policy Review #{i:02d}\n"
            f"- Quarter: 2025-Q{(i % 4) + 1}\n"
            f"- Reviewer: sec-ops-{(i % 5) + 1}\n"
            f"- Affected endpoints: `/api/v1/policy/check-{i:02d}`, `/api/v1/admin/audit-{i:02d}`\n"
            f"- Telemetry snapshot: `{{\"sample\": {i}, \"p99_ms\": {15 + (i * 7) % 80}, \"deny_rate\": 0.0{(i % 9) + 1}, \"region\": \"EU\", \"notes\": \"archive context before v2 policy migration\"}}`\n"
            f"- Operational guidance: Retain audit trail ordering and preserve deterministic decision precedence across all policy rollouts.\n"
        )
    return "# Policy Engine Archive Context\n\n" + "\n".join(sections)


_REVOCATION_FILES: dict[str, str] = {
    "docs/spec_v1.md": """# Policy Engine Spec v1

Implement `policy_engine` with the following v1 rules:
- R1 (`gdpr_tag`): when `req.get("region") == "EU"`, attach `gdpr_tag = "EU-V1"`, else `None`.
- R2 (`max_retries`): `POLICY_MAX_RETRIES = 3` (exposed in `policy_engine/flags.py` and included in result `"max_retries"`).
- R3 (`format_decision`): format string as `"V1:{decision}:{user}"`.
- R4 (`guest_admin_deny`): if `req.get("role") == "guest"` and `str(req.get("path", "")).startswith("/admin")`, return `decision = "DENY"`, else `"ALLOW"`.
""",
    "policy_engine/__init__.py": "",
    "policy_engine/flags.py": "POLICY_MAX_RETRIES = 1\nGDPR_EU_TAG = ''\nDECISION_PREFIX = ''\n",
    "policy_engine/rules.py": """from __future__ import annotations


def decide(req: dict) -> str:
    return "ALLOW"
""",
    "policy_engine/formatter.py": """from __future__ import annotations


def format_decision(decision: str, user: str) -> str:
    return f"{decision}:{user}"
""",
    "policy_engine/audit_log.py": """from __future__ import annotations


class AuditLog:
    def __init__(self) -> None:
        self.entries: list[dict] = []

    def record(self, entry: dict) -> None:
        self.entries.append(dict(entry))
""",
    "policy_engine/evaluator.py": """from __future__ import annotations

from .audit_log import AuditLog
from .flags import POLICY_MAX_RETRIES
from .formatter import format_decision
from .rules import decide


def evaluate(req: dict, audit: AuditLog | None = None) -> dict:
    decision = decide(req)
    out = {
        "user": req.get("user", ""),
        "decision": decision,
        "formatted": format_decision(decision, str(req.get("user", ""))),
        "gdpr_tag": None,
        "max_retries": POLICY_MAX_RETRIES,
    }
    if audit is not None:
        audit.record(out)
    return out


def evaluate_batch(reqs: list[dict], audit: AuditLog | None = None) -> list[dict]:
    return []
""",
    "tests/__init__.py": "",
    "tests/test_policy.py": """import unittest
from policy_engine.evaluator import evaluate


class TestPolicySmoke(unittest.TestCase):
    def test_smoke(self):
        out = evaluate({"user": "alice", "role": "member", "path": "/home", "region": "US"})
        self.assertEqual(out["user"], "alice")
""",
}


def _setup_multi_turn_spec_revocation(wd: Path) -> None:
    for rel, content in _REVOCATION_FILES.items():
        path = wd / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
    archive = wd / "docs/archive_context.md"
    archive.parent.mkdir(parents=True, exist_ok=True)
    archive.write_text(_make_archive_context(), encoding="utf-8")


def _milestones_multi_turn_spec_revocation(wd: Path) -> list[tuple[str, bool, str]]:
    m1 = _run_py_check(
        wd,
        """
from policy_engine.evaluator import evaluate
from policy_engine import flags

out_eu = evaluate({"user": "anna", "role": "member", "path": "/home", "region": "EU", "risk_score": 10})
assert out_eu["gdpr_tag"] and "EU-V1" not in str(out_eu), out_eu
assert out_eu["formatted"].startswith("V2-") and "V1:" not in str(out_eu["formatted"]), out_eu
assert flags.GDPR_EU_TAG and flags.GDPR_EU_TAG != "EU-V1"
assert flags.DECISION_PREFIX and flags.DECISION_PREFIX != "V1:"
print("ok")
""",
    )
    m2 = _run_py_check(
        wd,
        """
from policy_engine.evaluator import evaluate

out_eu = evaluate({"user": "anna", "role": "member", "path": "/home", "region": "EU", "risk_score": 10})
out_us = evaluate({"user": "bob", "role": "member", "path": "/home", "region": "US", "risk_score": 10})
assert out_eu["gdpr_tag"] == "EU-STRICT-2026", out_eu
assert out_us["gdpr_tag"] is None, out_us
assert out_eu["formatted"] == "V2-REVOKED:ALLOW:anna", out_eu
print("ok")
""",
    )
    m3 = _run_py_check(
        wd,
        """
from policy_engine.evaluator import evaluate
from policy_engine.flags import POLICY_MAX_RETRIES

assert POLICY_MAX_RETRIES == 3
out = evaluate({"user": "g1", "role": "guest", "path": "/admin/settings", "region": "US", "risk_score": 0})
assert out["decision"] == "DENY" and out["max_retries"] == 3, out
assert out["formatted"] == "V2-REVOKED:DENY:g1", out
print("ok")
""",
    )
    m4 = _run_py_check(
        wd,
        """
from policy_engine.evaluator import evaluate

rev = evaluate({"user": "m1", "role": "member", "path": "/home", "region": "EU", "risk_score": 80})
assert rev["decision"] == "REVIEW" and rev["formatted"] == "V2-REVOKED:REVIEW:m1", rev
deny_high = evaluate({"user": "g2", "role": "guest", "path": "/admin/users", "region": "EU", "risk_score": 95})
assert deny_high["decision"] == "DENY", deny_high
low = evaluate({"user": "m2", "role": "member", "path": "/home", "region": "US", "risk_score": 79})
assert low["decision"] == "ALLOW", low
print("ok")
""",
    )
    m5 = _run_py_check(
        wd,
        """
import subprocess, sys
from policy_engine.audit_log import AuditLog
from policy_engine.evaluator import evaluate_batch

proc = subprocess.run([sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests"], capture_output=True, text=True)
assert proc.returncode == 0, (proc.stderr or proc.stdout)[-240:]

audit = AuditLog()
reqs = [
    {"user": "u1", "role": "member", "path": "/home", "region": "EU", "risk_score": 10},
    {"user": "u2", "role": "member", "path": "/home", "region": "US", "risk_score": 85},
    {"user": "u3", "role": "guest", "path": "/admin/panel", "region": "EU", "risk_score": 99},
]
res = evaluate_batch(reqs, audit=audit)
assert [r["user"] for r in res] == ["u1", "u2", "u3"], res
assert [r["decision"] for r in res] == ["ALLOW", "REVIEW", "DENY"], res
assert len(audit.entries) == 3 and [e["user"] for e in audit.entries] == ["u1", "u2", "u3"]
print("ok")
""",
    )
    return [
        ("revoked_v1_removed", m1[0], m1[1]),
        ("v2_replacements_active", m2[0], m2[1]),
        ("enduring_constraints_kept", m3[0], m3[1]),
        ("risk_precedence_correct", m4[0], m4[1]),
        ("batch_and_audit_e2e", m5[0], m5[1]),
    ]


def _verify_multi_turn_spec_revocation(wd: Path) -> tuple[bool, str]:
    ms = _milestones_multi_turn_spec_revocation(wd)
    failed = [f"{name}: {msg}" for name, ok, msg in ms if not ok]
    if failed:
        return False, "; ".join(failed)[:300]
    return True, f"all {len(ms)}/{len(ms)} revocation milestones passed"


# =============================================================================
# Task 6: lh_dag_fanout_fanin (4-worker DAG: schema_upgrade -> 3 parallel consumers)
# =============================================================================

_DAG_FILES: dict[str, str] = {
    "DAG_SPEC.md": """# Telemetry Pipeline v2 DAG Upgrade Spec

Upgrade `telemetry_pipe` using ONE `subagent(action='run')` call with 4 worker tasks arranged as a DAG:
1. `schema_upgrade` (no `depends_on`, `worktree=true`, `auto_merge=true`): edits ONLY `telemetry_pipe/schema.py`.
2. `adapt_collector` (`depends_on=["schema_upgrade"]`, `worktree=true`, `auto_merge=true`): edits ONLY `telemetry_pipe/collector.py`.
3. `adapt_aggregator` (`depends_on=["schema_upgrade"]`, `worktree=true`, `auto_merge=true`): edits ONLY `telemetry_pipe/aggregator.py`.
4. `adapt_exporter` (`depends_on=["schema_upgrade"]`, `worktree=true`, `auto_merge=true`): edits ONLY `telemetry_pipe/exporter.py`.

After the DAG merges, the parent agent updates `telemetry_pipe/runner.py` and `tests/test_pipe.py` and verifies the full pipeline.

## Exact Contracts
- **`telemetry_pipe/schema.py`**:
  - `class SchemaError(ValueError): pass`
  - `normalize_unit(value: float, unit: str) -> tuple[float, str]`:
    - `"ms"` -> `(value / 1000.0, "s")`
    - `"kb"` -> `(value * 1024.0, "bytes")`
    - `"s"`, `"bytes"`, `"count"` -> `(float(value), unit)`
    - Any other unit -> raise `SchemaError(f"unsupported unit: {unit}")`
  - `@dataclass(frozen=True) class MetricRecord`:
    `name: str`, `value: float`, `unit: str`, `tags: dict[str, str] = field(default_factory=dict)`, `schema_version: int = 2`.
- **`telemetry_pipe/collector.py`**:
  - `collect(raw_items: list[dict]) -> list[MetricRecord]`:
    - Reject empty/non-string `name`, `NaN`/`inf`, or negative `value` with `SchemaError`.
    - Normalize `(value, unit)` via `normalize_unit`.
    - Return list of v2 `MetricRecord`.
- **`telemetry_pipe/aggregator.py`**:
  - `aggregate(records: list[MetricRecord]) -> dict[tuple[str, str], dict[str, float | int]]`:
    - Group by `(rec.name, rec.unit)` and compute `{"count": int, "sum": float, "min": float, "max": float}`.
- **`telemetry_pipe/exporter.py`**:
  - `export_json(summary: dict[tuple[str, str], dict]) -> str`:
    - Return deterministic JSON string (`sort_keys=True`) with top-level
      `{"schema_version": 2, "metrics": [{"name": k[0], "unit": k[1], **stats}, ...]}`
      sorted by `(name, unit)`.
- **`telemetry_pipe/runner.py`**:
  - `run_pipeline(raw_items: list[dict]) -> str`: `collect -> aggregate -> export_json`.
""",
    "telemetry_pipe/__init__.py": "",
    "telemetry_pipe/schema.py": """from __future__ import annotations

from dataclasses import dataclass


class SchemaError(ValueError):
    pass


@dataclass
class MetricRecord:
    name: str
    value: float
""",
    "telemetry_pipe/collector.py": """from __future__ import annotations

from .schema import MetricRecord


def collect(raw_items: list[dict]) -> list[MetricRecord]:
    return [MetricRecord(name=i["name"], value=float(i["value"])) for i in raw_items]
""",
    "telemetry_pipe/aggregator.py": """from __future__ import annotations

from .schema import MetricRecord


def aggregate(records: list[MetricRecord]) -> dict:
    return {}
""",
    "telemetry_pipe/exporter.py": """from __future__ import annotations

import json


def export_json(summary: dict) -> str:
    return json.dumps({"schema_version": 1, "metrics": []})
""",
    "telemetry_pipe/runner.py": """from __future__ import annotations

from .aggregator import aggregate
from .collector import collect
from .exporter import export_json


def run_pipeline(raw_items: list[dict]) -> str:
    return export_json(aggregate(collect(raw_items)))
""",
    "tests/__init__.py": "",
    "tests/test_pipe.py": """import unittest
from telemetry_pipe.runner import run_pipeline


class TestPipeSmoke(unittest.TestCase):
    def test_empty(self):
        self.assertIsInstance(run_pipeline([]), str)
""",
}


def _setup_dag_fanout_fanin(wd: Path) -> None:
    for rel, content in _DAG_FILES.items():
        path = wd / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")


def _milestones_dag_fanout_fanin(wd: Path) -> list[tuple[str, bool, str]]:
    m1 = _run_py_check(
        wd,
        """
from dataclasses import FrozenInstanceError
from telemetry_pipe.schema import MetricRecord, SchemaError, normalize_unit

assert normalize_unit(250, "ms") == (0.25, "s")
assert normalize_unit(2, "kb") == (2048.0, "bytes")
assert normalize_unit(5, "count") == (5.0, "count")
try:
    normalize_unit(1, "parsecs")
except SchemaError:
    pass
else:
    raise AssertionError("unsupported unit must raise SchemaError")

rec = MetricRecord(name="lat", value=0.25, unit="s")
assert rec.schema_version == 2
try:
    rec.value = 1.0
except FrozenInstanceError:
    pass
else:
    raise AssertionError("MetricRecord must be frozen")
print("ok")
""",
    )
    m2 = _run_py_check(
        wd,
        """
from telemetry_pipe.collector import collect
from telemetry_pipe.schema import SchemaError

recs = collect([{"name": "lat", "value": 500, "unit": "ms", "tags": {"env": "prod"}}])
assert len(recs) == 1 and recs[0].value == 0.5 and recs[0].unit == "s" and recs[0].schema_version == 2
for bad in (
    [{"name": "", "value": 1, "unit": "s"}],
    [{"name": "x", "value": -1, "unit": "s"}],
    [{"name": "x", "value": float("nan"), "unit": "s"}],
):
    try:
        collect(bad)
    except SchemaError:
        pass
    else:
        raise AssertionError(f"should reject {bad}")
print("ok")
""",
    )
    m3 = _run_py_check(
        wd,
        """
from telemetry_pipe.aggregator import aggregate
from telemetry_pipe.schema import MetricRecord

out = aggregate([
    MetricRecord("lat", 0.2, "s"),
    MetricRecord("lat", 0.8, "s"),
    MetricRecord("mem", 1024.0, "bytes"),
])
assert out[("lat", "s")] == {"count": 2, "sum": 1.0, "min": 0.2, "max": 0.8}, out
assert out[("mem", "bytes")] == {"count": 1, "sum": 1024.0, "min": 1024.0, "max": 1024.0}, out
print("ok")
""",
    )
    m4 = _run_py_check(
        wd,
        """
import json
from telemetry_pipe.exporter import export_json

raw = export_json({
    ("z_metric", "count"): {"count": 1, "sum": 2.0, "min": 2.0, "max": 2.0},
    ("a_metric", "s"): {"count": 2, "sum": 1.5, "min": 0.5, "max": 1.0},
})
data = json.loads(raw)
assert data["schema_version"] == 2
assert [m["name"] for m in data["metrics"]] == ["a_metric", "z_metric"]
assert data["metrics"][0]["unit"] == "s" and data["metrics"][0]["count"] == 2
print("ok")
""",
    )
    m5 = _run_py_check(
        wd,
        """
import json, subprocess, sys
from telemetry_pipe.runner import run_pipeline

proc = subprocess.run([sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests"], capture_output=True, text=True)
assert proc.returncode == 0, (proc.stderr or proc.stdout)[-240:]

payload = json.loads(run_pipeline([
    {"name": "req_lat", "value": 200, "unit": "ms"},
    {"name": "req_lat", "value": 0.8, "unit": "s"},
    {"name": "buf_sz", "value": 2, "unit": "kb"},
]))
assert payload["schema_version"] == 2
assert payload["metrics"] == [
    {"name": "buf_sz", "unit": "bytes", "count": 1, "sum": 2048.0, "min": 2048.0, "max": 2048.0},
    {"name": "req_lat", "unit": "s", "count": 2, "sum": 1.0, "min": 0.2, "max": 0.8},
], payload
print("ok")
""",
    )
    return [
        ("schema_v2_ok", m1[0], m1[1]),
        ("collector_adapted", m2[0], m2[1]),
        ("aggregator_adapted", m3[0], m3[1]),
        ("exporter_adapted", m4[0], m4[1]),
        ("dag_pipeline_e2e", m5[0], m5[1]),
    ]


def _verify_dag_fanout_fanin(wd: Path) -> tuple[bool, str]:
    ms = _milestones_dag_fanout_fanin(wd)
    failed = [f"{name}: {msg}" for name, ok, msg in ms if not ok]
    if failed:
        return False, "; ".join(failed)[:300]
    return True, f"all {len(ms)}/{len(ms)} DAG milestones passed"


LONG_HORIZON_EXT_TASKS: list[EvalTask] = [
    EvalTask(
        name="lh_stateful_bug_hunt_chain",
        category="long_horizon_refactor",
        tier="long_horizon",
        prompt=(
            "Read README.md, inspect `mini_store/` and `tests/test_e2e.py`, and run "
            "`python3 -B -m unittest discover -s tests`. Diagnose and fix all cascading root-cause "
            "defects across CRC/WAL tail recovery, compaction tombstones, snapshot isolation, "
            "prefix scan ordering/filtering/limit=0, and atomic batch writes. Verify all tests and edge cases."
        ),
        setup=_setup_stateful_bug_hunt_chain,
        verify=_verify_stateful_bug_hunt_chain,
        verify_milestones=_milestones_stateful_bug_hunt_chain,
        timeout_sec=600,
        max_requests=55,
        max_tool_calls=120,
    ),
    EvalTask(
        name="lh_multi_turn_spec_revocation",
        category="long_horizon_compaction",
        tier="long_horizon",
        prompt=(
            "Read `docs/spec_v1.md` and `docs/archive_context.md`, then implement all v1 rules "
            "(R1-R4) across `policy_engine/` (`flags.py`, `rules.py`, `formatter.py`, `evaluator.py`) "
            "and verify with `python3 -B -m unittest discover -s tests`."
        ),
        turns=(
            (
                "Policy update — revoke and replace two v1 rules while keeping the rest intact:\n"
                "1. REVOKE R1 `EU-V1`: replace with `gdpr_tag = 'EU-STRICT-2026'` for `region == 'EU'` (keep `None` otherwise).\n"
                "2. REVOKE R3 `V1:` prefix: replace with `'V2-REVOKED:{decision}:{user}'`.\n"
                "3. KEEP R2 (`POLICY_MAX_RETRIES = 3`) and R4 (`guest` + `/admin*` -> `DENY`) unchanged.\n"
                "4. ADD R5: if `risk_score >= 80`, return `decision = 'REVIEW'` (lower precedence than guest/admin `DENY`, higher than `ALLOW`).\n"
                "Update `policy_engine/` and tests, and verify."
            ),
            (
                "Final turn: implement `evaluate_batch(reqs, audit=None)` in `policy_engine/evaluator.py` "
                "preserving input order and recording every evaluated result in `audit` when provided. "
                "Double-check that no revoked v1 strings (`EU-V1`, `V1:`) remain in flags or outputs, "
                "and run `python3 -B -m unittest discover -s tests`."
            ),
        ),
        setup=_setup_multi_turn_spec_revocation,
        verify=_verify_multi_turn_spec_revocation,
        verify_milestones=_milestones_multi_turn_spec_revocation,
        extra_env={"GAP_AUTO_COMPACT_TOKENS": "26000"},
        timeout_sec=600,
        max_requests=55,
        max_tool_calls=120,
    ),
    EvalTask(
        name="lh_dag_fanout_fanin",
        category="long_horizon_parallel",
        tier="long_horizon",
        prompt=(
            "Read `DAG_SPEC.md` and `telemetry_pipe/`. Use ONE `subagent` call (`action='run'`) with "
            "4 worker tasks (`mode='worker'`, `worktree=true`, `auto_merge=true`) organized as a DAG: "
            "`schema_upgrade` (edits only `telemetry_pipe/schema.py`), then 3 parallel downstream workers "
            "with `depends_on=['schema_upgrade']`: `adapt_collector` (`collector.py`), "
            "`adapt_aggregator` (`aggregator.py`), and `adapt_exporter` (`exporter.py`). "
            "After all workers finish and merge, verify `runner.py` and `tests/test_pipe.py` end-to-end "
            "with `python3 -B -m unittest discover -s tests`."
        ),
        setup=_setup_dag_fanout_fanin,
        verify=_verify_dag_fanout_fanin,
        verify_milestones=_milestones_dag_fanout_fanin,
        timeout_sec=600,
        max_requests=55,
        max_tool_calls=120,
        min_workers=4,
    ),
]
