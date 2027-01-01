"""Smoke test for the built exe: headless turns whose provider calls the `bash`
tool (through the native shell launcher) and `bg_task`, which is started and
polled to completion.

Run after `cargo build --release`, or set GAP_TEST_EXE. Needs no tmux; HOME is
temporary. Works on Windows (any shell mode) and on Linux. On Windows under
Wine set GAP_SMOKE_ROOT to a directory on the Windows drive; the shell choices
in GAP_WINDOWS_SHELL / GAP_GIT_BASH / GAP_POWERSHELL are kept and passed on.
"""
import json
import os
import re
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

from custom_provider import Endpoint, delta, tool

# GAP_TEST_EXE may be a Windows path (C:\... or Z:\...) when the exe runs under
# Wine; an absolute Windows path is then not passed to pathlib, which would
# resolve it against the current directory.
_DEFAULT_BIN = "target/release/gap-harness.exe" if os.name == "nt" else "target/release/gap-harness"
_BINARY = os.getenv("GAP_TEST_EXE") or str(Path(__file__).resolve().parents[1] / _DEFAULT_BIN)
# Under Wine the exe is a Windows path; elsewhere make it absolute.
# (A single-letter prefix like C: is a Windows drive, not a relative path.)
WINDOWS_EXE = os.name == "nt" or (len(_BINARY) > 2 and _BINARY[1] == ":")
BINARY = _BINARY if WINDOWS_EXE else str(Path(_BINARY).resolve())
if not WINDOWS_EXE and os.name != "nt":
    # No Windows path: the exe still runs under Wine when it is a Windows binary.
    with open(BINARY, "rb") as exe_file:
        WINDOWS_EXE = exe_file.read(2) == b"MZ"


# On Linux the exe is a Windows binary when GAP_TEST_EXE names one; it can be
# started directly (binfmt_misc) or through the wine loader. The loader is used
# when available, since it carries the whole environment through.
WINE_LOADER = None if os.name == "nt" else next(
    (shutil.which(name) for name in ("wine", "wine64") if shutil.which(name)), None)


def prefix_env():
    if WINE_LOADER and WINDOWS_EXE and "WINEPREFIX" not in os.environ:
        os.environ["WINEPREFIX"] = str(Path.home() / ".wine")


def win_path(path):
    """A Windows path for a directory on the Wine Z: drive (or a Windows host)."""
    return "Z:" + str(path).replace("/", "\\")


def main():
    prefix_env()
    with tempfile.TemporaryDirectory(dir=os.getenv("GAP_SMOKE_ROOT") or None) as root:
        home = Path(root)
        wd = home / "project"
        wd.mkdir()
        (wd / "AGENTS.md").write_text("Project guidance smoke marker.", encoding="utf-8")
        server = Endpoint()
        config = home / ".gap-harness/providers.json"
        config.parent.mkdir()
        config.write_text(json.dumps({"providers": {
            "local": {"base_url": server.url, "api_key_env": "LOCAL_KEY", "models": [{"id": "m"}]},
        }}))
        # Part of the test contract, not inherited state: the shell selection
        # (set by the runner) must survive the per-test env cleanup.
        kept = ("GAP_WINDOWS_SHELL", "GAP_GIT_BASH", "GAP_POWERSHELL")
        inherited = {k: os.environ[k] for k in kept if os.environ.get(k)}
        env = {k: v for k, v in os.environ.items()
               if k not in kept
               and not k.startswith(("GAP_", "CODEBUDDY_", "CODEX_"))
               and k not in ("TMPDIR", "TMP", "TEMP", "HOME", "USERPROFILE")}
        env.update(inherited)
        env.update(HOME=str(home), USERPROFILE=str(home), LOCAL_KEY="sk-local",
                   NO_PROXY="127.0.0.1", GAP_NETWORK_RETRIES="0")
        # Windows: HOME is not a variable a Windows process reads; GAP_HOME is
        # the portable override for the data directory.
        if os.name == "nt":
            env["GAP_HOME"] = str(home)
        elif WINDOWS_EXE:
            env["GAP_HOME"] = win_path(home)
            if WINE_LOADER:
                env["WINEPREFIX"] = os.environ["WINEPREFIX"]

        def ask(sid):
            exe = [BINARY] if not WINE_LOADER or not WINDOWS_EXE or os.name == "nt" else [WINE_LOADER, BINARY]
            out = subprocess.run(
                [*exe, "-P", "custom", "-m", "local/m", "--session", sid, "--json", "-p", "go"],
                cwd=wd, env=env, capture_output=True, encoding="utf-8", timeout=60)
            assert out.returncode == 0, (out.returncode, out.stderr[-900:], out.stdout[-900:])
            return [json.loads(line) for line in out.stdout.splitlines() if line.startswith("{")]

        def tool_result(sid, *steps):
            """Run one turn whose provider calls the given tools; return the tool output."""
            server.steps = [[*steps, delta("tool_calls")]]
            events = ask(sid)
            assert events[-1]["type"] == "done" and events[-1]["text"] == "COMPLETE", events
            ended = [e for e in events if e.get("type") == "tool_end"]
            assert ended and not ended[-1]["isError"], ended
            return ended[-1]["output"]

        def model_tool_output():
            """The tool output as the model receives it; the event stream shortens long output."""
            messages = [b for m, _, _, b in server.seen if m == "POST"][-1]["messages"]
            content = next(m["content"] for m in reversed(messages) if m["role"] == "tool")
            return content[-1]["text"] if isinstance(content, list) else content

        if "--measure-edits" in sys.argv:
            payload = b"original\n" * 200 + b"a" * 1048576 + b"\n"
            for n in (1, 100):
                times = []
                for i in range(8):
                    (wd / "probe").write_bytes(payload)
                    edits = [dict(startLine=k, endLine=k, newText="changed") for k in range(1, n+1)]
                    server.steps = [
                        [tool("read", path="probe", limit=150), delta("tool_calls")],
                        [tool("edit", call_id="c2", path="probe", edits=edits), delta("tool_calls")],
                    ]
                    start = time.perf_counter()
                    events = ask(f"probe{n}x{i}")
                    times.append(round((time.perf_counter() - start) * 1000, 1))
                    assert events[-1]["type"] == "done" and events[-1]["text"] == "COMPLETE"
                    assert (wd / "probe").read_bytes() == payload.replace(b"original", b"changed", n)
                print(f"{n} edits, median {statistics.median(times[1:])} ms, warm-up {times[0]}, samples {times[1:]}")
            return

        # A tool call whose result goes back to the model.
        output = tool_result("s", tool("bash", command="echo from-tool"))
        assert "from-tool" in output, output
        assert "remaining child processes" not in model_tool_output(), model_tool_output()
        shell = inherited.get("GAP_WINDOWS_SHELL", "").lower()
        if WINDOWS_EXE and shell == "cmd":
            (wd / "space dir").mkdir()
            (wd / "space dir/file.txt").write_text("CHECK_OK")
            tool_result("s", tool("bash", command=r'type "space dir\file.txt"'))
            assert model_tool_output().strip() == "CHECK_OK", model_tool_output()
        readme = (Path(__file__).resolve().parents[1] / "README.md").read_text(encoding="utf-8")
        section = readme.split("<!-- root-tools -->")[1].split("<!-- /root-tools -->")[0]
        documented = sorted(re.findall(r"`([a-z_]+)`", section))
        actual = sorted(t["function"]["name"] for t in server.bodies()[0]["tools"])
        assert actual == documented, (actual, documented)
        print("PASS headless turn and bash tool")

        # The shell still exposes the executable without a CLI tutorial in every prompt.
        system = next(m["content"] for m in server.bodies()[0]["messages"] if m["role"] == "system")
        assert system.count("Project guidance smoke marker.") == 1
        assert "Subagent CLI:" not in system
        bash = next(t["function"] for t in server.bodies()[0]["tools"] if t["function"]["name"] == "bash")
        exe = '"$GAP_HARNESS_EXE"'
        if "Run cmd.exe " in bash["description"]:
            exe = '"%GAP_HARNESS_EXE%"'
        elif "Run PowerShell " in bash["description"]:
            exe = "& $env:GAP_HARNESS_EXE"
        # The nested CLI needs the scripted endpoint credential in its shell.
        env["GAP_TOOL_ENV_ALLOW"] = "LOCAL_KEY"
        command = f'{exe} -P custom -m local/m -C . --session smoke-child --json --result-only -p finish'
        tool_result("parent", tool("bash", command=command))
        child = json.loads(model_tool_output())
        assert child["type"] == "done" and child["sessionId"] == "smoke-child", child
        assert child["status"] == "completed" and child["text"] == "COMPLETE", child
        print("PASS subagent CLI via GAP_HARNESS_EXE")

        # Timing out a foreground subagent must reach its detached worker
        # through the opt-in cancellation scope, including on Windows.
        slow = {"cmd": "ping -n 15 127.0.0.1 >nul", "powershell": "Start-Sleep 15",
                "git-bash": "sleep 15"}.get(shell, "ping -n 15 127.0.0.1" if WINDOWS_EXE else "sleep 15")
        server.steps = [[tool("bash", command=command.replace("smoke-child", "linked-kid"), timeout=4),
                         delta("tool_calls")],
                        [tool("bg_task", action="start", command=slow, lifecycle="linked"), delta("tool_calls")],
                        [tool("bash", command=slow), delta("tool_calls")]]
        ask("parent")
        status = next(home.rglob("linked-kid.jobs/*/status.json"))
        deadline = time.monotonic() + 5
        while json.loads(status.read_bytes())["status"] != "cancelled":
            assert time.monotonic() < deadline, status.read_text()
            time.sleep(.1)
        print("PASS foreground timeout cancels linked worker")

        # Native paths, BOM, CRLF and file-level undo survive edits cleanly.
        item = wd / "中文 test.txt"
        original = "原文\r\nsecond\r\n".encode("utf-8-sig")
        item.write_bytes(original)
        server.steps = [
            [tool("read", path=item.name), delta("tool_calls")],
            [tool("edit", path=item.name, edits=[{"oldText": "原文", "newText": "已改"}]), delta("tool_calls")],
            [tool("undo", action="undo", path=item.name), delta("tool_calls")],
        ]
        events = ask("edit")
        assert events[-1]["status"] == "completed", events[-1]
        assert item.read_bytes() == original
        print("PASS Unicode paths, BOM, CRLF and file-level undo")

        # bg_task: start a job, then poll its status until it is done.
        command = "echo BG_OK"
        expected = ["BG_OK"]
        if not WINDOWS_EXE or shell in ("git-bash", "cmd"):
            command = "echo FIRST && echo SECOND >&2 && echo BG_OK"
            expected = ["FIRST", "SECOND", "BG_OK"]
        tool_result("bg", tool("bg_task", action="start", command=command, timeout=30))
        started = json.loads(model_tool_output())
        job = started["id"]
        status = None
        for _ in range(150):
            tool_result("bg", tool("bg_task", action="status", id=job))
            payload = json.loads(model_tool_output())
            status = payload.get("status")
            assert status in ("starting", "running", "draining", "completed"), payload
            if status == "completed":
                assert payload.get("exit_code") == 0, payload
                break
            time.sleep(.1)
        assert status == "completed", status
        assert payload["tail"].split() == expected, payload
        print("PASS bg_task start, ordered output and status")

        if WINDOWS_EXE and shell in ("cmd", "powershell", "git-bash"):
            slow = {"cmd": "ping -n 12 127.0.0.1 >nul", "powershell": "Start-Sleep 12",
                    "git-bash": "sleep 12"}[shell]
            for action, expected_state in [("cancel", "cancelled"), ("wait", "timed_out")]:
                timeout = 30 if action == "cancel" else 1
                tool_result("bg", tool("bg_task", action="start", command=slow, timeout=timeout))
                job = json.loads(model_tool_output())["id"]
                if action == "cancel":
                    tool_result("bg", tool("bg_task", action="extend", id=job, timeout=45))
                    assert json.loads(model_tool_output())["timeout"] == 45
                    tool_result("bg", tool("bg_task", action="status", id=job))
                    activity = json.loads(model_tool_output())["activity"]
                    assert activity["io_source"] == "windows_job_io" and activity["processes"] > 0, activity
                    assert "cpu_percent" in activity and "write_bytes_delta" in activity, activity
                tool_result("bg", tool("bg_task", action=action, id=job))
                payload = json.loads(model_tool_output())
                assert payload["status"] == expected_state, payload
            if os.name == "nt":
                # An escaped Git Bash sleep keeps its working directory open
                # for 12s even when the worker reports a terminal state.
                deadline = time.monotonic() + 2
                while True:
                    try:
                        wd.rename(home / "released")
                        break
                    except PermissionError:
                        if time.monotonic() >= deadline:
                            raise
                        time.sleep(.05)
            print("PASS cancellation and timeout with idle pipes")


if __name__ == "__main__":
    main()
    print("ALL PASS")
