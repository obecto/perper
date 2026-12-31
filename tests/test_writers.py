"""The writers of unpublished files: whose they are, and how a writer ends."""

import asyncio
import pickle

import pyarrow as pa
import pytest
from live_support import LiveOnly, listen, live_dataset, published_through, row, until
from s3_server import S3Server
from support import Measurements, rows, run
from test_canonical import Captures

from perper import LocalBackend, StorageConfig, VirtualDataset, _core
from perper.dataset import MaintenanceConfig
from perper.errors import (
    FactChangedError,
    FencedError,
    IdentityMismatchError,
    LeaseLostError,
    RetrievalError,
    StorageError,
)

#: The shortest that a storage accepts, in seconds.
TTL = 4.0


def short(tmp_path):
    (tmp_path / "data").mkdir(exist_ok=True)
    data, cache = str(tmp_path / "data"), str(tmp_path / "cache")
    return StorageConfig.local(data, cache_dir=cache, lease_ttl=TTL)


def writers(tmp_path, dataset):
    """The writers of a dataset that are announced."""
    return list(tmp_path.glob(f"data/**/{dataset.stream_id.hex}/writers/*.json"))


async def expire(tmp_path, dataset):
    """Takes the lease of the only writer away, as a cleaning up does that finds it
    expired. After its lifetime the writer knows it for sure."""
    [lease] = writers(tmp_path, dataset)
    lease.unlink()
    await asyncio.sleep(TTL)


class Waiting(Measurements):
    """The source stops in the middle until the test lets it go on."""

    calls: list = []
    begun: asyncio.Event
    goes_on: asyncio.Event

    async def _retrieve_range(self, from_key, to_key):
        self.begun.set()
        await self.goes_on.wait()
        async for each in super()._retrieve_range(from_key, to_key):
            yield each


def test_the_files_of_a_run_carry_its_writer(tmp_path):
    async def main():
        Waiting.calls, Waiting.begun, Waiting.goes_on = [], asyncio.Event(), asyncio.Event()
        dataset = VirtualDataset.create("m", Waiting, {"device": "A"}, storage=short(tmp_path))
        filling = asyncio.ensure_future(dataset.ensure_data(0, 9))
        await Waiting.begun.wait()
        # It is there before the first file.
        [writer] = writers(tmp_path, dataset)
        assert not list(tmp_path.glob("data/**/part-*"))
        Waiting.goes_on.set()
        await filling
        # The rows and the lines about them.
        files = list(tmp_path.glob("data/tables/*/**/part-*.parquet"))
        assert sorted(file.relative_to(tmp_path).parts[3] for file in files) == ["data", "service"]
        assert all(file.name.startswith(f"part-w{writer.stem}-g1-a") for file in files)
        assert not writers(tmp_path, dataset)

    run(main())


def test_a_request_ends_with_its_writer_and_the_next_one_does_the_rest(tmp_path):
    async def main():
        Waiting.calls, Waiting.begun, Waiting.goes_on = [], asyncio.Event(), asyncio.Event()
        dataset = VirtualDataset.create("m", Waiting, {"device": "A"}, storage=short(tmp_path))
        Waiting.goes_on.set()
        await dataset.ensure_data(0, 9)
        assert not writers(tmp_path, dataset)

        Waiting.goes_on.clear()
        Waiting.begun.clear()
        filling = asyncio.ensure_future(dataset.ensure_data(0, 19))
        await Waiting.begun.wait()
        await expire(tmp_path, dataset)
        Waiting.goes_on.set()
        with pytest.raises(LeaseLostError) as failure:
            await filling
        assert isinstance(failure.value, StorageError)
        assert await dataset.find_gaps(0, 19) == [(10, 19)]

        expected = [(key, {"device": "A", "x": float(key)}) for key in range(0, 20, 2)]
        assert await rows(dataset.to_stream(), 0, 19) == expected
        assert Waiting.calls == [(0, 9), (10, 19), (10, 19)]

    run(main())


def test_a_capture_ends_with_its_writer_and_the_next_one_does_the_rest(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, storage=short(tmp_path))
        listener = await listen(dataset)
        worker.wire.send(row(1), row(2))
        await until(lambda: published_through(dataset, 1))
        await expire(tmp_path, dataset)
        worker.wire.send(row(3), row(4))
        with pytest.raises(LeaseLostError):
            await listener.until(lambda l: False)
        assert not await published_through(dataset, 3)

        later = await listen(dataset, 1)
        worker.wire.send(row(5))
        await later.until(lambda l: l.seqs[-1:] == [5])
        assert later.seqs == [1, 2, 3, 4, 5]
        await until(lambda: published_through(dataset, 4))
        await later.close()

    run(main())


def test_a_canonical_writer_that_has_ended_can_be_opened_again(tmp_path):
    async def main():
        captures = Captures(tmp_path, short(tmp_path))
        await captures.start()
        await captures.receive("old", (100, "a"), through=105)
        async with captures.writer() as writer:
            await writer.advance()
            await expire(tmp_path, captures.canonical())
            await captures.receive("old", (110, "b"), through=115)
            for _ in range(2):
                with pytest.raises(LeaseLostError):
                    await writer.advance()
            assert [what for _, what, _ in await captures.read()] == ["a"]
            await writer.open()
            await writer.advance()
            assert [what for _, what, _ in await captures.read()] == ["a", "b"]
        await captures.stop()

    run(main())


class Broken(Measurements):
    async def _retrieve_range(self, from_key, to_key):
        yield 0, {"device": "A", "x": 0.0}
        raise OSError("the line is dead")


@pytest.mark.parametrize("worker", [Measurements, Broken])
def test_a_run_ends_its_writer_whoever_refers_to_it(tmp_path, worker):
    async def main():
        backend, kept = LocalBackend(), []

        async def look():
            while not backend._runs:
                await asyncio.sleep(0)
            kept.extend(backend._runs.values())

        looking = asyncio.ensure_future(look())
        dataset = VirtualDataset.create(
            "m", worker, {"device": "A"}, storage=short(tmp_path), backend=backend
        )
        if worker is Broken:
            with pytest.raises(RetrievalError) as failure:
                await dataset.ensure_data(0, 9)
            kept.append(failure)
        else:
            await dataset.ensure_data(0, 9)
        await looking
        assert not writers(tmp_path, dataset)
        # It is not written again either.
        await asyncio.sleep(TTL / 2)
        assert not writers(tmp_path, dataset)
        assert len(kept) == (2 if worker is Broken else 1)

    run(main())


async def take_over(dataset, schema):
    """What somebody else does with the table of a dataset."""
    storage, spec = dataset.storage, dataset._spec
    lease = await _core.WriterLease.start(storage, dataset.stream_id)
    return await _core.Publisher.acquire(storage, lease, spec, schema, coordinator_id="x")


def only(publisher, tmp_path, dataset):
    """Whether nobody else is announced as a writer."""
    return [lease.stem for lease in writers(tmp_path, dataset)] == [publisher.writer]


OTHER = pa.schema([pa.field("key", pa.int64(), nullable=False), ("y", pa.int64())])


def test_a_run_whose_writer_cannot_be_released_still_ends(tmp_path):
    async def main():
        backend, problems = LocalBackend(), []
        asyncio.get_running_loop().set_exception_handler(
            lambda _, context: problems.append(str(context.get("exception")))
        )
        dataset = VirtualDataset.create(
            "m", Measurements, {"device": "A"}, storage=short(tmp_path), backend=backend
        )
        filling = asyncio.ensure_future(dataset.ensure_data(0, 9))
        while not backend._runs:
            await asyncio.sleep(0)
        [ending] = backend._runs.values()
        while ending._publisher is None:
            await asyncio.sleep(0)

        class Unreleased:
            id = ending._writer.id

            def release(self):
                raise OSError("no request can be sent")

        writer, ending._writer = ending._writer, Unreleased()
        await asyncio.wait_for(filling, 10)
        assert problems == ["no request can be sent"]
        assert not backend._runs
        await writer.release()
        await dataset.ensure_data(0, 19)
        assert not writers(tmp_path, dataset)

    run(main())


class Declared(Measurements):
    """Its columns are known before its first row."""

    schema = pa.schema([pa.field("key", pa.int64(), nullable=False), ("x", pa.float64())])


def test_a_run_that_cannot_take_the_table_over_ends_its_writer(tmp_path):
    async def main():
        dataset = VirtualDataset.create("m", Declared, {"device": "A"}, storage=short(tmp_path))
        owner = await take_over(dataset, OTHER)
        with pytest.raises(IdentityMismatchError, match="other columns") as failure:
            await dataset.ensure_data(0, 9)
        assert only(owner, tmp_path, dataset), failure

    run(main())


def with_captures(tmp_path, scenario, storage=None):
    async def main():
        captures = Captures(tmp_path, storage or short(tmp_path))
        await captures.start()
        try:
            await captures.receive("old", (100, "a"), through=105)
            await scenario(captures, captures.canonical())
        finally:
            await captures.stop()

    run(main())


@pytest.mark.parametrize("fails", [False, True])
def test_a_canonical_writer_ends_with_its_block(tmp_path, fails):
    async def scenario(captures, dataset):
        writer = captures.writer()
        try:
            async with writer:
                assert len(writers(tmp_path, dataset)) == 1
                await writer.advance()
                if fails:
                    raise OSError("the user has another problem")
        except OSError as error:
            failure = error
        assert not writers(tmp_path, dataset)
        assert not fails or failure.__traceback__ is not None

        await captures.receive("old", (110, "b"), through=115)
        with pytest.raises(LeaseLostError):
            await writer.advance()
        with pytest.raises(LeaseLostError):
            await writer.maintain()
        await writer.close()
        # The same object can begin again.
        await writer.open()
        await writer.open()
        assert len(writers(tmp_path, dataset)) == 1
        await writer.advance()
        assert [what for _, what, _ in await captures.read()] == ["a", "b"]
        await writer.close()
        assert not writers(tmp_path, dataset)

    with_captures(tmp_path, scenario)


def test_a_canonical_writer_ends_after_the_step_that_runs(tmp_path):
    async def scenario(captures, dataset):
        async with captures.writer() as writer:
            advancing = asyncio.ensure_future(writer.advance())
            await asyncio.sleep(0)
        assert advancing.done()
        await advancing
        assert not writers(tmp_path, dataset)
        assert [what for _, what, _ in await captures.read()] == ["a"]

    with_captures(tmp_path, scenario)


def test_a_canonical_writer_ends_after_the_maintenance_that_runs(tmp_path):
    """The upload of the merged file waits, and then its publication needs the lease."""

    async def scenario(captures, dataset):
        async with captures.writer() as writer:
            await writer.advance()
            await captures.receive("old", (110, "b"), through=115)
            await writer.advance()
            server.delays["/opt-"] = 1
            config = MaintenanceConfig(min_small_files=2)
            maintaining = asyncio.ensure_future(writer.maintain(config))
            await until(lambda: server.waiting)
        assert maintaining.done()
        assert (await maintaining)["files_before"] >= 2
        assert not [key for key in server.objects if "/writers/" in key]
        assert [what for _, what, _ in await captures.read()] == ["a", "b"]

    with S3Server() as server:
        with_captures(tmp_path, scenario, server.storage(tmp_path / "cache"))


def test_a_canonical_writer_that_cannot_be_opened_has_ended(tmp_path):
    async def scenario(captures, dataset):
        owner = await take_over(dataset, OTHER)
        writer = captures.writer()
        with pytest.raises(IdentityMismatchError) as failure:
            await writer.open()
        assert only(owner, tmp_path, dataset), failure

    with_captures(tmp_path, scenario)


def test_a_canonical_writer_that_cannot_read_its_state_has_ended(tmp_path):
    async def scenario(captures, dataset):
        writer = captures.writer()
        owner = await take_over(dataset, await writer._make_schema())
        await owner.publish([], {"canonical/state/air": "not a state"})
        with pytest.raises(ValueError) as failure:
            await writer.open()
        # It had taken the table over before that.
        snapshot = await dataset._snapshot(pins=False)
        assert snapshot.generation == owner.generation + 1
        assert only(owner, tmp_path, dataset), failure

    with_captures(tmp_path, scenario)


def test_a_canonical_writer_whose_opening_is_cancelled_has_ended(tmp_path):
    async def scenario(captures, dataset):
        writer, is_loading, goes_on = captures.writer(), asyncio.Event(), asyncio.Event()
        load = writer._load

        async def load_later():
            is_loading.set()
            await goes_on.wait()
            await load()

        writer._load = load_later
        opening = asyncio.ensure_future(writer.open())
        await is_loading.wait()
        assert writers(tmp_path, dataset)
        opening.cancel()
        goes_on.set()  # What it has begun is completed first.
        with pytest.raises(asyncio.CancelledError) as failure:
            await opening
        assert not writers(tmp_path, dataset), failure
        del writer._load
        async with writer:
            await writer.advance()
        assert [what for _, what, _ in await captures.read()] == ["a"]

    with_captures(tmp_path, scenario)


def carried(error, *names):
    """The attributes of an error, also after it went to another process."""
    there = pickle.loads(pickle.dumps(error))
    assert str(there) == str(error)
    values = [getattr(error, name) for name in names]
    assert [getattr(there, name) for name in names] == values
    return values


def test_a_writer_claims_roles_and_says_what_a_transaction_depends_on(tmp_path):
    async def main():
        dataset = VirtualDataset.create("m", Declared, {"device": "A"}, storage=short(tmp_path))
        first = await take_over(dataset, Declared.schema)
        claims = await first.claim({"live/a": None, "live/b": 0})
        assert [(c.role, c.epoch, c.holder) for c in claims] == [
            ("live/a", 1, first.writer),
            ("live/b", 1, first.writer),
        ]
        assert await first.claim({"live/a": 7, "live/b": None}) == claims  # It has them already.
        await first.publish([], {"x": "1"}, claims=claims)

        with pytest.raises(FactChangedError) as caught:
            await first.publish([], {"x": "2"})
        assert carried(caught.value, "name", "expected", "found") == ["x", None, "1"]
        with pytest.raises(FactChangedError) as caught:
            await first.publish([], {"y": "1"}, expected={"x": "0"})
        assert carried(caught.value, "name", "expected", "found") == ["x", "0", "1"]
        await first.publish([], {"x": "2"}, expected={"x": "1"}, claims=claims)

        second = await take_over(dataset, Declared.schema)
        # Somebody else has the whole table now, which is no role.
        with pytest.raises(FencedError) as caught:
            await first.publish([], {"x": "3"}, expected={"x": "2"}, claims=claims)
        assert carried(caught.value, "role", "holder") == [None, "x"]
        with pytest.raises(FencedError) as caught:
            await second.claim({"live/c": None, "live/b": 0})
        assert carried(caught.value, "role", "epoch", "holder") == ["live/b", 0, first.writer]
        facts = (await second.refresh()).facts
        assert facts["x"] == "2" and "y" not in facts and "role/live%2Fc" not in facts
        [taken] = await second.claim({"live/b": 1})
        assert (taken.epoch, taken.holder) == (2, second.writer)

    run(main())
