"""Offline checks: python3 -m unittest evals.test_project."""
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import unittest

from evals.tasks import project


@unittest.skipUnless(project.baseline_available(), f"checkout lacks {project.BASELINE}")
class ProjectTests(unittest.TestCase):
    def test_audits(self):
        cases = {
            "project-timeouts": ("timeouts.json", {
                "bash": [120, 600], "bg_start": [86400, 604800], "bg_wait": [30, 600],
                "worker_wait": [300, 600], "sources": {
                    "bash": ["tools.rs", "shell.rs"], "bg_start": ["jobs.rs"],
                    "bg_wait": ["jobs.rs"], "worker_wait": ["channels.rs", "subagent.rs"],
                },
            }),
            "project-context-budget": ("context.json", {
                "threshold": [1, 16000, 35000, 40000, 240000], "disabled": 90000,
                "override": 90000, "calibration": [0, 350],
                "functions": ["compute_auto_compact_threshold", "effective_context_limit_with",
                              "calibrate_context_tokens"],
            }),
        }
        self.assertEqual({t.name for t in project.TASKS if t.category == "audit"}, set(cases))
        for task in project.TASKS:
            self.assertEqual(task.tier, "project")
            if task.name not in cases:
                continue
            with self.subTest(task=task.name), TemporaryDirectory() as root:
                wd = Path(root)
                task.setup(wd)
                self.assertFalse((wd / "evals").exists())
                self.assertFalse(task.verify(wd)[0])
                filename, answer = cases[task.name]
                output = wd / filename
                for wrong in ("{", "[]", json.dumps({**answer, "extra": 1})):
                    output.write_text(wrong)
                    self.assertFalse(task.verify(wd)[0])
                if "sources" in answer:
                    wrong_sources = {**answer["sources"], "bg_wait": ["jobs.rs", "jobs.rs"]}
                    output.write_text(json.dumps({**answer, "sources": wrong_sources}))
                    self.assertFalse(task.verify(wd)[0])
                output.write_text(json.dumps(answer))
                self.assertEqual(task.verify(wd), (True, "audit verified"))
                source = next((wd / "src").rglob("*.rs"))
                source.unlink()
                self.assertFalse(task.verify(wd)[0])

    def test_code(self):
        cases = {
            "project-session-match": (project.PROCESS, project._SESSION_CHECK, self.fix_session),
            "project-tool-batches": (project.TELEMETRY, project._BATCH_CHECK, self.fix_batches),
        }
        self.assertEqual({t.name for t in project.TASKS if t.category == "code"}, set(cases))
        for task in project.TASKS:
            if task.name not in cases:
                continue
            with self.subTest(task=task.name), TemporaryDirectory() as root:
                wd = Path(root)
                task.setup(wd)
                paths, probe, fix = cases[task.name]
                self.assertEqual({p.relative_to(wd).as_posix() for p in wd.rglob("*") if p.is_file()},
                                 set(paths))
                baseline = project._run_check(wd, probe)
                self.assertEqual(baseline.returncode, 1, baseline.stderr)
                self.assertIn("AssertionError" if fix == self.fix_session else "KeyError: 'tool_batches'",
                              baseline.stderr)
                self.assertFalse(task.verify(wd)[0])
                target = wd / paths[0]
                original = target.read_text()
                target.write_text(original + "\n# Not a fix\n")
                self.assertEqual(task.verify(wd), (False, "hidden behavioral check failed"))
                target.write_text(fix(original))
                self.assertEqual(task.verify(wd), (True, "code checks passed"))
                # A clean Git status must not conceal collateral changes.
                self.git(wd, "init", "-q")
                self.git(wd, "add", ".")
                self.git(wd, "commit", "-qm", "solution")
                self.assertTrue(task.verify(wd)[0])
                (wd / "unrelated.txt").touch()
                self.git(wd, "add", "unrelated.txt")
                self.git(wd, "commit", "-qm", "collateral change")
                self.assertEqual(self.git(wd, "status", "--porcelain"), b"")
                self.assertEqual(task.verify(wd), (False, "out-of-scope change"))

    @staticmethod
    def git(wd, *args):
        return subprocess.check_output(["git", "-c", "user.name=eval", "-c", "user.email=eval@local",
                                        "-c", "commit.gpgsign=false", *args], cwd=wd)

    @staticmethod
    def fix_session(source):
        return source.replace('    sid = session_id.encode()',
                              '    if not session_id:\n        return False\n    sid = session_id.encode()').replace(
            '        arg == b"--session=" + sid or (arg == b"--session" and value == sid)\n',
            '        arg == b"--session" and value == sid\n').replace(
            '    return any(\n', '    return b"--session=" + sid in args or any(\n', 1)

    @staticmethod
    def fix_batches(source):
        return source.replace('    run_statuses:', '    batches = []\n    run_statuses:', 1).replace(
            '                for tc in tcs:', '                if tcs:\n                    batches.append(len(tcs))\n'
            '                for tc in tcs:', 1).replace(
            '        "session_id": path.stem,',
            '        "session_id": path.stem,\n        "tool_batches": dict(rounds=len(batches), '
            'solo=batches.count(1), max_width=max(batches, default=0)),', 1)


if __name__ == "__main__":
    unittest.main()
