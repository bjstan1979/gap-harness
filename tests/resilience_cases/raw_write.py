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
