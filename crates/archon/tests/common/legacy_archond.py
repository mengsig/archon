"""An older daemon with real kernel locks and a hello refusal."""

import fcntl
import json
import os
from pathlib import Path
import signal
import socket
import sys
import time

assert sys.argv == ["daemon", "run"]
path = Path(os.environ["ARCHON_SOCKET"])
data = Path(os.environ["ARCHON_DATA_DIR"])
delay = float(os.environ["ARCHON_TEST_LOG_HOLD"])
store = (data / "data.lock").open("w")
fcntl.flock(store, fcntl.LOCK_EX)
store.write(json.dumps({"pid": os.getpid(), "socket": str(path)}))
store.flush()
log = path.with_suffix(".log.lock").open("w")
fcntl.flock(log, fcntl.LOCK_EX)
listener = socket.socket(socket.AF_UNIX)


def stop(_signum, _frame):
    listener.close()
    path.unlink()
    store.close()
    time.sleep(delay)
    log.close()
    sys.exit(0)


signal.signal(signal.SIGTERM, stop)
listener.bind(str(path))
listener.listen()
while True:
    conn, _ = listener.accept()
    with conn, conn.makefile("r") as read:
        line = read.readline()
        if not line:
            continue
        hello = json.loads(line)
        assert hello["cmd"] == "hello" and hello["req"] > 0, hello
        reply = {
            "frame": "reply",
            "id": 0,
            "result": {"Err": {"code": "incompatible",
                               "message": "archond speaks protocol 23"}},
        }
        try:
            conn.sendall(json.dumps(reply).encode() + b"\n")
        except BrokenPipeError:
            continue
