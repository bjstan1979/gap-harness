"""Offline Linux CLI checks for signed Messages replay, credentials and write boundaries."""

import json
import tempfile
import time
from pathlib import Path

from custom_provider import Lab, delta, tool


def stream(blocks, stop="tool_use"):
    events = [
        {
            "type": "message_start",
            "message": {
                "usage": {
                    "input_tokens": 10,
                    "cache_read_input_tokens": 60,
                    "cache_creation_input_tokens": 30,
                }
            },
        }
    ]
    for i, block in enumerate(blocks):
        initial = dict(block)
        deltas = []
        if block["type"] == "thinking":
            initial["thinking"] = ""
            signature = initial.pop("signature")
            deltas = [
                {"type": "thinking_delta", "thinking": block["thinking"]},
                {"type": "signature_delta", "signature": signature[:3]},
                {"type": "signature_delta", "signature": signature[3:]},
            ]
        events.append({"type": "content_block_start", "index": i, "content_block": initial})
        events.extend({"type": "content_block_delta", "index": i, "delta": d} for d in deltas)
        events.append({"type": "content_block_stop", "index": i})
    events.extend(
        [
            {"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 4}},
            {"type": "message_stop"},
        ]
    )
    return 200, "text/event-stream", "".join(f"data: {json.dumps(e)}\n\n" for e in events)


def messages(lab):
    model = "claude-opus-4-7"
    for replay in (False, True):
        lab.write(
            {
                "a": {
                    "base_url": lab.alpha.url,
                    "protocol": "anthropic",
                    "models": [
                        {
                            "id": model,
                            "replay_reasoning": replay,
                            "prompt_caching": True,
                            "efforts": ["high"],
                        }
                    ],
                }
            }
        )
        blocks = [
            {"type": "thinking", "thinking": "plan", "signature": "signed-first"},
            {"type": "redacted_thinking", "data": "opaque"},
            {"type": "thinking", "thinking": "", "signature": "signed-empty"},
            {"type": "text", "text": "检查"},
            {"type": "tool_use", "id": "t1", "name": "bash", "input": {"command": "echo OK"}},
        ]
        more = [dict(blocks[0], signature="signed-next"), dict(blocks[-1], id="t2")]
        finish = stream([{"type": "text", "text": "done"}], "end_turn")
        lab.alpha.steps = [stream(blocks), stream(more), finish]
        sid = f"messages-{replay}"
        events = lab.ask("a/" + model, "--effort", "high", sid=sid)
        first, second, third = lab.alpha.bodies()[-3:]
        assert first["thinking"] == {"type": "adaptive"}
        assert first["output_config"]["effort"] == "high" and "reasoning_effort" not in first
        assert first["cache_control"] == {"type": "ephemeral"}
        assert any(e.get("cacheCreationInputTokens") == 30 and e["inputTokens"] == 100 for e in events)
        assert events[-1]["telemetry"]["total_cache_creation_input_tokens"] == 90
        for body, expected in [(second, [blocks]), (third, [blocks, more])]:
            actual = [m["content"] for m in body["messages"] if m["role"] == "assistant"]
            assert actual == expected, actual
        lab.alpha.steps = [finish]
        lab.ask("a/" + model, "--effort", "high", sid=sid)
        history = json.dumps(lab.alpha.bodies()[-1]["messages"])
        assert ("signed-empty" in history) == replay
        assert ("opaque" in history) == replay
    # An explicit model change must not send another model's opaque blocks.
    lab.write(
        {
            "a": {
                "base_url": lab.alpha.url,
                "protocol": "anthropic",
                "models": [
                    model,
                    {"id": "other", "replay_reasoning": True},
                    {"id": "small", "max_output_tokens": 1024},
                ],
            }
        }
    )
    lab.alpha.steps = [finish]
    lab.ask("a/other", sid="messages-True")
    history = json.dumps(lab.alpha.bodies()[-1]["messages"])
    assert "signed-first" not in history and "opaque" not in history
    count = len(lab.alpha.bodies())
    invalid = lab.cli(
        "-P", "custom", "-m", "a/small", "--effort", "high", "--json", "-p", "go", expected=1
    )
    assert "max_tokens must exceed 1024" in invalid.stdout
    assert len(lab.alpha.bodies()) == count
    print("PASS adaptive thinking, automatic caching, signed multi-step replay and resume")


def tools(lab):
    lab.write({"alpha": {"base_url": lab.alpha.url, "api_key_env": "ALPHA_KEY", "models": ["fixed"]}})
    marker = "fake-provider-credential-4821635"
    (lab.wd / "fixture").write_text(marker)
    counter = 0

    def call(name, args, *cli, **env):
        nonlocal counter
        counter += 1
        lab.alpha.steps = [[tool(name, **args), delta("tool_calls")]]
        events = lab.ask("alpha/fixed", *cli, sid=f"case-{counter}", ALPHA_KEY=marker, **env)
        assert marker not in json.dumps(events)
        messages = lab.alpha.bodies()[-1]["messages"]
        assert marker not in json.dumps(messages)
        return next(m["content"] for m in messages if m["role"] == "tool")

    assert "removed" in call("bash", {"command": 'echo "${ALPHA_KEY-removed}"'})
    assert "present" in call(
        "bash", {"command": 'test -n "$ALPHA_KEY" && echo present'}, GAP_TOOL_ENV_ALLOW="ALPHA_KEY"
    )
    assert "****" in call("bash", {"command": "cat fixture"})
    assert "[REDACTED]" in call("read", {"path": "fixture"})
    assert "credential" in call("read", {"path": str(lab.config)})
    # A detached worker must apply the same policy before writing output.log.
    call("bg_task", {"action": "start", "command": 'echo "${ALPHA_KEY-removed}" && cat fixture'})
    for _ in range(100):
        if any(b"****" in f.read_bytes() for f in lab.home.rglob("output.log")):
            break
        time.sleep(0.05)
    else:
        raise AssertionError("background output was not filtered")
    assert any(b"removed" in f.read_bytes() for f in lab.home.rglob("output.log"))
    for f in (lab.home / ".gap-harness").rglob("*"):
        if f.is_file():
            assert marker.encode() not in f.read_bytes(), f
    print("PASS credential inheritance, read protection, tool output and journal redaction")

    if not Path("/usr/bin/bwrap").is_file():
        print("SKIP workspace-write (bubblewrap unavailable)")
        return
    cli = ("--sandbox", "workspace-write")
    outside = lab.home / "outside"
    outside.mkdir()
    (lab.wd / "link").symlink_to(outside, target_is_directory=True)
    for path in ("../outside/file", "link/deep/file", str(outside / "file")):
        assert "workspace-write" in call("write", {"path": path, "content": "bad"}, *cli)
    assert not list(outside.iterdir())
    call("write", {"path": "nested/file", "content": "before"}, *cli)
    inside = lab.wd / "nested/file"
    assert inside.read_text() == "before"
    (outside / "file").write_text("before")
    ops = [{"oldText": "before", "newText": "after"}]
    assert "workspace-write" in call(
        "edit", {"path": "../outside/file", "edits": ops}, GAP_SHELL_WRITE_ROOT=str(lab.wd)
    )
    batch = [{"path": path, "edits": ops} for path in ("nested/file", "../outside/file")]
    assert "workspace-write" in call("edit", {"files": batch}, *cli)
    assert inside.read_text() == (outside / "file").read_text() == "before"
    call("edit", batch[0], *cli)
    assert inside.read_text() == "after"

    # The same process owns the write and undo. Change its parent before undo.
    def swap_parent(_):
        (lab.wd / "nested").rename(lab.wd / "original")
        (lab.wd / "nested").symlink_to(outside, target_is_directory=True)
        return [tool("undo", call_id="undo1", force=True), delta("tool_calls")]

    lab.alpha.steps = [
        [
            tool(
                "edit",
                call_id="edit1",
                path="nested/file",
                edits=[{"oldText": "after", "newText": "latest"}],
            ),
            delta("tool_calls"),
        ],
        swap_parent,
    ]
    lab.ask("alpha/fixed", *cli, sid="undo", ALPHA_KEY=marker)
    assert (lab.wd / "original/file").read_text() == "latest"
    assert (outside / "file").read_text() == "before"
    assert "workspace-write" in json.dumps(lab.alpha.bodies()[-1]["messages"])
    result = call("bash", {"command": "echo yes > ok && echo bad > ../outside/bash"}, *cli)
    assert not (outside / "bash").exists()
    if (lab.wd / "ok").exists():
        assert "../outside/bash" in result, result
    else:
        assert "bwrap" in result.lower(), result
    print("PASS workspace boundaries, symlinks, batch preflight and normal writes")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        messages(lab)
        tools(lab)
