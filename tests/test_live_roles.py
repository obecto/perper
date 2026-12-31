"""Another process takes over some of the partitions that are captured here."""

import asyncio
import json
import logging
import uuid
from dataclasses import replace

import pyarrow as pa
import pytest
from live_support import (
    END,
    LiveOnly,
    WithHistory,
    covered,
    leave,
    listen,
    live_dataset,
    progress,
    row,
    shards,
    stored,
    until,
)

from test_live import crash
from test_live_links import hub_of
from test_live_recovery import LEFT, as_earlier, two_of_one

from perper import LocalBackend
from perper.errors import FencedError
from perper.live import Ended, Gap, LiveConfig, LiveRows
from perper.live.hub import _Entry

run = asyncio.run
BOTH = {"one": ["x", "y"]}


def give(partition, key, x=""):
    return LiveRows(partition, row(key, x=x))


def run_of(dataset):
    [current] = dataset._backend._runs.values()
    return current


def role_in(snapshot, partition):
    return json.loads(snapshot.facts[f"role/live%2F{partition}"])


async def role_of(dataset, partition):
    return role_in(await dataset._snapshot(pins=False), partition)


async def take_over(dataset, partition):
    """Records what another process would that begins to capture the partition. The table
    has only one owner, so that process cannot do it beside the one that is here."""
    publisher = run_of(dataset)._publisher
    snapshot = await publisher.refresh()
    name = f"role/live%2F{partition}"
    epoch = role_in(snapshot, partition)["epoch"] + 1
    held = {"epoch": epoch, "holder": uuid.uuid4().hex}
    expected = {name: snapshot.facts[name]}
    await publisher.publish([], {name: json.dumps(held)}, expected=expected)
    return held


class Racing:
    """The publisher of a run. Right before its next publication that expects certain facts
    somebody else publishes."""

    def __init__(self, current, competitor, is_early=False):
        self._publisher, self._competitor = current._publisher, competitor
        self._is_early = is_early  # Also before one without expected facts.
        current._publisher = self

    def __getattr__(self, name):
        return getattr(self._publisher, name)

    async def _give_way(self, conditions):
        if self._competitor is not None and (conditions.get("expected") or self._is_early):
            competitor, self._competitor = self._competitor, None
            await competitor(self._publisher)

    async def publish(self, *args, **conditions):
        await self._give_way(conditions)
        return await self._publisher.publish(*args, **conditions)

    async def publish_revision(self, *args, **conditions):
        await self._give_way(conditions)
        return await self._publisher.publish_revision(*args, **conditions)


async def fenced(listener):
    """The error with which a subscription has ended."""
    with pytest.raises(FencedError) as caught:
        async with asyncio.timeout(20):
            await listener.task
    await listener.subscription.close()
    return caught.value


async def gaps_of(dataset, partition):
    found = [gap for gap in await dataset.declared_gaps() if gap.partition == partition]
    return sorted((gap.from_key, gap.to_key) for gap in found)


def missing_in(keys, gaps):
    return [key for key in keys if not any(low <= key <= high for low, high in gaps)]


async def lose_x(dataset, wire, rows=0, *steps, late_gap=None):
    """Publishes both partitions up to 11 and then loses "x", of which some more records
    have come by then. A late gap is one that comes while they are being published."""
    lease = await dataset.start_live()
    if late_gap is not None:
        hub = hub_of(dataset)

        async def report(_):
            wire.send(lambda context: context.report_gap(*late_gap), shard="one")
            await until(lambda: hub._facts)

        Racing(run_of(dataset), report, is_early=True)
    wire.send(give("x", 10, "a"), give("y", 11, "a"), progress(11), shard="one")
    for partition in "xy":
        await until(lambda p=partition: is_through(dataset, 11, p))
    held = await take_over(dataset, "x")
    for key in range(12, 12 + rows):
        wire.send(give("x", key, "b"), shard="one")
    wire.send(*steps, shard="one")
    wire.send(give("x", 30, "c"), give("y", 31, "c"), progress(31), shard="one")
    await until(lambda: is_through(dataset, 31, "y"))
    return lease, held


async def is_through(dataset, key, partition):
    return any(low <= key <= high for low, high in await covered(dataset, partition))


def test_the_other_partitions_go_on_when_one_is_taken_over(tmp_path, caplog):
    """The records of the lost one take no room, so nothing of the others is lost."""
    worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
    caplog.set_level(logging.WARNING, "perper.live")

    async def main():
        dataset = live_dataset(
            tmp_path, worker, unpublished_bytes=64_000, buffer_bytes=16_000
        )
        every, own = await listen(dataset), await listen(dataset, partitions=["y"])
        polled = await listen(dataset, 10, partitions=["x", "y"], poll_interval=0.02)
        lost = await listen(dataset, partitions=["x"])
        _, held = await lose_x(dataset, worker.wire)
        for listener in (every, lost):
            error = await fenced(listener)
            assert (error.role, error.epoch, error.holder) == ("live/x", 1, held["holder"])
        given = 0
        for key in range(100, 400, 2):
            worker.wire.send(give("x", key, "x" * 2000), give("y", key + 1, "y" * 500), shard="one")
            given += 1
            if given % 10 == 0:
                await until(lambda k=key: is_through(dataset, k - 1, "y"))
        worker.wire.send(progress(500), shard="one")
        await until(lambda: is_through(dataset, 500, "y"))
        await own.until(lambda l: 399 in l.seqs)
        assert own.seqs == [11, 31, *range(101, 400, 2)]
        assert not own.of(Gap)
        found = await stored(dataset, 11, 500, ["y"])
        assert [seq for _, seq, _ in found] == own.seqs
        assert await gaps_of(dataset, "y") == []
        # Nothing of the lost one was published any more.
        assert await covered(dataset, "x") == [(10, 11)]
        assert await gaps_of(dataset, "x") == []
        assert await role_of(dataset, "x") == held
        assert await until(lambda: 31 in polled.seqs)
        [told] = [r.getMessage() for r in caplog.records if "captures the partition" in r.message]
        assert "1 records with the keys [30, 30]" in told
        await own.close()
        await polled.close()

    run(main())


def test_the_end_is_told_without_the_lost_partition(tmp_path):
    worker = LiveOnly.with_wire(live_shards=shards(**BOTH))

    async def main():
        dataset = live_dataset(tmp_path, worker)
        own = await listen(dataset, partitions=["y"])
        lease, _ = await lose_x(dataset, worker.wire)
        worker.wire.send(END, shard="one")
        await own.until(lambda l: l.of(Ended))
        assert own.of(Ended) == [Ended(("y",))]
        await dataset.stop_live(lease)
        await own.close()

    run(main())


async def lose_and_stop(tmp_path, rows=5, *steps, **options):
    worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
    dataset = live_dataset(tmp_path, worker)
    lease, _ = await lose_x(dataset, worker.wire, rows, *steps, **options)
    await dataset.stop_live(lease)
    await dataset.close()


async def lose_with_a_late_gap(tmp_path):
    await lose_and_stop(tmp_path, late_gap=(33, 34))


STOPPED = """
import asyncio, os, sys, pathlib
import test_live_roles
from perper.live import hub

note = hub.LiveHub._note_stops

async def stopped(self):
    is_it = any(lane.begun == hub._NEVER for lane in self._lanes.values())
    if is_it and sys.argv[2] == "before":
        os._exit(7)
    await note(self)
    if is_it:
        os._exit(7)

hub.LiveHub._note_stops = stopped
asyncio.run(getattr(test_live_roles, sys.argv[3])(pathlib.Path(sys.argv[1])))
"""


def crash_while_losing(tmp_path, lose, stopped="after"):
    """Runs one of the functions here in a process that ends right before or after the
    journal knows that the partition is lost."""
    crash(STOPPED, tmp_path, stopped, lose.__name__)


async def begin_again(tmp_path, others=(11, 31, 40, 42)):
    """The next process captures both. Returns the keys of the records of "x" and its gaps."""
    worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
    dataset = live_dataset(tmp_path, worker)
    lease = await dataset.start_live()
    worker.wire.send(give("y", 40), give("x", 41), give("y", 42), progress(45), shard="one")
    for partition in "xy":
        await until(lambda p=partition: is_through(dataset, 45, p))
    assert (await role_of(dataset, "x"))["epoch"] > 2
    assert [key for key, *_ in await stored(dataset, 10, 45, ["y"])] == [*others]
    if 32 not in others:
        assert missing_in(range(11, 32), await gaps_of(dataset, "y")) == [*range(11, 32)]
    found = [key for key, *_ in await stored(dataset, 10, 45, ["x"])]
    gaps = await gaps_of(dataset, "x")
    await dataset.stop_live(lease)
    await dataset.close()
    return found, gaps


@pytest.mark.parametrize("captures", [0, 1, 2])
@pytest.mark.parametrize("rows", [0, 5])
def test_who_takes_a_partition_back_declares_what_is_not_there(tmp_path, rows, captures):
    """The journal still knows how far the connection was, and that was further than what
    is published of the lost partition. Captures to which nothing comes do not change it."""

    async def capture_nothing():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        lease = await dataset.start_live()
        await until(lambda: worker.wire.opened)
        await dataset.stop_live(lease)
        await dataset.close()

    run(lose_and_stop(tmp_path, rows))
    for _ in range(captures):
        run(capture_nothing())
    found, gaps = run(begin_again(tmp_path))
    assert found == [10, 41]
    # Through the key before the first record of the new connection.
    assert missing_in(range(12, 40), gaps) == []


GOES_ON = """
import asyncio, os, sys, pathlib
from live_support import *
from test_live_roles import *

async def main():
    worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
    dataset = live_dataset(pathlib.Path(sys.argv[1]), worker)
    listener = await listen(dataset)
    worker.wire.send(give("x", 41), progress(45), shard="one")
    await until(lambda: is_through(dataset, 45, "x"))
    worker.wire.send(give("x", 50), shard="one")
    await listener.until(lambda l: 50 in l.seqs)
    os._exit(7)

asyncio.run(main())
"""


def test_who_has_a_partition_again_keeps_its_records(tmp_path):
    """Only those from before it was lost do not count."""
    run(lose_and_stop(tmp_path, 5))
    crash(GOES_ON, tmp_path)

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        lease = await dataset.start_live()
        worker.wire.send(give("x", 60), progress(65), shard="one")
        await until(lambda: is_through(dataset, 65, "x"))
        assert [key for key, *_ in await stored(dataset, 10, 65, ["x"])] == [10, 41, 50, 60]
        await dataset.stop_live(lease)
        await dataset.close()

    run(main())


def test_a_source_that_ends_at_once_leaves_no_silent_gap(tmp_path):
    """No record comes any more that could tell how far it is."""
    run(lose_and_stop(tmp_path, 5))

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        lease = await dataset.start_live()
        worker.wire.send(END, shard="one")
        await until(lambda: is_through(dataset, 31, "x"))
        assert await gaps_of(dataset, "x") == [(12, 31)]
        assert await gaps_of(dataset, "y") == []
        await dataset.stop_live(lease)

    run(main())


@pytest.mark.parametrize("has_crashed", [False, True])
def test_what_another_holder_has_published_is_not_declared_as_missing(tmp_path, has_crashed):
    """The first process still has a journal from before, with records and a gap."""

    async def capture_elsewhere():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        config = LiveConfig(str(tmp_path / "elsewhere"), linger=0.05)
        dataset = live_dataset(tmp_path, worker, backend=LocalBackend(live=config))
        lease = await dataset.start_live()
        worker.wire.send(give("y", 32), give("x", 33, "other"), progress(35), shard="one")
        for partition in "xy":
            await until(lambda p=partition: is_through(dataset, 35, p))
        gaps = await gaps_of(dataset, "x")
        assert missing_in(range(12, 32), gaps) == []
        await dataset.stop_live(lease)
        await dataset.close()
        return gaps

    if has_crashed:
        crash_while_losing(tmp_path, lose_with_a_late_gap)
    else:
        run(lose_and_stop(tmp_path, 5, lambda context: context.report_gap(20, 25)))
    gaps = run(capture_elsewhere())
    found, later = run(begin_again(tmp_path, [11, 31, 32, 40, 42]))
    assert found == [10, 33, 41]
    assert [gap for gap in later if gap not in gaps] == [(36, 39)]


def test_a_partition_that_was_never_published_begins_later(tmp_path):
    """What came before somebody else had it is no part of the table."""
    alone = shards(one=["x"], two=["y"])

    async def lose_at_once():
        worker = LiveOnly.with_wire(live_shards=alone)
        dataset = live_dataset(tmp_path, worker)
        lease = await dataset.start_live()
        worker.wire.send(give("y", 10), progress(11), shard="two")
        await until(lambda: is_through(dataset, 11, "y"))
        lost = await listen(dataset, partitions=["x"])
        Racing(run_of(dataset), lambda _: take_over(dataset, "x"), is_early=True)
        worker.wire.send(give("x", 10), progress(20), shard="one")
        assert (await fenced(lost)).role == "live/x"
        assert await covered(dataset, "x") == []
        await dataset.stop_live(lease)
        await dataset.close()

    async def main():
        worker = LiveOnly.with_wire(live_shards=alone)
        dataset = live_dataset(tmp_path, worker)
        lease = await dataset.start_live()
        worker.wire.send(give("x", 41), progress(45), shard="one")
        await until(lambda: is_through(dataset, 45, "x"))
        [(first, _)] = await covered(dataset, "x")
        assert first > 20
        assert [key for key, *_ in await stored(dataset, first, 45, ["x"])] == [41]
        assert missing_in(range(first, 41), await gaps_of(dataset, "x")) == []
        await dataset.stop_live(lease)
        await dataset.close()

    run(lose_at_once())
    run(main())


async def capture_two_of_one(tmp_path, key=20, is_lost=True):
    worker = LiveOnly.with_wire(live_shards=two_of_one())
    dataset = live_dataset(tmp_path, worker)
    listener = await listen(dataset, poll_interval=None if is_lost else 0.05)
    lease = await dataset.start_live()

    def send(key):
        for number, name in enumerate("ab"):
            worker.wire.send(row(key, 1000 * number + key), progress(key + 5), shard=name)

    send(key)
    await until(lambda: is_through(dataset, key + 5, "default"))
    if is_lost:
        await take_over(dataset, "default")
        send(key + 10)
        assert (await fenced(listener)).role == "live/default"
    else:
        await listener.close()
    [(first, last)] = await covered(dataset)
    found = sorted({key for key, *_ in await stored(dataset, first, last)})
    gaps = await gaps_of(dataset, "default")
    await dataset.stop_live(lease)
    await until(lambda: not dataset._backend._runs)  # The journal knows of it by then.
    await dataset.close()
    return found, gaps


@pytest.mark.parametrize("has_crashed", [False, True])
def test_a_lost_partition_is_known_beside_a_journal_of_an_earlier_release(tmp_path, has_crashed):
    """Both become one journal."""
    crash(LEFT, tmp_path, "ba", 10)
    earlier, aside = as_earlier(tmp_path, "ba"), tmp_path / "aside"
    earlier.rename(aside)
    if has_crashed:
        crash_while_losing(tmp_path, capture_two_of_one)
    else:
        assert run(capture_two_of_one(tmp_path)) == ([20], [])
    aside.rename(earlier)
    found, gaps = run(capture_two_of_one(tmp_path, 60, False))
    assert found == [10, 20, 60]
    assert missing_in(range(26, 60), gaps) == []


def test_the_note_has_room_for_every_lost_partition(tmp_path):
    """Also when it is full of gaps."""
    names = [f"partition-{number}" for number in range(30)]
    worker = LiveOnly.with_wire(live_shards=shards(one=names))

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=64_000)
        lease = await dataset.start_live()
        worker.wire.send(give(names[0], 10), progress(11), shard="one")
        await until(lambda: is_through(dataset, 11, names[0]))
        hub, gaps = hub_of(dataset), []
        marks = hub._shards["one"].marks
        while True:
            key = 100 + 7 * len(gaps)
            gap = _Entry("gap", "one", marks, names[0], keys=(key, key + 1), reason="source")
            gap.note, gap.number = str(len(gaps)), len(gaps)
            if not await hub._write_note([*gaps, gap], []):
                break
            gaps.append(gap)
        hub._noted = gaps
        for name in names:
            hub._lanes[name].begun = 2**63 - 1
            hub._shards["one"].unsure.add(name)
        hub._are_stops_noted = False
        await hub._note_stops()
        assert hub._are_stops_noted
        hub._noted = []
        await dataset.stop_live(lease)

    run(main())


@pytest.mark.parametrize("stopped", ["before", "after"])
def test_a_crash_while_a_partition_is_lost_leaves_no_silent_gap(tmp_path, stopped):
    """Until it is noted that the partition is lost, the journal has its records."""
    crash_while_losing(tmp_path, lose_and_stop, stopped)
    found, gaps = run(begin_again(tmp_path))
    kept = [*range(12, 17), 30] if stopped == "before" else []
    assert found == [10, *kept, 41]
    assert missing_in(range(32 if kept else 12, 40), gaps) == []


@pytest.mark.parametrize("source", ["live only", "history", "history and journal"])
def test_a_late_record_of_a_lost_partition_is_not_published(tmp_path, source):
    """Neither by who has lost it, nor by the next capture in the same process."""
    is_replayable = source != "live only"
    name = "default" if is_replayable else "x"
    options = {"journal": source != "history"}

    def new_worker():
        if is_replayable:
            history = {key: [row(key)[1]] for key in (10, 41)}
            return WithHistory.with_wire(history=history)
        return LiveOnly.with_wire(live_shards=shards(default=["x", "y"]))

    def of_it(key, x=""):
        return row(key, x=x) if is_replayable else give(name, key, x)

    async def main():
        worker = new_worker()
        dataset = live_dataset(tmp_path, worker, **options)
        listener = await listen(dataset, 10, partitions=[name])
        worker.wire.send(of_it(10), progress(20))
        await until(lambda: is_through(dataset, 20, name))
        held, hub = await take_over(dataset, name), hub_of(dataset)
        other = None if is_replayable else await listen(dataset, partitions=["y"])
        worker.wire.send(of_it(15, "late"))
        assert (await fenced(listener)).holder == held["holder"]
        if other is not None:  # The late record does not stand in the way of others.
            worker.wire.send(give("y", 16, "late"))
            await until(lambda: hub.counts["revisions"] == 1)
            assert await stored(dataset, 10, 20, ["y"]) == [(16, 16, "late")]
            await leave(other)
        await until(lambda: not dataset._backend._runs)
        await dataset.close()

        worker = new_worker()
        dataset = live_dataset(tmp_path, worker, **options)
        listener = await listen(dataset, 21, partitions=[name])
        worker.wire.send(of_it(41), progress(45))
        await until(lambda: is_through(dataset, 45, name))
        assert (await role_of(dataset, name))["epoch"] == 3
        assert [key for key, *_ in await stored(dataset, 10, 45, [name])] == [10, 41]
        await leave(listener)
        await dataset.close()

    run(main())


HISTORY = {key: [row(key)[1]] for key in (10, 22, 23, 24, 30, 41)}


async def lose_what_has_a_history(tmp_path):
    worker = WithHistory.with_wire(history=HISTORY)
    dataset = live_dataset(tmp_path, worker)
    listener = await listen(dataset, 10)
    worker.wire.send(row(10), progress(20))
    await until(lambda: is_through(dataset, 20, "default"))
    await take_over(dataset, "default")
    worker.wire.send(row(22), row(23), row(24), progress(26), row(30))
    await fenced(listener)
    await until(lambda: not dataset._backend._runs)
    await dataset.close()


@pytest.mark.parametrize("has_crashed", [False, True])
def test_keys_whose_records_were_dropped_do_not_count_as_complete(tmp_path, has_crashed):
    """The history has these records, so nothing is a gap. Before the source says
    something new, the next capture knows nothing of these keys."""
    if has_crashed:
        crash_while_losing(tmp_path, lose_what_has_a_history)
    else:
        run(lose_what_has_a_history(tmp_path))

    async def main():
        worker = WithHistory.with_wire(history=HISTORY)
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        hub = hub_of(dataset)

        async def check():
            """Whatever is covered now has all of its records."""
            await hub._publish_now()
            for low, high in await covered(dataset):
                found = [key for key, *_ in await stored(dataset, low, high)]
                assert found == [key for key in HISTORY if low <= key <= high]

        await check()
        for step in (row(24), row(30), row(41)):  # The first ones once more.
            applied = hub._applied
            worker.wire.send(step)
            await until(lambda n=applied: hub._applied > n)
            await check()
        worker.wire.send(progress(45))
        await until(lambda: is_through(dataset, 45, "default"))
        await check()
        await leave(listener)
        await dataset.close()

    run(main())


@pytest.mark.parametrize("is_same", [False, True])
def test_a_history_gives_what_is_between_two_holders_when_it_is_asked_for(tmp_path, is_same):
    """Also to the process that had the partition before and still has its journal."""
    run(lose_what_has_a_history(tmp_path))

    async def main():
        worker = WithHistory.with_wire(history=HISTORY)
        journal = tmp_path / ("journal" if is_same else "elsewhere")
        backend = LocalBackend(live=LiveConfig(str(journal), linger=0.05))
        dataset = live_dataset(tmp_path, worker, backend=backend)
        listener = await listen(dataset)
        worker.wire.send(row(41), progress(45))
        await until(lambda: is_through(dataset, 45, "default"))
        assert await dataset.find_gaps(10, 45) == [(21, 40)]
        assert worker.wire.ranges == [(41, 41)]
        await dataset.ensure_data(10, 45)
        assert await dataset.find_gaps(10, 45) == []
        assert [key for key, *_ in await stored(dataset, 10, 45)] == [*HISTORY]
        assert await dataset.declared_gaps() == []
        await leave(listener)
        await dataset.close()

    run(main())


@pytest.mark.parametrize("order", [(0, 1), (1, 0)])
def test_only_one_of_two_that_have_not_published_yet_goes_on(tmp_path, order):
    """The table has one owner, who is the last one that has begun, whoever publishes
    first. Nothing of the other one gets into the table."""

    async def main():
        workers = [LiveOnly.with_wire(), LiveOnly.with_wire()]
        datasets, listeners = [], []
        for number, worker in enumerate(workers):
            config = LiveConfig(str(tmp_path / f"journal-{number}"), linger=0.05)
            dataset = live_dataset(tmp_path, worker, backend=LocalBackend(live=config))
            datasets.append(dataset)
            listeners.append(await listen(dataset))
            await until(lambda wire=worker.wire: wire.opened)
        for number in order:
            workers[number].wire.send(row(10 + number), progress(20 + number))
            if number == 0:
                await fenced(listeners[0])
            else:
                await until(lambda: is_through(datasets[1], 21, "default"))
        assert await covered(datasets[1]) == [(11, 21)]
        assert [key for key, *_ in await stored(datasets[1], 11, 21)] == [11]
        assert (await role_of(datasets[1], "default"))["epoch"] == 1
        await leave(listeners[1])

    run(main())


def test_a_lost_partition_is_not_claimed_again(tmp_path):
    """The only subscriber comes back for the other partitions, when the capture that had
    lost the role is over."""
    worker = LiveOnly.with_wire(live_shards=shards(**BOTH))

    async def main():
        dataset = live_dataset(tmp_path, worker)
        every = await listen(dataset)
        lease, held = await lose_x(dataset, worker.wire)
        await dataset.stop_live(lease)
        assert (await fenced(every)).role == "live/x"
        await until(lambda: not dataset._backend._runs)
        own = await listen(dataset, partitions=["y"])
        assert await role_of(dataset, "x") == held
        with pytest.raises(FencedError) as caught:
            await dataset.subscribe()
        assert (caught.value.role, caught.value.holder) == ("live/x", held["holder"])
        worker.wire.send(give("x", 40), give("y", 41), progress(45), shard="one")
        await until(lambda: is_through(dataset, 45, "y"))
        assert await covered(dataset, "x") == [(10, 11)]
        assert (await role_of(dataset, "y"))["epoch"] == 2
        assert await role_of(dataset, "x") == held
        await leave(own)

    run(main())


@pytest.mark.parametrize("moment", ["computing", "publishing"])
def test_two_fill_different_parts_of_a_gap_at_once(tmp_path, moment):
    """Each leaves the part of the other one open, as far as it knows."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(10), lambda context: context.report_gap(11, 19), progress(30))
        await until(lambda: is_through(dataset, 30, "default"))
        [gap] = await dataset.declared_gaps()
        assert (gap.from_key, gap.to_key) == (11, 19)
        current = run_of(dataset)

        async def fill_the_rest(_):
            found = [{"key": 12, "seq": 12, "x": ""}]
            rows = pa.RecordBatch.from_pylist(found, current._schema)
            await current._fill(replace(gap, to_key=14), rows, {})

        competitors = [fill_the_rest]
        look = current._earlier_fills

        async def look_later(snapshot):
            if competitors:
                await competitors.pop()(None)
            return await look(snapshot)

        if moment == "publishing":
            Racing(current, competitors.pop())
        else:
            current._earlier_fills = look_later
        await dataset.fill_gap(replace(gap, from_key=15), [row(17)])
        assert not competitors
        assert await dataset.declared_gaps() == []
        assert [key for key, *_ in await stored(dataset, 10, 30)] == [10, 12, 17]
        await leave(listener)

    run(main())
