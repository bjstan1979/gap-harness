"""Exercise soak monitoring without a live model or a real harness session."""

import os
from pathlib import Path
import sys
import tempfile
import threading
import unittest
import uuid

from evals.soak_endurance import inspect_session
from evals.soak_process import (
    _matches_session,
    count_orphan_workers,
    find_child_worker_pids,
    find_session_jsonl,
    start_capture,
)


class SoakProcessTests(unittest.TestCase):
    def test_only_alarm_delivery_advances_the_fault_cycle(self):
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "worker.jsonl"
            running = '{"type":"run","status":"running"}\n'
            rang = '{"type":"alarm","event":{"event":"rang"}}\n'
            log.write_text(running)
            self.assertEqual(inspect_session(log)[-2:], (True, 0))
            log.write_text(running + rang + running + running)
            self.assertEqual(inspect_session(log)[-2:], (True, 1))
            log.write_text(log.read_text() + rang + running)
            self.assertEqual(inspect_session(log)[-2:], (True, 2))

    def test_session_lookup_ignores_children_and_discarded_history(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            workspace = home / ".gap-harness" / "sessions" / "v2-example"
            discarded = workspace / "other.rollbacks"
            discarded.mkdir(parents=True)
            (discarded / "parent.jsonl").touch()
            (workspace / "parent-child.jsonl").touch()
            self.assertIsNone(find_session_jsonl(home, "parent"))
            journal = workspace / "parent.jsonl"
            journal.touch()
            self.assertEqual(find_session_jsonl(home, "parent"), journal)

    def test_supervised_worker_uses_proc_self_exe(self):
        worker = b"/proc/self/exe\0-P\0codebuddy\0--session\0job\0--recover\0--stay\0"
        self.assertTrue(_matches_session(worker, "job"))
        self.assertFalse(_matches_session(worker, "jo"))

    def test_capture_both_streams_or_only_stderr(self):
        cmd = [
            sys.executable,
            "-c",
            "import sys; print('out'); print('err', file=sys.stderr)",
        ]
        for stdout in ([], None):
            stderr = []
            proc, readers = start_capture(
                cmd, Path.cwd(), os.environ.copy(), threading.Lock(), stderr, stdout
            )
            self.assertEqual(proc.wait(timeout=10), 0)
            for reader in readers:
                reader.join(timeout=3)
                self.assertFalse(reader.is_alive())
            self.assertEqual(stderr, ["err"])
            if stdout is not None:
                self.assertEqual(stdout, ["out"])

    @unittest.skipUnless(Path("/proc/self/stat").exists(), "requires Linux procfs")
    def test_worker_visible_only_while_running(self):
        session = str(uuid.uuid4())
        cmd = [
            sys.executable,
            "-c",
            "import time; time.sleep(30)",
            "gap-harness",
            "--session",
            session,
        ]
        with tempfile.TemporaryDirectory() as root:
            proc, readers = start_capture(
                cmd, Path(root), os.environ.copy(), threading.Lock(), []
            )
            try:
                self.assertEqual(
                    find_child_worker_pids(os.getpid(), session), [proc.pid]
                )
                self.assertEqual(count_orphan_workers(session), 1)
                self.assertEqual(find_child_worker_pids(os.getpid(), session[:-1]), [])
                self.assertEqual(count_orphan_workers(session[:-1]), 0)
            finally:
                proc.kill()
                proc.wait(timeout=5)
                for reader in readers:
                    reader.join(timeout=3)
            self.assertEqual(count_orphan_workers(session), 0)
