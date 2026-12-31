"""Pinned, offline project tasks backed by evals/fixtures/7bc5631.tar.gz (or git commit BASELINE).

Only task inputs go into the model workspace, not this module or its tests.
"""
from __future__ import annotations

from functools import lru_cache, partial
import io
import json
from pathlib import Path
import stat
import subprocess
import sys
import tarfile

from . import EvalTask

BASELINE = "7bc5631ae78eadb5f2ad8c039793e38af41bc376"
REPO = Path(__file__).resolve().parents[2]
FIXTURE_ARCHIVE = REPO / "evals/fixtures/7bc5631.tar.gz"
RUST = ("Cargo.toml", "src")
PROCESS = ("evals/soak_process.py", "evals/soak_endurance.py", "evals/test_soak_process.py")
TELEMETRY = ("evals/telemetry.py", "evals/test_telemetry.py")


def baseline_available() -> bool:
    if FIXTURE_ARCHIVE.is_file():
        return True
    return subprocess.run(
        ["git", "cat-file", "-e", BASELINE + "^{commit}"], cwd=REPO,
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    ).returncode == 0


@lru_cache(maxsize=None)
def _archive(paths: tuple[str, ...]) -> dict[str, tuple[bytes, int]]:
    if FIXTURE_ARCHIVE.is_file():
        with tarfile.open(FIXTURE_ARCHIVE, "r:gz") as archive:
            return {
                m.name: (archive.extractfile(m).read(), m.mode)
                for m in archive
                if m.isfile() and any(m.name == p or m.name.startswith(p + "/") for p in paths)
            }
    if not baseline_available():
        raise RuntimeError(f"Project tasks require {FIXTURE_ARCHIVE} or commit {BASELINE}.")
    raw = subprocess.check_output(["git", "archive", BASELINE, "--", *paths], cwd=REPO)
    with tarfile.open(fileobj=io.BytesIO(raw)) as archive:
        return {m.name: (archive.extractfile(m).read(), m.mode) for m in archive if m.isfile()}


def _setup(paths: tuple[str, ...], wd: Path) -> None:
    for name, (data, mode) in _archive(paths).items():
        path = wd / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        path.chmod(mode)


def _scope(wd: Path, paths: tuple[str, ...], output: str) -> bool:
    # Compare the final filesystem with the pinned snapshot, not HEAD or the
    # index. This also sees committed, untracked and ignored changes.
    original = _archive(paths)
    seen = set()

    def walk(directory: Path) -> bool:
        for path in directory.iterdir():
            name = path.relative_to(wd).as_posix()
            if name == ".git":
                continue
            mode = path.lstat().st_mode
            if stat.S_ISDIR(mode):
                if not any(p.startswith(name + "/") for p in original) or not walk(path):
                    return False
                continue
            if not stat.S_ISREG(mode) or name not in original and name != output:
                return False
            seen.add(name)
            if name != output:
                data, original_mode = original[name]
                if stat.S_IMODE(mode) != original_mode or path.read_bytes() != data:
                    return False
        return True

    try:
        return walk(wd) and seen == set(original) | {output}
    except OSError:
        return False


_TIMEOUTS = {"bash": [120, 600], "bg_start": [86400, 604800],
             "bg_wait": [30, 600], "worker_wait": [300, 600]}
_TIMEOUT_SOURCES = {"bash": {"shell.rs"}, "bg_start": {"jobs.rs"},
                    "bg_wait": {"jobs.rs"}, "worker_wait": {"subagent.rs", "channels.rs"}}
_CONTEXT = {"threshold": [1, 16000, 35000, 40000, 240000], "disabled": 90000,
            "override": 90000, "calibration": [0, 350],
            "functions": ["compute_auto_compact_threshold", "effective_context_limit_with",
                          "calibrate_context_tokens"]}


def _unique_object(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("Duplicate JSON key")
    return result


def _verify_audit(output: str, wd: Path) -> tuple[bool, str]:
    if not _scope(wd, RUST, output):
        return False, "missing artifact or out-of-scope change"
    try:
        with (wd / output).open("rb") as artifact:
            raw = artifact.read(8193)
        if len(raw) > 8192:
            return False, "JSON artifact exceeds 8 KiB"
        answer = json.loads(raw, object_pairs_hook=_unique_object)
        if not isinstance(answer, dict):
            return False, "expected a JSON object"
        if output == "timeouts.json":
            sources = answer.pop("sources", None)
            if not isinstance(sources, dict) or sources.keys() != _TIMEOUT_SOURCES.keys():
                return False, "invalid source map"
            for key, required in _TIMEOUT_SOURCES.items():
                names = sources[key]
                if not isinstance(names, list) or not all(isinstance(n, str) for n in names):
                    return False, "invalid source list"
                allowed = required | {"tool_specs.rs"} | ({"tools.rs"} if key == "bash" else set())
                if len(names) != len(set(names)) or not required <= set(names) <= allowed:
                    return False, "incorrect source attribution"
            expected = _TIMEOUTS
        else:
            expected = _CONTEXT
        # JSON encoding distinguishes integers from bools and floats.
        ok = json.dumps(answer, sort_keys=True) == json.dumps(expected, sort_keys=True)
        return ok, "audit verified" if ok else "incorrect audit values or fields"
    except (OSError, ValueError, RecursionError):
        return False, "invalid JSON artifact"


# These behavioral probes are supplied to a fresh interpreter via stdin, not
# copied to the model workspace. The regular repository unit tests run too.
_SESSION_CHECK = r"""
from evals.soak_process import _matches_session as matches
for cmd, sid, expected in [
    (b'gap-harness\0--session=trial', 'trial', True),
    (b'/proc/self/exe\0--session=trial\0', 'trial', True),
    (b'gap-harness\0--session\0trial', 'trial', True),
    (b'/proc/self/exe\0--session=trial\0--stay', 'trial', True),
    (b'gap-harness\0--session=trial2', 'trial', False),
    (b'gap-harness\0--session\0trial2', 'trial', False),
    (b'gap-harness\0--session=', '', False),
    (b'gap-harness\0--session\0', '', False),
    (b'gap-harness\0--session', 'trial', False),
    (b'other\0--session=trial', 'trial', False),
]:
    assert matches(cmd, sid) is expected, (cmd, sid)
"""
_BATCH_CHECK = """
from evals.telemetry import analyze_session_file
import json
from pathlib import Path
from tempfile import TemporaryDirectory
with TemporaryDirectory() as directory:
    journal = Path(directory) / 'session.jsonl'
    for widths, expected in [([], (0, 0, 0)), ([0, 0], (0, 0, 0)),
                             ([2, 2], (2, 0, 2)), ([1], (1, 1, 1)),
                             ([1, 0, 2, 5, 1], (4, 2, 5))]:
        rows = [{'role': 'assistant', 'tool_calls': [{'name': 'grep'}] * width}
                for width in widths]
        if rows:
            rows.extend([{'role': 'assistant', 'content': 'no calls'},
                         {'role': 'tool', 'tool_name': 'grep', 'tool_calls': [{'name': 'ignored'}]}])
        journal.write_text(''.join(json.dumps({'type': 'message', 'message': row}) + chr(10)
                                   for row in rows))
        result = analyze_session_file(journal)
        assert result['tool_batches'] == dict(zip(('rounds', 'solo', 'max_width'), expected))
        assert all(type(value) is int for value in result['tool_batches'].values())
        assert result['tool_calls'] == ({'grep': sum(widths)} if sum(widths) else {})
"""


def _run_check(wd: Path, script: str) -> subprocess.CompletedProcess:
    return subprocess.run([sys.executable, "-I", "-B", "-"], cwd=wd, text=True,
                          input="import sys; sys.path.insert(0, '.')\n" + script,
                          capture_output=True, timeout=25)


def _verify_code(paths: tuple[str, ...], check: str, wd: Path) -> tuple[bool, str]:
    target = paths[0]
    if not _scope(wd, paths, target):
        return False, "out-of-scope change"
    if (wd / target).read_bytes() == _archive(paths)[target][0]:
        return False, "target source is unchanged"
    module = "evals." + Path(paths[-1]).stem
    try:
        if _run_check(wd, check).returncode:
            return False, "hidden behavioral check failed"
        if _run_check(wd, f"import unittest\nunittest.main(module={module!r})\n").returncode:
            return False, "repository unit tests failed"
    except (OSError, subprocess.TimeoutExpired):
        return False, "could not complete code checks"
    ok = _scope(wd, paths, target)
    return ok, "code checks passed" if ok else "out-of-scope change during checks"


_LOCAL = " 只在当前工作区内工作，不联网，不调用子代理，不提交。"
TASKS: list[EvalTask] = [
    EvalTask("project-timeouts", "audit",
             "只读审计项目 Rust 实现中各类超时（秒）。仅创建 timeouts.json：键 bash、bg_start、"
             "bg_wait、worker_wait 分别指前台 bash、后台任务启动、后台任务等待、异步 subagent 等待。"
             "每个值是 [默认秒数,最大秒数]。另给 sources 键，其值是对象，用同样四个键分别映射到"
             "对应 Rust 源文件名的列表（仅文件名，去重）。" + _LOCAL,
             partial(_setup, RUST), partial(_verify_audit, "timeouts.json"), tier="project"),
    EvalTask("project-session-match", "code",
             "修复 evals/soak_process.py 里 _matches_session 对末尾 --session=ID 漏判的问题。"
             "保留原有进程筛选条件，支持两种 session 写法，不能误匹配前缀或空 ID。只改这个文件，"
             "运行 python3 -B -m unittest evals.test_soak_process 并简述验证。" + _LOCAL,
             partial(_setup, PROCESS), partial(_verify_code, PROCESS, _SESSION_CHECK), tier="project"),
    EvalTask("project-context-budget", "audit",
             "只读分析项目中上下文压缩阈值和校准的实际 Rust 实现，不要按注释猜。仅创建 context.json："
             "threshold 为启用自动压缩且无覆盖时窗口 [0,20001,50000,60000,400000] 的有效预算数组，"
             "disabled 为关闭且窗口 90000、覆盖 5000 时的有效预算，override 为启用且窗口 90000、"
             "覆盖 120000 时的有效预算；calibration 为上报输入 250、本地当时估计 600、当前估计"
             "分别为 [100,700] 时的校准数组。functions 为计算阈值、有效预算（显式参数版）、"
             "校准三个 Rust 函数名按此顺序组成的数组。" + _LOCAL,
             partial(_setup, RUST), partial(_verify_audit, "context.json"), tier="project"),
    EvalTask("project-tool-batches", "code",
             '给 evals/telemetry.py 的 analyze_session_file 增加 tool_batches 字段，值为 '
             '{"rounds":有工具调用的助手消息数,"solo":只有一个工具调用的助手消息数,'
             '"max_width":单条助手消息的最大调用数}。空会话三项均为0。不改其他接口或文件，'
             '运行 python3 -B -m unittest evals.test_telemetry 并简述验证。' + _LOCAL,
             partial(_setup, TELEMETRY), partial(_verify_code, TELEMETRY, _BATCH_CHECK), tier="project"),
]
