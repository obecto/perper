"""Shared execution on Ray (§4.2 to §4.5, §7.3, §7.4).

The tests start a cluster of their own with a bounded size. They never connect
to one that runs already.
"""

import asyncio
import contextlib
import hashlib
import itertools
import json
import os
import signal
import sys
import textwrap
import time

import pandas as pd
import pytest

pytest.importorskip("ray")

import ray

from live_support import Listener, covered, kept_bytes, leave, listen, outage, until
from perper import (
    ConfigurationError,
    LocalBackend,
    PerperError,
    PublishConfig,
    RetrievalError,
    StorageConfig,
    VirtualDataset,
    _frames,
)
from perper.backend import use_backend
from perper.dataset import MaintenanceConfig, MaintenanceRunner
from perper.errors import FencedError, ResourcesUnavailableError
from perper.live import Ended, Gap, Invalidated, LiveConfig, LiveShard, Rows, Watermark
from perper.live.hub import _Entry, _Marks, _to_note
from perper.live.journal import Journal, last_note
from perper.ray import ActorResources, RayBackend, RayConfig, RemoteTraceback
from perper.ray.backend import _actor_name, _identity, _RayLink
from perper.ray.coordinator import connected_shards
from perper.ray.placement import wait_for_start
from perper.ray.wire import Failure, ask
from ray_cluster import ENVIRONMENT, SMALL, STORE, backend
from ray_sources import (
    AlwaysCrashes,
    BatchFeed,
    Desk,
    Feed,
    FeedWithHistory,
    LateColumns,
    Listed,
    Parts,
    Shuffled,
    SlowRereads,
    Sums,
    WideFeed,
)
from support import ListStream, Noise, check_measurements, python, rows, run


@pytest.fixture
def desk(cluster, tmp_path):
    (tmp_path / "desk").mkdir()
    (tmp_path / "data").mkdir()
    return Desk(tmp_path / "desk")


def parts(desk, on=None, *, source=Parts, flush=0.05, **params):
    if "desk" in source.params_schema:
        params = {"desk": str(desk.directory), **params}
    return VirtualDataset.create(
        "parts",
        source,
        params,
        StorageConfig.local(str(desk.directory.parent / "data")),
        PublishConfig(target_file_size_bytes=1 << 20, flush_interval=flush),
        backend=on or backend(),
    )


def coordinator_of(dataset):
    return ray.get_actor(_actor_name(_identity(dataset)), namespace="perper")


async def keys(dataset, from_key, to_key):
    return [key for key, _ in await rows(dataset.to_stream(), from_key, to_key)]


@pytest.mark.parametrize("is_lost", [False, True])
def test_a_part_that_waits_for_the_columns_keeps_its_artifacts(desk, is_lost):
    async def main():
        dataset = parts(desk, source=LateColumns, is_lost=is_lost)
        if is_lost:
            with pytest.raises(PerperError, match="artifact"):
                await dataset.ensure_data(0, 19)
            assert (await dataset.find_gaps(0, 19))[0] == (0, 9)
        else:
            assert await rows(dataset.to_stream(), 0, 19) == [(10, {"x": 10})]
            assert await dataset.find_gaps(0, 19) == []

    run(main())


# One plan and one computation for all


def test_clients_at_the_same_time_share_one_coordinator(desk):
    async def main():
        clients = [parts(desk, flush=60) for _ in range(8)]
        await asyncio.gather(*(client.ensure_data(0, 299) for client in clients))
        assert desk.of("split") == [(0, 299)]
        assert desk.of("range") == [(0, 99), (100, 199), (200, 299)]
        status = await clients[0].status()
        assert status["generation"] in (None, 1)
        assert status["coordinator"]["requests"] == 8
        assert await keys(clients[5], 0, 299) == list(range(300))

    run(main())


def test_clients_in_other_processes_share_one_computation(cluster, desk):
    code = """
        import asyncio, sys
        from ray_sources import Desk
        from test_ray import ENVIRONMENT, backend, parts

        async def main():
            desk = Desk(sys.argv[2])
            on = backend(address=sys.argv[1], init_options={"runtime_env": ENVIRONMENT})
            dataset = parts(desk, on, gated=True, size=1000)
            desk.note("client")
            await dataset.ensure_data(0, 19)
            print((await dataset.status())["coordinator"]["actor"])

        asyncio.run(main())
    """

    async def main():
        clients = [
            asyncio.ensure_future(asyncio.to_thread(python, code, cluster, desk.directory))
            for _ in range(2)
        ]
        here = parts(desk, gated=True, size=1000)

        async def everybody_asks():
            return (await here.status())["coordinator"] and len(
                (await here.status())["requests"]
            ) == 2

        await until(everybody_asks, 40)
        for key in range(20):
            desk.allow(str(key))
        actors = await asyncio.gather(*clients)
        assert actors[0].strip().splitlines()[-1] == actors[1].strip().splitlines()[-1]
        assert len({process for process, in desk.notes("client")}) == 2
        assert (desk.of("split"), desk.of("range")) == ([(0, 19)], [(0, 19)])

    run(main())


def test_complete_history_needs_no_coordinator(desk):
    async def main():
        await parts(desk, LocalBackend()).ensure_data(0, 9)
        here = parts(desk)
        assert await keys(here, 0, 9) == list(range(10))
        await here.ensure_data(0, 9)
        assert (await here.status())["coordinator"] is None
        assert len(desk.of("split")) == len(desk.of("range")) == 1

    run(main())


def test_many_parts_on_few_workers_give_the_same_result(desk):
    async def main():
        dataset = parts(desk, backend(max_workers=3), size=10, flush=60)
        await dataset.ensure_data(0, 119)
        found = await rows(dataset.to_stream(), 0, 119)
        assert found == [(key, {"x": key}) for key in range(120)]
        assert len(desk.of("range")) == 12
        # Each worker has computed several parts.
        assert len({process for process, *_ in desk.notes("range")}) == len(desk.of("start")) <= 3
        status = await dataset.status()
        assert status["counters"]["workers_started"] <= 3
        assert status["counters"]["retrieve_range_calls"] == 12

    run(main())


def test_three_readers_share_overlapping_ranges(desk):
    async def main():
        await parts(desk, LocalBackend()).ensure_data(0, 199)
        for kind in ("split", "range"):
            (desk.directory / f"{kind}.log").unlink()
        a, b, c = (parts(desk) for _ in range(3))
        found = await asyncio.gather(keys(a, 0, 399), keys(b, 100, 499), keys(c, 400, 499))
        assert found == [list(range(400)), list(range(100, 500)), list(range(400, 500))]
        assert desk.of("range") == [(200, 299), (300, 399), (400, 499)]
        split = [key for start, end in desk.of("split") for key in range(start, end + 1)]
        assert sorted(split) == list(range(200, 500))

    run(main())


def test_a_reader_gets_what_is_ready_before_the_rest(desk):
    async def main():
        dataset = parts(desk, gated=True, size=1000, flush=0.01)
        waiting = asyncio.ensure_future(parts(desk, gated=True, size=1000).ensure_data(0, 9))
        found = []
        async for key, _ in dataset.to_stream().enumerate_range(0, 9):
            found.append(key)
            assert key == 9 or not waiting.done()
            desk.allow(str(key + 1))
            if key == 0:
                desk.allow("0")
        assert found == list(range(10))
        await waiting
        assert desk.of("range") == [(0, 9)]
        assert (await dataset.status())["counters"]["commits"] > 1

    # The first key is complete only when the second one is there.
    desk.allow("0")
    run(main())


def test_a_part_does_not_hold_the_resources_its_input_needs(desk):
    async def main():
        # Together the two sources would need more than there is.
        on = backend(worker=ActorResources(num_cpus=2.0))
        use_backend(on)
        source = parts(desk, on, size=30)
        sums = VirtualDataset.create(
            "sums", Sums, storage=source.storage, inputs={"parts": source}, backend=on
        )
        assert await rows(sums.to_stream(), 0, 29) == [(key, {"x": key + 1}) for key in range(30)]
        assert await rows(sums.to_stream(), 30, 39) == [
            (key, {"x": key + 1}) for key in range(30, 40)
        ]

    try:
        # Every worker takes the whole cluster, so their processes start one after
        # another, which takes long on a busy machine.
        run(main(), timeout=180)
    finally:
        use_backend(None)


# Losses


def test_a_lost_worker_is_replaced_without_a_repetition(desk):
    async def main():
        dataset = parts(desk, crash_at=150, flush=0.01)
        assert await keys(dataset, 0, 299) == list(range(300))
        status = await dataset.status()
        assert status["counters"]["worker_failures"] == 1
        assert status["counters"]["worker_restarts"] == 1
        assert desk.of("split") == [(0, 299)]
        snapshot = await dataset._snapshot()
        stored = [batch async for batch in snapshot.read_batches(0, 299, ["default"])]
        assert sum(len(batch) for batch in stored) == 300

    run(main())


def test_a_part_that_always_loses_its_worker_fails(desk):
    async def main():
        dataset = parts(desk, backend(max_losses=1), source=AlwaysCrashes, crash_at=5, size=1000)
        with pytest.raises(RetrievalError, match="every worker") as failure:
            await dataset.ensure_data(0, 9)
        assert failure.value.dataset_id == "parts"
        assert len(desk.of("range")) == 2

    run(main())


def test_an_error_of_the_source_reaches_the_client_as_it_was(desk):
    async def main():
        dataset = parts(desk, fail_at=7, size=1000)
        with pytest.raises(RetrievalError, match="nothing at 7") as failure:
            await dataset.ensure_data(0, 9)
        cause = failure.value.__cause__
        assert type(cause) is LookupError
        assert isinstance(cause.__cause__, RemoteTraceback)
        assert "_retrieve_range" in str(cause.__cause__)
        # What was complete before is published. The key 6 could have had more.
        assert failure.value.safe_through == 5
        assert await covered(dataset) == [(0, 5)]

    run(main())


def test_errors_that_cannot_be_sent_are_described():
    class Awkward(Exception):
        def __init__(self, one, two):
            super().__init__("only one")

    error = Failure.of(Awkward(1, 2)).error()
    assert isinstance(error, PerperError) and "Awkward: only one" in str(error)


def test_another_coordinator_takes_over(desk):
    async def main():
        dataset = parts(desk, gated=True, size=1000, flush=0.01)
        filling = asyncio.ensure_future(dataset.ensure_data(0, 19))
        for key in range(5):
            desk.allow(str(key))

        async def some_are_published():
            return (await covered(dataset) or [(0, 0)])[0][1] >= 3

        await until(some_are_published, 40)
        before = await dataset.status()
        [part] = before["parts"]
        coordinator = coordinator_of(dataset)
        ray.kill(coordinator, no_restart=False)
        for key in range(5, 20):
            desk.allow(str(key))
        await filling
        assert await keys(dataset, 0, 19) == list(range(20))
        snapshot = await dataset._snapshot()
        stored = [batch async for batch in snapshot.read_batches(0, 19, ["default"])]
        assert sum(len(batch) for batch in stored) == 20
        first, second = sorted(desk.of("range"))
        assert first == (0, 19) and second[0] >= 4  # Only the rest is computed again.
        await dataset.ensure_data(20, 20) if desk.allow("20") else None
        # Whoever worked for the earlier one is refused.
        with pytest.raises(FencedError, match="withdrawn"):
            await ask(coordinator_of(dataset).desk.remote("an earlier run", "covered", []))
        assert part["generation"] == before["generation"] == 1
        history = await dataset._history().snapshot()
        assert history.version > before["table_version"]

    run(main())


def test_a_coordinator_that_lost_the_table_is_fenced(desk):
    async def main():
        dataset = parts(desk, gated=True, size=1000, flush=0.01)
        filling = asyncio.ensure_future(dataset.ensure_data(0, 9))
        desk.allow("0"), desk.allow("1")
        await until(lambda: covered(dataset), 40)
        # Another owner outside of the cluster takes the table over.
        other = parts(desk, LocalBackend(), gated=True, size=1000)
        for key in range(100, 111):
            desk.allow(str(key))
        await other.ensure_data(100, 109)
        for key in range(2, 10):
            desk.allow(str(key))
        with pytest.raises(FencedError):
            await filling
        assert (await dataset.status())["counters"]["fences"] >= 1
        await dataset.ensure_data(0, 9)  # The next request takes it back.
        assert await keys(dataset, 0, 9) == list(range(10))

    run(main())


# Interest


def test_only_what_nobody_needs_is_stopped(desk):
    async def main():
        a, b = parts(desk, gated=True), parts(desk, gated=True)
        first = asyncio.ensure_future(a.ensure_data(0, 199))
        second = asyncio.ensure_future(b.ensure_data(100, 199))
        await until(lambda: len(desk.of("range")) == 2, 40)

        async def both_ask():
            return len((await b.status())["requests"]) == 2

        await until(both_ask)
        await a.close()
        with pytest.raises(PerperError, match="closed"):
            await first
        await until(lambda: desk.of("cancelled") == [(0, 99)])
        for key in range(100, 200):
            desk.allow(str(key))
        await second
        assert await covered(b) == [(100, 199)]
        await until(lambda: len(desk.of("close")) == len(desk.of("start")))
        assert (await b.status())["active_workers"] == 0

    run(main())


def test_the_work_for_a_client_that_vanished_is_stopped(cluster, desk):
    code = """
        import asyncio, sys
        from ray_sources import Desk
        from test_ray import ENVIRONMENT, backend, parts

        desk = Desk(sys.argv[1])
        options = {"runtime_env": ENVIRONMENT}
        on = backend(address=sys.argv[2], lease_timeout=1.0, init_options=options)
        asyncio.run(parts(desk, on, gated=True).ensure_data(0, 9))
    """

    async def main():
        command = [sys.executable, "-c", textwrap.dedent(code), str(desk.directory), cluster]
        env = {**os.environ, "PYTHONPATH": os.path.dirname(__file__)}
        client = await asyncio.create_subprocess_exec(*command, env=env)
        try:
            await until(lambda: desk.of("range"), 40)
            here = parts(desk, gated=True)
            assert len((await here.status())["requests"]) == 1
        finally:
            with contextlib.suppress(ProcessLookupError):  # It has ended on its own.
                client.kill()
            ended = await client.wait()
        assert ended == -signal.SIGKILL
        await until(lambda: desk.of("cancelled") == [(0, 9)], 10)
        assert (await here.status())["coordinator"]["expired_leases"] == 1

    run(main())


def test_a_coordinator_without_work_leaves_and_comes_back(desk):
    async def main():
        dataset = parts(desk, backend(idle_timeout=0.5))
        await dataset.ensure_data(0, 9)
        first = (await dataset.status())["coordinator"]["actor"]

        async def has_left():
            return (await dataset.status())["coordinator"] is None

        await until(has_left)
        await dataset.ensure_data(0, 19)
        assert (await dataset.status())["coordinator"]["actor"] != first
        assert desk.of("range") == [(0, 9), (10, 19)]

    run(main())


# The settings


def test_nothing_is_connected_by_guess():
    code = """
        import asyncio, tempfile
        import ray
        from perper import ConfigurationError
        from perper.ray import RayBackend, RayConfig
        try:
            RayBackend().connect()
        except ConfigurationError as error:
            print("address" in str(error), ray.is_initialized())
    """
    assert python(code).split() == ["True", "True"][:1] + ["False"]
    with pytest.raises(ConfigurationError, match="new cluster"):
        RayConfig(address="auto", num_cpus=2)
    with pytest.raises(ConfigurationError, match="max_workers"):
        RayConfig(max_workers=0)
    with pytest.raises(ConfigurationError, match="num_cpus"):
        ActorResources(num_cpus=-1)


def test_a_cluster_of_its_own_runs_beside_another_one(cluster, desk):
    """§7.1: the address, the name space and the limits are explicit."""
    code = """
        import asyncio, shutil, sys, tempfile
        import ray
        from perper.ray import ActorResources, RayBackend, RayConfig
        from ray_sources import Desk
        from test_ray import ENVIRONMENT, STORE, parts

        directory = tempfile.mkdtemp(prefix="perper-ray-", dir="/tmp")
        on = RayBackend(RayConfig(
            address="local", namespace="second", num_cpus=1, memory=500 * 1024 * 1024,
            object_store_memory=STORE, max_workers=2,
            worker=ActorResources(num_cpus=0.5, memory=50 * 1024 * 1024),
            init_options={
                "include_dashboard": False,
                "_temp_dir": directory,
                "runtime_env": ENVIRONMENT,
            },
        ))
        try:
            dataset = parts(Desk(sys.argv[1]), on)
            asyncio.run(dataset.ensure_data(0, 299))
            total = ray.cluster_resources()
            print(ray.get_runtime_context().gcs_address)
            context = ray.get_runtime_context()
            print(total["CPU"], round(total["memory"] / 1024**2), context.namespace)
        finally:
            ray.shutdown()
            shutil.rmtree(directory)
    """
    *_, address, totals = python(code, desk.directory).strip().splitlines()
    assert address != cluster
    assert totals.split() == ["1.0", "500", "second"]
    assert ray.cluster_resources()["CPU"] == 2.0  # The other one goes on.
    assert len({process for process, in desk.notes("start")}) <= 2


def test_a_worker_that_fits_nowhere_is_reported(desk):
    async def main():
        on = backend(worker=ActorResources(num_cpus=64), start_timeout=1.0)
        with pytest.raises(ConfigurationError, match="'CPU': 64"):
            await parts(desk, on).ensure_data(0, 9)

    run(main())


# Streams in an actor


def test_a_stream_can_run_in_an_actor(cluster):
    async def main():
        records = [(key, {"x": key}) for key in range(1000)]
        source = ListStream(records).map(lambda key, value: {"x": value["x"], "pid": os.getpid()})
        stream = source.offset(-1, 1).in_actor(num_cpus=0.25, buffer_rows=10)
        found = await rows(stream, 10, 900)
        assert [key for key, _ in found] == list(range(9, 902))
        assert {value["pid"] for _, value in found} != {os.getpid()}
        frames = [f async for f in stream.enumerate_range_batched(10, 900)]
        assert sum(map(len, frames)) == 893
        # Leaving early ends the actor.
        reading = stream.enumerate_range(0, 999)
        assert (await anext(reading))[0] == 0
        await reading.aclose()

    use_backend(backend())
    try:
        run(main())
    finally:
        use_backend(None)


class Breaks(ListStream):
    async def enumerate_range(self, from_key, to_key, cancellation_token=None):
        yield 0, {"x": 0}
        raise LookupError("no more")


def test_an_error_in_an_actor_comes_after_what_was_ready(cluster):
    async def main():
        found = []
        with pytest.raises(LookupError, match="no more"):
            async for key, _ in Breaks([]).in_actor(num_cpus=0.25).enumerate_range(0, 9):
                found.append(key)
        assert found == [0]

    use_backend(backend())
    try:
        run(main())
    finally:
        use_backend(None)


# Live input


def feed(desk, on, source=Feed, shards=None, id="feed"):
    params = {"desk": str(desk.directory), "shards": shards or {"default": "default"}}
    return VirtualDataset.create(
        id,
        source,
        params,
        StorageConfig.local(str(desk.directory.parent / "data")),
        PublishConfig(target_file_size_bytes=1 << 20, flush_interval=0.05),
        backend=on,
    )


def live(desk, journal=True, **options):
    settings = {"linger": 0.2, "retry_delay": 0.05, "restart_delay": 0.01, **options}
    return LiveConfig(str(desk.directory.parent / "journal") if journal else None, **settings)


def test_subscribers_share_one_live_source(desk):
    async def main():
        a, b = (feed(desk, backend(live(desk))) for _ in range(2))
        first, second = await asyncio.gather(listen(a), listen(b))
        await until(lambda: desk.of("live"))
        desk.send("default", *([key, key] for key in range(1, 6)))
        await asyncio.gather(*(one.until(lambda l: len(l.rows) == 5) for one in (first, second)))
        assert first.seqs == second.seqs == [1, 2, 3, 4, 5]
        assert desk.of("live") == [("default",)]
        status = await a.status()
        assert status["live"]["retrieve_live_calls"] == 1
        assert status["live"]["leases"] == 2
        await until(lambda: covered(a))
        await first.close()
        desk.send("default", [6, 6])
        await second.until(lambda l: len(l.rows) == 6)
        await second.close()

        async def has_ended():
            return (await a.status())["live"] is None

        await until(has_ended)
        # What was complete at the end is published.
        assert await covered(a) == [(1, 5)]

    run(main())


@pytest.mark.parametrize("width, count", [(8192, 100), (1000, 100), (1000, 4)])
def test_a_registration_fetches_no_more_than_the_buffer(desk, monkeypatch, width, count):
    attach, sizes, limit = _RayLink.attach, [], 16_384

    async def measured(link, lease, reached, *args):
        view = await attach(link, lease, reached, *args)
        if reached is None:
            lanes = view.lanes.values()
            sizes.append(sum(r.batch.nbytes for lane in lanes for r in lane.rows or ()))
        return view

    async def main():
        on = backend(live(desk, buffer_bytes=limit))
        # The shard "b" is behind, so nothing of the partition is published.
        dataset = feed(desk, on, WideFeed, shards={"a": "p", "b": "p"})
        plain = await listen(dataset)
        await until(lambda: len(desk.of("live")) == 2, 40)
        step = 1 if width > 4096 else 4  # The other reader has no more room either.
        for first in range(1, count + 1, step):
            keys = range(first, min(first + step, count + 1))
            desk.send("a", *([key, width] for key in keys))
            await plain.until(lambda l, last=keys[-1]: len(l.seqs) == last)
        monkeypatch.setattr(_RayLink, "attach", measured)
        for ordered in (True, False):
            reader = await dataset.subscribe(ordered=ordered)
            fetched = sizes.pop()
            fits = count * width < limit * 3 // 8
            assert (count * width < fetched <= limit) if fits else (fetched == 0)
            assert reader.held_bytes == kept_bytes(reader) == fetched
            await reader.close()
        assert not sizes
        await plain.close()

    run(main())


def test_a_client_with_less_room_gets_a_large_batch_in_parts(desk):
    """The process that captures has room for the batch many times, and one of its two
    clients does not. Only a single row that is too large for it is an overflow."""
    mib = 1 << 20

    async def main():
        many, few = (
            feed(desk, backend(live(desk, buffer_bytes=size)), source)
            for size, source in ((64 * mib, BatchFeed), (mib, BatchFeed))
        )
        listener = await listen(many)
        await until(lambda: desk.of("live"), 40)
        reader = await few.subscribe(ordered=False)
        desk.send("default", [1, 2100])
        await listener.until(lambda l: len(l.seqs) == 2100)
        assert [rows.batch.num_rows for rows in listener.of(Rows)] == [2100]
        seqs, parts = [], 0
        async with asyncio.timeout(20):
            while len(seqs) < 2100:
                event = await anext(reader)
                if isinstance(event, Rows):
                    seqs += event.batch.column("seq").to_pylist()
                    parts += 1
                assert reader.held_bytes <= mib and kept_bytes(reader) <= mib
        assert seqs == list(range(2100)) and parts > 2
        await reader.close()
        await listener.close()

    run(main())


@pytest.mark.parametrize("ordered", [True, False])
def test_other_partitions_take_no_room_of_a_reader(desk, ordered):
    async def main():
        on = backend(live(desk, buffer_bytes=16_384))
        # One worker has both partitions because of the shard "a", "p" first. That
        # shard is behind, so nothing is published.
        dataset = feed(desk, on, WideFeed, shards={"a": "p q", "b": "p", "c": "q"})
        plain = await listen(dataset)
        await until(lambda: len(desk.of("live")) == 3, 40)
        desk.send("b", [1, 6100])
        await plain.until(lambda l: len(l.seqs) == 1)
        desk.send("c", [1, 32])
        await plain.until(lambda l: len(l.seqs) == 2)
        sizes = [rows.batch.nbytes for rows in plain.of(Rows)]
        assert sizes == [6120, 52]
        reader = await dataset.subscribe(ordered=ordered, partitions=["q"])
        assert [link.partitions for link in reader._follower._links] == [["p", "q"]]
        assert reader.held_bytes == kept_bytes(reader) == 52
        for key in range(2, 8):  # The shared buffer moves on.
            desk.send("b", [key, 4096])
            await plain.until(lambda l, k=key: len(l.seqs) == k + 1)
        desk.send("c", [2, 25], 3)
        desk.send("a", 2)
        found = []
        async with asyncio.timeout(20):
            async for event in reader:
                if isinstance(event, Rows):
                    found += [value["seq"] for _, value in event.rows]
                    break
        assert found[0] == 25
        await reader.close()
        await plain.close()

    run(main())


@pytest.mark.parametrize("ordered", [True, False])
def test_other_partitions_do_not_disturb_a_reader_without_replay(desk, ordered):
    async def main():
        on = backend(live(desk, buffer_bytes=16_384))
        # One worker has both partitions because of the shard "c".
        dataset = feed(desk, on, WideFeed, shards={"a": "q", "b": "p", "c": "p q"})
        plain = await listen(dataset)
        await until(lambda: len(desk.of("live")) == 3, 40)
        reader = await dataset.subscribe(ordered=ordered, partitions=["q"], replay=False)

        async def send(shard, key, size):
            count = len(plain.seqs) + 1
            desk.send(shard, [key, size], key)
            await plain.until(lambda l: len(l.seqs) == count)

        async def read(count):
            seqs = []
            async with asyncio.timeout(20):
                async for event in reader:
                    assert max(reader.held_bytes, kept_bytes(reader)) < 500
                    if isinstance(event, Rows):
                        assert event.partition == "q"
                        seqs += [value["seq"] for _, value in event.rows]
                    if len(seqs) >= count:
                        return seqs

        await send("a", 1, 32)
        await send("b", 1, 4096)
        assert [rows.batch.nbytes for rows in plain.of(Rows)] == [52, 4116]
        desk.send("c", 1)
        assert await read(1) == [32]
        # What it has not read yet is still there when the buffer moves on.
        await send("a", 2, 33)
        for key in range(2, 8):
            await send("b", key, 4096)
        await send("a", 3, 34)
        desk.send("c", 3)
        assert await read(2) == [33, 34]
        await reader.close()
        await plain.close()

    run(main())


@pytest.mark.parametrize("ordered", [True, False])
def test_one_large_record_does_not_displace_another_partition(desk, ordered):
    """Together they do not fit, and nobody has read any of them."""

    async def main():
        on = backend(live(desk, buffer_bytes=4600))
        # One worker has both partitions because of the shard "c".
        dataset = feed(desk, on, WideFeed, shards={"a": "q", "b": "p", "c": "p q"})
        plain = await listen(dataset)
        await until(lambda: len(desk.of("live")) == 3, 40)
        reader = await dataset.subscribe(ordered=ordered, partitions=["q"], replay=False)

        async def first_row():
            async with asyncio.timeout(20):
                async for event in reader:
                    if isinstance(event, Rows):
                        assert event.partition == "q"
                        return event.rows

        desk.send("a", [1, 32], 1)
        await plain.until(lambda l: l.seqs == [32])
        desk.send("b", [1, 4096], 1)
        await plain.until(lambda l: l.seqs == [32, 4096])
        if ordered:
            desk.send("c", 1)
        assert [rows.batch.nbytes for rows in plain.of(Rows)] == [52, 4116]
        [(key, value)] = await first_row()
        assert (key, value["seq"]) == (1, 32)
        await reader.close()
        await plain.close()

    run(main())


@pytest.mark.parametrize("ordered", [True, False])
def test_what_paused_subscribers_were_given_takes_no_room(desk, ordered):
    """They have it, although they do not ask for more. The subscriber of the
    large record is not ordered: it could not hold so much back itself. All the
    records together are more than the buffer. The large one alone leaves room
    for the small events that come before its subscriber asks for it."""
    small, large = 10_000, 20_000

    async def main():
        on = backend(live(desk, buffer_bytes=40_000))
        # One worker has all partitions because of the shard "all".
        own = {name: name for name in "pqrs"}
        dataset = feed(desk, on, WideFeed, shards={**own, "all": "p q r s"})
        plain = await listen(dataset)
        await until(lambda: len(desk.of("live")) == 5, 40)
        desk.send("all", 1)
        readers = {
            name: await dataset.subscribe(
                ordered=ordered and name != "p", partitions=[name], replay=False
            )
            for name in "pqrs"
        }

        async def first_seq(name):
            async with asyncio.timeout(20):
                async for event in readers[name]:
                    if isinstance(event, Rows):
                        [(_, value)] = event.rows
                        return value["seq"]

        for name in "qrs":
            desk.send(name, [1, small], *[1] * ordered)
            assert await first_seq(name) == small  # And then the subscriber pauses.
        await plain.until(lambda l: l.seqs == [small] * 3)
        desk.send("p", [1, large])
        await plain.until(lambda l: l.seqs == [small] * 3 + [large])
        assert [rows.batch.nbytes for rows in plain.of(Rows)] == [small + 20] * 3 + [large + 20]
        assert await first_seq("p") == large
        for each in (plain, *readers.values()):
            await each.close()

    run(main())


def test_the_input_counts_also_what_has_no_room(desk):
    async def main():
        on = backend(live(desk, unpublished_bytes=4000), idle_timeout=30)
        dataset = feed(desk, on, WideFeed)
        listener = await listen(dataset)
        await until(lambda: desk.of("live"))
        desk.send("default", [1, 8000])
        await listener.until(lambda l: l.of(Gap))
        status = await dataset.status()
        captured, counters = status["live"], status["counters"]
        assert captured["overflows"] == 1 and captured["rows"] == counters["input_rows"] == 1
        assert captured["bytes"] == counters["input_bytes"] >= 8000
        desk.send("default", [2, 2], [3, 3])
        await listener.until(lambda l: l.seqs == [2, 3])
        await listener.close()

        async def has_ended():
            return (await dataset.status())["live"] is None

        # The input of a capture that has ended stays counted.
        await until(has_ended)
        after = (await dataset.status())["counters"]
        assert after["input_rows"] == 3 and after["input_bytes"] > counters["input_bytes"]

    run(main())


def test_records_that_are_lost_again_after_they_were_filled_are_a_new_gap(desk):
    """The live process hears of what was filled from the coordinator."""

    async def main():
        dataset = feed(desk, backend(live(desk, unpublished_bytes=4000)), WideFeed)
        listener = await listen(dataset)
        await until(lambda: desk.of("live"))
        desk.send("default", [1, 1], [5, 5], 5)
        await until(lambda: published_to(dataset, 5))
        for count, seq in enumerate((8000, 9000), 1):
            desk.send("default", [2, seq])
            await listener.until(lambda l, count=count: len(l.of(Gap)) == count)
            await until(dataset.declared_gaps)
            gap = listener.of(Gap)[-1]
            assert await dataset.declared_gaps() == [gap]
            for _ in range(2):
                await dataset.fill_gap(gap, [(2, {"seq": seq, "text": ""})])
                assert await dataset.declared_gaps() == []
        found = [value["seq"] for _, value in await rows(dataset.to_stream(), 1, 5)]
        assert found == [1, 8000, 9000, 5]
        await listener.close()

    run(main())


@pytest.mark.parametrize("is_told", [False, True])
def test_a_fill_of_an_earlier_release_is_not_repeated(desk, is_told):
    """Unless the live process has told of another loss of these keys."""
    record = (2, {"seq": 8000, "text": ""})

    async def main():
        on = backend(live(desk, unpublished_bytes=4000), idle_timeout=30)
        dataset = feed(desk, on, WideFeed)
        listener = await listen(dataset)
        await until(lambda: desk.of("live"))
        desk.send("default", [1, 1], [5, 5], 5)
        await until(lambda: published_to(dataset, 5))
        desk.send("default", [2, 8000])
        [gap] = await until(dataset.declared_gaps)
        frame = _frames.rows_to_frame([record])
        await on.add_late(dataset, "default", frame, gap.name, {gap.name: None})
        assert await dataset.declared_gaps() == []
        await listener.close()

        async def has_ended():
            return (await dataset.status())["live"] is None

        async def seqs():
            return [value["seq"] for _, value in await rows(dataset.to_stream(), 1, 5)]

        await until(has_ended)
        if is_told:
            listener = await listen(dataset, 1)
            await until(lambda: len(desk.of("live")) == 2)
            desk.send("default", [2, 8000])
            await listener.until(lambda l: l.of(Gap))
            gap = listener.of(Gap)[0]
        for _ in range(2):
            await dataset.fill_gap(gap, [record])
            assert await seqs() == [1, 8000, *([8000] if is_told else []), 5]
            assert await dataset.declared_gaps() == []
        for _ in range(2):
            await dataset.fill_gap(gap, [record, record])
            assert await seqs() == [1, *[8000] * (3 if is_told else 2), 5]
        await listener.close()

    run(main())


def test_the_loss_of_the_live_process_is_a_declared_gap(desk):
    async def main():
        dataset = feed(desk, backend(live(desk)))
        listener = await listen(dataset)
        await until(lambda: desk.of("live"))
        desk.send("default", [1, 1], [2, 2], [3, 3])
        await listener.until(lambda l: len(l.rows) == 3)
        desk.send("default", "crash")
        await until(lambda: len(desk.of("live")) == 2, 40)
        desk.send("default", [10, 10], [11, 11])
        await listener.until(lambda l: len(l.rows) >= 5, 40)
        # The records before the crash were safe in the journal.
        assert listener.seqs == [1, 2, 3, 10, 11]
        [gap] = listener.of(Gap)
        assert (gap.from_key, gap.to_key) == (3, 9)
        await until(lambda: published_to(dataset, 10))
        found = [value["seq"] for _, value in await rows(dataset.to_stream(), 1, 10)]
        assert found == [1, 2, 3, 10]
        assert (await dataset.status())["counters"]["live_source_failures"] == 1
        await listener.close()

    run(main())


def test_a_reader_whose_first_link_is_lost_gets_everything_from_the_next_one(desk):
    """The process ends after the subscription has its link and before the first view."""

    async def main():
        dataset = feed(desk, backend(live(desk)))
        lease = await dataset.start_live()
        await until(lambda: desk.of("live"))
        desk.send("default", *([key, key] for key in range(10, 21)), 20)
        await until(lambda: published_to(dataset, 20))
        subscription = await dataset.subscribe(10)
        [link] = subscription._follower._links
        ray.kill(link._actor)
        reader = Listener(subscription)
        await until(lambda: len(desk.of("live")) == 2, 40)
        desk.send("default", [21, 21], 21)
        await reader.until(lambda l: 21 in l.seqs, 40)
        assert reader.seqs == list(range(10, 22))
        assert not reader.of(Gap)
        await reader.close()
        await dataset.stop_live(lease)

    run(main())


@pytest.mark.parametrize("on_ray", [True, False])
@pytest.mark.parametrize("before", ["badcfehgji", "ijghefcdab", "abdcfehgji"])
def test_a_journal_with_only_notes_of_many_shards_is_found_in_the_order_of_the_source(
    desk, before, on_ray
):
    """An earlier release has named it as the source has listed its ten shards or, for the
    last one, as the shards were put into one group on Ray. In another order nobody can say
    whose it is, and it stays as it was."""
    config = live(desk)
    shards = {name: "x" for name in "bcefghij"} | {"a": "y", "d": "x y"}
    dataset = feed(
        desk, backend(config) if on_ray else LocalBackend(live=config), Listed, shards
    )
    names = [dataset.storage.location, repr(dataset.stream_id), *before]
    path = desk.directory.parent / "journal" / _digest(names)
    lost = Gap("x", "b", 5, 5, (), "overflow")
    note = _to_note([_Entry("gap", "b", _Marks(5, 5, 4), "x", keys=(5, 5), reason=lost.reason)])
    journal, _ = Journal.open(path, config.unpublished_bytes, 4096)
    journal.note(note)
    journal.close()

    async def main():
        for order in ("abcdefghij", "badcfehgji", "abcdefghij"):
            (desk.directory / "order").write_text(order)
            subscription = await dataset.subscribe(0)
            if path.exists() and order == "abcdefghij":
                with pytest.raises(ConfigurationError, match=f"{path.name}.*in that order"):
                    await anext(subscription)
                assert last_note(path) == note
                await subscription.close()
                continue
            reader = Listener(subscription)
            await reader.until(lambda l: any(g.loss == lost.loss for g in l.of(Gap)), 40)
            assert not path.exists()
            await reader.close()

    run(main(), timeout=120)
    [left] = (desk.directory.parent / "journal").iterdir()
    assert left.name == _digest([*names[:2], *sorted(before)])


def _digest(names):
    return hashlib.sha256("\n".join(names).encode()).hexdigest()[:32]


@pytest.mark.parametrize("lost", ["x", "y"])
def test_each_group_goes_on_when_the_next_links_come_in_another_order(desk, lost):
    """One of two processes ends before the first view, and the source lists its shards the
    other way round from then on."""

    async def main():
        dataset = feed(desk, backend(live(desk)), Shuffled, {"a": "x", "b": "y"})
        lease = await dataset.start_live()
        await until(lambda: len(desk.of("live")) == 2, 40)
        for shard, begin in (("a", 0), ("b", 1000)):
            desk.send(shard, *([key, begin + key] for key in range(10, 21)), 20)
        for partition in "xy":
            await until(lambda p=partition: published_to(dataset, 20, p))
        subscription = await dataset.subscribe(10)
        links = subscription._follower._links
        assert [link.partitions for link in links] == [["x"], ["y"]]
        desk.allow("reversed")
        ray.kill(next(link for link in links if link.partitions == [lost])._actor)
        reader = Listener(subscription)
        await until(lambda: len(desk.of("live")) == 3, 40)
        for shard, begin in (("a", 0), ("b", 1000)):
            desk.send(shard, *([key, begin + key] for key in range(21, 31)), 30)
        await reader.until(lambda l: {30, 1030} <= {*l.seqs}, 40)
        for begin in (0, 1000):
            seqs = [seq for seq in reader.seqs if seq // 1000 == begin // 1000]
            assert seqs == [begin + key for key in range(10, 31)]
        assert not reader.of(Gap)
        await reader.close()
        await dataset.stop_live(lease)

    # Three processes start, two of them one after the other.
    run(main(), timeout=180)


async def published_to(dataset, key, partition="default"):
    return any(start <= key <= end for start, end in await covered(dataset, partition))


def test_a_subscriber_goes_on_after_the_loss_of_the_coordinator(desk):
    async def main():
        on = backend(live(desk, journal=False))
        dataset = feed(desk, on, FeedWithHistory)
        desk.send("default", [1, 1], [2, 2], [3, 3])
        listener = await listen(dataset, 1)
        await until(lambda: desk.of("live"))
        desk.send("default", [4, 4], [5, 5])
        await listener.until(lambda l: len(l.rows) >= 5)
        ray.kill(coordinator_of(dataset), no_restart=False)
        await until(lambda: len(desk.of("live")) == 2, 40)
        desk.send("default", [6, 6], [7, 7], [8, 8])
        await listener.until(lambda l: len(l.rows) >= 8, 40)
        assert listener.seqs == [1, 2, 3, 4, 5, 6, 7, 8]
        assert not listener.of(Gap)
        await listener.close()

    run(main())


def test_a_late_row_outlives_a_capture_that_ends_without_the_storage(desk):
    """Its key is published, so the next capture has to know that the row is missing. The
    coordinator remembers it, also when nobody needs it for a while."""

    async def main():
        on = backend(live(desk, journal=False), idle_timeout=1.0)
        dataset = feed(desk, on, FeedWithHistory)
        desk.send("default", [5, 5])
        listener = await listen(dataset, 5)
        await until(lambda: desk.of("live"))
        desk.send("default", 50)

        async def is_complete():
            return await covered(dataset) == [(5, 50)]

        await until(is_complete)

        async def captured():  # Without a look at the storage.
            return (await on.status(dataset))["live"]

        failed = (await captured())["publication_failures"]
        with outage(desk.directory.parent / "data"):
            desk.send("default", [25, 25])

            async def has_failed():
                return (await captured())["publication_failures"] > failed

            await until(has_failed, 40)
            await leave(listener)

            async def has_ended():
                return await captured() is None

            await until(has_ended, 40)
        await asyncio.sleep(4)
        listener = await listen(dataset, 5)

        async def has_both():
            return await keys(dataset, 5, 50) == [5, 25]

        await until(has_both, 40)
        assert await covered(dataset) == [(5, 50)]
        await listener.close()

    run(main())


@pytest.mark.parametrize("when", ["before it is stored", "while it is read again"])
def test_a_late_row_outlives_a_crash_of_the_capture(desk, when):
    """The coordinator remembers it until the row is in the table."""
    is_read = when == "while it is read again"

    async def main():
        on = backend(live(desk, journal=False))
        dataset = feed(desk, on, SlowRereads)
        desk.send("default", [5, 5])
        listener = await listen(dataset, 5)
        await until(lambda: desk.of("live"))
        desk.send("default", 50)

        async def is_complete():
            return await covered(dataset) == [(5, 50)]

        await until(is_complete)

        async def status():  # Without a look at the storage.
            return await on.status(dataset)

        before = await status()
        with outage(desk.directory.parent / "data"):
            desk.send("default", [25, 25])

            async def has_failed():
                failed = before["live"]["publication_failures"]
                return (await status())["live"]["publication_failures"] > failed

            await until(has_failed, 40)
            if not is_read:
                desk.send("default", "crash")
            await leave(listener)

            async def has_ended():
                return (await status())["live"] is None

            await until(has_ended, 40)
        connections = len(desk.of("live"))
        listener = await listen(dataset, 5)
        await until(lambda: (25, 25) in desk.of("range"), 40)
        if is_read:
            desk.send("default", "crash")
            connections += 1
        await until(lambda: len(desk.of("live")) > connections, 40)
        desk.allow("reread")
        desk.send("default", [60, 60], 70, "end")
        await listener.until(lambda l: l.of(Ended), 40)
        assert await keys(dataset, 5, 70) == [5, 25, 60]
        assert await covered(dataset) == [(5, 70)]
        after = await status()
        assert after["coordinator"]["actor"] == before["coordinator"]["actor"]
        await listener.close()

    run(main())


@pytest.mark.parametrize("journal", [False, True])
@pytest.mark.parametrize("when", ["at once", "while another one waits"])
def test_a_late_row_that_was_taken_outlives_a_crash(desk, when, journal):
    """Also when nothing was published or tried between the row and the crash."""

    async def main():
        on = backend(live(desk, journal=journal))
        dataset = feed(desk, on, FeedWithHistory)
        desk.send("default", [5, 5])
        listener = await listen(dataset, 5)
        await until(lambda: desk.of("live"))
        desk.send("default", 50)

        async def is_complete():
            return await covered(dataset) == [(5, 50)]

        await until(is_complete)
        before = await on.status(dataset)
        expected = [5, 25, 60]
        if when == "at once":
            desk.send("default", [25, 25], "crash")
        else:
            expected.insert(1, 22)

            async def has_failed():
                return (await on.status(dataset))["live"]["publication_failures"]

            async def both_wait():
                return (await on.status(dataset))["live"]["late_rows_waiting"] == 2

            with outage(desk.directory.parent / "data"):
                desk.send("default", [22, 22])
                await until(has_failed, 40)
                desk.send("default", [25, 25])
                await until(both_wait, 40)
                desk.send("default", "crash")
                await leave(listener)

                async def has_ended():
                    return (await on.status(dataset))["live"] is None

                await until(has_ended, 40)
            listener = await listen(dataset, 5)
        await until(lambda: len(desk.of("live")) > 1, 40)
        desk.send("default", [60, 60], 70, "end")
        await listener.until(lambda l: l.of(Ended), 40)
        assert await keys(dataset, 5, 70) == expected
        assert await covered(dataset) == [(5, 70)]
        after = await on.status(dataset)
        assert after["coordinator"]["actor"] == before["coordinator"]["actor"]
        await listener.close()

    run(main())


def test_history_continues_to_live_records_without_a_gap(desk):
    async def main():
        dataset = feed(desk, backend(live(desk, journal=False)), FeedWithHistory)
        desk.send("default", [1, 1], [2, 2], [2, 3])

        async def go_live():
            await until(lambda: desk.of("live"), 40)
            # Also the last key of the history gets another record.
            desk.send("default", [2, 4], [3, 5], [4, 6])

        going = asyncio.ensure_future(go_live())
        found = []
        async for _, value in dataset.to_stream().enumerate_from(1):
            found.append(value["seq"])
            if len(found) == 6:
                break
        await going
        assert sorted(found) == [1, 2, 3, 4, 5, 6]

    run(main())


def test_a_partition_waits_for_all_of_its_shards(desk):
    shards = {"a": "x", "b": "x", "c": "y"}

    async def main():
        dataset = feed(desk, backend(live(desk)), shards=shards)
        listener = await listen(dataset)
        await until(lambda: len(desk.of("live")) == 3, 40)
        # The shards of one partition have one process, the other has its own.
        processes = {shard: process for process, shard in desk.notes("live")}
        assert processes["a"] == processes["b"] != processes["c"]
        desk.send("a", *([key, key] for key in range(1, 10)))
        desk.send("c", [5, 50], [6, 60])
        await until(lambda: published_to(dataset, 5, "y"))
        await listener.until(lambda l: len(l.rows) == 11)
        assert await covered(dataset, "x") == []
        desk.send("b", 4)
        await until(lambda: published_to(dataset, 4, "x"))
        assert await covered(dataset, "x") == [(1, 4)]
        marks = [e.through_key for e in listener.of(Watermark) if e.partition == "x"]
        assert marks == sorted(set(marks)) and marks[-1] == 4
        status = (await dataset.status())["live"]
        assert set(status["shards"]) == {"a", "b", "c"}
        assert status["partitions"]["x"]["watermark"] == 4
        await listener.close()

    run(main())


def test_the_other_partitions_go_on_when_one_is_taken_over(desk):
    """The process with the live input learns of it from the coordinator, which
    remembers it for the next one."""
    role = "role/live%2Fx"

    def take_over(coordinator):
        [current] = coordinator._runs._runs.values()

        async def publish():
            snapshot = await current._publisher.refresh()
            held = json.dumps({"epoch": 2, "holder": "f" * 32})
            await current._publisher.publish(
                [], {role: held}, expected={role: snapshot.facts[role]}
            )

        # Ray calls this outside of the loop of the coordinator.
        asyncio.run_coroutine_threadsafe(publish(), current._loop).result(20)

    async def main():
        dataset = feed(desk, backend(live(desk), idle_timeout=30), shards={"a": "x y"})
        every, own = await listen(dataset), await listen(dataset, partitions=["y"])
        await until(lambda: desk.of("live"), 40)
        desk.send("a", ["x", 1, 1], ["y", 2, 2], 5)
        await until(lambda: published_to(dataset, 5, "x"))
        await until(lambda: published_to(dataset, 5, "y"))
        await coordinator_of(dataset).__ray_call__.remote(take_over)
        desk.send("a", ["x", 11, 11], ["y", 12, 12], 15)
        # The next subscription to it is refused.
        for ended in (every.task, dataset.subscribe()):
            with pytest.raises(FencedError) as caught:
                async with asyncio.timeout(20):
                    await ended
            error = caught.value
            assert (error.role, error.epoch, error.holder) == ("live/x", 1, "f" * 32)
        await every.subscription.close()
        await until(lambda: published_to(dataset, 15, "y"))
        await own.until(lambda l: l.seqs == [2, 12])
        assert await covered(dataset, "x") == [(1, 5)]
        assert json.loads((await dataset._snapshot(pins=False)).facts[role])["epoch"] == 2
        await own.close()

    run(main())


def test_the_end_of_a_source_releases_nothing_of_another_partition(desk):
    shards = {"a": "p", "b": "p", "c": "q"}

    async def main():
        dataset = feed(desk, backend(live(desk)), shards=shards)
        plain = await listen(dataset)
        strict = await listen(dataset, ordered=True)
        await until(lambda: len(desk.of("live")) == 3, 40)
        desk.send("a", [1, 1], [100, 100])
        desk.send("b", [1, 1001])
        desk.send("c", [7, 7])
        await plain.until(lambda l: len(l.rows) == 4)
        desk.send("c", "end")
        await strict.until(lambda l: l.of(Ended))
        assert strict.of(Ended) == [Ended(("q",))]
        assert strict.seqs == [7]
        desk.send("b", [2, 1002], 101)
        desk.send("a", 101)
        await strict.until(lambda l: len(l.rows) == 5)
        assert [key for key, _ in strict.rows] == [7, 1, 1, 2, 100]
        await strict.close()
        await plain.close()

    run(main())


# A live source holds its resources as long as anybody listens


def sized(desk, live_cpus, worker_cpus, **options):
    live_size, size = (ActorResources(num_cpus=n) for n in (live_cpus, worker_cpus))
    return RayBackend(RayConfig(live=live_size, worker=size, **options), live(desk))


def test_a_live_source_leaves_room_for_its_own_history(desk):
    async def main():
        on = sized(desk, 2, 1, start_timeout=1.0)
        dataset = feed(desk, on, FeedWithHistory)
        desk.send("default", [1, 1], [2, 2])
        await on.maintain(dataset, MaintenanceConfig())  # The coordinator runs.
        began = time.monotonic()
        with pytest.raises(ConfigurationError, match="reads the history beside them"):
            await dataset.subscribe(1)
        assert time.monotonic() - began < 20
        assert desk.of("live") == []
        # Nothing stays reserved.
        await dataset.ensure_data(1, 2)
        assert desk.of("range") == [(1, 2)]

    run(main())


def test_history_and_live_input_share_all_there_is(desk):
    async def main():
        dataset = feed(desk, sized(desk, 1, 1, start_timeout=1.0), FeedWithHistory)
        desk.send("default", [1, 1], [2, 2])
        listener = await listen(dataset)
        await until(lambda: desk.of("live"), 40)
        async with asyncio.timeout(40):
            await dataset.ensure_data(1, 2)
        assert desk.of("range") == [(1, 2)]
        await listener.close()

    run(main())


def test_a_live_source_without_history_may_take_everything(desk):
    async def main():
        dataset = feed(desk, sized(desk, 2, 1))
        listener = await listen(dataset)
        await until(lambda: desk.of("live"), 40)
        desk.send("default", [1, 1])
        await listener.until(lambda l: l.seqs == [1])
        await listener.close()

    run(main())


class Occupant:
    async def is_there(self):
        return True


async def everything_free():
    await until(lambda: ray.available_resources().get("CPU") == 2.0, 40)


def test_a_worker_without_a_free_place_is_reported_in_time(desk):
    async def main():
        on = backend(worker=ActorResources(num_cpus=1), start_timeout=1.0)
        dataset = parts(desk, on)
        await on.maintain(dataset, MaintenanceConfig())
        await everything_free()
        occupant = ray.remote(Occupant).options(num_cpus=2).remote()
        try:
            assert await occupant.is_there.remote()
            await until(lambda: ray.available_resources().get("CPU", 0) == 0)
            began = time.monotonic()
            with pytest.raises(ResourcesUnavailableError, match=r"within 1.0 s.*'CPU': 1"):
                await dataset.ensure_data(0, 9)
            assert 1 <= time.monotonic() - began < 20
            assert desk.of("range") == desk.of("start") == []
        finally:
            ray.kill(occupant)
        await everything_free()
        await dataset.ensure_data(0, 9)

    run(main())


def test_a_worker_waits_for_others_of_its_dataset(cluster):
    async def main():
        await everything_free()
        both = ActorResources(num_cpus=2)
        first, second = (ray.remote(Occupant).options(num_cpus=2).remote() for _ in range(2))
        try:
            await first.is_there.remote()
            await until(lambda: ray.available_resources().get("CPU", 0) == 0)
            config, are_busy = RayConfig(start_timeout=0.5), True
            waiting = asyncio.ensure_future(
                wait_for_start(second, both, config, "it", lambda: are_busy)
            )
            await asyncio.sleep(2)
            assert not waiting.done()
            ray.kill(first)
            await second.is_there.remote()
            are_busy = False
            await waiting
        finally:
            ray.kill(first)
            ray.kill(second)

    run(main())


def test_a_broken_live_source_says_why(desk):
    async def main():
        dataset = feed(desk, backend(live(desk)))
        listener = await listen(dataset)
        await until(lambda: desk.of("live"))
        desk.send("default", "refuse")
        with pytest.raises(TypeError, match="broken"):
            await asyncio.wait_for(asyncio.shield(listener.task), 20)

    run(main())


def test_late_rows_reach_subscribers_in_other_processes(desk):
    async def main():
        on = backend(live(desk))
        dataset = feed(desk, on)
        listener = await listen(dataset)
        await until(lambda: desk.of("live"))
        desk.send("default", [1, 1], [2, 2], [5, 5], [6, 6])
        await until(lambda: published_to(dataset, 5))
        await listener.until(lambda l: len(l.rows) == 4)
        await on.add_late(dataset, "default", pd.DataFrame({"key": [2], "seq": [7]}), "by-hand", {})
        await listener.until(lambda l: l.of(Invalidated))
        assert listener.of(Invalidated)[0].intervals == ((2, 2),)
        await listener.close()

    run(main())


async def seqs_of(dataset, partition, from_key, to_key):
    snapshot = await dataset._snapshot()
    scan = snapshot.read_batches(from_key, to_key, [partition])
    return [seq async for batch in scan for seq in batch.rows.column("seq").to_pylist()]


def test_a_late_row_is_told_while_two_coordinators_are_followed(desk):
    """The partitions share no shard, so each has a process and a link of its own. What
    the reader of one finds in the table for the other one is not lost."""

    async def main():
        dataset = feed(desk, backend(live(desk)), shards={"a": "x", "c": "y"})
        keeper = await listen(dataset, 1)
        await until(lambda: len(desk.of("live")) == 2)
        for last in range(10, 130, 10):  # Several files, so "x" is read in several steps.
            for shard, name in ("ax", "cy") if last == 10 else ("ax",):
                desk.send(shard, [last - 9, last - 9], last)
                await until(lambda n=name, k=last: published_to(dataset, k, n))
        reader = await dataset.subscribe(1)
        seen = []

        async def read_until(kind, partition, is_it):
            async with asyncio.timeout(20):
                while not any(
                    isinstance(e, kind) and e.partition == partition and is_it(e) for e in seen
                ):
                    seen.append(await anext(reader))

        await read_until(Watermark, "y", lambda _: True)
        await read_until(Rows, "x", lambda _: True)
        for shard, name in ("ax", "cy"):
            desk.send(shard, [5, 777])

            async def is_stored(name=name):
                return 777 in await seqs_of(dataset, name, 1, 10)

            await until(is_stored)
        await asyncio.sleep(0.5)  # Nobody takes anything from "x" while "y" hears of it.
        for key in (145, 195):  # When it has the second one, it had to hear of the row.
            desk.send("a", [key, key], key + 5)
            await read_until(Watermark, "x", lambda e, k=key: e.through_key == k + 5)
        of_x = [e for e in seen if getattr(e, "partition", None) == "x"]
        told = [keys for e in of_x if isinstance(e, Invalidated) for keys in e.intervals]
        read = [value["seq"] for e in of_x if isinstance(e, Rows) for _, value in e.rows]
        assert (5, 5) in told or 777 in read
        await reader.close()
        await keeper.close()

    run(main())


def test_a_busy_reader_of_two_coordinators_closes_at_once(desk):
    async def main():
        dataset = feed(desk, backend(live(desk)), shards={"a": "x", "c": "y"})
        reader = await dataset.subscribe(1)
        await until(lambda: len(desk.of("live")) == 2)
        for shard in "ac":
            desk.send(shard, *(each for key in range(1, 60) for each in ([key, key], key)))
        async with asyncio.timeout(20):
            while not isinstance(await anext(reader), Rows):
                pass
        await asyncio.sleep(0.5)  # Both have more, and there is room for one of them.
        async with asyncio.timeout(2):
            await reader.close()

        async def has_ended():
            return (await dataset.status())["live"] is None

        await until(has_ended)  # No lease is left.

    run(main())


def test_shards_that_share_a_partition_stay_together():
    shards = {
        "a": LiveShard(("x",)),
        "b": LiveShard(("y",)),
        "c": LiveShard(("z",)),
        "d": LiveShard(("x", "y")),
    }
    for names in itertools.permutations(shards):  # The order says nothing.
        groups = connected_shards({name: shards[name] for name in names})
        assert [list(group) for group in groups] == [["a", "b", "d"], ["c"]]


# Maintenance and observation


def test_maintenance_runs_beside_readers(desk):
    async def main():
        dataset = parts(desk, size=5, flush=60)
        await dataset.ensure_data(0, 99)
        old = await dataset._snapshot()
        before = len(old.files)
        reading = dataset.to_stream(version=old.version).enumerate_range(0, 99)
        found = [(await anext(reading))[0]]
        config = MaintenanceConfig(min_small_files=2)
        filling = asyncio.ensure_future(dataset.ensure_data(100, 149))
        report = await dataset.maintain(config)
        await filling
        # One file has the rows and another one the covered keys.
        assert report["files_before"] >= before and report["files_after"] == 2, report
        found += [key async for key, _ in reading]
        assert found == list(range(100))
        assert await keys(dataset, 0, 149) == list(range(150))
        status = await dataset.status()
        assert status["counters"]["optimize_runs"] == 1
        assert status["counters"]["vacuum_runs"] == 1
        assert status["counters"]["bytes_rewritten"] > 0
        assert old.version in status["pinned_versions"]

    run(main())


def test_a_publication_of_another_client_starts_the_merge(desk):
    async def main():
        on, other = backend(), parts(desk, size=5, flush=60)
        await other.ensure_data(0, 4)
        dataset = parts(desk, on, size=5, flush=60)
        # The next regular look is an hour away.
        config = MaintenanceConfig(
            min_small_files=100, max_small_file_age=0.2, check_interval=3600
        )
        runner, stop = MaintenanceRunner({"parts": dataset}, config), asyncio.Event()
        await asyncio.sleep(0.3)
        running = asyncio.ensure_future(runner.run(stop))
        await until(lambda: runner.status()["reports"].get("parts"))
        assert runner.status()["reports"]["parts"]["optimize_version"] is None

        await other.ensure_data(5, 9)
        await until(lambda: runner.status()["reports"]["parts"]["optimize_version"])
        stop.set()
        await asyncio.wait_for(running, 20)
        assert await keys(dataset, 0, 9) == list(range(10))

    run(main())


def test_whoever_waits_for_a_publication_does_not_keep_the_coordinator(desk):
    async def main():
        on = backend(idle_timeout=1.0, lease_timeout=1.5)
        dataset = parts(desk, on)
        # In a store of objects the news come from the coordinator. Nobody has to
        # work for the table before the first look at it.
        seen = await on.wait_published(dataset, None)
        assert (await dataset.status())["coordinator"] is None
        waiting = asyncio.ensure_future(on.wait_published(dataset, seen))
        await asyncio.sleep(0.1)
        assert not waiting.done()
        await dataset.ensure_data(0, 9)
        seen = await asyncio.wait_for(waiting, 20)

        async def news():
            nonlocal seen
            while True:
                seen = await on.wait_published(dataset, seen)

        watching = asyncio.ensure_future(news())

        async def has_left():
            return (await dataset.status())["coordinator"] is None

        await until(has_left)
        before = seen
        await dataset.ensure_data(10, 19)
        await until(lambda: seen not in (before, ()))
        watching.cancel()

    run(main())


def test_many_may_ask_for_the_status_of_a_busy_worker(desk):
    async def main():
        dataset = parts(desk, gated=True, size=1000)
        asking = asyncio.ensure_future(dataset.ensure_data(0, 9))
        await until(lambda: desk.of("range"), 40)
        for _ in range(3):
            found = await asyncio.gather(*(dataset.status() for _ in range(20)))
            assert all(len(status["requests"]) == 1 for status in found)
        # And the worker can still be stopped meanwhile.
        looking = asyncio.gather(*(dataset.status() for _ in range(20)))
        asking.cancel()
        await looking
        await until(lambda: desk.of("cancelled") and desk.of("close"))

    run(main())


def test_the_status_measures_the_workers(desk):
    async def main():
        dataset = VirtualDataset.create(
            "noise",
            Noise,
            {"device": "A"},
            StorageConfig.local(str(desk.directory.parent / "data")),
            PublishConfig(target_file_size_bytes=1 << 20, flush_interval=60),
            backend=backend(max_workers=2),
        )
        asking = asyncio.ensure_future(dataset.ensure_data(0, 511))
        samples = []
        while not asking.done():
            samples.append(await dataset.status())
            await asyncio.sleep(0.001)
        await asking
        check_measurements(samples, await dataset.status(), rows=512, row_bytes=32_768)

    run(main())
