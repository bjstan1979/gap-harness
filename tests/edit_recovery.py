"""Offline CLI regressions for short unread gaps, drafts and clean cancellation."""
import json
import tempfile
from edit_resume import Lab, run


def tail(lab, name, retry, ok=True, replacement="new"):
    path = lab.wd / name
    before = "a\nb\nc\nd\ne\n"
    path.write_text(before)
    patch = {"path": name, "edits": [
        {"startLine": 1, "endLine": 5, "newText": replacement},
        {"startLine": 3, "endLine": 5, "newText": ""},
    ]}
    initial = ("read", {"path": name, "limit": 2})
    events = run(lab, name, initial, ("edit", patch), ("edit", dict(retry, retry="op1")))
    assert events[1]["isError"] and events[2]["isError"] != ok, events
    body = lab.alpha.bodies()[-2]
    result = next(m["content"] for m in body["messages"] if m["role"] == "tool"
                  and m["tool_call_id"] == "op1")
    assert 'retry="op1"' in result and "3 | c" in result and "5 | e" in result, result
    assert path.read_text() == ("new\n" if ok else before)
    print("PASS", name)


def wait_then_retry(lab):
    path = lab.wd / "waiting"
    path.write_text("one\ntwo\n")
    edit = {"path": "waiting", "edits": [{"afterLine": 1, "newText": "added"}]}
    events = run(lab, "waiting", ("edit", edit), ("subagent", {"action": "wait"}),
                 ("read", {"path": "waiting"}), ("edit", {"retry": "op0"}))
    assert [e["isError"] for e in events] == [True, False, False, False], events
    assert path.read_text() == "one\nadded\ntwo\n"
    print("PASS wait then retry")


def cancelled(lab, name, allowed, source=b"one\r\ntwo\r\nthree\r\n"):
    path = lab.wd / name
    path.write_bytes(source)
    run(lab, name, ("read", {"path": name, "limit": 1 if name == "partial" else 3}))
    # Model a clean, persisted cancellation. Older journals lack line stamps.
    journal = next(lab.home.rglob(name + ".jsonl"))
    rows = journal.read_text().splitlines()
    end = json.loads(rows[-1])
    assert end["type"] == "run"
    end["status"] = "cancelled"
    end.pop("line_stamps", None)
    journal.write_text("\n".join(rows[:-1] + [json.dumps(end)]) + "\n")
    if name == "changed":
        path.write_bytes(source.replace(b"one", b"other"))
    if name == "converted":
        path.write_bytes(source.replace(b"\r\n", b"\n"))
    before = path.read_bytes()
    edit = {"path": name, "edits": [{"afterLine": 2, "newText": "added"}]}
    if name == "rewrite":
        edit = {"path": name, "content": "blind overwrite"}
    events = run(lab, name, ("edit", edit))
    assert events[-1]["isError"] != allowed, events
    eol = b"\r\n" if b"\r\n" in source else b"\n"
    expected = before.replace(b"three", b"added" + eol + b"three") if allowed else before
    assert path.read_bytes() == expected, (name, path.read_bytes(), expected)
    print("PASS cancelled", name)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        wait_then_retry(lab)
        lab.env["GAP_STABLE_VIEWS"] = "0"
        tail(lab, "gap", {})
        tail(lab, "clear", {"fixes": [{"file": 1, "op": 2, "removeField": "endLine", "startLine": None}]})
        tail(lab, "conflict", {}, False, "new\nc\nd\ne")
        for case in ("same", "changed", "partial", "rewrite", "converted"):
            cancelled(lab, case, case == "same")
        cancelled(lab, "lf", True, b"one\ntwo\nthree\n")
        cancelled(lab, "bom", True, b"\xef\xbb\xbfone\r\ntwo\r\nthree")
        cancelled(lab, "mixed", False, b"one\r\ntwo\nthree\n")
