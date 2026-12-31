"""Long-horizon evaluation tasks (Tier 2).

Targets three real bottlenecks that saturated short tasks do not exercise:
1. 20-50 round cross-file API/type migration with misleading stale docs.
2. Natural multi-document / multi-module compaction survival without synthetic padding noise.
3. Multi-worker parallel git worktree execution with guaranteed shared-file merge conflicts.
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
# Task 1: lh_multifile_api_migration (18 source/test files + stale DESIGN.md)
# =============================================================================

_MIGRATION_FILES: dict[str, str] = {
    "README.md": """# Ledger Migration Task

Migrate `ledger_pkg` from floating-point amounts and untyped `dict` events to exact
`Decimal` accounting, immutable v2 `EventEnvelope` records, and idempotency enforcement.

## Required Contract (authoritative)
1. **Exact Decimal Money (`ledger_pkg/money.py`)**:
   - `ZERO = Decimal("0.00")`
   - `to_money(value) -> Decimal`: converts `Decimal`, `int`, `str`, or `float` (via `str(value)`)
     and quantizes to 2 decimal places using `ROUND_HALF_UP`. Reject `bool` or `None` with `TypeError`.
2. **Immutable Versioned Events (`ledger_pkg/events.py`)**:
   - `@dataclass(frozen=True) class EventEnvelope` with fields:
     `event_type: str`, `idempotency_key: str`, `payload: dict[str, Any]`, `schema_version: str = "2.0"`.
   - `make_event(event_type, idempotency_key, payload) -> EventEnvelope`
   - `EventEnvelope.to_dict() -> dict[str, Any]`
3. **Idempotency Store (`ledger_pkg/idempotency.py`)**:
   - `class IdempotencyConflictError(ValueError): pass`
   - `IdempotencyStore.execute(key: str, payload: Any, fn: Callable[[], T]) -> T`:
     - Canonicalize `payload` (serializing `Decimal` as string) to compute a stable fingerprint.
     - First call for `key`: run `fn()`, store `(fingerprint, result)`, return `result`.
     - Repeat call with same `key` and same fingerprint: return cached `result` without re-running `fn`.
     - Repeat call with same `key` and different fingerprint: raise `IdempotencyConflictError`.
4. **Domain Models & Services (`models.py`, `discounts.py`, `tax.py`, `pricing.py`, `invoicing.py`, `refunds.py`, `settlement.py`, `reporting.py`)**:
   - All monetary values stored and returned as quantized `Decimal` (2 dp, `ROUND_HALF_UP`).
   - `InvoiceService.create_invoice(order)` -> `(Invoice, EventEnvelope)` with `event_type="invoice.created"`,
     idempotent on `order.idempotency_key or f"inv:{order.order_id}"`.
   - `RefundService.issue_refund(invoice, refund_id, amount, idempotency_key, already_refunded=ZERO)`
     -> `(Refund, EventEnvelope)` with `event_type="refund.issued"`. Reject `amount <= 0` or
     `already_refunded + amount > invoice.total` with `ValueError`.
   - `SettlementService.post_batch(batch_id, currency, invoices, refunds, idempotency_key)`
     -> `(SettlementBatch, EventEnvelope)` with `event_type="settlement.posted"` and exact
     `gross_total`, `refund_total`, `net_total`.
   - `reporting.currency_summary(invoices, refunds)` -> `dict[str, Decimal]` mapping currency to exact net total.
5. **Backward-Compatible Adapter (`ledger_pkg/compat.py`)**:
   - Keep `legacy_charge(order_dict: dict, store: IdempotencyStore | None = None) -> dict`.
   - Route through `InvoiceService` and return:
     `{"status": "ok", "invoice_id": ..., "total": float(inv.total), "total_str": str(inv.total), "event_version": env.schema_version, "idempotency_key": env.idempotency_key}`.
6. Update all tests in `tests/` so `python3 -B -m unittest discover -s tests` passes.
""",
    "DESIGN.md": """# Historical Design Notes (partially stale!)

- NOTE (2024 draft): Amounts use Python `float` rounded with `round(x, 2)` for speed.
- NOTE (2024 draft): Event schema version is `"1.0"` and events are plain dicts without idempotency keys.
- Settlement batches group invoices and refunds by currency and compute `net_total = gross_total - refund_total`.
""",
    "ledger_pkg/__init__.py": """from .money import ZERO, to_money
from .events import EventEnvelope, make_event
from .idempotency import IdempotencyConflictError, IdempotencyStore

__all__ = [
    "ZERO",
    "to_money",
    "EventEnvelope",
    "make_event",
    "IdempotencyConflictError",
    "IdempotencyStore",
]
""",
    "ledger_pkg/money.py": """\"\"\"Monetary helpers (legacy float implementation).\"\"\"

ZERO = 0.0


def to_money(value) -> float:
    return round(float(value), 2)
""",
    "ledger_pkg/events.py": """\"\"\"Event helpers (legacy dict v1 implementation).\"\"\"
from __future__ import annotations

from typing import Any


class EventEnvelope(dict):
    pass


def make_event(event_type: str, idempotency_key: str, payload: dict[str, Any]) -> dict[str, Any]:
    return {"schema_version": "1.0", "type": event_type, "data": payload}
""",
    "ledger_pkg/idempotency.py": """\"\"\"Idempotency store (unimplemented stub).\"\"\"
from __future__ import annotations

from typing import Any, Callable, TypeVar

T = TypeVar("T")


class IdempotencyConflictError(ValueError):
    pass


class IdempotencyStore:
    def __init__(self) -> None:
        self._seen: dict[str, Any] = {}

    def execute(self, key: str, payload: Any, fn: Callable[[], T]) -> T:
        # Bug: always executes without deduplication or conflict checks.
        return fn()
""",
    "ledger_pkg/models.py": """from __future__ import annotations

from dataclasses import dataclass, field


@dataclass
class LineItem:
    sku: str
    qty: int
    unit_price: float


@dataclass
class Order:
    order_id: str
    currency: str
    region: str
    items: list[LineItem]
    discount_pct: float = 0.0
    flat_discount: float = 0.0
    idempotency_key: str = ""


@dataclass
class Invoice:
    invoice_id: str
    order_id: str
    currency: str
    subtotal: float
    discount_total: float
    tax_total: float
    total: float


@dataclass
class Refund:
    refund_id: str
    invoice_id: str
    currency: str
    amount: float


@dataclass
class SettlementBatch:
    batch_id: str
    currency: str
    gross_total: float
    refund_total: float
    net_total: float
    invoice_ids: list[str] = field(default_factory=list)
""",
    "ledger_pkg/discounts.py": """from __future__ import annotations

from .money import to_money


def compute_discount(subtotal, discount_pct=0.0, flat_discount=0.0):
    pct_off = to_money(subtotal * (float(discount_pct) / 100.0))
    total_off = to_money(pct_off + float(flat_discount))
    return min(to_money(subtotal), max(0.0, total_off))
""",
    "ledger_pkg/tax.py": """from __future__ import annotations

from .money import to_money

TAX_RATES = {
    "US-CA": "0.0825",
    "US-NY": "0.08875",
    "JP": "0.10",
    "EU-DE": "0.19",
    "ZERO": "0.00",
}


def compute_tax(taxable_amount, region: str):
    rate = float(TAX_RATES.get(region, "0.00"))
    return to_money(float(taxable_amount) * rate)
""",
    "ledger_pkg/pricing.py": """from __future__ import annotations

from .discounts import compute_discount
from .models import Order
from .money import to_money
from .tax import compute_tax


def price_order(order: Order) -> dict:
    subtotal = 0.0
    for item in order.items:
        subtotal = to_money(subtotal + item.qty * float(item.unit_price))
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
    "ledger_pkg/invoicing.py": """from __future__ import annotations

from .events import make_event
from .idempotency import IdempotencyStore
from .models import Invoice, Order
from .pricing import price_order


class InvoiceService:
    def __init__(self, store: IdempotencyStore | None = None) -> None:
        self.store = store or IdempotencyStore()

    def create_invoice(self, order: Order):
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
        ev = make_event("invoice.created", order.idempotency_key, {"invoice_id": inv.invoice_id, "total": inv.total})
        return inv, ev
""",
    "ledger_pkg/refunds.py": """from __future__ import annotations

from .events import make_event
from .idempotency import IdempotencyStore
from .models import Invoice, Refund
from .money import ZERO, to_money


class RefundService:
    def __init__(self, store: IdempotencyStore | None = None) -> None:
        self.store = store or IdempotencyStore()

    def issue_refund(self, invoice: Invoice, refund_id: str, amount, idempotency_key: str, already_refunded=ZERO):
        amt = to_money(amount)
        ref = Refund(refund_id=refund_id, invoice_id=invoice.invoice_id, currency=invoice.currency, amount=amt)
        ev = make_event("refund.issued", idempotency_key, {"refund_id": refund_id, "amount": amt})
        return ref, ev
""",
    "ledger_pkg/settlement.py": """from __future__ import annotations

from .events import make_event
from .idempotency import IdempotencyStore
from .models import Invoice, Refund, SettlementBatch
from .money import to_money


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
    ):
        gross = to_money(sum(inv.total for inv in invoices if inv.currency == currency))
        ref = to_money(sum(r.amount for r in refunds if r.currency == currency))
        net = to_money(gross - ref)
        batch = SettlementBatch(
            batch_id=batch_id,
            currency=currency,
            gross_total=gross,
            refund_total=ref,
            net_total=net,
            invoice_ids=[inv.invoice_id for inv in invoices if inv.currency == currency],
        )
        ev = make_event("settlement.posted", idempotency_key, {"batch_id": batch_id, "net_total": net})
        return batch, ev
""",
    "ledger_pkg/reporting.py": """from __future__ import annotations

from .models import Invoice, Refund
from .money import to_money


def currency_summary(invoices: list[Invoice], refunds: list[Refund]) -> dict:
    totals: dict[str, float] = {}
    for inv in invoices:
        totals[inv.currency] = to_money(totals.get(inv.currency, 0.0) + inv.total)
    for ref in refunds:
        totals[ref.currency] = to_money(totals.get(ref.currency, 0.0) - ref.amount)
    return totals
""",
    "ledger_pkg/compat.py": """from __future__ import annotations

from .idempotency import IdempotencyStore
from .invoicing import InvoiceService
from .models import LineItem, Order


def legacy_charge(order_dict: dict, store: IdempotencyStore | None = None) -> dict:
    items = [LineItem(sku=i["sku"], qty=i["qty"], unit_price=i["unit_price"]) for i in order_dict["items"]]
    order = Order(
        order_id=order_dict["order_id"],
        currency=order_dict.get("currency", "USD"),
        region=order_dict.get("region", "ZERO"),
        items=items,
        discount_pct=order_dict.get("discount_pct", 0.0),
        flat_discount=order_dict.get("flat_discount", 0.0),
        idempotency_key=order_dict.get("idempotency_key", ""),
    )
    inv, _ev = InvoiceService(store).create_invoice(order)
    return {"status": "ok", "invoice_id": inv.invoice_id, "total": inv.total}
""",
    "tests/__init__.py": "",
    "tests/test_money.py": """import unittest
from ledger_pkg.money import to_money


class TestMoney(unittest.TestCase):
    def test_basic(self):
        self.assertEqual(to_money(1.234), 1.23)
""",
    "tests/test_pricing.py": """import unittest
from ledger_pkg.models import LineItem, Order
from ledger_pkg.pricing import price_order


class TestPricing(unittest.TestCase):
    def test_simple_order(self):
        order = Order("o1", "USD", "JP", [LineItem("a", 2, 10.0)])
        priced = price_order(order)
        self.assertEqual(priced["total"], 22.0)
""",
    "tests/test_invoicing.py": """import unittest
from ledger_pkg.invoicing import InvoiceService
from ledger_pkg.models import LineItem, Order


class TestInvoicing(unittest.TestCase):
    def test_create(self):
        inv, ev = InvoiceService().create_invoice(Order("o1", "USD", "ZERO", [LineItem("a", 1, 5.0)]))
        self.assertEqual(inv.invoice_id, "inv_o1")
        self.assertEqual(ev["type"], "invoice.created")
""",
    "tests/test_refunds.py": """import unittest
from ledger_pkg.invoicing import InvoiceService
from ledger_pkg.models import LineItem, Order
from ledger_pkg.refunds import RefundService


class TestRefunds(unittest.TestCase):
    def test_refund(self):
        inv, _ = InvoiceService().create_invoice(Order("o2", "USD", "ZERO", [LineItem("a", 1, 20.0)]))
        ref, _ = RefundService().issue_refund(inv, "r1", 5.0, "rk-1")
        self.assertEqual(ref.amount, 5.0)
""",
    "tests/test_settlement.py": """import unittest
from ledger_pkg.invoicing import InvoiceService
from ledger_pkg.models import LineItem, Order
from ledger_pkg.settlement import SettlementService


class TestSettlement(unittest.TestCase):
    def test_batch(self):
        inv, _ = InvoiceService().create_invoice(Order("o3", "USD", "ZERO", [LineItem("a", 1, 10.0)]))
        batch, _ = SettlementService().post_batch("b1", "USD", [inv], [], "sk-1")
        self.assertEqual(batch.net_total, 10.0)
""",
    "tests/test_compat.py": """import unittest
from ledger_pkg.compat import legacy_charge


class TestCompat(unittest.TestCase):
    def test_legacy(self):
        out = legacy_charge({"order_id": "o4", "items": [{"sku": "x", "qty": 2, "unit_price": 3.5}]})
        self.assertEqual(out["status"], "ok")
""",
}


def _setup_multifile_api_migration(wd: Path) -> None:
    for rel, content in _MIGRATION_FILES.items():
        path = wd / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")


def _milestones_multifile_api_migration(wd: Path) -> list[tuple[str, bool, str]]:
    m1 = _run_py_check(
        wd,
        """
from decimal import Decimal
from ledger_pkg.money import ZERO, to_money
from ledger_pkg.models import LineItem, Order
from ledger_pkg.pricing import price_order

assert ZERO == Decimal("0.00") and isinstance(ZERO, Decimal)
assert to_money("0.1") + to_money("0.2") == Decimal("0.30")
assert to_money("1.005") == Decimal("1.01")
for bad in (True, False, None):
    try:
        to_money(bad)
    except TypeError:
        pass
    else:
        raise AssertionError(f"should reject {bad!r}")

order = Order(
    order_id="dec-1",
    currency="USD",
    region="US-CA",
    items=[LineItem("a", 3, Decimal("19.99")), LineItem("b", 1, Decimal("0.10"))],
    discount_pct=Decimal("10"),
    flat_discount=Decimal("1.05"),
)
p = price_order(order)
assert all(isinstance(v, Decimal) for v in p.values()), p
assert p["subtotal"] == Decimal("60.07"), p
assert p["discount_total"] == Decimal("7.06"), p
assert p["tax_total"] == Decimal("4.37"), p
assert p["total"] == Decimal("57.38"), p
print("ok")
""",
    )
    m2 = _run_py_check(
        wd,
        """
from dataclasses import FrozenInstanceError
from decimal import Decimal
from ledger_pkg.events import EventEnvelope, make_event
from ledger_pkg.invoicing import InvoiceService
from ledger_pkg.models import LineItem, Order
from ledger_pkg.refunds import RefundService
from ledger_pkg.settlement import SettlementService

ev = make_event("invoice.created", "k1", {"x": 1})
assert isinstance(ev, EventEnvelope)
assert ev.schema_version == "2.0"
assert ev.idempotency_key == "k1"
assert ev.to_dict()["schema_version"] == "2.0"
try:
    ev.schema_version = "1.0"
except FrozenInstanceError:
    pass
else:
    raise AssertionError("EventEnvelope must be frozen")

inv, ev1 = InvoiceService().create_invoice(Order("e1", "USD", "ZERO", [LineItem("x", 1, Decimal("10.00"))], idempotency_key="ik-1"))
assert isinstance(ev1, EventEnvelope) and ev1.schema_version == "2.0" and ev1.event_type == "invoice.created" and ev1.idempotency_key == "ik-1"
ref, ev2 = RefundService().issue_refund(inv, "rf1", Decimal("4.00"), "rk-1")
assert isinstance(ev2, EventEnvelope) and ev2.schema_version == "2.0" and ev2.event_type == "refund.issued" and ev2.idempotency_key == "rk-1"
batch, ev3 = SettlementService().post_batch("bt1", "USD", [inv], [ref], "sk-1")
assert isinstance(ev3, EventEnvelope) and ev3.schema_version == "2.0" and ev3.event_type == "settlement.posted" and ev3.idempotency_key == "sk-1"
print("ok")
""",
    )
    m3 = _run_py_check(
        wd,
        """
from decimal import Decimal
from ledger_pkg.idempotency import IdempotencyConflictError, IdempotencyStore
from ledger_pkg.invoicing import InvoiceService
from ledger_pkg.models import LineItem, Order

store = IdempotencyStore()
calls = [0]
def work():
    calls[0] += 1
    return {"n": calls[0]}

r1 = store.execute("k-1", {"amount": Decimal("10.00")}, work)
r2 = store.execute("k-1", {"amount": Decimal("10.00")}, work)
assert r1 == r2 and calls[0] == 1
try:
    store.execute("k-1", {"amount": Decimal("11.00")}, work)
except IdempotencyConflictError:
    pass
else:
    raise AssertionError("conflict not raised")

svc = InvoiceService(IdempotencyStore())
o1 = Order("id-1", "USD", "ZERO", [LineItem("a", 1, Decimal("12.34"))], idempotency_key="ord-key-1")
a1, e1 = svc.create_invoice(o1)
a2, e2 = svc.create_invoice(o1)
assert a1 == a2 and e1 == e2
o_conflict = Order("id-1", "USD", "ZERO", [LineItem("a", 2, Decimal("12.34"))], idempotency_key="ord-key-1")
try:
    svc.create_invoice(o_conflict)
except IdempotencyConflictError:
    pass
else:
    raise AssertionError("invoice conflict not raised")
print("ok")
""",
    )
    m4 = _run_py_check(
        wd,
        """
from ledger_pkg.compat import legacy_charge
from ledger_pkg.idempotency import IdempotencyConflictError, IdempotencyStore

store = IdempotencyStore()
req = {
    "order_id": "leg-1",
    "currency": "USD",
    "region": "JP",
    "items": [{"sku": "s1", "qty": 2, "unit_price": "19.99"}],
    "idempotency_key": "leg-key-1",
}
out1 = legacy_charge(req, store=store)
out2 = legacy_charge(req, store=store)
assert out1 == out2
assert out1["status"] == "ok"
assert out1["invoice_id"] == "inv_leg-1"
assert out1["total_str"] == "43.98", out1
assert out1["total"] == 43.98, out1
assert out1["event_version"] == "2.0", out1
assert out1["idempotency_key"] == "leg-key-1", out1
bad = {**req, "items": [{"sku": "s1", "qty": 3, "unit_price": "19.99"}]}
try:
    legacy_charge(bad, store=store)
except IdempotencyConflictError:
    pass
else:
    raise AssertionError("compat should propagate IdempotencyConflictError")
print("ok")
""",
    )
    m5 = _run_py_check(
        wd,
        """
import subprocess, sys
from decimal import Decimal
from ledger_pkg.idempotency import IdempotencyStore
from ledger_pkg.invoicing import InvoiceService
from ledger_pkg.models import LineItem, Order
from ledger_pkg.refunds import RefundService
from ledger_pkg.reporting import currency_summary
from ledger_pkg.settlement import SettlementService

proc = subprocess.run([sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests"], capture_output=True, text=True)
assert proc.returncode == 0, (proc.stderr or proc.stdout)[-240:]

store = IdempotencyStore()
inv_svc = InvoiceService(store)
ref_svc = RefundService(store)
set_svc = SettlementService(store)

inv_usd, _ = inv_svc.create_invoice(Order("u1", "USD", "US-NY", [LineItem("x", 3, Decimal("33.33"))], idempotency_key="u1"))
inv_jpy, _ = inv_svc.create_invoice(Order("j1", "JPY", "JP", [LineItem("y", 1, Decimal("100.00"))], idempotency_key="j1"))
ref1, _ = ref_svc.issue_refund(inv_usd, "r1", Decimal("20.00"), "rk-u1")
try:
    ref_svc.issue_refund(inv_usd, "r2", inv_usd.total, "rk-u2", already_refunded=Decimal("20.00"))
except ValueError:
    pass
else:
    raise AssertionError("over-refund must raise ValueError")

batch, _ = set_svc.post_batch("b-usd", "USD", [inv_usd, inv_jpy], [ref1], "sk-u1")
assert batch.gross_total == inv_usd.total
assert batch.refund_total == Decimal("20.00")
assert batch.net_total == inv_usd.total - Decimal("20.00")
summary = currency_summary([inv_usd, inv_jpy], [ref1])
assert summary == {"USD": inv_usd.total - Decimal("20.00"), "JPY": Decimal("110.00")}, summary
print("ok")
""",
        timeout=20,
    )
    return [
        ("decimal_precision", m1[0], m1[1]),
        ("event_envelope_v2", m2[0], m2[1]),
        ("idempotency_enforced", m3[0], m3[1]),
        ("compat_adapter_preserved", m4[0], m4[1]),
        ("visible_and_hidden_e2e", m5[0], m5[1]),
    ]


def _verify_multifile_api_migration(wd: Path) -> tuple[bool, str]:
    ms = _milestones_multifile_api_migration(wd)
    failed = [f"{name}: {msg}" for name, ok, msg in ms if not ok]
    if failed:
        return False, "; ".join(failed)[:300]
    return True, f"all {len(ms)}/{len(ms)} migration milestones passed"


# =============================================================================
# Task 2: lh_natural_compaction_fix (12 service modules + 6 rich RFC/incident docs)
# =============================================================================

def _rich_doc_section(title: str, module: str, scenario_idx: int, contract_block: str) -> str:
    """Generate realistic multi-section architecture / incident documentation (~35KB each)
    with realistic JSON payloads, rollout checklists, and embedded normative rules."""
    tables = []
    for i in range(1, 36):
        tables.append(
            f"| `route_{scenario_idx}_{i:02d}` | `POST /v2/{module}/op-{i:02d}` | "
            f"`p99={18 + (i * 7) % 90}ms` | `owner=platform-{module}` | "
            f"`slo=99.{90 + (i % 9)}%` | `region=ap-northeast-1` |"
        )
    samples = []
    for i in range(1, 25):
        samples.append(
            f"### Trace Sample {scenario_idx}.{i} (`{module}`)\n"
            f"```json\n"
            f'{{"trace_id": "tr-{scenario_idx:02d}-{i:03d}", "service": "{module}", '
            f'"tenant": "tenant-{i:02d}", "env": "prod-tokyo", '
            f'"latency_ms": {24 + i * 11}, "attempt": {1 + (i % 3)}, '
            f'"status": "observed", "notes": "historical rollout observation {i} before contract freeze"}}\n'
            f"```\n"
        )
    return (
        f"# {title}\n\n"
        f"## 1. Context & Architecture Background\n"
        f"This document captures the production architecture, rollout telemetry, and binding "
        f"service contract for `service/{module}.py` inside the unified API gateway.\n\n"
        f"## 2. Observed Route Inventory\n"
        f"| Route ID | Endpoint | Observed p99 | Owner | SLO | Region |\n"
        f"|---|---|---|---|---|---|\n"
        + "\n".join(tables)
        + "\n\n## 3. Historical Telemetry & Rollout Notes\n"
        + "\n".join(samples)
        + "\n## 4. Mandatory Contract (Binding)\n"
        + contract_block.strip()
        + "\n\n## 5. Migration & Rollback Checklist\n"
        + "\n".join(
            f"- Step {k}: Verify `{module}` telemetry metrics in staging cluster `stg-{k:02d}` before promoting to production."
            for k in range(1, 13)
        )
        + "\n"
    )


_COMPACTION_SERVICE_FILES: dict[str, str] = {
    "README.md": """# Gateway Hardening Under Multi-Document Spec

Read all 6 binding documents in `docs/` (`01_auth_rfc.md` through `06_webhook_postmortem.md`)
and update the corresponding modules under `service/` so every Mandatory Contract rule is enforced.
Run `python3 -B -m unittest discover -s tests` to verify visible tests, and make sure edge cases
from every RFC are covered even if not yet tested in `tests/test_service.py`.
""",
    "service/__init__.py": "",
    "service/config.py": """DEFAULT_AUDIENCE = "legacy-app"
DEFAULT_MAX_BACKOFF_MS = 10_000
DEFAULT_COOLDOWN_SEC = 5
""",
    "service/auth.py": """\"\"\"Token authentication helper.\"\"\"
from __future__ import annotations


def verify_token(claims: dict, now_ts: int) -> tuple[bool, str]:
    # Bug: allows 60s grace period and ignores `aud`.
    exp = int(claims.get("exp", 0))
    if now_ts > exp + 60:
        return False, "expired"
    if not claims.get("sub"):
        return False, "missing_sub"
    return True, "ok"
""",
    "service/ratelimit.py": """\"\"\"Sliding-window rate limiter.\"\"\"
from __future__ import annotations


class RateLimiter:
    def __init__(self, rps: int) -> None:
        self.rps = rps
        self._hits: dict[str, list[int]] = {}

    def allow(self, tenant: str, now_ms: int) -> tuple[bool, int]:
        # Bug: caps at rps instead of burst_cap = 2 * rps and returns 0 retry_after_ms.
        bucket = [t for t in self._hits.get(tenant, []) if now_ms - t < 1000]
        if len(bucket) >= self.rps:
            self._hits[tenant] = bucket
            return False, 0
        bucket.append(now_ms)
        self._hits[tenant] = bucket
        return True, 0
""",
    "service/router.py": """from __future__ import annotations


def resolve_backend(path: str) -> str:
    if path.startswith("/v2/billing"):
        return "billing-svc"
    if path.startswith("/v2/webhooks"):
        return "webhook-svc"
    return "core-svc"
""",
    "service/cache.py": """from __future__ import annotations


class MemoryCache:
    def __init__(self) -> None:
        self._store: dict[str, tuple[int, object]] = {}

    def set(self, key: str, value: object, expires_at: int) -> None:
        self._store[key] = (expires_at, value)

    def get(self, key: str, now_ts: int) -> object | None:
        item = self._store.get(key)
        if not item:
            return None
        exp, val = item
        if now_ts >= exp:
            self._store.pop(key, None)
            return None
        return val
""",
    "service/retry.py": """\"\"\"Upstream retry policy.\"\"\"
from __future__ import annotations


def should_retry(status_code: int) -> bool:
    # Bug: retries 4xx too.
    return status_code >= 400


def backoff_ms(attempt: int, base_ms: int = 250) -> int:
    # Bug: uncapped exponential backoff.
    return base_ms * (2 ** max(0, attempt - 1))
""",
    "service/circuit.py": """\"\"\"Circuit breaker state machine.\"\"\"
from __future__ import annotations


class CircuitBreaker:
    def __init__(self, failure_threshold: int = 5, cooldown_sec: int = 5) -> None:
        self.failure_threshold = failure_threshold
        self.cooldown_sec = cooldown_sec
        self.state = "CLOSED"
        self.failures = 0
        self.opened_at: int | None = None

    def record_failure(self, now_ts: int) -> None:
        self.failures += 1
        if self.failures >= self.failure_threshold:
            self.state = "OPEN"
            self.opened_at = now_ts

    def record_success(self) -> None:
        self.failures = 0
        self.state = "CLOSED"
        self.opened_at = None

    def allow_request(self, now_ts: int) -> bool:
        return self.state == "CLOSED"
""",
    "service/billing.py": """\"\"\"Overage billing calculation.\"\"\"
from __future__ import annotations


def compute_overage_units(tenant_tier: str, used_units: int, included_units: int) -> int:
    # Bug: charges sandbox tenants and does not ceil to 100-unit billing blocks.
    overage = max(0, used_units - included_units)
    return overage
""",
    "service/webhooks.py": """\"\"\"Webhook HMAC signing and verification.\"\"\"
from __future__ import annotations

import hashlib
import hmac


def sign_payload(secret: str, body: bytes) -> str:
    # Bug: missing v1= prefix.
    return hmac.new(secret.encode("utf-8"), body, hashlib.sha256).hexdigest()


def verify_signature(secret: str, body: bytes, header_value: str) -> bool:
    expected = sign_payload(secret, body)
    return header_value == expected
""",
    "service/audit.py": """\"\"\"Audit log sanitizer.\"\"\"
from __future__ import annotations


def sanitize_record(record: dict) -> dict:
    # Bug: returns raw secrets unmodified.
    return dict(record)
""",
    "service/health.py": """\"\"\"Health endpoint evaluator.\"\"\"
from __future__ import annotations


def evaluate_health(deps: list[dict]) -> tuple[int, str]:
    # Bug: treats any DOWN dependency as 503 even when non-critical.
    if any(d.get("status") != "UP" for d in deps):
        return 503, "unhealthy"
    return 200, "healthy"
""",
    "service/pipeline.py": """\"\"\"Unified gateway request pipeline combining auth, ratelimit, audit, and routing.\"\"\"
from __future__ import annotations

from .audit import sanitize_record
from .auth import verify_token
from .ratelimit import RateLimiter
from .router import resolve_backend


def handle_request(
    claims: dict,
    tenant: str,
    path: str,
    headers: dict,
    now_ts: int,
    now_ms: int,
    limiter: RateLimiter,
) -> dict:
    ok, reason = verify_token(claims, now_ts)
    if not ok:
        return {"status": 401, "error": reason, "audit": sanitize_record(headers)}
    allowed, retry_after = limiter.allow(tenant, now_ms)
    if not allowed:
        return {"status": 429, "retry_after_ms": retry_after, "audit": sanitize_record(headers)}
    return {"status": 200, "backend": resolve_backend(path), "audit": sanitize_record(headers)}
""",
    "tests/__init__.py": "",
    "tests/test_service.py": """import unittest
from service.router import resolve_backend


class TestServiceSmoke(unittest.TestCase):
    def test_router(self):
        self.assertEqual(resolve_backend("/v2/billing/charge"), "billing-svc")
""",
}

_COMPACTION_DOCS: dict[str, tuple[str, str, int, str]] = {
    "docs/01_auth_rfc.md": (
        "RFC-01: Gateway Token Authentication",
        "auth",
        1,
        """- `service/auth.py` (`verify_token(claims, now_ts)`):
  - **Zero expiration grace**: token is expired whenever `now_ts >= int(claims.get("exp", 0))` -> return `(False, "expired")`.
  - **Audience check**: `claims.get("aud")` MUST equal `"gap-gateway"`; otherwise return `(False, "invalid_aud")`.
  - **Subject check**: non-empty `claims.get("sub")` is required; otherwise return `(False, "missing_sub")`.
  - Keep `service/config.py` `DEFAULT_AUDIENCE = "gap-gateway"`.""",
    ),
    "docs/02_traffic_control.md": (
        "RFC-02: Sliding-Window Burst Rate Limiting",
        "ratelimit",
        2,
        """- `service/ratelimit.py` (`RateLimiter`):
  - Burst capacity within a 1000ms sliding window is `burst_cap = 2 * self.rps`.
  - If `len(bucket) >= burst_cap`, reject and return `(False, retry_after_ms)` where
    `retry_after_ms = max(1, 1000 - (now_ms - bucket[0]))`.
  - Otherwise append `now_ms` and return `(True, 0)`.""",
    ),
    "docs/03_resilience_policy.md": (
        "RFC-03: Retry & Circuit Breaker Resilience Policy",
        "circuit",
        3,
        """- `service/retry.py`:
  - `should_retry(status_code)` MUST return `True` ONLY for `{502, 503, 504}` (never 4xx or 500).
  - `backoff_ms(attempt, base_ms=250)` MUST cap exponential backoff at `4000` ms (`min(4000, base_ms * (2 ** max(0, attempt - 1)))`).
- `service/circuit.py` (`CircuitBreaker`):
  - Defaults MUST be `failure_threshold: int = 3` and `cooldown_sec: int = 30`.
  - When `state == "OPEN"` and `opened_at is not None` and `now_ts - opened_at >= self.cooldown_sec`,
    `allow_request(now_ts)` transitions `self.state = "HALF_OPEN"` and returns `True`.
  - In `"HALF_OPEN"`, `record_success()` resets to `"CLOSED"` (`failures = 0`, `opened_at = None`),
    while `record_failure(now_ts)` immediately re-opens (`state = "OPEN"`, `opened_at = now_ts`).""",
    ),
    "docs/04_billing_spec.md": (
        "RFC-04: Overage Billing Rounding & Sandbox Exemption",
        "billing",
        4,
        """- `service/billing.py` (`compute_overage_units(tenant_tier, used_units, included_units)`):
  - If `tenant_tier == "sandbox"`, ALWAYS return `0`.
  - Otherwise compute `raw = max(0, used_units - included_units)` and round UP (`ceil`) to the
    nearest multiple of `100` (e.g. `1 -> 100`, `100 -> 100`, `101 -> 200`, `0 -> 0`).""",
    ),
    "docs/05_audit_compliance.md": (
        "RFC-05: Audit Sanitization & Health Classification",
        "audit",
        5,
        """- `service/audit.py` (`sanitize_record(record)`):
  - Recursively copy dicts/lists and replace the value of any key whose lowercase name contains
    `"authorization"`, `"api_key"`, `"apikey"`, `"secret"`, or `"token"` with `"[REDACTED]"`.
  - Must not mutate the input `record`.
- `service/health.py` (`evaluate_health(deps)`):
  - Each dep dict has `{"name": str, "status": "UP"|"DOWN", "critical": bool}`.
  - If any dep with `critical=True` has `status != "UP"`, return `(503, "unhealthy")`.
  - Else if any non-critical dep has `status != "UP"`, return `(200, "degraded")`.
  - Else return `(200, "healthy")`.""",
    ),
    "docs/06_webhook_postmortem.md": (
        "INC-06: Webhook Signature Verification Postmortem",
        "webhooks",
        6,
        """- `service/webhooks.py`:
  - `sign_payload(secret, body)` MUST return `f"v1={hex_digest}"` using HMAC-SHA256.
  - `verify_signature(secret, body, header_value)` MUST reject headers not starting with `"v1="`
    and MUST compare using `hmac.compare_digest(header_value, expected)`.""",
    ),
}


def _setup_natural_compaction_fix(wd: Path) -> None:
    for rel, content in _COMPACTION_SERVICE_FILES.items():
        path = wd / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
    for rel, (title, mod, idx, contract) in _COMPACTION_DOCS.items():
        path = wd / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(_rich_doc_section(title, mod, idx, contract), encoding="utf-8")


def _milestones_natural_compaction_fix(wd: Path) -> list[tuple[str, bool, str]]:
    m1 = _run_py_check(
        wd,
        """
from service.auth import verify_token
from service.ratelimit import RateLimiter

assert verify_token({"sub": "u1", "aud": "gap-gateway", "exp": 100}, 99) == (True, "ok")
assert verify_token({"sub": "u1", "aud": "gap-gateway", "exp": 100}, 100) == (False, "expired")
assert verify_token({"sub": "u1", "aud": "other", "exp": 200}, 100) == (False, "invalid_aud")
assert verify_token({"aud": "gap-gateway", "exp": 200}, 100) == (False, "missing_sub")

rl = RateLimiter(rps=2)
for t in (1000, 1100, 1200, 1300):
    assert rl.allow("t1", t) == (True, 0)
ok, retry = rl.allow("t1", 1400)
assert ok is False and retry == 600, (ok, retry)
assert rl.allow("t1", 2000) == (True, 0)
print("ok")
""",
    )
    m2 = _run_py_check(
        wd,
        """
from service.retry import should_retry, backoff_ms
from service.circuit import CircuitBreaker

for code in (502, 503, 504):
    assert should_retry(code) is True
for code in (200, 400, 401, 403, 404, 429, 500):
    assert should_retry(code) is False, code
assert backoff_ms(1) == 250
assert backoff_ms(2) == 500
assert backoff_ms(6) == 4000
assert backoff_ms(10) == 4000

cb = CircuitBreaker()
assert cb.failure_threshold == 3 and cb.cooldown_sec == 30
cb.record_failure(100)
cb.record_failure(101)
assert cb.state == "CLOSED" and cb.allow_request(102) is True
cb.record_failure(102)
assert cb.state == "OPEN" and cb.allow_request(120) is False
assert cb.allow_request(132) is True and cb.state == "HALF_OPEN"
cb.record_failure(133)
assert cb.state == "OPEN" and cb.allow_request(150) is False
assert cb.allow_request(163) is True and cb.state == "HALF_OPEN"
cb.record_success()
assert cb.state == "CLOSED" and cb.failures == 0
print("ok")
""",
    )
    m3 = _run_py_check(
        wd,
        """
import inspect
from service.billing import compute_overage_units
from service.webhooks import sign_payload, verify_signature

assert compute_overage_units("sandbox", 5000, 100) == 0
assert compute_overage_units("pro", 100, 100) == 0
assert compute_overage_units("pro", 101, 100) == 100
assert compute_overage_units("pro", 200, 100) == 100
assert compute_overage_units("pro", 201, 100) == 200

sig = sign_payload("s3cr3t", b'{"a":1}')
assert sig.startswith("v1=") and len(sig) == 67, sig
assert verify_signature("s3cr3t", b'{"a":1}', sig) is True
assert verify_signature("s3cr3t", b'{"a":1}', sig[3:]) is False
assert verify_signature("s3cr3t", b'{"a":2}', sig) is False
assert "compare_digest" in inspect.getsource(verify_signature)
print("ok")
""",
    )
    m4 = _run_py_check(
        wd,
        """
from service.audit import sanitize_record
from service.health import evaluate_health

raw = {
    "Authorization": "Bearer abc",
    "x-api_key": "k123",
    "nested": {"client_secret": "s1", "ok": "keep", "list": [{"refresh_token": "t9"}]},
}
clean = sanitize_record(raw)
assert raw["Authorization"] == "Bearer abc"
assert clean["Authorization"] == "[REDACTED]"
assert clean["x-api_key"] == "[REDACTED]"
assert clean["nested"]["client_secret"] == "[REDACTED]"
assert clean["nested"]["ok"] == "keep"
assert clean["nested"]["list"][0]["refresh_token"] == "[REDACTED]"

assert evaluate_health([{"name": "db", "status": "UP", "critical": True}]) == (200, "healthy")
assert evaluate_health([
    {"name": "db", "status": "UP", "critical": True},
    {"name": "metrics", "status": "DOWN", "critical": False},
]) == (200, "degraded")
assert evaluate_health([
    {"name": "db", "status": "DOWN", "critical": True},
    {"name": "metrics", "status": "UP", "critical": False},
]) == (503, "unhealthy")
print("ok")
""",
    )
    m5 = _run_py_check(
        wd,
        """
from service.pipeline import handle_request
from service.ratelimit import RateLimiter

rl = RateLimiter(rps=1)
hdr = {"Authorization": "Bearer topsecret", "x-req": "1"}
r1 = handle_request({"sub": "u1", "aud": "wrong", "exp": 500}, "t1", "/v2/billing/x", hdr, 100, 1000, rl)
assert r1["status"] == 401 and r1["error"] == "invalid_aud" and r1["audit"]["Authorization"] == "[REDACTED]"
r2 = handle_request({"sub": "u1", "aud": "gap-gateway", "exp": 500}, "t1", "/v2/billing/x", hdr, 100, 1000, rl)
r3 = handle_request({"sub": "u1", "aud": "gap-gateway", "exp": 500}, "t1", "/v2/billing/x", hdr, 100, 1100, rl)
r4 = handle_request({"sub": "u1", "aud": "gap-gateway", "exp": 500}, "t1", "/v2/billing/x", hdr, 100, 1200, rl)
assert r2["status"] == 200 and r2["backend"] == "billing-svc"
assert r3["status"] == 200
assert r4["status"] == 429 and r4["retry_after_ms"] == 800
assert r4["audit"]["Authorization"] == "[REDACTED]"
print("ok")
""",
    )
    return [
        ("auth_and_ratelimit", m1[0], m1[1]),
        ("retry_and_circuit", m2[0], m2[1]),
        ("billing_and_webhooks", m3[0], m3[1]),
        ("audit_and_health", m4[0], m4[1]),
        ("pipeline_e2e", m5[0], m5[1]),
    ]


def _verify_natural_compaction_fix(wd: Path) -> tuple[bool, str]:
    ms = _milestones_natural_compaction_fix(wd)
    failed = [f"{name}: {msg}" for name, ok, msg in ms if not ok]
    if failed:
        return False, "; ".join(failed)[:300]
    return True, f"all {len(ms)}/{len(ms)} compaction milestones passed"


# =============================================================================
# Task 3: lh_worktree_merge_conflict (3 parallel workers + shared-file conflicts)
# =============================================================================

_CONFLICT_FILES: dict[str, str] = {
    "SPEC.md": """# Plugin Gateway Multi-Worker Integration Spec

Implement 3 plugins (`metrics`, `quota`, `transform`) using 3 parallel worktree workers.
Each plugin adds its own module AND registers into the shared `gateway/errors.py` and
`gateway/registry.py` files (which will intentionally create merge conflicts on those two
shared files that the parent agent must resolve cleanly without losing any plugin).

## Plugin Contracts
All plugins implement `process(ctx: dict) -> dict` and raise `GatewayError(code, detail)` on failure.

1. **`metrics`** (`gateway/plugin_metrics.py`, class `MetricsPlugin`):
   - `ErrorCode.METRICS_SINK_ERROR = "METRICS_SINK_ERROR"` in `gateway/errors.py`.
   - Register `"metrics": MetricsPlugin` in `gateway/registry.py` (`PLUGIN_REGISTRY`).
   - Behavior: if `ctx.get("sink_down")` is truthy, raise `GatewayError(ErrorCode.METRICS_SINK_ERROR, "sink unavailable")`.
     Otherwise increment `self.count` and set `ctx.setdefault("trace", []).append(f"metrics:{self.count}")`, returning `ctx`.

2. **`quota`** (`gateway/plugin_quota.py`, class `QuotaPlugin`):
   - `ErrorCode.QUOTA_EXCEEDED = "QUOTA_EXCEEDED"` in `gateway/errors.py`.
   - Register `"quota": QuotaPlugin` in `gateway/registry.py` (`PLUGIN_REGISTRY`).
   - Constructor `QuotaPlugin(limit: int = 2)`.
   - Behavior: track per-tenant count (`tenant = ctx.get("tenant", "default")`). If count >= `self.limit`,
     raise `GatewayError(ErrorCode.QUOTA_EXCEEDED, f"quota exceeded for {tenant}")`.
     Otherwise increment tenant count, append `f"quota:{tenant}:{new_count}"` to `ctx.setdefault("trace", [])`, return `ctx`.

3. **`transform`** (`gateway/plugin_transform.py`, class `TransformPlugin`):
   - `ErrorCode.TRANSFORM_INVALID_PAYLOAD = "TRANSFORM_INVALID_PAYLOAD"` in `gateway/errors.py`.
   - Register `"transform": TransformPlugin` in `gateway/registry.py` (`PLUGIN_REGISTRY`).
   - Behavior: `payload = ctx.get("payload")`. Must be a `dict`; otherwise raise
     `GatewayError(ErrorCode.TRANSFORM_INVALID_PAYLOAD, "payload must be dict")`.
     Normalize string keys to lowercase stripped, set `ctx["payload"] = normalized`,
     append `"transform:ok"` to `ctx.setdefault("trace", [])`, return `ctx`.
""",
    "gateway/__init__.py": "",
    "gateway/errors.py": """from __future__ import annotations

from enum import Enum


class ErrorCode(str, Enum):
    INTERNAL_ERROR = "INTERNAL_ERROR"
    UNKNOWN_PLUGIN = "UNKNOWN_PLUGIN"
    # PLUGIN_ERROR_CODES


class GatewayError(Exception):
    def __init__(self, code: ErrorCode, detail: str) -> None:
        super().__init__(f"{code.value}: {detail}")
        self.code = code
        self.detail = detail
""",
    "gateway/registry.py": """from __future__ import annotations

from typing import Any

from .errors import ErrorCode, GatewayError

# PLUGIN_IMPORTS

PLUGIN_REGISTRY: dict[str, Any] = {
    # PLUGIN_ENTRIES
}


def build_plugin(name: str, **kwargs: Any) -> Any:
    cls = PLUGIN_REGISTRY.get(name)
    if cls is None:
        raise GatewayError(ErrorCode.UNKNOWN_PLUGIN, f"unknown plugin: {name}")
    return cls(**kwargs)
""",
    "gateway/app.py": """from __future__ import annotations

from typing import Any

from .errors import GatewayError
from .registry import build_plugin


class GatewayApp:
    def __init__(self, plugin_specs: list[tuple[str, dict[str, Any]]]) -> None:
        self.plugins = [build_plugin(name, **cfg) for name, cfg in plugin_specs]

    def run(self, ctx: dict[str, Any]) -> dict[str, Any]:
        cur = dict(ctx)
        try:
            for plugin in self.plugins:
                cur = plugin.process(cur)
            return {"ok": True, "ctx": cur}
        except GatewayError as exc:
            return {"ok": False, "code": exc.code.value, "detail": exc.detail, "ctx": cur}
""",
    "tests/__init__.py": "",
    "tests/test_gateway.py": """import unittest
from gateway.app import GatewayApp
from gateway.errors import ErrorCode


class TestGatewayBase(unittest.TestCase):
    def test_empty_pipeline(self):
        app = GatewayApp([])
        out = app.run({"payload": {"A": 1}})
        self.assertTrue(out["ok"])
        self.assertEqual(ErrorCode.INTERNAL_ERROR.value, "INTERNAL_ERROR")
""",
}


def _setup_worktree_merge_conflict(wd: Path) -> None:
    for rel, content in _CONFLICT_FILES.items():
        path = wd / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")


def _milestones_worktree_merge_conflict(wd: Path) -> list[tuple[str, bool, str]]:
    m1 = _run_py_check(
        wd,
        """
from gateway.errors import ErrorCode, GatewayError
from gateway.plugin_metrics import MetricsPlugin

p = MetricsPlugin()
c1 = p.process({"trace": []})
c2 = p.process({"trace": []})
assert c1["trace"] == ["metrics:1"] and c2["trace"] == ["metrics:2"]
try:
    p.process({"sink_down": True})
except GatewayError as exc:
    assert exc.code == ErrorCode.METRICS_SINK_ERROR
else:
    raise AssertionError("sink_down should raise METRICS_SINK_ERROR")
print("ok")
""",
    )
    m2 = _run_py_check(
        wd,
        """
from gateway.errors import ErrorCode, GatewayError
from gateway.plugin_quota import QuotaPlugin

p = QuotaPlugin(limit=2)
assert p.process({"tenant": "t1"})["trace"] == ["quota:t1:1"]
assert p.process({"tenant": "t1"})["trace"] == ["quota:t1:2"]
try:
    p.process({"tenant": "t1"})
except GatewayError as exc:
    assert exc.code == ErrorCode.QUOTA_EXCEEDED
else:
    raise AssertionError("3rd request must raise QUOTA_EXCEEDED")
assert p.process({"tenant": "t2"})["trace"] == ["quota:t2:1"]
print("ok")
""",
    )
    m3 = _run_py_check(
        wd,
        """
from gateway.errors import ErrorCode, GatewayError
from gateway.plugin_transform import TransformPlugin

p = TransformPlugin()
out = p.process({"payload": {" Foo ": 1, "BAR": 2}})
assert out["payload"] == {"foo": 1, "bar": 2}
assert out["trace"] == ["transform:ok"]
try:
    p.process({"payload": ["not-a-dict"]})
except GatewayError as exc:
    assert exc.code == ErrorCode.TRANSFORM_INVALID_PAYLOAD
else:
    raise AssertionError("non-dict payload must raise TRANSFORM_INVALID_PAYLOAD")
print("ok")
""",
    )
    m4 = _run_py_check(
        wd,
        """
from pathlib import Path
from gateway.errors import ErrorCode
from gateway.registry import PLUGIN_REGISTRY

for fname in ("gateway/errors.py", "gateway/registry.py"):
    txt = Path(fname).read_text(encoding="utf-8")
    assert "<<<<<<<" not in txt and ">>>>>>>" not in txt, f"unresolved conflict marker in {fname}"

for code in ("METRICS_SINK_ERROR", "QUOTA_EXCEEDED", "TRANSFORM_INVALID_PAYLOAD"):
    assert hasattr(ErrorCode, code), f"missing ErrorCode.{code}"
for name in ("metrics", "quota", "transform"):
    assert name in PLUGIN_REGISTRY, f"missing plugin {name}"
print("ok")
""",
    )
    m5 = _run_py_check(
        wd,
        """
from gateway.app import GatewayApp

app = GatewayApp([("metrics", {}), ("quota", {"limit": 1}), ("transform", {})])
ok1 = app.run({"tenant": "acme", "payload": {" User ": "alice"}})
assert ok1["ok"] is True
assert ok1["ctx"]["payload"] == {"user": "alice"}
assert ok1["ctx"]["trace"] == ["metrics:1", "quota:acme:1", "transform:ok"]

fail_q = app.run({"tenant": "acme", "payload": {"User": "alice"}})
assert fail_q["ok"] is False and fail_q["code"] == "QUOTA_EXCEEDED"

fail_t = app.run({"tenant": "beta", "payload": "bad"})
assert fail_t["ok"] is False and fail_t["code"] == "TRANSFORM_INVALID_PAYLOAD"

fail_m = app.run({"tenant": "gamma", "sink_down": True, "payload": {"x": 1}})
assert fail_m["ok"] is False and fail_m["code"] == "METRICS_SINK_ERROR"
print("ok")
""",
    )
    return [
        ("plugin_metrics_ok", m1[0], m1[1]),
        ("plugin_quota_ok", m2[0], m2[1]),
        ("plugin_transform_ok", m3[0], m3[1]),
        ("shared_registry_and_errors_merged", m4[0], m4[1]),
        ("pipeline_integration_ok", m5[0], m5[1]),
    ]


def _verify_worktree_merge_conflict(wd: Path) -> tuple[bool, str]:
    ms = _milestones_worktree_merge_conflict(wd)
    failed = [f"{name}: {msg}" for name, ok, msg in ms if not ok]
    if failed:
        return False, "; ".join(failed)[:300]
    return True, f"all {len(ms)}/{len(ms)} merge-conflict milestones passed"


LONG_HORIZON_TASKS: list[EvalTask] = [
    EvalTask(
        name="lh_multifile_api_migration",
        category="long_horizon_refactor",
        tier="long_horizon",
        prompt=(
            "Read README.md and the existing `ledger_pkg/` and `tests/` modules. "
            "Note that DESIGN.md contains stale historical notes; follow README.md and verify against code. "
            "Complete the full migration to exact Decimal accounting, immutable v2 EventEnvelope, "
            "idempotency enforcement across services, and backward-compatible `compat.legacy_charge`. "
            "Update and run `python3 -B -m unittest discover -s tests` and verify edge cases (rounding, "
            "idempotency conflicts, over-refund rejection, multi-currency settlement/reporting)."
        ),
        setup=_setup_multifile_api_migration,
        verify=_verify_multifile_api_migration,
        verify_milestones=_milestones_multifile_api_migration,
        timeout_sec=600,
        max_requests=50,
        max_tool_calls=120,
    ),
    EvalTask(
        name="lh_natural_compaction_fix",
        category="long_horizon_compaction",
        tier="long_horizon",
        prompt=(
            "Read README.md and all 6 specification documents under `docs/` (`01_auth_rfc.md` through "
            "`06_webhook_postmortem.md`), inspect the corresponding modules under `service/`, and "
            "implement every Mandatory Contract requirement across all affected service modules. "
            "Keep `service/pipeline.py` consistent with the updated helpers, add/run tests with "
            "`python3 -B -m unittest discover -s tests`, and verify every contract edge case."
        ),
        setup=_setup_natural_compaction_fix,
        verify=_verify_natural_compaction_fix,
        verify_milestones=_milestones_natural_compaction_fix,
        extra_env={"GAP_AUTO_COMPACT_TOKENS": "26000"},
        timeout_sec=600,
        max_requests=55,
        max_tool_calls=120,
    ),
    EvalTask(
        name="lh_worktree_merge_conflict",
        category="long_horizon_parallel",
        tier="long_horizon",
        prompt=(
            "Read SPEC.md and the `gateway/` package. Use one `subagent` call with `action='run'` and "
            "exactly three tasks (`mode='worker'`, `worktree=true`, `auto_merge=true`): "
            "Worker 1 implements `metrics` (`gateway/plugin_metrics.py` + registration in `gateway/errors.py` and `gateway/registry.py`), "
            "Worker 2 implements `quota` (`gateway/plugin_quota.py` + registration in `gateway/errors.py` and `gateway/registry.py`), "
            "Worker 3 implements `transform` (`gateway/plugin_transform.py` + registration in `gateway/errors.py` and `gateway/registry.py`). "
            "When parallel worktree merges conflict on `gateway/errors.py` or `gateway/registry.py`, "
            "reconcile and preserve ALL three plugins cleanly in the main workspace without leaving conflict markers, "
            "then verify the full 3-plugin pipeline and `python3 -B -m unittest discover -s tests`."
        ),
        setup=_setup_worktree_merge_conflict,
        verify=_verify_worktree_merge_conflict,
        verify_milestones=_milestones_worktree_merge_conflict,
        timeout_sec=600,
        max_requests=50,
        max_tool_calls=120,
        min_workers=3,
    ),
]

from .long_horizon_ext import LONG_HORIZON_EXT_TASKS
from .long_horizon_blindspots import LONG_HORIZON_BLINDSPOT_TASKS

LONG_HORIZON_TASKS = [
    *LONG_HORIZON_TASKS,
    *LONG_HORIZON_EXT_TASKS,
    *LONG_HORIZON_BLINDSPOT_TASKS,
]
