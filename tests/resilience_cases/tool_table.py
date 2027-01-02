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
        tools = {tool["name"]: tool for tool in lab.bodies[1]["tools"]}
        allowed[mode] = set(tools)
        sys_prompt = lab.bodies[1]["input"][0]["content"][0]["text"]
        assert "nested subagents are unavailable" in sys_prompt, sys_prompt
        assert "outline" in tools["read"]["parameters"]["properties"]["mode"]["enum"], tools["read"]
        assert "symbols" in tools["grep"]["parameters"]["properties"]["mode"]["enum"], tools["grep"]
    # Without configured MCP servers, mcp_search and mcp_call are omitted from subagent schemas.
    assert allowed["explore"] == {"read", "glob", "grep", "repo_map", "web_fetch", "web_search",
                                  "history_ref"}, allowed["explore"]
    assert allowed["worker"] == allowed["explore"] | {
        "edit", "write", "bash", "bg_task", "skill", "script_call", "undo"}, allowed["worker"]

    # When an MCP server is configured, worker subagents receive mcp_search/mcp_call,
    # while read-only explore subagents omit mcp_search (they cannot call mcp_call)
    # and retain web_search/web_fetch.
    conn = lab.wd / "connections.json"
    conn.write_text(json.dumps({"mcpServers": {"demo": {"command": "true", "args": []}}}))
    for mode in ("explore", "worker"):
        lab.run([[call("subagent", prompt="look", mode=mode), DONE], OK, OK],
                sid=f"{mode}-mcp", GAP_CONNECTIONS_PATH=str(conn))
        names = {tool["name"] for tool in lab.bodies[1]["tools"]}
        assert {"web_search", "web_fetch"} <= names, (mode, names)
        if mode == "explore":
            assert "mcp_search" not in names and "mcp_call" not in names, names
        else:
            assert {"mcp_search", "mcp_call"} <= names, names


@case
def concurrent_shared_workspace_workers_do_not_misattribute_sibling_edits(lab):
    lab.env["GAP_RAW_WRITE"] = "0"
    (lab.wd / "note.txt").write_text("base\n")

    def router():
        body = lab.bodies[-1]
        sys_prompt = body["input"][0]["content"][0]["text"]
        prompt = str(body["input"])
        if len(lab.bodies) == 1:
            return [call("subagent", mode="worker", worktree=False, tasks=[
                {"name": "writer", "prompt": "create sibling.py"},
                {"name": "observer", "prompt": "inspect note.txt without editing"},
            ]), DONE]
        if "leaf worker subagent" in sys_prompt:
            if "create sibling.py" in prompt:
                if "Wrote sibling.py" not in prompt:
                    return [call("write", path="sibling.py", content="def helper():\n    return 1\n"), DONE]
                return [text("WROTE_SIBLING"), DONE]
            if "inspect note.txt without editing" in prompt:
                if "base" not in prompt:
                    return [call("read", path="note.txt"), DONE]
                return [text("OBSERVED_ONLY"), DONE]
        return OK

    lab.run([router] * 12)
    out = json.loads(lab.output())
    results = {r["name"]: r for r in out["results"]}
    assert results["writer"].get("modified_files") == ["sibling.py"], results["writer"]
    assert "sibling.py" in (results["writer"].get("outlines") or {}), results["writer"]
    assert "modified_files" not in results["observer"], results["observer"]
    assert "outlines" not in results["observer"], results["observer"]


@case
def edit_rejects_removed_dry_run_and_keeps_patch_file(lab):
    target = lab.wd / "data"
    target.write_text("old")
    (lab.wd / "patch").write_text(json.dumps([dict(path="data", before="old", after="new")]))
    lab.run([[call("edit", patchFile="patch", dryRun=True), DONE],
             [call("edit", patchFile="patch"), DONE], OK])
    spec = next(t for t in lab.bodies[0]["tools"] if t["name"] == "edit")
    assert "patchFile" in spec["parameters"]["properties"]
    assert all(key not in json.dumps(spec) for key in ("dryRun", "dry_run", "preview"))
    assert "Unknown edit field 'dryRun'" in lab.output(body=1)
    assert target.read_text() == "new"
