"""Offline CLI evidence checks. Local HTTP requests, real shell and workspace."""

import json
import shutil
import tempfile
import time

from custom_provider import OK, Lab, delta, tool

PASSED = '"verification":"passed"'
CHECK = "node --test check.test.js"


def call(name, ident, **args):
    return [tool(name, call_id=ident, **args), delta("tool_calls")]


def latest(body):
    message = body["messages"][-1]
    if message["role"] != "user":
        return ""
    return next(
        (
            line
            for line in message["content"].splitlines()
            if line.startswith("[evidence]")
        ),
        "",
    )


def result_for(body, ident):
    return next(
        m["content"] for m in body["messages"] if m.get("tool_call_id") == ident
    )


def run(mode):
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        data = lab.wd / "input.txt"
        data.write_text("GOOD")
        test = lab.wd / "check.test.js"
        test.write_text(
            "require('node:assert').equal(require('node:fs').readFileSync('input.txt','utf8'),'GOOD')"
        )

        def change(_):
            if mode == "deadline":
                time.sleep(
                    1.1
                )  # Change the deadline text, bypassing frame deduplication.
            if mode == "direct":
                test.write_text("throw Error('BAD')")
            elif mode == "missing":
                data.unlink()
            elif mode != "control":
                data.write_text("EVIL" if mode == "same_size" else "BAD")
            if mode == "cat":
                return call("bash", "mid", command="cat input.txt")
            path = test if mode in ("direct", "other") else data
            return call("read", "mid", path=path.name)

        lab.beta.steps = [
            call("bash", "first", command=CHECK),
            change,
            call("bash", "second", command=CHECK),
            OK,
        ]
        args = ["--timeout", "30"] if mode == "deadline" else []
        lab.ask("beta/small", *args)
        _, passed, observed, rerun = lab.beta.bodies()
        assert PASSED in result_for(passed, "first") and "pass inferred" not in latest(
            passed
        ), passed["messages"][-1]
        result = next(
            m["content"] for m in observed["messages"] if m.get("tool_call_id") == "mid"
        )
        if mode not in ("other", "missing", "control"):
            assert ("EVIL" if mode == "same_size" else "BAD") in result, result
        expected = {
            "control": "",
            "direct": "Stale (explicit input changed",
        }.get(mode, "Unknown (impact unclear")
        assert expected in latest(observed) if expected else not latest(observed), (
            mode,
            latest(observed),
        )
        verdict = PASSED if mode == "control" else '"verification":"failed"'
        assert verdict in result_for(rerun, "second"), result_for(rerun, "second")
        assert "Earlier pass" not in latest(rerun), latest(rerun)
        print("PASS", mode)


def edit_receipt_and_coverage():
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        payload = "\n".join(f"item_{i} = {i}" for i in range(40))
        (lab.wd / "app.py").write_text("before\n")

        def recall(body):
            reply = result_for(body, "apply")
            assert "item_23" not in reply and "Verification exit 0" in reply, reply
            params, _ = json.JSONDecoder().raw_decode(reply.split("history_ref(", 1)[1])
            return call("history_ref", "recover", **params)

        lab.beta.steps = [
            call("write", "create", path="created.py", content="alpha\n"),
            call("read", "initial", path="app.py"),
            call("edit", "apply", path="app.py", edits=[dict(startLine=1, endLine=1, newText=payload)], verify="echo VERIFIED"),
            recall,
            call("edit", "next", files=[
                dict(path="app.py", edits=[dict(startLine=24, endLine=24, newText="item_23 = 42")]),
                dict(path="created.py", edits=[dict(startLine=1, endLine=1, newText="beta")]),
            ]),
            OK,
        ]
        lab.ask("beta/small")
        _, _, _, applied, recalled, final = lab.beta.bodies()
        assert (lab.wd / 'created.py').read_text() == 'beta\n'
        assert "VERIFIED" in result_for(applied, "apply")
        assert result_for(applied, "apply") == result_for(final, "apply")
        assert "+  24 | item_23 = 23" in result_for(recalled, "recover")
        assert (lab.wd / "app.py").read_text().splitlines()[23] == "item_23 = 42"
        print("PASS compact edit reply, full history and line edits without reread")


def edit_verify_without_old_pass():
    """Cron regression: the second edit verifies a different command chain."""
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        test = "require('node:test')('ok',()=>{})"
        (lab.wd / "check.test.js").write_text("before")
        (lab.wd / "extra.test.js").write_text("before")
        lab.beta.steps = [
            call("edit", "first", path="check.test.js", edits=[dict(oldText="before", newText=test)], verify=CHECK),
            call("edit", "next", path="extra.test.js", edits=[dict(oldText="before", newText=test)],
                 verify="node --test check.test.js extra.test.js && echo done"),
            OK,
        ]
        lab.ask("beta/small", "--timeout", "240")
        initial, first, second = lab.beta.bodies()
        assert "[budget]" in initial["messages"][-1]["content"]
        for body, ident in [(first, "first"), (second, "next")]:
            result = result_for(body, ident)
            assert PASSED in result and "Verification exit 0" in result, result
            assert not latest(body), latest(body)
        print("PASS direct edit and broader verification without an old pass notice")


def document_change(dependency):
    """A quiet addition must leave the next source change observable."""
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        test = lab.wd / "test_project.py"
        test.write_text(
            "from pathlib import Path\ndef test_project(): assert not Path('NOTES.md').exists()\n"
            if dependency else "def test_project(): assert True\n"
        )

        def add_note(_):
            (lab.wd / "NOTES.md").write_text("notes")
            return call("bash", "observe", command="pwd")

        def change_source(_):
            test.write_text("def test_project(): assert False\n")
            return call("bash", "observe_again", command="pwd")

        lab.beta.steps = [call("bash", "test", command="python3 -m pytest -q"), add_note]
        if not dependency:
            lab.beta.steps.append(change_source)
        lab.beta.steps.append(OK)
        lab.ask("beta/small")
        bodies = lab.beta.bodies()
        assert PASSED in result_for(bodies[1], "test")
        if dependency:
            assert "NOTES.md" in latest(bodies[2]), latest(bodies[2])
        else:
            assert not latest(bodies[2]), latest(bodies[2])
            assert "test_project.py" in latest(bodies[3]), latest(bodies[3])
        print("PASS document change with dependency", dependency)


def parallel():
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        (lab.wd / "check.test.js").write_text("require('node:test')('ok',()=>{})")
        (lab.wd / "writer.test.js").write_text(
            "require('node:fs').writeFileSync('input.txt','changed')"
        )
        lab.beta.steps = [
            [
                tool("bash", 0, "writer", command="node --test writer.test.js"),
                tool("bash", 1, "check", command=CHECK),
                delta("tool_calls"),
            ],
            OK,
        ]
        lab.ask("beta/small")
        line = latest(lab.beta.bodies()[-1])
        assert "current applicability unknown" in line, line
        print("PASS concurrent write during check")


def retry():
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        path = lab.wd / "check.test.js"
        path.write_text("require('node:test')('ok',()=>{})")

        def reject(_):
            path.write_text("throw Error('changed')")
            return (
                400,
                "application/json",
                '{"error":{"message":"context_length_exceeded"}}',
            )

        lab.beta.steps = [call("bash", "test", command=CHECK), reject, OK]
        lab.ask("beta/small")
        _, first, retried = lab.beta.bodies()
        assert PASSED in result_for(first, "test")
        assert "Stale (explicit input changed" in latest(retried), latest(retried)
        print("PASS changed during context retry")


def skipped():
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        (lab.wd / "check.test.js").write_text(
            "require('node:test').skip('ignored',()=>{})"
        )
        (lab.wd / "test_skip.py").write_text(
            "import unittest\nclass T(unittest.TestCase):\n"
            " @unittest.skip('ignored')\n def test_a(self): pass\n"
        )
        lab.beta.steps = [
            call("bash", "node", command=CHECK),
            call("bash", "python", command="python3 -B -m unittest test_skip"),
            OK,
        ]
        lab.ask("beta/small")
        _, node, python = lab.beta.bodies()
        for body, ident in ((node, "node"), (python, "python")):
            assert '"verification":"unknown"' in result_for(body, ident)
            assert "pass inferred" not in latest(body)
        print("PASS all skipped")


def ask_codebuddy(lab):
    lab.cli(
        "-P",
        "codebuddy",
        "-m",
        "hy4.1-flash-paid",
        "--json",
        "-p",
        "go",
        CODEBUDDY_ENDPOINT=lab.beta.url.removesuffix("/v1"),
        CODEBUDDY_AUTH="api",
        CODEBUDDY_API_KEY="fake",
    )


def compound_and_repeated_calls():
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        commands = ["cat > data <<'EOF'\nok\nEOF\nexit 1"]
        commands += ["printf private-probe", "printf two", "printf three"] * 4
        commands += ["cat data", "cat data", "echo changed > data", "cat data"]
        lab.beta.steps = [
            call("bash", str(i), command=cmd) for i, cmd in enumerate(commands)
        ] + [OK]
        ask_codebuddy(lab)
        bodies = lab.beta.bodies()[1:]
        assert len(bodies) == len(commands)
        assert "exited with code 1" in result_for(bodies[0], "0")
        assert result_for(bodies[13], "13").strip() == "ok"
        assert result_for(bodies[-1], "16").strip() == "changed"
        notices = [(i, latest(body)) for i, body in enumerate(bodies) if latest(body)]
        assert len(notices) == 1 and notices[0][0] == 9, notices
        line = notices[0][1]
        assert "last 3 bash" in line and "3 consecutive cycles" in line
        assert "private-probe" not in line
        print("PASS compound failure and one notice after three identical cycles")


def check_after_heredoc():
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        (lab.wd / "test_example.py").write_text("FAIL")
        # A local test runner with pytest's output and exit status convention.
        (lab.wd / "pytest.py").write_text(
            "from pathlib import Path\n"
            "failed = Path('test_example.py').read_text() == 'FAIL'\n"
            "print('1 failed' if failed else '1 passed')\n"
            "raise SystemExit(int(failed))\n"
        )
        check = "python3 -B -m pytest test_example.py"

        def setup(code):
            return f"python3 - <<'PY'\n{code}\nPY\n"

        commands = [
            setup("print('setup')") + check,
            setup(
                "from pathlib import Path; Path('test_example.py').write_text('PASS')"
            )
            + check,
            setup("raise SystemExit(7)") + check,
            setup("print('pytest -q')"),
            setup("print('ready')") + check,
            "echo changed > test_example.py",
        ]
        lab.beta.steps = [
            call("bash", str(i), command=cmd) for i, cmd in enumerate(commands)
        ] + [OK]
        ask_codebuddy(lab)
        bodies = lab.beta.bodies()[1:]
        expected = ("failed", "passed", "unknown", None, "passed")
        for i, verdict in enumerate(expected):
            result = result_for(bodies[i], str(i))
            if verdict is None:
                assert "[process" not in result, result
            else:
                assert f'"verification":"{verdict}"' in result, result
        assert "current applicability unknown" in latest(bodies[1])
        assert "Stale (explicit input changed: test_example.py)" in latest(bodies[5])
        assert check in latest(bodies[5])
        print("PASS trailing pytest after literal Python heredoc")


def codebuddy_process_feedback():
    """Inspect the very next HTTP request, without searching older messages."""
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        (lab.wd / "test_wait.sh").write_text(
            "echo '1 passed'\nif ! test -e done; then sleep 5; fi\n"
        )
        (lab.wd / "test_ok.sh").write_text("echo EXIT:124\n")
        (lab.wd / "test_bad.sh").write_text("exit 7\n")
        commands = [
            "bash test_wait.sh",
            "timeout 0.2 bash test_wait.sh | tail -40; echo EXIT:$?",
            "timeout 0.2 bash test_wait.sh; echo EXIT:$?",
            "bash test_ok.sh; echo EXIT:$?",
            "bash test_bad.sh | cat",
            "bash test_ok.sh | grep missing",
            "touch done",
            "bash test_wait.sh",
        ]
        lab.beta.steps = [
            call("bash", str(i), command=cmd, timeout=1 if not i else 5)
            for i, cmd in enumerate(commands)
        ] + [OK]
        ask_codebuddy(lab)
        requests = lab.beta.bodies()[1:]
        assert len(requests) == len(commands)
        for i, body in enumerate(requests):
            messages = body["messages"]
            result = next(m for m in messages if m.get("tool_call_id") == str(i))
            if i == 6:
                continue
            if i == 4:
                assert (
                    '"exit_code":0,"pipelines":[[7,0]],"verification":"failed"'
                    in result["content"]
                )
                assert not latest(body), latest(body)
                continue
            if i in (3, 7):
                assert not latest(body), latest(body)
                assert ("EXIT:124" if i == 3 else PASSED) in result["content"], result
                continue
            raw = result["content"]
            assert not latest(body), latest(body)
            if i < 3:
                assert "1 passed" in raw and '"verification":"unknown"' in raw, raw
            if i == 0:
                assert "timed_out" in raw, raw
            elif i == 1:
                assert '"pipelines":[[124,0]]' in raw and "EXIT:0" in raw, raw
            elif i == 2:
                assert '"nonzero_steps":[124]' in raw, raw
            elif i == 5:
                assert PASSED in raw and '"pipelines":[[0,1]]' in raw, raw
                assert '"exit_code":1' in raw, raw
        print("PASS CodeBuddy process feedback in next request")


if __name__ == "__main__":
    compound_and_repeated_calls()
    codebuddy_process_feedback()
    check_after_heredoc()
    if not shutil.which("node"):
        raise SystemExit("node required")
    for case in (
        "control",
        "read",
        "cat",
        "deadline",
        "same_size",
        "other",
        "direct",
        "missing",
    ):
        run(case)
    edit_receipt_and_coverage()
    edit_verify_without_old_pass()
    document_change(False)
    document_change(True)
    parallel()
    retry()
    skipped()
