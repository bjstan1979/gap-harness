"""Offline CLI: echo actual read receipts through a mock provider."""
import re
import tempfile

from custom_provider import Lab, delta, tool
from edit_resume import run
from edit_recovery import cancelled


def call(name, ident, **args):
    return [tool(name, call_id=ident, **args), delta('tool_calls')]


def view(body, ident):
    text = next(m['content'] for m in body['messages'] if m.get('tool_call_id') == ident)
    return re.search(r', view (V[0-9a-f]{32})\)', text.splitlines()[0])[1]


def patch(body, ident, source, **op):
    return call('edit', ident, path='a', view=view(body, source), edits=[{'newText': 'NEW', **op}])


def check(lab, sid, steps, failures):
    lab.alpha.steps = steps.copy()
    events = lab.ask('alpha/think', sid=sid)
    results = [e['isError'] for e in events if e['type'] == 'tool_end']
    assert results == failures, (sid, results, [m for m in lab.alpha.bodies()[-1]['messages'] if m['role'] == 'tool'])
    print('PASS', sid)


def main(lab):
    path = lab.wd / 'a'
    path.write_text('alpha\nbeta\ntarget\ndelta\n')
    edit = dict(path='a', edits=[dict(startLine=3, newText='NEW')])
    lab.env['GAP_STABLE_VIEWS'] = '0'
    events = run(lab, 'off', ('read', {'path': 'a'}), ('edit', dict(edit, view='invalid')))
    assert events[-1]['isError']
    body = lab.alpha.bodies()[-1]
    assert ', view ' not in next(m['content'] for m in body['messages'] if m.get('tool_call_id') == 'op0')
    assert 'view' not in next(t['function']['parameters']['properties'] for t in body['tools'] if t['function']['name'] == 'edit')
    lab.env['GAP_STABLE_VIEWS'] = '1'
    check(lab, 'ranges', [
        call('read', 'first', path='a', limit=2),
        call('read', 'second', path='a', offset=3),
        lambda b: patch(b, 'outside', 'first', startLine=3),
        lambda b: patch(b, 'mixed', 'second', startLine=3, replaceAll=False),
        lambda b: call('edit', 'alias', view=view(b, 'second'), path='./a', edits=edit['edits']),
        lambda b: call('edit', 'preview', view=view(b, 'second'), dryRun=True, **edit),
        call('edit', 'apply', retry='preview', dryRun=False, verify='true'),
        lambda b: patch(b, 'expired', 'first', startLine=1),
    ], [False, False, True, True, True, False, False, True])
    assert path.read_text() == 'alpha\nbeta\nNEW\ndelta\n'
    body = lab.alpha.bodies()[-1]
    assert 'view' in next(t['function']['parameters']['properties'] for t in body['tools'] if t['function']['name'] == 'edit')
    check(lab, 'shift', [
        call('read', 'old', path='a'),
        call('edit', 'insert', path='a', edits=[dict(beforeLine=2, newText='inserted')]),
        lambda b: patch(b, 'stale', 'old', startLine=3),
        call('read', 'new', path='a'),
        lambda b: patch(b, 'fresh', 'new', startLine=4, newText='correct'),
    ], [False, False, True, False, False])
    assert path.read_text() == 'alpha\ninserted\nbeta\ncorrect\ndelta\n'
    before = path.read_bytes()

    def external(body):
        path.write_bytes(b'external\n' + before)
        return patch(body, 'changed', 'base', startLine=1)

    def restore(body):
        path.write_bytes(before)
        return patch(body, 'restored', 'base', startLine=1)

    check(lab, 'external', [call('read', 'base', path='a'), external, restore], [False, True, True])
    assert path.read_bytes() == before
    path.write_text('short\n' + 'x' * 2100 + '\nend\n')
    check(lab, 'long', [call('read', 'lines', path='a'),
                        lambda b: patch(b, 'hole', 'lines', startLine=1, endLine=3),
                        lambda b: patch(b, 'end', 'lines', startLine=3)], [False, True, False])
    path.write_text('')
    check(lab, 'empty', [call('read', 'blank', path='a'),
                         lambda b: patch(b, 'add', 'blank', afterLine=0)], [False, False])
    assert path.read_text().strip() == 'NEW'
    cancelled(lab, 'bom', True, b'\xef\xbb\xbfone\r\ntwo\r\nthree')
    cancelled(lab, 'mixed', False, b'one\r\ntwo\nthree\n')


def automatic(lab):
    lab.env.pop('GAP_STABLE_VIEWS', None)
    path = lab.wd / 'a'
    path.write_text('alpha\nbeta\ntarget\ndelta\n')
    change = dict(path='a', edits=[dict(startLine=3, newText='NEW')])
    check(lab, 'automatic', [
        call('read', 'part1', path='a', limit=2),
        call('read', 'part2', path='a', offset=3),
        call('edit', 'joined', path='a', edits=[dict(startLine=2, endLine=3, newText='bad')]),
        call('edit', 'inject', **change, view='fake'),
        call('edit', 'insert', path='a', edits=[dict(beforeLine=2, newText='inserted')]),
        call('edit', 'stale', **change),
        call('read', 'fresh', path='a'),
        call('edit', 'preview', path='a', edits=[dict(startLine=4, newText='NEW')], dryRun=True),
        call('edit', 'apply', retry='preview', dryRun=False, verify='true'),
    ], [False, False, True, True, False, True, False, False, False])
    assert path.read_text() == 'alpha\ninserted\nbeta\nNEW\ndelta\n'
    body = lab.alpha.bodies()[-1]
    assert 'view' not in next(t['function']['parameters']['properties'] for t in body['tools'] if t['function']['name'] == 'edit')
    reads = [m['content'] for m in body['messages'] if m.get('tool_call_id') in ('part1', 'part2', 'fresh')]
    assert len(reads) == 3 and all(', view ' not in text for text in reads), reads
    check(lab, 'samewave', [[tool('read', call_id='r', path='a'),
                             tool('edit', index=1, call_id='e', **change), delta('tool_calls')]], [False, True])
    assert path.read_text() == 'alpha\ninserted\nbeta\nNEW\ndelta\n'
    path_b = lab.wd / 'b'
    path_b.write_text('one\ntwo\nthree\n')
    check(lab, 'batch_auto', [
        call('read', 'rb1', path='b', limit=1),
        call('read', 'rb2', path='b', offset=2),
        call('edit', 'batch_joined', files=[dict(path='b', edits=[dict(startLine=1, endLine=2, newText='bad')])]),
        call('edit', 'batch_mixed_joined', files=[dict(path='b', edits=[dict(startLine=1, endLine=2, newText='bad'), dict(oldText='three', newText='THREE')])]),
        call('edit', 'batch_mixed_ok', files=[dict(path='b', edits=[dict(startLine=2, newText='TWO'), dict(oldText='three', newText='THREE')])]),
        call('edit', 'batch_stale', files=[dict(path='b', edits=[dict(startLine=3, newText='x')])]),
    ], [False, False, True, True, False, True])
    assert path_b.read_text() == 'one\nTWO\nTHREE\n'
    check(lab, 'auto_recovery', [
        call('edit', 'missing', **change),
        call('read', 'reread', path='a'),
        call('edit', 'recover', retry='missing'),
    ], [True, False, False])
    assert path.read_text() == 'alpha\ninserted\nNEW\nNEW\ndelta\n'


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as root:
        lab = Lab(root)
        main(lab)
        automatic(lab)
