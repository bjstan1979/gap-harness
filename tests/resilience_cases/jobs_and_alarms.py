from pathlib import Path
import base64
import json
import os
import signal
import subprocess
import sys
import tempfile
import threading
import time
import uuid

from .harness import BINARY, DONE, OK, bash, call, case, text, wait_for

def background(lab, action, **args):
    # A short job may finish while the first answer is being generated.
    lab.run([[call("bg_task", action=action, **args), DONE], OK, OK])
    if len(lab.bodies) == 3:
        def notices(body):
            return sum("[Background task update]" in msg for msg in user_texts(lab, body))
        assert notices(2) == notices(1) + 1
    return json.loads(lab.output(body=1))


@case
def foreground_bash_ignores_background_lifecycle(lab):
    for args in ({"background": False, "lifecycle": "linked"},
                 {"background": False, "lifecycle": "detached"},
                 {"background": "false", "lifecycle": "linked"},
                 {"lifecycle": "linked"}):
        lab.run([[bash("echo foreground", cwd=".", timeout=20, **args), DONE], OK])
        assert lab.output().strip() == "foreground", lab.output()
    assert background(lab, "list") == []


@case
def invalid_background_does_not_suggest_switching_or_run_twice(lab):
    for args in ({"background": "maybe"}, {"background": True, "action": "cancel"}):
        lab.run([[bash("echo unexpected >> ran", **args), DONE], OK])
        out = lab.output()
        assert "Nothing was run" in out and "bg_task" not in out, out
    assert not (lab.wd / "ran").exists() and background(lab, "list") == []


@case
def bash_background_overlaps_foreground(lab):
    (lab.wd / "sub").mkdir()
    (lab.wd / "sub/result").write_text("old")
    release = lab.home / "release"

    def foreground():
        job = json.loads(lab.output())
        assert job["status"] == "running" and job["timeout"] == 15, job
        return [bash(f"echo ready > '{release}'; echo FOREGROUND", background=False), DONE]

    def wait_short_id():
        assert lab.output().strip() == "FOREGROUND", lab.output()
        return [call("bg_task", action="wait", id=json.loads(lab.output(-2))["id"][:8]), DONE]

    cmd = f"while [ ! -f '{release}' ]; do sleep .05; done; echo once >> result; cat result"
    lab.run([[bash(cmd, background=True, cwd="sub", timeout=15), DONE],
             foreground, wait_short_id, OK])
    result = json.loads(lab.output())
    assert result["status"] == "completed" and result["tail"] == "oldonce\n", result
    assert len(background(lab, "list")) == 1


@case
def job_finishing_during_answer_precedes_delivery(lab):
    release = lab.home / "release"

    def answer():
        job = json.loads(lab.output())
        assert job["status"] == "running"
        status = job_dir(lab) / job["id"] / "status.json"
        release.touch()
        wait_for(lambda: json.loads(status.read_text())["status"] == "failed")
        return [text("premature success"), DONE]

    cmd = f"while [ ! -f '{release}' ]; do sleep .05; done; exit 23"
    proc = lab.run([[bash(cmd, background=True, timeout=15), DONE], answer, OK])
    assert len(lab.bodies) == 3, len(lab.bodies)
    assert sum("failed exit=23" in msg for msg in user_texts(lab)) == 1
    assert "premature success" not in proc.stdout + lab.log().read_text()


@case
def listed_completion_does_not_wake_twice(lab):
    def list_finished():
        job = json.loads(lab.output())
        assert job["status"] == "running"
        status = job_dir(lab) / job["id"] / "status.json"
        wait_for(lambda: json.loads(status.read_text())["status"] == "failed")
        return [call("bg_task", action="list"), DONE]

    lab.run([[bash("sleep .5; exit 7", background=True), DONE], list_finished, OK])
    assert json.loads(lab.output())[0]["exit_code"] == 7
    assert not any("[Background task update]" in msg for msg in user_texts(lab))
    lab.run([], prompt="", extra=["--stay"])
    assert not lab.bodies


@case
def short_job_id_never_guesses_a_cancel_target(lab):
    job = background(lab, "start", command="sleep 15")
    prefix = job["id"][:8]
    other = job_dir(lab) / (prefix + "-0000-4000-8000-000000000000")
    other.mkdir()
    (other / "status.json").write_text(json.dumps({"id": other.name, "status": "completed"}))
    lab.run([[call("bg_task", action="cancel", id=prefix), DONE], OK])
    assert "Ambiguous job id" in lab.output()
    assert not list(job_dir(lab).glob("*/cancel"))
    assert background(lab, "cancel", id=job["id"])["status"] == "cancelled"


@case
def wait_timeout_keeps_job_and_long_list_is_json(lab):
    lab.run([[bash("echo started; sleep 30", background=True), DONE], OK])
    job = json.loads(lab.output())
    short = job["id"][:8]
    result = background(lab, "wait", id=short, timeout=1)
    assert result["status"] == "running" and "started" in result["tail"], result
    for index in range(31):
        key = f"00000000-0000-4000-8000-{index:012d}"
        folder = job_dir(lab) / key
        folder.mkdir()
        (folder / "status.json").write_text(json.dumps(
            {"id": key, "started_at": "9999", "status": "completed"}))
    records = background(lab, "list")
    assert len(records) == 31 and records[-1]["id"] == job["id"], records
    assert background(lab, "cancel", id=short)["status"] == "cancelled"


@case
def short_shell_child_drains_before_return(lab):
    lab.run([[bash("echo early; (sleep 2.2; echo late) &"), DONE], OK])
    assert lab.output().strip() == "early\nlate", lab.output()


@case
def loop_waits_for_a_condition_and_wakes_the_agent(lab):
    """What replaces a watch: a hanging check, a failing one, then success."""
    (lab.wd / "check").write_text("""#!/bin/bash
echo run >> runs
case $(wc -l < runs) in 1) sleep 60;; 2) echo '{"state":"building"}'; exit 1;; *) echo '{"state":"done"}';; esac
""")
    command = "until timeout 1 bash check; do sleep .2; done"
    lab.run([[call("bg_task", action="start", command=command), DONE], OK, [text("woken"), DONE]], extra=["--stay"])
    note = user_texts(lab)[-1]
    assert "completed exit=0" in note and "until timeout 1" in note, note
    assert (lab.wd / "runs").read_text() == "run\n" * 3
    record = background(lab, "list")[0]
    assert '"done"' in background(lab, "status", id=record["id"])["tail"]


@case
def whole_job_output_can_be_read_back(lab):
    job = background(lab, "start", command="echo FIRST-CLUE >&2; seq 200000; echo LAST")["id"]
    record = background(lab, "wait", id=job, timeout=20)
    assert "FIRST-CLUE" not in record["tail"] and record["tail"].endswith("LAST\n")
    text = Path(record["log"]).read_text()
    assert text.count("\n") == 200002 and len(text) == record["output_bytes"] and "log_missing_bytes" not in record
    lab.run([[call("read", path=record["log"], limit=1), DONE], OK])
    assert "FIRST-CLUE" in lab.output(), lab.output()
    # Nothing is lost when the worker dies either.
    job = background(lab, "start", command="echo EARLY; echo $PPID > worker; sleep 30")["id"]
    wait_for(lambda: (lab.wd / "worker").exists() and (lab.wd / "worker").read_text().strip())
    time.sleep(.4)
    os.kill(int((lab.wd / "worker").read_text()), signal.SIGKILL)
    record = background(lab, "wait", id=job, timeout=5)
    assert record["status"] == "interrupted" and Path(record["log"]).read_text() == "EARLY\n", record


@case
def calls_from_older_sessions_get_directions(lab):
    lab.run([[call("bg_task", action="watch", command="touch ran", success_when={"type": "exit_code", "equals": 0}),
              DONE], OK])
    assert "until <check>" in lab.output(), lab.output()
    job = background(lab, "start", command="echo x")["id"]
    lab.run([[call("bg_task", action="log", id=job), DONE], OK])
    assert "Use start, list, status, wait, extend or cancel" in lab.output()
    assert not (lab.wd / "ran").exists()


@case
def unknown_job_parameters_start_nothing(lab):
    """Ignored, `ssh` would turn a remote command into a local one."""
    for extra in [dict(ssh={"host": "prod"}), dict(env={"A": "1"}), dict(notify=False), dict(name="x")]:
        lab.run([[call("bg_task", action="start", command="touch ran", **extra), DONE], OK])
        assert "Unknown parameter" in lab.output() and "Write it into command" in lab.output(), lab.output()
    lab.run([[call("bg_task", action="start", command="touch ran", callback="no"), DONE], OK])
    assert "callback must be a boolean" in lab.output(), lab.output()
    assert background(lab, "list") == [] and not (lab.wd / "ran").exists()


@case
def loop_stops_between_checks(lab):
    job = background(lab, "start", command="while :; do echo check >> checks; sleep 20; done")
    wait_for((lab.wd / "checks").exists)
    assert background(lab, "cancel", id=job["id"])["status"] == "cancelled"
    assert (lab.wd / "checks").read_text() == "check\n"


@case
def job_list_reports_active_and_failed_background_jobs(lab):
    failed = background(lab, "start", command="exit 7 # broken-job")
    assert background(lab, "wait", id=failed["id"])["status"] == "failed"
    active = background(lab, "start", command="sleep 20 # active-job")
    jobs = {job["id"]: job for job in background(lab, "list")}
    assert jobs[failed["id"]]["status"] == "failed" and "broken-job" in jobs[failed["id"]]["command"]
    assert jobs[active["id"]]["status"] == "running" and "active-job" in jobs[active["id"]]["command"]
    background(lab, "cancel", id=active["id"])


@case
def expired_background_jobs_are_pruned_and_recent_ones_survive(lab):
    old_job = background(lab, "start", command="echo old-log")
    assert background(lab, "wait", id=old_job["id"])["status"] == "completed"
    new_job = background(lab, "start", command="echo new-log")
    assert background(lab, "wait", id=new_job["id"])["status"] == "completed"
    jobs_root = lab.log().with_suffix(".jobs")
    old_dir = jobs_root / old_job["id"]
    new_dir = jobs_root / new_job["id"]
    os.utime(old_dir / "status.json", (1, 1))

    def prune(**env):
        return subprocess.run([str(BINARY), "--prune"], env={**lab.env, **env}, capture_output=True, text=True)

    assert prune(GAP_JOB_RETENTION_DAYS="soon").returncode == 1 and old_dir.exists()
    assert prune(GAP_JOB_RETENTION_DAYS="0").returncode == 0 and old_dir.exists()
    # Automatic cleanup removes >7d finished jobs while leaving recent jobs intact.
    (lab.home / ".gap-harness/.last-job-prune").unlink(missing_ok=True)
    lab.run([OK], sid="other")
    assert not old_dir.exists() and new_dir.exists()


@case
def pruning_skips_links_at_every_storage_level(lab):
    base = lab.home / ".gap-harness"
    for level in range(4):
        for manual in (True, False):
            (base / ".last-job-prune").unlink(missing_ok=True)
            with tempfile.TemporaryDirectory(dir=lab.home) as temp:
                outside = Path(temp)
                parts = ("sessions", "ws", "s.jobs", str(uuid.uuid4()))
                protected = outside.joinpath(*parts[level + 1:])
                protected.mkdir(parents=True, exist_ok=True)
                status = protected / "status.json"
                status.write_text('{"status":"completed"}')
                os.utime(status, (1, 1))
                link = base.joinpath(*parts[:level + 1])
                link.parent.mkdir(parents=True, exist_ok=True)
                link.symlink_to(outside, target_is_directory=True)
                try:
                    if manual:
                        proc = subprocess.run([str(BINARY), "--prune"], cwd=lab.wd,
                                              env=lab.env, capture_output=True, text=True, timeout=5)
                        assert proc.returncode == 0 and "removed 0 expired job(s)" in proc.stdout, proc
                    else:
                        # A link in the sessions root itself is a cleanup-only
                        # guard: startup of the test turn may create its own journal.
                        lab.run([OK], sid=f"prune-{level}")
                        assert (base / ".last-job-prune").exists()
                    assert link.is_symlink() and status.exists(), (manual, level)
                finally:
                    link.unlink()


def job_dir(lab, sid="case"):
    return next((lab.home / ".gap-harness/sessions").glob(f"*/{sid}.jobs"))


@case
def cancelled_job_may_clean_up_first(lab):
    command = "trap 'echo bye > cleaned; exit 0' TERM; touch up; while :; do sleep .1; done"
    record = background(lab, "start", command=command)
    wait_for((lab.wd / "up").exists)
    assert background(lab, "cancel", id=record["id"])["status"] == "cancelled"
    assert (lab.wd / "cleaned").exists(), "killed without a chance to clean up"
    # A job that ignores the request still ends.
    record = background(lab, "start", command="trap '' TERM; touch deaf; while :; do sleep .1; done")
    wait_for((lab.wd / "deaf").exists)
    background(lab, "cancel", id=record["id"])
    assert background(lab, "wait", id=record["id"], timeout=5)["status"] == "cancelled"


@case
def one_damaged_job_does_not_take_the_others_down(lab):
    good = background(lab, "start", command="echo fine")["id"]
    background(lab, "wait", id=good)
    bad = background(lab, "start", command="echo broken")["id"]
    background(lab, "wait", id=bad)
    (job_dir(lab) / bad / "status.json").write_text("")
    records = {r["id"]: r for r in background(lab, "list")}
    assert records[good]["status"] == "completed", records
    assert records[bad]["status"] == "unreadable" and records[bad]["needs_attention"], records


@case
def session_number_reused_after_reboot_does_not_block_rollback(lab):
    """The saved session id names some unrelated live process after a reboot."""
    record = background(lab, "start", command="echo x")
    background(lab, "wait", id=record["id"])
    path = job_dir(lab) / record["id"]
    status = json.loads((path / "status.json").read_text())
    (path / "status.json").write_text(json.dumps({**status, "status": "running"}))
    own = os.getsid(0)
    old = (path / "sid").read_text().split()
    (path / "sid").write_text(" ".join([str(own), *(["00000000-0000-0000-0000-000000000000"] if len(old) > 1 else [])]))
    assert background(lab, "status", id=record["id"])["status"] == "interrupted"


@case
def interrupted_callback_turn_is_recovered_as_itself(lab):
    """A recovered job callback must not inherit an earlier turn's exhausted budget."""
    lab.run([[bash("true"), DONE], OK], 3, GAP_MAX_TURN_TOOL_CALLS="1", prompt="OLD FINISHED REQUEST")
    log = lab.log()
    note = "[Background task update] Session events, not a new user request.\nabc completed exit=0"
    extra = [dict(type="checkpoint", label="turn: [Background", auto=True),
             dict(type="message", message=dict(role="user", content=note)),
             dict(type="run", status="running", provider="codex", model="gpt-6.2-sol")]
    with log.open("a") as out:
        for i, row in enumerate(extra):
            out.write(json.dumps({"id": f"e_{900 + i}", "timestamp": "now", **row}) + "\n")
    lab.run([OK], recover=True)
    assert lab.bodies[-1].get("tool_choice") == "auto" and lab.bodies[-1].get("tools")
    assert note in user_texts(lab)[-2] and "Harness recovery" in user_texts(lab)[-1]


# --- Alarms -------------------------------------------------------------------

def alarm(message, **args):
    return [call("schedule", action="set", message=message, **args), DONE]


def user_texts(lab, body=-1):
    return [part["text"] for item in lab.bodies[body]["input"] if item.get("role") == "user" for part in item["content"]]


@case
def alarm_wakes_a_run_that_stays(lab):
    proc = lab.run([alarm("CHECK-THE-BUILD", **{"in": "2s"}), OK, [text("woken"), DONE]], extra=["--stay"])
    assert lab.times[2] - lab.times[1] > 1, "rang too early"
    assert "CHECK-THE-BUILD" in user_texts(lab)[-1] and "[Alarm ringing]" in user_texts(lab)[-1]
    assert [json.loads(line)["type"] for line in proc.stdout.splitlines()].count("done") == 2
    assert "warning" not in lab.bodies[1]["input"][-1]["output"]


@case
def staying_stops_on_a_failed_turn_without_consuming_its_alarm(lab):
    for supervise in (False, True):
        sid = f"stay-failure-{supervise}"
        proc = lab.run([alarm("AFTER-FAILURE", **{"in": "2s"}), (400, "permanent failure"), OK],
                       expected=1, sid=sid, supervise=supervise, extra=["--stay"])
        assert len(lab.bodies) == 2 and "[Alarm ringing]" not in proc.stderr, proc.stderr
        if not supervise:
            done = [e for line in proc.stdout.splitlines() if (e := json.loads(line))["type"] == "done"]
            assert [e["status"] for e in done] == ["failed"], done
        lab.run([OK], sid=sid, prompt="", extra=["--stay"])
        assert len(lab.bodies) == 1 and "AFTER-FAILURE" in user_texts(lab)[-1]


@case
def alarm_nobody_will_ring_is_announced_and_rings_later(lab):
    lab.run([alarm("LATER", **{"in": "1s"}), OK])
    assert "nothing will wake you" in lab.output(), lab.output()
    assert len(lab.bodies) == 2
    time.sleep(1.2)
    lab.run([[text("woken"), DONE]], prompt="", extra=["--stay"])
    assert "LATER" in user_texts(lab)[-1]
    lab.run([], prompt="", extra=["--stay"])
    assert not lab.bodies, "rang twice"


@case
def alarm_due_during_a_turn_joins_it(lab):
    lab.run([alarm("MIDWAY", **{"in": "1s"}), [bash("sleep 1.5"), DONE], OK], extra=["--stay"])
    assert "MIDWAY" in user_texts(lab)[-1] and len(lab.bodies) == 3


@case
def finished_job_wakes_a_run_that_stays(lab):
    lab.run([[call("bg_task", action="start", command="sleep 1.5; echo nightly"), DONE], OK,
             [text("seen"), DONE]], extra=["--stay"])
    assert "nightly" in user_texts(lab)[-1], user_texts(lab)


@case
def waiting_worker_is_replaced_and_still_rings(lab):
    proc = lab.popen([alarm("AFTER-CRASH", **{"in": "5s"}), OK, [text("woken"), DONE]],
                     "--supervise", "--stay", "-p", "go")
    wait_for(lambda: len(lab.bodies) == 2)
    time.sleep(.5)
    kid = Path(f"/proc/{proc.pid}/task/{proc.pid}/children").read_text().split()[0]
    os.kill(int(kid), signal.SIGKILL)
    out, err = proc.communicate(timeout=20)
    assert proc.returncode == 0 and "AFTER-CRASH" in user_texts(lab)[-1] and len(lab.bodies) == 3, err


@case
def idle_stay_timeout_preserves_the_completed_turn_and_pending_alarm(lab):
    proc = lab.run([alarm("AFTER-DEADLINE", **{"in": "30s"}), OK], expected=124,
                   extra=["--stay", "--timeout", "2"], timeout=8)
    done = [e for e in map(json.loads, proc.stdout.splitlines()) if e["type"] == "done"]
    assert [e["status"] for e in done] == ["completed"], done
    assert "[waiting]" in proc.stderr and len(lab.bodies) == 2, proc
    # An invocation that starts out idle has the same deadline semantics.
    proc = lab.run([], prompt="", expected=124, extra=["--stay", "--timeout", "1"], timeout=6)
    assert "[waiting]" in proc.stderr and not lab.bodies, proc
    for sig, code in [(signal.SIGTERM, 75), (signal.SIGINT, 130)]:
        waiter = lab.popen([], "--stay", "--timeout", "20")
        try:
            assert any(line.startswith(b"[waiting]") for line in waiter.stderr), "never became idle"
            waiter.send_signal(sig)
            waiter.communicate(timeout=5)
            assert waiter.returncode == code and not lab.bodies, waiter.returncode
        finally:
            if waiter.poll() is None:
                waiter.kill()
                waiter.communicate(timeout=5)


@case
def stopped_wait_keeps_the_alarm(lab):
    proc = lab.popen([alarm("KEPT", **{"in": "3s"}), OK], "--stay", "-p", "go")
    wait_for(lambda: len(lab.bodies) == 2)
    time.sleep(.5)
    proc.send_signal(signal.SIGTERM)
    proc.communicate(timeout=5)
    assert proc.returncode == 75
    lab.run([[text("woken"), DONE]], prompt="", extra=["--stay"])
    assert "KEPT" in user_texts(lab)[-1]


@case
def interrupted_alarm_turn_is_recovered_as_itself(lab):
    lab.run([alarm("RESUME-ME", **{"in": "1s"}), OK, (503, "down")], 75, extra=["--stay"])
    lab.run([OK], recover=True, extra=["--stay"])
    assert lab.bodies[-1].get("tool_choice") == "auto" and lab.bodies[-1].get("tools")
    assert "RESUME-ME" in user_texts(lab)[-2] and "Harness recovery" in user_texts(lab)[-1]


@case
def supervisor_can_just_keep_watch(lab):
    """No prompt, nothing to recover: only alarms that are already set."""
    lab.run([alarm("ON-WATCH", **{"in": "4s"}), OK])
    lab.steps[:] = [["stall"], [text("woken"), DONE]]
    lab.bodies.clear()
    lab.stalled.clear()
    proc = subprocess.Popen(lab.cmd("--supervise", "--stay"), cwd=lab.wd, env=lab.env,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE)

    def kill_worker():
        kids = Path(f"/proc/{proc.pid}/task/{proc.pid}/children")
        wait_for(lambda: kids.read_text().split())
        os.kill(int(kids.read_text().split()[0]), signal.SIGKILL)

    # Once while it only waits, once in the middle of the turn an alarm started.
    time.sleep(.8)
    kill_worker()
    assert lab.stalled.wait(10), "alarm lost with the first worker"
    kill_worker()
    out, err = proc.communicate(timeout=20)
    assert proc.returncode == 0 and b"woken" in out, err
    assert len(lab.bodies) == 2 and "Harness recovery" in user_texts(lab)[-1], user_texts(lab)


@case
def keeping_watch_does_not_restart_old_work(lab):
    lab.run([alarm("NOTHING-YET", **{"in": "1h"}), (503, "down")], 75)
    proc = lab.popen([], "--supervise", "--stay")
    time.sleep(1.5)
    proc.send_signal(signal.SIGTERM)
    _, err = proc.communicate(timeout=10)
    assert not lab.bodies and proc.returncode == 75 and b"--recover" in err, err
    lab.run([OK], recover=True)
    out = subprocess.run([str(BINARY), "-P", "codex", "--supervise", "--stay"], cwd=lab.wd, env=lab.env,
                         capture_output=True, text=True, timeout=5)
    assert out.returncode == 1 and "--session" in out.stderr, out



@case
def failed_job_wakes_idle_session_once(lab):
    start = call('bg_task', action='start', command='sleep 1.5; echo VALIDATION_FAILED; exit 23')
    proc = lab.run([[start, DONE], OK, [text('failure acknowledged'), DONE]], extra=['--stay'])
    assert '[waiting]' in proc.stderr and len(lab.bodies) == 3
    job = json.loads(lab.output(body=1))
    assert job['callback'] is True
    notices = [msg for msg in user_texts(lab) if '[Background task update]' in msg]
    assert len(notices) == 1 and f"{job['id']} failed exit=23" in notices[0], notices
    lab.run([], prompt='', extra=['--stay'])
    assert not lab.bodies, 'failure already delivered before restart'


@case
def job_with_callback_false_does_not_wake_idle_session(lab):
    start = call('bg_task', action='start', command='sleep 0.5; echo QUIET_EXIT', callback=False)
    lab.run([[start, DONE], OK], extra=['--stay'])
    assert len(lab.bodies) == 2
    job = json.loads(lab.output(body=1))
    assert job['callback'] is False
    status = job_dir(lab) / job['id'] / 'status.json'
    wait_for(lambda: json.loads(status.read_text())['status'] == 'completed')
    lab.run([], prompt='', extra=['--stay'])
    assert not lab.bodies, 'callback=false job should not wake idle session'


@case
def silent_empty_reply_on_background_update_completes_without_interruption(lab):
    start = call('bg_task', action='start', command='sleep 0.5')
    proc = lab.run(
        [[start, DONE], OK, [DONE]],
        extra=['--stay'],
        GAP_NETWORK_RETRIES='6',
    )
    assert len(lab.bodies) == 3, len(lab.bodies)
    events = [json.loads(line) for line in proc.stdout.splitlines()]
    assert not any(e['type'] == 'retry' for e in events), events
    done_events = [e for e in events if e['type'] == 'done']
    assert [e['status'] for e in done_events] == ['completed', 'completed'], done_events


@case
def worker_waits_for_child_that_closed_all_pipes(lab):
    if sys.platform != "linux":
        return
    target = lab.wd / "result"
    target.write_text("old")
    # A launcher can exit cleanly while a child in the same session still writes.
    command = """python3 -c 'import subprocess
subprocess.Popen(["bash", "-c", "sleep 1.5; printf late > result"], close_fds=True,
                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)'"""
    job = background(lab, "start", command=command)
    result = background(lab, "wait", id=job["id"], timeout=6)
    assert result["status"] == "completed", result
    assert target.read_text() == "late", "reported completion before the final write"


@case
def cancel_stops_separate_pgrp_child(lab):
    if sys.platform != "linux":
        return
    command = """python3 -c 'import subprocess, time
subprocess.Popen(["bash", "-c", "trap \\"\\" TERM; echo up > up; sleep 20; echo late > late"],
                 process_group=0, close_fds=True,
                 stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
time.sleep(20)'"""
    job = background(lab, "start", command=command)
    wait_for((lab.wd / "up").exists)
    cancelled = background(lab, "cancel", id=job["id"])
    assert cancelled["status"] == "cancelled", cancelled
    time.sleep(0.3)
    assert not (lab.wd / "late").exists()


@case
def supervised_json_stay_keeps_one_result_per_turn(lab):
    for sid, delay, status in [("wake", "2s", 0), ("idle", "30s", 124)]:
        plan = [alarm("CHECK", **{"in": delay}), OK, [text("woken"), DONE]]
        proc = lab.run(plan, sid=sid, supervise=True, expected=status,
                       extra=["--json", "--stay", "--timeout", "2" if status else "12"])
        events = list(map(json.loads, proc.stdout.splitlines()))
        answers = [e["text"] for e in events if e["type"] == "done"]
        assert answers == (["COMPLETE"] if status else ["COMPLETE", "woken"]), answers


@case
def extend_preserves_job_and_quiet_clock(lab):
    job = background(lab, "start", command="echo $$ >> pids; echo FIRST; sleep 4; echo LAST",
                     timeout=3, hard_timeout=10, callback=False)
    short = job["id"][:8]
    status_file = job_dir(lab) / job["id"] / "status.json"
    wait_for(lambda: "FIRST" in status_file.read_text())
    old = time.time() - 320
    os.utime(status_file, (old, old))
    result = background(lab, "extend", id=short, timeout=8)
    assert result["timeout"] == 8 and result["started_at"] == job["started_at"], result
    assert result["quiet_seconds"] >= 300 and result["quiet"], result
    for invalid in [8, 2, 11, -1, 604801]:
        lab.run([[call("bg_task", action="extend", id=short, timeout=invalid), DONE], OK])
        assert "Error:" in lab.output(), lab.output()
    result = background(lab, "wait", id=short, timeout=10)
    assert result["status"] == "completed" and result["tail"] == "FIRST\nLAST\n", result
    assert len((lab.wd / "pids").read_text().splitlines()) == 1
    lab.run([[call("bg_task", action="extend", id=short, timeout=10), DONE], OK])
    assert "Only a running job" in lab.output(), lab.output()


@case
def shell_yield_finishes_once_and_wakes(lab):
    cmd = "echo started >> runs; sleep 1.5; echo FINISHED; exit 23"
    lab.run([[bash(cmd, yield_ms=80, timeout=15), DONE], OK, OK], extra=["--stay"])
    job = json.loads(lab.output(body=1))
    assert job["yielded"] and job["status"] == "running" and job["lifecycle"] == "linked", job
    assert job["timeout"] == 15 and len(lab.bodies) == 3
    notices = [s for s in user_texts(lab) if "[Background task update]" in s]
    assert len(notices) == 1 and job["id"] in notices[0] and "failed exit=23" in notices[0]
    assert "FINISHED" in notices[0] and (lab.wd / "runs").read_text().splitlines() == ["started"]
    lab.run([], prompt="", extra=["--stay"])
    assert not lab.bodies


@case
def shell_yield_wait_and_fast_exit(lab):
    # A dependency waits on the original job without re-running the shell.
    def wait():
        job = json.loads(lab.output())
        assert job["yielded"] and job["status"] == "running"
        return [call("bg_task", action="wait", id=job["id"], timeout=5), DONE]

    lab.run([[bash("sleep 0.7; echo ready", yield_ms=30), DONE], wait, OK], extra=["--stay"])
    job = json.loads(lab.output())
    assert job["status"] == "completed" and job["tail"].strip() == "ready", job
    assert len(lab.bodies) == 3 and not any("[Background task update]" in s for s in user_texts(lab))
    lab.run([[bash("echo fast; exit 0; npm ci"), DONE], OK], extra=["--stay"])
    job = json.loads(lab.output())
    assert job["status"] == "completed" and job["timeout"] == 600 and not job.get("yielded")
    assert len(lab.bodies) == 2
    lab.run([[bash("echo normal; exit 0; git fetch", yield_ms=0), DONE], OK])
    assert lab.output().strip() == "normal"


@case
def shell_yield_preserves_deadline_and_verification(lab):
    lab.run([[bash("sleep 20", yield_ms=50, timeout=1), DONE], OK, OK], extra=["--stay"])
    assert json.loads(lab.output(body=1))["yielded"]
    assert any("timed_out" in s for s in user_texts(lab))
    (lab.wd / "f").write_text("before")
    lab.run([[call("edit", path="f", edits=[dict(oldText="before", newText="ok")], verify="echo CHECK; exit 7; npm ci"), DONE], OK])
    assert "Verification command failed" in lab.output() and "CHECK" in lab.output()
    assert len(background(lab, "list")) == 1


@case
def network_job_defaults(lab):
    # Exercise the command shapes without contacting a registry or remote.
    fetch = 'exit 0; git -C "$work" fetch --depth=1 upstream'
    for command, options, expected in [
        ("true", {}, 86400),
        (fetch, {}, 1200),
        (fetch, {"hard_timeout": 15}, 15),
        (fetch, {"timeout": 145, "hard_timeout": 150}, 145),
    ]:
        job = background(lab, "start", command=command, callback=False, **options)
        assert job["timeout"] == expected, job
    lab.run([[bash("exit 0; npm ci", background=True, callback=False), DONE], OK])
    assert json.loads(lab.output())["timeout"] == 600


@case
def hard_limit_and_activity(lab):
    lab.run([[bash("sleep 20", background=True, hard_timeout=2, callback=False), DONE], OK])
    job = json.loads(lab.output())
    assert job["timeout"] == job["hard_timeout"] == 2
    lab.run([[call("bg_task", action="extend", id=job["id"], timeout=3), DONE], OK])
    assert "hard_timeout" in lab.output(), lab.output()
    assert background(lab, "wait", id=job["id"], timeout=6)["status"] == "timed_out"
    if not sys.platform.startswith("linux"):
        return
    job = background(lab, "start", command="python3 -c 'while True: pass'", timeout=15)
    try:
        record = background(lab, "status", id=job["id"])
        activity = record["activity"]
        assert activity["cpu_percent"] > 0 and activity["rss_sum_bytes"] > 0, activity
        assert activity["sample_ms"] >= 150 and activity["processes"] >= 1, activity
        assert "activity" not in background(lab, "list")[-1]
    finally:
        assert background(lab, "cancel", id=job["id"])["status"] == "cancelled"


@case
def host_job_ceiling_survives_reopen(lab):
    lab.run([[call("bg_task", action="start", command="sleep 30", hard_timeout=100), DONE], OK],
            GAP_BG_TASK_MAX_SECS="5")
    job = json.loads(lab.output())
    assert job["timeout"] == job["hard_timeout"] == 5, job
    try:
        lab.run([[call("bg_task", action="extend", id=job["id"], timeout=6), DONE], OK])
        assert "hard_timeout" in lab.output(), lab.output()
    finally:
        background(lab, "cancel", id=job["id"])


@case
def trailing_check_yields_once_and_returns_original_exit(lab):
    (lab.wd / "test_wait.sh").write_text(
        "echo start >> runs; echo working; sleep 12; echo FINISHED; exit 7\n"
    )

    def wait():
        job = json.loads(lab.output())
        assert job["status"] == "running" and job["yielded"], job
        assert job["timeout"] == job["hard_timeout"] == 20, job
        assert job["lifecycle"] == "linked" and "working" in job["tail"], job
        assert "bg_task" in {t["name"] for t in lab.bodies[-1]["tools"]}
        assert "pass inferred" not in str(lab.bodies[-1]["input"][-1])
        return [call("bg_task", action="wait", id=job["id"], timeout=6), DONE]

    lab.run([[bash("bash test_wait.sh", timeout=20), DONE], wait, OK], extra=["--stay"])
    result = json.loads(lab.output())
    assert result["process"]["exit_code"] == 7 and "FINISHED" in result["tail"], result
    assert "check failed" not in str(lab.bodies[-1]["input"][-1])
    assert (lab.wd / "runs").read_text() == "start\n"
    assert len(lab.bodies) == 3, len(lab.bodies)
