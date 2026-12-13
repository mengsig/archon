#!/usr/bin/env python3
"""Own the sandbox's descendants, including detached workers and daemons."""

import ctypes
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time


def adopt_orphans():
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error))


def stopped():
    while True:
        try:
            pid, _ = os.waitpid(-1, os.WNOHANG)
        except ChildProcessError:
            return True
        if pid == 0:
            return False


def stop_children():
    children = Path("/proc/thread-self/children")
    for sig in (signal.SIGTERM, signal.SIGKILL):
        deadline = time.monotonic() + 5
        while not stopped():
            for child in children.read_text().split():
                pid = int(child)
                assert pid > 1 and pid != os.getpid(), pid
                try:
                    os.kill(pid, sig)
                except ProcessLookupError:
                    continue
            if time.monotonic() >= deadline:
                break
            time.sleep(0.1)
    if not stopped():
        raise RuntimeError("fixture descendants did not stop")


def interrupted(signum, _frame):
    raise SystemExit(128 + signum)


def main():
    script = Path(sys.argv[1]).resolve(strict=True)
    evidence = script.parent.parent / ".archon/evidence"
    evidence.mkdir(parents=True, exist_ok=True)
    adopt_orphans()
    root = tempfile.mkdtemp(prefix="update-e2e.", dir=evidence)
    status = 1
    signal.signal(signal.SIGTERM, interrupted)
    try:
        child = subprocess.Popen(["sh", script], env=dict(os.environ, ARCHON_E2E_ROOT=root))
        status = child.wait(timeout=900)
    finally:
        stop_children()
        if status == 0 and os.environ.get("KEEP") != "1":
            shutil.rmtree(root)
        else:
            print(f"Fixture retained at {root}", file=sys.stderr)
    return status


if __name__ == "__main__":
    sys.exit(main())
