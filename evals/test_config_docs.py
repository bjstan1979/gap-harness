"""Guard project-owned environment names, including Windows-only code on Linux."""
from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[1]
NAME = r"(?:GAP|PI_GAP|CODEBUDDY|CODEX)_[A-Z0-9_]+"
# Explicit exceptions keep new hooks visible during review.
EXCLUDED = {
    "GAP_APPROVE",  # model protocol token
    "GAP_NONEXISTENT_TEST_VAR_XYZ",
    "GAP_TEST_CRASH_LOCK_ROLE",
    "GAP_TEST_EDIT_PROCESS_INDEX",
    "GAP_TEST_FRESH_HOME_CHILD",
    "GAP_TEST_SURELY_UNSET",
}


class ConfigDocsTests(unittest.TestCase):
    def test_environment_inventory(self):
        names = set()
        for source in (ROOT / "src").rglob("*.rs"):
            names.update(re.findall(rf"\b{NAME}\b", source.read_text(encoding="utf-8")))
        self.assertFalse(EXCLUDED - names, EXCLUDED - names)
        expected = (names - EXCLUDED) | {"GAP_ADAPTIVE_EFFORT"}
        for filename in ("configuration.md", "configuration.en.md"):
            with self.subTest(filename=filename):
                reference = (ROOT / "docs" / filename).read_text(encoding="utf-8")
                documented = set(re.findall(rf"`({NAME})`", reference))
                self.assertEqual(expected, documented)
