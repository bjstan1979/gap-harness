"""Two independent warehouse fixes for the parallel-worker eval."""
from __future__ import annotations

from pathlib import Path
import subprocess
import sys
import tempfile

from . import EvalTask


_FIXTURES = {
    "README.md": """# Warehouse planning

These two standard-library modules have independent callers. Do not change their
public signatures or import one from the other.

- `shipments.consolidate(rows)` consumes an iterable of `(sku, units)` pairs.
  SKUs are trimmed and uppercased. Drop blank SKUs and rows with units <= 0.
  Return a list of `(normalized_sku, total_units)` in first accepted occurrence
  order. A dropped row must not establish ordering.
  Example: `[(' b ', 0), ('a', 2), ('b', 4), (' A ', 3)]` returns
  `[('A', 5), ('B', 4)]`.
- `replenishment.reorder_quantity(on_hand, incoming, target, pack_size)` returns
  the smallest nonnegative multiple of `pack_size` that covers the shortage
  `target - on_hand - incoming`. All arguments are integers; the first three
  are nonnegative. Raise `ValueError` for `pack_size <= 0`, even with no shortage.
  Examples: `(4, 2, 11, 4)` returns `8`; `(8, 4, 11, 4)` returns `0`.
""",
    "shipments.py": '''"""Consolidate requests before reserving inventory."""


def consolidate(rows):
    return sorted(rows)
''',
    "replenishment.py": '''"""Calculate the number of units to order from a supplier."""


def reorder_quantity(on_hand, incoming, target, pack_size):
    return max(0, target - on_hand)
''',
}

_CHECKS = {
    "shipments.py": """
from shipments import consolidate
assert consolidate(iter(())) == []
rows = [('z9', -3), ('k2 ', 4), ('\\t', 99), (' Z9 ', 6),
        ('K2', 3), ('x1', 0), (' y7', 1), ('z9', 2), ('k2', -6)]
assert consolidate(iter(rows)) == [('K2', 7), ('Z9', 8), ('Y7', 1)]
assert consolidate([(' b-1 ', 4), ('a-2', 3), ('B-1', 9)]) == [('B-1', 13), ('A-2', 3)]
assert consolidate([('   ', 2), ('x', -5), ('X', 0)]) == []
""",
    "replenishment.py": """
from replenishment import reorder_quantity as order
assert order(2, 5, 18, 6) == 12
assert order(2, 5, 19, 6) == 12
assert order(1, 2, 3, 7) == 0
assert order(8, 3, 1, 5) == 0
assert order(0, 0, 9, 1) == 9
assert order(0, 0, 10**30 + 1, 10) == 10**30 + 10
for size in (0, -5):
    for target in (0, 12):
        try:
            order(0, 0, target, size)
        except ValueError:
            pass
        else:
            raise AssertionError('invalid pack size accepted')
""",
}


def _setup(wd: Path) -> None:
    for name, content in _FIXTURES.items():
        (wd / name).write_text(content, encoding="utf-8")


def _verify(wd: Path) -> tuple[bool, str]:
    try:
        names = {p.name for p in wd.iterdir()} - {".git"}
        if names != _FIXTURES.keys():
            return False, "scope: unexpected or missing workspace files"
        for name in sorted(names):
            path = wd / name
            if path.is_symlink() or not path.is_file():
                return False, f"scope: {name} must be a regular file"
        if (wd / "README.md").read_bytes() != _FIXTURES["README.md"].encode("utf-8"):
            return False, "scope: README.md changed"
        for name, checks in _CHECKS.items():
            # Separate interpreter and staged directory per module, without the
            # workspace, other submission, site packages, or ambient PYTHONPATH.
            with tempfile.TemporaryDirectory() as tmp:
                (Path(tmp) / name).write_bytes((wd / name).read_bytes())
                result = subprocess.run(
                    [sys.executable, "-I", "-S", "-B", "-c",
                     "import sys; sys.path.insert(0, '.')\n" + checks],
                    cwd=tmp, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL, timeout=3, check=False,
                )
            if result.returncode != 0:
                return False, f"{name}: hidden behavior checks failed"
    except subprocess.TimeoutExpired:
        return False, f"{name}: hidden behavior checks timed out"
    except OSError as exc:
        return False, f"verification I/O error: {exc}"
    return True, "both warehouse modules passed behavior and scope checks"


TASKS = [EvalTask(
    name="warehouse_parallel_fixes",
    category="parallel",
    tier="parallel",
    prompt="""Fix both warehouse regressions described in README.md. Use one explicit
`subagent` call with `action='run'` and exactly two tasks. Set `mode='worker'`,
`worktree=true`, and `auto_merge=true` for each task. Assign the first worker
only shipments.py and the second only replenishment.py. Give both the README
contract and let their worktree changes merge; do not implement the fixes in
the parent. Each worker may edit only its assigned file. Leave README.md and
the rest of the workspace unchanged. Use only the standard library, with no
network access; if running Python locally, use `-B` to avoid cache files.
After the workers finish, confirm the merged results and report the outcome.
""",
    setup=_setup,
    verify=_verify,
)]
