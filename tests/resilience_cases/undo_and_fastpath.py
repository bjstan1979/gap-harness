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
        [call("write", path="cfg.txt", content="v1\n"), DONE],
        [call("edit", path="cfg.txt", edits=[{"oldText": "v1", "newText": "v2"}]), DONE],
        [call("undo", action="list"), DONE],
        [call("undo", action="undo", path="cfg.txt", steps=1), DONE],
        OK,
    ])
    assert target.read_text() == "v1\n", target.read_text()
    # External bash modification is guarded unless force=True.
    lab.run([
        [call("write", path="cfg.txt", content="v3\n"), DONE],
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
    ])
    initial, final = lab.bodies
    system = initial["input"][0]["content"][0]["text"]
    assert "Batch known changes" in system
    tools = {t["name"]: t["description"] for t in initial["tools"]}
    assert "Batch non-overlapping changes" in tools["edit"] and "original content" in tools["edit"]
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
    (lab.wd / "a.txt").write_text("ALPHA_VALUE\n")
    (lab.wd / "b.txt").write_text("BETA_VALUE\n")

    def router():
        body = lab.bodies[-1]
        model = body.get("model")
        prompt = str(body["input"])
        tools = sorted(t["name"] for t in body.get("tools", []))
        if model == "gpt-fast-lite":
            assert tools == ["glob", "grep", "history_ref", "read"], tools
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
        if "subagent" not in tools:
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
    subprocess.run(["git", "init", "-q"], cwd=lab.wd, check=True)
    subprocess.run(["git", "config", "user.name", "Test"], cwd=lab.wd, check=True)
    subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=lab.wd, check=True)
    (lab.wd / "SPEC.md").write_text("# Spec\nImplement helper() returning 7.\n")
    subprocess.run(["git", "add", "."], cwd=lab.wd, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=lab.wd, check=True)

    seen_context_injected = False
    seen_workspace_snapshot = False
    seen_evidence_channel = False

    def router():
        nonlocal seen_context_injected, seen_workspace_snapshot, seen_evidence_channel
        body = lab.bodies[-1]
        prompt = str(body["input"])
        tools = {t["name"] for t in body.get("tools", [])}
        if "subagent" not in tools:
            # Worker subagent should receive SPEC.md directly via <context_files> without reading it.
            if "Implement helper() returning 7." in prompt:
                seen_context_injected = True
            if "Wrote helper.py" not in prompt:
                return [call("write", path="helper.py", content="def helper():\n    return 7\n"), DONE]
            return [text("HELPER_DONE"), DONE]

        sys_text = body["input"][0]["content"][0]["text"]
        if "Workspace files" in sys_text and "SPEC.md" in sys_text:
            seen_workspace_snapshot = True
        if "<channels>" in prompt and "[evidence]" in prompt and "modified file" in prompt:
            seen_evidence_channel = True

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
    assert seen_evidence_channel, "parent should receive Tier-1 <channels> [evidence] for auto-merged file"
    assert (lab.wd / "helper.py").read_text() == "def helper():\n    return 7\n"


@case
def reactive_zero_token_worker_wakeup_and_shadow_syntax_verify(lab):
    subprocess.run(["git", "init", "-q"], cwd=lab.wd, check=True)
    subprocess.run(["git", "config", "user.name", "Test"], cwd=lab.wd, check=True)
    subprocess.run(["git", "config", "user.email", "t@example.com"], cwd=lab.wd, check=True)
    (lab.wd / "base.txt").write_text("ok\n")
    subprocess.run(["git", "add", "."], cwd=lab.wd, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=lab.wd, check=True)

    seen_verify_alert = False
    seen_channel_wakeup = False

    def router():
        nonlocal seen_verify_alert, seen_channel_wakeup
        body = lab.bodies[-1]
        prompt = str(body["input"])
        tools = {t["name"] for t in body.get("tools", [])}
        if "subagent" not in tools:
            if "Wrote async_mod.py" not in prompt:
                return [call("write", path="async_mod.py", content="VALUE = 99\n"), DONE]
            return [text("ASYNC_WORKER_DONE"), DONE]

        if "[verify] syntax issue in broken.json:" in prompt:
            seen_verify_alert = True
        if "[Channel wakeup]" in prompt and "ASYNC_WORKER_DONE" in prompt:
            seen_channel_wakeup = True
            return [text("ALL_WAKEUP_COMPLETE"), DONE]

        # Step 1: write a syntactically broken JSON file + start async worker.
        if '"status": "started"' not in prompt:
            return [
                call("write", path="broken.json", content='{"x": 1,}'),
                call("subagent", action="start", name="async-w", mode="worker",
                     worktree=True, auto_merge=True, prompt="write async_mod.py"),
                DONE,
            ]
        # Step 2: fix broken.json, then yield with NO tool calls (no explicit wait!)
        # so the harness enters 0-token reactive sleep and auto-wakes on worker completion.
        if "Wrote broken.json (8 bytes" not in prompt:
            time.sleep(0.08)  # let background JSON shadow probe publish its [verify] alert
            return [call("write", path="broken.json", content='{"x": 1}'), DONE]
        return [text("Waiting for background worker..."), DONE]

    lab.run([router] * 12)
    assert seen_verify_alert, "background shadow verifier should flag broken.json in <channels>"
    assert seen_channel_wakeup, "harness should 0-token sleep and auto-wake on async worker completion"
    assert (lab.wd / "async_mod.py").read_text() == "VALUE = 99\n"
    assert (lab.wd / "broken.json").read_text() == '{"x": 1}'


@case
def critical_path_dag_context_inheritance_and_auto_verify(lab):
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
    seen_delivery_snapshot = False
    seen_gap_review_check = False

    def router():
        nonlocal seen_auto_inherited_spec, seen_contract, leaked_uncommitted_draft
        nonlocal seen_upstream_outline, seen_delivery_snapshot, seen_gap_review_check
        body = lab.bodies[-1]
        prompt = str(body["input"])
        tools = {t["name"] for t in body.get("tools", [])}

        if "subagent" not in tools:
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

        if "[delivery]" in prompt and "current passing check" in prompt:
            assert "before delivery" not in prompt
            seen_delivery_snapshot = True
        if "python3 -m unittest test_core.py" in prompt and "## Observable Evidence" in prompt and "passed" in prompt.lower():
            seen_gap_review_check = True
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
        if '"verification"' not in prompt:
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
        # Step 4: invoke gap_review and verify GAP EvidenceTracker ingested the auto-verify result.
        return [call("gap_review"), DONE]

    lab.run([router] * 16)
    assert seen_auto_inherited_spec, "ContextBroker must auto-inherit unchanged parent-read SPEC.md"
    assert seen_contract, "SharedContract must be injected into worker prompt"
    assert not leaked_uncommitted_draft, "ContextBroker must NOT leak drifted uncommitted parent edit into worktree"
    assert seen_upstream_outline, "Downstream DAG unit must receive <upstream_artifacts> outline from merged upstream"
    assert seen_delivery_snapshot, "Parent must receive [delivery] snapshot after DAG + auto-verify settle"
    assert seen_gap_review_check, "GAP gap_review must observe the auto-verified unittest run as PASSED"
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
    saw_parent_evidence_tracking = False

    def router():
        nonlocal saw_line_edit_without_read, saw_parent_evidence_tracking
        body = lab.bodies[-1]
        prompt = str(body["input"])
        tools = {t["name"] for t in body.get("tools", [])}

        if "subagent" not in tools:
            # Worker edits inherited mod.py by line range on Turn 1 WITHOUT calling read!
            if "Applied 1 edit" not in prompt:
                return [call("edit", path="mod.py", edits=[{"startLine": 1, "endLine": 1, "newText": "VALUE = 2"}]), DONE]
            saw_line_edit_without_read = True
            return [text("EDITED_DIRECTLY"), DONE]

        if "mod.py" in prompt and "## Observable Evidence" in prompt:
            saw_parent_evidence_tracking = True
            return [text("VERIFIED_EVIDENCE"), DONE]

        if "VALUE = 1" not in prompt:
            return [call("read", path="mod.py"), DONE]
        if "EDITED_DIRECTLY" not in prompt:
            return [call("subagent", name="direct-w", mode="worker", worktree=False, prompt="update mod.py to VALUE = 2"), DONE]
        return [call("gap_review"), DONE]

    lab.run([router] * 10)
    assert saw_line_edit_without_read, "preloaded <context_files> must prewarm child FileViewTracker for Turn-1 line edits"
    assert saw_parent_evidence_tracking, "parent GAP EvidenceTracker must record files edited by non-worktree worker subagents"
    assert (lab.wd / "mod.py").read_text() == "VALUE = 2\n"


@case
def default_adaptive_effort_downgrades_clean_steps_and_respects_explicit_off(lab):
    # 1. With /effort unset (default): Step 0 omits reasoning (server default),
    # clean Step 1 drops to "low", Step 2 after a bash error escalates back to
    # unset (server default), and spawned worker runs clean steps at "low".
    worker_efforts = []

    def router():
        body = lab.bodies[-1]
        prompt = str(body["input"])
        tools = {t["name"] for t in body.get("tools", [])}
        effort = (body.get("reasoning") or {}).get("effort")
        if "subagent" not in tools:
            worker_efforts.append(effort)
            return [text("W_OK"), DONE]
        root_calls = [b for b in lab.bodies if any(t["name"] == "subagent" for t in b.get("tools", []))]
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

    lab.run([router] * 10)
    root_efforts = [
        (b.get("reasoning") or {}).get("effort")
        for b in lab.bodies
        if any(t["name"] == "subagent" for t in b.get("tools", []))
    ]
    assert root_efforts[0] is None, f"Step 0 unset should keep server default: {root_efforts}"
    assert root_efforts[1] == "low", f"Clean Step 1 should auto-drop to low: {root_efforts}"
    assert root_efforts[2] is None, f"Error Step 2 should escalate back to server default: {root_efforts}"
    assert worker_efforts == ["low"], f"Default worker clean step should run at low: {worker_efforts}"

    # 2. With explicit /effort off saved: ALL root and worker steps must omit reasoning.
    levels = lab.home / ".gap-harness/model-thinking-levels.json"
    levels.write_text(json.dumps({"codex/gpt-6.2-sol": "off"}))
    worker_efforts.clear()
    lab.run([router] * 10, sid="case-off")
    off_efforts = [(b.get("reasoning") or {}).get("effort") for b in lab.bodies]
    assert all(e is None for e in off_efforts), f"Explicit /effort off must omit reasoning everywhere: {off_efforts}"
