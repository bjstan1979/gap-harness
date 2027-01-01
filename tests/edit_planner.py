"""Offline CLI checks for the original-coordinate edit planner."""
import itertools
import tempfile
from edit_resume import Lab, run


def overlap(lab):
    path = lab.wd / "sample"
    initial = "\ufeff甲\r\nb\nc\r\nd\ne".encode()
    expected = "\ufeff甲改\r\nB\nC\r\nD\nE".encode()
    # All three alternatives describe the same original region. Several
    # changed lines agree, others appear unchanged in overlapping context.
    changes = [
        dict(startLine=1, endLine=5, newText="甲改\nb\nC\nd\nE"),
        dict(oldText="甲\nb\nc\nd\ne", newText="甲\nB\nc\nD\ne"),
        dict(startLine=2, endLine=4, newText="B\nC\nd"),
    ]
    for i, order in enumerate(itertools.permutations(changes)):
        path.write_bytes(initial)
        result = run(lab, f"combined-{i}", ("read", {"path": path.name}),
                     ("edit", {"path": path.name, "edits": list(order)}))[-1]
        assert not result["isError"] and path.read_bytes() == expected, (result, path.read_bytes())
    print("PASS mixed locators and EOL, all six permutations")


def blocked(lab):
    path = lab.wd / "sample"
    base = "a\nb\nc\nd\n"
    cases = [
        ("A\nb\nC\nd", "a\nb\nconflict\nd"),
        ("b\na\nc\nd", "a\nB\nc\nd"),
        ("A\nb\nc", "a\nb\nC\nd"),
    ]
    for i, values in enumerate(cases):
        for j, order in enumerate(itertools.permutations(values)):
            path.write_text(base)
            new = lab.wd / f"unpublished-{i}-{j}"
            new.write_text("original")
            files = [{"path": new.name, "edits": [{"oldText": "original", "newText": "must not appear"}]},
                     {"path": path.name, "edits": [dict(startLine=1, endLine=4, newText=v) for v in order]}]
            result = run(lab, f"blocked-{i}-{j}", ("read", {"path": path.name}),
                         ("edit", {"files": files}))[-1]
            assert result["isError"] and path.read_text() == base and new.read_text() == "original", result
    print("PASS conflicting replacements, moves, uncertain alignment, no partial writes")


def repair(lab):
    left, right = lab.wd / "left", lab.wd / "right"
    left.write_text("one\ntwo\n")
    right.write_text("repeat\nmore\nrepeat\n")
    (lab.wd / "created").write_text("before")
    files = [{"path": "created", "edits": [{"oldText": "before", "newText": "ok"}]},
             {"path": "left", "edits": [{"oldText": "missing1", "newText": "ONE"},
                                        {"oldText": "missing2", "newText": "TWO"}]},
             {"path": "right", "edits": [{"oldText": "repeat", "newText": "done"}]}]
    fixes = [{"file": 2, "op": 1, "oldText": "one"}, {"file": 2, "op": 2, "oldText": "two"},
             {"file": 3, "op": 1, "nearLine": 3}]
    rejected = run(lab, 'ambiguous-target', ('edit', {'files': files}),
                   ('edit', {'retry': 'op0', 'oldText': 'one'}))
    assert 'No unique failed operation' in str(rejected[-1]), rejected
    assert (lab.wd / 'created').read_text() == 'before'
    result = run(lab, "repair", ("edit", {"files": files}), ("edit", {"retry": "op0", "fixes": fixes}))
    assert [e["isError"] for e in result] == [True, False], result
    prompt = lab.alpha.bodies()[-2]["messages"]
    failure = next(m["content"] for m in prompt if m["role"] == "tool" and m["tool_call_id"] == "op0")
    for label in ("file 2", "op 1", "op 2", "file 3", "Ambiguous", "fixes"):
        assert label in failure, failure
    assert (lab.wd / "created").read_text() == "ok"
    assert left.read_text() == "ONE\nTWO\n" and right.read_text() == "repeat\nmore\ndone\n"
    print("PASS three independent problems, two files, one repair request")

    files = files[:2]
    files[0]['edits'][0].update(oldText='ok', newText='updated')
    files[1]['edits'][0].update(oldText='ONE', newText='first')
    files[1]['edits'][1].update(newText='second')
    result = run(lab, 'direct', ('edit', {'files': files}),
                 ('edit', {'retry': 'op0', 'oldText': 'still missing'}),
                 ('edit', {'retry': 'op1', 'oldText': 'TWO'}))
    assert [e['isError'] for e in result] == [True, True, False], result
    assert left.read_text() == 'first\nsecond\n' and (lab.wd / 'created').read_text() == 'updated'
    print('PASS chained direct retry targets file 2, operation 2')


def withheld(lab):
    # Abandoned or truncated diagnostic text cannot grant read coverage.
    for sid in ("abandoned", "bounded"):
        target = lab.wd / sid
        target.write_text("first\nsecret\n")
        initial = ("read", {"path": sid, "limit": 1})
        files = [{"path": sid, "edits": [dict(startLine=1, endLine=2, newText="new")]}]
        if sid == "abandoned":
            files.append({"path": sid, "edits": [dict(oldText="first", newText="duplicate path")]})
        else:
            for i in range(5):
                path = lab.wd / f"large-{i}"
                path.write_text(("x" * 800 + "\n") * 5)
                files.append({"path": path.name, "edits": [dict(oldText="x" * 800, newText="y")]})
        probe = ("edit", {"path": sid, "edits": [dict(startLine=2, newText="no")]})
        events = run(lab, sid, initial, ("edit", {"files": files}), probe)
        assert [e["isError"] for e in events] == [False, True, True], events
        assert target.read_text() == "first\nsecret\n"
        if sid == "bounded":
            assert "Report too long" in events[1]["output"], events
    print("PASS dropped and truncated diagnostics preserve read guards")


def append_indentation(lab):
    cases = [
        ('            ', '"actor": self.actor,', '            "is_subagent": self.is_subagent,\n            "succeeded": self.succeeded,'),
        ('    ', 'run()', '    save()'),
        ('\t', 'run()', '\tif ready:\n\t\tsave()'),
    ]
    for i, (indent, anchor, added) in enumerate(cases):
        path = lab.wd / 'sample'
        source = f'if ready:\r\n{indent}{anchor}\r\n'
        path.write_bytes(source.encode())
        edit = dict(oldText=anchor, newText=anchor + '\n' + added)
        result = run(lab, f'indent-{i}', ('edit', dict(path=path.name, edits=[edit])))[-1]
        expected = source + added.replace('\n', '\r\n') + '\r\n'
        assert not result['isError'] and path.read_bytes() == expected.encode(), (result, path.read_bytes())
        if i:
            compile(path.read_bytes(), str(path), 'exec')
    # A changed first line, as in the original telemetry edit. A fully
    # indented anchor also lets a caller specify deeper nesting exactly.
    for i, (source, old, new, expected) in enumerate([
        ('    "requests": 5,', '"requests": 5,', '"requests": 6,\n    "successful": 5,',
         '    "requests": 6,\n    "successful": 5,'),
        ('    run()', '    run()', '    if ready:\n        run()', '    if ready:\n        run()'),
        ('    run()', 'run()', 'start()\nif ready:\n    run()', '    start()\n    if ready:\n        run()'),
    ]):
        path.write_text(source)
        edit = dict(oldText=old, newText=new)
        result = run(lab, f'block-{i}', ('edit', dict(path=path.name, edits=[edit])))[-1]
        assert not result['isError'] and path.read_text() == expected, (result, path.read_bytes())
    print('PASS explicit and relative indentation in single-line expansions')


def chain(lab):
    path = lab.wd / "chain"
    original = "group\nitem\nend\nitem\n"
    path.write_text(original)
    # A missing anchor can legitimately depend on an earlier change, but
    # chaining must not silently disambiguate a separate repeated target.
    edits = [dict(oldText="group\nitem", newText="group\nadded"),
             dict(oldText="added", newText="updated"),
             dict(oldText="item", newText="changed")]
    result = run(lab, "chain", ("edit", {"path": path.name, "edits": edits}))[-1]
    assert result["isError"] and path.read_text() == original, result
    print("PASS ambiguous original stays blocked despite sequential interpretation")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        append_indentation(lab)
        overlap(lab)
        blocked(lab)
        repair(lab)
        withheld(lab)
        chain(lab)
