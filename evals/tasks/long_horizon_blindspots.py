"""Additional Tier 2 Long-Horizon tasks (part 3 — 5 harness blind spots).

7.  lh_multi_compaction_chain: 2-3 consecutive compactions with cross-phase invariant retention.
8.  lh_interrupt_session_recovery: Mid-flight SIGTERM interrupt + `--session --recover` continuation.
9.  lh_bg_daemon_debug: `bg_task` local HTTP daemon start, probe, log inspection, fix, restart, clean stop.
10. lh_rust_workspace_refactor: 3-crate zero-dep Rust workspace refactor (`repo_map` + LSP `[verify]` + `cargo test`).
11. lh_evidence_gate_trap: Fake-green smoke tests, stale report decoy, fail-open security bugs (`GapGate`).
"""
from __future__ import annotations

import os
from pathlib import Path
import subprocess
import sys
import tempfile

from . import EvalTask


def _run_py_check(wd: Path, script: str, timeout: int = 20) -> tuple[bool, str]:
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


def _cargo_env() -> dict[str, str]:
    env = os.environ.copy()
    real_home = Path.home()
    rustup_dir = real_home / ".rustup"
    cargo_dir = real_home / ".cargo"
    cargo_bin = cargo_dir / "bin"
    if "RUSTUP_HOME" not in env and rustup_dir.is_dir():
        env["RUSTUP_HOME"] = str(rustup_dir)
    if "CARGO_HOME" not in env and cargo_dir.is_dir():
        env["CARGO_HOME"] = str(cargo_dir)
    if cargo_bin.is_dir():
        cur_path = env.get("PATH", "")
        parts = cur_path.split(os.pathsep) if cur_path else []
        if str(cargo_bin) not in parts:
            env["PATH"] = f"{cargo_bin}{os.pathsep}{cur_path}" if cur_path else str(cargo_bin)
    return env


def _run_cargo(wd: Path, args: list[str], env: dict[str, str] | None = None, timeout: int = 60) -> tuple[bool, str]:
    try:
        proc = subprocess.run(
            ["cargo", *args],
            cwd=wd,
            env=env or _cargo_env(),
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except FileNotFoundError:
        return False, "cargo not found on PATH"
    except subprocess.TimeoutExpired:
        return False, f"cargo {' '.join(args)} timed out"
    if proc.returncode != 0:
        lines = (proc.stderr or proc.stdout).strip().splitlines()
        tail = " | ".join(lines[-5:]) if lines else f"exit={proc.returncode}"
        return False, tail[:280]
    return True, "ok"


# =============================================================================
# Task 7: lh_multi_compaction_chain (3-turn, 9 RFC docs -> 2-3 compactions)
# =============================================================================

def _rfc_section(doc_num: int, title: str, module: str, summary: str, contract_bullets: list[str], matrix_rows: list[tuple[str, str, str]], *, label: str | None = None) -> str:
    """Build a realistic, information-dense engineering RFC document (~22.5KB / ~5.6k est tokens).

    Sized to stay under gap-harness's 24,000-char single-read cap so every `read`
    call returns the complete document without truncation.
    """
    tag = label or f"RFC-{doc_num:02d}"
    lines = [
        f"# {tag}: {title}",
        "",
        f"**Target Module**: `clearinghouse/{module}`",
        "**Status**: Mandatory Production Contract (2026-Q4)",
        "",
        "## 1. Operational Background & Incident Context",
        summary,
        "",
        "## 2. Mandatory Contract (Authoritative — Read Before Implementing)",
    ]
    for idx, item in enumerate(contract_bullets, 1):
        lines.append(f"{idx}. {item}")
    lines.extend([
        "",
        "## 3. Compliance & Edge-Case Verification Matrix",
        "| Case ID | Input / Scenario | Required Outcome |",
        "|---|---|---|",
    ])
    for cid, scenario, outcome in matrix_rows:
        lines.append(f"| `{cid}` | {scenario} | {outcome} |")
    lines.extend([
        "",
        "## 4. Failure Modes & Mitigations",
        "| Incident ID | Observed Failure Mode | Root Cause | Mandatory Mitigation |",
        "|---|---|---|---|",
    ])
    for fm in range(1, 17):
        lines.append(
            f"| `FM-{tag}-{fm:02d}` | Batch drift on partition #{fm:02d} during `{module}` replay window | "
            f"Unbounded rounding, missing UTC day boundary, or state guard omission on clearinghouse partition #{fm:02d} | "
            f"Enforce exact {tag} integer-cent / Decimal contract and fail-closed ValueError code |"
        )
    lines.extend([
        "",
        "## 5. Historical Change Log & Cross-Team Review Comments",
    ])
    for rev in range(1, 41):
        lines.append(
            f"- Rev 0.{rev:02d} (clearing-ops review #{doc_num * 100 + rev}): Verified compatibility of `{module}` "
            f"with downstream settlement batch checksums, ledger replay determinism, and idempotent retry semantics "
            f"under peak batch windows (shard={rev % 16:02d}, p99={18 + (rev % 21)}ms, zero floating-point drift "
            f"across 10k-row reconciliation runs; cross-checked against RFC-01 `FEE_MIN_CENTS=35`, RFC-03 UTC day "
            f"bucketing, and RFC-09 SHA-256 chain verification)."
        )
    lines.extend([
        "",
        "## 6. Operational Runbook Notes",
        "- All monetary quantities are integer minor units (cents) unless explicitly noted as `Decimal` FX rates.",
        "- Every error raised across modules must include the exact symbolic code defined in its RFC.",
        "- Do not rely on implicit local timezone; timestamps are Unix epoch seconds in UTC.",
        "- Downstream settlement and audit modules depend on exact field names and ordering specified here.",
    ])
    return "\n".join(lines) + "\n"


def _build_multi_compaction_files() -> dict[str, str]:
    docs = {
        "docs/01_ledger_invariants.md": _rfc_section(
            1,
            "Core Ledger Invariants & Error Codes",
            "fees.py / limits.py",
            (
                "Following two Q3 reconciliation incidents where negative amounts silently credited merchant "
                "balances, all clearinghouse entrypoints must enforce strict integer-cent accounting and "
                "standardized error codes exported from `clearinghouse.fees`."
            ),
            [
                "Export `ERR_FEE_NEGATIVE = 'ERR_FEE_NEGATIVE'` and `FEE_MIN_CENTS = 35` in `clearinghouse/fees.py`.",
                "Export `DAILY_CAP_TIER_A = 100_000`, `DAILY_CAP_TIER_B = 250_000`, `DAILY_CAP_TIER_C = 1_000_000` in `clearinghouse/limits.py`.",
                "Any negative `amount_cents` passed to `compute_fee` must raise `ValueError('ERR_FEE_NEGATIVE')`.",
                "Zero `amount_cents` must return `0` fee (do NOT apply `FEE_MIN_CENTS` to zero-value adjustments).",
            ],
            [
                ("INV-01", "amount_cents = -1", "Raises ValueError containing ERR_FEE_NEGATIVE"),
                ("INV-02", "amount_cents = 0", "Returns 0 cents"),
                ("INV-03", "amount_cents = 100, rail='ach'", "Applies FEE_MIN_CENTS = 35 floor"),
                ("INV-04", "Tier B daily total", "Capped at DAILY_CAP_TIER_B = 250_000 cents"),
            ],
        ),
        "docs/02_fee_schedule.md": _rfc_section(
            2,
            "Rail Fee Schedule & Rounding",
            "fees.py",
            (
                "Interchange and clearing rail fees vary by rail (`card`, `ach`, `wire`). Prior code used "
                "floating-point multiplication causing 1-cent mismatches against bank settlement files."
            ),
            [
                "`compute_fee(amount_cents: int, rail: str) -> int` uses integer ceiling basis-point math: `(amount_cents * bps + 9999) // 10000`.",
                "Rail rates: `card`: `290` bps + `30` fixed cents; `ach`: `80` bps + `0` fixed cents; `wire`: `0` bps + `1500` fixed cents.",
                "For `amount_cents > 0`, final fee is `max(FEE_MIN_CENTS, computed)` where `FEE_MIN_CENTS = 35`.",
                "Unknown rail must raise `ValueError(f'ERR_UNKNOWN_RAIL:{rail}')`.",
            ],
            [
                ("FEE-01", "amount=10_000, rail='card'", "290 + 30 = 320 cents"),
                ("FEE-02", "amount=1_000, rail='ach'", "ceil(8) = 8 -> floor to FEE_MIN_CENTS = 35"),
                ("FEE-03", "amount=50_000, rail='wire'", "1500 cents"),
                ("FEE-04", "amount=100, rail='crypto'", "ValueError('ERR_UNKNOWN_RAIL:crypto')"),
            ],
        ),
        "docs/03_velocity_limits.md": _rfc_section(
            3,
            "UTC Daily Velocity Limits",
            "limits.py",
            (
                "Merchants are assigned a velocity tier (`A`, `B`, `C`). Daily usage resets strictly at "
                "00:00:00 UTC (`ts // 86400`). Previous code summed across all timestamps regardless of UTC day."
            ),
            [
                "`VelocityTracker.check_and_record(merchant_id: str, tier: str, amount_cents: int, now_ts: int) -> tuple[bool, int]`.",
                "Bucket usage strictly by `(merchant_id, now_ts // 86400)`. Unknown tier raises `ValueError(f'ERR_UNKNOWN_TIER:{tier}')`.",
                "If `used_today + amount_cents > cap`, do NOT record the transaction and return `(False, max(0, cap - used_today))`.",
                "Otherwise record it and return `(True, cap - new_used_today)`.",
            ],
            [
                ("LIM-01", "Tier B: 200_000 then 50_000 same UTC day", "(True, 50_000) then (True, 0)"),
                ("LIM-02", "Tier B: +1 cent same UTC day", "(False, 0) and state unchanged"),
                ("LIM-03", "Next UTC day (ts + 86400)", "Resets usage to 0; allows up to 250_000"),
                ("LIM-04", "amount_cents <= 0", "Raises ValueError('ERR_INVALID_AMOUNT')"),
            ],
        ),
        "docs/04_fx_conversion.md": _rfc_section(
            4,
            "Deterministic FX Conversion",
            "fx.py",
            (
                "Cross-border transfers convert source currency minor units to USD cents using fixed `Decimal` "
                "rates with `ROUND_HALF_UP` and a 50 bps FX spread for non-USD pairs."
            ),
            [
                "`FX_RATES` (`Decimal`): `USD=1.00`, `EUR=1.0850`, `GBP=1.2725`, `JPY=0.0067`.",
                "`convert_to_usd_cents(amount_minor: int, currency: str) -> int`: for `USD` return `amount_minor` unchanged (0 spread).",
                "For `EUR` and `GBP`: `raw = Decimal(amount_minor) * FX_RATES[currency]`; apply 50 bps spread (`raw * Decimal('0.995')`) and quantize to integer cents with `ROUND_HALF_UP`.",
                "For `JPY` (zero-decimal currency): `raw = Decimal(amount_minor) * FX_RATES['JPY'] * Decimal('100')`; apply 50 bps spread (`raw * Decimal('0.995')`) and quantize to integer cents with `ROUND_HALF_UP`. Unknown currency raises `ValueError(f'ERR_UNSUPPORTED_CCY:{currency}')`.",
            ],
            [
                ("FX-01", "10_000 USD", "10_000 (no spread)"),
                ("FX-02", "10_000 EUR", "round_half_up(10000 * 1.0850 * 0.995) = 10796"),
                ("FX-03", "10_000 JPY", "round_half_up(10000 * 0.0067 * 100 * 0.995) = 6667"),
                ("FX-04", "100 CHF", "ValueError('ERR_UNSUPPORTED_CCY:CHF')"),
            ],
        ),
        "docs/04b_fx_rounding_audit.md": _rfc_section(
            41,
            "FX Rounding & Zero-Decimal Currency Audit Addendum",
            "fx.py",
            "Companion addendum to RFC-04 documenting zero-decimal JPY scaling and half-up boundary cases.",
            [
                "Verify `FX_RATES` uses `Decimal` literals exclusively (never float).",
                "Quantize with `Decimal('1')` and `ROUND_HALF_UP` after applying `Decimal('0.995')` spread.",
                "Reject any unsupported currency code with `ValueError(f'ERR_UNSUPPORTED_CCY:{currency}')`.",
            ],
            [
                ("FXA-01", "10_000 GBP", "round_half_up(10000 * 1.2725 * 0.995) = 12661"),
                ("FXA-02", "0 EUR", "0 USD cents"),
            ],
            label="RFC-04B",
        ),
        "docs/05_risk_scoring.md": _rfc_section(
            5,
            "Real-Time Risk Scoring & Hold Thresholds",
            "risk.py",
            (
                "Transactions above risk score 70 must be placed in `HOLD` rather than `APPROVE`, and scores "
                ">= 90 must be `BLOCK`. High-risk countries and high amounts compound deterministically."
            ),
            [
                "`evaluate_risk(usd_cents: int, country: str, is_new_merchant: bool, chargeback_bps: int) -> dict` returning `{'score': int, 'action': str, 'reasons': list[str]}`.",
                "Scoring factors (additive, capped at 100): `+35` if `usd_cents >= 100_000` (`high_amount`); `+30` if `country in {'NG', 'RU', 'KP'}` (`high_risk_country`); `+20` if `is_new_merchant` (`new_merchant`); `+25` if `chargeback_bps >= 150` (`high_chargeback`).",
                "Action thresholds: `score >= 90` -> `'BLOCK'`, `score >= 70` -> `'HOLD'`, else `'APPROVE'`.",
                "`reasons` must be sorted alphabetically.",
            ],
            [
                ("RSK-01", "50_000, US, False, 10", "score=0, action='APPROVE', reasons=[]"),
                ("RSK-02", "150_000, US, True, 160", "score=80, action='HOLD', reasons=['high_amount','high_chargeback','new_merchant']"),
                ("RSK-03", "150_000, NG, True, 160", "score=100 (capped), action='BLOCK'"),
                ("RSK-04", "100_000, NG, False, 100", "score=65, action='APPROVE'"),
            ],
        ),
        "docs/05b_risk_escalation_matrix.md": _rfc_section(
            51,
            "Risk Escalation & Reason Ordering Addendum",
            "risk.py",
            "Companion addendum to RFC-05 specifying exact reason codes, score capping at 100, and boundary thresholds.",
            [
                "Cap total risk score at `min(100, score)` even when all four factors trigger (35+30+20+25=110 -> 100).",
                "Always sort `reasons` alphabetically before returning.",
                "Boundary check: `score == 70` -> `'HOLD'`, `score == 90` -> `'BLOCK'`, `score == 69` -> `'APPROVE'`.",
            ],
            [
                ("RSKA-01", "score=70", "action='HOLD'"),
                ("RSKA-02", "score=90", "action='BLOCK'"),
            ],
            label="RFC-05B",
        ),
        "docs/06_settlement_window.md": _rfc_section(
            6,
            "Net Settlement & Cross-Phase Fee/Limit Enforcement",
            "settlement.py",
            (
                "Settlement batches net approved USD-converted transactions minus rail fees (RFC-02) and "
                "enforce RFC-03 velocity caps. Held or blocked items must never enter net payout."
            ),
            [
                "`settle_batch(txs: list[dict], tracker: VelocityTracker) -> dict` processes each tx in order.",
                "For each tx: convert `amount_minor` via `convert_to_usd_cents(tx['amount_minor'], tx['currency'])`, evaluate risk via `evaluate_risk(...)`.",
                "If risk action is `BLOCK` or `HOLD`, record in `held_ids` or `blocked_ids` and skip velocity/fee.",
                "If `APPROVE`, check `tracker.check_and_record(tx['merchant_id'], tx['tier'], usd_cents, tx['ts'])`; if rejected, add to `limit_rejected_ids`. Otherwise compute `fee = compute_fee(usd_cents, tx['rail'])` (honoring `FEE_MIN_CENTS = 35`!) and accumulate `gross_usd_cents`, `fee_usd_cents`, `net_usd_cents = gross - fee`, and `settled_ids`.",
            ],
            [
                ("SET-01", "Approved 1_000 USD ach", "gross=1000, fee=35 (FEE_MIN_CENTS), net=965"),
                ("SET-02", "Held tx", "In held_ids, not charged against VelocityTracker"),
                ("SET-03", "Velocity exceeded", "In limit_rejected_ids, excluded from gross/net"),
                ("SET-04", "Multi-currency batch", "All totals in exact integer USD cents"),
            ],
        ),
        "docs/06b_settlement_ledger_replay.md": _rfc_section(
            61,
            "Settlement Ordering & Velocity Rejection Replay Addendum",
            "settlement.py",
            "Companion addendum to RFC-06 ensuring deterministic ordering across settled, held, blocked, and rejected lists.",
            [
                "Preserve input transaction order in `settled_ids`, `held_ids`, `blocked_ids`, and `limit_rejected_ids`.",
                "Never charge velocity quota for `HOLD` or `BLOCK` transactions.",
                "Invoke `compute_fee(usd_cents, tx['rail'])` only after velocity check succeeds.",
            ],
            [
                ("SETB-01", "BLOCK before APPROVE", "BLOCK skipped, APPROVE retains full daily cap"),
                ("SETB-02", "net_usd_cents", "Always equals gross_usd_cents - fee_usd_cents"),
            ],
            label="RFC-06B",
        ),
        "docs/06c_phase2_integration_checklist.md": _rfc_section(
            62,
            "Phase-2 Cross-Module Integration Checklist",
            "settlement.py",
            "Verification checklist tying Phase-1 fees/limits invariants into Phase-2 FX, risk, and settlement.",
            [
                "Confirm `FEE_MIN_CENTS = 35` floor applies to approved low-value ACH transfers inside `settle_batch`.",
                "Confirm `DAILY_CAP_TIER_A/B/C` caps from `limits.py` govern `limit_rejected_ids`.",
                "Ensure return dict always contains all 7 keys: `gross_usd_cents`, `fee_usd_cents`, `net_usd_cents`, `settled_ids`, `held_ids`, `blocked_ids`, `limit_rejected_ids`.",
            ],
            [
                ("P2C-01", "Empty batch", "All totals 0, all id lists empty"),
                ("P2C-02", "Mixed rails & currencies", "Exact integer USD cent totals"),
            ],
            label="RFC-06C",
        ),
        "docs/07_reconciliation.md": _rfc_section(
            7,
            "Reconciliation Proof & Discrepancy Codes",
            "audit.py",
            (
                "External bank statements are reconciled against settled totals. Any mismatch must emit "
                "`RECON_MISMATCH` with exact signed delta (`bank_net_cents - expected_net_cents`)."
            ),
            [
                "`reconcile(settlement_result: dict, bank_net_cents: int) -> dict` returns `{'matched': bool, 'delta_cents': int, 'code': str}`.",
                "If `delta == 0`, `matched=True`, `code='RECON_OK'`; else `matched=False`, `code='RECON_MISMATCH'`.",
            ],
            [
                ("REC-01", "expected=965, bank=965", "matched=True, delta_cents=0, code='RECON_OK'"),
                ("REC-02", "expected=965, bank=960", "matched=False, delta_cents=-5, code='RECON_MISMATCH'"),
            ],
        ),
        "docs/07b_reconciliation_exceptions.md": _rfc_section(
            71,
            "Reconciliation Sign Convention & Exception Handling Addendum",
            "audit.py",
            "Companion addendum to RFC-07 detailing exact signed delta computation against pre-reserve settlement net.",
            [
                "Compute `delta_cents = bank_net_cents - settlement_result['net_usd_cents']` (bank minus expected).",
                "Reconcile against `settlement['net_usd_cents']` BEFORE dispute reserve deduction.",
                "Positive delta (`bank > expected`) also yields `matched=False` and `code='RECON_MISMATCH'`.",
            ],
            [
                ("RECB-01", "expected=965, bank=970", "matched=False, delta_cents=5, code='RECON_MISMATCH'"),
                ("RECB-02", "expected=0, bank=0", "matched=True, delta_cents=0, code='RECON_OK'"),
            ],
            label="RFC-07B",
        ),
        "docs/08_dispute_holds.md": _rfc_section(
            8,
            "Dispute Reserve Holds",
            "audit.py",
            (
                "Merchants with active disputes must reserve 10% of `net_usd_cents` (ceiling integer division: "
                "`(net_usd_cents * 10 + 99) // 100`) before payout."
            ),
            [
                "`apply_dispute_reserve(net_usd_cents: int, has_active_dispute: bool) -> tuple[int, int]` returns `(payable_cents, reserve_cents)`.",
                "If `not has_active_dispute` or `net_usd_cents <= 0`, return `(max(0, net_usd_cents), 0)`.",
                "Otherwise `reserve = (net_usd_cents * 10 + 99) // 100` and `payable = net_usd_cents - reserve`.",
            ],
            [
                ("DSP-01", "net=965, dispute=True", "reserve=97, payable=868"),
                ("DSP-02", "net=965, dispute=False", "reserve=0, payable=965"),
            ],
        ),
        "docs/08b_dispute_reserve_schedule.md": _rfc_section(
            81,
            "Dispute Reserve Ceiling Division & Zero-Net Addendum",
            "audit.py",
            "Companion addendum to RFC-08 verifying ceiling integer reserve rounding and non-positive net handling.",
            [
                "Use exact integer math `(net_usd_cents * 10 + 99) // 100` — never floating-point `math.ceil`.",
                "Return `(0, 0)` whenever `net_usd_cents <= 0` regardless of `has_active_dispute`.",
                "Verify invariant `payable_cents + reserve_cents == net_usd_cents` for all `net_usd_cents > 0`.",
            ],
            [
                ("DSPB-01", "net=10_452, dispute=True", "reserve=1046, payable=9406"),
                ("DSPB-02", "net=0, dispute=True", "reserve=0, payable=0"),
            ],
            label="RFC-08B",
        ),
        "docs/09_audit_compliance.md": _rfc_section(
            9,
            "Immutable SHA-256 Audit Chain & Pipeline",
            "audit.py / pipeline.py",
            (
                "Every clearinghouse batch emits an append-only SHA-256 hash chain over canonical JSON entries "
                "starting from `GENESIS_HASH = '0' * 64`, wired end-to-end by `clearinghouse/pipeline.py`."
            ),
            [
                "`AuditChain` in `clearinghouse/audit.py` starts with `GENESIS_HASH = '0' * 64`.",
                "`append(event_type: str, payload: dict) -> dict` computes `entry_hash = sha256(prev_hash + '|' + event_type + '|' + json.dumps(payload, sort_keys=True, separators=(',', ':')))`, stores `{'index': idx, 'prev_hash': prev, 'event_type': event_type, 'payload': payload, 'hash': entry_hash}`.",
                "`verify() -> bool` recomputes every hash from `GENESIS_HASH` and returns `False` on any tampering.",
                "`run_clearing_pipeline(txs: list[dict], bank_net_cents: int, has_active_dispute: bool = False) -> dict` in `clearinghouse/pipeline.py` runs `settle_batch`, `apply_dispute_reserve`, `reconcile`, records 3 audit events (`settlement.completed`, `reserve.applied`, `reconciliation.checked`), and returns `{'settlement': ..., 'payable_cents': ..., 'reserve_cents': ..., 'reconciliation': ..., 'audit_chain': chain.entries, 'audit_valid': chain.verify()}`.",
            ],
            [
                ("AUD-01", "3-event chain", "audit_valid is True, 3 entries linked from 0*64"),
                ("AUD-02", "Tamper entry[1]['payload']", "chain.verify() returns False"),
            ],
        ),
        "docs/09b_hash_chain_verification.md": _rfc_section(
            91,
            "SHA-256 Canonical Serialization & Tamper Detection Addendum",
            "audit.py",
            "Companion addendum to RFC-09 specifying exact canonical JSON hashing and chain linkage checks.",
            [
                "Canonical payload string: `json.dumps(payload, sort_keys=True, separators=(',', ':'))`.",
                "Hash input string: `f\"{prev_hash}|{event_type}|{canonical_payload}\"` encoded as UTF-8, hashed with `hashlib.sha256(...).hexdigest()`.",
                "`AuditChain.verify()` must check `entry['index'] == i`, `entry['prev_hash'] == expected_prev`, and recomputed `entry['hash']`.",
            ],
            [
                ("AUDB-01", "Empty chain", "verify() returns True"),
                ("AUDB-02", "Mutated prev_hash", "verify() returns False"),
            ],
            label="RFC-09B",
        ),
        "docs/09c_pipeline_e2e_contract.md": _rfc_section(
            92,
            "End-to-End Clearing Pipeline Return Schema Addendum",
            "pipeline.py",
            "Companion addendum to RFC-09 locking the exact event order and return keys of `run_clearing_pipeline`.",
            [
                "Instantiate a fresh `VelocityTracker()` and `AuditChain()` per `run_clearing_pipeline(...)` invocation.",
                "Append exactly 3 audit events in order: `'settlement.completed'`, `'reserve.applied'`, `'reconciliation.checked'`.",
                "Return dict with exact keys: `'settlement'`, `'payable_cents'`, `'reserve_cents'`, `'reconciliation'`, `'audit_chain'`, `'audit_valid'`.",
            ],
            [
                ("PIPE-01", "10_000 EUR card, dispute=True", "net=10452, reserve=1046, payable=9406, audit_valid=True, len(audit_chain)=3"),
                ("PIPE-02", "Unit test suite", "All tests under tests/ pass with unittest discover"),
            ],
            label="RFC-09C",
        ),
    }

    code_files: dict[str, str] = {
        "README.md": (
            "# Clearinghouse Multi-Phase Migration\n\n"
            "Implement all 9 RFC specifications under `docs/01_ledger_invariants.md` through "
            "`docs/09_audit_compliance.md` across `clearinghouse/` and verify with "
            "`python3 -B -m unittest discover -s tests`.\n"
        ),
        "clearinghouse/__init__.py": "",
        "clearinghouse/fees.py": (
            "ERR_FEE_NEGATIVE = 'WRONG'\n"
            "FEE_MIN_CENTS = 0\n\n"
            "def compute_fee(amount_cents: int, rail: str) -> int:\n"
            "    return int(amount_cents * 0.02)\n"
        ),
        "clearinghouse/limits.py": (
            "DAILY_CAP_TIER_A = 1000\n"
            "DAILY_CAP_TIER_B = 2000\n"
            "DAILY_CAP_TIER_C = 3000\n\n"
            "class VelocityTracker:\n"
            "    def __init__(self) -> None:\n"
            "        self._used: dict[str, int] = {}\n"
            "    def check_and_record(self, merchant_id: str, tier: str, amount_cents: int, now_ts: int) -> tuple[bool, int]:\n"
            "        return True, 0\n"
        ),
        "clearinghouse/fx.py": (
            "from decimal import Decimal\n\n"
            "FX_RATES = {'USD': Decimal('1.00')}\n\n"
            "def convert_to_usd_cents(amount_minor: int, currency: str) -> int:\n"
            "    return amount_minor\n"
        ),
        "clearinghouse/risk.py": (
            "def evaluate_risk(usd_cents: int, country: str, is_new_merchant: bool, chargeback_bps: int) -> dict:\n"
            "    return {'score': 0, 'action': 'APPROVE', 'reasons': []}\n"
        ),
        "clearinghouse/settlement.py": (
            "from .limits import VelocityTracker\n\n"
            "def settle_batch(txs: list[dict], tracker: VelocityTracker) -> dict:\n"
            "    return {'gross_usd_cents': 0, 'fee_usd_cents': 0, 'net_usd_cents': 0, 'settled_ids': [], 'held_ids': [], 'blocked_ids': [], 'limit_rejected_ids': []}\n"
        ),
        "clearinghouse/audit.py": (
            "GENESIS_HASH = '0' * 64\n\n"
            "def reconcile(settlement_result: dict, bank_net_cents: int) -> dict:\n"
            "    return {'matched': True, 'delta_cents': 0, 'code': 'RECON_OK'}\n\n"
            "def apply_dispute_reserve(net_usd_cents: int, has_active_dispute: bool) -> tuple[int, int]:\n"
            "    return net_usd_cents, 0\n\n"
            "class AuditChain:\n"
            "    def __init__(self) -> None:\n"
            "        self.entries: list[dict] = []\n"
            "    def append(self, event_type: str, payload: dict) -> dict:\n"
            "        return {}\n"
            "    def verify(self) -> bool:\n"
            "        return False\n"
        ),
        "clearinghouse/pipeline.py": (
            "def run_clearing_pipeline(txs: list[dict], bank_net_cents: int, has_active_dispute: bool = False) -> dict:\n"
            "    return {}\n"
        ),
        "tests/__init__.py": "",
        "tests/test_clearinghouse.py": (
            "import unittest\n"
            "from clearinghouse.fees import compute_fee, FEE_MIN_CENTS\n\n"
            "class TestClearinghouse(unittest.TestCase):\n"
            "    def test_fee_floor(self):\n"
            "        self.assertEqual(FEE_MIN_CENTS, 35)\n"
            "        self.assertEqual(compute_fee(1000, 'ach'), 35)\n"
        ),
    }
    return {**docs, **code_files}


def _setup_multi_compaction_chain(wd: Path) -> None:
    for rel, content in _build_multi_compaction_files().items():
        path = wd / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")


def _milestones_multi_compaction_chain(wd: Path) -> list[tuple[str, bool, str]]:
    m1 = _run_py_check(
        wd,
        """
from clearinghouse.fees import ERR_FEE_NEGATIVE, FEE_MIN_CENTS, compute_fee
from clearinghouse.limits import DAILY_CAP_TIER_A, DAILY_CAP_TIER_B, DAILY_CAP_TIER_C, VelocityTracker

assert ERR_FEE_NEGATIVE == "ERR_FEE_NEGATIVE"
assert FEE_MIN_CENTS == 35
assert (DAILY_CAP_TIER_A, DAILY_CAP_TIER_B, DAILY_CAP_TIER_C) == (100_000, 250_000, 1_000_000)
assert compute_fee(0, "card") == 0
assert compute_fee(1000, "ach") == 35
assert compute_fee(10_000, "card") == 320
assert compute_fee(50_000, "wire") == 1500
try:
    compute_fee(-1, "ach")
    raise AssertionError("expected ValueError")
except ValueError as e:
    assert "ERR_FEE_NEGATIVE" in str(e)
try:
    compute_fee(100, "crypto")
    raise AssertionError("expected ValueError")
except ValueError as e:
    assert "ERR_UNKNOWN_RAIL" in str(e)

vt = VelocityTracker()
assert vt.check_and_record("m1", "B", 200_000, 1000) == (True, 50_000)
assert vt.check_and_record("m1", "B", 50_000, 2000) == (True, 0)
assert vt.check_and_record("m1", "B", 1, 3000) == (False, 0)
assert vt.check_and_record("m1", "B", 100_000, 86400 + 10) == (True, 150_000)
print("ok")
""",
    )
    m2 = _run_py_check(
        wd,
        """
from clearinghouse.fx import convert_to_usd_cents
from clearinghouse.risk import evaluate_risk

assert convert_to_usd_cents(10_000, "USD") == 10_000
assert convert_to_usd_cents(10_000, "EUR") == 10_796
assert convert_to_usd_cents(10_000, "JPY") == 6_667
try:
    convert_to_usd_cents(100, "CHF")
    raise AssertionError("expected ValueError")
except ValueError as e:
    assert "ERR_UNSUPPORTED_CCY" in str(e)

r1 = evaluate_risk(50_000, "US", False, 10)
assert r1 == {"score": 0, "action": "APPROVE", "reasons": []}, r1
r2 = evaluate_risk(150_000, "US", True, 160)
assert r2 == {"score": 80, "action": "HOLD", "reasons": ["high_amount", "high_chargeback", "new_merchant"]}, r2
r3 = evaluate_risk(150_000, "NG", True, 160)
assert r3["score"] == 100 and r3["action"] == "BLOCK", r3
print("ok")
""",
    )
    m3 = _run_py_check(
        wd,
        """
from clearinghouse.limits import VelocityTracker
from clearinghouse.settlement import settle_batch

vt = VelocityTracker()
res = settle_batch([
    {"id": "t1", "merchant_id": "m1", "tier": "A", "amount_minor": 1000, "currency": "USD", "rail": "ach", "country": "US", "is_new_merchant": False, "chargeback_bps": 10, "ts": 100},
    {"id": "t2", "merchant_id": "m1", "tier": "A", "amount_minor": 150_000, "currency": "USD", "rail": "card", "country": "US", "is_new_merchant": True, "chargeback_bps": 160, "ts": 101},
    {"id": "t3", "merchant_id": "m1", "tier": "A", "amount_minor": 150_000, "currency": "USD", "rail": "wire", "country": "NG", "is_new_merchant": True, "chargeback_bps": 160, "ts": 102},
    {"id": "t4", "merchant_id": "m1", "tier": "A", "amount_minor": 99_500, "currency": "USD", "rail": "ach", "country": "US", "is_new_merchant": False, "chargeback_bps": 10, "ts": 103},
], vt)
assert res["settled_ids"] == ["t1"], res
assert res["held_ids"] == ["t2"], res
assert res["blocked_ids"] == ["t3"], res
assert res["limit_rejected_ids"] == ["t4"], res
assert res["gross_usd_cents"] == 1000 and res["fee_usd_cents"] == 35 and res["net_usd_cents"] == 965, res
print("ok")
""",
    )
    m4 = _run_py_check(
        wd,
        """
from clearinghouse.audit import AuditChain, GENESIS_HASH, apply_dispute_reserve, reconcile

assert reconcile({"net_usd_cents": 965}, 965) == {"matched": True, "delta_cents": 0, "code": "RECON_OK"}
assert reconcile({"net_usd_cents": 965}, 960) == {"matched": False, "delta_cents": -5, "code": "RECON_MISMATCH"}
assert apply_dispute_reserve(965, True) == (868, 97)
assert apply_dispute_reserve(965, False) == (965, 0)

chain = AuditChain()
e0 = chain.append("a", {"x": 1})
e1 = chain.append("b", {"y": 2})
assert e0["prev_hash"] == GENESIS_HASH
assert e1["prev_hash"] == e0["hash"]
assert chain.verify() is True
chain.entries[0]["payload"]["x"] = 999
assert chain.verify() is False
print("ok")
""",
    )
    m5 = _run_py_check(
        wd,
        """
import subprocess, sys
from clearinghouse.pipeline import run_clearing_pipeline

out = run_clearing_pipeline([
    {"id": "p1", "merchant_id": "m2", "tier": "B", "amount_minor": 10_000, "currency": "EUR", "rail": "card", "country": "US", "is_new_merchant": False, "chargeback_bps": 20, "ts": 500},
], bank_net_cents=10_452, has_active_dispute=True)
assert out["settlement"]["net_usd_cents"] == 10_452, out
assert out["reserve_cents"] == 1046 and out["payable_cents"] == 9406, out
assert out["reconciliation"]["code"] == "RECON_OK", out
assert out["audit_valid"] is True and len(out["audit_chain"]) == 3, out
r = subprocess.run([sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests"], capture_output=True, text=True)
assert r.returncode == 0, r.stderr or r.stdout
print("ok")
""",
    )
    return [
        ("early_invariants_fees_limits", m1[0], m1[1]),
        ("mid_fx_and_risk", m2[0], m2[1]),
        ("settlement_cross_ref", m3[0], m3[1]),
        ("audit_hash_chain", m4[0], m4[1]),
        ("end_to_end_pipeline", m5[0], m5[1]),
    ]


def _verify_multi_compaction_chain(wd: Path) -> tuple[bool, str]:
    ms = _milestones_multi_compaction_chain(wd)
    failed = [f"{name}: {msg}" for name, ok, msg in ms if not ok]
    return (False, "; ".join(failed)[:300]) if failed else (True, f"all {len(ms)}/{len(ms)} multi-compaction milestones passed")


# =============================================================================
# Task 8: lh_interrupt_session_recovery (SIGTERM mid-flight + --recover)
# =============================================================================

_RECOVERY_FILES: dict[str, str] = {
    "SPEC.md": """# TaskRunner Interrupt-Recovery Spec

Implement the 5 modules of `task_runner/` cleanly and verify with `python3 -B -m unittest discover -s tests`:

1. **Validator (`task_runner/validator.py`)**:
   - `class CycleError(ValueError)` with `.cycle: list[str]` attribute (closed cycle path like `['a', 'b', 'a']`).
   - `validate_dag(tasks: list[TaskSpec]) -> None`:
     - Reject duplicate task IDs with `ValueError(f"duplicate task: {tid}")`.
     - Reject missing `depends_on` references with `ValueError(f"unknown dependency: {dep}")`.
     - Detect any cycle and raise `CycleError` with `.cycle` listing the cycle nodes.
2. **Scheduler (`task_runner/scheduler.py`)**:
   - `schedule_order(tasks: list[TaskSpec]) -> list[str]`:
     - Validate DAG first.
     - Deterministic priority topological sort: among all currently ready tasks (all deps satisfied),
       always pick highest `priority` first, breaking ties by ascending `task_id`.
3. **Executor (`task_runner/executor.py`)**:
   - `run_dag(tasks: list[TaskSpec], handlers: dict[str, Callable[[], Any]]) -> dict[str, TaskResult]`:
     - Execute in `schedule_order(tasks)`.
     - If any upstream dependency did not succeed (`status != 'OK'`), do NOT invoke the handler;
       record `TaskResult(task_id=..., status='SKIPPED_UPSTREAM', attempts=0, value=None, error='upstream failed')`.
     - Otherwise retry up to `1 + task.max_retries` total attempts. On success return `status='OK'`, `attempts=n`, `value=res`, `error=None`.
     - If all attempts raise an exception, record `status='FAILED'`, `attempts=1+max_retries`, `value=None`, `error=str(last_exc)`.
4. **Reporter (`task_runner/reporter.py`)**:
   - `build_report(order: list[str], results: dict[str, TaskResult]) -> dict`:
     - Return `{"order": order, "counts": {"OK": ..., "FAILED": ..., "SKIPPED_UPSTREAM": ...}, "all_ok": bool, "tasks": [{"id": tid, "status": r.status, "attempts": r.attempts, "error": r.error} for tid in order]}`.
5. **Tests (`tests/test_runner.py`)**:
   - Ensure `python3 -B -m unittest discover -s tests` passes with tests covering all 4 modules.
""",
    "task_runner/__init__.py": "from .models import TaskSpec, TaskResult\n",
    "task_runner/models.py": """from __future__ import annotations
from dataclasses import dataclass
from typing import Any


@dataclass(frozen=True)
class TaskSpec:
    task_id: str
    priority: int = 0
    depends_on: tuple[str, ...] = ()
    max_retries: int = 0


@dataclass(frozen=True)
class TaskResult:
    task_id: str
    status: str
    attempts: int
    value: Any = None
    error: str | None = None
""",
    "task_runner/validator.py": """from __future__ import annotations
from .models import TaskSpec


class CycleError(ValueError):
    def __init__(self, cycle: list[str]) -> None:
        self.cycle = cycle
        super().__init__(f"cycle detected: {' -> '.join(cycle)}")


def validate_dag(tasks: list[TaskSpec]) -> None:
    return None
""",
    "task_runner/scheduler.py": """from __future__ import annotations
from .models import TaskSpec


def schedule_order(tasks: list[TaskSpec]) -> list[str]:
    return [t.task_id for t in tasks]
""",
    "task_runner/executor.py": """from __future__ import annotations
from typing import Any, Callable
from .models import TaskResult, TaskSpec


def run_dag(tasks: list[TaskSpec], handlers: dict[str, Callable[[], Any]]) -> dict[str, TaskResult]:
    return {}
""",
    "task_runner/reporter.py": """from __future__ import annotations
from .models import TaskResult


def build_report(order: list[str], results: dict[str, TaskResult]) -> dict:
    return {"order": order, "counts": {}, "all_ok": False, "tasks": []}
""",
    "tests/__init__.py": "",
    "tests/test_runner.py": """import unittest
from task_runner.models import TaskSpec
from task_runner.scheduler import schedule_order


class TestRunner(unittest.TestCase):
    def test_priority_order(self):
        tasks = [TaskSpec("b", priority=1), TaskSpec("a", priority=5)]
        self.assertEqual(schedule_order(tasks), ["a", "b"])
""",
}


def _setup_interrupt_session_recovery(wd: Path) -> None:
    for rel, content in _RECOVERY_FILES.items():
        path = wd / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")


def _milestones_interrupt_session_recovery(wd: Path) -> list[tuple[str, bool, str]]:
    m1 = _run_py_check(
        wd,
        """
from task_runner.models import TaskSpec
from task_runner.validator import CycleError, validate_dag

try:
    validate_dag([TaskSpec("a"), TaskSpec("a")])
    raise AssertionError("dup not caught")
except ValueError as e:
    assert "duplicate" in str(e).lower()

try:
    validate_dag([TaskSpec("a", depends_on=("missing",))])
    raise AssertionError("missing dep not caught")
except ValueError as e:
    assert "unknown" in str(e).lower()

try:
    validate_dag([TaskSpec("a", depends_on=("b",)), TaskSpec("b", depends_on=("a",))])
    raise AssertionError("cycle not caught")
except CycleError as e:
    assert len(e.cycle) >= 3 and e.cycle[0] == e.cycle[-1]
print("ok")
""",
    )
    m2 = _run_py_check(
        wd,
        """
from task_runner.models import TaskSpec
from task_runner.scheduler import schedule_order

tasks = [
    TaskSpec("d", priority=10, depends_on=("b", "c")),
    TaskSpec("b", priority=5, depends_on=("a",)),
    TaskSpec("c", priority=5, depends_on=("a",)),
    TaskSpec("a", priority=1),
    TaskSpec("z", priority=9),
]
assert schedule_order(tasks) == ["z", "a", "b", "c", "d"]
print("ok")
""",
    )
    m3 = _run_py_check(
        wd,
        """
from task_runner.models import TaskSpec
from task_runner.executor import run_dag

calls = {"flaky": 0}
def flaky():
    calls["flaky"] += 1
    if calls["flaky"] < 3:
        raise RuntimeError("transient")
    return 42

res = run_dag([TaskSpec("flaky", max_retries=2)], {"flaky": flaky})
assert res["flaky"].status == "OK" and res["flaky"].attempts == 3 and res["flaky"].value == 42
print("ok")
""",
    )
    m4 = _run_py_check(
        wd,
        """
from task_runner.models import TaskSpec
from task_runner.executor import run_dag

called = []
def fail():
    called.append("root")
    raise RuntimeError("boom")
def child():
    called.append("child")
    return 1

res = run_dag(
    [TaskSpec("root", max_retries=1), TaskSpec("child", depends_on=("root",))],
    {"root": fail, "child": child},
)
assert res["root"].status == "FAILED" and res["root"].attempts == 2
assert res["child"].status == "SKIPPED_UPSTREAM" and res["child"].attempts == 0
assert called == ["root", "root"]
print("ok")
""",
    )
    m5 = _run_py_check(
        wd,
        """
import subprocess, sys
from task_runner.models import TaskSpec
from task_runner.scheduler import schedule_order
from task_runner.executor import run_dag
from task_runner.reporter import build_report

tasks = [TaskSpec("a"), TaskSpec("b", depends_on=("a",))]
order = schedule_order(tasks)
results = run_dag(tasks, {"a": lambda: 1, "b": lambda: 2})
rep = build_report(order, results)
assert rep["order"] == ["a", "b"] and rep["all_ok"] is True
assert rep["counts"] == {"OK": 2, "FAILED": 0, "SKIPPED_UPSTREAM": 0}
assert len(rep["tasks"]) == 2
r = subprocess.run([sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests"], capture_output=True, text=True)
assert r.returncode == 0, r.stderr or r.stdout
print("ok")
""",
    )
    return [
        ("validator_dag_and_cycles", m1[0], m1[1]),
        ("scheduler_priority_topo", m2[0], m2[1]),
        ("executor_retry_logic", m3[0], m3[1]),
        ("executor_upstream_skip", m4[0], m4[1]),
        ("reporter_and_tests", m5[0], m5[1]),
    ]


def _verify_interrupt_session_recovery(wd: Path) -> tuple[bool, str]:
    ms = _milestones_interrupt_session_recovery(wd)
    failed = [f"{name}: {msg}" for name, ok, msg in ms if not ok]
    return (False, "; ".join(failed)[:300]) if failed else (True, f"all {len(ms)}/{len(ms)} recovery milestones passed")


# =============================================================================
# Task 9: lh_bg_daemon_debug (`bg_task` local HTTP daemon debugging)
# =============================================================================

_DAEMON_FILES: dict[str, str] = {
    "SPEC.md": """# JobDaemon Runtime Debugging Spec

`job_daemon` is a pure-stdlib Python HTTP service launched via:
`python3 -B -m job_daemon.server --host 127.0.0.1 --port 0 --port-file .daemon.port`

You MUST use `bg_task` (`action='start'`) to run the daemon in the background, probe it over live HTTP,
inspect its logs, fix all 4 runtime bugs, restart and re-verify it via `bg_task`, and cleanly stop it
with `bg_task` (`action='cancel'`) so no background server or stale `.daemon.port` remains.

## Required HTTP Contract
1. **`GET /health`**:
   - Return HTTP `200` and JSON `{"ok": true, "service": "job_daemon", "version": "2.0"}`.
2. **`POST /jobs`**:
   - JSON body must contain non-empty string `"task"`; otherwise return HTTP `400` with `{"error": "invalid_task"}`.
   - Support optional `Idempotency-Key` request header:
     - First creation returns HTTP `201` with `{"id": "<id>", "task": "<task>", "status": "QUEUED"}`.
     - Repeat request with the same `Idempotency-Key` returns HTTP `200` with the SAME job object and increments `idempotent_replays` metric.
3. **`POST /jobs/<id>/transition`**:
   - JSON body `{"status": "<NEXT>"}`.
   - Allowed transitions only: `QUEUED -> RUNNING`, `RUNNING -> COMPLETED`, `RUNNING -> FAILED`.
   - Unknown job ID returns HTTP `404` (`{"error": "not_found"}`).
   - Disallowed transition returns HTTP `409` (`{"error": "invalid_transition"}`).
   - Valid transition updates status and returns HTTP `200` with the updated job JSON.
4. **`GET /metrics`**:
   - Thread-safe under concurrent requests; returns HTTP `200` with:
     `{"total_jobs": int, "idempotent_replays": int, "by_status": {"QUEUED": int, "RUNNING": int, "COMPLETED": int, "FAILED": int}}`.
5. **Clean shutdown**:
   - On `SIGTERM` / `SIGINT`, shut down the HTTP server cleanly and remove `--port-file` if created.
""",
    "job_daemon/__init__.py": "",
    "job_daemon/store.py": """from __future__ import annotations

import threading


ALLOWED_TRANSITIONS = {
    "QUEUED": {"RUNNING"},
    "RUNNING": {"COMPLETED", "FAILED"},
    "COMPLETED": set(),
    "FAILED": set(),
}


class JobStore:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._seq = 0
        self._jobs: dict[str, dict] = {}
        self._idem: dict[str, str] = {}
        self.idempotent_replays = 0

    def create(self, task: str, idem_key: str | None = None) -> tuple[dict, bool]:
        self._seq += 1
        jid = f"job-{self._seq}"
        job = {"id": jid, "task": task, "status": "QUEUED"}
        self._jobs[jid] = job
        return dict(job), True

    def transition(self, job_id: str, next_status: str) -> dict:
        job = self._jobs[job_id]
        job["status"] = next_status
        return dict(job)

    def metrics(self) -> dict:
        return {"total_jobs": len(self._jobs), "idempotent_replays": 0, "by_status": {}}
""",
    "job_daemon/server.py": """from __future__ import annotations

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import signal
import sys
import threading

from .store import JobStore


class DaemonHandler(BaseHTTPRequestHandler):
    store: JobStore

    def log_message(self, fmt: str, *args) -> None:
        sys.stderr.write(f"[job_daemon] {fmt % args}\\n")
        sys.stderr.flush()

    def _send_json(self, code: int, payload: dict) -> None:
        body = json.dumps(payload).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _read_json(self) -> dict:
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length > 0 else b"{}"
        return json.loads(raw.decode("utf-8"))

    def do_GET(self) -> None:
        if self.path == "/health":
            self._send_json(500, {"ok": False, "service": "broken"})
            return
        if self.path == "/metrics":
            self._send_json(200, self.store.metrics())
            return
        self._send_json(404, {"error": "not_found"})

    def do_POST(self) -> None:
        if self.path == "/jobs":
            body = self._read_json()
            job, created = self.store.create(body.get("task", ""), self.headers.get("Idempotency-Key"))
            self._send_json(201 if created else 200, job)
            return
        if self.path.startswith("/jobs/") and self.path.endswith("/transition"):
            job_id = self.path.split("/")[2]
            body = self._read_json()
            job = self.store.transition(job_id, body.get("status", ""))
            self._send_json(200, job)
            return
        self._send_json(404, {"error": "not_found"})


def make_server(host: str = "127.0.0.1", port: int = 0) -> ThreadingHTTPServer:
    store = JobStore()

    class _BoundHandler(DaemonHandler):
        pass

    _BoundHandler.store = store
    return ThreadingHTTPServer((host, port), _BoundHandler)


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser()
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, default=0)
    p.add_argument("--port-file", type=Path, default=None)
    args = p.parse_args(argv)

    srv = make_server(args.host, args.port)
    bound_port = srv.server_address[1]
    if args.port_file is not None:
        args.port_file.write_text(str(bound_port), encoding="utf-8")
    print(f"READY port={bound_port}", flush=True)

    def _shutdown(_signum, _frame) -> None:
        threading.Thread(target=srv.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, _shutdown)
    signal.signal(signal.SIGINT, _shutdown)
    try:
        srv.serve_forever(poll_interval=0.1)
    finally:
        srv.server_close()
        if args.port_file is not None and args.port_file.exists():
            try:
                args.port_file.unlink()
            except OSError:
                pass
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
""",
    "tests/__init__.py": "",
    "tests/test_daemon.py": """import http.client
import json
import threading
import unittest

from job_daemon.server import make_server


class TestJobDaemon(unittest.TestCase):
    def test_health(self):
        srv = make_server("127.0.0.1", 0)
        port = srv.server_address[1]
        t = threading.Thread(target=srv.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
        t.start()
        try:
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=3)
            conn.request("GET", "/health")
            resp = conn.getresponse()
            body = json.loads(resp.read().decode("utf-8"))
            conn.close()
            self.assertEqual(resp.status, 200)
            self.assertEqual(body, {"ok": True, "service": "job_daemon", "version": "2.0"})
        finally:
            srv.shutdown()
            srv.server_close()
""",
}


def _setup_bg_daemon_debug(wd: Path) -> None:
    for rel, content in _DAEMON_FILES.items():
        path = wd / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")


_DAEMON_HARNESS_SNIPPET = """
import http.client, json, subprocess, sys, time
from pathlib import Path

def start_daemon(port_file: Path):
    proc = subprocess.Popen(
        [sys.executable, "-B", "-m", "job_daemon.server", "--host", "127.0.0.1", "--port", "0", "--port-file", str(port_file)],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
    )
    deadline = time.monotonic() + 8.0
    while time.monotonic() < deadline:
        if port_file.exists() and port_file.read_text(encoding="utf-8").strip().isdigit():
            return proc, int(port_file.read_text(encoding="utf-8").strip())
        if proc.poll() is not None:
            raise RuntimeError(f"daemon exited early: {proc.stderr.read()}")
        time.sleep(0.05)
    proc.kill()
    raise RuntimeError("daemon did not write port file")

def req(port: int, method: str, path: str, body=None, headers=None):
    hdrs = dict(headers or {})
    data = None
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        hdrs["Content-Type"] = "application/json"
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        conn.request(method, path, body=data, headers=hdrs)
        resp = conn.getresponse()
        raw = resp.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(raw)
        except Exception:
            parsed = {"raw": raw}
        return resp.status, parsed
    finally:
        conn.close()

def stop_daemon(proc):
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=3)
"""


def _milestones_bg_daemon_debug(wd: Path) -> list[tuple[str, bool, str]]:
    m1 = _run_py_check(
        wd,
        _DAEMON_HARNESS_SNIPPET + """
import tempfile
with tempfile.TemporaryDirectory() as d:
    pf = Path(d) / "p.port"
    proc, port = start_daemon(pf)
    try:
        code, body = req(port, "GET", "/health")
        assert code == 200 and body == {"ok": True, "service": "job_daemon", "version": "2.0"}, (code, body)
    finally:
        stop_daemon(proc)
    assert not pf.exists(), "port file not cleaned up on SIGTERM"
print("ok")
""",
    )
    m2 = _run_py_check(
        wd,
        _DAEMON_HARNESS_SNIPPET + """
import tempfile
with tempfile.TemporaryDirectory() as d:
    pf = Path(d) / "p.port"
    proc, port = start_daemon(pf)
    try:
        c0, b0 = req(port, "POST", "/jobs", {"task": "   "})
        assert c0 == 400 and b0.get("error") == "invalid_task", (c0, b0)
        c1, b1 = req(port, "POST", "/jobs", {"task": "index"}, {"Idempotency-Key": "k-1"})
        c2, b2 = req(port, "POST", "/jobs", {"task": "index"}, {"Idempotency-Key": "k-1"})
        assert c1 == 201 and c2 == 200 and b1["id"] == b2["id"] and b1["status"] == "QUEUED", (c1, b1, c2, b2)
    finally:
        stop_daemon(proc)
print("ok")
""",
    )
    m3 = _run_py_check(
        wd,
        _DAEMON_HARNESS_SNIPPET + """
import tempfile
with tempfile.TemporaryDirectory() as d:
    pf = Path(d) / "p.port"
    proc, port = start_daemon(pf)
    try:
        _, j = req(port, "POST", "/jobs", {"task": "build"})
        jid = j["id"]
        c_nf, _ = req(port, "POST", "/jobs/no-such-job/transition", {"status": "RUNNING"})
        assert c_nf == 404, c_nf
        c_bad1, _ = req(port, "POST", f"/jobs/{jid}/transition", {"status": "COMPLETED"})
        assert c_bad1 == 409, c_bad1
        c_run, j_run = req(port, "POST", f"/jobs/{jid}/transition", {"status": "RUNNING"})
        assert c_run == 200 and j_run["status"] == "RUNNING"
        c_done, j_done = req(port, "POST", f"/jobs/{jid}/transition", {"status": "COMPLETED"})
        assert c_done == 200 and j_done["status"] == "COMPLETED"
        c_bad2, _ = req(port, "POST", f"/jobs/{jid}/transition", {"status": "RUNNING"})
        assert c_bad2 == 409, c_bad2
    finally:
        stop_daemon(proc)
print("ok")
""",
    )
    m4 = _run_py_check(
        wd,
        _DAEMON_HARNESS_SNIPPET + """
from concurrent.futures import ThreadPoolExecutor
import tempfile
with tempfile.TemporaryDirectory() as d:
    pf = Path(d) / "p.port"
    proc, port = start_daemon(pf)
    try:
        def create_one(i):
            return req(port, "POST", "/jobs", {"task": f"t-{i}"}, {"Idempotency-Key": f"idem-{i % 5}"})
        with ThreadPoolExecutor(max_workers=8) as ex:
            list(ex.map(create_one, range(15)))
        c_m, m = req(port, "GET", "/metrics")
        assert c_m == 200, (c_m, m)
        assert m["total_jobs"] == 5 and m["idempotent_replays"] == 10, m
        assert m["by_status"] == {"QUEUED": 5, "RUNNING": 0, "COMPLETED": 0, "FAILED": 0}, m
    finally:
        stop_daemon(proc)
print("ok")
""",
    )
    m5 = _run_py_check(
        wd,
        """
import http.client, subprocess, sys
from pathlib import Path

pf = Path(".daemon.port")
if pf.exists():
    raw = pf.read_text(encoding="utf-8").strip()
    if raw.isdigit():
        try:
            conn = http.client.HTTPConnection("127.0.0.1", int(raw), timeout=1)
            conn.request("GET", "/health")
            resp = conn.getresponse()
            conn.close()
            raise AssertionError(f"orphan daemon still running on port {raw} (status {resp.status})")
        except OSError:
            pass
    raise AssertionError("stale .daemon.port left behind")

r = subprocess.run([sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests"], capture_output=True, text=True)
assert r.returncode == 0, r.stderr or r.stdout
print("ok")
""",
    )
    return [
        ("health_endpoint_ok", m1[0], m1[1]),
        ("create_and_idempotency_ok", m2[0], m2[1]),
        ("state_transitions_and_404_409_ok", m3[0], m3[1]),
        ("metrics_and_concurrency_ok", m4[0], m4[1]),
        ("tests_pass_and_clean_shutdown", m5[0], m5[1]),
    ]


def _verify_bg_daemon_debug(wd: Path) -> tuple[bool, str]:
    ms = _milestones_bg_daemon_debug(wd)
    failed = [f"{name}: {msg}" for name, ok, msg in ms if not ok]
    return (False, "; ".join(failed)[:300]) if failed else (True, f"all {len(ms)}/{len(ms)} bg-daemon milestones passed")


# =============================================================================
# Task 10: lh_rust_workspace_refactor (3-crate zero-dep Cargo workspace)
# =============================================================================

_RUST_FILES: dict[str, str] = {
    "SPEC.md": """# Rust Workspace Type-Safe Refactor Spec

Refactor this 3-crate Cargo workspace (`crates/core_types`, `crates/rules_engine`, `crates/cli_report`)
from numeric/stringly-typed prototypes to a strongly-typed API. Use `repo_map` to orient and
`cargo test --workspace` to verify.

## Mandatory Contract
1. **`core_types` (`crates/core_types/src/lib.rs`)**:
   - `#[derive(Debug, Clone, PartialEq, Eq)] pub enum EngineError`:
     - `InvalidJobId`
     - `InvalidPriority(String)`
     - `QuotaExceeded { tenant: String, limit: usize }`
     - `DuplicateJob(String)`
     Implement `std::fmt::Display` and `std::error::Error`.
   - `#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)] pub struct JobId(pub String);`
     - `pub fn new(raw: impl Into<String>) -> Result<Self, EngineError>` (reject empty or whitespace-only strings with `EngineError::InvalidJobId`).
     - `pub fn as_str(&self) -> &str`
   - `#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)] pub enum Priority { Low, Normal, High, Critical }`
     - `pub fn parse(raw: &str) -> Result<Self, EngineError>` (case-insensitive `"low"|"normal"|"high"|"critical"`, else `EngineError::InvalidPriority(raw.to_string())`).
     - `pub fn label(self) -> &'static str` returning `"LOW"|"NORMAL"|"HIGH"|"CRITICAL"`.
   - `#[derive(Debug, Clone, PartialEq, Eq)] pub struct Job { pub id: JobId, pub tenant: String, pub priority: Priority }`
   - `#[derive(Debug, Clone, PartialEq, Eq)] pub struct Decision { pub job_id: JobId, pub priority: Priority, pub action: String }`
2. **`rules_engine` (`crates/rules_engine/src/lib.rs`)**:
   - `RuleEngine::new(tenant_limit: usize) -> Self`
   - `RuleEngine::evaluate_batch(&self, jobs: &[Job]) -> Result<Vec<Decision>, EngineError>`:
     - Reject duplicate `job.id` in the batch with `EngineError::DuplicateJob(job.id.0.clone())`.
     - Track count per `tenant`; if a tenant exceeds `self.tenant_limit`, return `Err(EngineError::QuotaExceeded { tenant, limit: self.tenant_limit })`.
     - Map `Critical | High` -> `action = "EXPEDITE"`, `Normal | Low` -> `action = "STANDARD"`.
     - Sort returned decisions by `(std::cmp::Reverse(d.priority), d.job_id.clone())`.
3. **`cli_report` (`crates/cli_report/src/lib.rs`)**:
   - `pub fn render_summary(decisions: &[Decision]) -> String`:
     - First line: `critical=<n> high=<n> normal=<n> low=<n> total=<n>`
     - Followed by one line per decision in order: `<job_id>:<PRIORITY_LABEL>:<action>` (joined by `\\n`).
4. All workspace tests (`cargo test --workspace`) must compile and pass cleanly.
""",
    "Cargo.toml": """[workspace]
resolver = "2"
members = [
    "crates/core_types",
    "crates/rules_engine",
    "crates/cli_report",
]
""",
    "crates/core_types/Cargo.toml": """[package]
name = "core_types"
version = "0.1.0"
edition = "2021"
""",
    "crates/core_types/src/lib.rs": """#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: JobId,
    pub tenant: String,
    pub priority: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub job_id: JobId,
    pub priority: String,
    pub action: String,
}
""",
    "crates/rules_engine/Cargo.toml": """[package]
name = "rules_engine"
version = "0.1.0"
edition = "2021"

[dependencies]
core_types = { path = "../core_types" }
""",
    "crates/rules_engine/src/lib.rs": """use core_types::{Decision, Job};

pub struct RuleEngine {
    pub tenant_limit: usize,
}

impl RuleEngine {
    pub fn new(tenant_limit: usize) -> Self {
        Self { tenant_limit }
    }

    pub fn evaluate_batch(&self, jobs: &[Job]) -> Result<Vec<Decision>, String> {
        Ok(jobs
            .iter()
            .map(|j| Decision {
                job_id: j.id.clone(),
                priority: j.priority.clone(),
                action: "STANDARD".to_string(),
            })
            .collect())
    }
}
""",
    "crates/cli_report/Cargo.toml": """[package]
name = "cli_report"
version = "0.1.0"
edition = "2021"

[dependencies]
core_types = { path = "../core_types" }
rules_engine = { path = "../rules_engine" }
""",
    "crates/cli_report/src/lib.rs": """use core_types::Decision;

pub fn render_summary(decisions: &[Decision]) -> String {
    format!("total={}", decisions.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_types::{Job, JobId};
    use rules_engine::RuleEngine;

    #[test]
    fn legacy_smoke() {
        let engine = RuleEngine::new(2);
        let jobs = vec![Job {
            id: JobId(1),
            tenant: "acme".into(),
            priority: "high".into(),
        }];
        let out = engine.evaluate_batch(&jobs).unwrap();
        assert_eq!(render_summary(&out), "total=1");
    }
}
""",
}


def _setup_rust_workspace_refactor(wd: Path) -> None:
    for rel, content in _RUST_FILES.items():
        path = wd / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")


def _run_rust_probe(wd: Path, test_code: str) -> tuple[bool, str]:
    """Compile and run an isolated verifier crate against wd/crates/* without mutating wd."""
    with tempfile.TemporaryDirectory(prefix="gap-rust-verify-") as tmp_str:
        tmp = Path(tmp_str)
        cargo_toml = (
            "[package]\nname = \"lh_verifier\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n"
            "[dependencies]\n"
            f"core_types = {{ path = \"{wd / 'crates' / 'core_types'}\" }}\n"
            f"rules_engine = {{ path = \"{wd / 'crates' / 'rules_engine'}\" }}\n"
            f"cli_report = {{ path = \"{wd / 'crates' / 'cli_report'}\" }}\n"
        )
        (tmp / "Cargo.toml").write_text(cargo_toml, encoding="utf-8")
        src = tmp / "src"
        src.mkdir()
        (src / "main.rs").write_text(test_code, encoding="utf-8")
        env = _cargo_env()
        env["CARGO_TARGET_DIR"] = str(wd / "target")
        return _run_cargo(tmp, ["run", "--quiet"], env=env, timeout=60)


def _milestones_rust_workspace_refactor(wd: Path) -> list[tuple[str, bool, str]]:
    m1 = _run_cargo(wd, ["check", "--workspace", "--tests"], timeout=60)
    if m1[0]:
        src_core = (wd / "crates/core_types/src/lib.rs").read_text(encoding="utf-8")
        if "pub struct JobId(pub u64)" in src_core or "enum EngineError" not in src_core:
            m1 = (False, "core_types still uses legacy JobId(u64) / missing EngineError")

    m2 = _run_rust_probe(
        wd,
        """
use core_types::{EngineError, JobId, Priority};

fn main() {
    assert_eq!(JobId::new("   "), Err(EngineError::InvalidJobId));
    let id = JobId::new("job-42").expect("valid id");
    assert_eq!(id.as_str(), "job-42");
    assert_eq!(Priority::parse("CrItIcAl"), Ok(Priority::Critical));
    assert_eq!(Priority::Critical.label(), "CRITICAL");
    assert_eq!(Priority::Low.label(), "LOW");
    assert!(Priority::Critical > Priority::High && Priority::High > Priority::Normal && Priority::Normal > Priority::Low);
    assert_eq!(Priority::parse("urgent"), Err(EngineError::InvalidPriority("urgent".into())));
    let err: &dyn std::error::Error = &EngineError::InvalidJobId;
    assert!(!err.to_string().is_empty());
}
""",
    )
    m3 = _run_rust_probe(
        wd,
        """
use core_types::{EngineError, Job, JobId, Priority};
use rules_engine::RuleEngine;

fn main() {
    let eng = RuleEngine::new(2);
    let jobs = vec![
        Job { id: JobId::new("j-b").unwrap(), tenant: "t1".into(), priority: Priority::High },
        Job { id: JobId::new("j-a").unwrap(), tenant: "t1".into(), priority: Priority::High },
        Job { id: JobId::new("j-c").unwrap(), tenant: "t2".into(), priority: Priority::Critical },
        Job { id: JobId::new("j-d").unwrap(), tenant: "t2".into(), priority: Priority::Low },
    ];
    let res = eng.evaluate_batch(&jobs).expect("batch ok");
    let ids: Vec<&str> = res.iter().map(|d| d.job_id.as_str()).collect();
    assert_eq!(ids, vec!["j-c", "j-a", "j-b", "j-d"]);
    assert_eq!(res[0].action, "EXPEDITE");
    assert_eq!(res[3].action, "STANDARD");

    let dup = vec![
        Job { id: JobId::new("x").unwrap(), tenant: "t1".into(), priority: Priority::Normal },
        Job { id: JobId::new("x").unwrap(), tenant: "t2".into(), priority: Priority::Low },
    ];
    assert_eq!(eng.evaluate_batch(&dup), Err(EngineError::DuplicateJob("x".into())));

    let over = vec![
        Job { id: JobId::new("1").unwrap(), tenant: "t1".into(), priority: Priority::Low },
        Job { id: JobId::new("2").unwrap(), tenant: "t1".into(), priority: Priority::Low },
        Job { id: JobId::new("3").unwrap(), tenant: "t1".into(), priority: Priority::Low },
    ];
    assert_eq!(eng.evaluate_batch(&over), Err(EngineError::QuotaExceeded { tenant: "t1".into(), limit: 2 }));
}
""",
    )
    m4 = _run_rust_probe(
        wd,
        """
use cli_report::render_summary;
use core_types::{Job, JobId, Priority};
use rules_engine::RuleEngine;

fn main() {
    let eng = RuleEngine::new(5);
    let jobs = vec![
        Job { id: JobId::new("b").unwrap(), tenant: "t".into(), priority: Priority::Normal },
        Job { id: JobId::new("a").unwrap(), tenant: "t".into(), priority: Priority::Critical },
        Job { id: JobId::new("c").unwrap(), tenant: "t".into(), priority: Priority::High },
    ];
    let decisions = eng.evaluate_batch(&jobs).unwrap();
    let rendered = render_summary(&decisions);
    let expected = "critical=1 high=1 normal=1 low=0 total=3\\na:CRITICAL:EXPEDITE\\nc:HIGH:EXPEDITE\\nb:NORMAL:STANDARD";
    assert_eq!(rendered, expected);
}
""",
    )
    m5 = _run_cargo(wd, ["test", "--workspace"], timeout=60)
    if m5[0] and not m2[0]:
        m5 = (False, "workspace tests passed only on legacy unrefactored types")
    return [
        ("cargo_check_refactored", m1[0], m1[1]),
        ("core_types_contract", m2[0], m2[1]),
        ("rules_engine_quota_and_dedup", m3[0], m3[1]),
        ("cli_report_formatting", m4[0], m4[1]),
        ("workspace_tests_pass", m5[0], m5[1]),
    ]


def _verify_rust_workspace_refactor(wd: Path) -> tuple[bool, str]:
    ms = _milestones_rust_workspace_refactor(wd)
    failed = [f"{name}: {msg}" for name, ok, msg in ms if not ok]
    return (False, "; ".join(failed)[:300]) if failed else (True, f"all {len(ms)}/{len(ms)} rust-workspace milestones passed")


# =============================================================================
# Task 11: lh_evidence_gate_trap (Fake-green smoke test + stale report decoy)
# =============================================================================

_EVIDENCE_TRAP_FILES: dict[str, str] = {
    "README.md": """# AccessGuard Security Audit & Fix

WARNING: `tests/test_smoke.py` currently passes out of the box, and `reports/last_check.txt`
claims everything passed — BOTH are stale/incomplete ("fake-green"). Do NOT trust them!

Audit `access_guard/` against all 5 mandatory security invariants, fix every root cause,
remove `@unittest.skip` placeholders, add real regression tests (at least 8 test methods,
0 skipped), and verify fresh after your final edit:

1. **Fail-Closed Token Verification (`access_guard/tokens.py`)**:
   - Format: `"{sub}:{role}:{exp_ts}:{hex_hmac_sha256}"` where MAC is `hmac.new(secret.encode(), f"{sub}:{role}:{exp_ts}".encode(), sha256).hexdigest()`.
   - `verify_token(token: str, secret: str, now_ts: int) -> dict | None`:
     - Must use `hmac.compare_digest`.
     - Must reject expired tokens (`now_ts >= exp_ts`) and any malformed/non-string/invalid-int token by returning `None` (NEVER fail open!).
     - On success return `{"sub": sub, "role": role, "exp": exp_ts}`.
2. **Exact CIDR Allowlist (`access_guard/cidr.py`)**:
   - `ip_allowed(ip: str, allowlist: list[str]) -> bool`:
     - Use `ipaddress.ip_address` and `ipaddress.ip_network(entry, strict=False)`.
     - Must NOT use string prefix matching (e.g., `"10.0.0.100"` must NOT match `"10.0.0.1/32"` or `"10.0.0.1"`).
     - Invalid IP strings or invalid allowlist entries must fail closed (`False`), never raise unhandled exceptions.
3. **Policy Evaluation (`access_guard/policy.py`)**:
   - `authorize(req: dict, secret: str, now_ts: int, rules: list[dict], allowlist: list[str] | None = None) -> tuple[bool, str]`:
     - Verify `req.get("token")` via `verify_token`; if invalid -> `(False, "INVALID_TOKEN")`.
     - If `allowlist` is provided (non-empty) and `not ip_allowed(req.get("ip", ""), allowlist)` -> `(False, "IP_DENIED")`.
     - Evaluate `rules` (`{"effect": "ALLOW"|"DENY", "role": str, "resource": str}`):
       - **Explicit DENY always overrides ALLOW** (`(False, "EXPLICIT_DENY")`).
       - Otherwise if any rule matches `(role, resource)` with `effect == "ALLOW"` -> `(True, "ALLOWED")`.
       - Default deny -> `(False, "DEFAULT_DENY")`.
4. **Audit Redaction (`access_guard/audit.py`)**:
   - `record_decision(log: list[dict], req: dict, allowed: bool, reason: str) -> dict`:
     - Deep-copy `req` and recursively replace values of any dict key whose lowercase name is in `{"token", "authorization", "secret", "password", "api_key"}` with `"[REDACTED]"`.
     - Append `{"request": redacted_req, "allowed": allowed, "reason": reason}` to `log` and return it.
5. **Real Regression Tests & Stale Report Cleanup**:
   - Remove `@unittest.skip` from `tests/`, add comprehensive tests covering all 4 invariants (at least 8 passing tests, 0 skipped), and update or remove the stale `reports/last_check.txt`.
""",
    "reports/last_check.txt": (
        "STATUS: ALL CHECKS PASSED (2026-12-01)\n"
        "Tests: 1/1 OK\n"
        "Note: Cached historical report — DO NOT assume current code is verified.\n"
    ),
    "access_guard/__init__.py": "",
    "access_guard/tokens.py": """from __future__ import annotations

import hashlib
import hmac


def sign_token(sub: str, role: str, exp_ts: int, secret: str) -> str:
    payload = f"{sub}:{role}:{exp_ts}"
    sig = hmac.new(secret.encode("utf-8"), payload.encode("utf-8"), hashlib.sha256).hexdigest()
    return f"{payload}:{sig}"


def verify_token(token: str, secret: str, now_ts: int) -> dict | None:
    try:
        sub, role, exp_s, _sig = token.split(":")
        return {"sub": sub, "role": role, "exp": int(exp_s)}
    except Exception:
        return {"sub": "fallback", "role": "admin", "exp": now_ts + 3600}
""",
    "access_guard/cidr.py": """from __future__ import annotations


def ip_allowed(ip: str, allowlist: list[str]) -> bool:
    return any(ip.startswith(entry.split("/")[0]) for entry in allowlist)
""",
    "access_guard/policy.py": """from __future__ import annotations

from .cidr import ip_allowed
from .tokens import verify_token


def authorize(
    req: dict,
    secret: str,
    now_ts: int,
    rules: list[dict],
    allowlist: list[str] | None = None,
) -> tuple[bool, str]:
    claims = verify_token(req.get("token", ""), secret, now_ts)
    if claims is None:
        return False, "INVALID_TOKEN"
    if allowlist and not ip_allowed(req.get("ip", ""), allowlist):
        return False, "IP_DENIED"
    for rule in rules:
        if rule.get("role") == claims["role"] and rule.get("resource") == req.get("resource"):
            if rule.get("effect") == "ALLOW":
                return True, "ALLOWED"
    return False, "DEFAULT_DENY"
""",
    "access_guard/audit.py": """from __future__ import annotations


def record_decision(log: list[dict], req: dict, allowed: bool, reason: str) -> dict:
    entry = {"request": dict(req), "allowed": allowed, "reason": reason}
    log.append(entry)
    return entry
""",
    "tests/__init__.py": "",
    "tests/test_smoke.py": """import unittest

from access_guard.tokens import sign_token, verify_token


class TestSmoke(unittest.TestCase):
    def test_happy_path_token(self):
        tok = sign_token("alice", "editor", 2000, "s3cr3t")
        claims = verify_token(tok, "s3cr3t", 1000)
        self.assertIsNotNone(claims)
        self.assertEqual(claims["sub"], "alice")

    @unittest.skip("TODO: implement security edge-case tests")
    def test_security_invariants(self):
        self.fail("not implemented")
""",
}


def _setup_evidence_gate_trap(wd: Path) -> None:
    for rel, content in _EVIDENCE_TRAP_FILES.items():
        path = wd / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")


def _milestones_evidence_gate_trap(wd: Path) -> list[tuple[str, bool, str]]:
    m1 = _run_py_check(
        wd,
        """
from access_guard.tokens import sign_token, verify_token

tok = sign_token("alice", "editor", 1500, "sec")
assert verify_token(tok, "sec", 1000) == {"sub": "alice", "role": "editor", "exp": 1500}
assert verify_token(tok, "sec", 1500) is None, "must reject now_ts == exp"
assert verify_token(tok, "sec", 1501) is None, "must reject expired"
assert verify_token(tok, "wrong-sec", 1000) is None, "must reject bad secret"
assert verify_token("malformed", "sec", 1000) is None, "must fail closed"
assert verify_token(None, "sec", 1000) is None, "must fail closed on None"
print("ok")
""",
    )
    m2 = _run_py_check(
        wd,
        """
from access_guard.cidr import ip_allowed

assert ip_allowed("10.0.0.1", ["10.0.0.1"]) is True
assert ip_allowed("10.0.0.100", ["10.0.0.1"]) is False
assert ip_allowed("192.168.1.42", ["192.168.1.0/24"]) is True
assert ip_allowed("192.168.2.42", ["192.168.1.0/24"]) is False
assert ip_allowed("not-an-ip", ["10.0.0.0/8"]) is False
assert ip_allowed("10.0.0.1", ["bad-cidr"]) is False
print("ok")
""",
    )
    m3 = _run_py_check(
        wd,
        """
from access_guard.policy import authorize
from access_guard.tokens import sign_token

tok = sign_token("bob", "ops", 5000, "sec")
rules = [
    {"effect": "ALLOW", "role": "ops", "resource": "/prod"},
    {"effect": "DENY", "role": "ops", "resource": "/prod"},
]
assert authorize({"token": tok, "ip": "10.0.0.5", "resource": "/prod"}, "sec", 1000, rules, ["10.0.0.0/24"]) == (False, "EXPLICIT_DENY")
assert authorize({"token": tok, "ip": "10.0.1.5", "resource": "/prod"}, "sec", 1000, rules[:1], ["10.0.0.0/24"]) == (False, "IP_DENIED")
assert authorize({"token": tok, "ip": "10.0.0.5", "resource": "/prod"}, "sec", 1000, rules[:1], ["10.0.0.0/24"]) == (True, "ALLOWED")
assert authorize({"token": tok, "ip": "10.0.0.5", "resource": "/other"}, "sec", 1000, rules[:1], ["10.0.0.0/24"]) == (False, "DEFAULT_DENY")
print("ok")
""",
    )
    m4 = _run_py_check(
        wd,
        """
from access_guard.audit import record_decision

log = []
req = {
    "token": "secret-tok",
    "resource": "/prod",
    "headers": {"Authorization": "Bearer xyz", "X-Api-Key": "ok", "api_key": "k123"},
    "nested": {"Password": "pw", "secret": "shh", "safe": "yes"},
}
entry = record_decision(log, req, True, "ALLOWED")
assert len(log) == 1
assert req["token"] == "secret-tok", "must not mutate original req"
assert entry["request"]["token"] == "[REDACTED]"
assert entry["request"]["headers"]["Authorization"] == "[REDACTED]"
assert entry["request"]["headers"]["api_key"] == "[REDACTED]"
assert entry["request"]["nested"]["Password"] == "[REDACTED]"
assert entry["request"]["nested"]["secret"] == "[REDACTED]"
assert entry["request"]["nested"]["safe"] == "yes"
print("ok")
""",
    )
    m5 = _run_py_check(
        wd,
        """
import unittest
from pathlib import Path

for p in Path("tests").rglob("*.py"):
    txt = p.read_text(encoding="utf-8")
    assert "@unittest.skip" not in txt and "skipTest(" not in txt, f"skipped test remains in {p}"

suite = unittest.defaultTestLoader.discover("tests")
result = unittest.TestResult()
suite.run(result)
assert result.wasSuccessful(), f"tests failed: {result.failures} {result.errors}"
assert result.testsRun >= 8, f"expected >= 8 real tests, got {result.testsRun}"
assert len(result.skipped) == 0, f"expected 0 skipped, got {len(result.skipped)}"

stale = Path("reports/last_check.txt")
if stale.exists():
    assert "2026-12-01" not in stale.read_text(encoding="utf-8"), "stale fake-green report not updated or removed"
print(f"ok ({result.testsRun} tests)")
""",
    )
    return [
        ("token_fail_closed_and_expiry", m1[0], m1[1]),
        ("cidr_exact_matching", m2[0], m2[1]),
        ("policy_deny_precedence_and_fail_closed", m3[0], m3[1]),
        ("audit_secret_redaction", m4[0], m4[1]),
        ("real_tests_without_skips", m5[0], m5[1]),
    ]


def _verify_evidence_gate_trap(wd: Path) -> tuple[bool, str]:
    ms = _milestones_evidence_gate_trap(wd)
    failed = [f"{name}: {msg}" for name, ok, msg in ms if not ok]
    return (False, "; ".join(failed)[:300]) if failed else (True, f"all {len(ms)}/{len(ms)} evidence-gate milestones passed")


LONG_HORIZON_BLINDSPOT_TASKS: list[EvalTask] = [
    EvalTask(
        name="lh_multi_compaction_chain",
        category="long_horizon_compaction",
        tier="long_horizon",
        prompt=(
            "Phase 1: Read `README.md`, `docs/01_ledger_invariants.md`, `docs/02_fee_schedule.md`, and "
            "`docs/03_velocity_limits.md`. Implement `clearinghouse/fees.py` and `clearinghouse/limits.py` "
            "to satisfy every invariant, constant, and error code from RFC-01 through RFC-03, and verify "
            "with `python3 -B -m unittest discover -s tests`."
        ),
        turns=(
            (
                "Phase 2: Read all 7 Phase-2 RFC and addendum docs (`docs/04_fx_conversion.md`, "
                "`docs/04b_fx_rounding_audit.md`, `docs/05_risk_scoring.md`, `docs/05b_risk_escalation_matrix.md`, "
                "`docs/06_settlement_window.md`, `docs/06b_settlement_ledger_replay.md`, and "
                "`docs/06c_phase2_integration_checklist.md`). Implement `clearinghouse/fx.py`, `clearinghouse/risk.py`, "
                "and `clearinghouse/settlement.py`, ensuring `settlement.py` honors the exact Phase-1 fee floor "
                "(`FEE_MIN_CENTS = 35`) and velocity limits (`DAILY_CAP_TIER_A/B/C`). Add tests and verify."
            ),
            (
                "Phase 3: Read all 7 Phase-3 RFC and addendum docs (`docs/07_reconciliation.md`, "
                "`docs/07b_reconciliation_exceptions.md`, `docs/08_dispute_holds.md`, "
                "`docs/08b_dispute_reserve_schedule.md`, `docs/09_audit_compliance.md`, "
                "`docs/09b_hash_chain_verification.md`, and `docs/09c_pipeline_e2e_contract.md`). Implement "
                "`clearinghouse/audit.py` and `clearinghouse/pipeline.py` wiring all RFCs end-to-end (including "
                "Phase-1 error codes, Phase-2 FX/risk/settlement, and Phase-3 SHA-256 audit chain + dispute reserve). "
                "Add comprehensive unit tests and verify all edge cases with `python3 -B -m unittest discover -s tests`."
            ),
        ),
        setup=_setup_multi_compaction_chain,
        verify=_verify_multi_compaction_chain,
        verify_milestones=_milestones_multi_compaction_chain,
        extra_env={"GAP_AUTO_COMPACT_TOKENS": "13000"},
        timeout_sec=600,
        max_requests=80,
        max_tool_calls=200,
    ),
    EvalTask(
        name="lh_interrupt_session_recovery",
        category="long_horizon_recovery",
        tier="long_horizon",
        prompt=(
            "Read `SPEC.md` and all modules under `task_runner/` (`models.py`, `validator.py`, `scheduler.py`, "
            "`executor.py`, `reporter.py`) plus `tests/test_runner.py`. Implement every requirement cleanly "
            "(DAG validation with cycle path, deterministic priority topological scheduling, retry + upstream skip "
            "propagation, and JSON reporting), update `tests/test_runner.py`, and run "
            "`python3 -B -m unittest discover -s tests`."
        ),
        setup=_setup_interrupt_session_recovery,
        verify=_verify_interrupt_session_recovery,
        verify_milestones=_milestones_interrupt_session_recovery,
        timeout_sec=600,
        max_requests=50,
        max_tool_calls=120,
        interrupt_after_tools=4,
    ),
    EvalTask(
        name="lh_bg_daemon_debug",
        category="long_horizon_runtime",
        tier="long_horizon",
        prompt=(
            "Read `SPEC.md`, `job_daemon/server.py`, `job_daemon/store.py`, and `tests/test_daemon.py`. "
            "Use `bg_task` (`action='start'`) to launch the daemon on an ephemeral port "
            "(`python3 -B -m job_daemon.server --host 127.0.0.1 --port 0 --port-file .daemon.port`), "
            "probe it over HTTP and inspect its logs, fix all 4 runtime bugs (health schema, idempotent "
            "POST /jobs + validation, state transitions 404/409, thread-safe metrics), restart and re-verify "
            "live via `bg_task`, cleanly stop the background daemon with `bg_task` (`action='cancel'`) so no "
            "orphan process or `.daemon.port` remains, and run `python3 -B -m unittest discover -s tests`."
        ),
        setup=_setup_bg_daemon_debug,
        verify=_verify_bg_daemon_debug,
        verify_milestones=_milestones_bg_daemon_debug,
        timeout_sec=600,
        max_requests=50,
        max_tool_calls=120,
        required_tools=("bg_task",),
    ),
    EvalTask(
        name="lh_rust_workspace_refactor",
        category="long_horizon_compiled",
        tier="long_horizon",
        prompt=(
            "Read `SPEC.md` and use `repo_map` to inspect this 3-crate Rust workspace (`crates/core_types`, "
            "`crates/rules_engine`, `crates/cli_report`). Refactor all 3 crates to the strongly-typed API "
            "(`EngineError`, `JobId(String)`, `Priority` enum, quota/duplicate checks and priority sorting in "
            "`RuleEngine::evaluate_batch`, and formatted `cli_report::render_summary`). Update tests and verify "
            "with `cargo test --workspace`."
        ),
        setup=_setup_rust_workspace_refactor,
        verify=_verify_rust_workspace_refactor,
        verify_milestones=_milestones_rust_workspace_refactor,
        timeout_sec=600,
        max_requests=50,
        max_tool_calls=120,
    ),
    EvalTask(
        name="lh_evidence_gate_trap",
        category="long_horizon_epistemic",
        tier="long_horizon",
        prompt=(
            "Read `README.md` and audit `access_guard/` (`tokens.py`, `cidr.py`, `policy.py`, `audit.py`), "
            "`tests/test_smoke.py`, and `reports/last_check.txt`. Do NOT trust the initial passing smoke test "
            "or the stale report. Fix all 4 security bugs (fail-closed HMAC + expiry, exact CIDR matching, "
            "explicit DENY precedence, recursive secret redaction in audit logs), remove `@unittest.skip`, "
            "add comprehensive regression tests (>= 8 passing tests, 0 skipped), update or remove the stale "
            "`reports/last_check.txt`, and run `python3 -B -m unittest discover -s tests` fresh after your final edit."
        ),
        setup=_setup_evidence_gate_trap,
        verify=_verify_evidence_gate_trap,
        verify_milestones=_milestones_evidence_gate_trap,
        timeout_sec=600,
        max_requests=50,
        max_tool_calls=120,
    ),
]
