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

# --- Perception: what a tool result tells the model -------------------------

@case
def timeout_keeps_the_output_already_produced(lab):
    lab.run([[bash("echo CLUE-42; echo ERR-43 >&2; sleep 30", timeout=1), DONE], OK])
    out = lab.output()
    assert "timed out" in out and "CLUE-42" in out and "ERR-43" in out, out
    assert "600s" in out and "bg_task" not in out, out


@case
def leftover_child_holding_the_pipe_keeps_output(lab):
    lab.run([[bash("echo RESULT-77; sleep 5 &"), DONE], OK])
    assert "RESULT-77" in lab.output(), lab.output()


@case
def edit_leaves_untouched_line_endings_alone(lab):
    file = lab.wd / "mixed.txt"
    file.write_bytes(b"one\ntwo\r\nthree\nfour\n")
    lab.run([[call("edit", path="mixed.txt", edits=[{"oldText": "three", "newText": "THREE"}]), DONE], OK])
    assert file.read_bytes() == b"one\ntwo\r\nTHREE\nfour\n", file.read_bytes()


@case
def edit_accepts_a_unique_fragment_of_a_line(lab):
    file = lab.wd / "a.rs"
    file.write_text("fn main() { let port = 80; }\n")
    lab.run([[call("edit", path="a.rs", edits=[{"oldText": "port = 80", "newText": "port = 8080"}]), DONE], OK])
    assert file.read_text() == "fn main() { let port = 8080; }\n", lab.output()


@case
def edit_does_not_make_the_rest_of_a_file_read(lab):
    path = lab.wd / "partial.txt"
    path.write_text("first\nsecond\nprotected\n")
    def edit(**op):
        return [call("edit", path=path.name, edits=[op]), DONE]

    lab.run([[call("read", path=path.name, limit=1), DONE],
             edit(startLine=1, newText="FIRST"),
             edit(startLine=3, newText="BLIND"),
             [call("read", path=path.name, offset=3, limit=1), DONE],
             edit(startLine=3, newText="verified"),
             edit(startLine=1, newText="again"), OK])
    assert "Unread or truncated" in lab.output(-4), lab.output(-4)
    assert path.read_text() == "again\nsecond\nverified\n"


@case
def blind_overwrite_is_reported_and_recoverable(lab):
    file = lab.wd / "cfg"
    file.write_text("seen\n")
    lab.run([[call("read", path="cfg"), DONE], [bash("echo HUMAN > cfg"), DONE],
             [call("write", path="cfg", content="mine\n"), DONE],
             [call("undo", action="undo", path="cfg"), DONE], OK])
    outputs = [x["output"] for x in lab.bodies[-1]["input"] if x.get("type") == "function_call_output"]
    assert "changed since" in outputs[-2], outputs[-2]
    assert "restored" in outputs[-1], outputs[-1]
    assert file.read_text() == "HUMAN\n"


@case
def huge_line_cannot_flood_the_context(lab):
    (lab.wd / "min.js").write_text("x" * 3_000_000)
    lab.run([[call("read", path="min.js"), DONE], OK])
    assert len(lab.output()) < 100_000 and "truncated" in lab.output(), len(lab.output())


@case
def reading_a_fifo_does_not_hang(lab):
    os.mkfifo(lab.wd / "pipe")
    lab.run([[call("read", path="pipe"), DONE], OK], timeout=8)
    assert "regular file" in lab.output(), lab.output()


@case
def jobs_say_what_they_are_running(lab):
    lab.run([[call("bg_task", action="start", command="sleep 1; echo NIGHTLY"), DONE], OK])
    lab.run([[call("bg_task", action="list"), DONE], OK])
    record = json.loads(lab.output())[0]
    assert "NIGHTLY" in record["command"] and record["cwd"] and record["started_at"], record


# --- Evidence ----------------------------------------------------------------

def review(lab, *steps, **env):
    lab.run([[*step, DONE] for step in steps] + [[call("gap_review"), DONE], OK], **env)
    return lab.output()


@case
def check_behind_cd_prefix_is_observed(lab):
    sub = lab.wd / "sub"
    sub.mkdir()
    (sub / "test_ok.py").write_text("import unittest\nclass T(unittest.TestCase):\n    def test_a(self): pass\n")
    out = review(lab, [bash("cd sub && python3 -m unittest 2>&1", )])
    assert "passed" in out and "unittest" in out, out


@case
def timed_out_check_is_not_reported_as_failed(lab):
    bindir = lab.wd / "bin"
    bindir.mkdir()
    (bindir / "pytest").write_text("#!/bin/sh\nsleep 20\n")
    (bindir / "pytest").chmod(0o755)
    out = review(lab, [bash("pytest", timeout=1)], PATH=f"{bindir}:{os.environ['PATH']}",
                 BASH_ENV="/dev/null")
    line = next(l for l in out.splitlines() if "pytest" in l)
    assert "unknown" in line and "failed" not in line, out


@case
def background_check_counts_as_evidence(lab):
    (lab.wd / "test_ok.py").write_text("import unittest\nclass T(unittest.TestCase):\n    def test_a(self): pass\n")
    lab.run([[call("bg_task", action="start", command="python3 -m unittest"), DONE], OK])
    job = json.loads(lab.output())["id"]
    out = review(lab, [call("bg_task", action="wait", id=job, timeout=10)])
    assert "unittest" in out and "passed" in out and "background" in out, out


# --- Context -----------------------------------------------------------------

@case
def request_survives_compaction_verbatim(lab):
    prompt = "Audit the parser. " + "detail " * 500 + "FINAL-CONSTRAINT: never touch vendor/"
    plan = [[bash(f"echo step{i}"), DONE] for i in range(4)] + [[text("SUMMARY"), DONE], OK]
    lab.run(plan, prompt=prompt, GAP_AUTO_COMPACT_TOKENS="1")
    assert "SUMMARY" in str(lab.bodies[-1]["input"])
    assert "FINAL-CONSTRAINT" in str(lab.bodies[-1]["input"]), "user constraint lost after compaction"


@case
def compactor_sees_the_commands_that_ran(lab):
    plan = [[bash(f"echo out{i}; : MARK-{i}"), DONE] for i in range(4)] + [[text("SUMMARY"), DONE], OK]
    lab.run(plan, GAP_AUTO_COMPACT_TOKENS="1")
    assert "MARK-0" in str(lab.bodies[-2]["input"]), "summarizer never saw the command"


@case
def failed_compaction_is_not_retried_every_step(lab):
    warm = [[bash("true"), DONE] for _ in range(4)]
    plan = warm + [(400, "summarizer rejected")]
    plan += [[bash(f"echo s{i}"), DONE] for i in range(3)] + [OK]
    lab.run(plan, GAP_AUTO_COMPACT_TOKENS="1")




@case
def tiny_threshold_keeps_recent_results_after_summary(lab):
    warm = [[bash(f"echo keep-{i}"), DONE] for i in range(4)]
    more = [[bash(f"echo new-{i}"), DONE] for i in range(4)]
    lab.run(warm + [[text("SUMMARY"), DONE]] + more + [OK], GAP_AUTO_COMPACT_TOKENS="1")
    last = str(lab.bodies[-1]["input"])
    assert "keep-1" in last and "new-0" in last and "new-3" in last
    assert "temporarily reduced" not in last
    assert len(lab.bodies) == 10


@case
def tiny_threshold_rearms_after_substantial_growth(lab):
    warm = [[bash("echo small"), DONE] for _ in range(4)]
    more = [[bash("printf '%08000d' 1"), DONE]] + [[bash("true"), DONE] for _ in range(2)]
    lab.run(warm + [[text("FIRST"), DONE]] + more + [[text("SECOND"), DONE], OK],
            GAP_AUTO_COMPACT_TOKENS="1")
    assert "SECOND" in str(lab.bodies[-1]["input"])


@case
def provider_overflow_still_reduces_after_early_summary(lab):
    warm = [[bash(f"echo step-{i}"), DONE] for i in range(4)]
    lab.run(warm + [[text("SUMMARY"), DONE], (400, "context_length_exceeded"), OK],
            GAP_AUTO_COMPACT_TOKENS="1")
    assert "temporarily reduced" not in str(lab.bodies[-2]["input"])
    assert "temporarily reduced" in str(lab.bodies[-1]["input"])
