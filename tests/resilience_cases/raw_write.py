"""Write wire formats, safe rewrites, history, and edit separation."""
import json

from .harness import DONE, OK, call, case

RAW = {'GAP_RAW_WRITE': '1'}


def write(source, status='completed'):
    return {'type': 'response.output_item.done', 'item': {
        'type': 'custom_tool_call', 'name': 'write', 'id': 'ctc_1', 'call_id': 'c',
        'input': source, 'status': status}}


def offered(body):
    return any(t['name'] == 'write' and t['type'] == 'custom' for t in body.get('tools', []))


def calls(body):
    return [i for i in body['input'] if 'call_id' in i]


@case
def raw_write_bytes_and_resume(lab):
    content = '\ufeff测试 "quote"\\n\r\n*** File: other.txt\n*** Verify: echo wrong > ran'
    source = '*** File: docs/a b.md\n' + content
    lab.run([[write(source), DONE], OK])
    assert offered(lab.bodies[0])
    assert sum(t['name'] == 'write' for t in lab.bodies[0]['tools']) == 1
    edit = next(t for t in lab.bodies[0]['tools'] if t['name'] == 'edit')
    assert '"content"' not in json.dumps(edit['parameters'])
    assert (lab.wd / 'docs/a b.md').read_bytes() == content.encode()
    assert not (lab.wd / 'other.txt').exists() and not (lab.wd / 'ran').exists()
    first, result = calls(lab.bodies[-1])
    assert first['input'] == source and first['type'] == 'custom_tool_call' and first['id'] == 'ctc_1'
    assert result['type'] == 'custom_tool_call_output' and result['call_id'] == first['call_id']
    lab.run([OK], GAP_RAW_WRITE='0')
    assert not offered(lab.bodies[0])
    old, output = calls(lab.bodies[0])
    assert old['name'] == 'write' and json.loads(old['arguments']) == {'path': 'docs/a b.md', 'content': content}
    assert output['type'] == 'function_call_output'
    lab.run([OK], **RAW)
    assert calls(lab.bodies[0])[0] == first


@case
def raw_write_safe_rewrite(lab):
    target = lab.wd / 'a.txt'
    target.write_bytes(b'original')
    lab.run([[call('read', path='a.txt'), DONE], [write('*** File: a.txt\nchanged'), DONE], OK], **RAW)
    assert target.read_bytes() == b'changed'
    lab.run([[write('*** File: b.txt\n'), DONE], [write('*** File: b.txt\nsecond'), DONE], OK], sid='created', **RAW)
    assert (lab.wd / 'b.txt').read_bytes() == b'second'


@case
def raw_write_undo_and_permissions(lab):
    lab.run([[write('*** File: x\nabc\n'), DONE], [call('undo'), DONE], OK], **RAW)
    assert 'Wrote x' in calls(lab.bodies[1])[-1]['output']
    assert not (lab.wd / 'x').exists()
    lab.run([[call('subagent', prompt='look', mode='explore'), DONE], OK, OK], sid='reader', **RAW)
    assert [offered(b) for b in lab.bodies] == [True, False, True]


@case
def raw_write_rejects_unsolicited_or_malformed(lab):
    lab.run([[call('write', path='x', content='unsafe'), DONE]], expected=1, sid='wrong-wire')
    assert not (lab.wd / 'x').exists()
    for i, (source, env) in enumerate([('*** File: x\nunsafe', {'GAP_RAW_WRITE': '0'}), ('x\nunsafe', RAW),
                                      ('*** File: x', RAW), ('*** File: x \nunsafe', RAW)]):
        lab.run([[write(source), DONE]], expected=1, sid=f'invalid{i}', **env)
        assert len(lab.bodies) == 1 and not (lab.wd / 'x').exists()


@case
def json_write_and_edit_content_rejected(lab):
    lab.run([[call('write', path='json.txt', content='hello'), DONE], OK], GAP_RAW_WRITE='0')
    assert not offered(lab.bodies[0])
    assert any(t['name'] == 'write' and t['type'] == 'function' for t in lab.bodies[0]['tools'])
    assert (lab.wd / 'json.txt').read_text() == 'hello'
    for i, args in enumerate(({'path': 'bad.txt', 'content': 'bad'},
                              {'files': [{'path': 'bad.txt', 'content': 'bad'}]})):
        lab.run([[call('edit', **args), DONE], OK], sid=f'edit-reject-{i}')
        assert not (lab.wd / 'bad.txt').exists()
        assert 'content' in calls(lab.bodies[-1])[-1]['output'].lower()


@case
def write_rejects_unread_existing_file(lab):
    target = lab.wd / 'unread.txt'
    target.write_text('original')
    lab.run([[write('*** File: unread.txt\nchanged'), DONE], OK])
    assert target.read_text() == 'original'


@case
def generated_batch_and_report(lab):
    paths = [f"carrier{i}" for i in range(4)]
    for name in paths:
        (lab.wd / name).write_bytes(b'\xef\xbb\xbfprice=1\r\n')
    changes = [dict(path=name, before="price=1\n", after="price=2\n" + "a"*3500)
               for name in paths]
    (lab.wd / "patch.json").write_text(json.dumps(changes))
    (lab.wd / "artifact").write_bytes(b'{"ok":true}\n')
    files = [dict(path=name) for name in paths[:3]]
    source = "*** Import: reports/result.json\nartifact"
    lab.run([[call("edit", patchFile="patch.json", files=files, dryRun=True), DONE],
             [call("edit", retry="c_1_0", dryRun=False, verify="echo verified"), DONE],
             [write(source), DONE], [call("undo", action="undo", path="carrier0"), DONE], OK], **RAW)
    assert "Preview only" in lab.output(body=1)
    assert "verified" in lab.output(body=2)
    for name in paths[1:3]:
        assert (lab.wd / name).read_bytes() == b'\xef\xbb\xbfprice=2\r\n' + b'a'*3500
    assert (lab.wd / paths[3]).read_bytes() == b'\xef\xbb\xbfprice=1\r\n'
    assert (lab.wd / "reports/result.json").read_bytes() == b'{"ok":true}\n'
    assert calls(lab.bodies[3])[-2]["input"] == source
    assert (lab.wd / paths[0]).read_bytes() == b'\xef\xbb\xbfprice=1\r\n'


@case
def generated_patch_rejects_drift(lab):
    target = lab.wd / "a"
    target.write_bytes(b"original")
    patch = lab.wd / "patch"
    patch.write_text('[{"path":"a","before":"original","after":"candidate"}]')
    def drift():
        patch.write_text('[{"path":"a","before":"original","after":"different"}]')
        return [call("edit", retry="c_1_0", dryRun=False), DONE]
    lab.run([[call("edit", patchFile="patch", files=[dict(path="a")], dryRun=True), DONE],
             drift, [write("*** Import: a\npatch"), DONE], OK], **RAW)
    assert "changed since preview" in lab.output(body=2)
    assert "new target" in calls(lab.bodies[-1])[-1]["output"]
    assert target.read_bytes() == b"original"


@case
def generated_batch_compact_receipt(lab):
    paths = [f"module{i}" for i in range(4)]
    for name in paths:
        (lab.wd / name).write_bytes(b"old")
    changes = [dict(path=p, before="old", after="b"*3000) for p in paths]
    (lab.wd / "patch").write_text(json.dumps(changes))
    files = [dict(path=p) for p in paths]
    lab.run([[call("edit", patchFile="patch", files=files), DONE], OK])
    out = lab.output()
    assert len(out) < 400 and "edit-output:" in out and "history_ref" in out, out[:400]
    assert "b"*2000 in lab.log().read_text()


@case
def generated_batch_preflight_and_import_guards(lab):
    (lab.wd / "a").write_bytes(b"old")
    (lab.wd / "b").write_bytes(b"unrelated changes")
    changes = [dict(path=p, before="old", after="updated") for p in ("a", "b")]
    (lab.wd / "patch").write_text(json.dumps(changes))
    (lab.wd / "binary").write_bytes(b"bad\0")
    files = [dict(path=p) for p in ("a", "b")]
    lab.run([[call("edit", patchFile="patch", files=files, verify="echo unsafe > ran"), DONE],
             [call("write", path="x", sourceFile="binary"), DONE],
             [call("write", path="y", sourceFile="patch", content="ambiguous"), DONE],
             [call("write", path="z", sourceFile="patch"), DONE],
             [call("write", path="z", content="unread"), DONE], OK], GAP_RAW_WRITE="0")
    assert "base mismatch" in lab.output(body=1)
    assert (lab.wd / "a").read_bytes() == b"old"
    assert (lab.wd / "b").read_bytes() == b"unrelated changes"
    assert all(not (lab.wd / name).exists() for name in ("x", "y", "ran"))
    assert (lab.wd / "z").read_bytes() == (lab.wd / "patch").read_bytes()


@case
def compact_batch_keeps_line_shifts_and_failures(lab):
    files = []
    for i in range(4):
        name = f"src{i}"
        (lab.wd / name).write_bytes(b"old\nkeep\n")
        files.append(dict(path=name, edits=[dict(oldText="old", newText="a"*200 + "\nextra")]))
    lab.run([[call("edit", files=files, verify="echo checked"), DONE], OK])
    receipt = lab.output()
    assert "checked" in receipt and "history_ref" in receipt
    assert "line shift" in receipt and "a"*200 not in receipt
    for entry in files:
        entry["edits"] = [dict(oldText="keep", newText="b"*200)]
    lab.run([[call("edit", files=files, verify="echo failure; exit 1"), DONE], OK], sid="failed")
    assert "failure" in lab.output() and "b"*200 in lab.output()


@case
def patch_manifest_review_apply_undo(lab):
    changes = []
    for i in range(4):
        before = f"minimum = {2495+i}\n"
        after = f"minimum = {2869+i}\n" if i != 3 else "maximum = 1\n"
        name = f"carrier{i}"
        (lab.wd / name).write_bytes(before.encode())
        changes.append(dict(path=name, before=before, after=after))
    (lab.wd / "manifest").write_text(json.dumps(changes))
    def after_review():
        assert (lab.wd / "carrier0").read_bytes() == b"minimum = 2495\n"
        return [call("edit", retry="c_1_0", dryRun=False, verify="echo checked"), DONE]
    lab.run([[call("edit", patchFile="manifest", dryRun=True), DONE], after_review,
             [call("undo", action="undo", path="carrier0"), DONE], OK])
    review = lab.output(body=1)
    assert all(s in review for s in ("3x", "unique carrier3", "2495", "2869", "history_ref")), review
    assert "===" not in review and "checked" in lab.output(body=2)
    assert "Applied patchFile targets" in lab.log().read_text()
    for i, entry in enumerate(changes):
        expected = entry["before"] if i == 0 else entry["after"]
        assert (lab.wd / entry["path"]).read_bytes() == expected.encode()


@case
def patch_manifest_scope_and_limit(lab):
    (lab.wd / "a").write_bytes(b"old")
    (lab.home / "outside").write_bytes(b"old")
    def change(name):
        return dict(path=name, before="old", after="changed")
    manifests = [[change("a"), change("../outside")],
                 [change("a"), change("./a")],
                 [change(str(i)) for i in range(21)],
                 [change("a"), change("missing")], []]
    plan = []
    for i, entries in enumerate(manifests):
        (lab.wd / str(i)).write_text(json.dumps(entries))
        plan.append([call("edit", patchFile=str(i), verify="echo unsafe > ran"), DONE])
    lab.run(plan + [OK])
    assert (lab.wd / "a").read_bytes() == (lab.home / "outside").read_bytes() == b"old"
    assert not (lab.wd / "ran").exists()
    assert "workspace" in lab.output(body=1) and "duplicate path" in lab.output(body=2)
    assert "1..=20" in lab.output(body=3)


@case
def patch_manifest_preview_recall_and_drift(lab):
    target = lab.wd / "data"
    target.write_bytes(b"old")
    patch = lab.wd / "patch.json"
    patch.write_text(json.dumps([dict(path="data", before="old",
                                      after="x" * 12000 + "MIDDLE-ONLY" + "y" * 12000)]))
    def recall():
        preview = lab.output()
        assert "MIDDLE-ONLY" not in preview and "Patch review" in preview
        args, _ = json.JSONDecoder().raw_decode(preview.rsplit("history_ref(", 1)[1])
        assert args["entryId"].startswith("edit-output:")
        return [call("history_ref", entryId=args["entryId"], pattern="MIDDLE-ONLY"), DONE]
    def drift():
        patch.write_text(json.dumps([dict(path="data", before="old", after="changed later")]))
        return [call("edit", retry="c_1_0", dryRun=False), DONE]
    lab.run([[call("edit", patchFile="patch.json", dryRun=True), DONE], recall, drift, OK])
    assert "MIDDLE-ONLY" in lab.output(body=2)
    assert "changed since preview" in lab.output()
    assert target.read_bytes() == b"old"


@case
def independent_patch_retries_after_report(lab):
    previews, commits = [], []
    for i in range(5):
        path = f"module{i}"
        (lab.wd / path).write_bytes(b"old")
        (lab.wd / f"patch{i}").write_text(json.dumps([dict(path=path, before="old", after=f"new{i}")]))
        previews.append(call("edit", patchFile=f"patch{i}", dryRun=True))
        commits.append(call("edit", retry=f"c_1_{i}", dryRun=False))
    proc = lab.run([previews + [DONE], [write("*** File: report\nsummary"), DONE],
                    commits[:4] + [DONE], [commits[4], DONE], OK])
    assert json.loads(proc.stdout.splitlines()[-1])["telemetry"]["edit_errors"] == 0
    for i in range(5):
        assert (lab.wd / f"module{i}").read_bytes() == f"new{i}".encode(), lab.output()


@case
def invalid_retry_telemetry(lab):
    proc = lab.run([[call("edit", retry="missing", dryRun=False),
                     call("edit", retry="missing", dryRun=False), DONE],
                    [call("edit", retry="missing", dryRun=False), DONE], OK])
    assert json.loads(proc.stdout.splitlines()[-1])["telemetry"]["edit_errors"] == 3


@case
def patch_retry_batch_rechecks_each_original(lab):
    for name in ("a", "b"):
        (lab.wd / name).write_bytes(b"old")
        (lab.wd / f"{name}.json").write_text(json.dumps([
            dict(path=name, before="old", after="updated")]))
    def drift():
        (lab.wd / "b").write_bytes(b"outside change")
        return [call("edit", retry="c_1_0", dryRun=False),
                call("edit", retry="c_1_1", dryRun=False, verify="echo unsafe > ran"), DONE]
    proc = lab.run([[call("edit", patchFile="a.json", dryRun=True),
                     call("edit", patchFile="b.json", dryRun=True), DONE],
                    drift, [call("edit", retry="c_1_0", dryRun=False), DONE], OK])
    assert (lab.wd / "a").read_bytes() == b"updated"
    assert (lab.wd / "b").read_bytes() == b"outside change"
    assert not (lab.wd / "ran").exists()
    assert "base mismatch" in lab.output(body=2)
    assert "already used" in lab.output()
    assert json.loads(proc.stdout.splitlines()[-1])["telemetry"]["edit_errors"] == 2
