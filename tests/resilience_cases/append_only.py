"""Provider input is an append-only transcript, including harness observations."""
import json
import re

from .harness import DONE, OK, bash, call, case


def assert_extension(before, after):
    prefix = before["input"]
    assert len(after["input"]) > len(prefix), "no new input"
    assert after["input"][:len(prefix)] == prefix, "prior wire input was rewritten"


def frames(body):
    result = []
    for item in body["input"]:
        assert item.get("role") != "harness"
        if item.get("role") == "user":
            for part in item["content"]:
                if part["text"].startswith("<channels>"):
                    result.append(part["text"])
    return result


@case
def runtime_frames_are_append_only_and_not_user_history(lab):
    def cancel():
        job = json.loads(lab.output(0))["id"]
        return [call("bg_task", action="cancel", id=job), DONE]

    lab.run([[call("bg_task", action="start", command="sleep 15"), DONE],
             [call("bg_task", action="list"), DONE], cancel, OK])
    initial, active, unchanged, stopped = lab.bodies
    for before, after in zip(lab.bodies, lab.bodies[1:]):
        assert_extension(before, after)
    assert not frames(initial)
    for body in (active, unchanged, stopped):
        assert sum("[runtime]" in f and "sleep 15" in f for f in frames(body)) == 1
    rows = map(json.loads, lab.log().read_text().splitlines())
    messages = [r["message"] for r in rows if r["type"] == "message"]
    assert [m["content"] for m in messages if m["role"] == "harness"] == frames(stopped)
    assert not any(m["content"].startswith("<channels>") for m in messages if m["role"] == "user")


@case
def failed_request_retries_keep_the_runtime_frame(lab):
    def cancel():
        return [call("bg_task", action="cancel", id=json.loads(lab.output())["id"]), DONE]

    lab.run([[call("bg_task", action="start", command="sleep 15"), DONE],
             (529, "overloaded"), cancel, OK], GAP_NETWORK_RETRIES="2")
    _, failed, retry, final = lab.bodies
    assert any("[runtime]" in f for f in frames(failed))
    assert retry["input"] == failed["input"]
    assert_extension(retry, final)


@case
def worker_instructions_survive_workspace_changes(lab):
    (lab.wd / "initial.txt").touch()
    request = "Support python3 cli.py DB --batch and preserve the legacy CLI."
    lab.run([[call("subagent", name="snapshot", mode="worker", worktree=False,
                   contract="Use JSON lines",
                   prompt="Create added.txt and report back"), DONE],
             [bash("touch added.txt"), DONE], OK, OK], prompt=request)
    parent, first, second, resumed = lab.bodies
    system = parent["input"][0]["content"][0]["text"]
    assert "<pi_gap>" in system and "<pi_gap_parent>" in system
    assert "回到用户目标" not in system and "交付风险" not in system
    assert resumed["input"][0] == parent["input"][0]
    assert (lab.wd / "added.txt").exists()
    worker = first["input"][0]["content"][0]["text"]
    for instructions in (system, worker):
        # CPU availability is environment metadata, not orchestration guidance.
        instructions = re.sub(r"(?m)^Available parallelism: [0-9]+\.$", "", instructions)
        assert "Batch known changes to each file in one `edit` call" not in instructions
        for removed in ("model round trip", "remaining risk", "parallel", "Verify within scope",
                        "Reuse current post-merge", "longest independent", "isolated checks",
                        "same response", "depends_on", "integration risks", "uncovered risks"):
            assert removed not in instructions, removed
    user = [part["text"] for item in first["input"] if item.get("role") == "user"
            for part in item["content"] if "text" in part and request in part["text"]]
    assert len(user) == 1 and f"<parent_request>\n{request}\n</parent_request>" in user[0]
    assert "Use JSON lines" in user[0] and "Create added.txt" in user[0]
    assert "initial.txt" in str(first["input"][0]), "missing worker workspace snapshot"
    assert_extension(first, second)
