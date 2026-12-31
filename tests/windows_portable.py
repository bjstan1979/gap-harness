"""Run with Windows Python and a path to the GNU or MSVC release exe."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

from custom_provider import Endpoint, delta, tool


def exercise(root, binary):
    app = root / "便携 版本"
    project = root / "project"
    profile = root / "profile"
    for folder in (app, project, profile):
        folder.mkdir()
    exe = app / "renamed.exe"
    shutil.copyfile(binary, exe)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("GAP_", "PI_"))}
    env.update(HOME=str(profile), USERPROFILE=str(profile), NO_PROXY="127.0.0.1")
    data = app / ".gap-harness"

    def run(*args, **overrides):
        result = subprocess.run([exe, *args], cwd=project, env={**env, **overrides},
                                capture_output=True, timeout=30)
        assert result.returncode == 0, result.stderr[-1000:]

    with ThreadPoolExecutor(4) as pool:
        list(pool.map(lambda _: run("--version"), range(4)))
    for path in data.glob("*.json"):
        json.loads(path.read_text(encoding="utf-8"))
    assert json.loads((data / "auth.json").read_bytes()) == {}
    assert json.loads((data / "providers.json").read_bytes()) == {"providers": {}}
    assert (data / "providers.example.json").is_file()
    assert (data / "user.md").stat().st_size
    assert (data / "README.md").is_file()
    skill = data / "skills" / "demo"
    skill.mkdir()
    (skill / "SKILL.md").write_text(
        "---\nname: portable-check\n---\nPORTABLE_BODY_MARKER\n", encoding="utf-8")
    # Put a portable tool in skills/demo/bin/ and a shared tool in .gap-harness/bin/,
    # plus a shadowed old version on host PATH to prove portable bins win with zero host shims.
    assert (data / "bin").is_dir()
    skill_bin = skill / "bin"
    skill_bin.mkdir()
    (skill_bin / "portable-demo-cli").write_text(
        "#!/bin/sh\necho PORTABLE_SKILL_BIN\n", encoding="utf-8")
    (data / "bin" / "portable-shared-cli").write_text(
        "#!/bin/sh\necho PORTABLE_SHARED_BIN\n", encoding="utf-8")
    host_shadow = root / "host_shadow"
    host_shadow.mkdir()
    (host_shadow / "portable-demo-cli").write_text(
        "#!/bin/sh\necho HOST_OLD_BIN\n", encoding="utf-8")
    env["PATH"] = f"{host_shadow};{env.get('PATH', '')}"
    server = Endpoint()
    try:
        cfg = json.dumps({"providers": {"local": {"base_url": server.url, "models": ["mini"]}}})
        (data / "providers.json").write_text(cfg, encoding="utf-8")
        args = ("-P", "custom", "-m", "local/mini", "--json", "-p", "hello")
        server.steps = [
            [tool("tool_search", names=["skill"]), delta("tool_calls")],
            [tool("skill", call_id="load", action="load", name="portable-check"),
             delta("tool_calls")],
        ]
        run(*args)
        first, _, loaded = server.bodies()
        system = first["messages"][0]["content"]
        assert "demo (name: portable-check)" in system, system
        assert "PORTABLE_BODY_MARKER" not in str(first)
        assert "PORTABLE_BODY_MARKER" in str(loaded["messages"][-1])
        assert "<user_preferences>" not in system
        assert list((data / "sessions").rglob("*.jsonl"))
        (data / "user.md").write_text("称呼我为测试员", encoding="utf-8")
        (data / "connections.json").unlink()
        moved = root / "移动后"
        app.rename(moved)
        exe = moved / exe.name
        data = moved / ".gap-harness"
        run(*args)
        assert "称呼我为测试员" in str(server.bodies()[-1])
        assert "demo (name: portable-check)" in server.bodies()[-1]["messages"][0]["content"]
        assert (data / "connections.json").is_file()
        assert (data / "providers.json").read_text() == cfg
        assert not (profile / ".gap-harness").exists()
        assert not (project / ".gap-harness").exists()

        # After moving the portable folder, bare commands still resolve to the moved skill/shared bins
        # ahead of the host PATH shadow without any external shims or hardcoded paths.
        server.steps = [[
            tool("bash", call_id="portable_bins",
                 command="portable-demo-cli && portable-shared-cli && which portable-demo-cli"),
            delta("tool_calls"),
        ]]
        run(*args)
        bin_out = server.bodies()[-1]["messages"][-1]["content"]
        assert "PORTABLE_SKILL_BIN" in bin_out, bin_out
        assert "PORTABLE_SHARED_BIN" in bin_out, bin_out
        assert "HOST_OLD_BIN" not in bin_out, bin_out
        assert "skills/demo/bin/portable-demo-cli" in bin_out, bin_out
        run(*args, GAP_HOME=str(profile), GAP_PROVIDERS_PATH=str(data / "providers.json"))
        assert list((profile / ".gap-harness/sessions").rglob("*.jsonl"))
        assert "称呼我为测试员" not in str(server.bodies()[-1])
        assert "portable-check" not in str(server.bodies()[-1])

        # Verify Git Bash login-env probing does not corrupt Win32 PATH or leak MSYS POSIX vars.
        py_exe = Path(sys.executable).as_posix()
        probe = (
            f'"{py_exe}" -c "import json, os; '
            "print('ENVJSON:' + json.dumps({"
            "'path': os.environ.get('PATH', ''), "
            "'session_file': os.environ['GAP_SESSION_FILE'], "
            "'session_dir': os.environ['GAP_SESSION_DIR'], "
            "'session_id': os.environ['GAP_SESSION_ID'], "
            "'home': os.environ.get('HOME'), "
            "'tmpdir': os.environ.get('TMPDIR'), "
            "'orig_path': os.environ.get('ORIGINAL_PATH'), "
            "'msystem': os.environ.get('MSYSTEM'), "
            "'display': os.environ.get('DISPLAY')"
            '}))"'
        )
        server.steps = [[tool("bash", call_id="envcheck", command=probe), delta("tool_calls")]]
        no_home_env = {k: v for k, v in env.items() if k.upper() != "HOME"}
        no_home_env["USERPROFILE"] = str(profile)
        no_home_env["PATH"] = (
            f"{env.get('PATH', '')};C:\\WINDOWS\\system32;C:\\Windows\\system32\\;/c/Users/Administrator\\bin"
        )
        result = subprocess.run([exe, *args], cwd=project, env=no_home_env,
                                capture_output=True, stdin=subprocess.DEVNULL, timeout=30)
        assert result.returncode == 0, result.stderr[-1000:]
        tool_msg = server.bodies()[-1]["messages"][-1]["content"]
        assert "ENVJSON:" in tool_msg, tool_msg
        payload = json.loads(tool_msg.split("ENVJSON:", 1)[1].splitlines()[0])
        session = Path(payload["session_file"])
        assert session.is_file() and session.stem == payload["session_id"], payload
        assert session.parent.parent == data / "sessions", session
        assert payload["session_file"] == str(session), payload["session_file"]
        assert payload["session_dir"] == str(session.parent), payload["session_dir"]
        parts = [p for p in payload["path"].split(";") if p]
        assert parts, payload
        assert not [p for p in parts if ":" in p[2:]], [p for p in parts if ":" in p[2:]]
        assert not [p for p in parts if "/" in p], [p for p in parts if "/" in p]
        norm = [p.rstrip("\\").lower() if len(p) > 3 else p.lower() for p in parts]
        assert norm.count(r"c:\windows\system32") == 1, norm
        assert r"c:\users\administrator\bin" in norm, norm
        assert payload["home"] is None or (
            len(payload["home"]) >= 3
            and payload["home"][1:3] == ":\\"
            and "/" not in payload["home"]
        ), payload
        assert payload["tmpdir"] is None, payload
        assert payload["orig_path"] is None, payload
        assert payload["display"] != "needs-to-be-defined", payload

        # Also verify launching from Git Bash with a POSIX HOME=/c/... keeps Win32 PATH clean.
        server.steps = [[tool("bash", call_id="envcheck2", command=probe), delta("tool_calls")]]
        posix_home_env = {**no_home_env, "HOME": "/c/Users/Administrator"}
        result2 = subprocess.run([exe, *args], cwd=project, env=posix_home_env,
                                 capture_output=True, stdin=subprocess.DEVNULL, timeout=30)
        assert result2.returncode == 0, result2.stderr[-1000:]
        tool_msg2 = server.bodies()[-1]["messages"][-1]["content"]
        payload2 = json.loads(tool_msg2.split("ENVJSON:", 1)[1].splitlines()[0])
        parts2 = [p for p in payload2["path"].split(";") if p]
        assert not [p for p in parts2 if ":" in p[2:]], [p for p in parts2 if ":" in p[2:]]
        assert not [p for p in parts2 if "/" in p], [p for p in parts2 if "/" in p]
    finally:
        server.server.shutdown()
        server.server.server_close()
    print("PASS portable startup, concurrent initialization, relocation, profile and project isolation, GAP_HOME, clean Windows PATH/env")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        exercise(Path(directory), Path(sys.argv[1]).resolve())
