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


if __name__ == "__main__":
    unittest.main()
