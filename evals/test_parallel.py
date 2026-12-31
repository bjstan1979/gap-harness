"""Offline tests for the parallel task's artifact verifier."""
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from evals.tasks.parallel import TASKS


_SOLUTIONS = {
    "shipments.py": """def consolidate(rows):
    totals = {}
    for sku, units in rows:
        sku = sku.strip().upper()
        if sku and units > 0:
            totals[sku] = totals.get(sku, 0) + units
    return list(totals.items())
""",
    "replenishment.py": """def reorder_quantity(on_hand, incoming, target, pack_size):
    if pack_size <= 0:
        raise ValueError('invalid pack size')
    missing = max(0, target - on_hand - incoming)
    return ((missing + pack_size - 1) // pack_size) * pack_size
""",
}


class ParallelTaskTests(unittest.TestCase):
    def setUp(self):
        self.task, = TASKS
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.wd = Path(tmp.name)
        self.task.setup(self.wd)

    def solve(self, *names):
        for name in names:
            (self.wd / name).write_text(_SOLUTIONS[name], encoding="utf-8")

    def assert_rejected(self, reason):
        ok, msg = self.task.verify(self.wd)
        self.assertFalse(ok, msg)
        self.assertIn(reason, msg)

    def test_both_fixes_pass(self):
        self.assertEqual(self.task.tier, "parallel")
        self.solve(*_SOLUTIONS)
        (self.wd / ".git").mkdir()
        ok, msg = self.task.verify(self.wd)
        self.assertTrue(ok, msg)

    def test_each_starter_output_fails(self):
        self.assert_rejected("shipments.py")
        self.solve("replenishment.py")
        self.assert_rejected("shipments.py")
        self.task.setup(self.wd)
        self.solve("shipments.py")
        self.assert_rejected("replenishment.py")

    def test_readme_examples_alone_do_not_pass(self):
        self.solve("replenishment.py")
        (self.wd / "shipments.py").write_text(
            "def consolidate(rows): return [('A', 5), ('B', 4)]\n", encoding="utf-8",
        )
        self.assert_rejected("shipments.py")

    def test_scope_rejects_extra_files_and_contract_changes(self):
        self.solve(*_SOLUTIONS)
        extra = self.wd / "helper.py"
        extra.touch()
        self.assert_rejected("scope")
        extra.unlink()
        (self.wd / "README.md").write_text("changed", encoding="utf-8")
        self.assert_rejected("scope")

    def test_modules_cannot_depend_on_each_other(self):
        self.solve(*_SOLUTIONS)
        (self.wd / "shipments.py").write_text(
            "import replenishment\n" + _SOLUTIONS["shipments.py"], encoding="utf-8",
        )
        self.assert_rejected("shipments.py")

    def test_timeout_is_a_verification_failure(self):
        self.solve(*_SOLUTIONS)
        with patch("evals.tasks.parallel.subprocess.run",
                   side_effect=subprocess.TimeoutExpired("python", 3)) as run:
            self.assert_rejected("timed out")
        self.assertGreater(run.call_args.kwargs["timeout"], 0)


if __name__ == "__main__":
    unittest.main()
