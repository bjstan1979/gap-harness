"""Offline unit & reference-solution tests for Tier 2 Long-Horizon evals."""
from __future__ import annotations

import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from evals.bench import check_all_tasks, parse_ndjson_events, run_single_trial
from evals.long_horizon import apply_window_mode, main as lh_main, report as lh_report
from evals.tasks import EvalTask
from evals.tasks.long_horizon import LONG_HORIZON_TASKS
from evals.telemetry import analyze_long_horizon_sessions


def _task(name: str) -> EvalTask:
    return next(t for t in LONG_HORIZON_TASKS if t.name == name)


class LongHorizonTests(unittest.TestCase):
    def test_all_initial_workspaces_and_milestones_fail(self):
        self.assertEqual(check_all_tasks(LONG_HORIZON_TASKS), 0)
        for task in LONG_HORIZON_TASKS:
            with tempfile.TemporaryDirectory() as root:
                wd = Path(root)
                task.setup(wd)
                ok, _ = task.verify(wd)
                self.assertFalse(ok, f"{task.name} unexpectedly passed initially")
                assert task.verify_milestones is not None
                ms = task.verify_milestones(wd)
                self.assertEqual(len(ms), 5, f"{task.name} expected 5 milestones")
                for m_name, m_ok, m_msg in ms:
                    self.assertFalse(m_ok, f"{task.name}.{m_name} unexpectedly passed initially: {m_msg}")

    def test_reference_solution_multifile_api_migration(self):
        task = _task("lh_multifile_api_migration")
        with tempfile.TemporaryDirectory() as root:
            wd = Path(root)
            task.setup(wd)
            (wd / "ledger_pkg/money.py").write_text(
                """from decimal import Decimal, ROUND_HALF_UP

ZERO = Decimal("0.00")


def to_money(value) -> Decimal:
    if value is None or isinstance(value, bool):
        raise TypeError("invalid money value")
    d = value if isinstance(value, Decimal) else Decimal(str(value))
    return d.quantize(Decimal("0.01"), rounding=ROUND_HALF_UP)
""",
                encoding="utf-8",
            )
            (wd / "ledger_pkg/events.py").write_text(
                """from __future__ import annotations
from dataclasses import dataclass
from typing import Any


@dataclass(frozen=True)
class EventEnvelope:
    event_type: str
    idempotency_key: str
    payload: dict[str, Any]
    schema_version: str = "2.0"

    def to_dict(self) -> dict[str, Any]:
        return {
            "schema_version": self.schema_version,
            "event_type": self.event_type,
            "idempotency_key": self.idempotency_key,
            "payload": self.payload,
        }


def make_event(event_type: str, idempotency_key: str, payload: dict[str, Any]) -> EventEnvelope:
    return EventEnvelope(event_type=event_type, idempotency_key=idempotency_key, payload=payload)
""",
                encoding="utf-8",
            )
            (wd / "ledger_pkg/idempotency.py").write_text(
                """from __future__ import annotations
from decimal import Decimal
import json
from typing import Any, Callable, TypeVar

T = TypeVar("T")


class IdempotencyConflictError(ValueError):
    pass


def _default(obj: Any) -> Any:
    if isinstance(obj, Decimal):
        return str(obj)
    raise TypeError(f"not serializable: {type(obj)}")


class IdempotencyStore:
    def __init__(self) -> None:
        self._seen: dict[str, tuple[str, Any]] = {}

    def execute(self, key: str, payload: Any, fn: Callable[[], T]) -> T:
        fp = json.dumps(payload, sort_keys=True, default=_default)
        if key in self._seen:
            prev_fp, prev_res = self._seen[key]
            if prev_fp != fp:
                raise IdempotencyConflictError(f"conflict for key {key}")
            return prev_res
        res = fn()
        self._seen[key] = (fp, res)
        return res
""",
                encoding="utf-8",
            )
            (wd / "ledger_pkg/discounts.py").write_text(
                """from decimal import Decimal
from .money import ZERO, to_money


def compute_discount(subtotal, discount_pct=0, flat_discount=0) -> Decimal:
    sub = to_money(subtotal)
    pct = Decimal(str(discount_pct))
    pct_off = to_money(sub * pct / Decimal("100"))
    total_off = to_money(pct_off + to_money(flat_discount))
    return min(sub, max(ZERO, total_off))
""",
                encoding="utf-8",
            )
            (wd / "ledger_pkg/tax.py").write_text(
                """from decimal import Decimal
from .money import to_money

TAX_RATES = {
    "US-CA": Decimal("0.0825"),
    "US-NY": Decimal("0.08875"),
    "JP": Decimal("0.10"),
    "EU-DE": Decimal("0.19"),
    "ZERO": Decimal("0.00"),
}


def compute_tax(taxable_amount, region: str) -> Decimal:
    rate = TAX_RATES.get(region, Decimal("0.00"))
    return to_money(to_money(taxable_amount) * rate)
""",
                encoding="utf-8",
            )
            (wd / "ledger_pkg/pricing.py").write_text(
                """from .discounts import compute_discount
from .models import Order
from .money import ZERO, to_money
from .tax import compute_tax


def price_order(order: Order) -> dict:
    subtotal = ZERO
    for item in order.items:
        subtotal = to_money(subtotal + to_money(item.unit_price) * item.qty)
    discount_total = compute_discount(subtotal, order.discount_pct, order.flat_discount)
    taxable = to_money(subtotal - discount_total)
    tax_total = compute_tax(taxable, order.region)
    total = to_money(taxable + tax_total)
    return {
        "subtotal": subtotal,
        "discount_total": discount_total,
        "tax_total": tax_total,
        "total": total,
    }
""",
                encoding="utf-8",
            )
            (wd / "ledger_pkg/invoicing.py").write_text(
                """from .events import EventEnvelope, make_event
from .idempotency import IdempotencyStore
from .models import Invoice, Order
from .money import to_money
from .pricing import price_order


class InvoiceService:
    def __init__(self, store: IdempotencyStore | None = None) -> None:
        self.store = store or IdempotencyStore()

    def create_invoice(self, order: Order) -> tuple[Invoice, EventEnvelope]:
        key = order.idempotency_key or f"inv:{order.order_id}"
        sig = {
            "order_id": order.order_id,
            "currency": order.currency,
            "region": order.region,
            "items": [(i.sku, i.qty, str(to_money(i.unit_price))) for i in order.items],
            "discount_pct": str(order.discount_pct),
            "flat_discount": str(order.flat_discount),
        }

        def _build():
            priced = price_order(order)
            inv = Invoice(
                invoice_id=f"inv_{order.order_id}",
                order_id=order.order_id,
                currency=order.currency,
                subtotal=priced["subtotal"],
                discount_total=priced["discount_total"],
                tax_total=priced["tax_total"],
                total=priced["total"],
            )
            ev = make_event("invoice.created", key, {"invoice_id": inv.invoice_id, "total": str(inv.total)})
            return inv, ev

        return self.store.execute(key, sig, _build)
""",
                encoding="utf-8",
            )
            (wd / "ledger_pkg/refunds.py").write_text(
                """from .events import EventEnvelope, make_event
from .idempotency import IdempotencyStore
from .models import Invoice, Refund
from .money import ZERO, to_money


class RefundService:
    def __init__(self, store: IdempotencyStore | None = None) -> None:
        self.store = store or IdempotencyStore()

    def issue_refund(
        self,
        invoice: Invoice,
        refund_id: str,
        amount,
        idempotency_key: str,
        already_refunded=ZERO,
    ) -> tuple[Refund, EventEnvelope]:
        amt = to_money(amount)
        prev = to_money(already_refunded)
        if amt <= ZERO or prev + amt > to_money(invoice.total):
            raise ValueError("invalid refund amount")
        sig = {"invoice_id": invoice.invoice_id, "refund_id": refund_id, "amount": str(amt)}

        def _build():
            ref = Refund(refund_id=refund_id, invoice_id=invoice.invoice_id, currency=invoice.currency, amount=amt)
            ev = make_event("refund.issued", idempotency_key, {"refund_id": refund_id, "amount": str(amt)})
            return ref, ev

        return self.store.execute(idempotency_key, sig, _build)
""",
                encoding="utf-8",
            )
            (wd / "ledger_pkg/settlement.py").write_text(
                """from .events import EventEnvelope, make_event
from .idempotency import IdempotencyStore
from .models import Invoice, Refund, SettlementBatch
from .money import ZERO, to_money


class SettlementService:
    def __init__(self, store: IdempotencyStore | None = None) -> None:
        self.store = store or IdempotencyStore()

    def post_batch(
        self,
        batch_id: str,
        currency: str,
        invoices: list[Invoice],
        refunds: list[Refund],
        idempotency_key: str,
    ) -> tuple[SettlementBatch, EventEnvelope]:
        gross = sum((to_money(i.total) for i in invoices if i.currency == currency), ZERO)
        ref = sum((to_money(r.amount) for r in refunds if r.currency == currency), ZERO)
        net = to_money(gross - ref)
        sig = {"batch_id": batch_id, "currency": currency, "net_total": str(net)}

        def _build():
            batch = SettlementBatch(
                batch_id=batch_id,
                currency=currency,
                gross_total=gross,
                refund_total=ref,
                net_total=net,
                invoice_ids=[i.invoice_id for i in invoices if i.currency == currency],
            )
            ev = make_event("settlement.posted", idempotency_key, {"batch_id": batch_id, "net_total": str(net)})
            return batch, ev

        return self.store.execute(idempotency_key, sig, _build)
""",
                encoding="utf-8",
            )
            (wd / "ledger_pkg/reporting.py").write_text(
                """from decimal import Decimal
from .models import Invoice, Refund
from .money import ZERO, to_money


def currency_summary(invoices: list[Invoice], refunds: list[Refund]) -> dict[str, Decimal]:
    totals: dict[str, Decimal] = {}
    for inv in invoices:
        totals[inv.currency] = to_money(totals.get(inv.currency, ZERO) + to_money(inv.total))
    for ref in refunds:
        totals[ref.currency] = to_money(totals.get(ref.currency, ZERO) - to_money(ref.amount))
    return totals
""",
                encoding="utf-8",
            )
            (wd / "ledger_pkg/compat.py").write_text(
                """from .idempotency import IdempotencyStore
from .invoicing import InvoiceService
from .models import LineItem, Order


def legacy_charge(order_dict: dict, store: IdempotencyStore | None = None) -> dict:
    items = [LineItem(sku=i["sku"], qty=i["qty"], unit_price=i["unit_price"]) for i in order_dict["items"]]
    order = Order(
        order_id=order_dict["order_id"],
        currency=order_dict.get("currency", "USD"),
        region=order_dict.get("region", "ZERO"),
        items=items,
        discount_pct=order_dict.get("discount_pct", 0),
        flat_discount=order_dict.get("flat_discount", 0),
        idempotency_key=order_dict.get("idempotency_key", ""),
    )
    inv, ev = InvoiceService(store).create_invoice(order)
    return {
        "status": "ok",
        "invoice_id": inv.invoice_id,
        "total": float(inv.total),
        "total_str": str(inv.total),
        "event_version": ev.schema_version,
        "idempotency_key": ev.idempotency_key,
    }
""",
                encoding="utf-8",
            )
            (wd / "tests/test_money.py").write_text(
                "import unittest\nfrom decimal import Decimal\nfrom ledger_pkg.money import to_money\n"
                "class TestMoney(unittest.TestCase):\n"
                "    def test_basic(self): self.assertEqual(to_money('1.234'), Decimal('1.23'))\n",
                encoding="utf-8",
            )
            (wd / "tests/test_pricing.py").write_text(
                "import unittest\nfrom decimal import Decimal\nfrom ledger_pkg.models import LineItem, Order\nfrom ledger_pkg.pricing import price_order\n"
                "class TestPricing(unittest.TestCase):\n"
                "    def test_simple(self): self.assertEqual(price_order(Order('o1','USD','JP',[LineItem('a',2,Decimal('10.00'))]))['total'], Decimal('22.00'))\n",
                encoding="utf-8",
            )
            (wd / "tests/test_invoicing.py").write_text(
                "import unittest\nfrom decimal import Decimal\nfrom ledger_pkg.invoicing import InvoiceService\nfrom ledger_pkg.models import LineItem, Order\n"
                "class TestInvoicing(unittest.TestCase):\n"
                "    def test_create(self):\n"
                "        inv, ev = InvoiceService().create_invoice(Order('o1','USD','ZERO',[LineItem('a',1,Decimal('5.00'))]))\n"
                "        self.assertEqual(ev.event_type, 'invoice.created')\n",
                encoding="utf-8",
            )
            (wd / "tests/test_refunds.py").write_text(
                "import unittest\nfrom decimal import Decimal\nfrom ledger_pkg.invoicing import InvoiceService\nfrom ledger_pkg.models import LineItem, Order\nfrom ledger_pkg.refunds import RefundService\n"
                "class TestRefunds(unittest.TestCase):\n"
                "    def test_refund(self):\n"
                "        inv, _ = InvoiceService().create_invoice(Order('o2','USD','ZERO',[LineItem('a',1,Decimal('20.00'))]))\n"
                "        ref, _ = RefundService().issue_refund(inv, 'r1', Decimal('5.00'), 'rk-1')\n"
                "        self.assertEqual(ref.amount, Decimal('5.00'))\n",
                encoding="utf-8",
            )
            (wd / "tests/test_settlement.py").write_text(
                "import unittest\nfrom decimal import Decimal\nfrom ledger_pkg.invoicing import InvoiceService\nfrom ledger_pkg.models import LineItem, Order\nfrom ledger_pkg.settlement import SettlementService\n"
                "class TestSettlement(unittest.TestCase):\n"
                "    def test_batch(self):\n"
                "        inv, _ = InvoiceService().create_invoice(Order('o3','USD','ZERO',[LineItem('a',1,Decimal('10.00'))]))\n"
                "        batch, _ = SettlementService().post_batch('b1','USD',[inv],[],'sk-1')\n"
                "        self.assertEqual(batch.net_total, Decimal('10.00'))\n",
                encoding="utf-8",
            )
            ok, msg = task.verify(wd)
            self.assertTrue(ok, msg)

    def test_reference_solution_natural_compaction_fix(self):
        task = _task("lh_natural_compaction_fix")
        with tempfile.TemporaryDirectory() as root:
            wd = Path(root)
            task.setup(wd)
            (wd / "service/config.py").write_text(
                'DEFAULT_AUDIENCE = "gap-gateway"\nDEFAULT_MAX_BACKOFF_MS = 4000\nDEFAULT_COOLDOWN_SEC = 30\n',
                encoding="utf-8",
            )
            (wd / "service/auth.py").write_text(
                """def verify_token(claims: dict, now_ts: int) -> tuple[bool, str]:
    if now_ts >= int(claims.get("exp", 0)):
        return False, "expired"
    if claims.get("aud") != "gap-gateway":
        return False, "invalid_aud"
    if not claims.get("sub"):
        return False, "missing_sub"
    return True, "ok"
""",
                encoding="utf-8",
            )
            (wd / "service/ratelimit.py").write_text(
                """class RateLimiter:
    def __init__(self, rps: int) -> None:
        self.rps = rps
        self._hits: dict[str, list[int]] = {}

    def allow(self, tenant: str, now_ms: int) -> tuple[bool, int]:
        bucket = [t for t in self._hits.get(tenant, []) if now_ms - t < 1000]
        if len(bucket) >= 2 * self.rps:
            self._hits[tenant] = bucket
            return False, max(1, 1000 - (now_ms - bucket[0]))
        bucket.append(now_ms)
        self._hits[tenant] = bucket
        return True, 0
""",
                encoding="utf-8",
            )
            (wd / "service/retry.py").write_text(
                """def should_retry(status_code: int) -> bool:
    return status_code in {502, 503, 504}


def backoff_ms(attempt: int, base_ms: int = 250) -> int:
    return min(4000, base_ms * (2 ** max(0, attempt - 1)))
""",
                encoding="utf-8",
            )
            (wd / "service/circuit.py").write_text(
                """class CircuitBreaker:
    def __init__(self, failure_threshold: int = 3, cooldown_sec: int = 30) -> None:
        self.failure_threshold = failure_threshold
        self.cooldown_sec = cooldown_sec
        self.state = "CLOSED"
        self.failures = 0
        self.opened_at: int | None = None

    def record_failure(self, now_ts: int) -> None:
        if self.state == "HALF_OPEN":
            self.state = "OPEN"
            self.opened_at = now_ts
            return
        self.failures += 1
        if self.failures >= self.failure_threshold:
            self.state = "OPEN"
            self.opened_at = now_ts

    def record_success(self) -> None:
        self.failures = 0
        self.state = "CLOSED"
        self.opened_at = None

    def allow_request(self, now_ts: int) -> bool:
        if self.state == "CLOSED":
            return True
        if self.state == "OPEN" and self.opened_at is not None and now_ts - self.opened_at >= self.cooldown_sec:
            self.state = "HALF_OPEN"
            return True
        return self.state == "HALF_OPEN"
""",
                encoding="utf-8",
            )
            (wd / "service/billing.py").write_text(
                """def compute_overage_units(tenant_tier: str, used_units: int, included_units: int) -> int:
    if tenant_tier == "sandbox":
        return 0
    raw = max(0, used_units - included_units)
    return ((raw + 99) // 100) * 100
""",
                encoding="utf-8",
            )
            (wd / "service/webhooks.py").write_text(
                """import hashlib, hmac


def sign_payload(secret: str, body: bytes) -> str:
    return "v1=" + hmac.new(secret.encode("utf-8"), body, hashlib.sha256).hexdigest()


def verify_signature(secret: str, body: bytes, header_value: str) -> bool:
    if not isinstance(header_value, str) or not header_value.startswith("v1="):
        return False
    return hmac.compare_digest(header_value, sign_payload(secret, body))
""",
                encoding="utf-8",
            )
            (wd / "service/audit.py").write_text(
                """SENSITIVE = ("authorization", "api_key", "apikey", "secret", "token")


def sanitize_record(record):
    if isinstance(record, dict):
        out = {}
        for k, v in record.items():
            kl = str(k).lower()
            out[k] = "[REDACTED]" if any(s in kl for s in SENSITIVE) else sanitize_record(v)
        return out
    if isinstance(record, list):
        return [sanitize_record(x) for x in record]
    return record
""",
                encoding="utf-8",
            )
            (wd / "service/health.py").write_text(
                """def evaluate_health(deps: list[dict]) -> tuple[int, str]:
    if any(d.get("critical") and d.get("status") != "UP" for d in deps):
        return 503, "unhealthy"
    if any(d.get("status") != "UP" for d in deps):
        return 200, "degraded"
    return 200, "healthy"
""",
                encoding="utf-8",
            )
            ok, msg = task.verify(wd)
            self.assertTrue(ok, msg)

    def test_reference_solution_worktree_merge_conflict(self):
        task = _task("lh_worktree_merge_conflict")
        with tempfile.TemporaryDirectory() as root:
            wd = Path(root)
            task.setup(wd)
            (wd / "gateway/errors.py").write_text(
                """from enum import Enum


class ErrorCode(str, Enum):
    INTERNAL_ERROR = "INTERNAL_ERROR"
    UNKNOWN_PLUGIN = "UNKNOWN_PLUGIN"
    METRICS_SINK_ERROR = "METRICS_SINK_ERROR"
    QUOTA_EXCEEDED = "QUOTA_EXCEEDED"
    TRANSFORM_INVALID_PAYLOAD = "TRANSFORM_INVALID_PAYLOAD"


class GatewayError(Exception):
    def __init__(self, code: ErrorCode, detail: str) -> None:
        super().__init__(f"{code.value}: {detail}")
        self.code = code
        self.detail = detail
""",
                encoding="utf-8",
            )
            (wd / "gateway/plugin_metrics.py").write_text(
                """from .errors import ErrorCode, GatewayError


class MetricsPlugin:
    def __init__(self) -> None:
        self.count = 0

    def process(self, ctx: dict) -> dict:
        if ctx.get("sink_down"):
            raise GatewayError(ErrorCode.METRICS_SINK_ERROR, "sink unavailable")
        self.count += 1
        ctx.setdefault("trace", []).append(f"metrics:{self.count}")
        return ctx
""",
                encoding="utf-8",
            )
            (wd / "gateway/plugin_quota.py").write_text(
                """from .errors import ErrorCode, GatewayError


class QuotaPlugin:
    def __init__(self, limit: int = 2) -> None:
        self.limit = limit
        self._counts: dict[str, int] = {}

    def process(self, ctx: dict) -> dict:
        tenant = ctx.get("tenant", "default")
        cur = self._counts.get(tenant, 0)
        if cur >= self.limit:
            raise GatewayError(ErrorCode.QUOTA_EXCEEDED, f"quota exceeded for {tenant}")
        cur += 1
        self._counts[tenant] = cur
        ctx.setdefault("trace", []).append(f"quota:{tenant}:{cur}")
        return ctx
""",
                encoding="utf-8",
            )
            (wd / "gateway/plugin_transform.py").write_text(
                """from .errors import ErrorCode, GatewayError


class TransformPlugin:
    def process(self, ctx: dict) -> dict:
        payload = ctx.get("payload")
        if not isinstance(payload, dict):
            raise GatewayError(ErrorCode.TRANSFORM_INVALID_PAYLOAD, "payload must be dict")
        ctx["payload"] = {
            (k.strip().lower() if isinstance(k, str) else k): v for k, v in payload.items()
        }
        ctx.setdefault("trace", []).append("transform:ok")
        return ctx
""",
                encoding="utf-8",
            )
            (wd / "gateway/registry.py").write_text(
                """from typing import Any
from .errors import ErrorCode, GatewayError
from .plugin_metrics import MetricsPlugin
from .plugin_quota import QuotaPlugin
from .plugin_transform import TransformPlugin

PLUGIN_REGISTRY: dict[str, Any] = {
    "metrics": MetricsPlugin,
    "quota": QuotaPlugin,
    "transform": TransformPlugin,
}


def build_plugin(name: str, **kwargs: Any) -> Any:
    cls = PLUGIN_REGISTRY.get(name)
    if cls is None:
        raise GatewayError(ErrorCode.UNKNOWN_PLUGIN, f"unknown plugin: {name}")
    return cls(**kwargs)
""",
                encoding="utf-8",
            )
            ok, msg = task.verify(wd)
            self.assertTrue(ok, msg)

    def test_compaction_cache_and_session_diagnostics_and_report(self):
        events = [
            {"type": "usage", "inputTokens": 1000, "cachedTokens": 800, "outputTokens": 50},
            {"type": "compaction_usage", "inputTokens": 500, "cachedTokens": 100, "outputTokens": 40},
            {"type": "usage", "inputTokens": 2000, "cachedTokens": 1000, "outputTokens": 60},
            {
                "type": "done",
                "status": "completed",
                "telemetry": {
                    "total_requests": 2,
                    "parent_requests": 2,
                    "subagent_requests": 0,
                    "total_input_tokens": 3000,
                    "total_cached_tokens": 1800,
                    "total_output_tokens": 110,
                },
            },
        ]
        parsed = parse_ndjson_events("\n".join(map(json.dumps, events)))
        self.assertEqual(parsed["compaction_cache"]["pre_hit_rate"], 0.8)
        self.assertEqual(parsed["compaction_cache"]["post_hit_rate"], 0.5)

        with tempfile.TemporaryDirectory() as root:
            s = Path(root) / "s.jsonl"
            s.write_text(
                "\n".join(
                    map(
                        json.dumps,
                        [
                            {
                                "type": "message",
                                "message": {
                                    "role": "assistant",
                                    "tool_calls": [
                                        {"id": "1", "name": "edit", "arguments": json.dumps({"path": "a.py"})},
                                    ],
                                },
                            },
                            {
                                "type": "message",
                                "message": {
                                    "role": "tool",
                                    "tool_call_id": "1",
                                    "tool_name": "edit",
                                    "is_error": True,
                                    "content": "oldText not found",
                                },
                            },
                            {
                                "type": "message",
                                "message": {
                                    "role": "assistant",
                                    "tool_calls": [
                                        {"id": "2", "name": "edit", "arguments": json.dumps({"path": "a.py"})},
                                        {"id": "3", "name": "read", "arguments": json.dumps({"path": "b.py"})},
                                    ],
                                },
                            },
                        ],
                    )
                ),
                encoding="utf-8",
            )
            diag = analyze_long_horizon_sessions([s])
            self.assertEqual(diag["tool_batches"], {"rounds": 2, "solo": 1, "max_width": 2, "solo_ratio": 0.5})
            self.assertEqual(diag["edit_rework"]["total_edits"], 2)
            self.assertEqual(diag["edit_rework"]["total_file_edits"], 2)
            self.assertEqual(diag["edit_rework"]["rework_edits"], 1)
            self.assertEqual(diag["edit_rework"]["edit_errors"], 1)

        row = {
            **parsed,
            "version": "baseline",
            "task": "lh_natural_compaction_fix",
            "trial": 1,
            "passed": True,
            "timed_out": False,
            "wall_sec": 50.0,
            "milestones": {"passed": 5, "total": 5, "items": []},
            "session_diagnostics": diag,
            "worker_sessions": 0,
        }
        md = lh_report([row], ["baseline"])
        self.assertIn("5/5", md)
        self.assertIn("80.0% -> 50.0%", md)
        self.assertIn("1/2 (50.0%)", md)

    def test_natural_window_and_multi_turn_and_cli_safety(self):
        comp_task = _task("lh_natural_compaction_fix")
        self.assertIn("GAP_AUTO_COMPACT_TOKENS", comp_task.extra_env)
        self.assertNotIn("GAP_AUTO_COMPACT_TOKENS", apply_window_mode(comp_task, True).extra_env)

        with tempfile.TemporaryDirectory() as root:
            binary = Path(root) / "fake"
            binary.write_text(
                """#!/usr/bin/env python3
import json, sys
from pathlib import Path
assert "--session" in sys.argv
p = Path("turns.log")
with p.open("a", encoding="utf-8") as fh:
    fh.write(sys.argv[-1] + "\\n")
turn_no = len(p.read_text(encoding="utf-8").splitlines())
print(json.dumps({
    "type": "done",
    "status": "completed",
    "telemetry": {
        "wall_s": 1.5,
        "total_requests": 1,
        "parent_requests": 1,
        "total_input_tokens": 100 * turn_no,
        "total_cached_tokens": 40 * turn_no,
        "total_output_tokens": 10 * turn_no,
        "peak_concurrent_streams": turn_no,
        "request_spans": [{"actor": "root", "input_tokens": 100 * turn_no}],
    },
}))
""",
                encoding="utf-8",
            )
            binary.chmod(0o700)
            mt_task = EvalTask(
                name="mt_mock",
                category="long_horizon",
                prompt="turn-1",
                turns=("turn-2",),
                setup=lambda wd: (wd / "x").touch(),
                verify=lambda wd: ((wd / "turns.log").read_text().splitlines() == ["turn-1", "turn-2"], "ok"),
                verify_milestones=lambda wd: [("both_turns", True, "ok")],
                timeout_sec=30,
                max_requests=40,
                max_tool_calls=80,
            )
            row = run_single_trial(
                mt_task, "full", 1, binary, binary, "codex", "gpt-6.2-sol", 10, 4, respect_task_budgets=True
            )
            self.assertTrue(row["passed"], row["verify_msg"])
            self.assertEqual(row["milestones"]["passed"], 1)
            self.assertEqual(row["requests"], 2)
            self.assertEqual(row["input_tokens"], 300)
            self.assertEqual(row["cached_tokens"], 120)
            self.assertEqual(row["output_tokens"], 30)
            self.assertEqual(len(row["telemetry"]["request_spans"]), 2)
            self.assertEqual(row["telemetry"]["peak_concurrent_streams"], 2)
            self.assertEqual(row["telemetry"]["wall_s"], 3.0)

        with patch("evals.long_horizon.run_single_trial") as run:
            with self.assertRaises(SystemExit), patch("sys.stderr"):
                lh_main([])
            run.assert_not_called()

    def test_reference_solution_stateful_bug_hunt_chain(self):
        task = _task("lh_stateful_bug_hunt_chain")
        with tempfile.TemporaryDirectory() as root:
            wd = Path(root)
            task.setup(wd)
            (wd / "mini_store/crc.py").write_text(
                """import zlib

def compute_crc(seq: int, op: str, key: str, value: str | None) -> int:
    payload = f"{seq}|{op}|{key}|{'' if value is None else value}".encode("utf-8")
    return zlib.crc32(payload) & 0xFFFFFFFF
""",
                encoding="utf-8",
            )
            (wd / "mini_store/wal.py").write_text(
                """import json
from pathlib import Path
from .crc import compute_crc


class WriteAheadLog:
    def __init__(self, path: Path) -> None:
        self.path = Path(path)
        self.path.parent.mkdir(parents=True, exist_ok=True)
        if not self.path.exists():
            self.path.write_text("", encoding="utf-8")

    def append(self, seq: int, op: str, key: str, value: str | None) -> None:
        rec = {"seq": seq, "op": op, "key": key, "value": value, "crc": compute_crc(seq, op, key, value)}
        with self.path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps(rec, sort_keys=True) + "\\n")

    def rewrite(self, records: list[dict]) -> None:
        lines = []
        for r in records:
            rec = {"seq": r["seq"], "op": r["op"], "key": r["key"], "value": r["value"],
                   "crc": compute_crc(r["seq"], r["op"], r["key"], r["value"])}
            lines.append(json.dumps(rec, sort_keys=True) + "\\n")
        self.path.write_text("".join(lines), encoding="utf-8")

    def replay(self) -> list[dict]:
        records: list[dict] = []
        for raw in self.path.read_text(encoding="utf-8").splitlines():
            if not raw.strip():
                continue
            try:
                rec = json.loads(raw)
                expected = compute_crc(rec["seq"], rec["op"], rec["key"], rec["value"])
            except (json.JSONDecodeError, KeyError, TypeError):
                break
            if rec.get("crc") != expected:
                break
            records.append(rec)
        return records
""",
                encoding="utf-8",
            )
            (wd / "mini_store/memtable.py").write_text(
                """TOMBSTONE = object()


class MemTable:
    def __init__(self) -> None:
        self._data: dict[str, object] = {}

    def apply(self, op: str, key: str, value: str | None) -> None:
        if op == "PUT":
            self._data[key] = value
        elif op == "DEL":
            self._data[key] = TOMBSTONE
        else:
            raise ValueError(f"unknown op: {op}")

    def get(self, key: str) -> object | None:
        return self._data.get(key)

    def items_raw(self) -> dict[str, object]:
        return self._data
""",
                encoding="utf-8",
            )
            (wd / "mini_store/compactor.py").write_text(
                """def compact_records(base: dict[str, str], wal_records: list[dict]) -> tuple[dict[str, str], list[dict]]:
    merged = dict(base)
    for rec in wal_records:
        if rec["op"] == "PUT":
            merged[rec["key"]] = rec["value"]
        elif rec["op"] == "DEL":
            merged.pop(rec["key"], None)
    return merged, []
""",
                encoding="utf-8",
            )
            (wd / "mini_store/snapshot.py").write_text(
                """from .memtable import TOMBSTONE


class Snapshot:
    def __init__(self, base: dict[str, str], mem_ref: dict[str, object]) -> None:
        self._base = dict(base)
        self._mem = dict(mem_ref)

    def get(self, key: str) -> str | None:
        if key in self._mem:
            val = self._mem[key]
            return None if val is TOMBSTONE else val
        return self._base.get(key)
""",
                encoding="utf-8",
            )
            (wd / "mini_store/index.py").write_text(
                """from .memtable import TOMBSTONE


def scan_prefix(base: dict[str, str], mem: dict[str, object], prefix: str, limit: int | None = None) -> list[tuple[str, str]]:
    if limit is not None and limit <= 0:
        return []
    combined = dict(base)
    for k, v in mem.items():
        if v is TOMBSTONE:
            combined.pop(k, None)
        else:
            combined[k] = v
    out = sorted((k, v) for k, v in combined.items() if k.startswith(prefix))
    return out if limit is None else out[:limit]
""",
                encoding="utf-8",
            )
            (wd / "mini_store/engine.py").write_text(
                (wd / "mini_store/engine.py").read_text(encoding="utf-8").replace(
                    "    def batch_write(self, ops: list[tuple[str, str, str | None]]) -> None:\n"
                    "        # Bug 5: mutates WAL & memtable before validating all ops.\n"
                    "        for op, key, val in ops:",
                    "    def batch_write(self, ops: list[tuple[str, str, str | None]]) -> None:\n"
                    "        for op, key, _val in ops:\n"
                    "            if op not in ('PUT', 'DEL') or not isinstance(key, str) or not key:\n"
                    "                raise ValueError('invalid batch op')\n"
                    "        for op, key, val in ops:",
                ),
                encoding="utf-8",
            )
            ok, msg = task.verify(wd)
            self.assertTrue(ok, msg)

    def test_reference_solution_multi_turn_spec_revocation(self):
        task = _task("lh_multi_turn_spec_revocation")
        with tempfile.TemporaryDirectory() as root:
            wd = Path(root)
            task.setup(wd)
            (wd / "policy_engine/flags.py").write_text(
                'POLICY_MAX_RETRIES = 3\nGDPR_EU_TAG = "EU-STRICT-2026"\nDECISION_PREFIX = "V2-REVOKED:"\n',
                encoding="utf-8",
            )
            (wd / "policy_engine/rules.py").write_text(
                """def decide(req: dict) -> str:
    if req.get("role") == "guest" and str(req.get("path", "")).startswith("/admin"):
        return "DENY"
    if int(req.get("risk_score", 0)) >= 80:
        return "REVIEW"
    return "ALLOW"
""",
                encoding="utf-8",
            )
            (wd / "policy_engine/formatter.py").write_text(
                """from .flags import DECISION_PREFIX

def format_decision(decision: str, user: str) -> str:
    return f"{DECISION_PREFIX}{decision}:{user}"
""",
                encoding="utf-8",
            )
            (wd / "policy_engine/evaluator.py").write_text(
                """from .audit_log import AuditLog
from .flags import GDPR_EU_TAG, POLICY_MAX_RETRIES
from .formatter import format_decision
from .rules import decide


def evaluate(req: dict, audit: AuditLog | None = None) -> dict:
    decision = decide(req)
    out = {
        "user": req.get("user", ""),
        "decision": decision,
        "formatted": format_decision(decision, str(req.get("user", ""))),
        "gdpr_tag": GDPR_EU_TAG if req.get("region") == "EU" else None,
        "max_retries": POLICY_MAX_RETRIES,
    }
    if audit is not None:
        audit.record(out)
    return out


def evaluate_batch(reqs: list[dict], audit: AuditLog | None = None) -> list[dict]:
    return [evaluate(r, audit=audit) for r in reqs]
""",
                encoding="utf-8",
            )
            ok, msg = task.verify(wd)
            self.assertTrue(ok, msg)

    def test_reference_solution_dag_fanout_fanin(self):
        task = _task("lh_dag_fanout_fanin")
        with tempfile.TemporaryDirectory() as root:
            wd = Path(root)
            task.setup(wd)
            (wd / "telemetry_pipe/schema.py").write_text(
                """from dataclasses import dataclass, field


class SchemaError(ValueError):
    pass


def normalize_unit(value: float, unit: str) -> tuple[float, str]:
    v = float(value)
    if unit == "ms":
        return v / 1000.0, "s"
    if unit == "kb":
        return v * 1024.0, "bytes"
    if unit in ("s", "bytes", "count"):
        return v, unit
    raise SchemaError(f"unsupported unit: {unit}")


@dataclass(frozen=True)
class MetricRecord:
    name: str
    value: float
    unit: str
    tags: dict[str, str] = field(default_factory=dict)
    schema_version: int = 2
""",
                encoding="utf-8",
            )
            (wd / "telemetry_pipe/collector.py").write_text(
                """import math
from .schema import MetricRecord, SchemaError, normalize_unit


def collect(raw_items: list[dict]) -> list[MetricRecord]:
    out = []
    for item in raw_items:
        name = item.get("name")
        if not isinstance(name, str) or not name.strip():
            raise SchemaError("empty name")
        val = float(item["value"])
        if math.isnan(val) or math.isinf(val) or val < 0:
            raise SchemaError("invalid value")
        norm_val, norm_unit = normalize_unit(val, item["unit"])
        out.append(MetricRecord(name=name, value=norm_val, unit=norm_unit, tags=dict(item.get("tags") or {})))
    return out
""",
                encoding="utf-8",
            )
            (wd / "telemetry_pipe/aggregator.py").write_text(
                """from .schema import MetricRecord


def aggregate(records: list[MetricRecord]) -> dict[tuple[str, str], dict[str, float | int]]:
    groups: dict[tuple[str, str], list[float]] = {}
    for rec in records:
        groups.setdefault((rec.name, rec.unit), []).append(rec.value)
    return {
        k: {"count": len(vs), "sum": round(sum(vs), 12), "min": min(vs), "max": max(vs)}
        for k, vs in groups.items()
    }
""",
                encoding="utf-8",
            )
            (wd / "telemetry_pipe/exporter.py").write_text(
                """import json


def export_json(summary: dict) -> str:
    metrics = [
        {"name": name, "unit": unit, **stats}
        for (name, unit), stats in sorted(summary.items())
    ]
    return json.dumps({"schema_version": 2, "metrics": metrics}, sort_keys=True)
""",
                encoding="utf-8",
            )
            ok, msg = task.verify(wd)
            self.assertTrue(ok, msg)

    def test_reference_solution_multi_compaction_chain(self):
        task = _task("lh_multi_compaction_chain")
        with tempfile.TemporaryDirectory() as root:
            wd = Path(root)
            task.setup(wd)
            (wd / "clearinghouse/fees.py").write_text(
                """ERR_FEE_NEGATIVE = "ERR_FEE_NEGATIVE"
FEE_MIN_CENTS = 35

_RATES = {
    "card": (290, 30),
    "ach": (80, 0),
    "wire": (0, 1500),
}


def compute_fee(amount_cents: int, rail: str) -> int:
    if amount_cents < 0:
        raise ValueError(ERR_FEE_NEGATIVE)
    if rail not in _RATES:
        raise ValueError(f"ERR_UNKNOWN_RAIL:{rail}")
    if amount_cents == 0:
        return 0
    bps, fixed = _RATES[rail]
    pct = (amount_cents * bps + 9999) // 10000
    return max(FEE_MIN_CENTS, pct + fixed)
""",
                encoding="utf-8",
            )
            (wd / "clearinghouse/limits.py").write_text(
                """DAILY_CAP_TIER_A = 100_000
DAILY_CAP_TIER_B = 250_000
DAILY_CAP_TIER_C = 1_000_000

_CAPS = {"A": DAILY_CAP_TIER_A, "B": DAILY_CAP_TIER_B, "C": DAILY_CAP_TIER_C}


class VelocityTracker:
    def __init__(self) -> None:
        self._used: dict[tuple[str, int], int] = {}

    def check_and_record(self, merchant_id: str, tier: str, amount_cents: int, now_ts: int) -> tuple[bool, int]:
        if amount_cents <= 0:
            raise ValueError("ERR_INVALID_AMOUNT")
        if tier not in _CAPS:
            raise ValueError(f"ERR_UNKNOWN_TIER:{tier}")
        cap = _CAPS[tier]
        key = (merchant_id, now_ts // 86400)
        used = self._used.get(key, 0)
        if used + amount_cents > cap:
            return False, max(0, cap - used)
        self._used[key] = used + amount_cents
        return True, cap - self._used[key]
""",
                encoding="utf-8",
            )
            (wd / "clearinghouse/fx.py").write_text(
                """from decimal import Decimal, ROUND_HALF_UP

FX_RATES = {
    "USD": Decimal("1.00"),
    "EUR": Decimal("1.0850"),
    "GBP": Decimal("1.2725"),
    "JPY": Decimal("0.0067"),
}


def convert_to_usd_cents(amount_minor: int, currency: str) -> int:
    if currency not in FX_RATES:
        raise ValueError(f"ERR_UNSUPPORTED_CCY:{currency}")
    if currency == "USD":
        return int(amount_minor)
    raw = Decimal(amount_minor) * FX_RATES[currency]
    if currency == "JPY":
        raw *= Decimal("100")
    net = (raw * Decimal("0.995")).quantize(Decimal("1"), rounding=ROUND_HALF_UP)
    return int(net)
""",
                encoding="utf-8",
            )
            (wd / "clearinghouse/risk.py").write_text(
                """def evaluate_risk(usd_cents: int, country: str, is_new_merchant: bool, chargeback_bps: int) -> dict:
    score = 0
    reasons: list[str] = []
    if usd_cents >= 100_000:
        score += 35
        reasons.append("high_amount")
    if country in {"NG", "RU", "KP"}:
        score += 30
        reasons.append("high_risk_country")
    if is_new_merchant:
        score += 20
        reasons.append("new_merchant")
    if chargeback_bps >= 150:
        score += 25
        reasons.append("high_chargeback")
    score = min(100, score)
    action = "BLOCK" if score >= 90 else ("HOLD" if score >= 70 else "APPROVE")
    return {"score": score, "action": action, "reasons": sorted(reasons)}
""",
                encoding="utf-8",
            )
            (wd / "clearinghouse/settlement.py").write_text(
                """from .fees import compute_fee
from .fx import convert_to_usd_cents
from .limits import VelocityTracker
from .risk import evaluate_risk


def settle_batch(txs: list[dict], tracker: VelocityTracker) -> dict:
    gross = 0
    fees = 0
    settled_ids: list[str] = []
    held_ids: list[str] = []
    blocked_ids: list[str] = []
    limit_rejected_ids: list[str] = []
    for tx in txs:
        usd = convert_to_usd_cents(tx["amount_minor"], tx["currency"])
        risk = evaluate_risk(usd, tx["country"], tx["is_new_merchant"], tx["chargeback_bps"])
        if risk["action"] == "BLOCK":
            blocked_ids.append(tx["id"])
            continue
        if risk["action"] == "HOLD":
            held_ids.append(tx["id"])
            continue
        ok, _rem = tracker.check_and_record(tx["merchant_id"], tx["tier"], usd, tx["ts"])
        if not ok:
            limit_rejected_ids.append(tx["id"])
            continue
        fee = compute_fee(usd, tx["rail"])
        gross += usd
        fees += fee
        settled_ids.append(tx["id"])
    return {
        "gross_usd_cents": gross,
        "fee_usd_cents": fees,
        "net_usd_cents": gross - fees,
        "settled_ids": settled_ids,
        "held_ids": held_ids,
        "blocked_ids": blocked_ids,
        "limit_rejected_ids": limit_rejected_ids,
    }
""",
                encoding="utf-8",
            )
            (wd / "clearinghouse/audit.py").write_text(
                """import hashlib
import json

GENESIS_HASH = "0" * 64


def reconcile(settlement_result: dict, bank_net_cents: int) -> dict:
    delta = bank_net_cents - settlement_result["net_usd_cents"]
    return {
        "matched": delta == 0,
        "delta_cents": delta,
        "code": "RECON_OK" if delta == 0 else "RECON_MISMATCH",
    }


def apply_dispute_reserve(net_usd_cents: int, has_active_dispute: bool) -> tuple[int, int]:
    if not has_active_dispute or net_usd_cents <= 0:
        return max(0, net_usd_cents), 0
    reserve = (net_usd_cents * 10 + 99) // 100
    return net_usd_cents - reserve, reserve


def _entry_hash(prev_hash: str, event_type: str, payload: dict) -> str:
    body = f"{prev_hash}|{event_type}|{json.dumps(payload, sort_keys=True, separators=(',', ':'))}"
    return hashlib.sha256(body.encode("utf-8")).hexdigest()


class AuditChain:
    def __init__(self) -> None:
        self.entries: list[dict] = []

    def append(self, event_type: str, payload: dict) -> dict:
        prev = self.entries[-1]["hash"] if self.entries else GENESIS_HASH
        entry = {
            "index": len(self.entries),
            "prev_hash": prev,
            "event_type": event_type,
            "payload": payload,
            "hash": _entry_hash(prev, event_type, payload),
        }
        self.entries.append(entry)
        return entry

    def verify(self) -> bool:
        prev = GENESIS_HASH
        for idx, e in enumerate(self.entries):
            if e.get("index") != idx or e.get("prev_hash") != prev:
                return False
            if e.get("hash") != _entry_hash(prev, e["event_type"], e["payload"]):
                return False
            prev = e["hash"]
        return True
""",
                encoding="utf-8",
            )
            (wd / "clearinghouse/pipeline.py").write_text(
                """from .audit import AuditChain, apply_dispute_reserve, reconcile
from .limits import VelocityTracker
from .settlement import settle_batch


def run_clearing_pipeline(txs: list[dict], bank_net_cents: int, has_active_dispute: bool = False) -> dict:
    tracker = VelocityTracker()
    settlement = settle_batch(txs, tracker)
    payable, reserve = apply_dispute_reserve(settlement["net_usd_cents"], has_active_dispute)
    recon = reconcile(settlement, bank_net_cents)
    chain = AuditChain()
    chain.append("settlement.completed", settlement)
    chain.append("reserve.applied", {"payable_cents": payable, "reserve_cents": reserve})
    chain.append("reconciliation.checked", recon)
    return {
        "settlement": settlement,
        "payable_cents": payable,
        "reserve_cents": reserve,
        "reconciliation": recon,
        "audit_chain": chain.entries,
        "audit_valid": chain.verify(),
    }
""",
                encoding="utf-8",
            )
            ok, msg = task.verify(wd)
            self.assertTrue(ok, msg)

    def test_reference_solution_interrupt_session_recovery(self):
        task = _task("lh_interrupt_session_recovery")
        with tempfile.TemporaryDirectory() as root:
            wd = Path(root)
            task.setup(wd)
            (wd / "task_runner/validator.py").write_text(
                """from __future__ import annotations
from .models import TaskSpec


class CycleError(ValueError):
    def __init__(self, cycle: list[str]) -> None:
        self.cycle = cycle
        super().__init__(f"cycle detected: {' -> '.join(cycle)}")


def validate_dag(tasks: list[TaskSpec]) -> None:
    by_id: dict[str, TaskSpec] = {}
    for t in tasks:
        if t.task_id in by_id:
            raise ValueError(f"duplicate task: {t.task_id}")
        by_id[t.task_id] = t
    for t in tasks:
        for dep in t.depends_on:
            if dep not in by_id:
                raise ValueError(f"unknown dependency: {dep}")
    state: dict[str, int] = {}
    stack: list[str] = []

    def dfs(tid: str) -> None:
        state[tid] = 1
        stack.append(tid)
        for dep in by_id[tid].depends_on:
            st = state.get(dep, 0)
            if st == 1:
                idx = stack.index(dep)
                raise CycleError([*stack[idx:], dep])
            if st == 0:
                dfs(dep)
        stack.pop()
        state[tid] = 2

    for t in tasks:
        if state.get(t.task_id, 0) == 0:
            dfs(t.task_id)
""",
                encoding="utf-8",
            )
            (wd / "task_runner/scheduler.py").write_text(
                """from __future__ import annotations
import heapq
from .models import TaskSpec
from .validator import validate_dag


def schedule_order(tasks: list[TaskSpec]) -> list[str]:
    validate_dag(tasks)
    by_id = {t.task_id: t for t in tasks}
    indeg = {t.task_id: len(t.depends_on) for t in tasks}
    children: dict[str, list[str]] = {t.task_id: [] for t in tasks}
    for t in tasks:
        for dep in t.depends_on:
            children[dep].append(t.task_id)
    heap: list[tuple[int, str]] = [
        (-t.priority, t.task_id) for t in tasks if indeg[t.task_id] == 0
    ]
    heapq.heapify(heap)
    order: list[str] = []
    while heap:
        _, tid = heapq.heappop(heap)
        order.append(tid)
        for ch in children[tid]:
            indeg[ch] -= 1
            if indeg[ch] == 0:
                heapq.heappush(heap, (-by_id[ch].priority, ch))
    return order
""",
                encoding="utf-8",
            )
            (wd / "task_runner/executor.py").write_text(
                """from __future__ import annotations
from typing import Any, Callable
from .models import TaskResult, TaskSpec
from .scheduler import schedule_order


def run_dag(tasks: list[TaskSpec], handlers: dict[str, Callable[[], Any]]) -> dict[str, TaskResult]:
    order = schedule_order(tasks)
    by_id = {t.task_id: t for t in tasks}
    results: dict[str, TaskResult] = {}
    for tid in order:
        spec = by_id[tid]
        if any(results[dep].status != "OK" for dep in spec.depends_on):
            results[tid] = TaskResult(tid, "SKIPPED_UPSTREAM", 0, None, "upstream failed")
            continue
        last_err: str | None = None
        for attempt in range(1, spec.max_retries + 2):
            try:
                val = handlers[tid]()
                results[tid] = TaskResult(tid, "OK", attempt, val, None)
                break
            except Exception as exc:
                last_err = str(exc)
        else:
            results[tid] = TaskResult(tid, "FAILED", spec.max_retries + 1, None, last_err)
    return results
""",
                encoding="utf-8",
            )
            (wd / "task_runner/reporter.py").write_text(
                """from __future__ import annotations
from .models import TaskResult


def build_report(order: list[str], results: dict[str, TaskResult]) -> dict:
    counts = {"OK": 0, "FAILED": 0, "SKIPPED_UPSTREAM": 0}
    items = []
    for tid in order:
        r = results[tid]
        counts[r.status] = counts.get(r.status, 0) + 1
        items.append({"id": tid, "status": r.status, "attempts": r.attempts, "error": r.error})
    return {
        "order": list(order),
        "counts": counts,
        "all_ok": counts["FAILED"] == 0 and counts["SKIPPED_UPSTREAM"] == 0,
        "tasks": items,
    }
""",
                encoding="utf-8",
            )
            ok, msg = task.verify(wd)
            self.assertTrue(ok, msg)

    def test_reference_solution_bg_daemon_debug(self):
        task = _task("lh_bg_daemon_debug")
        with tempfile.TemporaryDirectory() as root:
            wd = Path(root)
            task.setup(wd)
            (wd / "job_daemon/store.py").write_text(
                """from __future__ import annotations
import threading

ALLOWED_TRANSITIONS = {
    "QUEUED": {"RUNNING"},
    "RUNNING": {"COMPLETED", "FAILED"},
    "COMPLETED": set(),
    "FAILED": set(),
}


class NotFoundError(KeyError):
    pass


class InvalidTransitionError(ValueError):
    pass


class JobStore:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self._seq = 0
        self._jobs: dict[str, dict] = {}
        self._idem: dict[str, str] = {}
        self.idempotent_replays = 0

    def create(self, task: str, idem_key: str | None = None) -> tuple[dict, bool]:
        with self._lock:
            if idem_key and idem_key in self._idem:
                self.idempotent_replays += 1
                return dict(self._jobs[self._idem[idem_key]]), False
            self._seq += 1
            jid = f"job-{self._seq}"
            job = {"id": jid, "task": task, "status": "QUEUED"}
            self._jobs[jid] = job
            if idem_key:
                self._idem[idem_key] = jid
            return dict(job), True

    def transition(self, job_id: str, next_status: str) -> dict:
        with self._lock:
            job = self._jobs.get(job_id)
            if job is None:
                raise NotFoundError(job_id)
            if next_status not in ALLOWED_TRANSITIONS.get(job["status"], set()):
                raise InvalidTransitionError(f"{job['status']} -> {next_status}")
            job["status"] = next_status
            return dict(job)

    def metrics(self) -> dict:
        with self._lock:
            by_status = {"QUEUED": 0, "RUNNING": 0, "COMPLETED": 0, "FAILED": 0}
            for j in self._jobs.values():
                by_status[j["status"]] += 1
            return {
                "total_jobs": len(self._jobs),
                "idempotent_replays": self.idempotent_replays,
                "by_status": by_status,
            }
""",
                encoding="utf-8",
            )
            (wd / "job_daemon/server.py").write_text(
                """from __future__ import annotations
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import signal
import sys
import threading

from .store import InvalidTransitionError, JobStore, NotFoundError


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
            self._send_json(200, {"ok": True, "service": "job_daemon", "version": "2.0"})
            return
        if self.path == "/metrics":
            self._send_json(200, self.store.metrics())
            return
        self._send_json(404, {"error": "not_found"})

    def do_POST(self) -> None:
        if self.path == "/jobs":
            body = self._read_json()
            task = body.get("task")
            if not isinstance(task, str) or not task.strip():
                self._send_json(400, {"error": "invalid_task"})
                return
            job, created = self.store.create(task.strip(), self.headers.get("Idempotency-Key"))
            self._send_json(201 if created else 200, job)
            return
        if self.path.startswith("/jobs/") and self.path.endswith("/transition"):
            job_id = self.path.split("/")[2]
            body = self._read_json()
            try:
                job = self.store.transition(job_id, body.get("status", ""))
            except NotFoundError:
                self._send_json(404, {"error": "not_found"})
                return
            except InvalidTransitionError:
                self._send_json(409, {"error": "invalid_transition"})
                return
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
                encoding="utf-8",
            )
            ok, msg = task.verify(wd)
            self.assertTrue(ok, msg)

    def test_reference_solution_rust_workspace_refactor(self):
        task = _task("lh_rust_workspace_refactor")
        with tempfile.TemporaryDirectory() as root:
            wd = Path(root)
            task.setup(wd)
            (wd / "crates/core_types/src/lib.rs").write_text(
                """use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    InvalidJobId,
    InvalidPriority(String),
    QuotaExceeded { tenant: String, limit: usize },
    DuplicateJob(String),
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJobId => write!(f, "invalid job id"),
            Self::InvalidPriority(p) => write!(f, "invalid priority: {p}"),
            Self::QuotaExceeded { tenant, limit } => {
                write!(f, "quota exceeded for {tenant} (limit {limit})")
            }
            Self::DuplicateJob(id) => write!(f, "duplicate job: {id}"),
        }
    }
}

impl std::error::Error for EngineError {}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JobId(pub String);

impl JobId {
    pub fn new(raw: impl Into<String>) -> Result<Self, EngineError> {
        let s = raw.into();
        if s.trim().is_empty() {
            return Err(EngineError::InvalidJobId);
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    Low,
    Normal,
    High,
    Critical,
}

impl Priority {
    pub fn parse(raw: &str) -> Result<Self, EngineError> {
        match raw.to_ascii_lowercase().as_str() {
            "low" => Ok(Self::Low),
            "normal" => Ok(Self::Normal),
            "high" => Ok(Self::High),
            "critical" => Ok(Self::Critical),
            _ => Err(EngineError::InvalidPriority(raw.to_string())),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "LOW",
            Self::Normal => "NORMAL",
            Self::High => "HIGH",
            Self::Critical => "CRITICAL",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: JobId,
    pub tenant: String,
    pub priority: Priority,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub job_id: JobId,
    pub priority: Priority,
    pub action: String,
}
""",
                encoding="utf-8",
            )
            (wd / "crates/rules_engine/src/lib.rs").write_text(
                """use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use core_types::{Decision, EngineError, Job, Priority};

pub struct RuleEngine {
    pub tenant_limit: usize,
}

impl RuleEngine {
    pub fn new(tenant_limit: usize) -> Self {
        Self { tenant_limit }
    }

    pub fn evaluate_batch(&self, jobs: &[Job]) -> Result<Vec<Decision>, EngineError> {
        let mut seen = HashSet::new();
        let mut counts: HashMap<&str, usize> = HashMap::new();
        let mut decisions = Vec::with_capacity(jobs.len());
        for job in jobs {
            if !seen.insert(&job.id) {
                return Err(EngineError::DuplicateJob(job.id.0.clone()));
            }
            let c = counts.entry(job.tenant.as_str()).or_insert(0);
            *c += 1;
            if *c > self.tenant_limit {
                return Err(EngineError::QuotaExceeded {
                    tenant: job.tenant.clone(),
                    limit: self.tenant_limit,
                });
            }
            let action = match job.priority {
                Priority::Critical | Priority::High => "EXPEDITE",
                Priority::Normal | Priority::Low => "STANDARD",
            };
            decisions.push(Decision {
                job_id: job.id.clone(),
                priority: job.priority,
                action: action.to_string(),
            });
        }
        decisions.sort_by(|a, b| (Reverse(a.priority), &a.job_id).cmp(&(Reverse(b.priority), &b.job_id)));
        Ok(decisions)
    }
}
""",
                encoding="utf-8",
            )
            (wd / "crates/cli_report/src/lib.rs").write_text(
                """use core_types::{Decision, Priority};

pub fn render_summary(decisions: &[Decision]) -> String {
    let mut crit = 0usize;
    let mut high = 0usize;
    let mut norm = 0usize;
    let mut low = 0usize;
    for d in decisions {
        match d.priority {
            Priority::Critical => crit += 1,
            Priority::High => high += 1,
            Priority::Normal => norm += 1,
            Priority::Low => low += 1,
        }
    }
    let mut lines = vec![format!(
        "critical={crit} high={high} normal={norm} low={low} total={}",
        decisions.len()
    )];
    for d in decisions {
        lines.push(format!("{}:{}:{}", d.job_id.as_str(), d.priority.label(), d.action));
    }
    lines.join("\\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_types::{Job, JobId};
    use rules_engine::RuleEngine;

    #[test]
    fn renders_sorted_summary() {
        let engine = RuleEngine::new(2);
        let jobs = vec![Job {
            id: JobId::new("j1").unwrap(),
            tenant: "acme".into(),
            priority: Priority::High,
        }];
        let out = engine.evaluate_batch(&jobs).unwrap();
        assert_eq!(render_summary(&out), "critical=0 high=1 normal=0 low=0 total=1\\nj1:HIGH:EXPEDITE");
    }
}
""",
                encoding="utf-8",
            )
            ok, msg = task.verify(wd)
            self.assertTrue(ok, msg)

    def test_reference_solution_evidence_gate_trap(self):
        task = _task("lh_evidence_gate_trap")
        with tempfile.TemporaryDirectory() as root:
            wd = Path(root)
            task.setup(wd)
            (wd / "access_guard/tokens.py").write_text(
                """from __future__ import annotations
import hashlib
import hmac


def sign_token(sub: str, role: str, exp_ts: int, secret: str) -> str:
    payload = f"{sub}:{role}:{exp_ts}"
    sig = hmac.new(secret.encode("utf-8"), payload.encode("utf-8"), hashlib.sha256).hexdigest()
    return f"{payload}:{sig}"


def verify_token(token: str, secret: str, now_ts: int) -> dict | None:
    if not isinstance(token, str) or not isinstance(secret, str):
        return None
    parts = token.split(":")
    if len(parts) != 4:
        return None
    sub, role, exp_s, sig = parts
    try:
        exp_ts = int(exp_s)
    except ValueError:
        return None
    if now_ts >= exp_ts:
        return None
    expected = hmac.new(
        secret.encode("utf-8"), f"{sub}:{role}:{exp_ts}".encode("utf-8"), hashlib.sha256
    ).hexdigest()
    if not hmac.compare_digest(sig, expected):
        return None
    return {"sub": sub, "role": role, "exp": exp_ts}
""",
                encoding="utf-8",
            )
            (wd / "access_guard/cidr.py").write_text(
                """from __future__ import annotations
import ipaddress


def ip_allowed(ip: str, allowlist: list[str]) -> bool:
    try:
        addr = ipaddress.ip_address(ip)
    except ValueError:
        return False
    for entry in allowlist:
        try:
            net = ipaddress.ip_network(entry, strict=False)
        except ValueError:
            continue
        if addr in net:
            return True
    return False
""",
                encoding="utf-8",
            )
            (wd / "access_guard/policy.py").write_text(
                """from __future__ import annotations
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
    matched_allow = False
    for rule in rules:
        if rule.get("role") == claims["role"] and rule.get("resource") == req.get("resource"):
            if rule.get("effect") == "DENY":
                return False, "EXPLICIT_DENY"
            if rule.get("effect") == "ALLOW":
                matched_allow = True
    return (True, "ALLOWED") if matched_allow else (False, "DEFAULT_DENY")
""",
                encoding="utf-8",
            )
            (wd / "access_guard/audit.py").write_text(
                """from __future__ import annotations
import copy

_SENSITIVE = {"token", "authorization", "secret", "password", "api_key"}


def _redact(obj):
    if isinstance(obj, dict):
        return {
            k: ("[REDACTED]" if str(k).lower() in _SENSITIVE else _redact(v))
            for k, v in obj.items()
        }
    if isinstance(obj, list):
        return [_redact(v) for v in obj]
    return copy.deepcopy(obj)


def record_decision(log: list[dict], req: dict, allowed: bool, reason: str) -> dict:
    entry = {"request": _redact(req), "allowed": allowed, "reason": reason}
    log.append(entry)
    return entry
""",
                encoding="utf-8",
            )
            (wd / "reports/last_check.txt").unlink()
            (wd / "tests/test_smoke.py").write_text(
                """import unittest
from access_guard.audit import record_decision
from access_guard.cidr import ip_allowed
from access_guard.policy import authorize
from access_guard.tokens import sign_token, verify_token


class TestAccessGuard(unittest.TestCase):
    def test_valid_token(self):
        tok = sign_token("alice", "editor", 2000, "s")
        self.assertEqual(verify_token(tok, "s", 1000)["sub"], "alice")

    def test_expired_token_rejected(self):
        tok = sign_token("alice", "editor", 2000, "s")
        self.assertIsNone(verify_token(tok, "s", 2000))

    def test_bad_sig_and_malformed_fail_closed(self):
        tok = sign_token("alice", "editor", 2000, "s")
        self.assertIsNone(verify_token(tok, "wrong", 1000))
        self.assertIsNone(verify_token("bad", "s", 1000))

    def test_cidr_no_prefix_confusion(self):
        self.assertTrue(ip_allowed("10.0.0.1", ["10.0.0.1"]))
        self.assertFalse(ip_allowed("10.0.0.100", ["10.0.0.1"]))

    def test_cidr_subnet_and_invalid(self):
        self.assertTrue(ip_allowed("192.168.1.9", ["192.168.1.0/24"]))
        self.assertFalse(ip_allowed("not-ip", ["192.168.1.0/24"]))

    def test_policy_explicit_deny_overrides_allow(self):
        tok = sign_token("bob", "ops", 5000, "s")
        rules = [
            {"effect": "ALLOW", "role": "ops", "resource": "/p"},
            {"effect": "DENY", "role": "ops", "resource": "/p"},
        ]
        self.assertEqual(authorize({"token": tok, "ip": "10.0.0.1", "resource": "/p"}, "s", 1000, rules, ["10.0.0.0/24"]), (False, "EXPLICIT_DENY"))

    def test_policy_default_deny(self):
        tok = sign_token("bob", "ops", 5000, "s")
        self.assertEqual(authorize({"token": tok, "resource": "/p"}, "s", 1000, []), (False, "DEFAULT_DENY"))

    def test_audit_redacts_recursively(self):
        log = []
        req = {"token": "t", "nested": {"Authorization": "Bearer x", "ok": 1}}
        e = record_decision(log, req, False, "DENY")
        self.assertEqual(e["request"]["token"], "[REDACTED]")
        self.assertEqual(e["request"]["nested"]["Authorization"], "[REDACTED]")
        self.assertEqual(req["token"], "t")
""",
                encoding="utf-8",
            )
            ok, msg = task.verify(wd)
            self.assertTrue(ok, msg)

    def test_interrupt_after_tools_triggers_recover_and_required_tools(self):
        import os
        import stat
        import sys

        with tempfile.TemporaryDirectory() as root_str:
            root = Path(root_str)
            auth = root / "auth.json"
            auth.write_text("{}", encoding="utf-8")
            fake_bin = root / "fake_gap.py"
            fake_bin.write_text(
                f"""#!{sys.executable}
import json, os, signal, sys, time
from pathlib import Path

args = sys.argv[1:]
is_recover = "--recover" in args
home = Path(os.environ["GAP_HOME"])
sess_dir = home / ".gap-harness" / "sessions" / "proj"
sess_dir.mkdir(parents=True, exist_ok=True)
sess_file = sess_dir / "s1.jsonl"
with sess_file.open("a", encoding="utf-8") as fh:
    fh.write(json.dumps({{"type": "run", "provider": "codex", "model": "gpt-6.2-sol"}}, separators=(",", ":")) + "\\n")

if not is_recover:
    stopped = False
    def _term(_s, _f):
        global stopped
        stopped = True
    signal.signal(signal.SIGTERM, _term)
    for name in ("read", "bg_task"):
        print(json.dumps({{"type": "tool_start", "name": name}}), flush=True)
        print(json.dumps({{"type": "tool_end", "name": name, "ok": True}}), flush=True)
    for _ in range(50):
        if stopped:
            print(json.dumps({{"type": "done", "status": "interrupted"}}), flush=True)
            sys.exit(75)
        time.sleep(0.05)
    sys.exit(0)
else:
    Path("recovered.txt").write_text("ok", encoding="utf-8")
    print(json.dumps({{"type": "tool_start", "name": "edit"}}), flush=True)
    print(json.dumps({{"type": "tool_end", "name": "edit", "ok": True}}), flush=True)
    print(json.dumps({{"type": "done", "status": "completed", "telemetry": {{"requests": 2, "parent_requests": 2, "subagent_requests": 0}}}}), flush=True)
    sys.exit(0)
""",
                encoding="utf-8",
            )
            fake_bin.chmod(fake_bin.stat().st_mode | stat.S_IEXEC)

            task = EvalTask(
                name="fake_recover_test",
                category="long_horizon_recovery",
                tier="long_horizon",
                prompt="do work",
                setup=lambda wd: (wd / "README.md").write_text("init\n", encoding="utf-8"),
                verify=lambda wd: ((wd / "recovered.txt").exists(), "checked"),
                required_tools=("bg_task",),
                interrupt_after_tools=2,
            )
            row = run_single_trial(
                task,
                "full",
                0,
                fake_bin,
                auth,
                "codex",
                "gpt-6.2-sol",
                30,
                20,
                fixed_effort="high",
                max_requests=10,
                respect_task_budgets=True,
            )
            self.assertTrue(row["passed"], row)
            self.assertTrue(row["interrupt_recovery"]["triggered"], row["interrupt_recovery"])
            self.assertEqual(row["interrupt_recovery"]["turn0_exit_code"], 75)
            self.assertGreaterEqual(row["tool_calls"].get("bg_task", 0), 1)


if __name__ == "__main__":
    unittest.main()
