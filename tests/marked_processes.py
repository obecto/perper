"""Finds and ends the processes of test nodes, and nothing else on the machine.

Every node begins a session of its own, and all that it starts stays in it, also
when it moves to another process group. The nodes have a mark in their environment
too, but this alone is not enough: the agents of Ray write their title over it.

As a program it cleans up after a test process that was killed. It is told on its
input which sessions begin (``+123``) and end (``-123``). When the input is closed
it ends what is left of them and removes their directory.
"""

import contextlib
import os
import shutil
import signal
import sys
import time
from pathlib import Path

NAME = "PERPER_TEST_NODE"


def processes(mark, sessions):
    """The processes in one of the sessions, or whose mark begins with this one.
    Those that have ended and only wait for their parent are left out."""
    found, wanted = [], f"{NAME}={mark}".encode()
    for entry in Path("/proc").iterdir():
        if entry.name.isdigit():
            with contextlib.suppress(OSError):  # Of another user, or gone.
                # The name in parentheses may contain anything.
                state, _, _, session = (entry / "stat").read_text().rpartition(")")[2].split()[:4]
                if state in "ZX":
                    continue
                is_ours = int(session) in sessions
                if not is_ours:
                    variables = (entry / "environ").read_bytes().split(b"\0")
                    is_ours = any(variable.startswith(wanted) for variable in variables)
                if is_ours:
                    found.append(int(entry.name))
    return found


def end(mark, sessions, patience=0.0, timeout=30):
    """Ends them and waits until they are gone. With ``patience`` they are asked
    first and get so many seconds. Without, it is as a power cut."""
    if patience:
        _send(signal.SIGTERM, processes(mark, sessions))
        give_up_at = time.monotonic() + patience
        while processes(mark, sessions) and time.monotonic() < give_up_at:
            time.sleep(0.05)
    give_up_at = time.monotonic() + timeout
    while running := processes(mark, sessions):
        assert time.monotonic() < give_up_at, f"{running} do not end"
        _send(signal.SIGKILL, running)
        time.sleep(0.05)


def _send(number, running):
    for process in running:
        with contextlib.suppress(ProcessLookupError):
            os.kill(process, number)


if __name__ == "__main__":
    mark, directory = sys.argv[1:]
    sessions = set()
    for line in sys.stdin:
        change = sessions.add if line[0] == "+" else sessions.discard
        change(int(line[1:]))
    end(mark, sessions)
    shutil.rmtree(directory, ignore_errors=True)
