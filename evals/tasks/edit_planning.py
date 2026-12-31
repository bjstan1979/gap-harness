"""High-friction edit precision (CRLF/Tab/BOM/duplicates) and multi-file planning tasks."""
from __future__ import annotations

from pathlib import Path
import subprocess
import sys

from . import EvalTask


def _setup_crlf_tabs_duplicates(wd: Path) -> None:
    content = (
        "def handle_alpha():\r\n"
        "\ttimeout = 30\r\n"
        "\treturn {\"name\": \"alpha\", \"timeout\": timeout}\r\n"
        "\r\n"
        "def handle_beta():\r\n"
        "\ttimeout = 30\r\n"
        "\treturn {\"name\": \"beta\", \"timeout\": timeout}\r\n"
        "\r\n"
        "def handle_gamma():\r\n"
        "\ttimeout = 30\r\n"
        "\treturn {\"name\": \"gamma\", \"timeout\": timeout}\r\n"
    )
    (wd / "service.py").write_bytes(content.encode("utf-8"))


def _verify_crlf_tabs_duplicates(wd: Path) -> tuple[bool, str]:
    raw = (wd / "service.py").read_bytes()
    # Check CRLF preserved: every \n must be preceded by \r
    if b"\n" not in raw:
        return False, "service.py has no newlines"
    stripped = raw.replace(b"\r\n", b"")
    if b"\n" in stripped:
        return False, "CRLF line endings were corrupted into LF"
    text = raw.decode("utf-8")
    if "\tretries = 3" not in text:
        return False, "Tab indentation was not preserved for retries = 3"
    script = """
import sys
sys.path.insert(0, '.')
import service
assert service.handle_alpha() == {"name": "alpha", "timeout": 30}, service.handle_alpha()
assert service.handle_beta() == {"name": "beta", "timeout": 45, "retries": 3}, service.handle_beta()
assert service.handle_gamma() == {"name": "gamma", "timeout": 30}, service.handle_gamma()
print("OK")
"""
    p = subprocess.run([sys.executable, "-c", script], cwd=wd, capture_output=True, text=True, timeout=15)
    if p.returncode != 0:
        return False, (p.stderr or p.stdout).strip()[:300]
    return True, "CRLF, Tabs, and selective duplicate-block edit preserved"


def _setup_bom_multifile_migration(wd: Path) -> None:
    # UTF-8 BOM + Chinese comments + NO trailing newline
    core_text = (
        "# 核心评分模块（请保留此中文注释与 UTF-8 BOM）\n"
        "def compute_score(val: float) -> float:\n"
        "    return round(val * 10.0, 2)"
    )
    (wd / "core.py").write_bytes(b"\xef\xbb\xbf" + core_text.encode("utf-8"))
    (wd / "api_a.py").write_text("from core import compute_score\n\ndef run():\n    return compute_score(2.0)\n", encoding="utf-8")
    (wd / "api_b.py").write_text("from core import compute_score\n\ndef run():\n    return compute_score(4.0)\n", encoding="utf-8")
    (wd / "api_c.py").write_text("from core import compute_score\n\ndef run():\n    return compute_score(6.0)\n", encoding="utf-8")


def _verify_bom_multifile_migration(wd: Path) -> tuple[bool, str]:
    raw = (wd / "core.py").read_bytes()
    if not raw.startswith(b"\xef\xbb\xbf"):
        return False, "core.py lost its UTF-8 BOM"
    text = raw.decode("utf-8-sig")
    if "核心评分模块" not in text:
        return False, "Chinese comment in core.py was removed or corrupted"
    script = """
import sys
sys.path.insert(0, '.')
import core, api_a, api_b, api_c
assert core.compute_score(2.0) == 20.0, core.compute_score(2.0)
assert api_a.run() == 30.0, api_a.run()
assert api_b.run() == 80.0, api_b.run()
assert api_c.run() == 30.0, api_c.run()
print("OK")
"""
    p = subprocess.run([sys.executable, "-c", script], cwd=wd, capture_output=True, text=True, timeout=15)
    if p.returncode != 0:
        return False, (p.stderr or p.stdout).strip()[:300]
    return True, "BOM + Chinese comments + 4-file signature migration verified"


TASKS = [
    EvalTask(
        name="edit_crlf_tabs_duplicates",
        category="edit_planning",
        prompt=(
            "Edit `service.py` so that ONLY `handle_beta` has `timeout = 45` and `retries = 3` "
            "(and returns `{\"name\": \"beta\", \"timeout\": timeout, \"retries\": retries}`). "
            "Leave `handle_alpha` and `handle_gamma` unchanged (`timeout = 30`). "
            "You MUST preserve CRLF line endings and Tab indentation."
        ),
        setup=_setup_crlf_tabs_duplicates,
        verify=_verify_crlf_tabs_duplicates,
    ),
    EvalTask(
        name="edit_bom_multifile_migration",
        category="edit_planning",
        prompt=(
            "Migrate `compute_score(val: float)` in `core.py` to `compute_score(val: float, weight: float = 1.0) -> float` "
            "returning `round(val * 10.0 * weight, 2)`. Preserve `core.py`'s UTF-8 BOM and Chinese comment. "
            "Update `api_a.py` to pass `weight=1.5`, `api_b.py` to pass `weight=2.0`, and `api_c.py` to pass `weight=0.5`. "
            "Verify all modules work."
        ),
        setup=_setup_bom_multifile_migration,
        verify=_verify_bom_multifile_migration,
    ),
]
