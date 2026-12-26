"""A gap-harness started by another one's bash call."""
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time

from .harness import BINARY, DONE, OK, bash, call, case, text, wait_for


def spent(tokens_in, tokens_out, cached=0):
    return {"type": "response.completed", "response": {"usage": {
        "input_tokens": tokens_in, "output_tokens": tokens_out,
        "input_tokens_details": {"cached_tokens": cached}}}}


def running(pid):
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] != "Z"
    except OSError:
        return False


def last_state(lab, sid):
    rows = [json.loads(line) for line in lab.log(sid).read_text().splitlines()]
    return [r["status"] for r in rows if r["type"] == "run"][-1]


@case
def stopping_the_parent_leaves_nothing_of_the_sub_agent(lab):
    """Also when the innermost command ignores the polite request."""
    child = f"{BINARY} -P codex --session kid{{}} --json -p child | tail -n 1"
    pidfile = lab.wd / "pid"
    stubborn = "trap '' TERM; echo $$ > pid; while :; do sleep .05; done"
    for i, sig in enumerate((signal.SIGINT, signal.SIGTERM, signal.SIGINT)):
        pidfile.unlink(missing_ok=True)
        parent = lab.popen([[bash(child.format(i)), DONE], [bash(stubborn), DONE]], "--json", "-p", "go", sid=f"top{i}")
        wait_for(lambda: pidfile.exists() and pidfile.read_text().strip())
        pid = int(pidfile.read_text())
        parent.send_signal(sig)
        parent.communicate(timeout=10)
        time.sleep(.3)
        left = running(pid)
        if left:
            os.kill(pid, signal.SIGKILL)
        assert not left, f"round {i}: the command outlived both agents"
        # It had time to write down that it was stopped, and can be resumed.
        assert last_state(lab, f"kid{i}") == "interrupted", (i, last_state(lab, f"kid{i}"))


@case
def done_reports_what_the_whole_run_used(lab):
    done = lambda proc: json.loads(proc.stdout.splitlines()[-1])
    proc = lab.run([[bash("true"), spent(1000, 10, 600)], [text(), spent(1200, 20, 1000)]], sid="again")
    assert done(proc)["usage"] == {"requests": 2, "inputTokens": 2200, "outputTokens": 30, "cachedTokens": 1600}
    # A failed run used something too; a turn does not inherit from earlier ones.
    proc = lab.run([[bash("true"), spent(7, 3)], (400, "bad request")], 1, sid="again")
    assert (done(proc)["status"], done(proc)["usage"]["inputTokens"]) == ("failed", 7)
    # The summary of an automatic compaction is paid for as well.
    for _ in range(5):
        lab.run([OK], sid="long")
    proc = lab.run([[text("## Progress\n- SUMMARY"), spent(500, 50)], [text(), spent(100, 5)]], sid="long",
                   GAP_AUTO_COMPACT_TOKENS="1")
    assert '"compaction_usage"' in proc.stdout, proc.stdout
    assert done(proc)["usage"] == {"requests": 2, "inputTokens": 600, "outputTokens": 55, "cachedTokens": 0}


@case
def result_only_emits_a_single_done_event(lab):
    """--json --result-only keeps stdout to one line, errors visible for callers."""
    proc = lab.run([[bash("true"), spent(100, 5)], [text("DONE"), spent(120, 6)]],
                   extra=("--result-only",), sid="only")
    lines = proc.stdout.splitlines()
    assert len(lines) == 1 and json.loads(lines[0])["text"] == "DONE", proc.stdout
    assert json.loads(lines[0])["usage"]["inputTokens"] == 220

    proc = lab.run([(503, "outage")], expected=75, extra=("--result-only",), sid="only-err",
                   GAP_NETWORK_RETRIES="0")
    lines = proc.stdout.splitlines()
    assert len(lines) == 1, proc.stdout
    done = json.loads(lines[0])
    assert done["status"] == "interrupted" and "outage" in done.get("error", ""), done

    proc = lab.run([OK], recover=True, extra=["--result-only"], sid="only-err")
    recovered = json.loads(proc.stdout)
    assert recovered["status"] == "completed" and recovered["text"] == "COMPLETE", recovered
    assert "error" not in recovered


@case
def result_only_checks_mode_and_reports_startup_errors(lab):
    for args in [("--json", "--stay", "-p", "go"), ("--json", "--stay"),
                 ("--json",), ("-p", "go"), ("--json", "--list-models", "-p", "go")]:
        proc = subprocess.run(lab.cmd("--result-only", *args), cwd=lab.wd, env=lab.env,
                              capture_output=True, text=True, timeout=5)
        assert proc.returncode == 2 and not proc.stdout and proc.stderr, proc
    lab.run([OK])
    proc = lab.run([], recover=True, expected=1, extra=["--result-only"])
    verdict = json.loads(proc.stdout)
    assert verdict["type"] == "done" and verdict["status"] == "failed", verdict
    assert verdict["sessionId"] == "case" and "recover" in verdict["error"], verdict
    assert not lab.bodies and verdict["usage"]["requests"] == 0


@case
def the_documented_worktree_recipe_works(lab):
    git = lambda *a: subprocess.check_output(["git", "-c", "user.name=t", "-c", "user.email=t@t", *a], cwd=lab.wd, text=True)
    git("init", "-q", "-b", "main")
    (lab.wd / "shared").write_text("base\n")
    git("add", ".")
    git("commit", "-qm", "base")
    readme = (Path(__file__).resolve().parents[2] / "README.zh-CN.md").read_text()
    recipe = readme.split("## 并行子 Agent")[1].split("```bash\n")[1].split("```")[0]
    cleanup = readme.split("# 检查结果并合并后清理\n")[1].split("```")[0]
    bin_dir = lab.home / "bin"
    bin_dir.mkdir()
    (bin_dir / "gap-harness").write_text(f'#!/bin/sh\nexec "{BINARY}" -P codex "$@"\n')
    (bin_dir / "gap-harness").chmod(0o755)

    def reply():
        """Both agents ask at once; answer each according to its own request."""
        body = json.dumps(lab.request.body, ensure_ascii=False)
        name = "A" if "完成任务 A" in body else "B"
        if "function_call_output" in body:
            return [text(f"finished {name}"), spent(100, 5)]
        return [bash(f"echo {name} > shared && git -c user.name=t -c user.email=t@t commit -qam {name}"), spent(50, 5)]

    lab.steps[:] = [reply] * 4
    env = {**lab.env, "PATH": f"{bin_dir}:{lab.env['PATH']}"}
    out = subprocess.run(["bash", "-c", recipe], cwd=lab.wd, env=env, capture_output=True, text=True, timeout=40)
    results = json.loads(out.stdout or "null")
    assert out.returncode == 0, (out.stdout, out.stderr)
    assert results and [r["status"] for r in results] == ["completed"] * 2, (out.stdout, out.stderr)
    assert sorted(r["usage"]["inputTokens"] for r in results) == [150, 150], results
    assert [r["text"] for r in results] == ["finished A", "finished B"], results
    assert (lab.wd / "shared").read_text() == "base\n" and git("status", "--porcelain") == ""
    assert git("show", "task-a:shared") == "A\n" and git("show", "task-b:shared") == "B\n"
    subprocess.run(["bash", "-ec", cleanup], cwd=lab.wd, env=env, check=True)
    assert git("worktree", "list").count("\n") == 1

    # Exercise the same wait and aggregation logic without recreating the worktrees.
    check = recipe[recipe.index("gap-harness -C"):].split("\n)")[0]
    wrapper = bin_dir / "gap-harness"
    wrapper.write_text("""#!/bin/sh
if [ "$4" = task-a ]; then
    echo '{"type":"done","sessionId":"task-a","status":"completed"}'
    exit 0
fi
printf '%s' "$RESULT"
exit "$CODE"
""")
    good = json.dumps({"type": "done", "sessionId": "task-b", "status": "completed"})
    failed = json.dumps({"type": "done", "sessionId": "task-b", "status": "failed"})
    for code, result in [(75, ""), (0, ""), (0, good + "\n" + good), (0, failed),
                         (75, good), (0, "invalid"), (0, good.replace("task-b", "task-a"))]:
        proc = subprocess.run(["bash", "-c", check], cwd=lab.wd,
                              env={**env, "out": str(lab.home), "RESULT": result, "CODE": str(code)},
                              capture_output=True, text=True, timeout=10)
        assert proc.returncode != 0 and f"task-a=0 task-b={code}" in proc.stderr, proc


def failed_auto_merge_worker(lab, scenario):
    tmp = lab.home / "tmp"
    tmp.mkdir()
    lab.env = {k: v for k, v in lab.env.items() if not k.startswith("GIT_")}
    lab.env.update(TMPDIR=str(tmp), GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)

    def git(*args, cwd=lab.wd):
        return subprocess.check_output(["git", *args], cwd=cwd, env=lab.env, text=True).strip()

    git("init", "-q", "-b", "main")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.com")
    git("commit", "-qm", "base", "--allow-empty")
    base = git("rev-parse", "HEAD")
    worker = dict(name="draft", mode="worker", worktree=True, auto_merge=True,
                  prompt="Write draft.txt")
    if scenario == "dag":
        args = dict(tasks=[worker, dict(name="review", depends_on=["draft"], prompt="Review draft")])
    else:
        args = dict(worker, action="start" if scenario == "async" else "run")

    def reply():
        # The async worker and parent can make their next requests in either order.
        body = lab.request.body
        outputs = [m for m in body["input"] if m.get("type") == "function_call_output"]
        if not any(t["name"] == "subagent" for t in body.get("tools", [])):
            if outputs:
                return 400, "worker failed after writing"
            return [call("write", path="draft.txt", content="unfinished\n"), DONE]
        if not outputs:
            return [call("subagent", **args), DONE]
        if scenario == "async" and len(outputs) == 1:
            return [call("subagent", action="wait"), DONE]
        return OK

    request = "Preserve --batch in the generated draft"
    lab.run([reply] * 8, prompt=request)
    workers = [b for b in lab.bodies if not any(t["name"] == "subagent" for t in b.get("tools", []))]
    assert workers and all(request in str(b["input"]) for b in workers)
    result = json.loads(lab.output())
    if scenario == "async":
        assert result["collected"] == 1, result
        result = result["results"][0]
    elif scenario == "dag":
        result, downstream = result["results"]
        assert downstream["status"] == "skipped", downstream
    assert result["status"] == "failed", result
    wt = result["worktree"]
    assert wt["cleaned_up"] is False and not wt.get("auto_merged"), wt
    retained = Path(wt["worktree_path"])
    assert (retained / "draft.txt").read_text() == "unfinished\n"
    assert git("rev-parse", "HEAD", cwd=retained) == base
    assert git("status", "--porcelain", cwd=retained) == "?? draft.txt"
    assert git("rev-parse", "HEAD") == base and git("status", "--porcelain") == ""
    assert not (lab.wd / "draft.txt").exists()


@case
def failed_sync_worker_retains_uncommitted_output(lab):
    failed_auto_merge_worker(lab, "sync")


@case
def failed_async_worker_retains_uncommitted_output_after_wait(lab):
    failed_auto_merge_worker(lab, "async")


@case
def failed_dag_worker_retains_uncommitted_output_and_skips_dependents(lab):
    failed_auto_merge_worker(lab, "dag")


def child_cli(sid, directory="."):
    return f'"$GAP_HARNESS_EXE" -P codex -C "{directory}" --session {sid} --json --result-only -p child'


@case
def subagent_session_ids_are_exact_and_workspace_local(lab):
    for folder, sid, value in [("work A", "maple-a", "A"),
                               ("work B", "maple-a", "B"),
                               ("work B", "maple", "short")]:
        target = lab.wd / folder
        target.mkdir(exist_ok=True)
        lab.run([[bash(child_cli(sid, folder)), DONE],
                 [bash(f"echo {value} > {value}.txt"), DONE], OK, OK], sid="parent")
        result = json.loads(lab.output())
        assert result["sessionId"] == sid and result["status"] == "completed", result
        assert (target / f"{value}.txt").is_file(), list(target.iterdir())
    assert not (lab.wd / "work A/B.txt").exists()
    assert len(list(lab.home.rglob("maple-a.jsonl"))) == 2


def job_state(lab, sid):
    path = next(lab.home.rglob(f"{sid}.jobs/*/status.json"))
    return json.loads(path.read_text())["status"]


def cancel_stalled(lab, parent):
    try:
        assert lab.stalled.wait(7), "parent did not reach its next request"
        parent.send_signal(signal.SIGINT)
        _, err = parent.communicate(timeout=6)
        assert parent.returncode == 130, err
    finally:
        if parent.poll() is None:
            parent.kill()
            parent.wait()


@case
def linked_job_cancellation_follows_the_turn_not_the_session(lab):
    # A linked job outlives normal completion and cancellation of a *later* turn.
    slow = "for i in {1..200}; do test -f ../finish && exit 0; sleep .05; done"
    try:
        lab.run([[bash(slow, background=True, lifecycle="linked"), DONE], OK])
        first = json.loads(lab.output())
        assert first["lifecycle"] == "linked"
        parent = lab.popen([[call("bg_task", action="start", command=slow), DONE],
                            [call("bg_task", action="start", command=slow, lifecycle="linked"), DONE],
                            ["stall"]], "--json", "-p", "other turn")
        cancel_stalled(lab, parent)
        states = list(lab.home.rglob("case.jobs/*/status.json"))
        assert len(states) == 3
        def status(path):
            return json.loads(path.read_text())["status"]
        wait_for(lambda: any(status(p) == "cancelled" for p in states))
        for path in states:
            linked = json.loads((path.parent / "meta.json").read_text())["lifecycle"] == "linked"
            expected = "cancelled" if linked and path.parent.name != first["id"] else "running"
            assert status(path) == expected, (path, status(path), expected)
    finally:
        (lab.home / "finish").touch()
    wait_for(lambda: sum(status(p) == "completed" for p in states) == 2)


@case
def parent_cancel_reaches_linked_job_of_exited_child(lab):
    parent = lab.popen([[bash(child_cli("kid")), DONE],
                        [call("bg_task", action="start", command="sleep 8; echo late >late",
                              lifecycle="linked"), DONE], OK, ["stall"]], "--json", "-p", "start")
    cancel_stalled(lab, parent)
    wait_for(lambda: job_state(lab, "kid") == "cancelled", seconds=5)
    assert last_state(lab, "kid") == "completed"


@case
def linked_job_survives_parent_crash_and_follows_recovery_cancel(lab):
    parent = lab.popen([[call("bg_task", action="start", command="sleep 12",
                              lifecycle="linked"), DONE], ["stall"]], "--json", "-p", "start")
    assert lab.stalled.wait(6)
    parent.kill()
    parent.wait()
    assert job_state(lab, "case") == "running"
    resumed = lab.popen([["stall"]], "--json", "--recover")
    cancel_stalled(lab, resumed)
    wait_for(lambda: job_state(lab, "case") == "cancelled", seconds=5)


@case
def linked_background_subagent_stops_with_parent(lab):
    # Avoid assuming which process sends the next request first.
    def reply():
        if "child" in [p.get("text") for m in lab.request.body["input"] if m.get("role") == "user"
                       for p in m["content"]]:
            return [bash("echo $$ >pid; sleep 10"), DONE]
        return ["stall"]
    parent = lab.popen([[call("bg_task", action="start", command=child_cli("kid"),
                              lifecycle="linked"), DONE], reply, reply], "--json", "-p", "start")
    wait_for(lambda: (lab.wd / "pid").exists() and (lab.wd / "pid").read_text().strip())
    pid = int((lab.wd / "pid").read_text())
    cancel_stalled(lab, parent)
    wait_for(lambda: job_state(lab, "case") == "cancelled", seconds=5)
    assert not running(pid), "subagent's foreground command survived cancellation"


@case
def detached_subagent_still_owns_its_linked_jobs(lab):
    # The detached boundary stops turn cancellation. Cancelling the job itself
    # must still reach its linked worker, even after the subagent has exited.
    def reply():
        if any(p.get("text") == "child" for m in lab.request.body["input"]
               if m.get("role") == "user" for p in m["content"]):
            if any(m.get("type") == "function_call_output" for m in lab.request.body["input"]):
                return OK
            return [call("bg_task", action="start", command="sleep 15", lifecycle="linked"), DONE]
        return ["stall"]

    parent = lab.popen([[bash(child_cli("kid") + " && touch ready && sleep 15", background=True), DONE],
                        reply, reply, reply], "--json", "-p", "start")
    try:
        wait_for(lambda: (lab.wd / "ready").exists())
        cancel_stalled(lab, parent)
        assert job_state(lab, "kid") == job_state(lab, "case") == "running"
        job_id = next(lab.home.rglob("case.jobs/*/status.json")).parent.name
        lab.run([[call("bg_task", action="cancel", id=job_id), DONE], OK])
        wait_for(lambda: job_state(lab, "kid") == "cancelled", seconds=5)
        assert job_state(lab, "case") == "cancelled"
    finally:
        if parent.poll() is None:
            parent.kill()
            parent.wait()


@case
def resilience_lab_isolates_parent_harness_env(lab):
    saved = {k: os.environ.get(k) for k in ("GAP_PARENT_SESSION", "GAP_MAX_TURN_TOOL_CALLS", "GAP_HARNESS_EXE")}
    try:
        os.environ["GAP_PARENT_SESSION"] = "/tmp/nonexistent/.gap-harness/sessions/x/parent.jsonl"
        os.environ["GAP_MAX_TURN_TOOL_CALLS"] = "1"
        os.environ["GAP_HARNESS_EXE"] = "/wrong/path"
        with tempfile.TemporaryDirectory(prefix="gap-iso-") as tmp:
            child_lab = type(lab)(tmp)
            try:
                for key in ("GAP_PARENT_SESSION", "GAP_MAX_TURN_TOOL_CALLS", "GAP_HARNESS_EXE"):
                    assert key not in child_lab.env, (key, child_lab.env.get(key))
            finally:
                child_lab.server.shutdown()
    finally:
        for k, v in saved.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v


@case
def scoped_constraints_reach_only_the_matching_agent(lab):
    prompt = ("@constraint session all style GLOBAL_STYLE\n"
              "@constraint turn all style TEMP_STYLE\n"
              "@constraint session worker style WORKER_STYLE\n"
              "@constraint turn root style ROOT_STYLE\n"
              "@constraint session explore extra EXPLORE_ONLY\n"
              "Delegate review and implementation.")
    for mode, expected in [("worker", "WORKER_STYLE"), ("explore", "TEMP_STYLE")]:
        lab.run([[call("subagent", mode=mode, prompt="Inspect this project"), DONE], OK, OK],
                sid=f"scope-{mode}", prompt=prompt)
        assert len(lab.bodies) == 3, len(lab.bodies)
        for i, body in enumerate(lab.bodies):
            data = str(body["input"])
            assert "@constraint" not in data
            assert ("EXPLORE_ONLY" in data) == (i == 1 and mode == "explore")
            styles = [s for s in ("GLOBAL_STYLE", "TEMP_STYLE", "WORKER_STYLE", "ROOT_STYLE") if s in data]
            assert styles == [expected if i == 1 else "ROOT_STYLE"], (mode, i, styles)
