"""Process observation shared by the local soak suites."""

from __future__ import annotations

import subprocess
import threading
from pathlib import Path


def find_session_jsonl(tmp_home: Path, session_id: str) -> Path | None:
    """Only inspect the live journal directly under a workspace directory."""
    root = tmp_home / ".gap-harness" / "sessions"
    for journal in root.glob("*/*.jsonl"):
        if journal.name == f"{session_id}.jsonl" and journal.is_file():
            return journal
    return None


def _matches_session(cmdline: bytes, session_id: str) -> bool:
    args = cmdline.split(b"\0")
    sid = session_id.encode()
    # Linux supervisors launch the running binary via /proc/self/exe.
    if args[0] != b"/proc/self/exe" and b"gap-harness" not in cmdline:
        return False
    return any(
        arg == b"--session=" + sid or (arg == b"--session" and value == sid)
        for arg, value in zip(args, args[1:])
    )


def find_child_worker_pids(supervisor_pid: int, session_id: str) -> list[int]:
    """Find direct child worker PIDs of supervisor_pid matching session_id via /proc."""
    pids: list[int] = []
    proc = Path("/proc")
    if not proc.exists():
        return pids
    for entry in proc.iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if pid == supervisor_pid:
            continue
        try:
            stat = (entry / "stat").read_text(encoding="utf-8", errors="ignore")
            # Format: pid (comm) state ppid ...
            rparen = stat.rfind(")")
            if rparen == -1:
                continue
            fields = stat[rparen + 2 :].split()
            if len(fields) < 2:
                continue
            state = fields[0]
            ppid = int(fields[1])
            if state == "Z" or ppid != supervisor_pid:
                continue
            cmdline = (entry / "cmdline").read_bytes()
            if _matches_session(cmdline, session_id):
                pids.append(pid)
        except OSError:
            continue
    return pids


def count_orphan_workers(session_id: str) -> int:
    count = 0
    proc = Path("/proc")
    if not proc.exists():
        return 0
    for entry in proc.iterdir():
        if not entry.name.isdigit():
            continue
        try:
            cmdline = (entry / "cmdline").read_bytes()
            if _matches_session(cmdline, session_id):
                count += 1
        except OSError:
            continue
    return count


def start_capture(
    cmd: list[str],
    workdir: Path,
    env: dict[str, str],
    lock: threading.Lock,
    stderr_lines: list[str],
    stdout_lines: list[str] | None = None,
):
    """Capture stderr during the run, keeping stdout only for scenarios that inspect it."""
    proc = subprocess.Popen(
        cmd,
        cwd=workdir,
        env=env,
        text=True,
        bufsize=1,
        stdout=subprocess.PIPE if stdout_lines is not None else subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )

    def read(stream, sink: list[str]):
        with stream:
            for line in stream:
                with lock:
                    sink.append(line.rstrip("\n"))

    readers = []
    for stream, sink in [(proc.stdout, stdout_lines), (proc.stderr, stderr_lines)]:
        if stream is not None and sink is not None:
            thread = threading.Thread(target=read, args=(stream, sink), daemon=True)
            thread.start()
            readers.append(thread)
    return proc, readers
