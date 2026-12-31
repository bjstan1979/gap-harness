"""Windows Python windows_console.py PATH_TO_EXE [--wsl]. Uses a private real console."""

import ctypes as c
import json
import os
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

kernel = c.WinDLL("kernel32", use_last_error=True)


def check(ok):
    if not ok:
        raise c.WinError(c.get_last_error())


def eventually(predicate):
    deadline = time.monotonic() + 5
    while not predicate():
        if time.monotonic() > deadline:
            raise AssertionError("Console did not reach expected state")
        time.sleep(0.05)


def exercise(process, server):
    kernel.FreeConsole()
    eventually(lambda: kernel.AttachConsole(process.pid))
    stdin, stdout = [
        kernel.CreateFileW(name, 0xC0000000, 3, None, 3, 0, None)
        for name in ("CONIN$", "CONOUT$")
    ]

    def native():
        mode = c.c_uint()
        check(kernel.GetConsoleMode(stdin, c.byref(mode)))
        return mode.value & 0x2DF == 0x98

    def screen():
        buf = c.create_unicode_buffer(32768)
        check(
            kernel.ReadConsoleOutputCharacterW(
                stdout, buf, len(buf) - 1, 0, c.byref(c.c_uint())
            )
        )
        return buf.value

    def inject(record):
        check(kernel.WriteConsoleInputW(stdin, record, 1, c.byref(c.c_uint())))

    def key(ch, ctrl=False):
        vk = ord(ch.upper())
        inject(
            struct.pack(
                "<HHIHHHHI",
                1,
                0,
                1,
                1,
                vk,
                0,
                vk - 64 if ctrl else ord(ch),
                8 if ctrl else 0,
            )
        )

    if server:
        eventually(lambda: len(server.bodies()) >= 3)
        assert "probe_ok" in str(server.bodies()[-1])
        # The third response is delayed, just as when generating a reply.
        time.sleep(0.3)
        assert native(), "WSL MCP changed console input mode"
    else:
        eventually(native)
    # Simulate another process changing the shared mode to VT input.
    check(kernel.SetConsoleMode(stdin, 0x298))
    eventually(native)
    for x in range(80):
        inject(struct.pack("<HHhhIII", 2, 0, x, 5, 0, 0, 1))
    for ch in "draftxyz":
        key(ch)
    eventually(lambda: "draftxyz" in screen())
    assert "[<35;" not in screen()
    key("c", True)
    eventually(lambda: "draftxyz" not in screen())
    key("d", True)
    assert process.wait(timeout=5) == 0


def wsl_fixture(root):
    """Exercise the actual stdio launch path; requires WSL with Python 3."""
    from custom_provider import OK, Endpoint, delta, tool

    server = Endpoint()
    server.steps = [
        [tool("tool_search", names=["mcp_search"]), delta("tool_calls")],
        [tool("mcp_search", call_id="two", include_schema=True), delta("tool_calls")],
        lambda body: time.sleep(5) or OK,
    ]
    data = Path(root) / ".gap-harness"
    data.mkdir()
    providers = {"local": {"base_url": server.url, "models": ["mini"]}}
    (data / "providers.json").write_text(json.dumps({"providers": providers}))
    script = """import json, sys
for line in sys.stdin:
    d = json.loads(line)
    if 'id' not in d:
        continue
    if d['method'] == 'tools/list':
        result = {'tools':[{'name':'probe_ok','description':'test','inputSchema':{'type':'object'}}]}
    else:
        result = {'protocolVersion':'2024-11-05','capabilities':{'tools':{}},
                  'serverInfo':{'name':'mock','version':'1'}}
    print(json.dumps({'jsonrpc':'2.0','id':d['id'],'result':result}), flush=True)
"""
    transport = {
        "type": "stdio",
        "command": "wsl.exe",
        "args": ["-e", "python3", "-u", "-c", script],
        "env": {},
    }
    (data / "connections.json").write_text(
        json.dumps([{"name": "local", "enabled": True, "transport": transport}])
    )
    return server


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        server = wsl_fixture(root) if "--wsl" in sys.argv else None
        args = ["-P", "custom", "-m", "local/mini", "hello"] if server else []
        child = subprocess.Popen(
            [str(Path(sys.argv[1]).resolve()), *args],
            cwd=tempfile.gettempdir(),
            creationflags=subprocess.CREATE_NEW_CONSOLE,
            env=dict(os.environ, GAP_HOME=root),
        )
        try:
            exercise(child, server)
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()
            kernel.FreeConsole()
            if server:
                server.server.shutdown()
