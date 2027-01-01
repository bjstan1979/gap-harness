"""Behavior that follows from the table in src/agent/tool.rs."""
import json

from .harness import DONE, OK, call, case, text
from .truthful_reports import Acp

PLAN = dict(steps=[dict(id="1", goal="fix", status="in_progress")])


def failed_edit(path):
    return [call("edit", path=path.name, edits=[dict(oldText="typo", newText="new")]), DONE]


@case
def calls_that_change_nothing_keep_an_edit_draft(lab):
    path = lab.wd / "a.txt"
    fix = [call("edit", retry="c_2_0", fixes=[dict(file=1, op=1, oldText="old")]), DONE]
    read = [call("read", path=path.name), DONE]
    between = [call("update_plan", **PLAN), call("skill", action="list"), call("history_ref", entryId="e_1"), DONE]
    path.write_text("old\n")
    lab.run([read, failed_edit(path), between, fix, OK])
    assert path.read_text() == "new\n", lab.output()
    # A command may have changed the file, so the draft must not survive it.
    path.write_text("old\n")
    lab.run([read, failed_edit(path), [call("bash", command="true"), DONE], fix, OK], sid="shell")
    assert path.read_text() == "old\n" and "No matching" in lab.output(), lab.output()


@case
def local_search_starts_early_behind_calls_that_change_nothing(lab):
    (lab.wd / "a.txt").write_text("needle\n")

    def early(sid, first):
        proc = lab.run([[first, call("grep", pattern="needle"), DONE], OK], sid=sid)
        assert "needle" in lab.output(), lab.output()
        done = [e for e in map(json.loads, proc.stdout.splitlines()) if e.get("phase") == "early_tool_body"]
        return len(done)
    assert early("skill", call("skill", action="list")) == 1
    # What the search finds may depend on the command before it.
    assert early("shell", call("bash", command="echo needle > b.txt")) == 0
    assert "b.txt" in lab.output(), lab.output()


@case
def acp_reports_the_kind_of_every_tool(lab):
    (lab.wd / "a.txt").write_text("x\n")
    lab.steps[:] = [[call("read", path="a.txt"), call("grep", pattern="x"), call("skill", action="list"),
                     call("update_plan", **PLAN), call("bash", command="true"),
                     call("no_such_tool"), DONE], [text("done"), DONE]]
    with Acp(lab) as acp:
        assert acp.reply(acp.prompt("go"))["result"]["stopReason"] == "end_turn"
        kinds = {u["title"]: u["kind"] for u in acp.updates if u["sessionUpdate"] == "tool_call"}
    assert kinds == {"read": "read", "grep": "search", "skill": "read", "update_plan": "think",
                     "bash": "execute", "no_such_tool": "other"}, kinds
    assert "Unknown tool: no_such_tool" in lab.output(), lab.output()


@case
def subagents_get_only_the_tools_of_their_mode(lab):
    allowed = {}
    for mode in ("explore", "worker"):
        lab.run([[call("subagent", prompt="look", mode=mode), DONE], OK, OK], sid=mode)
        allowed[mode] = {tool["name"] for tool in lab.bodies[1]["tools"]}
    assert allowed["explore"] == {"read", "glob", "grep", "repo_map", "web_fetch", "web_search",
                                  "mcp_search", "history_ref"}, allowed["explore"]
    assert allowed["worker"] == allowed["explore"] | {
        "edit", "write", "bash", "bg_task", "skill", "mcp_call", "script_call", "undo"}, allowed["worker"]
