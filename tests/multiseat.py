"""Replay four independent CLI agents against the seat-lab Wayland client."""
import json
import os
from pathlib import Path
import secrets
import subprocess as sp
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor

binary, client = map(os.path.abspath, sys.argv[1:3])
session = "lab-" + secrets.token_hex(6)
cli = [binary, "--session", session]
os.environ["WAYROOM_SEATS"] = "1"
os.environ.pop("WAYROOM_SEAT", None)
letters = "ybpg"
paths = [
    [(85,77),(510,93),(350,295),(120,164),(218,100)],
    [(389,88),(564,148),(438,121),(583,72),(503,148)],
    [(104,170),(308,98),(540,170),(312,296),(104,170)],
    [(90,90),(540,90),(540,290),(90,290),(320,180)],
]
shared = [
    [(218,100),(77,77),(125,152),(265,78),(175,126)],
    paths[1],
    [(60,265),(158,205),(270,265),(154,320),(60,265)],
    [(370,210),(585,210),(585,320),(370,320),(480,265)],
]


def status():
    return json.loads(sp.check_output([*cli, "status"]))["windows"]


def run(i):
    for win, points in [(i+1, paths[i]), (1, shared[i])]:
        steps = []
        for j, (x, y) in enumerate(points):
            steps.append(dict(action="move", x=x, y=y, steps=7, step_delay_ms=12))
            if j == 4 or (j == 2 and i < 2):
                steps.extend([dict(action="click", x=x, y=y), dict(action="key", key=letters[i])])
        sp.check_call([*cli, "act", str(win), json.dumps(steps)],
                      env=dict(os.environ, WAYROOM_SEAT=str(i)))


def verify(logs):
    for i, log in enumerate(logs):
        lines = log.read_text().splitlines()
        expected = range(4) if i == 0 else [i]
        for event in ("press", "release", "keydown", "keyup"):
            seats = [line.split()[0] for line in lines if line.split()[1] == event]
            assert sorted(seats) == [f"seat{j}" for j in expected
                                     for _ in range([4, 2, 1, 1][j])], (event, seats)
        for line in lines:
            if " keydown " in line:
                assert set(line.split("text=")[1]) == {letters[int(line[4])]}, line
    assert [a["seat"] for a in status()[0]["seats"]] == [0, 1, 2, 3]


with tempfile.TemporaryDirectory() as tmp:
    logs = [Path(tmp) / name for name in ("Alpha", "Beta", "Gamma", "Delta")]
    try:
        for n in range(1,4):
            assert json.loads(sp.check_output([*cli, "seat", "create"])) == [n]
        for i, log in enumerate(logs):
            sp.check_call([*cli, "spawn", "--", client, log.name, str(log)])
            sp.check_call([*cli, "wait", "--title", log.name], stdout=sp.DEVNULL, timeout=8)
            assert status()[-1]["id"] == i + 1
        print("Session", session, flush=True)
        with ThreadPoolExecutor(max_workers=4) as pool:
            list(pool.map(run, range(4)))
        deadline = time.monotonic() + 2
        while True:
            try:
                verify(logs)
                break
            except AssertionError:
                if time.monotonic() > deadline:
                    raise
                time.sleep(.05)
        print("Four seats verified on separate and shared surfaces")
        sp.check_call([*cli, "seat", "remove", "1"])
        assert json.loads(sp.check_output([*cli, "seat", "list"])) == [0,2,3]
        assert json.loads(sp.check_output([*cli, "seat", "create"])) == [1]
        time.sleep(.25)
        def action(*args):
            return json.loads(sp.check_output([*cli, "--seat", "1", *args]))

        result = action("key", "1", "x")
        assert result["ok"] and "seats [0, 2, 3]" in result["warnings"][0], result
        # A fresh seat using only the keyboard has no physical pointer position.
        assert status()[0]["seats"][1]["x"] is None
        plain, named = Path(tmp, "plain.png"), Path(tmp, "named.png")
        for path, flags in [(plain, ["--no-cursor"]), (named, ["--cursor", "1"])]:
            sp.check_call([*cli, "record", "--windows", "1", "--no-actions", *flags, "-o", path])
        assert plain.read_bytes() != named.read_bytes()
        assert "warnings" not in action("click", "1", "200", "100")
        assert "warnings" not in action("click", "2", "200", "100")
        assert len(action("click", "1", "200", "100")["warnings"]) == 1
        time.sleep(.25)
        events = logs[0].read_text().splitlines()
        assert sum(line.startswith("seat1 keydown ") for line in events) == 3
        assert any(line.endswith("text=bbx") for line in events)
        print("Reused seat 1 delivered one key")

        # A still scene needs only the initial frame and a final duration marker.
        out = Path(tmp, "idle.mp4")
        sp.check_call([*cli, "record", "--windows", "all", "--clean", "--encoder", "cpu",
                       "--fps", "30", "--duration", "2", "-o", out], timeout=30)
        stream = json.loads(sp.check_output([
            "ffprobe", "-v", "error", "-of", "json", "-show_entries",
            "stream=duration,nb_frames", out]))["streams"][0]
        assert int(stream["nb_frames"]) == 2 and abs(float(stream["duration"]) - 2) < .05, stream
    finally:
        sp.run([binary, "session", "stop", session], check=True)
