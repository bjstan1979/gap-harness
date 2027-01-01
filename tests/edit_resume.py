"""Offline subprocess regression for a partial reread after a completed turn."""
import tempfile

from custom_provider import Lab, delta, tool


def run(lab, sid, *calls):
    lab.alpha.steps = [[tool(name, call_id=f"op{i}", **args), delta("tool_calls")]
                       for i, (name, args) in enumerate(calls)]
    events = lab.ask("alpha/think", sid=sid)
    assert events[-1]["status"] == "completed"
    return [e for e in events if e["type"] == "tool_end"]


def case(lab, name, change, allowed):
    path = lab.wd / name
    path.write_text("one\ntwo\nthree\nfour\n")
    read = ("read", {"path": name, "offset": 3, "limit": 2})
    initial = read if change == "partial" else ("read", {"path": name})
    patch = {"oldText": "four", "newText": "FOUR"} if change == "text" else {
        "afterLine": 4, "newText": "five"}
    first = run(lab, name, initial, ("edit", {"files": [
        {"path": name, "edits": [patch]}, {"path": name + ".new", "content": "ok"}]}))
    assert not any(e["isError"] for e in first), first
    if change == "external":
        path.write_text(path.read_text().replace("one", "other"))
    before = path.read_text()
    edit = ("edit", {"path": name, "edits": [{"startLine": 1, "newText": "ONE"}]})
    if change == "rewrite":
        edit = ("edit", {"path": name, "content": "replacement"})
    calls = [edit] if change == "blind" else [read, edit]
    events = run(lab, name if change != "other" else "different", *calls)
    assert events[-1]["isError"] != allowed, events
    assert path.read_text() == (before.replace("one", "ONE") if allowed else before)
    print("PASS", change)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        lab.env["GAP_STABLE_VIEWS"] = "0"
        for test in ["append", "text", "partial", "external", "blind", "rewrite", "other"]:
            case(lab, test, test, test in ("append", "text"))
