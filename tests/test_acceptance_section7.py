"""Acceptance of the library as a whole (§7.1 to §7.6 of the architecture).

Every scenario runs once in this process and once on a small Ray cluster of its
own, with the same expectations. Without Ray only the local half runs. The Rust
half of §7.1 is ``crates/perper-core/tests/acceptance_section7.rs``, the latency
of §7.6 is ``crates/perper-core/benches/embedded_latency.rs``, and the same
storage scenarios against an S3 service are in ``test_s3_service.py``. Next to
this file are ``test_acceptance_correction.py`` (a corrected input),
``test_acceptance_nodes.py`` (two Ray nodes and the loss of one) and
``test_acceptance_operations.py`` (the measurements of §7.6).
"""

import asyncio
import json
import os

import pandas as pd
import pyarrow as pa
import pytest

from acceptance_sources import (
    MEASUREMENTS,
    NAMESPACE,
    Measured,
    Models,
    Normalized,
    NotedList,
    SumsOfThree,
    Tens,
    artifacts_of,
    content_of,
)
from live_support import covered, listen, published_through, until
from perper import (
    ConfigurationError,
    LocalBackend,
    PublishConfig,
    RollingSum3Stream,
    StorageConfig,
    VirtualDataset,
    _core,
)
from perper._core import Catalog, Storage
from perper.catalog import DatasetResolver
from perper.dataset import MaintenanceConfig
from perper.errors import FencedError, PerperError
from perper.live import Gap, Invalidated, LiveConfig, SplicePending, Watermark
from perper.live.canonical import Canonical, CanonicalWriter, Channel
from ray_sources import Desk, Feed, FeedWithHistory, Parts, WideFeed
from support import ListStream, Noise, batched_rows, by, double, python, rows, run

#: The Rust acceptance test expects the same two identifiers.
SOURCE_ID = "c663ef199072f48e0378a7fc03898a797e26bae1f13d7f582465769766f42b6f"
SUM_ID = "a5b6eb2c6b9d412a9498bd8325099297ca2a410919188a0d95b04016d06e102b"


class Place:
    """Where the work runs: in this process or on Ray."""

    def __init__(self, kind, tmp_path):
        self.kind = kind
        self.path = tmp_path
        for name in ("desk", "data"):
            (tmp_path / name).mkdir()
        self.desk = Desk(tmp_path / "desk")
        self.storage = StorageConfig.local(
            str(tmp_path / "data"), cache_dir=str(tmp_path / "cache")
        )
        self.shared = self.backend()

    def backend(self, live=None, **options):
        if self.kind == "local":
            return LocalBackend(live=live, **options)
        from ray_cluster import backend

        return backend(live, **options)

    def live(self, journal=True, **options):
        return self.backend(self.live_config(journal, **options))

    def live_config(self, journal=True, **options):
        settings = {"linger": 0.2, "retry_delay": 0.05, "restart_delay": 0.01, **options}
        return LiveConfig(str(self.path / "journal") if journal else None, **settings)

    def dataset(self, worker=Parts, params=None, *, id="parts", flush=0.05, on=None, **options):
        if "desk" in (worker.params_schema or {}):
            params = {"desk": str(self.desk.directory), **(params or {})}
        options.setdefault("storage", self.storage)
        return VirtualDataset.create(
            id,
            worker,
            params,
            publish_config=PublishConfig(target_file_size_bytes=1 << 20, flush_interval=flush),
            backend=on or self.shared,
            **options,
        )

    def feed(self, source=Feed, shards=None, *, id="feed", on=None):
        params = {"shards": shards or {"default": "default"}}
        return self.dataset(source, params, id=id, on=on or self.live())


@pytest.fixture(params=["local", "ray"])
def place(request, tmp_path):
    if request.param == "ray":
        request.getfixturevalue("cluster")
    return Place(request.param, tmp_path)


async def keys(dataset, from_key, to_key):
    return [key for key, _ in await rows(dataset.to_stream(), from_key, to_key)]


async def owner_of(dataset, name="another owner"):
    """Somebody else who takes the table over."""
    schema = (await dataset._snapshot(pins=False)).schema
    lease = await _core.WriterLease.start(dataset.storage, dataset.stream_id)
    return await _core.Publisher.acquire(
        dataset.storage, lease, dataset._spec, schema, coordinator_id=name
    )


# §7.1: one implementation in three environments


def measured(place, **changes):
    return place.dataset(Measured, id="measurements", namespace=NAMESPACE, **changes)


def test_rust_and_python_give_one_definition_one_identifier(tmp_path):
    place = Place("local", tmp_path)
    source = measured(place)
    assert source.stream_id.hex == SOURCE_ID
    assert _core.RollingSum3(NAMESPACE, source.stream_id).descriptor.operator_id.hex == SUM_ID

    class NextVersion(Measured):
        version = "2"

    class NextSchema(Measured):
        schema_version = "2"

    changed = [
        source,
        measured(place, params={"device": "B"}),
        measured(place, params={"scale": 2.0}),
        measured(place, params={"fields": ["max", "min"]}),
        place.dataset(NextVersion, id="measurements", namespace=NAMESPACE),
        place.dataset(NextSchema, id="measurements", namespace=NAMESPACE),
    ]
    assert len({dataset.stream_id.hex for dataset in changed}) == len(changed)
    # What is written out or left to the defaults is the same.
    same = {"fields": ["min", "max"], "scale": 1, "device": "A"}
    assert measured(place, params=same).stream_id == source.stream_id


def test_the_sums_and_their_double_are_the_same_everywhere(place):
    async def main():
        source = measured(place)
        sums = place.dataset(SumsOfThree, id="sums", inputs={"measurements": source})
        expected = [(1, None), (2, None), (3, 11), (4, 17)]
        twice = [(1, None), (2, None), (3, 22), (4, 34)]
        records = ListStream(list(MEASUREMENTS.items()))
        direct = RollingSum3Stream(records, start_key=1, namespace=NAMESPACE)
        over_history = RollingSum3Stream(source.to_stream(), start_key=1, namespace=NAMESPACE)
        for stream in (direct, over_history, sums.to_stream()):
            assert await rows(stream, 1, 4) == expected
            assert await batched_rows(stream, 1, 4) == expected
            assert await rows(stream.map_batches(double), 1, 4) == twice
            assert await batched_rows(stream.map_batches(double), 1, 4) == twice
            # A later start needs the measurements before it.
            assert await rows(stream.map_batches(double), 3, 4) == twice[2:]
        assert place.desk.of("range") == [(1, 1), (2, 2), (3, 3), (4, 4)]

        # Another process without Ray reads the doubled sums from the history.
        code = """
            import asyncio, json, sys
            from perper import StorageConfig, resolver
            from support import double, rows

            async def main():
                storage = StorageConfig.local(sys.argv[1], cache_dir=sys.argv[2])
                [sums] = await resolver.list_instances("sums", storage=storage)
                found = await rows(sums.to_stream().map_batches(double), 1, 4)
                print(json.dumps([found, "ray" in sys.modules]))

            asyncio.run(main())
        """
        found = await asyncio.to_thread(python, code, place.path / "data", place.path / "other")
        assert json.loads(found) == [[list(row) for row in twice], False]

    run(main())


def test_an_actor_runs_the_same_sums(cluster, tmp_path):
    from perper.backend import use_backend

    async def main():
        sums = RollingSum3Stream(ListStream(list(MEASUREMENTS.items())), start_key=1)
        remote = sums.in_actor(num_cpus=0.25).map_batches(double)
        assert await rows(remote, 3, 4) == [(3, 22), (4, 34)]

    use_backend(Place("ray", tmp_path).shared)
    try:
        run(main())
    finally:
        use_backend(None)


def test_a_state_continues_and_a_break_forgets_the_window():
    def operator(namespace=NAMESPACE):
        return _core.RollingSum3(namespace, _core.LogicalStreamId(SOURCE_ID))

    first = operator()
    assert [first.step(key, MEASUREMENTS[key]) for key in (1, 2, 3)] == [None, None, 11]
    state = first.snapshot()
    second = operator()
    second.restore(state)
    assert first.step(4, 8) == second.step(4, 8) == 17
    with pytest.raises(PerperError):
        second.restore(state[:-1])
    assert second.snapshot() == first.snapshot()  # A damaged state changes nothing.
    third = operator()
    third.restore(state)
    third.reset()
    assert third.step(4, 8) is None


# §7.2: sharing and history


def test_equal_keys_and_shifted_requests(place):
    """The keys 1, 2, 2, 3, and the shifted request of §2.2, whole and divided,
    into an empty cache and from the full one."""

    async def main():
        records = [(1, "a"), (2, "b"), (2, "c"), (3, "d")]
        repeated = NotedList(place.desk, records, by(1))
        repeated.batch_rows = 2
        both = [(2, "b"), (2, "c")]
        assert await rows(repeated, 2, 2) == await batched_rows(repeated, 2, 2) == both
        assert place.desk.of("read") == [(2, 2)] * 2
        # The cache reads the records once, wherever the work runs.
        cached = repeated.cache("repeated", storage=place.storage, backend=place.shared)
        for _ in range(2):
            assert await rows(cached, 2, 2) == await batched_rows(cached, 2, 2) == both
        assert place.desk.of("read") == [(2, 2)] * 3
        reader = place.desk.notes("read")[-1][0]
        assert (reader == os.getpid()) is (place.kind == "local")

        for size in (100, 5):  # As a whole, and divided between 4 and 5.
            dataset = place.dataset(Parts, {"size": size})
            shifted = dataset.to_stream().offset(1, -1)
            expected = [(key, {"x": key}) for key in range(1, 9)]
            assert await rows(shifted, 0, 9) == expected
            retrieved = place.desk.of("range")
            assert await rows(shifted, 0, 9) == expected
            assert await batched_rows(shifted, 0, 9) == expected
            assert place.desk.of("range") == retrieved
        assert retrieved == [(1, 4), (1, 8), (5, 8)]

    run(main())


def test_a_gap_between_ready_parts(place):
    async def main():
        dataset = place.dataset(Parts, {"gated": True})
        for key in (*range(100), *range(200, 300)):
            place.desk.allow(str(key))
        await dataset.ensure_data(0, 99)
        await dataset.ensure_data(200, 299)
        assert await dataset.find_gaps(0, 299) == [(100, 199)]
        reading = dataset.to_stream().enumerate_range(0, 299)
        # What is ready comes although the source still holds the gap back.
        assert [(await anext(reading))[0] for _ in range(100)] == list(range(100))
        going_on = asyncio.ensure_future(anext(reading))
        await until(lambda: (100, 199) in place.desk.of("range"), 40)
        assert not going_on.done()
        for key in range(100, 200):
            place.desk.allow(str(key))
        assert (await going_on)[0] == 100
        assert [key async for key, _ in reading] == list(range(101, 300))
        assert place.desk.of("range") == [(0, 99), (100, 199), (200, 299)]
        assert await dataset.find_gaps(0, 299) == []

    run(main())


def test_another_division_keeps_the_history_and_another_period_does_not(place):
    async def main():
        whole, tens = place.dataset(), place.dataset(Tens)
        assert whole.stream_id == tens.stream_id
        await whole.ensure_data(0, 99)

        async def is_over():  # Work under way keeps the division it began with.
            status = await whole.status()
            return status["generation"] is None and status.get("coordinator") is None

        await until(is_over)
        assert await keys(tens, 0, 119) == list(range(120))
        assert place.desk.of("range") == [(0, 99), (100, 109), (110, 119)]

        one = place.dataset(Normalized, {"period": [0, 100]}, id="normalized")
        other = place.dataset(Normalized, {"period": [0, 200]}, id="normalized")
        assert one.stream_id != other.stream_id
        assert await rows(one.to_stream(), 50, 50) == [(50, {"x": 0.5})]
        assert await other.find_gaps(50, 50) == [(50, 50)]
        assert await rows(other.to_stream(), 50, 50) == [(50, {"x": 0.25})]
        # Any request within the period has the same basis.
        assert await rows(one.to_stream(), 40, 60) == [
            (key, {"x": key / 100}) for key in range(40, 61)
        ]

    run(main(), timeout=180)


# §7.3: coordinator and workers


def test_overlapping_requests_share_the_work_and_leave_alone(place):
    async def main():
        a, b = (place.dataset(Parts, {"gated": True}) for _ in range(2))
        other = place.dataset(Parts, {"gated": True, "size": 1000})
        first = asyncio.ensure_future(a.ensure_data(0, 199))
        second = asyncio.ensure_future(rows(b.to_stream(), 100, 299))
        await until(lambda: len(place.desk.of("range")) == 3, 40)
        assert place.desk.of("range") == [(0, 99), (100, 199), (200, 299)]
        first.cancel()
        with pytest.raises(asyncio.CancelledError):
            await first
        await until(lambda: place.desk.of("cancelled") == [(0, 99)])
        for key in range(100, 300):
            place.desk.allow(str(key))
        assert await second == [(key, {"x": key}) for key in range(100, 300)]
        assert len(place.desk.of("range")) == 3
        assert await covered(b) == [(100, 299)]
        assert await other.find_gaps(100, 299) == [(100, 299)]
        await until(lambda: len(place.desk.of("close")) == len(place.desk.of("start")))

    run(main())


CRASHING = """
    import asyncio, sys
    from pathlib import Path
    from test_acceptance_section7 import Place
    from perper import StorageConfig
    from ray_sources import Desk, Parts

    async def main():
        place = Place.__new__(Place)
        place.kind, place.path = "local", Path(sys.argv[1])
        place.desk = Desk(place.path / "desk")
        place.storage = StorageConfig.local(str(place.path / "data"), cache_dir=sys.argv[2])
        place.shared = place.backend(max_workers=1)
        dataset = place.dataset(Parts, {"crash_at": 250})
        await dataset.ensure_data(0, 199)
        await dataset.ensure_data(200, 299)

    asyncio.run(main())
"""


def test_after_a_crash_only_the_rest_is_retrieved_and_old_owners_are_fenced(place):
    async def main():
        with pytest.raises(AssertionError, match=r"^\(3,"):
            await asyncio.to_thread(python, CRASHING, place.path, place.path / "crashed")
        dataset = place.dataset(Parts, {"crash_at": 250})
        assert await covered(dataset) == [(0, 199)]
        stale = await owner_of(dataset)

        await dataset.ensure_data(0, 299)  # Takes the table over.
        assert place.desk.of("range") == [(0, 99), (100, 199), (200, 299), (200, 299)]
        late = pa.record_batch({"key": pa.array([5]), "x": pa.array([-1])}, schema=snapshot_schema)
        with pytest.raises(FencedError):
            await stale.publish_revision(
                "default", late, ["late"], _core.AttemptId(stale.generation, 1), bytes(32)
            )
        with pytest.raises(FencedError):
            await stale.refresh()
        assert await rows(dataset.to_stream(), 0, 299) == [(k, {"x": k}) for k in range(300)]

        # Whoever lost the table takes it back with the next request.
        assert (await owner_of(dataset, "a third one")).generation > stale.generation + 1
        try:
            await dataset.ensure_data(300, 309)
        except FencedError:
            await dataset.ensure_data(300, 309)
        assert await keys(dataset, 0, 309) == list(range(310))

    snapshot_schema = pa.schema([pa.field("key", pa.int64(), nullable=False), ("x", pa.int64())])
    run(main())


def test_history_goes_over_into_live_records(place):
    async def main():
        dataset = place.feed(FeedWithHistory, on=place.live(journal=False))
        place.desk.send("default", [1, 1], [2, 2], [2, 3])

        async def go_live():
            await until(lambda: place.desk.of("live"), 40)
            # Also the last key of the history gets another record.
            place.desk.send("default", [2, 4], [3, 5], [4, 6])

        going, found = asyncio.ensure_future(go_live()), []
        async for _, value in dataset.to_stream().enumerate_from(1):
            found.append(value["seq"])
            if len(found) == 6:
                break
        await going
        assert sorted(found) == [1, 2, 3, 4, 5, 6]

    run(main())


# §4.4: the journal


def journal_bytes(place):
    files = (place.path / "journal").rglob("*")
    return sum(file.stat().st_size for file in files if file.is_file())


def test_a_full_journal_declares_what_is_missing(place):
    limit = 60_000

    async def main():
        dataset = place.feed(
            WideFeed, {"a": "p", "b": "p"}, on=place.live(unpublished_bytes=limit)
        )
        listener = await listen(dataset)
        await until(lambda: len(place.desk.of("live")) == 2, 40)
        # The partition cannot be published while the other shard says nothing more.
        place.desk.send("b", [1, 1])
        await listener.until(lambda l: l.rows)
        for key in range(1, 201):
            place.desk.send("a", [key, 1000 + key])
        largest = 0

        def is_told():
            nonlocal largest
            largest = max(largest, journal_bytes(place))
            gaps = listener.of(Gap)
            return gaps and gaps[-1].to_key == 200

        await until(is_told, 40)
        assert 1000 < largest <= limit
        assert {(gap.shard, gap.reason) for gap in listener.of(Gap)} == {("a", "overflow")}
        # When the other one goes on, there is room again.
        place.desk.send("b", 300)
        await until(lambda: published_through(dataset, 199, "p"))
        place.desk.send("a", [400, 2])
        await listener.until(lambda l: 2 in l.seqs)
        await until(lambda: published_through(dataset, 200, "p"))
        # The last key came into the table later than the others, with a gap of its own.
        declared, last = sorted(await dataset.declared_gaps(), key=lambda gap: gap.from_key)
        assert (declared.to_key, declared.reason) == (199, "overflow")
        assert (last.from_key, last.to_key, last.reason) == (200, 200, "overflow")
        given = [value["seq"] - 1000 for _, value in listener.rows if value["seq"] > 1000]
        # Every record was given or is declared.
        assert given == list(range(1, declared.from_key)) and 0 < len(given) < 200
        await listener.close()

    run(main())


def test_without_a_journal_the_history_gives_it_again(place):
    async def main():
        with pytest.raises(ConfigurationError, match="journal_dir"):
            await place.feed(on=place.live(journal=False)).subscribe()
        on = place.live(journal=False, unpublished_bytes=2_000)
        dataset = place.feed(FeedWithHistory, on=on, id="again")
        listener = await listen(dataset)
        await until(lambda: place.desk.of("live"), 40)
        place.desk.send("default", *([key, key] for key in range(1, 1001)))
        await until(lambda: published_through(dataset, 999), 40)
        assert await dataset.declared_gaps() == []
        assert await rows(dataset.to_stream(), 1, 999) == [
            (key, {"seq": key}) for key in range(1, 1000)
        ]
        assert not (place.path / "journal").exists()
        await listener.close()

    run(main())


# §4.4: watermarks, late records and lost notices


def test_a_watermark_waits_for_every_shard_and_late_rows_are_found(place):
    async def main():
        on = place.live()
        dataset = place.feed(shards={"a": "x", "b": "x", "c": "y"}, on=on)
        listener = await listen(dataset)
        await until(lambda: len(place.desk.of("live")) == 3, 40)
        place.desk.send("a", *([key, key] for key in range(1, 10)))
        place.desk.send("c", [5, 50], [6, 60])
        await until(lambda: published_through(dataset, 5, "y"))
        await listener.until(lambda l: len(l.rows) == 11)
        assert await covered(dataset, "x") == []  # Given at once, but not complete.
        place.desk.send("b", 4)
        await until(lambda: published_through(dataset, 4, "x"))
        assert await covered(dataset, "x") == [(1, 4)]
        marks = [event.through_key for event in listener.of(Watermark) if event.partition == "x"]
        assert marks == sorted(set(marks)) and marks[-1] == 4

        # A client that no notice can reach compares the versions instead.
        [found] = await DatasetResolver().list_instances("feed", storage=place.storage)
        distant = await listen(found, 1, partitions=["x"], poll_interval=0.05)
        await distant.until(lambda l: l.seqs == [1, 2, 3, 4])
        before = await dataset._snapshot()
        late = pd.DataFrame({"key": [2], "seq": [70]})
        version = await on.add_late(dataset, "x", late, "by-hand", {})
        for reader in (listener, distant):
            await reader.until(lambda l: l.of(Invalidated))
            [event] = reader.of(Invalidated)
            assert (event.partition, event.intervals) == ("x", ((2, 2),))
            assert 70 not in reader.seqs  # No live record.
            await reader.close()
        after = await dataset._snapshot()
        [record] = after.revisions_since(before.version)
        assert (record.version, record.kind, record.rows) == (version, "late", 1)

        async def seqs(snapshot):
            batches = [b async for b in snapshot.read_batches(1, 4, ["x"])]
            return [row["seq"] for batch in batches for row in batch.rows.to_pylist()]

        assert await seqs(after) == [1, 2, 70, 3, 4]
        assert await seqs(before) == [1, 2, 3, 4]  # The pinned version is as it was.

    run(main())


# §4.6: one canonical stream from two captures


def test_a_canonical_stream_changes_its_capture_and_goes_back(place):
    channel = Channel("air", min_rows=2, fingerprint=("seq",), look_back=10**6)

    async def main():
        captures, leases = {}, {}
        for name in ("old", "new"):
            captures[name] = place.feed(shards={name: "default"}, id=name)
            leases[name] = await captures[name].start_live()
        await until(lambda: len(place.desk.of("live")) == 2, 40)

        async def receive(name, *records, through):
            """The captures get the same messages at different times."""
            place.desk.send(name, *([key, seq] for key, seq in records), through)
            await until(lambda: published_through(captures[name], through))

        canonical = place.dataset(Canonical, id="canonical")
        await receive("old", (100, 1), (110, 2), (120, 3), through=125)
        await receive("new", (103, 1), (113, 2), (123, 3), through=125)
        async with CanonicalWriter(canonical, captures, [channel], begin_with="old") as writer:
            await writer.advance()
            reader = await listen(canonical, 100, poll_interval=0.02)
            await reader.until(lambda l: l.seqs == [1, 2, 3])
            await writer.hold("air", "new")
            await reader.until(lambda l: l.of(SplicePending))
            await receive("old", (130, 4), (140, 5), through=155)
            await writer.advance()
            await receive("new", (128, 4), (143, 5), (160, 6), through=165)
            assert reader.seqs == [1, 2, 3]  # Nothing before the change is proven.
            await writer.try_commit("air")
            assert writer.capture_of("air") == "new"
            await reader.until(lambda l: l.seqs == [1, 2, 3, 4, 5, 6])

            # And back.
            await receive("old", (161, 6), through=170)
            await receive("new", through=170)
            await writer.advance()
            await writer.hold("air", "old")
            await receive("old", (171, 7), (172, 8), (190, 9), through=195)
            await receive("new", (173, 7), (174, 8), through=180)
            await writer.try_commit("air")
            assert writer.capture_of("air") == "old"
            await reader.until(lambda l: l.seqs == list(range(1, 10)))
            given = [key for key, _ in reader.rows]
            assert given == sorted(given) and not reader.of(Invalidated)
            await reader.close()
        facts = (await canonical._snapshot(pins=False)).facts
        assert {"canonical/segment/air/1", "canonical/segment/air/2"} <= set(facts)
        for name, lease in leases.items():
            await captures[name].stop_live(lease)

    run(main())


# §7.4: publication and maintenance


def test_the_size_or_the_time_publishes_whichever_comes_first(place):
    async def main():
        noise = place.dataset(Noise, {"device": "A"}, id="noise", flush=60)
        await noise.ensure_data(0, 127)  # 4 MiB, and the target is 1 MiB.
        submissions = (await noise.status())["submissions"]
        reasons = {reason for found in submissions for reason in found["reasons"]}
        assert "size" in reasons and "time" not in reasons
        assert await keys(noise, 0, 127) == list(range(128))

        slow = place.dataset(Parts, {"gated": True}, flush=0.2)
        filling = asyncio.ensure_future(slow.ensure_data(0, 9))
        for key in range(5):
            place.desk.allow(str(key))
        # The source stands still. The time alone publishes what is proven.
        await until(lambda: published_through(slow, 3), 40)
        [found] = [part for part in (await slow.status())["parts"]]
        assert found["waits_for"] == "source"
        for key in range(5, 10):
            place.desk.allow(str(key))
        await filling
        submissions = (await slow.status())["submissions"]
        reasons = [reason for found in submissions for reason in found["reasons"]]
        assert reasons[0] == "time" and "size" not in reasons
        # An empty range is proven once and makes no further transactions.
        version = (await slow._snapshot(pins=False)).version
        await slow.ensure_data(0, 9)
        assert (await slow._snapshot(pins=False)).version == version

    run(main())


HOLDER = """
    import asyncio, sys
    from perper import StorageConfig, resolver
    from ray_sources import Desk
    from support import rows

    async def main():
        storage = StorageConfig.local(sys.argv[1], root_prefix="ours", cache_dir=sys.argv[2])
        desk = Desk(sys.argv[3])
        [found] = await resolver.list_instances("parts", storage=storage)
        version = (await found._snapshot(pins=False)).version
        pinned = found.to_stream(version=version)
        held = await pinned._snapshot()
        desk.note("holds", version)
        await desk.passes("leave")
        assert len(await rows(pinned, 0, 59)) == 60
        print("read")

    asyncio.run(main())
"""


def test_merging_and_cleaning_spare_readers_and_foreign_files(place):
    data = place.path / "data"
    foreign = [
        data / "theirs" / "tables" / "x" / "part-0.parquet",  # A sibling of our prefix.
        data / "ours-too" / "part-0.parquet",  # One whose name begins with it.
        data / "ours" / "notes" / "part-0.parquet",  # And what is not of any table.
    ]
    for path in foreign:
        path.parent.mkdir(parents=True)
        path.write_bytes(b"not ours")
        os.utime(path, (0, 0))
    storage = StorageConfig.local(
        str(data), root_prefix="ours", cache_dir=str(place.path / "cache")
    )

    def tables():
        found = (data / "ours" / "tables").rglob("*.parquet")
        return {str(path) for path in found if "_delta_log" not in str(path)}

    async def main():
        dataset = place.dataset(storage=storage, retention=0)
        for start in range(0, 60, 10):
            await dataset.ensure_data(start, start + 9)
        before, many = await rows(dataset.to_stream(), 0, 59), tables()
        holder = asyncio.ensure_future(
            asyncio.to_thread(python, HOLDER, data, place.path / "holder", place.desk.directory)
        )
        await until(lambda: place.desk.of("holds") or holder.done(), 40)
        [(version,)] = place.desk.of("holds")

        report = await dataset.maintain(MaintenanceConfig(min_small_files=4))
        assert report["triggers"] == ["count"] and report["optimize_version"] > version
        assert report["files_after"] < report["files_before"]
        await asyncio.sleep(1.1)  # The retention has whole seconds.
        report = await dataset.maintain()
        assert report["pinned_versions"] == [version] and report["deleted"] == []
        assert many <= tables()
        place.desk.allow("leave")
        assert (await holder).strip() == "read"

        async def is_cleaned():
            return (await dataset.maintain())["deleted"]

        await until(is_cleaned)
        assert many.isdisjoint(tables())
        assert await rows(dataset.to_stream(), 0, 59) == before
        assert await dataset.find_gaps(0, 59) == []
        assert len(place.desk.of("range")) == 6
        assert [path.read_bytes() for path in foreign] == [b"not ours"] * 3

    run(main(), timeout=300)  # On Ray it takes about a minute on a busy machine.


def test_an_object_without_its_row_does_not_count(place):
    """A crash between the upload of an external object and the publication."""
    data = str(place.path / "data")

    async def main():
        dataset = place.dataset(Models, {"data": data, "crash_at": 1}, id="models")
        code = CRASHING.replace('Parts, {"crash_at": 250}', f"""
            __import__("acceptance_sources").Models, {{"data": {data!r}, "crash_at": 1}},
            id="models"
        """).replace("await dataset.ensure_data(0, 199)", "").replace("(200, 299)", "(0, 1)")
        with pytest.raises(AssertionError, match=r"^\(3,"):
            await asyncio.to_thread(python, code, place.path, place.path / "crashed")
        [(_, first), (_, second)] = place.desk.of("upload")
        assert await artifacts_of(data).read(reference(1, second)) == content_of(1)
        assert await dataset.find_gaps(0, 1) == [(0, 1)]  # The objects prove nothing.

        found = await rows(dataset.to_stream(), 0, 1)
        # The repetition finds the same content at the same address.
        assert [value["uri"] for _, value in found] == [first, second]
        for key, value in found:
            artifact = _core.ArtifactRef(**value)
            assert await artifacts_of(data).read(artifact) == content_of(key)
        with pytest.raises(PerperError):  # Another content is noticed.
            await artifacts_of(data).read(reference(0, first, content=b"changed"))

    def reference(key, uri, content=None):
        import hashlib

        content = content_of(key) if content is None else content
        return _core.ArtifactRef(uri, len(content), "weights", hashlib.sha256(content).digest())

    run(main())


# §7.5: the catalog


FINDER = """
    import asyncio, json, sys
    from pathlib import Path
    from perper import MissingProducerError, StorageConfig, resolver
    from perper._core import Catalog, Storage
    from support import rows

    async def main():
        storage = StorageConfig.local(sys.argv[1], cache_dir=sys.argv[2])
        assert not Path(sys.argv[2]).exists()
        listed = len(await resolver.list_instances(storage=storage))
        recovery = await Catalog(Storage(storage)).recover_catalog()
        [found] = await resolver.list_instances("parts", storage=storage, size=100)
        try:
            await found.ensure_data(0, 299)
        except MissingProducerError as error:
            refusal = str(error)
        status = await found.status()
        print(json.dumps({
            "listed": listed,
            "restored": len(recovery.restored),
            "failed": recovery.failed,
            "id": found.stream_id.hex,
            "gaps": await found.find_gaps(0, 299),
            "rows": len(await rows(found.to_stream(), 0, 99)),
            "refusal": "[100, 199]" in refusal,
            "live": status["live"],
            "ray": "ray" in sys.modules,
        }))

    asyncio.run(main())
"""


def test_another_process_finds_and_recovers_everything_without_ray(place):
    data = place.path / "data"

    async def main():
        dataset = place.dataset()
        await dataset.ensure_data(0, 99)
        await dataset.ensure_data(200, 299)
        expected = {
            "listed": 1,
            "restored": 0,
            "failed": [],
            "id": dataset.stream_id.hex,
            "gaps": [[100, 199]],
            "rows": 100,
            "refusal": True,
            "live": None,
            "ray": False,
        }
        found = await asyncio.to_thread(python, FINDER, data, place.path / "first")
        assert json.loads(found) == expected
        entries = list((data / "catalog").rglob("*.json"))
        assert len(entries) == 1
        entries[0].unlink()
        found = await asyncio.to_thread(python, FINDER, data, place.path / "second")
        assert json.loads(found) == {**expected, "listed": 0, "restored": 1}
        # The recovery is stored for everybody else.
        recovery = await Catalog(Storage(place.storage)).recover_catalog()
        assert (len(recovery.restored), len(recovery.intact)) == (0, 1)

    run(main())


def test_looking_at_a_live_dataset_starts_nothing(place):
    async def main():
        on = place.live()
        resolver = DatasetResolver()
        resolver.register("feed", Feed)
        assert resolver.get_metadata("feed")["supports_live"]
        assert await resolver.list_instances("feed", storage=place.storage) == []
        dataset = place.feed(on=on)
        status = await dataset.status()
        assert status["live"] is None and status["active_workers"] == 0
        assert await dataset.find_gaps(0, 9) == [(0, 9)]
        assert await dataset.declared_gaps() == []
        assert place.desk.of("live") == place.desk.of("range") == []
        assert not any((place.path / "data").iterdir())

        lease = await dataset.start_live()
        await until(lambda: place.desk.of("live"), 40)
        status = await dataset.status()
        assert status["live"]["leases"] == 1 and status["live"]["retrieve_live_calls"] == 1
        await dataset.stop_live(lease)

        async def has_ended():
            return (await dataset.status())["live"] is None

        await until(has_ended)
        await dataset.status()
        assert place.desk.of("live") == [("default",)]

    run(main())


# §7.6: observation


def shape(value):
    """The names and types of a status without its values."""
    if isinstance(value, dict):
        return {name: shape(each) for name, each in value.items()}
    if isinstance(value, (list, tuple)):
        return sorted({json.dumps(shape(each), sort_keys=True) for each in value})
    return "number" if isinstance(value, (int, float)) else type(value).__name__


async def observed(place):
    """The status at the same moments of the work wherever it runs: during a
    backfill, after it has ended, during live input and after that has ended."""
    # On Ray the coordinator stays, and with it what was measured.
    options = {} if place.kind == "local" else {"idle_timeout": 60.0}
    dataset = place.dataset(Parts, {"gated": True}, flush=0.05, on=place.backend(**options))
    filling = asyncio.ensure_future(dataset.ensure_data(0, 9))
    for key in range(5):
        place.desk.allow(str(key))
    await until(lambda: published_through(dataset, 3), 40)

    async def is_measured():
        found = await dataset.status()
        [part] = found["parts"]
        is_ready = part["writer"] and found["requests"][0]["first_ready_seconds"]
        return found if is_ready else None

    during = await until(is_measured)
    for key in range(5, 10):
        place.desk.allow(str(key))
    await filling
    after = await until(lambda: ended(dataset))
    feed = place.feed(on=place.backend(place.live_config(), **options))
    listener = await listen(feed)
    await until(lambda: place.desk.of("live"), 40)
    place.desk.send("default", [1, 1], [2, 2], [3, 3])

    async def has_published():
        found = await feed.status()
        return found if found["last_transaction"] and found["live"]["rows"] == 3 else None

    live = await until(has_published)
    await listener.close()
    over = await until(lambda: ended(feed))
    return {"during": during, "after": after, "live": live, "over": over}


async def ended(dataset):
    """The status, once nobody works on the dataset any more. A request is
    answered as soon as its rows are published, and the work ends after that."""
    found = await dataset.status()
    return found if found["generation"] is None and found["live"] is None else None


def check_documented(found):
    during, after, live, over = (found[name] for name in ("during", "after", "live", "over"))
    writer = {"memory_bytes", "peak_memory_bytes", "waiting_uploads", "waiting_upload_bytes"}
    for status in found.values():
        assert set(status["writing"]) == {"writers", *writer}
        assert status["first_ready_seconds"] is None or status["first_ready_seconds"] > 0
    [part] = during["parts"]
    assert set(part["writer"]) == {"input_rows", "input_bytes", *writer}
    assert part["generation"] == during["generation"] and part["worker"]
    assert part["attempt"] is not None
    assert during["requests"][0]["range"] == (0, 9)
    assert during["requests"][0]["first_ready_seconds"] > 0
    assert after["first_ready_seconds"] > 0 and not after["requests"] and not after["parts"]
    waits = {"proof_wait", "limit_wait", "upload", "publish_wait", "publish"}
    for submission in after["submissions"]:
        assert {f"{name}_seconds" for name in waits} <= set(submission)
        assert submission["version"] and submission["reasons"] and submission["parts"]
        for file in submission["files"]:
            assert {"target_bytes", "estimated_bytes", "actual_bytes", "rows"} <= set(file)
    assert {"version", "files", "bytes", "seconds"} <= set(after["last_transaction"])
    counters = after["counters"]
    assert counters["split_calls"] == counters["retrieve_range_calls"] == 1
    assert counters["input_rows"] == counters["published_rows"] == 10
    assert counters["input_bytes"] >= 80 and counters["commit_seconds"] > 0
    assert live["live"]["rows"] == 3 and live["live"]["bytes"] >= 24
    assert {"overflows", "shards", "partitions", "writers"} <= set(live["live"])
    for active, idle in ((during, after), (live, over)):
        assert active["generation"] > 0 and active["table_version"] is not None
        assert idle["generation"] is idle["table_version"] is idle["live"] is None
        assert idle["active_workers"] == 0 and idle["last_transaction"]
    assert over["counters"]["input_rows"] == 3


def test_the_status_has_what_is_documented(place):
    check_documented(run(observed(place)))


def test_the_status_is_the_same_locally_and_on_ray(cluster, tmp_path):
    statuses = {}
    for kind in ("local", "ray"):
        (tmp_path / kind).mkdir()
        statuses[kind] = run(observed(Place(kind, tmp_path / kind)), timeout=180)
        check_documented(statuses[kind])
    for moment in ("during", "after", "live", "over"):
        local, remote = (statuses[kind][moment] for kind in ("local", "ray"))
        assert set(remote) - set(local) == {"coordinator"}
        remote.pop("coordinator")
        assert shape(local) == shape(remote), moment
