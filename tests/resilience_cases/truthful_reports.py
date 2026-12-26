"""What the harness reports to the model, to a parent process and to an editor
must match what happened, also when a model or a gateway behaves oddly."""
import json
import os
import subprocess
import threading
import time

from .harness import BINARY, DONE, OK, bash, call, case, text, wait_for
from .network_and_recovery import CB_OK, expire_codebuddy


def events(proc, kind):
    rows = [json.loads(line) for line in proc.stdout.splitlines()]
    return [row for row in rows if row["type"] == kind]


def cb_call(name, arguments):
    return {"choices": [{"delta": {"tool_calls": [
        {"index": 0, "id": "call_1", "function": {"name": name, "arguments": arguments}}]}}]}


def cb_end(reason, **extra):
    return {"choices": [{"delta": {}, "finish_reason": reason}], **extra}


# --- Odd but usable responses -------------------------------------------------

@case
def a_call_without_arguments_is_a_call(lab):
    bare = call("gap_review")
    bare["item"]["arguments"] = ""
    lab.run([[bare, DONE], OK])
    assert "Observable Evidence" in lab.output()
    lab.run([[cb_call("gap_review", ""), cb_end("tool_calls")], CB_OK], provider="codebuddy", sid="cb")


@case
def tool_calls_that_end_with_stop_still_run(lab):
    lab.run([[cb_call("bash", '{"command":"echo hi > made"}'), cb_end("stop")], CB_OK], provider="codebuddy")
    assert (lab.wd / "made").exists()


@case
def announced_but_missing_tool_call_is_corrected(lab):
    lab.run([[cb_end("tool_calls")], CB_OK], provider="codebuddy", GAP_NETWORK_RETRIES="2")
    assert "contained none" in str(lab.bodies[-1]["messages"][-1])


@case
def running_usage_totals_are_counted_once(lab):
    def total(n):
        return {"usage": {"prompt_tokens": 10, "completion_tokens": n}}
    chunk = {"choices": [{"delta": {"content": "x"}}]}
    proc = lab.run([[{**chunk, **total(10)}, {**chunk, **total(20)}, cb_end("stop", **total(30))]],
                   provider="codebuddy")
    assert [e["outputTokens"] for e in events(proc, "usage")] == [30]


@case
def login_outage_after_a_refused_token_is_retried(lab):
    expire_codebuddy(lab, 3_600_000)
    good = json.dumps({"code": 0, "data": {"accessToken": "h.e30.new", "refreshToken": "R1", "expiresIn": 3600}})
    replies = [(503, "down"), (200, good)]
    lab.on_refresh = lambda auth: replies.pop(0)
    lab.run([(401, "expired"), (401, "expired"), CB_OK], provider="codebuddy", GAP_NETWORK_RETRIES="3")


@case
def compaction_survives_a_gateway_without_output_limits(lab):
    big = [bash("head -c 9000 /dev/zero | tr '\\0' x"), DONE]
    summary = [text("## Key Decisions\n- KEEP-THIS"), DONE]
    refusal = (400, '{"detail":"Unsupported parameter: max_output_tokens"}')
    lab.run([big] * 4 + [refusal, summary, OK], GAP_AUTO_COMPACT_TOKENS="9000")
    assert lab.bodies[-3].get("max_output_tokens", 0) >= 16384 and "max_output_tokens" not in lab.bodies[-2]
    assert "KEEP-THIS" in str(lab.bodies[-1]["input"])


# --- Evidence -----------------------------------------------------------------

@case
def a_repeated_command_that_works_settles_its_error(lab):
    command = "ls flag | cat && test -e flag"

    def repaired():
        (lab.wd / "flag").write_text("1")
        return [bash(command), DONE]

    lab.run([[bash(command), DONE], [bash("no_such_tool --version"), DONE], repaired, [call("gap_review"), DONE], OK])
    seen = lab.output()
    assert "successful retry: 1" in seen and "bash: no_such_tool" in seen, seen


@case
def a_chain_of_checks_counts_when_all_of_it_ran(lab):
    (lab.wd / "test_a.sh").write_text("exit 0\n")
    lab.run([[bash("bash test_a.sh && bash test_a.sh"), DONE], [bash("bash test_a.sh && exit 0 && false"), DONE],
             [call("gap_review"), DONE], OK])
    seen = lab.output()
    assert "Current · passed · bash test_a.sh && bash test_a.sh" in seen, seen
    assert "Current · unknown · bash test_a.sh [compound]" in seen, seen


@case
def references_in_a_reduced_request_lead_somewhere(lab):
    lab.run([[call("write", path="f", content="x" * 9000), DONE], (400, "context_length_exceeded"), OK])
    cut = next(json.loads(x["arguments"]) for x in lab.bodies[-1]["input"] if x.get("type") == "function_call")
    assert cut["_truncated"]
    lab.run([[call("history_ref", entryId=cut["entryId"], toolCallId=cut["toolCallId"]), DONE], OK], prompt="again")
    assert "x" * 5000 in lab.output()


@case
def listed_programs_can_be_run(lab):
    tools = lab.home / ".npm-global/bin"
    tools.mkdir(parents=True)
    for name, mode in [("gh", 0o755), ("jq", 0o644)]:
        (tools / name).write_text("#!/bin/sh\necho FAKE\n")
        (tools / name).chmod(mode)
    empty = lab.home / "bin"
    empty.mkdir()
    for name in ["bash", "git"]:
        (empty / name).symlink_to(f"/usr/bin/{name}")
    lab.run([[bash("gh"), DONE], OK], PATH=str(empty))
    listed = next(line for line in lab.bodies[0]["input"][0]["content"][0]["text"].splitlines()
                  if line.startswith("CLIs:"))
    assert "gh" in listed and "jq" not in listed, listed
    assert "FAKE" in lab.output(), lab.output()


@case
def mcporter_is_advertised_only_when_runnable(lab):
    tools = lab.home / ".npm-global/bin"
    tools.mkdir(parents=True)
    (tools / "bash").symlink_to("/usr/bin/bash")
    cli = tools / "mcporter"
    cli.write_text("#!/bin/sh\necho \"$@\" >> invocations\n")
    lab.run([OK], PATH=str(tools))
    assert "MCP:" not in str(lab.bodies[0])
    cli.chmod(0o755)
    lab.run([[bash("mcporter call demo.echo msg=hello"), DONE], OK],
            sid="with-mcp", PATH=str(tools))
    prompt = lab.bodies[0]["input"][0]["content"][0]["text"]
    assert "mcporter config list" in prompt and "mcporter list <server> --schema" in prompt
    assert len(lab.bodies[0]["tools"]) == 13
    assert (lab.wd / "invocations").read_text().splitlines() == ["call demo.echo msg=hello"]


# --- Stopping means stopped ---------------------------------------------------

STUBBORN = "(trap '' TERM; exec >/dev/null 2>&1; sleep 4; echo LATE > late); true"


@case
def timeout_leaves_nothing_running(lab):
    lab.run([[bash(STUBBORN, timeout=1), DONE], OK])
    assert "was killed" in lab.output()
    time.sleep(4)
    assert not (lab.wd / "late").exists()


@case
def cancelled_job_leaves_nothing_running(lab):
    def cancel():
        time.sleep(.5)
        return [call("bg_task", action="cancel", id=json.loads(lab.output())["id"]), DONE]
    lab.run([[call("bg_task", action="start", command=STUBBORN), DONE], cancel, OK])
    assert json.loads(lab.output())["status"] == "cancelled", lab.output()
    time.sleep(4)
    assert not (lab.wd / "late").exists()


# --- Verdicts for a parent process --------------------------------------------

@case
def exit_code_says_whether_the_answer_was_cut_short(lab):
    spent = {"type": "response.completed", "response": {"usage": {"input_tokens": 1000, "output_tokens": 500}}}
    lab.run([[call("gap_review"), DONE], [text("full report"), spent]], 0, PI_GAP_REVIEW_OUTPUT_TOKENS="300")
    lab.run([[bash("true"), DONE], OK], 3, sid="capped", GAP_MAX_TURN_TOOL_CALLS="1")


@case
def done_event_carries_the_answer_with_and_without_a_retry(lab):
    look = [text("Let me look."), bash("true"), DONE]
    final = [text("FINAL"), DONE]
    for sid, plan in [("plain", [look, final]), ("retried", [look, [text("FIN")], final])]:
        proc = lab.run(plan, sid=sid, GAP_NETWORK_RETRIES="2")
        assert events(proc, "done")[0]["text"] == "FINAL", (sid, proc.stdout)


@case
def waiting_for_an_alarm_is_not_a_stall(lab):
    lab.steps[:] = [[call("schedule", action="set", message="RING", **{"in": "6s"}), DONE], OK, OK]
    proc = subprocess.run(lab.cmd("--supervise", "--stay", "-p", "go"), cwd=lab.wd, capture_output=True, text=True,
                          env={**lab.env, "GAP_SUPERVISE_STALL_SECS": "2"}, timeout=40)
    assert proc.returncode == 0 and "stalled" not in proc.stderr, proc.stderr
    assert "RING" in str(lab.bodies[-1]["input"])


@case
def a_hung_turn_is_still_noticed(lab):
    lab.steps[:] = [[bash("sleep 30"), DONE], OK]
    proc = subprocess.run(lab.cmd("--supervise", "-p", "go"), cwd=lab.wd, capture_output=True, text=True,
                          env={**lab.env, "GAP_SUPERVISE_STALL_SECS": "2"}, timeout=25)
    assert proc.returncode == 0 and "stalled" in proc.stderr, proc.stderr


@case
def conversations_are_readable_by_their_owner_only(lab):
    lab.run([OK])
    log = lab.log()
    assert os.stat(log).st_mode & 0o077 == 0
    root = lab.home / ".gap-harness/sessions"
    root.chmod(0o755)  # As left by an earlier version.
    lab.run([OK], prompt="again")
    assert os.stat(root).st_mode & 0o077 == 0


# --- ACP ----------------------------------------------------------------------

class Acp:
    def __init__(self, lab):
        self.lab, self.next, self.updates = lab, 0, []
        self.proc = subprocess.Popen([str(BINARY), "-P", "codex", "-m", "gpt-6.2-sol", "--acp"], cwd=lab.wd, env=lab.env,
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)

    def __enter__(self):
        self.sid = self.ask("session/new", cwd=str(self.lab.wd))["result"]["sessionId"]
        return self

    def __exit__(self, *_):
        self.proc.kill()
        self.proc.communicate()

    def send(self, method, **params):
        self.next += 1
        self.proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params}) + "\n")
        self.proc.stdin.flush()
        return self.next

    def reply(self, number):
        for line in self.proc.stdout:
            message = json.loads(line)
            if message.get("id") == number:
                return message
            self.updates.append(message["params"]["update"])
        raise AssertionError("server went away")

    def ask(self, method, **params):
        return self.reply(self.send(method, **params))

    def prompt(self, words):
        return self.send("session/prompt", sessionId=self.sid, prompt=[{"type": "text", "text": words}])


@case
def acp_uses_the_saved_effort_and_passes_whole_arguments(lab):
    (lab.home / ".gap-harness").mkdir(exist_ok=True)
    (lab.home / ".gap-harness/model-thinking-levels.json").write_text('{"codex/gpt-6.2-sol":"high"}')
    lab.steps[:] = [[bash("echo " + "z" * 300), DONE], OK]
    with Acp(lab) as acp:
        acp.reply(acp.prompt("hi"))
        assert lab.bodies[0]["reasoning"]["effort"] == "high"
        started = [u for u in acp.updates if u["sessionUpdate"] == "tool_call"][0]
        assert started["rawInput"]["command"] == "echo " + "z" * 300


@case
def acp_running_turn_stays_cancellable(lab):
    lab.steps[:] = [[bash("echo up > up; sleep 9"), DONE], OK]
    with Acp(lab) as acp:
        turn = acp.prompt("hi")
        wait_for((lab.wd / "up").exists)
        assert "running" in acp.ask("session/load", sessionId=acp.sid, cwd=str(lab.wd))["error"]["message"]
        asked = time.time()
        acp.send("session/cancel", sessionId=acp.sid)
        assert acp.reply(turn)["result"]["stopReason"] == "cancelled" and time.time() - asked < 4
        # Idle again, it can be loaded and used.
        lab.steps[:] = [OK]
        assert "result" in acp.ask("session/load", sessionId=acp.sid, cwd=str(lab.wd))
        assert acp.reply(acp.prompt("go on"))["result"]["stopReason"] == "end_turn"


@case
def acp_compact_is_cancellable_and_load_skips_harness_notes(lab):
    started, release = threading.Event(), threading.Event()

    def slow_compact():
        started.set()
        release.wait(10)
        return [text("## Summary\n- late"), DONE]

    lab.steps[:] = [
        [bash("echo 1 > a"), DONE],
        OK, OK, OK, OK, OK,
        slow_compact,
    ]
    with Acp(lab) as acp:
        assert acp.reply(acp.prompt("first"))["result"]["stopReason"] == "end_turn"
        for msg in ("two", "three", "four", "five"):
            assert acp.reply(acp.prompt(msg))["result"]["stopReason"] == "end_turn"

        # /compact-model must not be treated as /compact cancellation.
        acp.updates.clear()
        assert acp.reply(acp.prompt("/compact-model status"))["result"]["stopReason"] == "end_turn"
        reply_text = "".join(
            u.get("content", {}).get("text", "")
            for u in acp.updates
            if u.get("sessionUpdate") == "agent_message_chunk"
        )
        assert "active model" in reply_text, reply_text

        # Reloading must not replay harness rollback notes as user messages.
        acp.updates.clear()
        assert "result" in acp.ask("session/load", sessionId=acp.sid, cwd=str(lab.wd))
        replayed_users = [
            u["content"]["text"]
            for u in acp.updates
            if u.get("sessionUpdate") == "user_message_chunk"
        ]
        assert "first" in replayed_users and "five" in replayed_users, replayed_users
        assert not any("checkpoint rollback completed" in t for t in replayed_users), replayed_users

        # /compact calls the model and can be cancelled in flight.
        turn = acp.prompt("/compact")
        assert started.wait(5), "compaction request did not start"
        asked = time.time()
        try:
            acp.send("session/cancel", sessionId=acp.sid)
            assert acp.reply(turn)["result"]["stopReason"] == "cancelled" and time.time() - asked < 4
        finally:
            release.set()


@case
def acp_effort_command_updates_session_and_persists(lab):
    def run_slash(acp, cmd):
        acp.updates.clear()
        assert acp.reply(acp.prompt(cmd))["result"]["stopReason"] == "end_turn"
        return "".join(
            u.get("content", {}).get("text", "")
            for u in acp.updates
            if u.get("sessionUpdate") == "agent_message_chunk"
        )

    lab.steps[:] = [OK, OK, OK, OK]
    with Acp(lab) as acp:
        # 1. available_commands_update advertises /effort and /effort status does not call model.
        status_text = run_slash(acp, "/effort status")
        avail = [u["availableCommands"] for u in acp.updates if u.get("sessionUpdate") == "available_commands_update"]
        assert avail and any(c.get("name") == "effort" for c in avail[0]), avail
        assert "codex/gpt-6.2-sol: default" in status_text, status_text
        assert not lab.bodies

        # 2. /effort high applies immediately and persists.
        out = run_slash(acp, "/effort high")
        assert "set to high" in out, out
        assert acp.reply(acp.prompt("turn1"))["result"]["stopReason"] == "end_turn"
        assert lab.bodies[-1]["reasoning"]["effort"] == "high"
        saved = json.loads((lab.home / ".gap-harness/model-thinking-levels.json").read_text())
        assert saved["codex/gpt-6.2-sol"] == "high"

        # 3. /effort minimal clamps to low on gpt-6.2-sol.
        out = run_slash(acp, "/effort minimal")
        assert "set to low (clamped from minimal)" in out, out
        assert acp.reply(acp.prompt("turn2"))["result"]["stopReason"] == "end_turn"
        assert lab.bodies[-1]["reasoning"]["effort"] == "low"

        # 4. /effort off omits reasoning on Codex.
        out = run_slash(acp, "/effort off")
        assert "set to off" in out, out
        assert acp.reply(acp.prompt("turn3"))["result"]["stopReason"] == "end_turn"
        assert "reasoning" not in lab.bodies[-1], lab.bodies[-1]

        # 5. Cross-model override persists without changing active session effort.
        out = run_slash(acp, "/effort codebuddy/hy4flash-free medium")
        assert "codebuddy/hy4flash-free set to medium" in out, out
        status_text = run_slash(acp, "/effort")
        assert "codex/gpt-6.2-sol: off" in status_text and "codebuddy/hy4flash-free=medium" in status_text, status_text

        # 6. /effort default clears active model override; invalid usage never calls the model.
        out = run_slash(acp, "/effort default")
        assert "Cleared saved thinking effort" in out, out
        bad = run_slash(acp, "/effort bogus")
        assert "Usage: /effort" in bad, bad
        assert len(lab.bodies) == 3
        assert acp.reply(acp.prompt("turn4"))["result"]["stopReason"] == "end_turn"
        assert "reasoning" not in lab.bodies[-1], lab.bodies[-1]
        saved = json.loads((lab.home / ".gap-harness/model-thinking-levels.json").read_text())
        assert "codex/gpt-6.2-sol" not in saved and saved["codebuddy/hy4flash-free"] == "medium"


@case
def acp_user_constraints_are_scoped_and_survive_compaction_and_restart(lab):
    header = "[Active user constraints]"
    values = ("中文", "English", "root-specific", "all-turn", "worker-old",
              "worker-latest", "worker-session", "explore-specific")

    def user_messages(body):
        return ["".join(part.get("text", "") for part in item["content"])
                for item in body["input"] if item.get("role") == "user"]

    def check(body, expected):
        assert "@constraint " not in json.dumps(body, ensure_ascii=False), body
        active = [msg for msg in user_messages(body) if header in msg]
        if expected is None:
            assert not active, active
        else:
            assert len(active) == 1 and "lang" in active[0], active
            assert [value for value in values if value in active[0]] == [expected], active

    def prompt(acp, words, steps):
        start = len(lab.bodies)
        lab.steps[:] = steps
        reply = acp.reply(acp.prompt(words))
        assert reply.get("result", {}).get("stopReason") == "end_turn", reply
        assert not lab.steps, lab.steps
        return lab.bodies[start:]

    def root_turn(acp, message, expected, directives=()):
        body, = prompt(acp, "\n".join((*directives, message)), [OK])
        assert message in user_messages(body), body
        check(body, expected)
        return body

    summary = "Constraints test compaction marker"
    first = "Begin the language constraints test."
    with Acp(lab) as acp:
        sid = acp.sid
        root_turn(acp, first, "English", (
            "@constraint session all lang 中文",
            "@constraint turn root lang English",
        ))
        root_turn(acp, "Continue in the next turn.", "中文")

        jobs = [
            {"name": "constraint-worker", "mode": "worker", "worktree": False,
             "prompt": "Report the worker fixture."},
            {"name": "constraint-explore", "mode": "explore", "prompt": "Inspect the explorer fixture."},
        ]
        scoped = "Delegate the language constraints test."
        root_before, *children, root_after = prompt(acp, "\n".join((
            "@constraint session root lang root-specific",
            "@constraint turn all lang all-turn",
            "@constraint turn worker lang worker-old",
            "@constraint turn worker lang worker-latest",
            # A later session directive must not beat a turn directive at the same scope.
            "@constraint session worker lang worker-session",
            "@constraint turn explore lang explore-specific",
            scoped,
        )), [[call("subagent", tasks=jobs), DONE], OK, OK, OK])
        for body in (root_before, root_after):
            assert scoped in user_messages(body), body
            # Specificity beats lifetime: session/root wins over turn/all.
            check(body, "root-specific")
        for job, expected in zip(jobs, ("worker-latest", "explore-specific")):
            child, = [body for body in children
                      if any(job["prompt"] in msg for msg in user_messages(body))]
            check(child, expected)

        root_turn(acp, "Clear the role-specific session overrides.", "中文", (
            "@constraint session root lang -",
            "@constraint session worker lang -",
        ))
        for i in range(4):
            root_turn(acp, f"Keep fixture {i} in recent history.", "中文")
        compact_body, = prompt(acp, "/compact", [[text(f"## Progress\n- {summary}"), DONE]])
        assert "@constraint " not in json.dumps(compact_body, ensure_ascii=False), compact_body
        assert any(first in msg for msg in user_messages(compact_body)), compact_body
        body = root_turn(acp, "Continue after manual compaction.", "中文")
        compacted, = [msg for msg in user_messages(body) if summary in msg]
        assert not any(value in compacted for value in values), compacted
        assert first not in user_messages(body), body

    with Acp(lab) as acp:
        assert "result" in acp.ask("session/load", sessionId=sid, cwd=str(lab.wd))
        acp.sid = sid
        root_turn(acp, "Continue after restarting ACP.", "中文")
        root_turn(acp, "Remove the session language constraint.", None, ("@constraint session all lang -",))
        root_turn(acp, "Continue without a language constraint.", None)

    with Acp(lab) as acp:
        assert "result" in acp.ask("session/load", sessionId=sid, cwd=str(lab.wd))
        acp.sid = sid
        root_turn(acp, "Confirm the removal survived another restart.", None)


@case
def default_auth_is_isolated_from_pi(lab):
    own = lab.home / ".gap-harness/auth.json"
    pi_dir = lab.home / ".pi/agent"
    pi_dir.mkdir(parents=True, exist_ok=True)
    pi_auth = pi_dir / "auth.json"
    own.rename(pi_auth)
    # Without ~/.gap-harness/auth.json, gap-harness must not read Pi's auth file.
    proc = lab.run([], expected=1)
    assert "not authenticated" in proc.stdout or "not authenticated" in proc.stderr, (proc.stdout, proc.stderr)
    # Explicit GAP_AUTH_PATH override still works.
    lab.run([OK], GAP_AUTH_PATH=str(pi_auth))


@case
def edit_and_tools_tolerate_zero_filled_optional_fields(lab):
    (lab.wd / "plan.md").write_text("one\ndup\ntwo\ndup\nthree\n")
    lab.run([
        # read with offset=0, limit=0 still reads the file instead of returning 0 lines
        [call("read", path="plan.md", offset=0, limit=0), DONE],
        # afterLine with zero-filled oldText/startLine/endLine/nearLine appends cleanly
        [call("edit", path="plan.md", dryRun=False, edits=[{
            "oldText": "", "newText": "four", "startLine": 0, "endLine": 0,
            "nearLine": 0, "afterLine": 5, "replaceAll": False,
        }]), DONE],
        # modify via bash so the read view becomes stale
        [bash("echo five >> plan.md"), DONE],
        # oldText edit with zero-filled startLine/endLine/afterLine still succeeds on stale view
        [call("edit", path="plan.md", dryRun=False, edits=[{
            "oldText": "five", "newText": "FIVE", "startLine": 0, "endLine": 0,
            "nearLine": 7, "afterLine": 0, "replaceAll": False,
        }]), DONE],
        # ambiguous oldText with nearLine: 0 must NOT silently pick the first occurrence
        [call("edit", path="plan.md", dryRun=False, edits=[{
            "oldText": "dup", "newText": "DUP", "startLine": 0, "endLine": 0,
            "nearLine": 0, "afterLine": 0, "replaceAll": False,
        }]), DONE],
        OK,
    ])
    assert "Ambiguous oldText" in lab.output(), lab.output()
    assert (lab.wd / "plan.md").read_text() == "one\ndup\ntwo\ndup\nthree\nfour\nFIVE\n"


@case
def edit_preserves_bom_tier4_indent_and_rejects_empty_path(lab):
    (lab.wd / "bom.txt").write_bytes(b"\xef\xbb\xbfFIRST\nSECOND\n")
    (lab.wd / "quotes.rs").write_text('fn f() {\n    let c = \u201csmart\u201d;\n}\n')
    (lab.wd / "eof.txt").write_text("a\nlast_frag\n")
    lab.run([
        [call("read", path="bom.txt"), DONE],
        [call("edit", path="bom.txt", edits=[{"oldText": "FIRST", "newText": "FIRST_OK"}]), DONE],
        [call("edit", path="quotes.rs", edits=[{"oldText": 'let c = "smart";', "newText": 'let c = "ascii";'}]), DONE],
        [call("edit", path="eof.txt", edits=[{"oldText": "frag\n", "newText": "FRAG\n"}]), DONE],
        [call("write", path="", content="x"), DONE],
        OK,
    ])
    assert "non-empty" in lab.output(), lab.output()
    assert (lab.wd / "bom.txt").read_bytes() == b"\xef\xbb\xbfFIRST_OK\nSECOND\n"
    assert (lab.wd / "quotes.rs").read_text() == 'fn f() {\n    let c = "ascii";\n}\n'
    assert (lab.wd / "eof.txt").read_text() == "a\nlast_FRAG\n"


@case
def schedule_and_bg_task_accept_zero_filled_optional_fields(lab):
    def wait_job():
        job_id = json.loads(lab.output())["id"]
        return [call("bg_task", action="wait", command="", cwd="", id=job_id, timeout=0), DONE]

    lab.run([
        [call("schedule", action="set", id="", message="ping", **{"in": "5m"}, at="", every="", times=1), DONE],
        [call("schedule", action="cancel", id="all", message="", **{"in": ""}, at="", every="", times=0), DONE],
        [call("bg_task", action="start", id="", command="echo BG_ZERO_OK", cwd="", timeout=0), DONE],
        wait_job,
        OK,
    ])
    rec = json.loads(lab.output())
    assert rec["status"] == "completed" and "BG_ZERO_OK" in rec["tail"], rec
    assert not rec["cwd"].endswith("/"), rec


@case
def update_plan_persists_restores_after_compaction_and_rolls_back(lab):
    plan1 = [call("update_plan", steps=[
        {"id": "s1", "goal": "Inspect repo", "status": "completed"},
        {"id": "s2", "goal": "Implement parser", "status": "in_progress"},
        {"id": "s3", "goal": "Verify suite", "status": "pending"},
    ], progress={"files_changed": ["src/a.rs"], "verification": [], "decisions": ["keep it simple"]}), DONE]
    plan_done = [call("update_plan", steps=[
        {"id": "s1", "goal": "Inspect repo", "status": "completed"},
        {"id": "s2", "goal": "Implement parser", "status": "completed"},
        {"id": "s3", "goal": "Verify suite", "status": "completed"},
    ]), DONE]

    # 1. Active plan emits JSON plan event and does NOT inject duplicate restored note while visible.
    proc = lab.run([plan1, OK], sid="plan-live")
    plan_evs = events(proc, "plan")
    assert len(plan_evs) == 1 and plan_evs[0]["completed"] == 1 and plan_evs[0]["total"] == 3, plan_evs
    assert "[Active Plan (restored after compaction)]" not in str(lab.bodies[-1]["input"])

    # 2. After compaction pushes the tool result out of active history, incomplete plan is restored!
    filler = [bash("python3 -c 'print(\"x\" * 18000)'"), DONE]
    summary = [text("## Key Decisions\n- kept moving"), DONE]
    lab.bodies.clear()
    # Cross the threshold on the fourth call so the summary response actually
    # reaches the compactor and the plan is outside the six retained messages.
    small = [bash("true"), DONE]
    lab.run([small, small, filler, filler, summary, OK], sid="plan-live", prompt="keep going",
            GAP_AUTO_COMPACT_TOKENS="9000")
    final_input = str(lab.bodies[-1]["input"])
    assert "kept moving" in final_input and "[Compacted Session Summary]" in final_input
    assert "[Active Plan (restored after compaction)]" in final_input, final_input
    assert "[/] s2: Implement parser" in final_input, final_input

    # 3. Once all steps are completed, no restored plan note is injected after subsequent compaction.
    lab.bodies.clear()
    lab.steps[:] = [plan_done, OK, OK, OK, OK, summary, OK]
    with Acp(lab) as acp:
        assert "result" in acp.ask("session/load", sessionId="plan-live", cwd=str(lab.wd))
        acp.sid = "plan-live"
        assert acp.reply(acp.prompt("finish up"))["result"]["stopReason"] == "end_turn"
        for msg in ("m1", "m2", "m3"):
            assert acp.reply(acp.prompt(msg))["result"]["stopReason"] == "end_turn"
        assert acp.reply(acp.prompt("/compact"))["result"]["stopReason"] == "end_turn"
        assert acp.reply(acp.prompt("after done compact"))["result"]["stopReason"] == "end_turn"
    assert "[Active Plan (restored after compaction)]" not in str(lab.bodies[-1]["input"])

    # 4. ACP emits sessionUpdate="plan" on plan transitions.
    lab.steps[:] = [plan1, plan_done, OK]
    with Acp(lab) as acp:
        assert acp.reply(acp.prompt("plan updates"))["result"]["stopReason"] == "end_turn"
        plan_updates = [u for u in acp.updates if u.get("sessionUpdate") == "plan"]
        assert len(plan_updates) == 2, plan_updates
        assert plan_updates[0]["entries"][1]["status"] == "in_progress"
        assert all(e["status"] == "completed" for e in plan_updates[1]["entries"])


@case
def budget_stops_inside_batch_and_survives_restart(lab):
    first = call('write', path='first', content='one')
    second = call('write', path='second', content='two')
    proc = lab.popen([[first, second, DONE], ['stall']], '-p', 'batch', GAP_MAX_TURN_TOOL_CALLS='1')
    try:
        assert lab.stalled.wait(10)
        assert lab.bodies[-1].get('tool_choice') == 'none' and lab.bodies[-1].get('tools')
        assert lab.bodies[-1]['input'][0] == lab.bodies[0]['input'][0]
        assert 'not executed' in lab.output()
        assert (lab.wd / 'first').read_text() == 'one'
        assert not (lab.wd / 'second').exists()
    finally:
        proc.kill()
        proc.wait()
    lab.run([OK], 3, recover=True)
    assert lab.bodies[-1].get('tool_choice') == 'none' and lab.bodies[-1].get('tools')


@case
def request_limit_stops_before_second_step(lab):
    lab.run([[bash('true'), DONE]], 3, GAP_MAX_TURN_REQUESTS='1')
    assert len(lab.bodies) == 1


@case
def saved_forced_report_stays_cut_short(lab):
    lab.run([[bash('true'), DONE], OK], 3, GAP_MAX_TURN_TOOL_CALLS='1')
    path = lab.log()
    rows = path.read_bytes().splitlines(keepends=True)
    assert json.loads(rows[-1])['status'] == 'budget_exhausted'
    path.write_bytes(b''.join(rows[:-1]))
    lab.run([], 3, recover=True)
    assert not lab.bodies
    lab.run([[bash('true'), DONE], OK])
    assert lab.bodies[0].get('tools')


@case
def total_timeout_retries_without_partial_tool_dispatch(lab):
    lab.run([[bash('touch partial'), 'stall'], OK], GAP_NETWORK_RETRIES='1',
            GAP_STREAM_TOTAL_SECS='1', GAP_STREAM_IDLE_SECS='15')
    assert len(lab.bodies) == 2 and not (lab.wd / 'partial').exists()


@case
def final_only_preserves_prefix_and_rejects_raw_tool_markup(lab):
    raw_markup = '<tool_calls:6124c78e><tool_call:6124c78e>bash<arg_key:6124c78e>command</arg_key:6124c78e><arg_value:6124c78e>echo hi</arg_value:6124c78e></tool_call:6124c78e></tool_calls:6124c78e>'
    proc = lab.run(
        [[bash('true'), DONE], [text(raw_markup), DONE]],
        expected=3,
        extra=('--result-only',),
        GAP_MAX_TURN_TOOL_CALLS='1',
    )
    assert len(lab.bodies) == 2
    assert lab.bodies[1]['input'][0] == lab.bodies[0]['input'][0]
    assert lab.bodies[1].get('tools') == lab.bodies[0].get('tools')
    assert lab.bodies[1].get('tool_choice') == 'none'
    assert 'Turn tool or time limit reached' in str(lab.bodies[1]['input'][-1])
    verdict = json.loads(proc.stdout)
    assert verdict['status'] == 'budget_exhausted' and verdict['aborted']
    assert verdict['text'] == '' and 'attempted another tool call' in verdict.get('error', ''), verdict
    assert raw_markup not in lab.log().read_text()
    assert 'Turn tool or time limit reached' not in lab.log().read_text()


@case
def compacted_user_changes_survive_reopen_and_omission(lab):
    def compact(acp, request, summary):
        lab.steps[:] = [OK] * 4
        for msg in (request, "progress one", "progress two", "progress three"):
            assert acp.reply(acp.prompt(msg))["result"]["stopReason"] == "end_turn"
        rows = [json.loads(line) for line in lab.log(acp.sid).read_text().splitlines()]
        source = next(row["id"] for row in rows if row.get("message", {}).get("content") == request)
        before = sum(row["type"] == "compaction" for row in rows)
        if "$SOURCE" in summary:
            # Bad provenance in the second change must not commit even the first.
            forged = summary.replace("$SOURCE", source, 1).replace("$SOURCE", "e_999999")
            lab.steps[:] = [[text(forged), DONE]]
            assert acp.reply(acp.prompt("/compact"))["result"]["stopReason"] == "end_turn"
            assert [json.loads(line) for line in lab.log(acp.sid).read_text().splitlines()] == rows
        lab.steps[:] = [[text(summary.replace("$SOURCE", source)), DONE]]
        assert acp.reply(acp.prompt("/compact"))["result"]["stopReason"] == "end_turn"
        after = [json.loads(line) for line in lab.log(acp.sid).read_text().splitlines()]
        assert sum(row["type"] == "compaction" for row in after) == before + 1

    with Acp(lab) as acp:
        sid = acp.sid
        compact(acp, "Use db-A. Require token-X. Keep offline.",
                "## Key Decisions\n- Use db-A.\n- Require token-X.\n- Keep offline.")
        change = "Replace db-A with db-B and revoke the token-X requirement."
        changes = [json.dumps(dict(old=old, replacement=new, source="$SOURCE", quote=change))
                   for old, new in [("- Use db-A.", "- Use db-B."), ("- Require token-X.", None)]]
        compact(acp, change, "## Key Decisions\n- Use db-B.\n## Decision Changes\n" + "\n".join(changes))
    with Acp(lab) as acp:
        assert "result" in acp.ask("session/load", sessionId=sid, cwd=str(lab.wd))
        acp.sid = sid
        compact(acp, "continue", "## Progress & Next Steps\n- more work")
        lab.steps[:] = [OK]
        assert acp.reply(acp.prompt("check state"))["result"]["stopReason"] == "end_turn"
    current = str(lab.bodies[-1]["input"])
    assert "db-B" in current and "Keep offline" in current, current
    assert "db-A" not in current and "token-X" not in current, current
    assert "Decision Changes" not in current
