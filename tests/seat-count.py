"""Drive all 32 seats and verify native delivery on a single surface."""
import concurrent.futures
import json
import os
from pathlib import Path
import secrets
import subprocess as sp
import sys
import tempfile
import time

binary, client = map(os.path.abspath, sys.argv[1:3])
session = "count-" + secrets.token_hex(6)
cli = [binary, "--session", session]
os.environ["WAYROOM_SEATS"] = "32"


def drive(i):
    actions = [dict(action="click", x=38+78*(i%8), y=52+80*(i//8)), dict(action="key", key="a")]
    sp.check_call([*cli, "act", "1", json.dumps(actions)],
                  env=dict(os.environ, WAYROOM_SEAT=str(i)), stdout=sp.DEVNULL)


with tempfile.TemporaryDirectory() as tmp:
    path = Path(tmp) / "events"
    try:
        sp.check_call([*cli, "spawn", "--", client, "Seats", str(path)])
        sp.check_call([*cli, "wait", "--title", "Seats"], stdout=sp.DEVNULL, timeout=10)
        with concurrent.futures.ThreadPoolExecutor(32) as pool:
            list(pool.map(drive, range(32)))
        time.sleep(.5)
        for event in ("bound", "press", "release", "keydown", "keyup"):
            seats = [int(line.split()[0][4:]) for line in path.read_text().splitlines()
                     if line.split()[1] == event]
            assert sorted(seats) == list(range(32)), (event, seats)
            print(event, len(seats))
        if len(sys.argv) > 3:
            sp.check_call([*cli, "record", "--windows", "all", "-o", sys.argv[3]])
    finally:
        sp.run([binary, "session", "stop", session], check=True)
