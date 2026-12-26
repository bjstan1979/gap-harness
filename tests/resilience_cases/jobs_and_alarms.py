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

from .harness import BINARY, DONE, OK, bash, call, case, text, wait_for

def background(lab, action, **args):
    lab.run([[call("bg_task", action=action, **args), DONE], OK])
    return json.loads(lab.output())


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
    assert "Use start, list, status, wait or cancel" in lab.output()
    assert not (lab.wd / "ran").exists()


@case
def unknown_job_parameters_start_nothing(lab):
    """Ignored, `ssh` would turn a remote command into a local one."""
    for extra in [dict(ssh={"host": "prod"}), dict(env={"A": "1"}), dict(callback=False), dict(name="x")]:
        lab.run([[call("bg_task", action="start", command="touch ran", **extra), DONE], OK])
        assert "Unknown parameter" in lab.output() and "Write it into command" in lab.output(), lab.output()
    assert background(lab, "list") == [] and not (lab.wd / "ran").exists()


@case
def loop_stops_between_checks(lab):
    job = background(lab, "start", command="while :; do echo check >> checks; sleep 20; done")
    wait_for((lab.wd / "checks").exists)
    assert background(lab, "cancel", id=job["id"])["status"] == "cancelled"
    assert (lab.wd / "checks").read_text() == "check\n"


@case
def gap_review_lists_active_and_failed_background_jobs(lab):
    job = background(lab, "start", command="exit 7 # broken-job")
    assert background(lab, "wait", id=job["id"])["status"] == "failed"
    lab.run([[call("gap_review"), DONE], OK])
    out = lab.output()
    assert "Background tasks" in out and "broken-job" in out and "attention" in out, out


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
    """Woken by a job, then killed: it must not inherit the previous request's
    review, whose budget ran out long ago."""
    lab.run([[call("gap_review"), DONE], OK], PI_GAP_REVIEW_MS="300", prompt="OLD FINISHED REQUEST")
    time.sleep(.4)
    log = lab.log()
    note = "[Background task update] Session events, not a new user request.\nabc completed exit=0"
    extra = [dict(type="checkpoint", label="turn: [Background", auto=True),
             dict(type="message", message=dict(role="user", content=note)),
             dict(type="run", status="running", provider="codex", model="gpt-6.2-sol")]
    with log.open("a") as out:
        for i, row in enumerate(extra):
            out.write(json.dumps({"id": f"e_{900 + i}", "timestamp": "now", **row}) + "\n")
    lab.run([OK], recover=True)
    assert lab.bodies[-1].get("tools"), "recovered without tools"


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
    lab.run([alarm("RESUME-ME", **{"in": "1s"}), [call("gap_review"), DONE], OK, (503, "down")], 75,
            extra=["--stay"], PI_GAP_REVIEW_MS="300")
    lab.run([OK], recover=True, extra=["--stay"])
    assert lab.bodies[-1].get("tools") and "RESUME-ME" in str(lab.bodies[-1]["input"])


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
