"""Exercise the stdio API using two disposable sessions, Foot and FFmpeg."""
import json
from pathlib import Path
import subprocess as sp
import tempfile
import time
import uuid

binary = Path(__file__).resolve().parents[1] / 'target/release/wayroom'
a, b = ['qa-' + uuid.uuid4().hex[:12] for _ in range(2)]
server = sp.Popen([binary, 'mcp'], stdin=sp.PIPE, stdout=sp.PIPE, text=True)


def rpc(method, **params):
    print(json.dumps(dict(jsonrpc='2.0', id=1, method=method, params=params)),
          file=server.stdin, flush=True)
    return json.loads(server.stdout.readline())['result']


def call(tool, fail=False, **args):
    result = rpc('tools/call', name='wayroom_' + tool, arguments=args)
    assert bool(result.get('isError')) == fail, str(result)[:400]
    if not fail:
        return json.loads(result['content'][0]['text'])


def video(path):
    out = sp.check_output(['ffprobe', '-v', 'error', '-select_streams', 'v:0',
                           '-show_entries', 'stream=codec_name,nb_frames', '-of', 'json', path])
    stream = json.loads(out)['streams'][0]
    assert stream['codec_name'] == 'h264' and int(stream['nb_frames']) > 0, stream


def spawn(title):
    win = call('spawn', command=['foot', '-T', title, 'sh'], wait_ms=5000)['new_windows'][0]
    return win['id']


try:
    rpc('initialize', protocolVersion='2024-11-05', capabilities={})
    tools = rpc('tools/list')['tools']
    assert {'wayroom_session', 'wayroom_record'} <= {tool['name'] for tool in tools}
    record = next(tool for tool in tools if tool['name'] == 'wayroom_record')
    for key in ('clean', 'no_cursor', 'no_title', 'no_actions'):
        assert record['inputSchema']['properties'][key]['default'] is False
    call('session', action='create', name='../bad', fail=True)
    call('session', action='select', name=b, fail=True)
    with tempfile.TemporaryDirectory() as tmp:
        first, second, last = [str(Path(tmp, f'{i}.mp4')) for i in range(3)]
        assert call('session', action='create', name=a)['selected'] == a
        one = spawn(a)
        call('record', action='start', path='relative.mp4', fail=True)
        call('record', action='start', path=tmp+'/missing/video.mp4', fail=True)
        call('record', action='start', path=first, fps=0, fail=True)
        call('record', action='start', path=first, id=999, encoder='cpu', fail=True)
        assert call('record', action='start', path=first, id=one, encoder='cpu')['recording']
        call('record', action='start', path=second, fail=True)
        call('session', action='stop', name=a, fail=True)
        call('act', id=one, actions=[dict(action='type', text='echo hello', submit=True)], capture=False)
        call('session', action='create', name=b)
        assert not call('status')['windows']
        assert call('record', action='status')['state'] == 'idle'
        assert spawn(b) == one
        assert {a, b} <= set(call('session', action='list')['sessions'])
        call('record', action='start', path=second, clean=True, fps=15, duration=1, encoder='cpu')
        call('session', action='select', name=a)
        assert call('status')['windows'][0]['title'] == a
        assert call('record', action='stop')['path'] == first
        video(first)
        call('record', action='start', path=first, fail=True)
        call('session', action='select', name=b)
        for _ in range(60):
            if call('record', action='status')['state'] == 'finished':
                break
            time.sleep(.1)
        else:
            raise AssertionError('timed recording did not finish')
        video(second)
        stopped = call('session', action='stop', name=a)
        assert a not in stopped['sessions'] and stopped['selected'] == b
        call('session', action='select', name=a, fail=True)
        call('record', action='start', path=last, no_title=True, no_actions=True, encoder='cpu')
        server.stdin.close()
        assert server.wait(timeout=10) == 0
        video(last)
        print('PASS: independent sessions, live input, parallel recordings, stop, duration and EOF')
finally:
    if not server.stdin.closed:
        server.stdin.close()
    server.wait(timeout=10)
    for name in (a, b):
        sp.run([binary, 'session', 'stop', name], stderr=sp.DEVNULL)
