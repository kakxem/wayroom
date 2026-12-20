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


def video(path, expected_seconds=None):
    out = sp.check_output(['ffprobe', '-v', 'error', '-select_streams', 'v:0',
                           '-show_entries', 'stream=codec_name,width,height,pix_fmt,nb_frames,duration', '-of', 'json', path])
    stream = json.loads(out)['streams'][0]
    assert stream['codec_name'] == 'h264' and int(stream['nb_frames']) > 0, stream
    assert (stream['width'], stream['height'], stream['pix_fmt']) == (1280, 720, 'yuv420p'), stream
    if expected_seconds is not None:
        assert abs(float(stream['duration']) - expected_seconds) < 0.001, stream


def spawn(title):
    win = call('spawn', command=['foot', '-T', title, 'sh'], wait_ms=5000)['new_windows'][0]
    return win['id']


try:
    rpc('initialize', protocolVersion='2024-11-05', capabilities={})
    tools = rpc('tools/list')['tools']
    assert {'wayroom_session', 'wayroom_record', 'wayroom_wait_for_detach'} <= {tool['name'] for tool in tools}
    record = next(tool for tool in tools if tool['name'] == 'wayroom_record')
    for key in ('clean', 'no_cursor', 'no_title', 'no_actions'):
        assert record['inputSchema']['properties'][key]['default'] is False
    call('session', action='create', name='../bad', fail=True)
    call('session', action='select', name=b, fail=True)
    with tempfile.TemporaryDirectory() as tmp:
        first, second, last = [str(Path(tmp, f'{i}.mp4')) for i in range(3)]
        assert call('session', action='create', name=a)['selected'] == a
        one = spawn(a)
        assert call('wait_for_detach', id=one) == dict(ok=True, attached=False, id=one)
        wait = [binary, '--session', a, 'wait', '--detached', str(one)]
        assert json.loads(sp.check_output(wait)) == dict(ok=True, attached=False, id=one)
        for flag in ('--app-id', '--title'):
            assert sp.run([*wait, flag, a], capture_output=True).returncode == 2
        call('wait_for_detach', id=one, timeout_ms=0, fail=True)
        call('wait_for_detach', id=999, fail=True)
        # Foot reports actual button press, intermediate motion and release
        # through SGR mouse mode. The bad action must release both inputs.
        events = Path(tmp, "events")
        raw = call("spawn", command=["foot", "-T", "events", "sh", "-c",
            r'stty raw -echo; printf "\033[?1002h\033[?1006h"; cat > "$1"',
            "sh", str(events)], wait_ms=5000)["new_windows"][0]["id"]
        call("act", id=raw, actions=[
            dict(action="wait", ms=300), dict(action="key_down", key="Ctrl"),
            dict(action="mouse_down", x=40, y=40),
            dict(action="move", x=400, y=100, steps=8, step_delay_ms=25),
            dict(action="invalid")], capture=False, fail=True)
        call("act", id=raw, actions=[dict(action="key", key="a"),
            dict(action="wait", ms=200)], capture=False)
        data = events.read_bytes()
        assert data.count(b"M") > 2 and b"m" in data and data.endswith(b"a"), data
        call("close", id=raw)
        call('record', action='start', path='relative.mp4', fail=True)
        call('record', action='start', path=tmp+'/missing/video.mp4', fail=True)
        call('record', action='start', path=first, fps=0, fail=True)
        call('record', action='start', path=first, id=999, encoder='cpu', fail=True)
        call('record', action='start', path=first, codec='av1', encoder='cpu', fail=True)
        assert call('record', action='start', path=first, id=one, encoder='cpu')['recording']
        call('record', action='start', path=second, fail=True)
        call('session', action='stop', name=a, fail=True)
        call('act', id=one, actions=[dict(action='type', text='echo hello', submit=True)], capture=False)
        call('session', action='create', name=b)
        assert not call('status')['windows']
        assert call('record', action='status')['state'] == 'idle'
        assert spawn(b) == one
        assert {a, b} <= set(call('session', action='list')['sessions'])
        call('record', action='start', path=second, clean=True, fps=1, duration=1, encoder='cpu')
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
        video(second, expected_seconds=1)
        # A stationary pointer and a long hold should not produce a CFR stream.
        deferred = str(Path(tmp, 'deferred.mp4'))
        call('record', action='start', path=deferred, deferred=True, id=one,
             encoder='cpu', fps=30, no_title=True)
        call('act', id=one, actions=[dict(action='move', x=100, y=100),
             dict(action='move', x=310, y=170, steps=8, step_delay_ms=35),
             dict(action='wait', ms=1100)], capture=False)
        call('record', action='stop')
        video(deferred)
        # A skipped second of idle time must survive the timestamped pipe.
        stamps = sp.check_output(['ffprobe', '-v', 'error', '-select_streams', 'v:0',
            '-show_entries', 'packet=pts_time', '-of', 'csv=p=0', deferred])
        pts = list(map(float, stamps.split()))
        assert max(b - a for a, b in zip(pts, pts[1:])) > .8, pts
        assert 4 <= len(pts) < 30, pts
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
