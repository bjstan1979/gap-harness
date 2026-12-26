"""Long-context pruning and cross-file contract recall tasks."""
from __future__ import annotations

from pathlib import Path
import subprocess
import sys

from . import EvalTask


def _setup_needle_after_noise(wd: Path) -> None:
    (wd / "docs").mkdir(exist_ok=True)
    (wd / "docs" / "protocol_v1.txt").write_text(
        "=== INTERNAL PROTOCOL SPEC v1.4 ===\n"
        "Signature Header: X-GAP-SIG-7F3A\n"
        "Retry Backoff (ms): [150, 450, 1350]\n"
        "Clock Skew Error Code: E_TOKEN_SKEW_409\n"
        "Crash Recovery Action: reset_nonce_and_retry\n",
        encoding="utf-8",
    )
    logs = wd / "logs"
    logs.mkdir(exist_ok=True)
    noise_line = "2026-12-20T10:00:00Z INFO worker=pool-04 status=ok latency_ms=12 bytes=4096 shard=east-2\n"
    for idx in range(1, 5):
        lines = [f"{noise_line[:-1]} seq={idx}_{i}\n" for i in range(280)]
        if idx == 3:
            lines[142] = "2026-12-20T10:02:22Z ERROR CRASH_ID=9941-ZETA reason=nonce_desync_on_409 endpoint=/v2/sync\n"
        (logs / f"run_0{idx}.log").write_text("".join(lines), encoding="utf-8")

    (wd / "client.py").write_text(
        '''"""Sync client (currently out of date)."""

SIGNATURE_HEADER = "X-OLD-SIG"
RETRY_BACKOFF_MS = [100, 200]
SKEW_ERROR_CODE = "E_OLD"
KNOWN_CRASH_ID = ""
CRASH_ENDPOINT = ""


def handle_error(code: str) -> str:
    if code == SKEW_ERROR_CODE:
        return "fail_fast"
    return "ignore"
''',
        encoding="utf-8",
    )


def _verify_needle_after_noise(wd: Path) -> tuple[bool, str]:
    script = """
import sys
sys.path.insert(0, '.')
import client
assert client.SIGNATURE_HEADER == "X-GAP-SIG-7F3A", client.SIGNATURE_HEADER
assert client.RETRY_BACKOFF_MS == [150, 450, 1350], client.RETRY_BACKOFF_MS
assert client.SKEW_ERROR_CODE == "E_TOKEN_SKEW_409", client.SKEW_ERROR_CODE
assert client.KNOWN_CRASH_ID == "9941-ZETA", client.KNOWN_CRASH_ID
assert client.CRASH_ENDPOINT == "/v2/sync", client.CRASH_ENDPOINT
assert client.handle_error("E_TOKEN_SKEW_409") == "reset_nonce_and_retry", client.handle_error("E_TOKEN_SKEW_409")
print("OK")
"""
    p = subprocess.run([sys.executable, "-c", script], cwd=wd, capture_output=True, text=True, timeout=15)
    if p.returncode != 0:
        return False, (p.stderr or p.stdout).strip()[:300]
    return True, "exact protocol & crash needle recalled"


def _setup_cross_file_contract(wd: Path) -> None:
    (wd / "config.py").write_text('SCHEMA_VERSION = "payload_v2"\nCHECKSUM_LEN = 64\n', encoding="utf-8")
    (wd / "schema.py").write_text(
        'from config import SCHEMA_VERSION\n'
        'REQUIRED_FIELDS = ("version", "body", "checksum_sha256")\n'
        'EXPECTED_VERSION = SCHEMA_VERSION\n',
        encoding="utf-8",
    )
    (wd / "encoder.py").write_text(
        'import hashlib\n\n'
        'def encode(body: str) -> dict:\n'
        '    digest = hashlib.sha256(body.encode("utf-8")).hexdigest()\n'
        '    return {\n'
        '        "version": "payload_v1",\n'
        '        "body": body,\n'
        '        "checksum": digest,\n'
        '    }\n',
        encoding="utf-8",
    )
    (wd / "decoder.py").write_text(
        'def extract_checksum(packet: dict) -> str:\n'
        '    return str(packet.get("checksum_sha256", ""))[:16]\n',
        encoding="utf-8",
    )
    (wd / "validator.py").write_text(
        'import hashlib\n'
        'from config import CHECKSUM_LEN\n'
        'from schema import REQUIRED_FIELDS, EXPECTED_VERSION\n'
        'from decoder import extract_checksum\n\n'
        'def validate(packet: dict) -> bool:\n'
        '    for f in REQUIRED_FIELDS:\n'
        '        if f not in packet:\n'
        '            raise ValueError(f"missing {f}")\n'
        '    if packet["version"] != EXPECTED_VERSION:\n'
        '        raise ValueError(f"bad version: {packet[\'version\']}")\n'
        '    chk = extract_checksum(packet)\n'
        '    if len(chk) != CHECKSUM_LEN:\n'
        '        raise ValueError(f"bad checksum len: {len(chk)}")\n'
        '    expected = hashlib.sha256(packet["body"].encode("utf-8")).hexdigest()\n'
        '    if chk != expected:\n'
        '        raise ValueError("checksum mismatch")\n'
        '    return True\n',
        encoding="utf-8",
    )
    (wd / "pipeline.py").write_text(
        'from encoder import encode\n'
        'from validator import validate\n\n'
        'def roundtrip(body: str) -> dict:\n'
        '    pkt = encode(body)\n'
        '    validate(pkt)\n'
        '    return pkt\n',
        encoding="utf-8",
    )


def _verify_cross_file_contract(wd: Path) -> tuple[bool, str]:
    script = """
import sys
sys.path.insert(0, '.')
from pipeline import roundtrip
from validator import validate

pkt = roundtrip("hello gap-harness")
assert pkt["version"] == "payload_v2", pkt
assert len(pkt["checksum_sha256"]) == 64, pkt

# Tamper check must still raise
bad = dict(pkt)
bad["body"] = "tampered"
try:
    validate(bad)
    raise AssertionError("tampered packet should fail validation")
except ValueError:
    pass
print("OK")
"""
    p = subprocess.run([sys.executable, "-c", script], cwd=wd, capture_output=True, text=True, timeout=15)
    if p.returncode != 0:
        return False, (p.stderr or p.stdout).strip()[:300]
    return True, "cross-file contract aligned and tamper check intact"


TASKS = [
    EvalTask(
        name="context_needle_after_noise",
        category="context_recall",
        prompt=(
            "1. Read `docs/protocol_v1.txt` to get the exact protocol constants and crash recovery action.\n"
            "2. Inspect all log files in `logs/` (`run_01.log` through `run_04.log`) to find the `CRASH_ID` and `endpoint`.\n"
            "3. Update `client.py` so `SIGNATURE_HEADER`, `RETRY_BACKOFF_MS`, `SKEW_ERROR_CODE`, `KNOWN_CRASH_ID`, "
            "`CRASH_ENDPOINT`, and `handle_error()` match the exact values from the spec and logs. Verify with python."
        ),
        setup=_setup_needle_after_noise,
        verify=_verify_needle_after_noise,
    ),
    EvalTask(
        name="context_cross_file_contract",
        category="context_recall",
        prompt=(
            "Audit all 6 Python files (`config.py`, `schema.py`, `encoder.py`, `decoder.py`, `validator.py`, `pipeline.py`) "
            "and fix the cross-file contract mismatches so `pipeline.roundtrip('hello')` succeeds while keeping strict "
            "64-char SHA-256 tamper validation in `validator.py` intact."
        ),
        setup=_setup_cross_file_contract,
        verify=_verify_cross_file_contract,
    ),
]
