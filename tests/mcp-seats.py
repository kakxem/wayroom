"""Check independent stdio leases, shared connections and crash cleanup."""
from concurrent.futures import ThreadPoolExecutor
import base64
import json
import os
from pathlib import Path
import secrets
import select
import subprocess as sp
import sys
import tempfile
import time

binary, lab = map(os.path.abspath, sys.argv[1:3])
session = "leases-" + secrets.token_hex(5)
cli = [binary, "--session", session]
os.environ["WAYROOM_SEATS"] = "1"
os.environ.pop("WAYROOM_SEAT", None)
clients = []


def server():
    p = sp.Popen([*cli, "mcp"], stdin=sp.PIPE, stdout=sp.PIPE, text=True)
    clients.append(p)
    return p


def call(p, tool="seat", expect_error=False, **args):
    print(json.dumps(dict(jsonrpc="2.0", id=1, method="tools/call",
                          params=dict(name="wayroom_"+tool, arguments=args))), file=p.stdin, flush=True)
    assert select.select([p.stdout], [], [], 15)[0], f"timeout waiting for {tool}"
    result = json.loads(p.stdout.readline())["result"]
    if expect_error:
        assert result.get("isError"), result
        return result["content"][0]["text"]
    assert not result.get("isError"), result
    meta = json.loads(result["content"][0]["text"])
    if tool == "capture":
        image = result["content"][1]
        data = base64.b64decode(image["data"], validate=True)
        assert image["mimeType"] == "image/png" and data.startswith(b"\x89PNG")
        assert data == Path(meta["path"]).read_bytes()
        assert [int.from_bytes(data[i:i+4], "big") for i in (16, 20)] == [meta["width"], meta["height"]]
    return meta


try:
    with tempfile.TemporaryDirectory() as tmp:
        a, b = server(), server()
        events = Path(tmp, "events")
        call(a, "spawn", command=[lab, "LeaseTest", str(events)], wait_ms=5000)
        assert call(a, action="name", name="Files")["seat"] == 0
        assert call(b, "act", id=1, capture=False, actions=[dict(action="click", x=44, y=55)])["seat"] == 1
        assert call(a, action="create", name="Third")["seat"] == 2
        warning = call(a, "act", id=1, seat=2, capture=False, expect_error=True,
                       actions=[dict(action="key", key="a"), dict(action="expect", popup_count=1)])
        assert "shared with seats [1]" in warning and "condition not met" in warning, warning
        time.sleep(.2)
        assert "seat2 keydown" in events.read_text()
        assert "seat1 press" in events.read_text()
        b.kill()
        b.wait()
        time.sleep(1.3)
        assert call(a, action="list")["seats"] == [0, 2]
        def pointer():
            return json.loads(sp.check_output([*cli, "status"]))["windows"][0].get("pointer")

        assert pointer() is None, "dead seat still owns the single-window pointer"
        call(a, "act", id=1, capture=False, actions=[dict(action="move", x=44, y=55)])
        call(a, "act", id=1, seat=2, capture=False, actions=[dict(action="move", x=70, y=80)])
        assert pointer() == [70, 80]
        assert call(a, action="release", id=2)["released"] == 2
        assert call(a, action="list")["seats"] == [0]
        assert pointer() == [44, 55], "releasing another seat cleared the live pointer"
        call(a, "spawn", command=[lab, "Overview", str(Path(tmp, "events2"))], wait_ms=5000)
        assert call(a, "status")["windows"][1]["focused"], "single-seat focus not restored"
        single = call(a, "capture", id=1, max_dim=320)
        out = str(Path(tmp, "grid.png"))
        grid = call(a, "capture", windows="2,1", adaptive=True, cursor=0, path=out)
        assert grid["windows"] == [2, 1] and "scale" not in grid and grid["path"] == out
        for invalid in [dict(id=1), dict(max_dim=320), dict(cursor=32), dict(path=out)]:
            call(a, "capture", windows="all", expect_error=True, **invalid)
        # Grid images must never replace a window's coordinate transform.
        call(a, "act", id=1, capture=False, actions=[dict(action="move", x=75, y=50)])
        assert single["width"] == 320 and pointer() == [150, 100]
        assert call(a, "capture", windows="active", active_ms=5000)["windows"] == [1]
        a.stdin.close()
        a.wait(timeout=5)
        peers = [server() for _ in range(4)]
        with ThreadPoolExecutor(max_workers=4) as pool:
            leases = list(pool.map(lambda p: call(p, action="acquire")["seat"], peers))
        assert sorted(leases) == [0, 1, 2, 3], leases
        for p, seat in zip(peers, leases):
            assert call(p, action="acquire")["seat"] == seat
        print("MCP seat leases and input verified")
finally:
    for p in clients:
        if p.poll() is None:
            p.terminate()
            p.wait(timeout=5)
    sp.run([binary, "session", "stop", session])
