#!/usr/bin/env python3
"""Unit tests for evals/telemetry.py."""
from __future__ import annotations

import json
from pathlib import Path
import tempfile
import unittest

from evals.telemetry import aggregate_sessions, analyze_session_file


class TelemetryTests(unittest.TestCase):
    def test_effective_and_passthrough_review_and_error_classification(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "sess-1.jsonl"
            records = [
                {"id": "e_1", "timestamp": "2026-12-23T01:00:00+00:00", "type": "checkpoint", "label": "turn: fix bug", "auto": True},
                {"id": "e_2", "timestamp": "2026-12-23T01:00:00+00:00", "type": "message", "message": {"role": "user", "content": "fix bug"}},
                {"id": "e_3", "timestamp": "2026-12-23T01:00:01+00:00", "type": "run", "status": "running", "provider": "codebuddy", "model": "hy4flash-free"},
                {
                    "id": "e_4",
                    "timestamp": "2026-12-23T01:00:02+00:00",
                    "type": "message",
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [
                            {"id": "c1", "name": "edit", "arguments": "{}"},
                            {"id": "c2", "name": "gap_review", "arguments": "{}"},
                        ],
                    },
                },
                {
                    "id": "e_5",
                    "timestamp": "2026-12-23T01:00:03+00:00",
                    "type": "message",
                    "message": {"role": "tool", "tool_call_id": "c1", "tool_name": "edit", "content": "Error: file hash changed since last read", "is_error": True},
                },
                {
                    "id": "e_6",
                    "timestamp": "2026-12-23T01:00:04+00:00",
                    "type": "message",
                    "message": {"role": "tool", "tool_call_id": "c2", "tool_name": "gap_review", "content": "review prompt", "is_error": False},
                },
                {
                    "id": "e_7",
                    "timestamp": "2026-12-23T01:00:05+00:00",
                    "type": "message",
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{"id": "c3", "name": "bash", "arguments": "{\"command\":\"pytest\"}"}],
                    },
                },
                {"id": "e_8", "timestamp": "2026-12-23T01:00:06+00:00", "type": "shell", "tool_call_id": "c3", "journaled": 2},
                {"id": "e_9", "timestamp": "2026-12-23T01:00:07+00:00", "type": "run", "status": "completed", "provider": "codebuddy", "model": "hy4flash-free"},
                # Second turn: passthrough review (no action after gap_review)
                {"id": "e_10", "timestamp": "2026-12-23T01:01:00+00:00", "type": "message", "message": {"role": "user", "content": "check again"}},
                {
                    "id": "e_11",
                    "timestamp": "2026-12-23T01:01:01+00:00",
                    "type": "message",
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [
                            {"id": "c4", "name": "bash", "arguments": "{\"command\":\"ls\"}"},
                            {"id": "c5", "name": "gap_review", "arguments": "{}"},
                        ],
                    },
                },
                {"id": "e_12", "timestamp": "2026-12-23T01:01:02+00:00", "type": "message", "message": {"role": "assistant", "content": "all good", "tool_calls": []}},
            ]
            with p.open("w", encoding="utf-8") as fh:
                for rec in records:
                    fh.write(json.dumps(rec) + "\n")
                fh.write("{torn json line")

            res = analyze_session_file(p)
            self.assertEqual(res["torn_lines"], 1)
            self.assertEqual(res["turns"], 2)
            self.assertEqual(res["coding_turns"], 2)
            self.assertEqual(res["total_reviews"], 2)
            self.assertEqual(res["effective_reviews"], 1)
            self.assertEqual(res["post_review_calls"], 1)
            self.assertEqual(res["tool_errors"]["edit"], 1)
            self.assertEqual(res["tool_error_reasons"]["edit"]["stale_or_unread"], 1)
            self.assertEqual(res["shell_journaled_files"], 2)

            trace = Path(tmp) / "trace.jsonl"
            trace.write_text(
                json.dumps({"type": "review", "staleAfterTestCount": 1, "unresolvedFailureCount": 0}) + "\n"
                + json.dumps({"type": "review_end", "budgetBlocked": False, "reviewOutputTokens": 400, "elapsedMs": 1200}) + "\n",
                encoding="utf-8",
            )
            agg = aggregate_sessions([p], trace_path=trace)
            self.assertAlmostEqual(agg["review_effective_rate"], 0.5)
            self.assertEqual(agg["gap_trace"]["stale_evidence_hits"], 1)
            self.assertEqual(agg["gap_trace"]["avg_review_output_tokens"], 400.0)


class PressureTests(unittest.TestCase):
    def test_only_exact_ranges_crossing_a_boundary(self):
        from evals.telemetry import pressure_counts
        read = dict(kind="read", file=0, start=1, end=8)
        events = [read, dict(kind="compact"), dict(read, file=1),
                  dict(read, start=2), read, read]
        self.assertEqual(pressure_counts(events), dict(
            ranged_reads=5, checkpoints=1, repeated_lines=23, repeated_ranges=2,
            repeats_across_checkpoints=1))


if __name__ == "__main__":
    unittest.main()
