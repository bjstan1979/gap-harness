"""Tests for V2 fast-path capabilities: file-level undo, zero-fork native glob/grep/outline,
parallel tool wave execution, progressive local Skill discovery, and native in-process subagents."""
import json
import subprocess
import time
from pathlib import Path

from .harness import DONE, OK, bash, call, case, text


@case
def undo_reverts_write_and_edit_and_guards_external_changes(lab):
    target = lab.wd / "cfg.txt"
    target.write_text("v0\n")
    lab.run([
        [call("edit", path="cfg.txt", edits=[{"oldText": "v0", "newText": "v1"}]), DONE],
        [call("edit", path="cfg.txt", edits=[{"oldText": "v1", "newText": "v2"}]), DONE],
        [call("undo", action="list"), DONE],
        [call("undo", action="undo", path="cfg.txt", steps=1), DONE],
        OK,
    ])
    assert target.read_text() == "v1\n", target.read_text()
    # External bash modification is guarded unless force=True.
    lab.run([
        [call("edit", path="cfg.txt", edits=[{"oldText": "v1", "newText": "v3"}]), DONE],
        [bash("echo EXTERNAL > cfg.txt"), DONE],
        [call("undo", action="undo", path="cfg.txt"), DONE],
        OK,
    ])
    assert "modified outside write/edit" in lab.output(), lab.output()
    assert target.read_text() == "EXTERNAL\n"


@case
def native_glob_grep_and_read_outline_work_without_shell(lab):
    (lab.wd / "src").mkdir()
    (lab.wd / "src/engine.rs").write_text(
        "pub struct Engine;\n\nimpl Engine {\n    pub fn turbo_run(&self) -> usize { 42 }\n}\n"
    )
    (lab.wd / "src/notes.md").write_text("# Architecture\ntext\n## Fast Path\nmore\n")
    lab.run([
        [
            call("glob", pattern="*.rs"),
            call("grep", pattern="turbo_run"),
            call("read", path="src/engine.rs", mode="outline"),
            call("read", path="src/notes.md", mode="outline"),
            DONE,
        ],
        OK,
    ])
    outputs = [x["output"] for x in lab.bodies[-1]["input"] if x.get("type") == "function_call_output"]
    assert len(outputs) == 4, outputs
    assert "src/engine.rs" in outputs[0], outputs[0]
    assert "src/engine.rs:4:     pub fn turbo_run" in outputs[1], outputs[1]
    assert "pub fn turbo_run" in outputs[2], outputs[2]
    assert "## Fast Path" in outputs[3], outputs[3]


@case
def independent_file_edits_share_one_response(lab):
    a, b = lab.wd / "a.txt", lab.wd / "b.txt"
    a.write_text("first\nsecond\n")
    b.write_text("other\n")
    # The first replacement creates a duplicate. Both edits must match the original.
    lab.run([
        [call("edit", path="a.txt", edits=[
            {"oldText": "first", "newText": "second"},
            {"oldText": "second", "newText": "third"},
        ]), call("edit", path="b.txt", edits=[{"oldText": "other", "newText": "done"}]), DONE],
        OK,
    ], GAP_ALL_TOOLS_RESIDENT="1")
    initial, final = lab.bodies
    system = initial["input"][0]["content"][0]["text"]
    assert "Batch known changes" not in system
    tools = {t["name"]: t["description"] for t in initial["tools"]}
    assert "Patch UTF-8" in tools["edit"] and "original lines" in tools["edit"]
    assert "write" in tools and "Use write" in tools["edit"]
    for removed in ("parallel", "same response", "Start independent", "risky", "well-verified",
                    "depends_on for", "ALWAYS pair", "critical-path DAG"):
        assert removed not in " ".join(tools.values()), removed
    subagent = next(t for t in initial["tools"] if t["name"] == "subagent")
    props = subagent["parameters"]["properties"]
    assert "verify" in props and "depends_on" in props["tasks"]["items"]["properties"]
    outputs = [x["output"] for x in final["input"] if x.get("type") == "function_call_output"]
    assert len(outputs) == 2 and "a.txt" in outputs[0] and "b.txt" in outputs[1], outputs
    assert a.read_text() == "second\nthird\n"
    assert b.read_text() == "done\n"


@case
def parallel_bash_wave_executes_concurrently_and_preserves_order(lab):
    t0 = time.monotonic()
    lab.run([
        [
            bash("sleep 0.35 && echo ONE"),
            bash("sleep 0.35 && echo TWO"),
            bash("sleep 0.35 && echo THREE"),
            DONE,
        ],
        OK,
    ])
    elapsed = time.monotonic() - t0
    outputs = [
        x["output"].strip()
        for x in lab.bodies[-1]["input"]
        if x.get("type") == "function_call_output"
    ]
    assert outputs == ["ONE", "TWO", "THREE"], outputs
    # Serial would exceed 1.05s; parallel wave + CLI startup stays well below 0.95s.
    assert elapsed < 0.95, f"expected parallel wave speedup, took {elapsed:.2f}s"


@case
def progressive_skill_discovery_lists_workspace_and_home_skills(lab):
    ws_skill = lab.wd / ".agents/skills/demo-browser"
    ws_skill.mkdir(parents=True)
    (ws_skill / "SKILL.md").write_text(
        "---\nname: demo-browser\ndescription: Fast browser automation helper\n---\nInstructions.\n"
    )
    other = lab.home / ".agents/skills/local-notes"
    other.mkdir(parents=True)
    (other / "SKILL.md").write_text("---\nname: notes\ndescription: Private summary\n---\nNotes helper.")
    lab.run([[call("read", path="~/.agents/skills/local-notes/SKILL.md"), DONE], OK])
    sys_prompt = lab.bodies[0]["input"][0]["content"][0]["text"]
    assert "Skills .agents/skills/<dir>/SKILL.md: demo-browser" in sys_prompt, sys_prompt
    assert "Skills ~/.agents/skills/<dir>/SKILL.md: local-notes (name: notes)" in sys_prompt
    assert "Fast browser automation helper" not in sys_prompt and "Private summary" not in sys_prompt
    assert "Notes helper." not in sys_prompt and "Notes helper." in lab.output()
    assert "Subagent CLI:" not in sys_prompt and "Filesystem access:" not in sys_prompt


@case
def in_process_explore_subagent_routes_to_fast_model_and_blocks_writes(lab):
    lab.env['GAP_RAW_WRITE'] = '0'
    (lab.wd / "a.txt").write_text("ALPHA_VALUE\n")
    (lab.wd / "b.txt").write_text("BETA_VALUE\n")

    def router():
        body = lab.bodies[-1]
        model = body.get("model")
        prompt = str(body["input"])
        tools = sorted(t["name"] for t in body.get("tools", []))
        if model == "gpt-fast-lite":
            assert tools == [
                "glob", "grep", "history_ref", "mcp_search",
                "read", "repo_map", "web_fetch", "web_search",
            ], tools
            assert "parallel" not in body["input"][0]["content"][0]["text"]
            if "inspect a" in prompt:
                if "ALPHA_VALUE" not in prompt and "disabled in this subagent mode" not in prompt:
                    return [call("read", path="a.txt"), call("write", path="hacked.txt", content="nope"), DONE]
                return [text("FOUND_ALPHA"), DONE]
            if "inspect b" in prompt:
                if "BETA_VALUE" not in prompt:
                    return [call("read", path="b.txt"), DONE]
                return [text("FOUND_BETA"), DONE]
        if len(lab.bodies) == 1:
            return [call("subagent", tasks=[
                {"name": "scan-a", "prompt": "inspect a", "mode": "explore"},
                {"name": "scan-b", "prompt": "inspect b", "mode": "explore"},
            ]), DONE]
        return OK

    lab.run([router] * 12, GAP_FAST_MODEL="gpt-fast-lite")
    out = json.loads(lab.output())
    results = {r["name"]: r for r in out["results"]}
    assert results["scan-a"]["model"] == "gpt-fast-lite" and "FOUND_ALPHA" in results["scan-a"]["result"], results
    assert results["scan-b"]["model"] == "gpt-fast-lite" and "FOUND_BETA" in results["scan-b"]["result"], results
    assert not (lab.wd / "hacked.txt").exists(), "explore subagent must not write files"


@case
def in_process_worker_subagent_isolates_writes_in_git_worktree(lab):
    lab.env['GAP_RAW_WRITE'] = '0'
    subprocess.run(["git", "init", "-q"], cwd=lab.wd, check=True)
    subprocess.run(["git", "config", "user.name", "Test"], cwd=lab.wd, check=True)
    subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=lab.wd, check=True)
    (lab.wd / "base.txt").write_text("base\n")
    subprocess.run(["git", "add", "."], cwd=lab.wd, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=lab.wd, check=True)

    def router():
        body = lab.bodies[-1]
        prompt = str(body["input"])
        tools = {t["name"] for t in body.get("tools", [])}
        if "tool_search" not in tools:
            if "Wrote feat.txt" not in prompt:
                return [call("write", path="feat.txt", content="from-worker\n"), DONE]
            if "COMMIT_DONE" not in prompt:
                return [bash("git add feat.txt && git commit -q -m 'add feat' && echo COMMIT_DONE"), DONE]
            return [text("WORKER_DONE"), DONE]
        if len(lab.bodies) == 1:
            return [call("subagent", name="feat-worker", mode="worker", worktree=True,
                         branch="feat/isolated", prompt="implement feat.txt"), DONE]
        return OK

    lab.run([router] * 8)
    out = json.loads(lab.output())
    assert out["status"] == "completed" and "WORKER_DONE" in out["result"], out
    wt = out["worktree"]
    assert wt["branch"] == "feat/isolated" and wt["committed"] is True and wt["dirty"] is False, wt
    # Parent working tree stayed completely untouched.
    assert not (lab.wd / "feat.txt").exists()
    content = subprocess.check_output(
        ["git", "show", "feat/isolated:feat.txt"], cwd=lab.wd, text=True
    )
    assert content == "from-worker\n"
    subprocess.run(["git", "worktree", "remove", "--force", wt["worktree_path"]], cwd=lab.wd, check=True)


@case
def async_subagent_start_wait_auto_merge_context_files_and_evidence(lab):
    lab.env['GAP_RAW_WRITE'] = '0'
    subprocess.run(["git", "init", "-q"], cwd=lab.wd, check=True)
    subprocess.run(["git", "config", "user.name", "Test"], cwd=lab.wd, check=True)
    subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=lab.wd, check=True)
    (lab.wd / "SPEC.md").write_text("# Spec\nImplement helper() returning 7.\n")
    subprocess.run(["git", "add", "."], cwd=lab.wd, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=lab.wd, check=True)

    seen_context_injected = False
    seen_workspace_snapshot = False
    seen_collection = False

    def router():
        nonlocal seen_context_injected, seen_workspace_snapshot, seen_collection
        body = lab.bodies[-1]
        prompt = str(body["input"])
        tools = {t["name"] for t in body.get("tools", [])}
        if "tool_search" not in tools:
            # Worker subagent should receive SPEC.md directly via <context_files> without reading it.
            if "Implement helper() returning 7." in prompt:
                seen_context_injected = True
            if "Wrote helper.py" not in prompt:
                return [call("write", path="helper.py", content="def helper():\n    return 7\n"), DONE]
            return [text("HELPER_DONE"), DONE]

        sys_text = body["input"][0]["content"][0]["text"]
        if "Workspace files" in sys_text and "SPEC.md" in sys_text:
            seen_workspace_snapshot = True
        assert "[delivery]" not in prompt
        if '"collected": 1' in prompt and "HELPER_DONE" in prompt:
            seen_collection = True

        # Turn 1: start async worker + sideband update_plan in same turn.
        if '"status": "started"' not in prompt:
            return [
                call("update_plan", steps=[{"id": "s1", "goal": "build", "status": "in_progress"}]),
                call("subagent", action="start", name="helper-w", mode="worker",
                     worktree=True, auto_merge=True, context_files=["SPEC.md"],
                     prompt="write helper.py per spec"),
                DONE,
            ]
        # Turn 2: wait for async worker (triggers auto_merge + outline extraction).
        if '"collected": 1' not in prompt:
            return [call("subagent", action="wait"), DONE]
        return OK

    lab.run([router] * 12)
    assert seen_workspace_snapshot, "Turn-0 <environment> should list workspace files"
    assert seen_context_injected, "worker should receive SPEC.md via context_files without re-read"
    assert seen_collection, "parent should receive the collected worker result"
    assert (lab.wd / "helper.py").read_text() == "def helper():\n    return 7\n"


@case
def reactive_zero_token_worker_wakeup(lab):
    lab.env['GAP_RAW_WRITE'] = '0'
    subprocess.run(["git", "init", "-q"], cwd=lab.wd, check=True)
    subprocess.run(["git", "config", "user.name", "Test"], cwd=lab.wd, check=True)
    subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=lab.wd, check=True)
    (lab.wd / "base.txt").write_text("ok\n")
    subprocess.run(["git", "add", "."], cwd=lab.wd, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=lab.wd, check=True)

    seen_channel_wakeup = False

    def router():
        nonlocal seen_channel_wakeup
        body = lab.bodies[-1]
        prompt = str(body["input"])
        tools = {t["name"] for t in body.get("tools", [])}
        if "tool_search" not in tools:
            if "Wrote async_mod.py" not in prompt:
                return [call("write", path="async_mod.py", content="VALUE = 99\n"), DONE]
            return [text("ASYNC_WORKER_DONE"), DONE]

        assert "[verify]" not in prompt, prompt
        if "[Channel wakeup]" in prompt and "ASYNC_WORKER_DONE" in prompt:
            seen_channel_wakeup = True
            return [text("ALL_WAKEUP_COMPLETE"), DONE]

        # Step 1: start async worker, then yield with NO tool calls (no explicit wait!)
        # so the harness enters 0-token reactive sleep and auto-wakes on worker completion.
        if '"status": "started"' not in prompt:
            return [
                call("subagent", action="start", name="async-w", mode="worker",
                     worktree=True, auto_merge=True, prompt="write async_mod.py"),
                DONE,
            ]
        return [text("Waiting for background worker..."), DONE]

    lab.run([router] * 12)
    assert seen_channel_wakeup, "harness should 0-token sleep and auto-wake on async worker completion"
    assert (lab.wd / "async_mod.py").read_text() == "VALUE = 99\n"


@case
def critical_path_dag_context_inheritance_and_auto_verify(lab):
    lab.env['GAP_RAW_WRITE'] = '0'
    subprocess.run(["git", "init", "-q"], cwd=lab.wd, check=True)
    subprocess.run(["git", "config", "user.name", "Test"], cwd=lab.wd, check=True)
    subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=lab.wd, check=True)
    (lab.wd / "SPEC.md").write_text("# Spec\nadd(a, b) returns a + b\n")
    (lab.wd / "draft.txt").write_text("COMMITTED_DRAFT\n")
    subprocess.run(["git", "add", "."], cwd=lab.wd, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=lab.wd, check=True)

    seen_auto_inherited_spec = False
    seen_contract = False
    leaked_uncommitted_draft = False
    seen_upstream_outline = False
    seen_verification = False

    def router():
        nonlocal seen_auto_inherited_spec, seen_contract, leaked_uncommitted_draft
        nonlocal seen_upstream_outline, seen_verification
        body = lab.bodies[-1]
        prompt = str(body["input"])
        tools = {t["name"] for t in body.get("tools", [])}

        if "tool_search" not in tools:
            if "implement core.py" in prompt:
                if "add(a, b) returns a + b" in prompt:
                    seen_auto_inherited_spec = True
                if "STRICT_CONTRACT_TOKEN" in prompt:
                    seen_contract = True
                if "UNCOMMITTED_PARENT_DRIFT" in prompt:
                    leaked_uncommitted_draft = True
                if "Wrote core.py" not in prompt:
                    return [call("write", path="core.py", content="def add(a, b):\n    return a + b\n"), DONE]
                return [text("CORE_READY"), DONE]
            if "implement test_core.py" in prompt:
                if "<upstream_artifacts>" in prompt and "def add(a, b):" in prompt:
                    seen_upstream_outline = True
                if "Wrote test_core.py" not in prompt:
                    test_code = (
                        "import unittest\n"
                        "from core import add\n\n"
                        "class T(unittest.TestCase):\n"
                        "    def test_add(self):\n"
                        "        self.assertEqual(add(2, 3), 5)\n"
                    )
                    return [call("write", path="test_core.py", content=test_code), DONE]
                return [text("TESTS_READY"), DONE]

        if '"verification"' in prompt:
            assert "[delivery]" not in prompt
            seen_verification = '"passed": true' in prompt and "python3 -m unittest test_core.py" in prompt
            return [text("DAG_DELIVERED"), DONE]

        # Step 1: parent reads SPEC.md and draft.txt (populating ContextBroker).
        if "COMMITTED_DRAFT" not in prompt:
            return [call("read", path="SPEC.md"), call("read", path="draft.txt"), DONE]
        # Step 2: parent mutates draft.txt without committing (creating worktree drift) and re-reads it.
        if "UNCOMMITTED_PARENT_DRIFT" not in prompt:
            return [call("write", path="draft.txt", content="UNCOMMITTED_PARENT_DRIFT\n"), DONE]
        if "showing 1..1" not in prompt or prompt.count("UNCOMMITTED_PARENT_DRIFT") < 2:
            return [call("read", path="draft.txt"), DONE]
        # Step 3: dispatch 2-stage DAG + shared contract + authorized verify recipe (NO explicit context_files!).
        return [call(
            "subagent",
            mode="worker",
            worktree=True,
            auto_merge=True,
            contract={"rule": "STRICT_CONTRACT_TOKEN"},
            verify={"command": "python3 -m unittest test_core.py"},
            tasks=[
                {"name": "unit-core", "prompt": "implement core.py", "produces": ["core.py"]},
                {"name": "unit-tests", "prompt": "implement test_core.py", "depends_on": ["unit-core"]},
            ],
        ), DONE]

    lab.run([router] * 16)
    assert seen_auto_inherited_spec, "ContextBroker must auto-inherit unchanged parent-read SPEC.md"
    assert seen_contract, "SharedContract must be injected into worker prompt"
    assert not leaked_uncommitted_draft, "ContextBroker must NOT leak drifted uncommitted parent edit into worktree"
    assert seen_upstream_outline, "Downstream DAG unit must receive <upstream_artifacts> outline from merged upstream"
    assert seen_verification, "Parent must receive the auto-verify result directly"
    assert (lab.wd / "core.py").is_file() and (lab.wd / "test_core.py").is_file()


@case
def interactive_bash_under_controlling_tty_never_hangs_on_sigttin(lab):
    import fcntl, os, pty, termios

    master, slave = pty.openpty()

    def attach_tty():
        os.setsid()
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)

    # Run bash -ic inside a gap-harness process that owns a real controlling TTY (like WSL/Linux TUI).
    lab.steps[:] = [[bash("timeout 5 /bin/bash -ic 'echo TTY_DETACHED_OK'"), DONE], OK]
    lab.bodies.clear()
    t0 = time.monotonic()
    proc = subprocess.Popen(
        lab.cmd("--json", "-p", "check tty"),
        cwd=lab.wd,
        stdin=slave,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=lab.env,
        preexec_fn=attach_tty,
    )
    os.close(slave)
    try:
        out, err = proc.communicate(timeout=15)
    finally:
        os.close(master)
    elapsed = time.monotonic() - t0
    assert proc.returncode == 0, (proc.returncode, err.decode(errors="replace")[-500:], out.decode(errors="replace")[-500:])
    assert "TTY_DETACHED_OK" in lab.output(), lab.output()
    assert elapsed < 8.0, f"interactive bash should not stall under controlling TTY, took {elapsed:.2f}s"


@case
def non_worktree_worker_prewarms_file_views_and_reports_edits_to_parent_evidence(lab):
    (lab.wd / "mod.py").write_text("VALUE = 1\n")
    saw_line_edit_without_read = False
    saw_worker_result = False

    def router():
        nonlocal saw_line_edit_without_read, saw_worker_result
        body = lab.bodies[-1]
        prompt = str(body["input"])
        tools = {t["name"] for t in body.get("tools", [])}

        if "tool_search" not in tools:
            # Worker edits inherited mod.py by line range on Turn 1 WITHOUT calling read!
            if "Applied 1 edit" not in prompt:
                return [call("edit", path="mod.py", edits=[{"startLine": 1, "endLine": 1, "newText": "VALUE = 2"}]), DONE]
            saw_line_edit_without_read = True
            return [text("EDITED_DIRECTLY"), DONE]

        if "EDITED_DIRECTLY" in prompt:
            assert "[delivery]" not in prompt
            saw_worker_result = True
            return [text("VERIFIED_EVIDENCE"), DONE]

        if "VALUE = 1" not in prompt:
            return [call("read", path="mod.py"), DONE]
        return [call("subagent", name="direct-w", mode="worker", worktree=False, prompt="update mod.py to VALUE = 2"), DONE]

    lab.run([router] * 10)
    assert saw_line_edit_without_read, "preloaded <context_files> must prewarm child FileViewTracker for Turn-1 line edits"
    assert saw_worker_result, "parent must receive worker output"
    assert (lab.wd / "mod.py").read_text() == "VALUE = 2\n"


@case
def effort_stays_configured_across_success_error_and_delegation(lab):
    worker_efforts = []

    def router():
        body = lab.bodies[-1]
        prompt = str(body["input"])
        tools = {t["name"] for t in body.get("tools", [])}
        effort = (body.get("reasoning") or {}).get("effort")
        if "tool_search" not in tools:
            worker_efforts.append(effort)
            return [text("W_OK"), DONE]
        root_calls = [b for b in lab.bodies if any(t["name"] == "tool_search" for t in b.get("tools", []))]
        idx = len(root_calls) - 1
        if idx == 0:
            return [bash("echo STEP0_OK"), DONE]
        if idx == 1:
            return [bash("exit 1"), DONE]
        if idx == 2:
            return [bash("echo RECOVERED"), DONE]
        if idx == 3:
            return [call("subagent", name="fast-w", mode="worker", prompt="say hi"), DONE]
        return OK

    levels = lab.home / ".gap-harness/model-thinking-levels.json"
    for saved, expected in [(None, None), ("high", "high"), ("medium", "medium"), ("off", None)]:
        if saved:
            levels.write_text(json.dumps({"codex/gpt-6.2-sol": saved}))
        worker_efforts.clear()
        lab.run([router] * 10, sid=f"case-{saved}")
        actual = [(b.get("reasoning") or {}).get("effort") for b in lab.bodies]
        assert actual == [expected] * 6, actual
        assert worker_efforts == [expected], worker_efforts


@case
def grep_body_in_one_lookup(lab):
    (lab.wd / 'engine.rs').write_text('fn answer() {\n    42\n}\n')
    lab.run([
        [call('grep', path='engine.rs', pattern='fn answer', after=2), DONE],
        OK,
    ])
    assert len(lab.bodies) == 2
    assert 'engine.rs:2-     42' in json.dumps(lab.bodies[1]['input'])


@case
def freight_workspace_and_shared_context_reach_first_worker_request(lab):
    (lab.wd / "freight/carriers").mkdir(parents=True)
    (lab.wd / "freight/carriers/a.py").write_text("def quote(): pass\n")
    (lab.wd / "docs").mkdir()
    guide = "docs/HANDBOOK.md"
    (lab.wd / guide).write_text("HANDBOOK_CONTENT\n")
    (lab.wd / "docs/decisions.md").write_text("COMMON_DECISIONS\n")
    lab.run([
        [call("repo_map"), DONE],
        [call("read", path=guide), DONE],
        [call("subagent", context_files=["docs/decisions.md"], tasks=[
            dict(name="auto", prompt="review-auto"),
            dict(name="manual", prompt="review-manual", auto_context=False),
        ]), DONE],
        OK, OK, OK,
    ], prompt="Audit every carrier by docs/HANDBOOK.md", GAP_FAST_MODEL="gpt-fast-lite")
    assert "Top level: docs/, freight/" in str(lab.bodies[1]["input"])
    children = [str(b["input"]) for b in lab.bodies if b.get("model") == "gpt-fast-lite"]
    assert len(children) == 2
    for prompt in children:
        assert str(lab.wd) in prompt and "Top level: docs/, freight/" in prompt
        assert prompt.count("COMMON_DECISIONS") == 1
        assert prompt.count("HANDBOOK_CONTENT") == int("review-auto" in prompt)
