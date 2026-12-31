"""The loss of a machine (§7.2), on a cluster of two nodes.

The client and the coordinator are on the first node, the sources on the second
one until this is lost. Both nodes run on this machine, but each has processes,
resources and a directory for its journal of its own; the storage of the results
is shared, as it is for a real cluster.
"""

import asyncio
import os
import shutil
import subprocess
import sys
import textwrap
import time
from pathlib import Path

import pytest

pytest.importorskip("ray")

import ray

from acceptance_sources import PlacedFeed, PlacedFeedWithHistory, PlacedParts
from live_support import covered, listen, published_through, until
from marked_processes import processes
from perper import PublishConfig, StorageConfig, VirtualDataset
from perper.live import Gap, LiveConfig, Rows
from perper.ray import ActorResources
from ray_cluster import backend
from ray_nodes import two_nodes
from ray_sources import Desk
from support import rows, run

ON_FIRST = ActorResources(num_cpus=0, resources={"first": 0.01})


class Occupant:
    async def is_there(self):
        return True


class Machines:
    """Two nodes, of which only the second one has room for a source."""

    def __init__(self, cluster, tmp_path):
        self.first, self.second = cluster.first, cluster.second
        self.names = {self.first.id: "first", self.second.id: "second"}
        for name in ("desk", "data"):
            (tmp_path / name).mkdir()
        self.desk = Desk(tmp_path / "desk")
        self._storage = StorageConfig.local(
            str(tmp_path / "data"), cache_dir=str(tmp_path / "cache")
        )
        self._occupant = (
            ray.remote(Occupant).options(num_cpus=1, resources={"first": 0.01}).remote()
        )
        ray.get(self._occupant.is_there.remote())

    def dataset(self, source, *, journal=None, flush=0.05, **params):
        live = LiveConfig(journal, linger=0.2, retry_delay=0.05, restart_delay=0.01)
        return VirtualDataset.create(
            source.__name__,
            source,
            {"desk": str(self.desk.directory), **params},
            self._storage,
            PublishConfig(target_file_size_bytes=1 << 20, flush_interval=flush),
            backend=backend(live, coordinator=ON_FIRST),
        )

    def lose_second(self):
        """The first node gets room, and the second one is gone at once."""
        ray.kill(self._occupant)
        self.second.lose()

    def used(self):
        """Where the sources were started, in this order."""
        return [self.names[node] for _, node in self.desk.notes("node")]

    async def check_coordinator(self, dataset):
        """The coordinator is with the client and away from the sources."""
        here = ray.get_runtime_context().get_node_id()
        assert (await dataset.status())["coordinator"]["node"] == here == self.first.id
        assert set(self.used()) == {"second"} and self.first.id != self.second.id


@pytest.fixture
def machines(tmp_path):
    with two_nodes() as cluster:
        yield Machines(cluster, tmp_path)


def names(session):
    """The first word of the command of each process in a session."""
    found = [Path(f"/proc/{each}/cmdline").read_bytes() for each in processes("-", {session})]
    return {name.replace(b"\0", b" ").split()[0].decode() for name in found if name}


def have_agents(sessions):
    # Their titles have replaced the mark in their environment.
    agents = {"ray::DashboardAgent", "ray::RuntimeEnvAgent"}
    return all(agents <= names(session) for session in sessions)


def wait_for(condition, seconds):
    give_up_at = time.monotonic() + seconds
    while not condition():
        assert time.monotonic() < give_up_at
        time.sleep(0.05)


def test_no_process_of_a_node_outlives_the_cluster():
    with two_nodes() as cluster:
        sessions = {node.session for node in cluster.nodes}
        assert len(sessions) == 2 and os.getsid(0) not in sessions
        wait_for(lambda: have_agents(sessions), 60)
    assert processes("-", sessions) == []
    assert not cluster.directory.exists()


HOLDER = """
    import time
    from ray_nodes import two_nodes

    with two_nodes() as cluster:
        print(cluster.directory, *(node.session for node in cluster.nodes), flush=True)
        time.sleep(600)
"""


def test_no_process_of_a_node_outlives_a_killed_test():
    command = [sys.executable, "-c", textwrap.dedent(HOLDER)]
    environment = {**os.environ, "PYTHONPATH": os.path.dirname(__file__)}
    with subprocess.Popen(command, env=environment, stdout=subprocess.PIPE, text=True) as holder:
        try:
            directory, *found = holder.stdout.readline().split()
            sessions = {int(session) for session in found}
            assert len(sessions) == 2
            wait_for(lambda: have_agents(sessions), 60)
        finally:
            holder.kill()
    wait_for(lambda: not processes("-", sessions) and not Path(directory).exists(), 60)


def test_a_backfill_goes_on_after_the_loss_of_a_node(machines):
    desk = machines.desk
    starts = (0, 10, 20, 30)

    async def main():
        dataset = machines.dataset(PlacedParts, size=10, gated=True)
        filling = asyncio.ensure_future(dataset.ensure_data(0, 39))
        for start in starts:
            for key in range(start, start + 5):
                desk.allow(str(key))
        # Every part has published its first keys and waits for the others.
        begun = [(start, start + 4) for start in starts]
        await until(lambda: is_covered(dataset, begun), 40)
        await machines.check_coordinator(dataset)
        assert machines.used() == ["second"] * 4

        machines.lose_second()
        assert not filling.done()
        for key in range(40):
            desk.allow(str(key))
        await asyncio.wait_for(filling, 90)
        assert machines.used()[4:] and set(machines.used()[4:]) == {"first"}
        assert await covered(dataset) == [(0, 39)]
        assert await rows(dataset.to_stream(), 0, 39) == [(key, {"x": key}) for key in range(40)]
        # What was published before the loss is not retrieved again.
        retrieved = [tuple(what) for _, *what in desk.notes("range")]
        assert sorted(retrieved[:4]) == [(start, start + 9) for start in starts]
        assert sorted(retrieved[4:]) == [(start + 5, start + 9) for start in starts]
        assert (await dataset.status())["counters"]["worker_failures"] == 4

    run(main(), timeout=150)


async def is_covered(dataset, intervals):
    return await covered(dataset) == intervals


def test_a_repeatable_live_source_loses_nothing_with_its_node(machines):
    desk = machines.desk

    async def main():
        dataset = machines.dataset(PlacedFeedWithHistory, shards={})
        desk.send("default", [1, 1], [2, 2], [3, 3])
        listener = await listen(dataset, 1)
        await until(lambda: desk.of("live"), 40)
        desk.send("default", [4, 4], [5, 5])
        await listener.until(lambda l: len(l.rows) == 5, 40)
        await machines.check_coordinator(dataset)

        machines.lose_second()
        # Nobody listens now. Only the history has these.
        desk.send("default", [6, 6], [7, 7])
        await until(lambda: len(desk.of("live")) == 2, 90)
        assert machines.used()[-1] == "first"
        desk.send("default", [8, 8], [9, 9])
        await listener.until(lambda l: len(l.rows) >= 9, 60)
        assert listener.rows == [(key, {"seq": key}) for key in range(1, 10)]
        assert not listener.of(Gap) and await dataset.declared_gaps() == []
        await until(lambda: published_through(dataset, 8), 60)
        await listener.close()
        assert await rows(dataset.to_stream(), 1, 8) == listener.rows[:8]

    run(main(), timeout=180)


def test_a_lost_journal_is_a_declared_gap(machines):
    """A source that cannot repeat anything, and the only copy of its last
    records on the node that is lost."""
    desk = machines.desk

    async def main():
        # A path without a root belongs to the node.
        dataset = machines.dataset(
            PlacedFeed, shards={"default": "default"}, journal="journal", flush=6.0
        )
        journals = [node.directory / "journal" for node in (machines.first, machines.second)]
        listener = await listen(dataset)
        await until(lambda: desk.of("live"), 40)
        desk.send("default", [1, 1], [2, 2], [3, 3])
        await until(lambda: published_through(dataset, 2), 40)
        desk.send("default", [4, 4], [5, 5], [6, 6])
        await listener.until(lambda l: len(l.rows) == 6)
        await machines.check_coordinator(dataset)
        status = (await dataset.status())["live"]
        assert status["partitions"]["default"]["unpublished_rows"] == 4
        assert status["journal_bytes"] > 0 and any(journals[1].rglob("*.wal"))

        machines.lose_second()
        # The records from 3 on were only in the journal of the lost node.
        assert await covered(dataset) == [(1, 2)]
        assert not journals[0].exists()
        shutil.rmtree(journals[1])
        await until(lambda: len(desk.of("live")) == 2, 90)
        assert machines.used() == ["second", "first"]
        desk.send("default", [10, 10], [11, 11])
        await listener.until(lambda l: len(l.rows) >= 8, 60)
        # Who listened had them. Whoever comes later is told what is missing:
        # from the last safe key to the first record after the loss.
        lost = Gap("default", "default", 3, 9, (), "restart")
        assert listener.of(Gap) == [lost]
        assert listener.seqs == [1, 2, 3, 4, 5, 6, 10, 11]
        assert [event for event in listener.events if isinstance(event, (Rows, Gap))][2] == lost
        await until(lambda: published_through(dataset, 10), 60)
        assert await dataset.declared_gaps() == [lost]
        await listener.close()
        stored = [(key, {"seq": key}) for key in (1, 2, 10)]
        assert await rows(dataset.to_stream(), 1, 10) == stored
        later = await listen(dataset, 1)
        await later.until(lambda l: l.of(Gap) and len(l.rows) == 4, 40)
        assert later.of(Gap) == [lost] and later.seqs == [1, 2, 10, 11]
        await later.close()

    run(main(), timeout=180)
