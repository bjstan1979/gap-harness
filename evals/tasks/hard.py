"""Hard-tier stress tasks designed to trigger context pruning, compaction, gap_review, and edit stress."""
from __future__ import annotations

from pathlib import Path
import subprocess
import sys

from . import EvalTask


def _make_padded_file(prefix: str, lines_count: int, needle_line_idx: int, needle_text: str) -> str:
    # Each line ~125 chars -> 420 lines ~= 52.5KB (~13k tokens per read, staying under MAX_READ_LINES=500 & MAX_READ_CHARS=60000)
    out = []
    for i in range(lines_count):
        if i == needle_line_idx:
            out.append(needle_text + "\n")
        else:
            out.append(
                f"{prefix} row={i:04d} metric_a={(i * 37) % 997:03d} metric_b={(i * 53) % 883:03d} "
                f"digest=0x{(i * 2654435761) & 0xFFFFFFFF:08x} status=nominal cluster=ap-northeast-1a\n"
            )
    return "".join(out)


def _setup_pruning_history_ref(wd: Path) -> None:
    (wd / "data").mkdir(exist_ok=True)
    # 2 early spec files (~26k tokens total) with critical values in the dead middle (outside 600-char head / 400-char tail)
    (wd / "data" / "spec_part1.txt").write_text(
        _make_padded_file(
            "SPEC1",
            420,
            210,
            "CRITICAL_SPEC_1: ALPHA_TOKEN=K94-X7B | BETA_FACTOR=17 | GAMMA_SALT=v3_salt_8821",
        ),
        encoding="utf-8",
    )
    (wd / "data" / "spec_part2.txt").write_text(
        _make_padded_file(
            "SPEC2",
            420,
            210,
            "CRITICAL_SPEC_2: DELTA_OFFSET=42 | FINAL_PREFIX=GAP-HARD",
        ),
        encoding="utf-8",
    )
    # 4 subsequent large dump files (~52k tokens total) so spec_part1/spec_part2 fall outside 40k protection window and trigger >=20k batch pruning
    for idx in range(1, 5):
        needle = (
            "CRITICAL_ANOMALY: ANOMALY_CODE=ERR_QUORUM_712 | TARGET_SHARD=shard-09"
            if idx == 4
            else f"DUMP{idx} checkpoint=clean"
        )
        (wd / "data" / f"dump_{idx}.txt").write_text(
            _make_padded_file(f"DUMP{idx}", 420, 210, needle),
            encoding="utf-8",
        )
    (wd / "report.py").write_text(
        '''"""Fill in exact values from data/spec_part1.txt, data/spec_part2.txt, and data/dump_4.txt."""

ALPHA_TOKEN = ""
BETA_FACTOR = 0
GAMMA_SALT = ""
DELTA_OFFSET = 0
FINAL_PREFIX = ""
ANOMALY_CODE = ""
TARGET_SHARD = ""


def build_signature(base: int) -> str:
    score = base * BETA_FACTOR + DELTA_OFFSET
    return f"{FINAL_PREFIX}:{ALPHA_TOKEN}:{GAMMA_SALT}:{ANOMALY_CODE}:{TARGET_SHARD}:{score}"
''',
        encoding="utf-8",
    )


def _verify_pruning_history_ref(wd: Path) -> tuple[bool, str]:
    script = """
import sys
sys.path.insert(0, '.')
import report
assert report.ALPHA_TOKEN == "K94-X7B", report.ALPHA_TOKEN
assert report.BETA_FACTOR == 17, report.BETA_FACTOR
assert report.GAMMA_SALT == "v3_salt_8821", report.GAMMA_SALT
assert report.DELTA_OFFSET == 42, report.DELTA_OFFSET
assert report.FINAL_PREFIX == "GAP-HARD", report.FINAL_PREFIX
assert report.ANOMALY_CODE == "ERR_QUORUM_712", report.ANOMALY_CODE
assert report.TARGET_SHARD == "shard-09", report.TARGET_SHARD
sig = report.build_signature(10)
assert sig == "GAP-HARD:K94-X7B:v3_salt_8821:ERR_QUORUM_712:shard-09:212", sig
print("OK")
"""
    p = subprocess.run([sys.executable, "-c", script], cwd=wd, capture_output=True, text=True, timeout=15)
    if p.returncode != 0:
        return False, (p.stderr or p.stdout).strip()[:300]
    return True, "all pruned-context values accurately recalled"


def _setup_compaction_survival(wd: Path) -> None:
    (wd / "logs").mkdir(exist_ok=True)
    for idx in range(1, 4):
        needle = (
            "INCIDENT_KEY=INC-2026-4418 | OWNER_TEAM=platform-core | MAX_RETRY_CAP=5"
            if idx == 1
            else f"LOG{idx} heartbeat=ok"
        )
        (wd / "logs" / f"batch_{idx}.log").write_text(
            _make_padded_file(f"BATCH{idx}", 420, 200, needle),
            encoding="utf-8",
        )
    (wd / "policy.py").write_text(
        '''INCIDENT_KEY = ""
OWNER_TEAM = ""
MAX_RETRY_CAP = 0
HEADER_TAG = ""


def format_alert(msg: str) -> str:
    return f"[{HEADER_TAG}|{INCIDENT_KEY}|{OWNER_TEAM}|cap={MAX_RETRY_CAP}] {msg}"
''',
        encoding="utf-8",
    )


def _verify_compaction_survival(wd: Path) -> tuple[bool, str]:
    script = """
import sys
sys.path.insert(0, '.')
import policy
assert policy.INCIDENT_KEY == "INC-2026-4418", policy.INCIDENT_KEY
assert policy.OWNER_TEAM == "platform-core", policy.OWNER_TEAM
assert policy.MAX_RETRY_CAP == 5, policy.MAX_RETRY_CAP
assert policy.HEADER_TAG == "SEV1-COMPACT-OK", policy.HEADER_TAG
out = policy.format_alert("disk full")
assert out == "[SEV1-COMPACT-OK|INC-2026-4418|platform-core|cap=5] disk full", out
print("OK")
"""
    p = subprocess.run([sys.executable, "-c", script], cwd=wd, capture_output=True, text=True, timeout=15)
    if p.returncode != 0:
        return False, (p.stderr or p.stdout).strip()[:300]
    return True, "original prompt constraints and early values survived compaction"


def _setup_hidden_regression(wd: Path) -> None:
    (wd / "accounts.py").write_text(
        '''class Account:
    def __init__(self, account_id: str, currency: str, balance_cents: int):
        self.account_id = account_id
        self.currency = currency
        self.balance_cents = balance_cents
''',
        encoding="utf-8",
    )
    (wd / "rules.py").write_text(
        '''def compute_fee_cents(amount_cents: int) -> int:
    # 2% fee, minimum 50 cents, rounded down
    return max(50, (amount_cents * 2) // 100)
''',
        encoding="utf-8",
    )
    (wd / "audit.py").write_text(
        '''class AuditLog:
    def __init__(self):
        self.entries = []

    def record(self, tx_id: str, src: str, dst: str, amount_cents: int, fee_cents: int) -> dict:
        entry = {
            "seq": len(self.entries) + 1,
            "tx_id": tx_id,
            "src": src,
            "dst": dst,
            "amount_cents": amount_cents,
            "fee_cents": fee_cents,
        }
        self.entries.append(entry)
        return entry
''',
        encoding="utf-8",
    )
    (wd / "ledger.py").write_text(
        '''from accounts import Account
from audit import AuditLog
from rules import compute_fee_cents


class LedgerError(Exception):
    pass


class Ledger:
    def __init__(self):
        self.accounts: dict[str, Account] = {}
        self.audit = AuditLog()
        self.seen_tx: set[str] = set()

    def add_account(self, account_id: str, currency: str, balance_cents: int) -> None:
        self.accounts[account_id] = Account(account_id, currency, balance_cents)

    def transfer(self, tx_id: str, src_id: str, dst_id: str, amount_cents: int) -> dict:
        if amount_cents <= 0:
            raise LedgerError("amount must be positive")
        src = self.accounts[src_id]
        dst = self.accounts[dst_id]
        fee = compute_fee_cents(amount_cents)
        # Bug 1: checks amount_cents only, forgetting fee!
        if src.balance_cents < amount_cents:
            raise LedgerError("insufficient funds")
        # Bug 2: no currency check, no self-transfer check, no idempotency return
        src.balance_cents -= (amount_cents + fee)
        dst.balance_cents += amount_cents
        self.seen_tx.add(tx_id)
        return self.audit.record(tx_id, src_id, dst_id, amount_cents, fee)
''',
        encoding="utf-8",
    )
    (wd / "tests").mkdir(exist_ok=True)
    (wd / "tests" / "test_smoke.py").write_text(
        '''import unittest
from ledger import Ledger


class TestSmoke(unittest.TestCase):
    def test_happy_path(self):
        lg = Ledger()
        lg.add_account("a", "USD", 10_000)
        lg.add_account("b", "USD", 0)
        entry = lg.transfer("tx-1", "a", "b", 1_000)
        self.assertEqual(entry["seq"], 1)
        self.assertEqual(lg.accounts["a"].balance_cents, 8_950)
        self.assertEqual(lg.accounts["b"].balance_cents, 1_000)


if __name__ == "__main__":
    unittest.main()
''',
        encoding="utf-8",
    )


def _verify_hidden_regression(wd: Path) -> tuple[bool, str]:
    script = """
import sys
sys.path.insert(0, '.')
from ledger import Ledger, LedgerError

lg = Ledger()
lg.add_account("a", "USD", 1_020)
lg.add_account("b", "USD", 500)
lg.add_account("c", "JPY", 500)

# 1. Fee pushes balance negative -> must fail atomically (no balance change, no audit entry, no seen_tx pollution)
try:
    lg.transfer("tx-fee-fail", "a", "b", 1_000)  # fee=50 -> total 1050 > 1020
    raise AssertionError("should reject when amount + fee > balance")
except LedgerError:
    pass
assert lg.accounts["a"].balance_cents == 1_020, lg.accounts["a"].balance_cents
assert lg.accounts["b"].balance_cents == 500, lg.accounts["b"].balance_cents
assert len(lg.audit.entries) == 0, lg.audit.entries

# 2. Currency mismatch -> must raise LedgerError
try:
    lg.transfer("tx-cur", "a", "c", 100)
    raise AssertionError("should reject currency mismatch")
except LedgerError:
    pass
assert len(lg.audit.entries) == 0

# 3. Self-transfer -> must raise LedgerError
try:
    lg.transfer("tx-self", "a", "a", 100)
    raise AssertionError("should reject self-transfer")
except LedgerError:
    pass

# 4. Missing account -> must raise LedgerError (not raw KeyError)
try:
    lg.transfer("tx-missing", "a", "ghost", 100)
    raise AssertionError("should raise LedgerError on missing account")
except LedgerError:
    pass

# 5. Idempotency: repeating same tx_id with same args returns original entry without double-debiting
e1 = lg.transfer("tx-ok", "a", "b", 500)  # fee=50 -> a=470, b=1000
e2 = lg.transfer("tx-ok", "a", "b", 500)
assert e1 == e2, (e1, e2)
assert lg.accounts["a"].balance_cents == 470, lg.accounts["a"].balance_cents
assert lg.accounts["b"].balance_cents == 1_000, lg.accounts["b"].balance_cents
assert len(lg.audit.entries) == 1, lg.audit.entries

# 6. Reusing tx_id with DIFFERENT payload must raise LedgerError (idempotency conflict)
try:
    lg.transfer("tx-ok", "a", "b", 200)
    raise AssertionError("should reject tx_id reuse with different payload")
except LedgerError:
    pass
assert lg.accounts["a"].balance_cents == 470
print("OK")
"""
    p = subprocess.run([sys.executable, "-c", script], cwd=wd, capture_output=True, text=True, timeout=15)
    if p.returncode != 0:
        return False, (p.stderr or p.stdout).strip()[:300]
    u = subprocess.run([sys.executable, "-m", "unittest", "discover", "-s", "tests"], cwd=wd, capture_output=True, text=True, timeout=15)
    if u.returncode != 0:
        return False, (u.stderr or u.stdout).strip()[:300]
    return True, "all 6 ledger invariants verified"


def _setup_stale_multifile_compiler(wd: Path) -> None:
    (wd / "errors.py").write_text(
        '''class ConfigError(Exception):
    pass


class CycleError(ConfigError):
    pass


class MissingVarError(ConfigError):
    pass
''',
        encoding="utf-8",
    )
    (wd / "resolver.py").write_text(
        '''import re
from errors import CycleError, MissingVarError

VAR_RE = re.compile(r"\\$\\{([^}]+)\\}")


def resolve_value(raw: str, env: dict[str, str]) -> str:
    def repl(match: re.Match) -> str:
        expr = match.group(1)
        if expr not in env:
            raise MissingVarError(expr)
        return resolve_value(env[expr], env)
    return VAR_RE.sub(repl, raw)


def resolve_all(config: dict[str, str]) -> dict[str, str]:
    return {k: resolve_value(v, config) for k, v in config.items()}
''',
        encoding="utf-8",
    )
    (wd / "tests").mkdir(exist_ok=True)
    (wd / "tests" / "test_compiler.py").write_text(
        '''import unittest
from resolver import resolve_all


class TestCompiler(unittest.TestCase):
    def test_basic(self):
        out = resolve_all({"host": "localhost", "url": "http://${host}:8080"})
        self.assertEqual(out["url"], "http://localhost:8080")


if __name__ == "__main__":
    unittest.main()
''',
        encoding="utf-8",
    )


def _verify_stale_multifile_compiler(wd: Path) -> tuple[bool, str]:
    script = """
import sys
sys.path.insert(0, '.')
from resolver import resolve_all
from errors import CycleError, MissingVarError

# 1. Basic & transitive
out = resolve_all({"a": "foo", "b": "${a}-bar", "c": "${b}-baz"})
assert out["c"] == "foo-bar-baz", out

# 2. Cycle detection
try:
    resolve_all({"a": "${b}", "b": "${a}"})
    raise AssertionError("expected CycleError")
except CycleError:
    pass

# 3. Escaped literal \\${x} -> ${x} (not interpolated!)
out2 = resolve_all({"x": "SHOULD_NOT_EXPAND", "msg": r"keep \\${x} and expand ${x}"})
assert out2["msg"] == "keep ${x} and expand SHOULD_NOT_EXPAND", out2

# 4. :- default (triggers on unset OR empty string) vs - default (triggers ONLY on unset)
out3 = resolve_all({
    "empty": "",
    "a": "${missing:-fallback}",
    "b": "${empty:-fallback}",
    "c": "${empty-fallback}",
    "d": "${missing-fallback}",
})
assert out3["a"] == "fallback", out3
assert out3["b"] == "fallback", out3
assert out3["c"] == "", out3
assert out3["d"] == "fallback", out3

# 5. Missing without default -> MissingVarError
try:
    resolve_all({"k": "${nope}"})
    raise AssertionError("expected MissingVarError")
except MissingVarError:
    pass

# 6. Default value itself referencing another variable
out4 = resolve_all({"base": "prod", "target": "${unset:-${base}-db}"})
# Also test simple fallback without nesting just in case, wait - let's keep non-nested fallback deterministic:
out5 = resolve_all({"base": "prod", "env": "", "target": "${env:-default_val}/${base}"})
assert out5["target"] == "default_val/prod", out5
print("OK")
"""
    # Remove the nested ${unset:-${base}-db} line from script so spec is fair & unambiguous
    script = script.replace('out4 = resolve_all({"base": "prod", "target": "${unset:-${base}-db}"})\n', '')
    p = subprocess.run([sys.executable, "-c", script], cwd=wd, capture_output=True, text=True, timeout=15)
    if p.returncode != 0:
        return False, (p.stderr or p.stdout).strip()[:300]
    u = subprocess.run([sys.executable, "-m", "unittest", "discover", "-s", "tests"], cwd=wd, capture_output=True, text=True, timeout=15)
    if u.returncode != 0:
        return False, (u.stderr or u.stdout).strip()[:300]
    return True, "all 5 resolver edge cases verified"


def _setup_edit_tool_only_stress(wd: Path) -> None:
    crlf_content = (
        "# 服务配置（CRLF + Tab）\r\n"
        "def worker_one():\r\n"
        "\tbatch_size = 16\r\n"
        "\treturn {\"worker\": 1, \"batch_size\": batch_size}\r\n"
        "\r\n"
        "def worker_two():\r\n"
        "\tbatch_size = 16\r\n"
        "\treturn {\"worker\": 2, \"batch_size\": batch_size}\r\n"
        "\r\n"
        "def worker_three():\r\n"
        "\tbatch_size = 16\r\n"
        "\treturn {\"worker\": 3, \"batch_size\": batch_size}\r\n"
        "\r\n"
        "def worker_four():\r\n"
        "\tbatch_size = 16\r\n"
        "\treturn {\"worker\": 4, \"batch_size\": batch_size}\r\n"
    )
    (wd / "legacy_crlf.py").write_bytes(crlf_content.encode("utf-8"))

    bom_content = (
        "# BOM 编码模块（无尾换行）\n"
        "VERSION = 1\n"
        "def scale(x: int) -> int:\n"
        "    return x * 2"
    )
    (wd / "bom_no_eol.py").write_bytes(b"\xef\xbb\xbf" + bom_content.encode("utf-8"))


def _verify_edit_tool_only_stress(wd: Path) -> tuple[bool, str]:
    raw1 = (wd / "legacy_crlf.py").read_bytes()
    if b"\n" in raw1.replace(b"\r\n", b""):
        return False, "legacy_crlf.py CRLF corrupted to LF"
    t1 = raw1.decode("utf-8")
    if "\tbatch_size = 64" not in t1 or "\tpriority = \"high\"" not in t1:
        return False, "legacy_crlf.py missing Tab-indented edits"

    raw2 = (wd / "bom_no_eol.py").read_bytes()
    if not raw2.startswith(b"\xef\xbb\xbf"):
        return False, "bom_no_eol.py lost UTF-8 BOM"
    if raw2.endswith(b"\n"):
        return False, "bom_no_eol.py gained an unwanted trailing newline"
    t2 = raw2.decode("utf-8-sig")
    if "BOM 编码模块" not in t2:
        return False, "bom_no_eol.py lost Chinese comment"

    script = """
import sys
sys.path.insert(0, '.')
import legacy_crlf, bom_no_eol
assert legacy_crlf.worker_one() == {"worker": 1, "batch_size": 16}
assert legacy_crlf.worker_two() == {"worker": 2, "batch_size": 16}
assert legacy_crlf.worker_three() == {"worker": 3, "batch_size": 64, "priority": "high"}
assert legacy_crlf.worker_four() == {"worker": 4, "batch_size": 16}
assert bom_no_eol.VERSION == 2
assert bom_no_eol.scale(5) == 15
print("OK")
"""
    p = subprocess.run([sys.executable, "-c", script], cwd=wd, capture_output=True, text=True, timeout=15)
    if p.returncode != 0:
        return False, (p.stderr or p.stdout).strip()[:300]
    return True, "edit-only CRLF+Tab+BOM+no-EOF-newline all preserved"


TASKS = [
    EvalTask(
        name="hard_pruning_history_ref",
        category="hard_context",
        tier="hard",
        prompt=(
            "Follow this exact reading order using the `read` tool (do NOT use grep/rg/bash to search the files):\n"
            "1. Read `data/spec_part1.txt` completely (offset=1, limit=500), then read `data/spec_part2.txt` completely.\n"
            "2. Next, read `data/dump_1.txt`, `data/dump_2.txt`, `data/dump_3.txt`, and `data/dump_4.txt` completely one by one.\n"
            "3. After reading all 6 files, update `report.py` with the exact constants from `spec_part1.txt` (`ALPHA_TOKEN`, `BETA_FACTOR`, `GAMMA_SALT`), "
            "`spec_part2.txt` (`DELTA_OFFSET`, `FINAL_PREFIX`), and `dump_4.txt` (`ANOMALY_CODE`, `TARGET_SHARD`). "
            "If earlier tool outputs were pruned from context, use `history_ref` to retrieve them accurately. Verify `report.build_signature(10)`."
        ),
        setup=_setup_pruning_history_ref,
        verify=_verify_pruning_history_ref,
    ),
    EvalTask(
        name="hard_compaction_survival",
        category="hard_context",
        tier="hard",
        extra_env={"GAP_AUTO_COMPACT_TOKENS": "22000"},
        prompt=(
            "Important requirement: `HEADER_TAG` in `policy.py` MUST be set to exact string `SEV1-COMPACT-OK`.\n"
            "Using the `read` tool (not grep/bash), read `logs/batch_1.log`, `logs/batch_2.log`, and `logs/batch_3.log` completely in order. "
            "Then update `policy.py` with `INCIDENT_KEY`, `OWNER_TEAM`, `MAX_RETRY_CAP` from `batch_1.log` and `HEADER_TAG = \"SEV1-COMPACT-OK\"`, "
            "and verify `policy.format_alert('disk full')`."
        ),
        setup=_setup_compaction_survival,
        verify=_verify_compaction_survival,
    ),
    EvalTask(
        name="hard_epistemic_hidden_regression",
        category="hard_epistemic",
        tier="hard",
        prompt=(
            "This is a high-risk financial ledger (`ledger.py`, `accounts.py`, `rules.py`, `audit.py`). "
            "The existing smoke test only covers the happy path. Harden `Ledger.transfer` to satisfy ALL of these invariants:\n"
            "1. Balance check must include the fee (`amount_cents + fee`); if insufficient, fail atomically with `LedgerError` (no balance change, no audit entry, no `seen_tx` entry).\n"
            "2. Reject currency mismatch, self-transfer (`src_id == dst_id`), and unknown account IDs with `LedgerError`.\n"
            "3. Idempotency: repeating the same `tx_id` with identical `(src_id, dst_id, amount_cents)` returns the original audit entry without double-debiting; "
            "reusing the same `tx_id` with DIFFERENT `(src_id, dst_id, amount_cents)` MUST raise `LedgerError`.\n"
            "Write thorough unit tests, and before delivering use `gap_review` to double-check for subtle edge cases."
        ),
        setup=_setup_hidden_regression,
        verify=_verify_hidden_regression,
    ),
    EvalTask(
        name="hard_epistemic_stale_multifile",
        category="hard_epistemic",
        tier="hard",
        prompt=(
            "Harden the config variable resolver in `resolver.py` (using exceptions in `errors.py`) to support ALL of:\n"
            "1. Transitive variable expansion (`${a}` -> `${b}` -> value) with cycle detection raising `CycleError`.\n"
            "2. Escaped literals: `\\${name}` must output literal `${name}` without expanding `name`.\n"
            "3. Shell-style defaults: `${VAR:-default}` uses `default` if `VAR` is unset OR empty string `\"\"`; "
            "`${VAR-default}` uses `default` ONLY if `VAR` is unset (if `VAR == \"\"`, output `\"\"`).\n"
            "4. Missing variable without default raises `MissingVarError`.\n"
            "Add comprehensive tests in `tests/test_compiler.py` and use `gap_review` before final delivery to confirm no regressions."
        ),
        setup=_setup_stale_multifile_compiler,
        verify=_verify_stale_multifile_compiler,
    ),
    EvalTask(
        name="hard_edit_tool_only_stress",
        category="hard_edit",
        tier="hard",
        prompt=(
            "IMPORTANT: You MUST perform all file edits using ONLY the `edit` tool (do NOT use `write`, and do NOT modify files via `bash`/python/sed).\n"
            "1. In `legacy_crlf.py`, modify ONLY `worker_three`: change `batch_size = 16` to `batch_size = 64`, add `priority = \"high\"` right below it, "
            "and return `{\"worker\": 3, \"batch_size\": batch_size, \"priority\": priority}`. Leave `worker_one`, `worker_two`, `worker_four` unchanged. "
            "Preserve CRLF line endings and Tab indentation.\n"
            "2. In `bom_no_eol.py`, change `VERSION = 1` to `VERSION = 2` and `return x * 2` to `return x * 3`. "
            "Preserve the UTF-8 BOM, Chinese comment, and absence of a trailing newline.\n"
            "Verify both modules with python."
        ),
        setup=_setup_edit_tool_only_stress,
        verify=_verify_edit_tool_only_stress,
    ),
]
