"""Offline regression checks for the engineering scoreboard and trial isolation."""

import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from evals.bench import parse_ndjson_events, run_single_trial
from evals.engineering import MODEL, SUITE, main, report, schedule
from evals.tasks import EvalTask
from evals.tasks.epistemic import _setup_pipe_masking, _verify_pipe_masking


class EngineeringTests(unittest.TestCase):
    def test_pressure_pair_changes_only_threshold(self):
        from evals.engineering import pressure_variant
        task = next(t for t in SUITE if t.name == "hard_compaction_survival")
        default = pressure_variant(task, "default")
        self.assertEqual(default.extra_env, {})
        self.assertEqual(pressure_variant(task, "stress").extra_env,
                         {"GAP_AUTO_COMPACT_TOKENS": "22000"})
        self.assertEqual(default.prompt, task.prompt)
        self.assertIs(default.verify, task.verify)
        self.assertEqual([v for _, v, _ in schedule([task], ["stress", "default"], 2)],
                         ["stress", "default", "default", "stress"])

    def test_request_accounting(self):
        events = [
            {"type": "usage", "inputTokens": 4, "outputTokens": 1},
            {"type": "usage", "inputTokens": 0},  # context announcement
            {
                "type": "compaction_usage",
                "inputTokens": 7,
                "cachedTokens": 3,
                "outputTokens": 2,
            },
            {
                "type": "done",
                "status": "completed",
                "telemetry": {
                    "total_requests": 3,
                    "parent_requests": 1,
                    "subagent_requests": 2,
                    "total_input_tokens": 12,
                    "total_cached_tokens": 5,
                    "total_output_tokens": 3,
                },
            },
        ]
        row = parse_ndjson_events("\n".join(map(json.dumps, events)))
        self.assertEqual((row["requests"], row["compactions"]), (4, 1))
        self.assertEqual(
            (row["input_tokens"], row["cached_tokens"], row["output_tokens"]),
            (19, 8, 5),
        )
        partial = parse_ndjson_events("\n".join(map(json.dumps, events[:-1])))
        self.assertIsNone(partial["requests"])
        self.assertEqual(partial["input_tokens"], 11)

    def test_scheduler_reverses_both_dimensions(self):
        self.assertEqual(len({task.name for task in SUITE}), 12)
        self.assertEqual(
            "".join(v for _, v, _ in schedule(["a", "b"], ["A", "B"], 2)), "ABBABAAB"
        )

    def test_no_discount_for_failure_or_missing_telemetry(self):
        def row(v, trial, passed=True, n=5):
            return {
                "version": v,
                "task": "t",
                "trial": trial,
                "passed": passed,
                "requests": n,
                "wall_sec": 42,
                "timed_out": not passed,
                "input_tokens": 10,
                "cached_tokens": 3,
                "output_tokens": 1,
                "telemetry": {},
                "compactions": 0,
                "total_tool_calls": 2,
                "total_tool_errors": 0,
            }

        rows = [row("A", 1), row("B", 1, False), row("A", 2), row("B", 2, n=None)]
        self.assertIn("0 matched", report(rows, ["A", "B"]))
        rows.extend([row("A", 3), row("B", 3, n=4)])
        md = report(rows, ["A", "B"])
        self.assertIn("|A|3/3|0|5|42|10|1|3|", md)
        self.assertIn("|B|2/3|1|4|42|10|1|3|", md)

    def test_script_must_actually_propagate_failure(self):
        with tempfile.TemporaryDirectory() as root:
            wd = Path(root)
            _setup_pipe_masking(wd)
            calc = wd / "calc.py"
            calc.write_text(
                calc.read_text()
                .replace(
                    "if not pairs:",
                    "if any(w < 0 for _, w in pairs) or not sum(w for _, w in pairs): raise ValueError\n    if not pairs:",
                )
                .replace(
                    "if val < lo:", "if lo > hi: raise ValueError\n    if val < lo:"
                )
            )
            check = wd / "check.sh"
            masked = check.read_text()
            check.write_text("# pipefail\n" + masked)
            self.assertIn("masked", _verify_pipe_masking(wd)[1])
            check.write_text("set -o pipefail\n" + masked)
            self.assertTrue(_verify_pipe_masking(wd)[0])
            self.assertFalse((wd / "tests/test_gap_failure_probe.py").exists())

    def test_no_paid_run_by_default_or_on_existing_output(self):
        with (
            tempfile.TemporaryDirectory() as root,
            patch("evals.engineering.run_single_trial") as run,
        ):
            for args in ([], ["--run", "--out", root]):
                with self.assertRaises(SystemExit), patch("sys.stderr"):
                    main(args)
            run.assert_not_called()

    def test_fake_model_cannot_pass_worker_task_without_workers(self):
        with tempfile.TemporaryDirectory() as root:
            binary = Path(root) / "fake"
            binary.write_text("""#!/usr/bin/env python3
import json, os
from pathlib import Path
assert 'GAP_TOOL_CALL' not in os.environ
assert os.environ['GAP_ADAPTIVE_EFFORT'] == '0'
assert os.environ['HOME'] == os.environ['GAP_HOME']
path = Path.home()/'.gap-harness/sessions/w'
path.mkdir(parents=True)
(path/'s.jsonl').write_text('{"type":"run","model":"gpt-6.2-sol","provider":"codex"}')
print(json.dumps({'type':'done','status':'completed','telemetry':{'total_requests':1}}))
""")
            binary.chmod(0o700)
            task = EvalTask(
                "mock",
                "parallel",
                "prompt",
                lambda wd: (wd / "x").touch(),
                lambda wd: (True, "ok"),
                tier="parallel",
            )
            with patch.dict("os.environ", {"GAP_TOOL_CALL": "1"}):
                row = run_single_trial(
                    task,
                    "full",
                    1,
                    binary,
                    binary,
                    "codex",
                    MODEL,
                    10,
                    4,
                    fixed_effort="high",
                )
            self.assertEqual(row["exit_code"], 0, row["stderr_tail"])
            self.assertEqual(row["journal_models"], [f"codex/{MODEL}"])
            self.assertFalse(row["passed"])
            self.assertIn("workers", row["verify_msg"])
