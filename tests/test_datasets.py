"""One source class, shared filling and proven coverage (§7.3)."""

import asyncio
import hashlib
import inspect
import json
import os
import threading
from pathlib import Path

import pyarrow as pa
import pyarrow.parquet as pq
import pytest

from perper import (
    ConfigurationError,
    LocalBackend,
    PerperError,
    PublishConfig,
    RetrievalError,
    SplitRangeError,
    UncoveredError,
    UnsupportedOperationError,
    VirtualDataset,
    VirtualDatasetWorker,
    VirtualStreamDataset,
    _core,
)
from perper.backend import use_backend
from perper.catalog import DatasetResolver
from perper.dataset.local import _Run
from perper.dataset.worker import WorkerContext
from perper.errors import FencedError, InvalidInputError
from perper.live import LiveConfig
from support import Empty, ListStream, Measurements, by, rows, run

SCHEMA = pa.schema([("x", pa.int64())])
SCHEMA_WITH_KEY = pa.schema([pa.field("key", pa.int64(), nullable=False), ("x", pa.int64())])


@pytest.fixture(autouse=True)
def no_calls():
    Measurements.calls = []


def measurements(**options):
    options = {"params": {"device": "A"}, **options}
    return VirtualDataset.create(id="measurements", worker_type=Measurements, **options)


def values(from_key, to_key, device="A", scale=1.0):
    return [
        (key, {"device": device, "x": key * scale})
        for key in range(from_key, to_key + 1)
        if key % 2 == 0
    ]


def test_one_class_gives_one_dataset_in_every_way(storage):
    class Client(VirtualDataset):
        worker_type = Measurements

        def __init__(self, device, storage=None):
            super().__init__("measurements", params={"device": device}, storage=storage)

        async def latest(self, to_key):
            return (await rows(self.to_stream(), 0, to_key))[-1]

    async def main():
        by_name, by_client = DatasetResolver(), DatasetResolver()
        by_name.register("measurements", Measurements)
        by_client.register("measurements", Client)
        clients = [
            measurements(),
            by_name.get_dataset("measurements", device="A"),
            by_client.get_dataset("measurements", device="A"),
            await Client("A"),
        ]
        assert len({client.stream_id for client in clients}) == 1
        for client in clients:
            assert await rows(client.to_stream(), 0, 9) == values(0, 9)
        assert Measurements.calls == [(0, 9)]
        assert await clients[2].latest(9) == (8, {"device": "A", "x": 8.0})
        # Another configuration of the same type gets its own parameters.
        other = measurements(params={"device": "B", "scale": 0.5})
        assert await rows(other.to_stream(), 0, 9) == values(0, 9, "B", 0.5)
        assert await rows(clients[0].to_stream(), 0, 9) == values(0, 9)

    run(main())


def test_the_arguments_of_split_range_are_read_once(storage, monkeypatch):
    seen = []

    class Divided(VirtualDatasetWorker):
        schema = SCHEMA
        params_schema = {"size": int}

        @classmethod
        def split_range(cls, from_key, to_key, *, params):
            assert cls is Divided
            seen.append((from_key, to_key, params["size"]))
            return by(params["size"])(from_key, to_key)

        async def _retrieve_range(self, from_key, to_key):
            yield from_key, {"x": to_key}

    inspected = []
    signature = inspect.signature
    monkeypatch.setattr(
        inspect, "signature", lambda f, **k: inspected.append(f) or signature(f, **k)
    )

    async def main():
        resolver = DatasetResolver()
        resolver.register("divided", Divided)
        count = sum(getattr(f, "__name__", "") == "split_range" for f in inspected)
        assert count == 1
        dataset = resolver.get_dataset("divided", size=5)
        await dataset.ensure_data(0, 9)
        await dataset.ensure_data(20, 29)
        other = VirtualDataset.create(id="divided", worker_type=Divided, params={"size": 10})
        await other.ensure_data(0, 9)
        assert seen == [(0, 9, 5), (20, 29, 5), (0, 9, 10)]
        assert await rows(dataset.to_stream(), 0, 9) == [(0, {"x": 4}), (5, {"x": 9})]
        assert await rows(other.to_stream(), 0, 9) == [(0, {"x": 9})]
        assert sum(getattr(f, "__name__", "") == "split_range" for f in inspected) == 1

    run(main())


def test_a_wrong_split_method_is_refused_at_once():
    class OnInstance(VirtualDatasetWorker):
        def split_range(self, from_key, to_key):
            return []

    class Asynchronous(VirtualDatasetWorker):
        @classmethod
        async def split_range(cls, from_key, to_key):
            return []

    class Demanding(VirtualDatasetWorker):
        @classmethod
        def split_range(cls, from_key, to_key, client):
            return []

    for worker_type in (OnInstance, Asynchronous, Demanding, object, None):
        with pytest.raises(ConfigurationError):
            DatasetResolver().register("wrong", worker_type)
        with pytest.raises(ConfigurationError):
            VirtualDataset.create(id="wrong", worker_type=worker_type)


def test_two_gaps_are_divided_separately(storage):
    source = ListStream([(key, key) for key in range(1000)], by(100))

    async def main():
        dataset = source.to_dataset("numbers")
        await asyncio.gather(dataset.ensure_data(0, 199), dataset.ensure_data(600, 799))
        source.splits.clear(), source.reads.clear()
        assert await dataset.find_gaps(0, 999) == [(200, 599), (800, 999)]
        assert source.splits == []
        assert await rows(dataset.to_stream(), 0, 999) == source.records
        assert source.splits == [(200, 599), (800, 999)]
        assert sorted(source.reads) == [
            (start, start + 99) for start in (200, 300, 400, 500, 800, 900)
        ]
        # A complete history needs neither.
        source.splits.clear(), source.reads.clear()
        await dataset.ensure_data(0, 999)
        assert await rows(source.cache("numbers"), 0, 999) == source.records
        assert source.splits == source.reads == []

    run(main())


@pytest.mark.parametrize(
    "parts",
    [
        [],
        [(0, 4), (4, 9)],
        [(0, 4), (6, 9)],
        [(5, 9), (0, 4)],
        [(0, 10)],
        [(0, 4), (9, 5)],
        [(1, 9)],
        [(0, 8)],
        [(0, 4.5), (5, 9)],
        [(0, 4, 9)],
        [(0, 2**63)],
        [(-(2**63) - 1, 9)],
        None,
        ZeroDivisionError("bad day"),
    ],
)
def test_an_invalid_split_starts_nothing(storage, parts):
    answer = [parts]

    def split(from_key, to_key):
        if isinstance(answer[0], Exception):
            raise answer[0]
        return answer[0]

    source = ListStream([(3, 3)], split)

    async def main():
        dataset = source.to_dataset("split")
        waiting = [
            dataset.ensure_data(0, 9),
            dataset.ensure_data(0, 9),
            rows(dataset.to_stream(), 0, 9),
        ]
        for result in await asyncio.gather(*waiting, return_exceptions=True):
            assert isinstance(result, SplitRangeError), result
        assert source.reads == []
        assert await dataset.find_gaps(0, 9) == [(0, 9)]
        # Nothing stays reserved after the error.
        answer[0] = [(0, 4), (5, 9)]
        assert await rows(dataset.to_stream(), 0, 9) == [(3, 3)]

    run(main())


def test_a_failed_split_releases_the_later_gaps(storage):
    is_broken = True
    source = ListStream(
        [(key, key) for key in range(100)],
        lambda from_key, to_key: [(from_key, 2**63 if is_broken else to_key)],
    )

    async def main():
        nonlocal is_broken
        dataset = source.to_dataset("split")
        is_broken = False
        await dataset.ensure_data(40, 49)
        is_broken = True
        source.splits.clear(), source.reads.clear()
        async with asyncio.timeout(5):
            with pytest.raises(SplitRangeError, match=r"\[0, 39\]") as caught:
                await dataset.ensure_data(0, 99)
            assert isinstance(caught.value.__cause__, OverflowError)
            # The second gap was not wanted any more.
            assert source.splits == [(0, 39)] and source.reads == []
            is_broken = False
            assert await rows(dataset.to_stream(), 0, 99) == source.records
        assert source.splits == [(0, 39), (0, 39), (50, 99)]

    run(main())


def test_a_request_that_cannot_be_planned_leaves_nothing(storage):
    source = ListStream([(3, 3)])

    async def main():
        dataset = source.to_dataset("numbers", schema=pa.schema([("value", pa.int64())]))
        async with asyncio.timeout(5):
            await dataset.ensure_data(0, 1)
            backend = LocalBackend()
            for _ in range(2):
                with pytest.raises(OverflowError):
                    await backend.open_request(dataset, 0, 2**63)
                assert backend._runs == {}
            assert await rows(dataset.to_stream(), 0, 9) == [(3, 3)]

    run(main())


def test_concurrent_requests_share_one_retrieval(storage):
    async def main():
        first, second = measurements(), measurements()
        results = await asyncio.gather(
            first.ensure_data(0, 99),
            second.ensure_data(0, 99),
            rows(first.to_stream(), 0, 99),
            rows(second.to_stream(), 10, 50),
        )
        # Whichever request came first, every key was computed exactly once.
        keys = [key for a, b in Measurements.calls for key in range(a, b + 1)]
        assert sorted(keys) == list(range(100))
        assert results[2:] == [values(0, 99), values(10, 50)]

    run(main())


def test_overlapping_requests_compute_every_key_once(storage):
    async def main():
        dataset = measurements()
        ranges = [(0, 40), (20, 60), (10, 30), (55, 90), (0, 90)]
        found = await asyncio.gather(*(rows(dataset.to_stream(), *r) for r in ranges))
        assert found == [values(*r) for r in ranges]
        keys = [key for a, b in Measurements.calls for key in range(a, b + 1)]
        assert sorted(keys) == list(range(91))

    run(main())


def test_the_first_read_initializes_once(storage, monkeypatch):
    setups = []

    async def setup(self):
        setups.append("begin")
        await asyncio.sleep(0.05)
        setups.append("end")

    monkeypatch.setattr(VirtualStreamDataset, "_setup", setup)

    async def main():
        source = ListStream([(1, 1)])
        cached = source.cache("once")
        assert setups == []
        found = await asyncio.gather(*(rows(cached, 0, 3) for _ in range(5)))
        assert found == [[(1, 1)]] * 5
        assert setups == ["begin", "end"]
        assert source.reads == [(0, 3)]

    run(main())


def test_one_client_leaving_does_not_stop_the_other(storage):
    class Slow(VirtualDatasetWorker):
        schema = SCHEMA
        log: list = []

        async def _initialize(self):
            self.log.append("open")

        async def _close(self):
            self.log.append("close")

        async def _retrieve_range(self, from_key, to_key):
            self.log.append((from_key, to_key))
            for key in range(from_key, to_key + 1):
                await asyncio.sleep(0.01)
                yield key, {"x": key}

    async def main():
        first, second = (VirtualDataset.create(id="slow", worker_type=Slow) for _ in range(2))
        leaving = asyncio.create_task(first.ensure_data(0, 20))
        staying = asyncio.create_task(rows(second.to_stream(), 0, 20))
        while (0, 20) not in Slow.log:
            await asyncio.sleep(0.01)
        leaving.cancel()
        with pytest.raises(asyncio.CancelledError):
            await leaving
        assert await staying == [(key, {"x": key}) for key in range(21)]
        assert Slow.log == ["open", (0, 20), "close"]
        # When the last one leaves, the work stops and nothing counts as complete.
        Slow.log.clear()
        last = asyncio.create_task(first.ensure_data(100, 9999))
        while (100, 9999) not in Slow.log:
            await asyncio.sleep(0.01)
        await asyncio.sleep(0.05)
        last.cancel()
        await asyncio.gather(last, return_exceptions=True)
        assert Slow.log == ["open", (100, 9999), "close"]
        assert await first.find_gaps(100, 9999) == [(100, 9999)]
        assert await rows(first.to_stream(), 100, 103) == [(k, {"x": k}) for k in range(100, 104)]

    run(main())


def test_close_gives_up_only_the_own_requests(storage):
    async def main():
        first, second = measurements(), measurements()
        waiting = asyncio.create_task(second.ensure_data(0, 9))
        await first.ensure_data(0, 3)
        await first.close()
        await waiting
        assert await first.find_gaps(0, 9) == []
        with pytest.raises(PerperError):
            await first.ensure_data(10, 20)

    run(main())


class Gate(VirtualDatasetWorker):
    """Gives rows only after the test has opened the gate."""

    schema = SCHEMA
    gate: asyncio.Event
    log: list

    @classmethod
    def new(cls):
        return type("Gate", (cls,), {"gate": asyncio.Event(), "log": []})

    async def _retrieve_range(self, from_key, to_key):
        self.log.append((from_key, to_key))
        await self.gate.wait()
        yield from_key, {"x": to_key}


async def until(condition):
    while not condition():
        await asyncio.sleep(0.005)


def test_close_ends_the_waiting_of_the_own_client_only(storage):
    async def main():
        worker = Gate.new()
        first, second, reader = (
            VirtualDataset.create(id="gate", worker_type=worker) for _ in range(3)
        )
        stranded = asyncio.create_task(first.ensure_data(0, 9))
        await until(lambda: worker.log)
        waiting = asyncio.create_task(second.ensure_data(0, 9))
        reading = asyncio.create_task(rows(reader.to_stream(), 0, 9))
        await until(lambda: second._requests and reader._requests)
        for client, task in ((first, stranded), (reader, reading)):
            await client.close()
            with pytest.raises(PerperError, match="closed"):
                async with asyncio.timeout(5):
                    await task
        assert not waiting.done()
        worker.gate.set()
        await waiting
        assert worker.log == [(0, 9)]

    run(main())


def test_close_while_a_request_is_on_its_way(storage):
    local = LocalBackend()

    class Slow:
        async def open_request(self, dataset, from_key, to_key):
            request = await local.open_request(dataset, from_key, to_key)
            await dataset.close()
            return request

    async def main():
        dataset = VirtualDataset.create(id="gate", worker_type=Gate.new(), backend=Slow())
        with pytest.raises(PerperError, match="closed"):
            async with asyncio.timeout(5):
                await dataset.ensure_data(0, 9)
        assert dataset._requests == set() and local._runs == {}

    run(main())


def test_work_that_comes_while_the_only_worker_closes(storage):
    async def main():
        closing, may_close = asyncio.Event(), asyncio.Event()

        class Leaving(Gate):
            async def _close(self):
                self.log.append("close")
                closing.set()
                await may_close.wait()

        worker = Leaving.new()
        worker.gate.set()
        backend = LocalBackend(max_workers=1)
        first, second = (
            VirtualDataset.create(id="gate", worker_type=worker, backend=backend) for _ in range(2)
        )
        early = asyncio.create_task(first.ensure_data(0, 9))
        await closing.wait()
        late = asyncio.create_task(second.ensure_data(20, 29))
        await until(lambda: second._requests)
        assert worker.log == [(0, 9), "close"]
        may_close.set()
        async with asyncio.timeout(5):
            await asyncio.gather(early, late)
        assert worker.log == [(0, 9), "close", (20, 29), "close"]
        assert backend._runs == {}

    run(main())


class Breaking(Gate):
    """While it runs, the log of the table gets the given mode."""

    log_of: Path
    mode: int | None

    async def _retrieve_range(self, from_key, to_key):
        if self.mode is not None:
            [found] = self.log_of.rglob("_delta_log")
            os.chmod(found, self.mode)
            type(self).mode = None
        async for each in super()._retrieve_range(from_key, to_key):
            yield each


def repair(data):
    [found] = data.rglob("_delta_log")
    os.chmod(found, 0o755)


@pytest.mark.skipif(os.geteuid() == 0, reason="nothing is refused to root")
@pytest.mark.parametrize("mode", [0o555, 0o000], ids=["cannot be written", "cannot be read either"])
@pytest.mark.parametrize("stays", ["live capture", "closing worker"])
def test_keys_of_a_failed_commit_can_be_asked_for_again(storage, tmp_path, stays, mode):
    """The run goes on after the failure, because something else still needs it."""
    data = tmp_path / "data"

    async def main():
        closing, may_close = asyncio.Event(), asyncio.Event()

        class Source(Breaking):
            async def _close(self):
                self.log.append("close")
                if stays == "closing worker":
                    closing.set()
                    await may_close.wait()

            async def _retrieve_live(self, cancellation_event):
                yield 1000, {"x": 1000}
                await cancellation_event.wait()

        worker = Source.new()
        worker.log_of, worker.mode = data, None
        worker.gate.set()
        backend = LocalBackend(max_workers=1, live=LiveConfig(str(tmp_path / "journal")))
        first, second = (
            VirtualDataset.create(id="gate", worker_type=worker, backend=backend) for _ in range(2)
        )
        lease = None
        may_close.set()
        await first.ensure_data(0, 9)
        await until(lambda: not backend._runs)
        may_close.clear()
        closing.clear()
        if stays == "live capture":
            lease = await first.start_live()
        worker.mode = mode
        try:
            early = asyncio.create_task(first.ensure_data(20, 29))
            if stays == "closing worker":
                await closing.wait()
                [current] = backend._runs.values()
                await until(lambda: current.counts["failed_commits"])
            else:
                with pytest.raises(PerperError):
                    await early
            [current] = backend._runs.values()
            async with asyncio.timeout(10):
                if mode == 0:  # As long as nobody can tell, it is an error, too.
                    with pytest.raises(PerperError):
                        await second.ensure_data(20, 29)
        finally:
            repair(data)
        late = asyncio.create_task(second.ensure_data(20, 29))
        await until(lambda: second._requests or late.done())
        assert list(backend._runs.values()) == [current]
        may_close.set()
        async with asyncio.timeout(10):
            await late
            with pytest.raises(PerperError):
                await early
        assert await rows(second.to_stream(), 20, 29) == [(20, {"x": 29})]
        assert current._coordinator.pending_publications() == []
        if lease is not None:
            await first.stop_live(lease)

    run(main())


def in_threads(*mains):
    """Runs every coroutine function on an event loop of its own thread."""
    results = [None] * len(mains)

    def work(index):
        try:
            results[index] = run(mains[index]())
        except BaseException as error:
            results[index] = error

    threads = [threading.Thread(target=work, args=(i,), daemon=True) for i in range(len(mains))]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(30)
        assert not thread.is_alive()
    return results


@pytest.mark.parametrize("is_default", [False, True])
def test_clients_on_several_event_loops_share_one_retrieval(storage, is_default):
    backend = None if is_default else LocalBackend()
    start = threading.Barrier(4)

    async def client():
        dataset = measurements(backend=backend)
        await dataset.initialize()
        start.wait(10)
        await dataset.ensure_data(0, 0)
        first = await rows(dataset.to_stream(), 0, 0)
        # Joins or opens the run again, whoever owns it now.
        return first + await rows(dataset.to_stream(), 2, 40)

    use_backend(None)
    for result in in_threads(*[client] * 4):
        assert result == values(0, 0) + values(2, 40)
    calls = sorted(Measurements.calls)
    # Every key was computed exactly once.
    assert calls[0] == (0, 0) and calls == [(0, 0), (2, 40)]


class Held(VirtualDatasetWorker):
    """Waits for the test without the help of an event loop."""

    schema = SCHEMA
    started: threading.Event
    released: threading.Event
    failure: Exception | None = None
    log: list

    @classmethod
    def new(cls, **more):
        fresh = {"started": threading.Event(), "released": threading.Event(), "log": []}
        return type("Held", (cls,), {**fresh, **more})

    async def _retrieve_range(self, from_key, to_key):
        self.log.append(threading.get_ident())
        self.started.set()
        await until(self.released.is_set)
        if self.failure is not None:
            raise self.failure
        yield from_key, {"x": to_key}


def two_clients(worker):
    backend = LocalBackend()
    return [VirtualDataset.create(id="held", worker_type=worker, backend=backend) for _ in "12"]


async def has_joined(client, backend_requests=2):
    [found] = client._backend._runs.values()
    await until(lambda: len(found._requests) == backend_requests)


@pytest.mark.parametrize("reads", [False, True])
def test_the_work_moves_when_its_event_loop_ends(storage, reads):
    worker = Held.new()
    owner, other = two_clients(worker)
    may_leave = threading.Event()

    async def leave():
        task = asyncio.create_task(owner.ensure_data(0, 9))
        await until(may_leave.is_set)
        assert not task.done()  # The loop ends with the task.

    async def stay():
        await until(worker.started.is_set)
        waiting = rows(other.to_stream(), 0, 9) if reads else other.ensure_data(0, 9)
        waiting = asyncio.create_task(waiting)
        await has_joined(other)
        may_leave.set()
        await until(lambda: len(worker.log) == 2)
        worker.released.set()
        await waiting
        return await rows(other.to_stream(), 0, 9)

    assert in_threads(leave, stay) == [None, [(0, {"x": 9})]]
    assert len(set(worker.log)) == 2
    assert other._backend._runs == {}


@pytest.mark.parametrize("when", ["waiting", "joining", "taking over"])
def test_a_client_closed_while_the_owner_stands_still_takes_nothing_over(storage, when):
    worker = Held.new()
    owner, other = two_clients(worker)
    may_stop, stands_still, may_go_on = (threading.Event() for _ in range(3))

    def own():
        loop = asyncio.new_event_loop()
        try:
            task = loop.create_task(owner.ensure_data(0, 9))
            loop.run_until_complete(until(may_stop.is_set))
            stands_still.set()
            assert may_go_on.wait(30)
            # The same run goes on, also for new requests.
            more = loop.create_task(owner.ensure_data(20, 29))
            loop.run_until_complete(until(lambda: len(owner._requests) == 2))
            worker.released.set()
            loop.run_until_complete(asyncio.wait_for(asyncio.gather(task, more), 10))
        finally:
            loop.close()

    async def main():
        owning = asyncio.create_task(asyncio.to_thread(own))
        await until(worker.started.is_set)
        if when != "joining":
            waiting = asyncio.create_task(other.ensure_data(0, 9))
            await has_joined(other)
            await until(lambda: other._requests)
        may_stop.set()
        await until(stands_still.is_set)
        if when == "joining":
            waiting = asyncio.create_task(other.ensure_data(0, 9))
            await asyncio.sleep(0.2)
        if when == "taking over":
            history, closing = other._history(), []

            class Late:
                async def snapshot(self):
                    # The new run exists, but does not own the table yet.
                    closing.append(asyncio.ensure_future(other.close()))
                    return await history.snapshot()

            other._history = Late
            await until(lambda: closing)
            await closing[0]
        else:
            await other.close()
        with pytest.raises(PerperError, match="closed"):
            async with asyncio.timeout(5):
                await waiting
        may_go_on.set()
        await owning
        assert (await owner._snapshot()).generation == 1

    run(main())
    assert len(worker.log) == 2 and owner._backend._runs == {}


@pytest.mark.parametrize("how", ["close", "cancel"])
def test_a_client_that_leaves_before_the_answer_leaves_no_request(storage, monkeypatch, how):
    worker = Held.new()
    owner, other = two_clients(worker)
    has_joined_and_stopped, may_go_on = threading.Event(), threading.Event()
    staff = _Run._staff

    def stop_after_the_registration(self):
        staff(self)
        if not may_go_on.is_set() and (20, 29) in [r.range for r in self._requests.values()]:
            self._loop.stop()  # In the same step, so before any answer.

    monkeypatch.setattr(_Run, "_staff", stop_after_the_registration)

    def own():
        loop = asyncio.new_event_loop()
        try:
            task = loop.create_task(owner.ensure_data(0, 9))
            loop.run_forever()
            [found] = owner._backend._runs.values()
            assert sorted(r.range for r in found._requests.values()) == [(0, 9), (20, 29)]
            has_joined_and_stopped.set()
            assert may_go_on.wait(30)
            loop.run_until_complete(asyncio.sleep(0.1))
            worker.released.set()
            loop.run_until_complete(asyncio.wait_for(task, 10))
        finally:
            loop.close()

    async def main():
        owning = asyncio.create_task(asyncio.to_thread(own))
        await until(worker.started.is_set)
        waiting = asyncio.create_task(other.ensure_data(20, 29))
        await until(has_joined_and_stopped.is_set)
        assert not other._requests  # Nobody has told the client yet.
        if how == "close":
            await other.close()
        else:
            waiting.cancel()
        with pytest.raises(PerperError if how == "close" else asyncio.CancelledError):
            async with asyncio.timeout(5):
                await waiting
        may_go_on.set()
        await owning
        assert await owner.find_gaps(0, 29) == [(10, 29)]
        assert (await owner._snapshot()).generation == 1

    run(main())
    assert len(worker.log) == 1 and owner._backend._runs == {}


@pytest.mark.parametrize("how", ["close", "cancel"])
@pytest.mark.parametrize("pause", ["before_acceptance", "before_commit"])
def test_what_a_client_that_left_had_asked_for_is_not_published(storage, monkeypatch, how, pause):
    worker = Held.new()
    owner, other = two_clients(worker)
    has_stopped, may_go_on = threading.Event(), threading.Event()
    accept = _Run._accept

    async def stop_with_the_files_ready(self, attempt, submission):
        if submission.parts[0][1].as_closed() != (20, 29):
            return await accept(self, attempt, submission)
        if pause == "before_acceptance":
            self._loop.stop()
            await asyncio.sleep(0)
            return await accept(self, attempt, submission)
        async with self._publishing:  # As when another commit is under way.
            accepting = asyncio.ensure_future(accept(self, attempt, submission))
            for _ in range(3):
                await asyncio.sleep(0)
            self._loop.stop()
            await asyncio.sleep(0)
        await accepting

    monkeypatch.setattr(_Run, "_accept", stop_with_the_files_ready)

    def own():
        loop = asyncio.new_event_loop()
        try:
            task = loop.create_task(owner.ensure_data(0, 9))
            loop.run_forever()
            has_stopped.set()
            assert may_go_on.wait(30)
            loop.run_until_complete(asyncio.wait_for(task, 10))
            loop.run_until_complete(until(lambda: owner._backend._runs == {}))
        finally:
            loop.close()

    async def main():
        owning = asyncio.create_task(asyncio.to_thread(own))
        await until(worker.started.is_set)
        waiting = asyncio.create_task(other.ensure_data(20, 29))
        await until(lambda: len(worker.log) == 2)
        worker.released.set()
        await until(has_stopped.is_set)
        if how == "close":
            await other.close()
        else:
            waiting.cancel()
        with pytest.raises(PerperError if how == "close" else asyncio.CancelledError):
            async with asyncio.timeout(5):
                await waiting
        may_go_on.set()
        await owning
        assert await owner.find_gaps(0, 29) == [(10, 29)]
        assert (await owner._snapshot()).generation == 1

    run(main())


@pytest.mark.parametrize("how", ["close", "cancel", "failure"])
def test_a_client_on_another_event_loop_ends_alone(storage, how):
    worker = Held.new(failure=OSError("no connection") if how == "failure" else None)
    owner, other = two_clients(worker)

    async def stay():
        await owner.ensure_data(0, 9)

    async def leave():
        await until(worker.started.is_set)
        waiting = asyncio.create_task(other.ensure_data(0, 9))
        await has_joined(other)
        if how == "close":
            await until(lambda: other._requests)
            await other.close()
        elif how == "cancel":
            waiting.cancel()
        else:
            worker.released.set()
        try:
            await waiting
        except (Exception, asyncio.CancelledError) as error:
            if how != "failure":
                await has_joined(other, 1)
            return error
        finally:
            worker.released.set()

    stayed, left = in_threads(stay, leave)
    if how == "failure":
        assert isinstance(stayed, RetrievalError) and isinstance(left, RetrievalError)
    else:
        assert stayed is None
        assert type(left) is (PerperError if how == "close" else asyncio.CancelledError)
    assert len(worker.log) == 1 and owner._backend._runs == {}


def test_find_gaps_needs_no_right_to_write(storage, tmp_path):
    def files():
        return sorted(
            (os.path.join(place, name), os.stat(os.path.join(place, name)).st_mtime_ns)
            for place, _, names in os.walk(tmp_path / "data")
            for name in names
        )

    async def main():
        await measurements().ensure_data(0, 9)
        [leases] = [
            place
            for place, _, _ in os.walk(tmp_path / "data")
            if os.path.basename(place) == "leases"
        ]
        [found] = await DatasetResolver().list_instances("measurements")
        before = files()
        directories = [place for place, _, _ in os.walk(leases)]
        for directory in directories:
            os.chmod(directory, 0o555)
        try:
            for dataset in (measurements(), found):
                for _ in range(2):  # Without and with a known descriptor.
                    assert await dataset.find_gaps(0, 19) == [(10, 19)]
                assert await dataset.find_gaps(5, 9, version=1) == []
                await dataset.ensure_data(0, 9)
            if os.geteuid() != 0:
                with pytest.raises(PerperError):  # Reading does need the pin.
                    await rows(found.to_stream(), 0, 9)
        finally:
            for directory in directories:
                os.chmod(directory, 0o755)
        assert files() == before

    run(main())


def test_a_change_without_an_event_loop_does_not_start(storage):
    from perper import Storage
    from perper._core import LogicalStreamSpec, Publisher, WriterLease

    opened = Storage(storage)
    spec = LogicalStreamSpec("default", "owned")

    async def main():
        lease = await WriterLease.start(opened, spec.logical_stream_id())

        def acquire(name):
            return Publisher.acquire(opened, lease, spec, SCHEMA_WITH_KEY, coordinator_id=name)

        active = await acquire("active")
        assert active.generation == 1

        def without_loop():
            with pytest.raises(RuntimeError, match="no running event loop"):
                acquire("intruder")
            with pytest.raises(RuntimeError, match="no running event loop"):
                active.publish([])

        await asyncio.to_thread(without_loop)
        await asyncio.sleep(0.3)  # Time for work that should not exist.
        assert (await active.refresh()).generation == 1
        assert (await acquire("next")).generation == 2
        with pytest.raises(FencedError):
            await active.refresh()

    run(main())


class Failing(VirtualDatasetWorker):
    schema = SCHEMA
    fails = True

    async def _retrieve_range(self, from_key, to_key):
        for key in range(from_key, to_key + 1):
            if key == 5 and self.fails:
                raise OSError("the line is dead")
            yield key, {"x": key}


def test_an_error_names_the_place_and_keeps_what_is_complete(storage, monkeypatch):
    async def main():
        dataset = VirtualDataset.create(id="failing", worker_type=Failing)
        found = []
        with pytest.raises(RetrievalError, match="the line is dead") as caught:
            async for key, _ in dataset.to_stream().enumerate_range(0, 9):
                found.append(key)
        error = caught.value
        assert isinstance(error.__cause__, OSError)
        assert (error.dataset_id, error.partition, error.safe_through) == ("failing", "default", 3)
        # The key 4 could still have had more records.
        assert await dataset.find_gaps(0, 9) == [(4, 9)]
        monkeypatch.setattr(Failing, "fails", False)
        assert [key for key, _ in await rows(dataset.to_stream(), 0, 9)] == list(range(10))

    run(main())


def test_an_error_does_not_reach_requests_for_other_keys(storage):
    class Partly(Failing):
        split_range = classmethod(lambda cls, a, b: by(10)(a, b))

    async def main():
        dataset = VirtualDataset.create(id="partly", worker_type=Partly)
        bad, good = await asyncio.gather(
            dataset.ensure_data(0, 19), dataset.ensure_data(10, 29), return_exceptions=True
        )
        assert isinstance(bad, RetrievalError)
        assert good is None

    run(main())


def test_a_worker_reports_progress_apart_from_rows(storage):
    steps = asyncio.Event()

    class Sparse(VirtualDatasetWorker):
        schema = SCHEMA

        async def _retrieve_range(self, from_key, to_key):
            yield 2, {"x": 2}
            self.context.report_empty_range(3, 49)
            await steps.wait()
            self.context.report_progress(69)
            yield 80, {"x": 80}

    async def main():
        dataset = VirtualDataset.create(
            id="sparse", worker_type=Sparse, publish_config=PublishConfig(flush_interval=0)
        )
        waiting = asyncio.create_task(dataset.ensure_data(0, 99))
        while await dataset.find_gaps(0, 99) != [(50, 99)]:
            await asyncio.sleep(0.01)
        # The first published part can be read while the rest is still computed.
        records = dataset.to_stream().enumerate_range(0, 99)
        assert await anext(records) == (2, {"x": 2})
        assert not waiting.done()
        steps.set()
        assert [record async for record in records] == [(80, {"x": 80})]
        await waiting

    run(main())


def published_artifacts(directory):
    """The artifacts that the parts of the tables in a directory name, by the last key that they
    belong to."""
    found = {}
    for path in directory.rglob("service/*.parquet"):
        for row in pq.read_table(path).to_pylist():
            record = json.loads(row["__perper_service"])
            if record["type"] == "coverage":
                part = record["part"]
                ends = [(part["interval"]["upper"], part)]
                ends += [(each["through"], each) for each in part.get("checkpoints", [])]
                for bound, evidence in ends:
                    if evidence.get("artifacts"):
                        found[bound["key"]] = [each["uri"] for each in evidence["artifacts"]]
    return sorted(found.items())


class Weights(VirtualDatasetWorker):
    """Each key has a large result of its own, kept outside the table."""

    schema = pa.schema([("uri", pa.string()), ("size", pa.int64()), ("sha256", pa.binary())])

    async def _retrieve_range(self, from_key, to_key):
        for key in range(from_key, to_key + 1):
            found = await self.context.artifacts.put("weights", b"%d" % key * 1000)
            await self.stored(key, found)
            yield key, {"uri": found.uri, "size": found.size_bytes, "sha256": found.sha256}
            self.context.report_progress(key, artifacts=[found])

    async def stored(self, key, artifact):
        pass


def test_an_artifact_is_published_with_its_record(storage, tmp_path):
    async def main():
        dataset = VirtualDataset.create(id="weights", worker_type=Weights)
        # The records come together, so that their proofs wait next to each other.
        found = await rows(dataset.to_stream(), 0, 4)
        assert len(found) == 5
        published = published_artifacts(tmp_path)
        assert [bound for bound, _ in published] == [0, 1, 2, 3, 4]
        for key, row in found:
            reference = _core.ArtifactRef(row["uri"], row["size"], "weights", row["sha256"])
            assert await dataset.artifacts.read(reference) == b"%d" % key * 1000
            assert published[key][1] == [row["uri"]]

    run(main())


def test_a_record_without_its_artifact_is_not_published(storage):
    class Losing(Weights):
        async def stored(self, key, artifact):
            if key == 2:
                Path(artifact.uri.removeprefix("file://")).unlink()

    async def main():
        dataset = VirtualDataset.create(id="losing", worker_type=Losing)
        with pytest.raises(PerperError):
            await dataset.ensure_data(0, 4)
        assert (2, 4) in [(max(low, 2), high) for low, high in await dataset.find_gaps(0, 4)]

    run(main())


def test_proofs_that_follow_each_other_keep_their_artifacts(storage, tmp_path):
    class Late(VirtualDatasetWorker):
        schema = SCHEMA

        async def _retrieve_range(self, from_key, to_key):
            first, second = [await self.context.artifacts.put("t", b) for b in (b"1", b"2")]
            yield 0, {"x": 0}
            self.context.report_progress(3, artifacts=[first])
            self.context.report_progress(5, artifacts=[second])
            self.context.report_progress(7)
            with pytest.raises(InvalidInputError, match="through 6 are already complete"):
                self.context.report_progress(6, artifacts=[first])
            self.context.report_progress(6)

    async def main():
        await VirtualDataset.create(id="late", worker_type=Late).ensure_data(0, 9)
        published = published_artifacts(tmp_path)
        assert [(bound, len(uris)) for bound, uris in published] == [(3, 1), (5, 1)]
        for (_, [uri]), content in zip(published, (b"1", b"2"), strict=True):
            assert uri.endswith(hashlib.sha256(content).hexdigest())

    run(main())


@pytest.mark.parametrize("is_lost", [False, True])
def test_a_part_that_waits_for_the_columns_keeps_its_artifacts(is_lost, storage, tmp_path):
    """The first part has no rows, so it is held until the second one shows the columns."""

    class LateColumns(VirtualDatasetWorker):
        split_range = classmethod(lambda cls, from_key, to_key: by(10)(from_key, to_key))

        async def _retrieve_range(self, from_key, to_key):
            if from_key == 0:
                for key, content in ((3, b"1"), (7, b"2")):
                    found = await self.context.artifacts.put("t", content)
                    if is_lost and key == 3:
                        Path(found.uri.removeprefix("file://")).unlink()
                    self.context.report_progress(key, source_position="p", artifacts=[found])
                return
            yield from_key, {"x": from_key}

    async def main():
        dataset = VirtualDataset.create(
            id="late_columns", worker_type=LateColumns, backend=LocalBackend(max_workers=1)
        )
        if is_lost:
            with pytest.raises(PerperError, match=hashlib.sha256(b"1").hexdigest()):
                await dataset.ensure_data(0, 19)
            assert (await dataset.find_gaps(0, 19))[0] == (0, 9)
            assert published_artifacts(tmp_path) == []
            return
        assert await rows(dataset.to_stream(), 0, 19) == [(10, {"x": 10})]
        assert await dataset.find_gaps(0, 19) == []
        published = published_artifacts(tmp_path)
        assert [bound for bound, _ in published] == [3, 7]
        for (_, [uri]), content in zip(published, (b"1", b"2"), strict=True):
            assert uri.endswith(hashlib.sha256(content).hexdigest())

    run(main())


def test_a_callback_for_proofs_with_two_arguments():
    """Whoever makes a context without artifacts needs no third argument."""
    given = []

    def prove(through_key, source_position):
        given.append((through_key, source_position))

    context = WorkerContext(from_key=0, to_key=9, prove=prove)
    context.report_progress(3)
    context.report_progress(5, source_position="p")
    context.report_empty_range(6, 7)
    context.report_progress(9, artifacts=[])
    assert given == [(3, None), (5, "p"), (7, None), (9, None)]


def test_live_records_have_no_artifacts():
    given = []
    context = WorkerContext(from_key=None, to_key=None, prove=lambda *proof: given.append(proof))
    artifact = _core.ArtifactRef("file:///x", 1, "weights", bytes(32))
    with pytest.raises(UnsupportedOperationError, match="live"):
        context.report_progress(1, artifacts=[artifact])
    context.report_progress(1)
    assert given == [(1, None)]


class Summing(VirtualDatasetWorker):
    """Goes on from the sum that the part before has published, as an artifact."""

    is_sequential = True
    schema = pa.schema(
        [
            ("uri", pa.string()),
            ("size_bytes", pa.int64()),
            ("format", pa.string()),
            ("sha256", pa.binary()),
        ]
    )
    split_range = classmethod(lambda cls, a, b: by(10)(a, b))
    began: list = []

    async def _retrieve_range(self, from_key, to_key):
        self.began.append(from_key)
        own, artifacts = self.context.dataset, self.context.artifacts
        total, version = 0, await own.latest_version()
        if version is not None:
            stored = own.to_stream(version=version.table_version)
            if not await own.find_gaps(0, from_key - 1, version=version.table_version):
                (_, row), *_ = await rows(stored, from_key - 1, from_key - 1)
                total = int(await artifacts.read(_core.ArtifactRef(**row)))
        for key in range(from_key, to_key + 1):
            await asyncio.sleep(0)
            total += key
            found = await artifacts.put("sum", str(total).encode())
            yield key, {name: getattr(found, name) for name in self.schema.names}
            self.context.report_progress(key, artifacts=[found])


def test_a_sequential_source_goes_on_from_the_part_before(storage):
    Summing.began = []

    async def main():
        dataset = VirtualDataset.create(
            id="sums", worker_type=Summing, backend=LocalBackend(max_workers=4)
        )
        # Several parts, and a request that comes meanwhile.
        await asyncio.gather(dataset.ensure_data(0, 39), dataset.ensure_data(40, 59))
        assert Summing.began == [0, 10, 20, 30, 40, 50]
        ((_, row),) = await rows(dataset.to_stream(), 59, 59)
        assert int(await dataset.artifacts.read(_core.ArtifactRef(**row))) == sum(range(60))

    run(main())


def test_a_claim_without_a_proof_is_refused(storage):
    class Careless(VirtualDatasetWorker):
        schema = SCHEMA

        async def _retrieve_range(self, from_key, to_key):
            self.context.report_empty_range(from_key + 5, to_key)
            yield to_key, {"x": 0}

    async def main():
        dataset = VirtualDataset.create(id="careless", worker_type=Careless)
        with pytest.raises(RetrievalError, match="nothing is known"):
            await dataset.ensure_data(0, 9)
        assert await dataset.find_gaps(0, 9) == [(0, 9)]

    run(main())


def test_a_proven_empty_range_is_complete(storage):
    async def main():
        dataset = VirtualDataset.create(
            id="empty", worker_type=type("E", (Empty,), {"schema": SCHEMA})
        )
        assert await rows(dataset.to_stream(), 0, 99) == []
        assert await dataset.find_gaps(0, 99) == []
        # Without a declared schema an empty part waits for the rows of another.
        source = ListStream([(15, 1.5)], by(10))
        partly = source.to_dataset("partly_empty", backend=LocalBackend(max_workers=1))
        assert await rows(partly.to_stream(), 0, 29) == [(15, 1.5)]
        assert await partly.find_gaps(0, 29) == []

    run(main())


def test_twelve_parts_on_three_workers(storage):
    class Counting(VirtualDatasetWorker):
        schema = SCHEMA
        instances: list = []
        split_range = classmethod(lambda cls, a, b: by(10)(a, b))

        async def _initialize(self):
            self.instances.append([])

        async def _retrieve_range(self, from_key, to_key):
            self.instances[-1].append(from_key)
            for key in range(from_key, to_key + 1):
                await asyncio.sleep(0)
                yield key, {"x": key}

    async def main():
        dataset = VirtualDataset.create(
            id="twelve", worker_type=Counting, backend=LocalBackend(max_workers=3)
        )
        assert await rows(dataset.to_stream(), 0, 119) == [(k, {"x": k}) for k in range(120)]
        assert len(Counting.instances) == 3
        assert sum(map(len, Counting.instances)) == 12

    run(main())


def test_a_pinned_version_does_not_change(storage):
    async def main():
        dataset = measurements()
        await dataset.ensure_data(0, 9)
        version = (await dataset._snapshot()).version
        pinned = dataset.to_stream(version=version)
        assert await rows(pinned, 0, 9) == values(0, 9)
        await dataset.ensure_data(10, 19)
        assert await dataset.find_gaps(0, 19, version=version) == [(10, 19)]
        assert await dataset.find_gaps(0, 19) == []
        with pytest.raises(UncoveredError):
            await rows(pinned, 0, 19)
        assert Measurements.calls == [(0, 9), (10, 19)]

    run(main())


def test_inputs_are_filled_and_pinned(storage):
    class Differences(VirtualDatasetWorker):
        schema = SCHEMA

        @classmethod
        def input_ranges(cls, from_key, to_key, params):
            return {"numbers": (from_key - 1, to_key)}

        async def _retrieve_range(self, from_key, to_key):
            before = None
            async for key, value in self.context.inputs["numbers"].enumerate_range(
                from_key - 1, to_key
            ):
                if before is not None:
                    yield key, {"x": value - before}
                before = value

    async def main():
        source = ListStream([(key, key * key) for key in range(-1, 50)])
        numbers = source.to_dataset("numbers")
        dataset = VirtualDataset.create(
            id="differences", worker_type=Differences, inputs={"numbers": numbers}
        )
        alone = VirtualDataset.create(id="differences", worker_type=Differences)
        assert dataset.stream_id != alone.stream_id
        assert await rows(dataset.to_stream(), 1, 9) == [
            (k, {"x": 2 * k - 1}) for k in range(1, 10)
        ]
        assert await numbers.find_gaps(0, 9) == []
        assert source.reads == [(0, 9)]

    run(main())


def test_a_source_may_have_only_live_records(storage):
    class Ticker(VirtualDatasetWorker):
        closed = False

        async def _retrieve_live(self, cancellation_event):
            key = 0
            while not cancellation_event.is_set():
                yield key, key
                key += 1
                await asyncio.sleep(0)

        async def _close(self):
            type(self).closed = True

    async def main():
        dataset = VirtualDataset.create(id="ticker", worker_type=Ticker)
        records = dataset.to_stream().enumerate_live()
        assert [await anext(records) for _ in range(3)] == [(0, 0), (1, 1), (2, 2)]
        await records.aclose()
        assert Ticker.closed
        with pytest.raises(UnsupportedOperationError):
            await dataset.ensure_data(0, 9)
        with pytest.raises(UnsupportedOperationError):
            dataset.to_stream().enumerate_from(0)
        with pytest.raises(UnsupportedOperationError):
            await anext(measurements().to_stream().enumerate_live())

    run(main())


def test_encoding_does_not_block_the_loop(storage):
    """The writer and the Rust operator run without the interpreter lock."""
    from perper import Storage
    from perper._core import (
        AttemptId,
        BatchWriter,
        LogicalStreamId,
        RollingSum3,
        WriterLease,
        computation_scope,
    )

    count = 1_000_000
    stream = LogicalStreamId("ab" * 32)
    schema = pa.schema([pa.field("key", pa.int64(), nullable=False), ("x", pa.int64())])
    keys = pa.array(range(count))
    batch = pa.record_batch([keys, keys], schema=schema)

    async def beats_during(work):
        beats, task = 0, asyncio.ensure_future(work)
        while not task.done():
            await asyncio.sleep(0.001)
            beats += 1
        await task
        return beats

    async def main():
        opened = Storage(storage)
        lease = await WriterLease.start(opened, stream)
        writer = BatchWriter(opened, stream, schema, AttemptId(1, 1), writer=lease.id)
        await writer.assign("default", computation_scope(stream, "default"), 0, count - 1)
        operator = RollingSum3("test", stream)
        assert await beats_during(writer.push("default", batch)) > 10
        assert await beats_during(asyncio.to_thread(operator.process_batch, keys, keys)) > 10

    run(main())
