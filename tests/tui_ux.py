"""What a person sees and can do, in a real terminal (tmux) with a scripted model.

Run after cargo build --release, or set GAP_TEST_EXE. Pass case names to run a
subset; --report never stops early.
"""
import json
import os
import re
from pathlib import Path
import shlex
import signal
import subprocess
import sys
import tempfile
import time

from resilience_cases import harness as R
from resilience_cases.harness import DONE, OK, bash, call, text

CASES = []


def case(fn):
    CASES.append(fn)
    return fn


class Term:
    def __init__(self, root, width=110, height=36):
        self.lab = R.Lab(root)
        self.wd, self.size = self.lab.wd, (width, height)
        self.sock = f"{root}/tmux"
        self.env = {k: self.lab.env[k] for k in (
            "HOME", "CODEX_BASE_URL", "GAP_NETWORK_RETRIES", "NO_PROXY")}

    def tm(self, *args):
        return subprocess.run(["tmux", "-S", self.sock, *args], capture_output=True, text=True).stdout

    def start(self, args="--session ui", wait="READY", **env):
        self.tm("kill-server")
        time.sleep(.2)  # The old server gives up its socket asynchronously.
        pairs = " ".join(f"{k}={shlex.quote(v)}" for k, v in {**self.env, **env}.items())
        self.tm("new-session", "-d", "-s", "m", "-x", str(self.size[0]), "-y", str(self.size[1]), "-c", str(self.wd),
                f"env {pairs} {R.BINARY} -P codex -m gpt-6.2-sol {args}; echo EXIT=$?; stty -a | grep -o '.icanon'; sleep 60")
        if wait:
            self.wait(wait)
        return self

    def harness_pid(self):
        shell = self.tm("display-message", "-p", "-t", "m", "#{pane_pid}").strip()
        children = Path(f"/proc/{shell}/task/{shell}/children").read_text().split()
        matches = [int(pid) for pid in children if Path(f"/proc/{pid}/exe").resolve() == R.BINARY]
        assert len(matches) == 1, (shell, children, matches)
        return matches[0]

    def keys(self, *keys):
        for key in keys:
            self.tm("send-keys", "-t", "m", key)
            time.sleep(.06)

    def type(self, value, *keys):
        self.tm("send-keys", "-t", "m", "-l", value)
        time.sleep(.1)
        self.keys(*keys)

    def title(self):
        return self.tm("display-message", "-p", "-t", "m", "#{pane_title}").strip()

    def expect_spinner(self, prefix=""):
        frames = set()
        deadline = time.monotonic() + 1.5
        while time.monotonic() < deadline:
            title = self.title()
            if title and title[0] in "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏" and title[1:] == f" {prefix}{self.wd.name} · gap-harness":
                frames.add(title[0])
                if len(frames) >= 3:
                    return
            time.sleep(.04)
        raise AssertionError((frames, self.title(), self.screen()))

    def screen(self):
        return self.tm("capture-pane", "-p", "-t", "m")

    def wait(self, want, seconds=8):
        end = time.time() + seconds
        while time.time() < end:
            view = self.screen()
            if want(view) if callable(want) else want in view:
                return view
            time.sleep(.05)
        raise AssertionError(f"not on screen: {want!r}\n{view}")

    def plan(self, *steps):
        self.lab.steps[:] = list(steps)
        self.lab.bodies.clear()

    def ask(self, value, *steps, until="READY"):
        self.plan(*steps)
        self.type(value, "Enter")
        R.wait_for(lambda: len(self.lab.bodies) >= 1)
        return self.wait(lambda v: until in v)

    def sent(self, body=-1):
        """User texts the model received."""
        return [part["text"] for item in self.lab.bodies[body]["input"] if item.get("role") == "user"
                for part in item["content"]]

    def editor(self):
        rows = self.screen().split("\n")
        top = max(i for i, r in enumerate(rows) if r.startswith("╭") and r.endswith("╮"))
        end = next(i for i in range(top, len(rows)) if rows[i].startswith("╰"))
        return "\n".join(r.strip("│ ") for r in rows[top + 1:end])


# --- Seeing what happens ------------------------------------------------------

@case
def tool_calls_show_command_output_and_diff(t):
    (t.wd / "a.rs").write_text("fn main() {\n    let x = 1;\n}\n")
    view = t.start().ask("go", [bash("echo first; seq 40; echo last"), DONE], [call(
        "edit", path="a.rs", edits=[{"oldText": "let x = 1;", "newText": "let x = 42;"}]), DONE], OK)
    assert '{"' not in view, view
    # A finished call takes one line until it is opened.
    assert "a.rs (+1 -1)" in view and "let x = 42;" not in view and "    first" not in view, view
    t.keys("C-o")
    view = t.wait("[tools:full]")
    assert "    last" in view and "let x = 42;" in view and "let x = 1;" in view, view
    t.keys("PageUp")
    view = t.screen()
    assert "bash  echo first; seq 40; echo last" in view and "    first" in view and "    20 " in view, view


@case
def foreign_escape_sequences_never_reach_the_terminal(t):
    evil = "printf '\\033]0;HACKED\\007\\033[2J\\033[5;5Hjump\\tTAB\\r\\n\\033[31mred\\033[0m\\n10%%\\r90%%\\n'"
    view = t.start().ask("go", [bash(evil), DONE], [text("ok \x1b[2Jstill here"), DONE])
    assert "HACKED" not in t.tm("display-message", "-p", "-t", "m", "#{pane_title}")
    assert "ok still here" in view, view
    t.keys("C-o")
    view = t.screen()
    assert "jump    TAB" in view and "    red" in view and "90%" in view and "    10%" not in view, view
    assert "You" in view and "ok still here" in view, view


@case
def running_command_shows_live_output(t):
    t.start().plan([bash("for i in 1 2 3 4 5 6 7 8; do echo tick$i; sleep .4; done"), DONE], OK)
    t.type("go", "Enter")
    view = t.wait("tick3")
    assert "TOOL:bash" in view and "tick8" not in view, view
    t.expect_spinner()
    t.wait("COMPLETE")
    t.wait("READY")
    assert t.title() == f"{t.wd.name} · gap-harness", t.title()


@case
def retried_reply_is_not_shown_twice(t):
    t.start(GAP_NETWORK_RETRIES="2")
    view = t.ask("go", [text("The answer is")], [text("The answer is 42"), DONE], until="The answer is 42")
    assert t.wait("READY").count("The answer is") == 1, view


@case
def long_session_stays_scrollable_and_cheap(t):
    # 70,000 rows: more than a 16-bit scroll position can hold.
    log = t.wd.parent / "seed"
    t.start().ask("go", OK)
    path = t.lab.log("ui")
    rows = path.read_text().splitlines()
    rows += [json.dumps({"id": f"e_{1000 + i}", "timestamp": "2026-12-22T00:00:00Z", "type": "message", "message": {
        "role": "assistant", "content": "\n\n".join(f"p{i}-{j}" for j in range(500))}}) for i in range(70)]
    path.write_text("\n".join(rows) + "\n")
    t.start()
    assert "p69-499" in t.wait("p69-499", 20)
    pid = t.harness_pid()

    def cpu():
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        return (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")

    before = cpu()
    t.ask("stream", [*[text("word ") for _ in range(400)], text("THE-END"), DONE], until="THE-END")
    used = cpu() - before
    assert used < float(os.getenv("GAP_TEST_CPU", "4")), f"{used:.1f}s of CPU for one short reply"
    assert not log.exists()


@case
def tiny_and_changing_sizes_do_not_crash(t):
    t.start().ask("go", [bash("seq 30"), DONE], [text("| a | b |\n|---|---|\n| 1 | 2 |\n\n中文宽字符" * 5), DONE])
    for width, height in [(20, 5), (10, 3), (200, 50), (34, 8), (110, 36)]:
        t.tm("resize-window", "-t", "m", "-x", str(width), "-y", str(height))
        time.sleep(.15)
        t.keys("C-r", "Escape", "/", "BSpace")
    t.wait("READY")


@case
def resumed_session_reads_like_the_original(t):
    (t.wd / "a").write_text("1")
    t.start().ask("first request", [call("edit", path="a", edits=[{"oldText": "1", "newText": "2"}]), DONE],
                  [bash("echo hello"), DONE], [call("undo", action="undo", path="a"), DONE], OK)
    assert (t.wd / "a").read_text() == "1"
    view = t.start().wait("COMPLETE")
    you = [line for line in view.splitlines() if line.strip() == "You"]
    assert len(you) <= 1 and "first request" in view, view
    t.ask("again", [bash("echo resumed-args"), DONE], OK)
    assert "bash  echo resumed-args" in t.start().wait("resumed-args")


# --- Staying in control ------------------------------------------------------

@case
def interjection_does_not_displace_the_task(t):
    """Both must reach the model after a summary has replaced the history."""
    def reply():
        seen = str(t.lab.bodies[-1]["input"])
        if "Summarize the following" in seen:
            return [text("## Progress\n- parser half done"), DONE]
        if "KEEP-THE-OLD-API" not in seen and "parser half done" not in seen:
            return [bash("echo up; sleep 9"), DONE]
        if "parser half done" in seen:
            return OK
        return [bash("head -c 9000 /dev/zero | tr '\\0' x"), DONE]

    t.start(GAP_AUTO_COMPACT_TOKENS="9000")
    t.plan(*[reply] * 20)
    t.type("PORT-THE-PARSER to rust", "Enter")
    t.wait("sleep 9")
    t.type("KEEP-THE-OLD-API", "Enter")
    t.keys("M-m", "M-m")
    t.wait("COMPLETE", 25)
    body = str(t.lab.bodies[-1]["input"])
    assert "KEEP-THE-OLD-API" in body and "PORT-THE-PARSER" in body, body[:1500]


@case
def escape_dismisses_commands_before_stopping_a_turn(t):
    t.start().plan([bash("sleep 20"), DONE], OK)
    t.type("go", "Enter")
    t.wait("TOOL:bash")
    t.type("/")
    t.wait("Commands (")
    t.keys("Escape")
    t.wait(lambda screen: "Commands (" not in screen and "TOOL:bash" in screen, 2)
    assert t.editor() == "/"
    t.keys("Escape")
    t.wait("Turn stopped.", 3)


@case
def commands_during_a_turn_do_not_freeze_the_interface(t):
    t.start().plan([bash("sleep 20"), DONE], OK)
    t.type("go", "Enter")
    t.wait("TOOL:bash")
    for command in ["/session", "/gap status", "/model gpt-6.1-sol", "/compact-model status"]:
        t.type(command, "Enter")
    t.type("still typing")
    t.wait("still typing", 2)
    t.keys("Escape")
    t.wait("Turn stopped.", 3)
    assert "codex/gpt-6.1-sol" in t.screen()


@case
def ctrl_l_opens_model_picker_without_losing_draft(t):
    t.start().plan([bash("sleep 20"), DONE], OK)
    t.type("go", "Enter")
    t.wait("TOOL:bash")
    t.type("unfinished draft")
    t.keys("C-l")
    t.wait("Ctrl+S default", 3)
    t.keys("Escape")
    assert t.editor() == "unfinished draft"

    t.keys("C-l")
    t.wait("Ctrl+S default", 3)
    t.type("gpt-6.1-sol", "Enter")
    t.wait("Switched model to codex/gpt-6.1-sol")
    assert t.editor() == "unfinished draft"
    assert not (t.lab.home / ".gap-harness/default-model.json").exists()
    assert t.lab.bodies[0]["model"] == "gpt-6.2-sol"

    t.keys("Escape")
    t.wait("Turn stopped.", 3)
    t.keys("Enter")
    R.wait_for(lambda: len(t.lab.bodies) >= 2)
    assert t.lab.bodies[-1]["model"] == "gpt-6.1-sol"
    assert t.sent()[-1] == "unfinished draft"


@case
def quit_during_a_turn_leaves_promptly(t):
    t.start().plan([bash("sleep 30"), DONE])
    t.type("go", "Enter")
    t.wait("TOOL:bash")
    t.type("/quit", "Enter")
    view = t.wait("EXIT=0", 5)
    assert "--session ui" in view and "-icanon" not in view, view


@case
def terminal_is_restored_when_terminated(t):
    t.start()
    os.kill(t.harness_pid(), signal.SIGTERM)
    view = t.wait("EXIT=", 5)
    assert "-icanon" not in view and "╭" not in view, view


@case
def stopped_reply_is_known_to_the_model(t):
    t.start().plan([text("Half of an idea"), "stall"], OK)
    t.type("go", "Enter")
    t.wait("Half of an idea")
    t.keys("Escape")
    t.wait("Turn stopped.")
    t.ask("go on", OK)
    assert "Half of an idea" in str(t.lab.bodies[-1]["input"]) and "stopped here by the user" in str(t.lab.bodies[-1])


@case
def interrupted_turn_continues_in_place(t):
    t.start().ask("go", [bash("echo one >> once"), DONE], (503, "down"), until="/continue")
    t.plan(OK)
    t.type("/continue", "Enter")
    t.wait("COMPLETE")
    assert (t.wd / "once").read_text() == "one\n" and "Harness recovery" in str(t.lab.bodies[-1]["input"])


@case
def escape_twice_goes_back_and_returns_the_message(t):
    (t.wd / "a").write_text("old")
    t.start().ask("first", OK)
    t.ask(
        "change it badly",
        [call("edit", path="a", edits=[{"oldText": "old", "newText": "new"}]), DONE],
        [text("DONE-BADLY"), DONE],
        until="DONE-BADLY",
    )
    t.wait("READY")
    assert (t.wd / "a").read_text() == "new"
    t.keys("Escape", "Escape")
    view = t.wait("Undo File Edit")
    assert "↶ a" in view, view
    t.keys("Enter")
    t.wait("Undone 1 file edit")
    assert (t.wd / "a").read_text() == "old", (t.wd / "a").read_text()


# --- Writing a message -------------------------------------------------------

@case
def editing_keys_work_as_in_a_shell(t):
    t.start().type("alpha beta gamma")
    for keys, want in [(["C-w"], "alpha beta"), (["C-a", "M-d"], "beta"), (["C-y"], "alpha beta"),
                       (["C-e", "M-b", "C-k"], "alpha"), (["C-u"], "")]:
        t.keys(*keys)
        got = t.editor()
        assert got.split() == want.split() if not want else (got.split() == want.split() or got.startswith(want)), (keys, got)
    t.type("one\\", "Enter")
    t.type("two", "C-j")
    t.type("three")
    assert t.editor() == "one\ntwo\nthree", t.editor()
    t.keys("Up", "Up")
    t.type("X")
    assert "oneX" in t.editor().replace(" ", ""), t.editor()
    t.ask("", OK)
    assert t.sent()[-1] == "oneX\ntwo\nthree", t.sent()


@case
def history_survives_restart_and_is_searchable(t):
    t.start().ask("find the needle", OK)
    t.ask("something else", OK)
    t.start("--session other").keys("Up", "Up")
    assert t.editor() == "find the needle", t.editor()
    t.keys("C-c", "C-r")
    t.type("needle", "Enter")
    assert t.editor() == "find the needle", t.screen()
    assert oct((t.lab.home / ".gap-harness/input-history.jsonl").stat().st_mode)[-3:] == "600"


@case
def at_sign_completes_workspace_files(t):
    (t.wd / "src").mkdir()
    (t.wd / "src/parser.rs").write_text("")
    (t.wd / "my notes.md").write_text("")
    t.start().type("explain @pars")
    assert "src/parser.rs" in t.wait("Files")
    t.keys("Tab")
    t.type("and @notes")
    t.wait("Files")
    t.keys("Enter")
    assert t.editor() == 'explain src/parser.rs and "my notes.md"', t.editor()


@case
def exclamation_mark_runs_a_command_the_model_sees(t):
    t.start().type("!echo from-me; exit 3", "Enter")
    view = t.wait("from-me\n")
    assert "shell  echo from-me; exit 3" in view and "code 3" in view, view
    t.ask("what happened?", OK)
    assert any("from-me" in s and "The user ran" in s for s in t.sent()), t.sent()
    assert "You\n  what happened?" in t.start().wait("what happened?").replace(" \n", "\n").replace("  You", "You")


@case
def large_paste_is_folded_but_sent_whole(t):
    blob = "\n".join(f"row {i}" for i in range(60))
    t.start().type("look: ")
    t.lab.home.joinpath("clip").write_text(blob)
    t.tm("load-buffer", str(t.lab.home / "clip"))
    t.tm("paste-buffer", "-p", "-t", "m")
    t.wait("[Pasted text #1: 60 lines]")
    t.ask("", OK)
    assert t.sent()[-1] == "look: " + blob


@case
def delete_removes_a_folded_paste_without_sending_its_label(t):
    blob = "\n".join(f"row {i}" for i in range(12))
    t.start()
    clip = t.lab.home / "clip"
    clip.write_text(blob)
    t.tm("load-buffer", str(clip))
    t.tm("paste-buffer", "-p", "-t", "m")
    t.wait("[Pasted text #1: 12 lines]")
    t.keys("Home", "Delete")
    t.ask("keep", OK)
    assert t.sent()[-1] == "keep", t.sent()


@case
def external_editor_round_trip(t):
    script = t.lab.home / "ed"
    script.write_text("#!/bin/sh\nread key < /dev/tty\nprintf '%s|edited %s' \"$(cat \"$1\")\" \"$key\" > \"$1\"\n")
    script.chmod(0o755)
    t.start(EDITOR=str(script)).type("draft", "C-g")
    time.sleep(.3)
    t.type("typed", "Enter")
    t.wait("draft|edited typed")
    t.type("!")
    assert t.editor() == "draft|edited typed!"


@case
def full_redraw_keeps_the_session(t):
    t.start().type("draft", "F5")
    time.sleep(2.5)  # A terminal query that goes unanswered gives up after 2 s.
    t.type(" kept")
    assert t.editor() == "draft kept" and "EXIT=" not in t.screen()


@case
def emoji_lines_survive_a_closed_overlay(t):
    t.start().ask("go", [text("\n\n".join(f"row{i} ⚠️ tail{i} ❤️ z{i}" for i in range(20))), DONE])
    for panel in ("/tools", "/theme"):
        t.type(panel, "Enter")
        time.sleep(.4)
        t.keys("Escape")
        time.sleep(.4)
        rows = [row for row in t.screen().splitlines() if re.search(r"row\d+ ", row)]
        # Terminals disagree on the width of these characters, hence the optional second space.
        broken = [row for row in rows if not re.search(r"row(\d+) ⚠️ {1,2}tail\1 ❤️ {1,2}z\1\b", row)]
        assert rows and not broken, broken


@case
def subagent_models_survive_new_sessions_and_model_changes(t):
    saved = t.lab.home / ".gap-harness/subagent-models.json"
    saved.write_text('{"codex": {"fast": "gpt-6.2-mini"}}')

    def session(line):
        t.type("/session", "Enter")
        t.wait(line)
        t.keys("Escape")
    t.start()
    session("all=inherit · worker=inherit · explore=gpt-6.2-mini")
    t.type("/subagent-model gpt-5.3-codex-spark", "Enter")
    t.wait("Global subagent model set to")
    t.type("/subagent-model worker gpt-6.2-codex", "Enter")
    t.wait("Worker subagent model set to")
    t.type("/new", "Enter")
    t.wait("READY")
    session("all=gpt-5.3-codex-spark · worker=gpt-6.2-codex · explore=gpt-6.2-mini")
    t.ask("go", [call("subagent", prompt="look", mode="worker"), DONE], OK, OK)
    assert t.lab.bodies[1]["model"] == "gpt-6.2-codex", [b["model"] for b in t.lab.bodies]
    t.type("/subagent-model clear all", "Enter")
    t.wait("Cleared all custom subagent models")
    session("all=inherit · worker=inherit · explore=inherit")


@case
def message_that_starts_with_a_path_is_a_message(t):
    t.start().ask("/etc/hosts looks wrong", OK)
    assert t.sent()[-1] == "/etc/hosts looks wrong"


# --- Around it ----------------------------------------------------------------

@case
def diff_and_copy(t):
    subprocess.check_call("git init -q && git -c user.name=T -c user.email=t@e.org commit -qm i --allow-empty",
                          shell=True, cwd=t.wd)
    (t.wd / "new.txt").write_text("x")
    t.start().ask("go", [text("**bold** reply"), DONE])
    t.type("/copy", "Enter")
    t.wait("Copied the last reply (14 chars)")
    t.type("/diff", "Enter")
    assert "new.txt" in t.wait("Uncommitted changes")
    t.keys("q")
    t.wait(lambda v: "Uncommitted changes" not in v)


@case
def effort_reaches_the_model(t):
    t.start().type("/effort high", "Enter")
    t.wait("gpt-6.2-sol high")
    t.ask("go", OK)
    assert t.lab.bodies[-1]["reasoning"]["effort"] == "high"
    # Shift+Tab cycles per-model thinking effort and persists it across requests.
    t.keys("BTab")
    t.wait("gpt-6.2-sol xhigh")
    saved = json.loads((t.lab.home / ".gap-harness/model-thinking-levels.json").read_text())
    assert saved["codex/gpt-6.2-sol"] == "xhigh", saved
    t.ask("again", OK)
    assert t.lab.bodies[-1]["reasoning"]["effort"] == "xhigh"


@case
def codex_extended_efforts_match_request_and_model(t):
    t.start()
    for model, levels in [
        ("gpt-6.2-sol", ["ultra", "default"]),
        ("gpt-6.3-astra", ["ultra", "persistent", "default"]),
    ]:
        t.type("/model " + model, "Enter")
        t.wait("Model set to " + model)
        t.type("/effort max", "Enter")
        t.wait(model + " max")
        for level in levels:
            t.keys("BTab")
            t.wait(model + " " + level)
            t.ask("probe " + level, OK)
            body = t.lab.bodies[-1]
            assert body["model"] == model
            if level == "default":
                assert "reasoning" not in body
            else:
                assert body["reasoning"]["effort"] == level


@case
def codex_effort_uses_live_catalog_and_offline_cache(t):
    # Deliberately different from the built-in Sol levels.
    seen = []
    def catalog(handler):
        if not handler.path.startswith("/codex/models?"):
            handler.send_error(404)
            return
        seen.append(handler.path)
        handler.send_response(200)
        handler.end_headers()
        handler.wfile.write(json.dumps({"models": [{
            "slug": "gpt-6.2-sol", "supported_reasoning_levels": [
                {"effort": x} for x in ["low", "ultra", "future_level"]
            ]}]}).encode())

    t.lab.server.RequestHandlerClass.do_GET = catalog
    home = t.lab.home / ".gap-harness"
    saved = home / "model-thinking-levels.json"
    saved.write_text(json.dumps({"codex/gpt-6.2-sol": "off"}))
    t.start()
    t.wait("gpt-6.2-sol default")
    R.wait_for(lambda: list(home.glob("codex-efforts-*.json")))
    assert seen == ["/codex/models?client_version=0.180.0"], seen
    for level in ["low", "ultra", "future_level", "default"]:
        t.keys("BTab")
        t.wait("gpt-6.2-sol " + level)
        assert json.loads(saved.read_text())["codex/gpt-6.2-sol"] == level
        t.ask("probe " + level, OK)
        body = t.lab.bodies[-1]
        if level == "default":
            assert "reasoning" not in body
        else:
            assert body["reasoning"]["effort"] == level
    del t.lab.server.RequestHandlerClass.do_GET
    cache = next(home.glob("codex-efforts-*.json"))
    os.utime(cache, (1, 1))  # Force a refresh against the now unavailable endpoint.
    t.start("--session restarted")
    t.keys("BTab", "BTab")
    t.wait("gpt-6.2-sol ultra")
    t.ask("cached", OK)
    assert t.lab.bodies[-1]["reasoning"]["effort"] == "ultra"
    # A later refresh removes the selected level before the next turn.
    cache.write_text(json.dumps({"gpt-6.2-sol": ["low", "high"]}))
    t.ask("narrowed", OK)
    t.wait("gpt-6.2-sol high")
    assert t.lab.bodies[-1]["reasoning"]["effort"] == "high"


@case
def message_on_the_command_line_and_on_stdin(t):
    t.plan(OK)
    t.start("--session cli 'hello from argv'", wait="COMPLETE")
    assert t.sent()[-1] == "hello from argv"
    t.plan(OK)
    cmd = [str(R.BINARY), "-P", "codex", "-p", "-"]
    out = subprocess.run(cmd, cwd=t.wd, env=t.lab.env, input="from stdin", capture_output=True, text=True, timeout=10)
    assert "COMPLETE" in out.stdout and t.sent()[-1] == "from stdin", out
    out = subprocess.run(cmd[:3], cwd=t.wd, env=t.lab.env, input="", capture_output=True, text=True, timeout=10)
    assert out.returncode == 1 and "needs a terminal" in out.stderr and "\x1b[" not in out.stdout, out


@case
def finished_turn_rings_only_when_nobody_is_looking(t):
    t.tm("kill-server")
    t.start()
    t.tm("pipe-pane", "-t", "m", f"cat > {t.lab.home}/raw")
    t.ask("watching", OK)
    assert b"\x1b]9;" not in (t.lab.home / "raw").read_bytes()
    t.tm("send-keys", "-t", "m", "Escape", "[", "O")  # Focus lost, as terminals report it.
    t.tm("send-keys", "-t", "m", "-H", "1b", "5b", "4f")
    t.ask("away", OK)
    time.sleep(.3)
    assert b"\x1b]9;gap-harness" in (t.lab.home / "raw").read_bytes()


@case
def background_jobs_notify_once_and_keep_draft(t):
    t.start().ask("start a job", [call("bg_task", action="start", command="sleep 3; echo nightly"), DONE], OK, [text("CALLBACK-RECEIVED"), DONE])
    t.wait("READY · Background 1 running")
    t.expect_spinner("BG 1 · ")
    t.type("/jobs", "Enter")
    t.wait("nightly")
    t.keys("Escape")
    t.type("unfinished draft")
    view = t.wait("CALLBACK-RECEIVED")
    assert "unfinished draft" in view and any("[Background task update]" in s for s in t.sent()), t.sent()
    t.start()
    time.sleep(1.4)
    assert len(t.lab.bodies) == 3, t.lab.bodies[-1]


@case
def live_jobs_switch_follow_and_keep_draft(t):
    def job(name):
        return [call("bg_task", action="start", command=(
            f"for i in $(seq 1 80); do seq -f '{name}'-$i'-%04g' 2100; sleep .2; done")), DONE]

    t.start().ask("two jobs", job("alpha"), job("beta"), OK, OK)
    t.wait("Background 2 running")
    t.type("draft while watching")
    t.keys("F2")
    def tail(v):
        return v.partition("Output ─")[2].partition("\n")[2].partition("Esc close")[0]
    view = t.wait(lambda v: "←→/Tab switch" in v and ("alpha-" in tail(v) or "beta-" in tail(v)))
    first, second = ("alpha-", "beta-") if "alpha-" in tail(view) else ("beta-", "alpha-")
    t.wait(lambda v: "Following" in v and first in tail(v))
    t.keys("Right")
    view = t.wait(lambda v: "Following" in v and second in tail(v))
    t.wait(lambda v: tail(v) != tail(view) and second in tail(v))
    t.keys("Home")
    paused = t.wait("Paused")
    def visible_rows(v):
        return [line for line in v.splitlines() if second in line and "seq" not in line]

    # More than the entire 24 KB tail rolls over while reading.
    before = visible_rows(paused)
    assert before, paused
    def size_token(v):
        return v.partition("Output ─")[2].partition("· Paused")[0].strip("─ ")
    updated = t.wait(lambda v: "Paused" in v and size_token(v) != size_token(paused))
    assert before == visible_rows(updated), updated
    t.keys("End", "Right")
    t.wait(lambda v: "Following" in v and first in tail(v))
    t.keys("Escape")
    assert "draft while watching" in t.editor(), t.screen()


@case
def background_hud_distinguishes_running_and_failed(t):
    t.start().ask("mixed", [call("bg_task", action="start", command="exit 3"), DONE],
                  [call("bg_task", action="start", command="sleep 3"), DONE], OK, OK, OK)
    t.wait("READY · Background 1 running · 1 failed")
    t.tm("resize-window", "-t", "m", "-x", "48", "-y", "20")
    t.wait("READY · BG 1 running · 1 failed")
    t.wait("READY · BG 1 failed")
    assert t.title() == f"{t.wd.name} · gap-harness", t.title()


@case
def jobs_command_shows_the_state_and_clears(t):
    t.start().ask("go", [call("bg_task", action="start", command="seq 300; echo LAST-LINE; exit 3"), DONE], OK, OK)
    t.wait("Background 1 failed")
    t.wait("READY")
    assert t.title() == f"{t.wd.name} · gap-harness", t.title()
    ident = json.loads(t.lab.output(0))["id"][:8]
    t.type(f"/jobs status {ident}", "Enter")
    view = t.wait("failed (exit 3)")
    assert "LAST-LINE" in view, view
    # Toggle raw JSON view inside the unified window.
    t.keys("j")
    assert '"failed"' in t.wait("Raw JSON")
    t.keys("Escape")
    # /jobs clear runs with a lightweight notice (no modal Pager to dismiss).
    t.type(f"/jobs clear {ident}", "Enter")
    t.wait(f"Cleared background job #{ident}.")
    t.wait(lambda v: "Background 1 failed" not in v, 4)


@case
def alarms_are_shown_ring_and_can_be_cancelled(t):
    def alarm(message, delay):
        return [call("schedule", action="set", message=message, **{"in": delay}), DONE]

    t.start().type("/schedule", "Enter")
    t.wait("No alarms set")
    t.ask("wake me", alarm("RING-SOON", "4s"), alarm("MUCH-LATER", "3h"), OK, [text("WOKEN-UP"), DONE], until="COMPLETE")
    view = t.screen()
    assert "alarm " in view.splitlines()[-3] + view.splitlines()[-2] and "+1" in view and "schedule  set →" in view, view
    t.type("/schedule", "Enter")
    view = t.wait("Alarms (2)")
    assert "RING-SOON" in view and "MUCH-LATER" in view and "(in " in view, view
    t.keys("Escape")
    t.type("a draft")
    view = t.wait("WOKEN-UP")
    assert t.editor() == "a draft" and "[Alarm ringing]" in view, view
    assert "RING-SOON" in t.sent()[-1] and "MUCH-LATER" not in t.sent()[-1]
    t.keys("C-c")
    # While a turn owns the session, looking and cancelling still work.
    t.plan([bash("sleep 3"), DONE], OK)
    t.type("work", "Enter")
    t.wait("TOOL:bash")
    t.type("/schedule", "Enter")
    ident = next(w for w in t.wait("Alarms (1)").replace("│", " ").split() if len(w) == 8 and all(c in "0123456789abcdef" for c in w))
    t.keys("Escape")
    t.type(f"/schedule cancel {ident[:5]}", "Enter")
    t.wait(f"Cancelled alarm {ident}", 2)
    t.wait("COMPLETE")
    t.wait("READY")
    t.start().type("/schedule", "Enter")
    t.wait("No alarms set")


@case
def alarm_missed_while_closed_rings_on_return(t):
    t.start().ask("wake me", [call("schedule", action="set", message="MISSED-ONE", **{"in": "2s"}), DONE], OK,
                  until="COMPLETE")
    t.type("/quit", "Enter")
    view = t.wait("EXIT=0")
    assert "1 alarm(s) are set and ring only while the session is open" in view.replace("\n", " ").replace("  ", " "), view
    time.sleep(2)
    t.plan([text("BACK-AGAIN"), DONE])
    t.start()
    t.wait("BACK-AGAIN")
    t.wait("READY")
    # File-level undo reports nothing to undo and does not re-ring the alarm.
    t.keys("Escape", "Escape")
    t.wait("Nothing to undo yet")
    time.sleep(1.5)
    assert len(t.lab.bodies) == 1 and t.editor() == "", t.screen()


@case
def goal_check_and_compaction(t):
    goal = "Create stage1 and stage2 and verify both"
    def has_goal(body):
        return any(item.get("role") == "developer" and goal in str(item)
                   for item in body["input"])

    (t.wd / "test_stage.py").write_text("import unittest, os\nclass T(unittest.TestCase):\n def test_stages(self): self.assertTrue(all(map(os.path.exists, ['stage1','stage2'])))\n")
    t.start().ask("/gap " + goal, [bash("touch stage1"), DONE],
                  [text("PRIVATE_DRAFT_one_step_left"), DONE],
                  [bash("touch stage2"), DONE], [bash("python3 -B -m unittest test_stage.py"), DONE],
                  [text("BOTH_VERIFIED"), DONE], [text("[[GAP_APPROVE]]"), DONE],
                  until="BOTH_VERIFIED")
    assert (t.wd / "stage2").exists() and len(t.lab.bodies) == 6
    assert all(has_goal(body) for body in t.lab.bodies)
    assert "PRIVATE_DRAFT" not in t.screen()
    assert "GAP_APPROVE" not in t.screen()
    assert "PRIVATE_DRAFT_one_step_left" in str(t.lab.bodies[2]["input"])
    assert "PRIVATE_DRAFT_one_step_left" not in str(t.lab.bodies[3]["input"])
    for n in range(2):
        t.plan([text(f"SUMMARY_{n}_WITHOUT_GOAL"), DONE])
        t.type("/compact", "Enter")
        t.wait(lambda v: v.count("Compacted ") >= n + 1)
        assert len(t.lab.bodies) == 1
        t.ask(f"verify again {n}", [bash("test -f stage2"), DONE],
              [text("PRIVATE_DRAFT_ok"), DONE], [text(f"VERIFIED_{n}"), DONE],
              until=f"VERIFIED_{n}")
        if n == 0:
            history = str(t.lab.bodies[0]["input"])
            assert "Historical checks" in history and "Unknown · passed" in history
        assert len(t.lab.bodies) == 3 and all(has_goal(body) for body in t.lab.bodies)
    t.keys("C-d")
    t.wait("EXIT=0")
    t.start().ask("status only", OK, [text("STATUS_OK"), DONE], until="STATUS_OK")
    assert len(t.lab.bodies) == 2 and all(has_goal(body) for body in t.lab.bodies)
    t.type("/gap clear", "Enter")
    t.wait("Cleared long-term goal")
    t.ask("ordinary", [text("NORMAL_OK"), DONE], until="NORMAL_OK")
    assert len(t.lab.bodies) == 1 and not has_goal(t.lab.bodies[0])


@case
def goal_change_during_turn(t):
    def delayed():
        time.sleep(1)
        return OK
    t.start().plan(delayed, [text("PRIVATE_DRAFT"), DONE], [text("NEW_GOAL_OK"), DONE])
    t.type("initial request", "Enter")
    R.wait_for(lambda: len(t.lab.bodies) == 1)
    t.type("/gap REPLACEMENT_GOAL", "Enter")
    t.wait("NEW_GOAL_OK")
    assert len(t.lab.bodies) == 3
    for body in t.lab.bodies[1:]:
        assert "REPLACEMENT_GOAL" in str(body["input"][0]), body["input"][0]


@case
def goal_check_cancel(t):
    def reviewing():
        time.sleep(2)
        return [text("SHOULD_NOT_APPEAR"), DONE]

    t.start().plan([text("PRIVATE_DRAFT"), DONE], reviewing)
    t.type("/gap check cancellation", "Enter")
    R.wait_for(lambda: len(t.lab.bodies) == 2)
    t.keys("Escape")
    view = t.wait("Turn stopped.")
    assert "PRIVATE_DRAFT" not in view and "SHOULD_NOT_APPEAR" not in view
    t.wait("READY")
    assert len(t.lab.bodies) == 2


def main():
    names = [a for a in sys.argv[1:] if not a.startswith("-")]
    report, failed = "--report" in sys.argv, []
    for fn in CASES:
        if names and fn.__name__ not in names:
            continue
        with tempfile.TemporaryDirectory() as root:
            term = Term(root)
            try:
                fn(term)
                print("PASS", fn.__name__, flush=True)
            except Exception as error:  # noqa: BLE001 - reported below
                failed.append(fn.__name__)
                shown = str(error) if "-v" in sys.argv else str(error).replace("\n", " ")[:200]
                print("FAIL", fn.__name__, "::", type(error).__name__, shown, flush=True)
                if not report:
                    raise
            finally:
                term.tm("kill-server")
                term.lab.server.shutdown()
    print(f"{len(failed)} failed")
    sys.exit(bool(failed))


if __name__ == "__main__":
    main()
