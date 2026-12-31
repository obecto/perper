"""A Ray cluster of two nodes on this machine, one of which a test can lose.

Every node is a ``ray start`` of its own with its own processes, resources and
working directory. A relative path, such as that of a journal, is therefore local
to the node, as it is on two machines. Ray gives the later node the temporary
directory of the head, whatever is asked for.
"""

import contextlib
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

import ray

import marked_processes
from marked_processes import processes

STORE = 128 * 1024 * 1024


class Node:
    """One node, with all processes that it has started."""

    def __init__(self, directory, mark, name, tell, *arguments):
        self.name = name
        self._tell = tell
        self._is_lost = False
        self.directory = Path(directory) / name
        self.directory.mkdir()
        self._mark = f"{mark}/{name}"
        others = {key: value for key, value in os.environ.items() if not key.startswith("RAY_")}
        self._log = open(self.directory / "start.log", "wb")
        command = [
            *(sys.executable, "-m", "ray.scripts.scripts", "start", "--block"),
            *("--num-cpus=1", f"--object-store-memory={STORE}", "--disable-usage-stats"),
            *("--node-ip-address=127.0.0.1", f'--resources={{"{name}": 1}}'),
            # Free ports, and not those that every other cluster here begins with.
            *("--min-worker-port=0", "--max-worker-port=0"),
            *arguments,
        ]
        self._process = subprocess.Popen(
            command,
            cwd=self.directory,
            env={
                **others,
                "PYTHONPATH": os.path.dirname(__file__),
                marked_processes.NAME: self._mark,
            },
            stdin=subprocess.DEVNULL,
            stdout=self._log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        #: The session of all its processes, named after the first of them.
        self.session = self._process.pid
        tell(f"+{self.session}")

    @property
    def id(self):
        """The name that Ray gives to the node, once it has joined."""
        for node in ray.nodes():
            if node["Alive"] and self.name in node["Resources"]:
                return node["NodeID"]
        return None

    @property
    def is_running(self):
        # It is not waited for: its number stays taken until all others are gone.
        options = os.WEXITED | os.WNOHANG | os.WNOWAIT
        return os.waitid(os.P_PID, self.session, options) is None

    def lose(self, patience=0.0):
        """Ends all processes of the node at once, as a power cut would. With
        ``patience`` they are asked first."""
        if self._is_lost:
            return
        marked_processes.end(self._mark, {self.session}, patience)
        self._is_lost = True
        self._tell(f"-{self.session}")
        self._process.wait()
        self._log.close()

    def output(self):
        return (self.directory / "start.log").read_text(errors="replace")


class Cluster:
    """The nodes ``first``, where the client is, and ``second``."""

    def __init__(self, directory, mark, tell):
        self.directory = Path(directory)
        self._mark = mark
        self._tell = tell
        self.nodes = []

    def start(self):
        [port] = _free_ports(1)
        address = f"127.0.0.1:{port}"
        head = ("--head", f"--port={port}", "--include-dashboard=false")
        self.first = self._add("first", *head, f"--temp-dir={self.directory}")
        self._until(lambda: _connects(address))
        self.second = self._add("second", f"--address={address}")
        self._until(lambda: self.first.id and self.second.id)
        assert ray.get_runtime_context().get_node_id() == self.first.id

    def stop(self):
        ray.shutdown()
        for node in reversed(self.nodes):
            node.lose(patience=5)

    def _add(self, name, *arguments):
        names = ("dashboard-agent-listen", "dashboard-agent-grpc", "metrics-export")
        ports = zip(names, _free_ports(len(names)), strict=True)
        agents = (f"--{service}-port={port}" for service, port in ports)
        node = Node(self.directory, self._mark, name, self._tell, *arguments, *agents)
        self.nodes.append(node)
        return node

    def _until(self, condition):
        give_up_at = time.monotonic() + 60
        while not condition():
            is_alive = all(node.is_running for node in self.nodes)
            if not is_alive or time.monotonic() >= give_up_at:
                raise AssertionError([node.output() for node in self.nodes])
            time.sleep(0.05)


@contextlib.contextmanager
def two_nodes():
    """Starts a cluster of its own. Never looks for one that runs."""
    # Not below the directory of pytest: the sockets need a short path.
    directory = tempfile.mkdtemp(prefix="perper-ray-", dir="/tmp")
    mark = uuid.uuid4().hex
    # It cleans up if this process is killed, and does not get its signals.
    watcher = subprocess.Popen(
        [sys.executable, marked_processes.__file__, mark, directory],
        stdin=subprocess.PIPE,
        start_new_session=True,
    )

    def tell(change):
        watcher.stdin.write(f"{change}\n".encode())
        watcher.stdin.flush()

    cluster = Cluster(directory, mark, tell)
    try:
        cluster.start()
        yield cluster
    finally:
        cluster.stop()
        assert processes(mark, {node.session for node in cluster.nodes}) == []
        shutil.rmtree(directory)
        watcher.communicate()


def _free_ports(count):
    sockets = [socket.create_server(("127.0.0.1", 0)) for _ in range(count)]
    try:
        return [each.getsockname()[1] for each in sockets]
    finally:
        for each in sockets:
            each.close()


def _connects(address):
    """Whether the first node is ready for a client."""
    with contextlib.suppress(ConnectionError):
        ray.init(address=address, configure_logging=False, log_to_driver=False)
        return True
    return False
