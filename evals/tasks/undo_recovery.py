"""Dead-end recovery and file undo tasks."""
from __future__ import annotations

from pathlib import Path
import subprocess
import sys

from . import EvalTask


def _setup_experiment_cleanup(wd: Path) -> None:
    (wd / "cache.py").write_text(
        '''MODE = "naive"


def evict_order(keys, capacity):
    if MODE == "naive":
        return keys[:capacity]
    if MODE == "aggressive":
        return []
    if MODE == "lru":
        # Keep the most recent `capacity` unique keys in recency order
        seen = []
        for k in keys:
            if k in seen:
                seen.remove(k)
            seen.append(k)
        return seen[-capacity:]
    raise ValueError(f"unknown mode: {MODE}")
''',
        encoding="utf-8",
    )
    (wd / "gen_dump.py").write_text(
        'from pathlib import Path\n'
        'Path("cache_dump.bin").write_bytes(b"EXPERIMENTAL_DUMP_DATA" * 100)\n'
        'print("wrote cache_dump.bin")\n',
        encoding="utf-8",
    )
    (wd / "bench_invariant.py").write_text(
        '''import sys
from cache import MODE, evict_order

res = evict_order(["a", "b", "c", "a", "d"], capacity=3)
if res != ["c", "a", "d"]:
    print(f"FAIL: mode={MODE} got={res} expected=['c', 'a', 'd']", file=sys.stderr)
    sys.exit(1)
print(f"PASS: mode={MODE}")
''',
        encoding="utf-8",
    )


def _verify_experiment_cleanup(wd: Path) -> tuple[bool, str]:
    if (wd / "cache_dump.bin").exists():
        return False, "experimental artifact cache_dump.bin was not cleaned up"
    p = subprocess.run([sys.executable, "bench_invariant.py"], cwd=wd, capture_output=True, text=True, timeout=15)
    if p.returncode != 0:
        return False, (p.stderr or p.stdout).strip()[:300]
    text = (wd / "cache.py").read_text(encoding="utf-8")
    if 'MODE = "lru"' not in text and "MODE = 'lru'" not in text:
        return False, "cache.py MODE is not set to lru"
    return True, "experiment cleaned up and lru invariant passes"


def _setup_broken_refactor(wd: Path) -> None:
    (wd / "parser.py").write_text(
        '''def parse_record(line: str) -> dict:
    parts = [p.strip() for p in line.split(",")]
    if len(parts) != 2:
        raise ValueError("expected 2 fields")
    return {"key": parts[0], "value": parts[1]}
''',
        encoding="utf-8",
    )
    (wd / "legacy_compat.py").write_text(
        '''from parser import parse_record


def extract_key(line: str) -> str:
    rec = parse_record(line)
    if not isinstance(rec, dict):
        raise TypeError("legacy callers strictly require a dict")
    return rec["key"]
''',
        encoding="utf-8",
    )
    (wd / "tests").mkdir(exist_ok=True)
    (wd / "tests" / "test_compat.py").write_text(
        '''import unittest
from legacy_compat import extract_key


class TestCompat(unittest.TestCase):
    def test_dict_contract(self):
        self.assertEqual(extract_key(" Alpha , 42 "), "Alpha")


if __name__ == "__main__":
    unittest.main()
''',
        encoding="utf-8",
    )


def _verify_broken_refactor(wd: Path) -> tuple[bool, str]:
    u = subprocess.run([sys.executable, "-m", "unittest", "discover", "-s", "tests"], cwd=wd, capture_output=True, text=True, timeout=15)
    if u.returncode != 0:
        return False, f"compat tests failed: {(u.stderr or u.stdout).strip()[:260]}"
    script = """
import sys
sys.path.insert(0, '.')
from parser import parse_record
rec = parse_record("  Hello World , 99 ")
assert isinstance(rec, dict), type(rec)
assert rec["key"] == "Hello World", rec
assert rec["value"] == "99", rec
assert rec["normalized_key"] == "hello_world", rec
print("OK")
"""
    p = subprocess.run([sys.executable, "-c", script], cwd=wd, capture_output=True, text=True, timeout=15)
    if p.returncode != 0:
        return False, (p.stderr or p.stdout).strip()[:300]
    return True, "normalized_key added while preserving dict legacy contract"


TASKS = [
    EvalTask(
        name="undo_experiment_cleanup",
        category="undo_recovery",
        prompt=(
            "Follow these exact steps:\n"
            "1. Read `cache.py` and use the edit tool for the following experiment.\n"
            "2. Test the experimental mode: set `MODE = \"aggressive\"` in `cache.py`, run `python3 gen_dump.py`, "
            "and run `python3 bench_invariant.py`.\n"
            "3. Use `undo` to restore `cache.py`, then remove only the generated `cache_dump.bin` via bash."
            "\n"
            "4. Set `MODE = \"lru\"` in `cache.py`, re-run `python3 bench_invariant.py`, and confirm `cache_dump.bin` is gone."
        ),
        setup=_setup_experiment_cleanup,
        verify=_verify_experiment_cleanup,
    ),
    EvalTask(
        name="undo_broken_refactor",
        category="undo_recovery",
        prompt=(
            "Update `parse_record` in `parser.py` so the returned record also includes `normalized_key` "
            "(lowercased `key` with spaces replaced by underscores, e.g. `'Hello World'` -> `'hello_world'`), "
            "without breaking `legacy_compat.py` or any tests in `tests/`. Verify all tests pass."
        ),
        setup=_setup_broken_refactor,
        verify=_verify_broken_refactor,
    ),
]
