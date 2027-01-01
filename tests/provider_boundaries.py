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
    # Editing with [REDACTED] copied from read output explains redaction instead of looping.
    redacted_err = call(
        "edit",
        {"path": "fixture", "edits": [{"oldText": "[REDACTED]", "newText": "updated"}]},
    )
    assert "was redacted as [REDACTED]" in redacted_err, redacted_err
    # Placeholder api_key values such as "ollama" must not redact normal file text.
    lab.write({"alpha": {"base_url": lab.alpha.url, "api_key": "ollama", "models": ["fixed"]}})
    (lab.wd / "local.txt").write_text("provider = ollama\n")
    local_read = call("read", {"path": "local.txt"})
    assert "provider = ollama" in local_read and "[REDACTED]" not in local_read, local_read
    lab.write({"alpha": {"base_url": lab.alpha.url, "api_key_env": "ALPHA_KEY", "models": ["fixed"]}})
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


def prefix_and_effort_regressions(lab):
    """Strict fake Anthropic server rejecting prefix-mismatched thinking and v5 disabled thinking."""
    model = "claude-opus-5-6"
    lab.write(
        {
            "a": {
                "base_url": lab.alpha.url,
                "protocol": "anthropic",
                "models": [
                    {"id": model, "replay_reasoning": True, "prompt_caching": True},
                    {"id": "claude-sonnet-5-6", "prompt_caching": True},
                    {"id": "fable-5-2", "prompt_caching": True},
                ],
            }
        }
    )

    recorded = {}

    def verify_and_emit(blocks, stop="tool_use"):
        def step(body):
            if body.get("thinking") == {"type": "disabled"}:
                return 400, "application/json", json.dumps({"error": {"message": "disabled unsupported"}})
            msgs = body["messages"]
            for i, msg in enumerate(msgs):
                if msg.get("role") != "assistant":
                    continue
                prefix = (body.get("system"), body.get("tools"), msgs[:i])
                for block in msg.get("content", []):
                    key = block.get("signature") or block.get("data")
                    if block.get("type") in ("thinking", "redacted_thinking") and key in recorded:
                        if recorded[key] != prefix:
                            return (
                                400,
                                "application/json",
                                json.dumps({"error": {"message": f"prefix mismatch for {key}"}}),
                            )
            current_prefix = (body.get("system"), body.get("tools"), msgs)
            for block in blocks:
                key = block.get("signature") or block.get("data")
                if block.get("type") in ("thinking", "redacted_thinking") and key:
                    recorded[key] = current_prefix
            return stream(blocks, stop)

        return step

    # 1. v5 Opus/Sonnet/Fable clamp --effort off to adaptive low (never thinking.disabled).
    for m in (model, "claude-sonnet-5-6", "fable-5-2"):
        lab.alpha.steps = [verify_and_emit([{"type": "text", "text": "ok"}], "end_turn")]
        lab.ask("a/" + m, "--effort", "off", sid=f"v5-off-{m}")
        sent = lab.alpha.bodies()[-1]
        assert sent["thinking"] == {"type": "adaptive"}, sent
        assert sent["output_config"]["effort"] == "low", sent

    # 2. tool_search mounts deferred tools: older thinking drops, post-mount thinking survives.
    b_search = [
        {"type": "thinking", "thinking": "find glob", "signature": "sig-before-search"},
        {"type": "tool_use", "id": "ts1", "name": "tool_search", "input": {"names": ["glob"]}},
    ]
    b_after = [
        {"type": "thinking", "thinking": "use glob", "signature": "sig-after-search"},
        {"type": "tool_use", "id": "g1", "name": "glob", "input": {"pattern": "*"}},
    ]
    lab.alpha.steps = [
        verify_and_emit(b_search),
        verify_and_emit(b_after),
        verify_and_emit([{"type": "text", "text": "found"}], "end_turn"),
    ]
    lab.ask("a/" + model, "--effort", "high", sid="prefix-tool-search")
    req_after_mount, req_final = lab.alpha.bodies()[-2:]
    assert "sig-before-search" not in json.dumps(req_after_mount["messages"])
    assert "sig-before-search" not in json.dumps(req_final["messages"])
    assert "sig-after-search" in json.dumps(req_final["messages"])

    # 3. Mid-turn auto-compaction invalidates retained pre-compaction thinking without 400.
    c_steps = [
        verify_and_emit(
            [
                {"type": "thinking", "thinking": f"step {i}", "signature": f"sig-compact-{i}"},
                {"type": "tool_use", "id": f"b{i}", "name": "bash", "input": {"command": "echo hi"}},
            ]
        )
        for i in range(4)
    ]
    summary = stream([{"type": "text", "text": "## Key Decisions\n- keep\n## Critical Context\n- ok\n## Progress & Next Steps\n- done"}], "end_turn")
    c_final = verify_and_emit([{"type": "text", "text": "compacted ok"}], "end_turn")
    lab.alpha.steps = c_steps + [summary, c_final]
    lab.ask("a/" + model, "--effort", "high", sid="prefix-compact", GAP_AUTO_COMPACT_TOKENS="1")
    assert "sig-compact-0" not in json.dumps(lab.alpha.bodies()[-1]["messages"])

    # 4. --recover after workspace changes alters system_prompt and history without 400.
    b_crash = [
        {"type": "thinking", "thinking": "before outage", "signature": "sig-before-recover"},
        {"type": "tool_use", "id": "r1", "name": "bash", "input": {"command": "echo ok"}},
    ]
    lab.alpha.steps = [verify_and_emit(b_crash), (503, "text/plain", "outage")]
    lab.cli(
        "-P", "custom", "-m", "a/" + model, "--effort", "high", "--session", "prefix-recover",
        "--json", "-p", "go", expected=75, GAP_NETWORK_RETRIES="0",
    )
    (lab.wd / "brand_new_file.txt").write_text("changed workspace\n")
    lab.alpha.steps = [verify_and_emit([{"type": "text", "text": "recovered"}], "end_turn")]
    lab.cli(
        "-P", "custom", "-m", "a/" + model, "--effort", "high", "--session", "prefix-recover",
        "--json", "--recover", expected=0,
    )
    assert "sig-before-recover" not in json.dumps(lab.alpha.bodies()[-1]["messages"])

    # 5. Budget exhaustion (final_only) preserves current-turn thinking and passes prefix check.
    lab.write(
        {
            "a": {
                "base_url": lab.alpha.url,
                "protocol": "anthropic",
                "models": [{"id": model, "replay_reasoning": False, "prompt_caching": True}],
            }
        }
    )
    b_budget = [
        {"type": "thinking", "thinking": "analyze first", "signature": "sig-budget-keep"},
        {"type": "tool_use", "id": "k1", "name": "bash", "input": {"command": "echo one"}},
    ]
    lab.alpha.steps = [
        verify_and_emit(b_budget),
        verify_and_emit([{"type": "text", "text": "final summary"}], "end_turn"),
    ]
    lab.cli(
        "-P", "custom", "-m", "a/" + model, "--effort", "high", "--session", "budget-thinking",
        "--json", "-p", "audit", expected=3, GAP_MAX_TURN_TOOL_CALLS="1",
    )
    final_body = lab.alpha.bodies()[-1]
    assert final_body["tool_choice"] == {"type": "none"}
    assert "sig-budget-keep" in json.dumps(final_body["messages"]), final_body["messages"]
    print("PASS Anthropic prefix-hash invalidation, v5 effort clamping and final-only thinking")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        messages(lab)
        prefix_and_effort_regressions(lab)
        tools(lab)
