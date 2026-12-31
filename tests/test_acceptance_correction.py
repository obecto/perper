"""A corrected measurement, through to the sums that were computed from it (§7.2).

A correction is a transaction of whoever owns the table: the interval gets new
rows, and earlier versions stay as they were. The library tells what has changed
and from which version every result was computed. Nothing is recomputed by
itself, so this test does what an application does: it finds the sums that the
change affects, computes them again with the ordinary worker and publishes them
as corrections of their own.
"""

import asyncio
import hashlib

import pyarrow as pa
import pytest

from acceptance_sources import NAMESPACE, Squares, SumsOfThree
from live_support import covered, listen, until
from perper import PublishConfig, _core
from perper.dataset.execution import Task, create_worker, execute
from perper.errors import PerperError, VersionUnavailableError
from perper.live import Invalidated
from support import rows, run
from test_acceptance_section7 import Place, ended, owner_of

LAST = 10
WRONG, RIGHT = 5, 1000


@pytest.fixture(params=["local", "ray"])
def place(request, tmp_path):
    if request.param == "ray":
        request.getfixturevalue("cluster")
    return Place(request.param, tmp_path)


def sums_of(values):
    windows = {key: [values.get(key - back) for back in range(3)] for key in values}
    return [(key, None if None in window else sum(window)) for key, window in windows.items()]


class Collector:
    """Takes what an attempt has computed instead of publishing it."""

    def __init__(self, schema):
        self.schema = schema
        self.submissions = []

    def check(self):
        pass

    def watch(self, attempt, writer):
        pass

    async def open_table(self, schema):
        return self.schema

    async def accept(self, attempt, submission):
        self.submissions.append(submission)

    async def hold_empty(self, task, provenance, proofs):
        raise AssertionError("every key has a sum")


def compute(dataset, writer, attempt, from_key, to_key, schema):
    """One attempt of the ordinary worker, with the latest version of its input.
    Its result can go to another process."""

    async def main():
        worker = await create_worker(dataset)
        desk = Collector(schema)
        start = _core.StartState("stateless", None, None, False)
        task = Task(attempt, from_key, to_key, start, writer)
        await execute(dataset, desk, worker, task, asyncio.Event())
        await worker._close()
        return desk.submissions

    return asyncio.run(main())


async def compute_at(place, *args):
    if place.kind == "local":
        return await asyncio.to_thread(compute, *args)
    import ray

    from ray_cluster import SMALL

    return await ray.remote(compute).options(num_cpus=SMALL.num_cpus).remote(*args)


async def corrected(dataset, owner, key, value):
    """The new row of one key, as a writer makes it."""
    snapshot = await owner.snapshot()
    writer = _core.BatchWriter(
        dataset.storage,
        dataset.stream_id,
        snapshot.schema,
        _core.AttemptId(owner.generation, 1),
        writer=owner.writer,
        key_column="key",
        publish=PublishConfig(),
    )
    scope = _core.computation_scope(dataset.stream_id, "default")
    await writer.assign("default", scope, key, key)
    row = {"key": [key], "value": [value]}
    await writer.push("default", pa.RecordBatch.from_pydict(row, snapshot.schema))
    [submission], beyond = await writer.finish()
    assert beyond == 0
    return submission


def name_of(*facts):
    """The same correction has the same name, whoever repeats it."""
    return hashlib.sha256(repr(facts).encode()).digest()


def closed(intervals):
    return [interval.as_closed() for interval in intervals]


def computed_from(snapshot, version):
    """The sums that were computed from this version of the measurements."""
    versions = {"measurements": version}
    others = closed(snapshot.find_gaps(1, LAST, ["default"], input_versions=versions))
    return [key for key in range(1, LAST + 1) if not any(a <= key <= b for a, b in others)]


def test_a_correction_changes_only_the_windows_that_contain_it(place):
    async def main():
        source = place.dataset(Squares, id="measurements", namespace=NAMESPACE)
        sums = place.dataset(SumsOfThree, id="sums", inputs={"measurements": source})
        values = {key: key * key for key in range(1, LAST + 1)}
        before = sums_of(values)
        await source.ensure_data(1, LAST)  # So all sums come from one version.
        assert await rows(sums.to_stream(), 1, LAST) == before
        each = [(key, key) for key in range(1, LAST + 1)]
        assert place.desk.of("range") == each

        # The tables have no owner any more. These readers keep their versions.
        for dataset in (source, sums):
            await until(lambda dataset=dataset: ended(dataset), 40)
        old = {dataset: (await dataset._snapshot(pins=False)).version for dataset in (source, sums)}
        pinned = {dataset: dataset.to_stream(version=version) for dataset, version in old.items()}
        reading = pinned[sums].enumerate_range(1, LAST)
        begun = [await anext(reading)]
        assert computed_from(await sums._snapshot(pins=False), old[source]) == list(values)
        subscriber = await listen(sums, 1, poll_interval=0.05)
        await subscriber.until(lambda l: l.rows == before)

        # The measurement at 5 was wrong.
        owner = await owner_of(source, "the correction")
        submission = await corrected(source, owner, WRONG, RIGHT)
        name = name_of(source.stream_id, WRONG, RIGHT)
        record, is_repeated = await owner.replace_interval(submission, old[source], name)
        assert (record.kind, closed(record.affected)) == ("correction", [(WRONG, WRONG)])
        assert not is_repeated and record.version > old[source]
        again, is_repeated = await owner.replace_interval(submission, old[source], name)
        assert is_repeated and again.version == record.version
        # Another one that did not know about it is refused.
        with pytest.raises(PerperError):
            late = await corrected(source, owner, WRONG, 7)
            await owner.replace_interval(late, old[source], name_of("late"))
        values[WRONG] = RIGHT
        assert await rows(source.to_stream(), 1, LAST) == list(values.items())

        between = source.corrected_between
        for versions in ((old[source], record.version), (record.version, old[source])):
            assert await between(1, LAST, versions=versions) == [(WRONG, WRONG)]
            assert await between(1, WRONG - 1, versions=versions) == []
            assert await between(WRONG + 1, LAST, versions=versions) == []
        assert await between(1, LAST, versions=(record.version, record.version)) == []
        with pytest.raises(VersionUnavailableError):
            await between(1, LAST, versions=(old[source], record.version + 100))

        # The sums whose input has changed since they were computed.
        changes = (await source._snapshot(pins=False)).revisions_since(old[source])
        [(first, last)] = [span for change in changes for span in closed(change.affected)]
        needs = {
            key: sums._producer.input_ranges(key, key)["measurements"] for key in values
        }
        stale = [key for key, (start, end) in needs.items() if start <= last and end >= first]
        assert stale == [WRONG, WRONG + 1, WRONG + 2]

        owner = await owner_of(sums, "the recomputation")
        schema = (await owner.snapshot()).schema
        for number, key in enumerate(stale, 1):
            attempt = _core.AttemptId(owner.generation, number)
            [submission] = await compute_at(place, sums, owner.writer, attempt, key, key, schema)
            name = name_of(sums.stream_id, record.version, key)
            change, _ = await owner.replace_interval(submission, old[sums], name)
            assert closed(change.affected) == [(key, key)]
        assert place.desk.of("range") == sorted([*each, *((key, key) for key in stale)])

        # Three sums are new. The others have their values and their origin.
        after = sums_of(values)
        assert [new[0] for new, was in zip(after, before, strict=True) if new != was] == stale
        assert dict(after)[5] == 9 + 16 + 1000 and dict(after)[7] == 1000 + 36 + 49
        assert await rows(sums.to_stream(), 1, LAST) == after
        latest = await sums._snapshot(pins=False)
        assert computed_from(latest, record.version) == stale
        assert computed_from(latest, old[source]) == [key for key in values if key not in stale]
        assert await covered(sums) == [(1, LAST)]
        changes = [span for r in latest.revisions_since(old[sums]) for span in closed(r.affected)]
        assert changes == [(key, key) for key in stale]

        # Whoever listens hears of exactly these keys.
        def told(listener):
            return [span for event in listener.of(Invalidated) for span in event.intervals]

        await subscriber.until(lambda l: told(l) and told(l)[-1][1] == stale[-1])
        heard = {key for start, end in told(subscriber) for key in range(start, end + 1)}
        assert sorted(heard) == stale and subscriber.rows == before
        await subscriber.close()

        # The readers of the earlier versions notice nothing.
        assert begun + [row async for row in reading] == before
        assert await rows(pinned[sums], 1, LAST) == before
        assert await rows(pinned[source], 1, LAST) == [(key, key * key) for key in range(1, 11)]
        assert computed_from(await sums._snapshot(old[sums]), old[source]) == list(values)
        # And nothing is left to compute.
        count = len(place.desk.of("range"))
        await sums.ensure_data(1, LAST)
        assert len(place.desk.of("range")) == count

    run(main(), timeout=120)
