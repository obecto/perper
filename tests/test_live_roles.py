"""Another process takes over some of the partitions that are captured here."""

import asyncio
import contextlib
import json
import logging
import shutil
import threading
import uuid
from concurrent.futures import ThreadPoolExecutor
from dataclasses import asdict, replace
from itertools import starmap

import pyarrow as pa
import pytest
from live_support import (
    END,
    LiveOnly,
    WithHistory,
    at,
    covered,
    fill_note,
    leave,
    leave_no_room,
    listen,
    live_dataset,
    outage,
    progress,
    row,
    shards,
    stored,
    tick,
    until,
    watch,
)

from test_live import crash, report_gap
from test_live_links import hub_of
from test_live_recovery import LEFT, as_earlier, journal_name, journals, two_of_one, without_news

from perper import LocalBackend
from perper.dataset.local import _RESTS, _Run, _take_rests
from perper.errors import FencedError, StorageError
from perper.live import Ended, Gap, LiveConfig, LiveRows, LiveShard, events
from perper.live.hub import (
    LiveHub,
    LiveRest,
    _Entry,
    _from_note,
    _Marks,
    _near_joined,
    _noted,
    _Shard,
    _Stop,
    _stops_in,
    _texts,
    _to_note,
    _to_short_note,
)
from perper.live.journal import Journal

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


class Unanswered(Racing):
    """Its next publication gets no answer, whether it is made or not. Somebody else does
    something before that is known."""

    def __init__(self, current, competitor, is_made):
        super().__init__(current, competitor, is_early=True)
        self._is_made = is_made

    async def publish(self, *args, **conditions):
        if self._competitor is None:
            return await self._publisher.publish(*args, **conditions)
        if self._is_made:
            await self._publisher.publish(*args, **conditions)
        await self._give_way(conditions)
        raise StorageError("there was no answer")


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


async def lose_an_open_key(tmp_path):
    """The last record that came for "x" is of a key that is not complete yet."""
    worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
    dataset = live_dataset(tmp_path, worker)
    lease = await dataset.start_live()
    worker.wire.send(give("x", 10), give("y", 11), progress(11), shard="one")
    for partition in "xy":
        await until(lambda p=partition: is_through(dataset, 11, p))
    await take_over(dataset, "x")
    worker.wire.send(give("x", 12), give("x", 31), shard="one")
    await until(lambda: is_through(dataset, 30, "y"))
    await dataset.stop_live(lease)
    await dataset.close()


async def capture(tmp_path, *steps, through, journal="journal"):
    """Captures both once more and returns the keys of the records of "x" and its gaps."""
    worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
    config = LiveConfig(str(tmp_path / journal), linger=0.05)
    dataset = live_dataset(tmp_path, worker, backend=LocalBackend(live=config))
    listener = await listen(dataset)
    worker.wire.send(*steps, shard="one")
    if END in steps:
        await listener.until(lambda l: l.of(Ended))
    for partition in "xy":
        await until(lambda p=partition: is_through(dataset, through, p))
    [(first, last)] = await covered(dataset, "x")
    found = [key for key, *_ in await stored(dataset, first, last, ["x"])]
    gaps = await gaps_of(dataset, "x")
    await leave(listener)
    await dataset.close()
    return found, gaps


@pytest.mark.parametrize("steps", [(END,), (progress(31), END), (progress(20), END)])
@pytest.mark.parametrize("has_crashed", [False, True])
def test_the_last_record_that_was_dropped_is_in_a_gap(tmp_path, steps, has_crashed):
    """Also if the source ends before it says anything of the last key."""
    if has_crashed:
        crash_while_losing(tmp_path, lose_an_open_key)
    else:
        run(lose_an_open_key(tmp_path))
    found, gaps = run(capture(tmp_path, *steps, through=31))
    assert found == [10]
    assert missing_in(range(12, 32), gaps) == []
    assert (min(low for low, _ in gaps), max(high for _, high in gaps)) == (12, 31)


def test_the_last_record_that_was_dropped_stays_open_until_something_comes(tmp_path):
    """What is known to be missing is declared at once, and its key by a later capture."""
    run(lose_an_open_key(tmp_path))
    assert run(capture(tmp_path, through=30)) == ([10], [(12, 30)])
    found, gaps = run(capture(tmp_path, give("x", 41), progress(45), through=45))
    assert (found, gaps) == ([10, 41], [(12, 30), (31, 40)])


def test_a_capture_without_the_lost_partition_changes_nothing_of_it(tmp_path):
    """The next one in the same process does not get it. The next process still has to
    declare what was dropped."""

    async def lose():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        lease, _ = await lose_x(dataset, worker.wire, 5)
        await dataset.stop_live(lease)
        await until(lambda: not dataset._backend._runs)
        own = await listen(dataset, partitions=["y"])
        worker.wire.send(give("x", 40), give("y", 41), progress(45), shard="one")
        await until(lambda: is_through(dataset, 45, "y"))
        await leave(own)
        await dataset.close()

    run(lose())
    found, gaps = run(capture(tmp_path, give("x", 60), progress(65), through=65))
    assert found == [10, 60]
    assert missing_in(range(12, 60), gaps) == []


@pytest.mark.parametrize("lose", [lose_an_open_key, lose_and_stop])
@pytest.mark.parametrize("key", [46, 50])
def test_only_what_nobody_has_published_is_declared(tmp_path, lose, key):
    """Another holder was further than what was dropped here."""
    run(lose(tmp_path))
    found, gaps = run(capture(tmp_path, give("x", 40), progress(45), through=45, journal="else"))
    assert found == [10, 40]
    steps = give("x", key), progress(55)
    found, later = run(capture(tmp_path, *steps, through=55))
    assert found == [10, 40, key]
    assert [gap for gap in later if gap not in gaps] == ([(46, key - 1)] if key > 46 else [])


@pytest.mark.parametrize("key", [20, 31])
@pytest.mark.parametrize("lose", [lose_an_open_key, lose_and_stop])
def test_a_partition_goes_on_after_the_source_repeats_what_it_said(tmp_path, lose, key):
    """That these keys are complete is no news, but it says nothing of what was dropped."""
    run(lose(tmp_path))
    steps = progress(key), progress(key), give("x", 50), give("y", 51), progress(55), END
    found, gaps = run(capture(tmp_path, *steps, through=55))
    assert found == [10, 50]
    assert missing_in(range(12, 32), gaps) == []


@pytest.mark.parametrize("is_over", [False, True])
def test_what_was_dropped_is_declared_also_if_a_clock_gives_the_keys(tmp_path, is_over):
    """After a step of the clock the keys of several records are not complete."""
    kinds = {"live_shards": shards(**BOTH)}
    options = {"clock_tolerance": 1e-6}  # 1000 keys

    def seen(partition, key, monotonic=None):
        return at(key, key, monotonic_ns=monotonic, partition=partition)

    async def lose():
        worker = LiveOnly.with_wire(**kinds)
        dataset = live_dataset(tmp_path, worker, **options)
        lease = await dataset.start_live()
        worker.wire.send(seen("x", 10_000), seen("y", 10_001), tick(12_000), shard="one")
        for partition in "xy":
            await until(lambda p=partition: is_through(dataset, 11_999, p))
        await take_over(dataset, "x")
        steps = seen("x", 14_000), seen("x", 24_600, 14_100), seen("x", 34_900, 14_200)
        worker.wire.send(*steps, shard="one")
        await until(lambda: is_through(dataset, 13_999, "y"))
        assert hub_of(dataset)._shards["one"].done.closed == 13_999
        await dataset.stop_live(lease)
        await dataset.close()

    async def main():
        worker = LiveOnly.with_wire(**kinds)
        dataset = live_dataset(tmp_path, worker, **options)
        lease = await dataset.start_live()
        steps = [END] if is_over else [seen("x", 50_000), tick(52_000)]
        worker.wire.send(*steps, shard="one")
        last = 34_900 if is_over else 51_999
        await until(lambda: is_through(dataset, last, "x"))
        [(first, _)] = await covered(dataset, "x")
        found = [key for key, *_ in await stored(dataset, first, last, ["x"])]
        assert found == [10_000] + [50_000] * (not is_over)
        gaps = await gaps_of(dataset, "x")
        assert missing_in(range(12_000, 34_901 if is_over else 50_000), gaps) == []
        await dataset.stop_live(lease)
        await dataset.close()

    run(lose())
    run(main())


TAKES_BACK = """
import asyncio, os, sys, pathlib
import test_live_roles
from perper.live import hub

name, is_after = sys.argv[2], sys.argv[3] == "after"
before = getattr(hub.LiveHub, name)

async def stopped(self, *args):
    found = None
    is_it = any(shard.dropped for shard in self._shards.values()) and self._attempts
    if is_after or not is_it:
        found = await before(self, *args)
    if is_it:
        os._exit(7)
    return found

setattr(hub.LiveHub, name, stopped)
path = pathlib.Path(sys.argv[1])
asyncio.run(test_live_roles.capture(path, test_live_roles.progress(35), through=35))
"""


@pytest.mark.parametrize("moment", ["before", "after"])
@pytest.mark.parametrize("lose", [lose_an_open_key, lose_and_stop])
def test_a_crash_while_a_partition_is_taken_back_leaves_no_silent_gap(tmp_path, lose, moment):
    """Right before or after the journal has what comes next. The gap is the same one then."""
    run(lose(tmp_path))
    for _ in range(4):
        crash(TAKES_BACK, tmp_path, "_accept", moment)
    found, gaps = run(capture(tmp_path, give("x", 41), progress(45), through=45))
    assert found == [10, 41]
    assert missing_in(range(12, 41), gaps) == []
    # The one that was left, what the crashes have lost, and what is missing before the last
    # record if that comes after the others are published. More crashes do not add any.
    assert len({*gaps}) == len(gaps) <= 3


def test_a_partition_can_be_lost_again_while_it_is_taken_back(tmp_path):
    """The gap was not published, so it is declared by whoever has the partition next."""

    async def lose_again():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        gate = asyncio.Event()

        class Late(Racing):
            async def claim(self, roles):
                await gate.wait()
                claims = await self._publisher.claim(roles)
                await take_over(dataset, "x")
                return claims

        lease = await dataset.start_live()
        Late(run_of(dataset), None)
        lost = await listen(dataset, partitions=["x"])
        gate.set()
        worker.wire.send(give("x", 33), give("y", 34), progress(35), shard="one")
        assert (await fenced(lost)).role == "live/x"
        await until(lambda: is_through(dataset, 35, "y"))
        assert await covered(dataset, "x") == [(10, 11)]
        assert await gaps_of(dataset, "x") == []
        await dataset.stop_live(lease)
        await dataset.close()

    run(lose_and_stop(tmp_path))
    run(lose_again())
    found, gaps = run(capture(tmp_path, give("x", 41), progress(45), through=45))
    assert found == [10, 41]
    assert missing_in(range(12, 41), gaps) == []


@pytest.mark.parametrize("has_crashed", [False, True])
@pytest.mark.parametrize("is_lost", [False, True])
def test_the_keys_of_the_gap_are_published_with_it(tmp_path, has_crashed, is_lost):
    """Nothing has to come for that, and it is still there if the partition is lost once
    more right then."""
    before = [(10, 11)]

    async def take_back():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker, latency=3600)
        found = []

        class Seen(Racing):
            async def publish(self, *args, **options):
                found.append((await covered(dataset, "x"), await gaps_of(dataset, "x")))
                result = await self._publisher.publish(*args, **options)
                found.append((await covered(dataset, "x"), await gaps_of(dataset, "x")))
                return result

        lease = await dataset.start_live()
        Seen(run_of(dataset), None)
        await hub_of(dataset)._ready.wait()
        await hub_of(dataset)._publish_now()
        for parts, gaps in found:
            [(_, last)] = parts
            assert gaps == ([] if parts == before else [(12, last)])
        assert found[0][0] == before and found[-1][0] == [(10, 31)]
        if is_lost:
            await take_over(dataset, "x")
        await dataset.stop_live(lease)
        await dataset.close()

    if has_crashed:
        crash_while_losing(tmp_path, lose_and_stop)
    else:
        run(lose_and_stop(tmp_path))
    run(take_back())
    found, gaps = run(capture(tmp_path, give("x", 41), progress(45), through=45))
    assert found == [10, 41]
    assert missing_in(range(12, 41), gaps) == []


ENDS_EARLY = """
import asyncio, os, sys, pathlib
from live_support import *
from test_live_links import hub_of
from test_live_roles import *

moment, note = sys.argv[2], LiveHub._note_stops

async def stopped(self):
    is_it = not self._are_stops_noted
    if is_it and moment == "before":
        os._exit(7)
    await note(self)
    if is_it and moment == "after":
        os._exit(7)

async def main():
    LiveHub._note_stops = stopped
    worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
    dataset = live_dataset(pathlib.Path(sys.argv[1]), worker, latency=3600)
    await dataset.start_live()
    hub = hub_of(dataset)
    await hub._ready.wait()
    applied = hub._applied
    worker.wire.send(progress(31), shard="one")
    await until(lambda: hub._applied > applied)
    os._exit(7)

asyncio.run(main())
"""


@pytest.mark.parametrize("moment", ["before", "after", "later"])
@pytest.mark.parametrize("through", [20, 45])
def test_what_somebody_else_has_filled_is_not_declared_after_a_crash(tmp_path, through, moment):
    """The capture that was about to declare it has published nothing, whether its journal
    knows of the gap or not."""
    run(lose_and_stop(tmp_path))
    crash(ENDS_EARLY, tmp_path, moment)
    steps = give("x", 12), progress(through)
    assert run(capture(tmp_path, *steps, through=through, journal="else")) == ([10, 12], [])
    found, gaps = run(capture(tmp_path, give("x", 60), progress(65), through=65))
    assert found == [10, 12, 60]
    assert missing_in(range(12, 60), gaps) == [*range(12, through + 1)]
    assert missing_in(range(through + 1, 60), gaps) == []


def write_journal(path, state, *entries):
    journal, _ = Journal.open(path, 1 << 30)
    journal.append([(entry.number, entry.encode()) for entry in entries], state)
    journal.close()


def as_from_earlier(path):
    """Writes a journal again as an earlier release would have."""
    journal, found = Journal.open(path, 1 << 30)
    journal.close()
    shutil.rmtree(path)
    journal, _ = Journal.open(path, 1 << 30)
    journal.append(*without_news(found.records, found.state))
    journal.close()


def take_journal(path):
    """Removes a journal and returns the state in it, up to its last entry."""
    journal, found = Journal.open(path, 1 << 30)
    journal.close()
    shutil.rmtree(path)
    state = {**found.state, "facts": {}}
    for number, content in found.records:
        entry = _Entry.decode(number, content)
        state["shards"][entry.shard] = asdict(entry.marks)
        state["applied"] = number + 1
    return state


@pytest.mark.parametrize(
    "keys, reason, complete, declared",
    [
        ((20, 22), "source", 15, []),
        ((28, 33), "source", 15, [(31, 33)]),
        # What was complete by then is published without saying it. Nobody else may know.
        ((12, 13), "source", 15, [(12, 13)]),
        ((14, 22), "source", 15, [(14, 15)]),
        # Somebody else had published these keys before the gap came.
        ((20, 22), "source", 30, [(20, 22)]),
        # There was no room for a record: a new one, or one that came late.
        ((20, 20), "overflow", 15, []),
        ((12, 12), "overflow", 15, [(12, 12)]),
        # Earlier releases did not note it, so nothing is left out.
        ((20, 22), "source", None, [(20, 22)]),
        ((28, 33), "source", None, [(28, 33)]),
        ((12, 13), "source", None, [(12, 13)]),
    ],
)
@pytest.mark.parametrize("place", ["record", "state", "note", "short note"])
def test_a_gap_in_the_journal_and_what_somebody_else_has_published(
    tmp_path, keys, reason, complete, declared, place
):
    """This process had published up to 15 when it lost the partition, and the other one up
    to 30 since. What is after that is still missing."""
    steps = give("x", 10), give("y", 10), progress(15)
    assert run(capture(tmp_path, *steps, through=15)) == ([10], [])
    steps = [give(name, key) for key in (16, 25) for name in "xy"]
    found = run(capture(tmp_path, *steps, progress(30), through=30, journal="else"))
    assert found == ([10, 16, 25], [])

    [path] = journals(tmp_path)
    state = take_journal(path)
    assert state["shards"]["one"]["closed"] == 15
    # The capture can end before the journal says what was published last.
    state["lanes"] = {"x": 15, "y": 15}
    marks, number = _Marks(**state["shards"]["one"]), state["applied"]
    gap = _Entry("gap", "one", marks, "x", keys=keys, reason=reason, note="0", number=number)
    if complete is not None:
        gap.complete = complete
    if place == "state":
        fact = events.Gap("x", "one", *keys, ("A",), reason, 0)
        state["facts"] = {fact.own_name: fact.to_fact()}
        if complete is None:  # An earlier release has at least noted what was published.
            declared = {12: [(12, 13)], 20: [], 28: [(31, 33)]}[keys[0]]
        state["complete"] = {fact.own_name: complete}
        if complete is None:
            del state["complete"]
        write_journal(path, state)
    elif place == "record":
        write_journal(path, state, gap)
        if complete is None:
            as_from_earlier(path)
    else:
        write_journal(path, state)
        note = json.loads(_to_note([gap]) if place == "note" else _to_short_note([gap], [], []))
        if complete is None and place == "note":
            del note[0][1]["complete"]
        elif complete is None:
            note[0][3].pop()  # It is after the marks.
        journal, _ = Journal.open(path, 1 << 30, 4096)
        journal.note(json.dumps(note).encode())
        journal.close()

    steps = give("x", 31), give("y", 31), progress(45)
    found, gaps = run(capture(tmp_path, *steps, through=45))
    assert found == [10, 16, 25, 31]
    # With an earlier journal it can be declared in two parts.
    joined = [(gaps[0][0], gaps[-1][1])] if gaps else []
    assert joined == declared
    assert missing_in(range(joined[0][0], joined[0][1] + 1) if joined else [], gaps) == []


def test_what_was_complete_and_not_published_is_left_to_who_comes_next(tmp_path):
    """The process ended before it published the keys that were complete when the gap came.
    The next one publishes some of them, and somebody else the others with their records."""
    steps = give("x", 10), give("y", 10), progress(15)
    assert run(capture(tmp_path, *steps, through=15)) == ([10], [])
    [path] = journals(tmp_path)
    gap = events.Gap("x", "one", 12, 18, ("ONE",), "source", 0)
    write_journal(path, {**take_journal(path), **_noted({gap.own_name: (17, gap.to_fact())})})
    steps = give("y", 16, "x" * 10_000), progress(16)  # The journal begins a segment.
    assert run(capture(tmp_path, *steps, through=16)) == ([10], [(12, 16)])
    steps = give("x", 17), give("y", 17), progress(30)
    found = run(capture(tmp_path, *steps, through=30, journal="else"))
    assert found == ([10, 17], [(12, 16)])
    found, gaps = run(capture(tmp_path, give("x", 31), progress(45), through=45))
    assert (found, missing_in(range(12, 31), gaps)) == ([10, 17, 31], [*range(17, 31)])


async def capture_both(tmp_path, key, through):
    """Two shards give one partition. Returns its gaps."""
    worker = LiveOnly.with_wire(live_shards=two_of_one())
    dataset = live_dataset(tmp_path, worker)
    listener = await listen(dataset)
    for number, name in enumerate("ab"):
        worker.wire.send(row(key, 1000 * number + key), progress(through), shard=name)
    await until(lambda: is_through(dataset, through, "default"))
    gaps = await gaps_of(dataset, "default")
    await leave(listener)
    await dataset.close()
    return gaps


def write_journals(tmp_path, *lefts, lost=False):
    """Instead of the only journal one for each capture, which has left what its shards
    had: their first key, and up to where they were complete."""
    [path] = journals(tmp_path)
    state = take_journal(path)
    for order, (published, marks) in zip(("ab", "ba"), lefts, strict=False):
        shards = {name: asdict(marks) for name in order}  # As its name says.
        path = path.with_name(journal_name(tmp_path, order))
        # One without any record has nothing to say beside another one.
        last = _Entry("close", "a", marks, number=state["applied"])
        write_journal(path, {**state, "shards": shards, "lanes": {"default": published}}, last)
        if lost:
            journal, _ = Journal.open(path, 1 << 30, 4096)
            stops = [_Stop(last.number + 1, name, "default", None) for name in "ab"]
            journal.note(_to_note([], stops))
            journal.close()


@pytest.mark.parametrize("captures", [1, 2])
def test_who_had_published_before_lacks_nothing_before_its_first_record(tmp_path, captures):
    """The source had said that there is nothing before its first record, and then the
    partition was lost. So that is no gap, whatever somebody else has published since."""
    assert run(capture_both(tmp_path, 10, through=30)) == []
    left = 15, _Marks(first=41, highest=41, closed=40)
    write_journals(tmp_path, *[left] * captures, lost=True)
    gaps = run(capture_both(tmp_path, 45, through=50))
    assert missing_in(range(31, 41), gaps) == [*range(31, 41)]


def test_what_no_capture_has_heard_is_declared_though_it_is_published(tmp_path):
    """Two captures did not know of each other, and the table has the keys between them
    without a word."""
    assert run(capture_both(tmp_path, 10, through=30)) == []
    lefts = [(15, _Marks(first=10, highest=15, closed=15))]
    lefts += [(30, _Marks(first=21, highest=30, closed=30))]
    write_journals(tmp_path, *lefts)
    assert missing_in(range(16, 21), run(capture_both(tmp_path, 31, through=45))) == []


def test_a_gap_that_goes_on_is_a_new_one_if_its_keys_were_complete(tmp_path):
    """The table can have those of one without it, and those of the other only with it."""

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(one=["x"]))
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(give("x", 10), progress(20), shard="one")
        await until(lambda: is_through(dataset, 20, "x"))
        hub, gap = hub_of(dataset), events.Gap("x", "one", 13, 16, ("ONE",), "source", 0)
        hub._facts = {gap.own_name: (11, gap.to_fact())}
        hub._losses.declare(gap)
        worker.wire.send(lambda context: context.report_gap(17, 18), shard="one")
        await until(lambda: hub.counts["gaps"])
        later = replace(gap, from_key=17, to_key=18)
        assert hub._facts == {
            gap.own_name: (11, gap.to_fact()),
            later.own_name: (20, later.to_fact()),
        }
        await leave(listener)
        await dataset.close()

    run(main())


def test_a_gap_that_goes_on_is_not_replaced_by_the_shorter_one_in_the_journal(tmp_path):
    """There was no room for the rest of it, so only the next capture of the process knows of
    that. The journal still has the part before."""
    layout = {"a": ["x", "y"], "b": ["x"]}

    async def begin():
        worker = LiveOnly.with_wire(live_shards=shards(**layout))
        dataset = live_dataset(tmp_path, worker)
        return dataset, worker.wire, await listen(dataset)

    async def main():
        dataset, wire, listener = await begin()
        wire.send(give("x", 10), give("y", 10), progress(11), shard="a")
        wire.send(progress(11), shard="b")
        for partition in "xy":
            await until(lambda p=partition: is_through(dataset, 11, p))
        hub = hub_of(dataset)
        wire.send(lambda context: context.report_gap(13, 15), shard="a")
        # The journal begins a segment, and then only its state knows of the gap.
        wire.send(give("y", 16, "x" * 10_000), progress(23), shard="a")
        await until(lambda: is_through(dataset, 23, "y"))
        await until(lambda: not hub._is_cycling)
        with outage(tmp_path / "data"):
            leave_no_room(hub)
            wire.send(lambda context: context.report_gap(16, 20), shard="a")
            await until(lambda: hub.counts["publication_failures"])
            await leave(listener)
            await until(lambda: hub._closed.is_set())
        await dataset.close()
        [path] = journals(tmp_path)
        journal, found = Journal.open(path, 1 << 30)
        journal.close()
        [gap] = events.gaps_among(found.state["facts"]).values()
        assert (gap.from_key, gap.to_key) == (13, 15)

        dataset, wire, listener = await begin()
        for name in layout:
            wire.send(progress(25), shard=name)
        await until(lambda: is_through(dataset, 25, "x"))
        found = [g for g in await dataset.declared_gaps() if (g.partition, g.shard) == ("x", "a")]
        assert [(g.reason, g.from_key, g.to_key) for g in found if g.reason == "source"] == [
            ("source", 13, 20)
        ]
        await leave(listener)
        await dataset.close()

    run(main())


LEFT_WITHOUT_ROOM = """
import os, pathlib, sys
from test_live_roles import *

run(leave_without_room(pathlib.Path(sys.argv[1]), *sys.argv[2:], ends=lambda: os._exit(7)))
"""


async def leave_without_room(tmp_path, room, then, ends):
    """A gap of published keys has no room in the journal and its note when its capture ends.
    The same keys were lost before, and that is filled. The next capture in the same process
    publishes nothing."""

    async def begin():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        lease = await dataset.start_live()
        return dataset, worker.wire, lease, hub_of(dataset)

    dataset, wire, lease, hub = await begin()
    wire.send(give("x", 10), give("y", 10), progress(15), shard="one")
    for partition in "xy":
        await until(lambda p=partition: is_through(dataset, 15, p))
    wire.send(lambda context: context.report_gap(13, 14), shard="one")
    for partition in "xy":
        await until(lambda p=partition: gaps_of(dataset, p))
    for gap in await dataset.declared_gaps():
        await dataset.fill_gap(gap, [row(13)])
    # As long as the journal needs this one, its first state counts, which lacks the gap.
    wire.send(give("y", 16), shard="one")
    await until(lambda: hub._lanes["y"].held and not hub._is_cycling)
    with outage(tmp_path / "data"):
        refused = leave_no_room(hub)
        wire.send(lambda context: context.report_gap(13, 14), shard="one")
        await until(lambda: refused)
        await dataset.stop_live(lease)
        await until(lambda: hub._closed.is_set())
    await dataset.close()

    write_note, is_full = LiveHub._write_note, [room == "later"]

    async def write(self, *args):
        return not is_full[0] and await write_note(self, *args)

    LiveHub._write_note = write  # It can be full of others when the next capture begins.
    dataset, wire, _, hub = await begin()

    later = {"at the end": [], "at once": [20], "later": [20, 24]}[room]

    async def has_heard(number):
        await until(lambda: len(hub._lanes["y"].held) == 1 + number and is_idle())

    async def end(_):
        if later:
            await has_heard(len(later))
        if then == "lost":
            await take_over(dataset, "x")
        else:
            ends()

    Racing(run_of(dataset), end, is_early=True)
    is_idle = watch(hub)
    await hub._ready.wait()
    assert hub._facts
    is_full[0] = False
    for number, key in enumerate(later, 1):
        wire.send(give("y", key), shard="one")
        await has_heard(number)
    # Before it is noted that the partition is lost, this is a crash like any other.
    await until(lambda: hub._lanes["x"].begun and hub._are_stops_noted)
    ends()


@pytest.mark.parametrize("room", ["at the end", "at once", "later"])
@pytest.mark.parametrize("then", ["crash", "lost"])
def test_a_gap_without_room_is_noted_by_the_next_capture(tmp_path, room, then):
    """Until then only the process knows of it, which can crash or lose the partition. There
    is room as soon as that capture begins, and it hears nothing more or something. Or there
    is only once it has heard something."""
    crash(LEFT_WITHOUT_ROOM, tmp_path, room, then)
    found, gaps = run(capture(tmp_path, progress(30), through=30))
    assert found == [10, 13]
    missing = {13, 14, *range(16, 31)}
    if (room, then) == ("later", "crash"):
        missing -= {*range(20, 24)}  # The journal also has the next record after the gap.
    assert {key for first, last in gaps for key in range(first, last + 1)} == missing


OPEN = events.Gap("x", "one", 13, 30, ("ONE",), "source", 0)


@contextlib.asynccontextmanager
async def only_known_here(tmp_path, *gaps):
    """A capture that alone knows gaps of keys that are not complete yet, and the gaps that
    its note has had since then."""
    worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
    dataset = live_dataset(tmp_path, worker)
    listener = await listen(dataset)
    worker.wire.send(give("x", 10), progress(11), shard="one")
    await until(lambda: is_through(dataset, 11, "x"))
    hub, had = hub_of(dataset), set()
    note = hub._journal.note

    def watched(content):
        had.update(entry.keys for entry in _from_note(content) if entry.kind == "gap")
        note(content)

    hub._journal.note = watched
    hub._facts |= {gap.own_name: (11, gap.to_fact()) for gap in gaps}
    hub._left_facts = frozenset(hub._facts)
    yield hub, had
    await leave(listener)
    await dataset.close()


@pytest.mark.parametrize(
    "moment, what, noted",
    [
        ("before", "filled", {(15, 30)}),
        ("before", "published", set()),
        ("while", "filled", {(13, 30)}),
        ("while", "published", {(13, 30)}),
    ],
)
def test_a_gap_that_changes_while_it_is_noted_is_noted_once(tmp_path, moment, what, noted):
    """Its first keys are filled, or all of it is published, before the note can be written
    or while it is. The note gets nothing that is not missing any more, and no part twice."""

    async def main():
        async with only_known_here(tmp_path, OPEN) as (hub, had):
            write_note = hub._write_note

            def change():
                if what == "filled":
                    hub.hint("x", 1, [replace(OPEN, to_key=14)])
                else:
                    hub._drop_facts({OPEN.own_name: OPEN.to_fact()})

            async def write(*args):
                is_written = await write_note(*args)
                hub._write_note = write_note
                change()
                return is_written

            if moment == "while":
                hub._write_note = write
            async with hub._writing:
                noting = asyncio.create_task(hub._note_left())
                await asyncio.sleep(0)
                if moment == "before":
                    change()
            await noting
            assert hub._rest().facts == {}
            await hub._note_left()
            assert had == noted

    run(main())


@pytest.mark.parametrize("through", [16, 14], ids=["all of it", "its first keys"])
def test_of_two_gaps_one_is_published_while_the_other_one_is_noted(tmp_path, through):
    """It is not noted then, or only what is left of it, which has another name."""

    async def main():
        gaps = {key: replace(OPEN, from_key=key, to_key=key + 3) for key in (13, 23)}
        async with only_known_here(tmp_path, *gaps.values()) as (hub, had):
            write_note = hub._write_note

            async def write(noted, owed):
                hub._write_note = write_note
                is_written = await write_note(noted, owed)
                [other] = {*gaps} - {noted[-1].keys[0]}
                part = replace(gaps[other], to_key=other + through - 13)
                hub._drop_facts({part.own_name: part.to_fact()})
                left.update({(other + 2, other + 3)} if through == 14 else ())
                return is_written

            hub._write_note, left = write, set()
            await hub._note_left()
            assert len(had) == 1 + len(left)
            assert left <= had
            assert hub._rest().facts == {}

    run(main())


def test_a_shorter_gap_is_noted_too_if_more_of_its_keys_are_complete(tmp_path):
    """Once somebody else has had the partition, a gap in the note is one of complete keys
    only. So the longer gap does not stand for the shorter one."""

    async def main():
        gaps = {11: OPEN, 16: replace(OPEN, from_key=15, to_key=20)}
        async with only_known_here(tmp_path, *gaps.values()) as (hub, _):
            hub._facts |= {gap.own_name: (key, gap.to_fact()) for key, gap in gaps.items()}
            left_gaps = hub._left_gaps
            hub._left_gaps = lambda: dict(sorted(left_gaps().items(), key=lambda each: each[1][0]))
            await hub._note_left()
            noted = [(entry.complete, entry.keys) for entry in _from_note(hub._journal._note)]
            assert noted == [(11, (13, 30)), (16, (15, 20))]
            assert hub._rest().facts == {}

    run(main())


def test_every_gap_is_noted_by_a_capture_that_has_lost_another_partition(tmp_path):
    """The next one in the process has to note the gaps, and knows from the one before that
    somebody else has the other partition."""
    gaps = [replace(OPEN, from_key=key, to_key=key) for key in (13, 15, 17)]

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        lease = await dataset.start_live()
        worker.wire.send(give("x", 10), progress(11), shard="one")
        await until(lambda: is_through(dataset, 11, "x"))
        await take_over(dataset, "y")
        worker.wire.send(give("y", 12), progress(12), shard="one")
        hub = hub_of(dataset)
        await until(lambda: hub._lanes["y"].lost is not None)
        await dataset.stop_live(lease)
        await hub._closed.wait()
        table = (dataset.storage.location, dataset.stream_id)
        facts = {gap.own_name: (11, gap.to_fact()) for gap in gaps}
        _RESTS[table, uuid.uuid4()] = LiveRest(facts=facts)
        lease = await dataset.start_live()
        hub = hub_of(dataset)
        await hub._ready.wait()
        assert hub._failure is None
        assert hub._lanes["y"].lost is not None
        noted = [entry.keys for entry in _from_note(hub._journal._note) if entry.kind == "gap"]
        assert sorted(noted) == [(13, 13), (15, 15), (17, 17)]
        assert hub._rest().facts == {}
        await dataset.stop_live(lease)
        await dataset.close()

    run(main())


@pytest.mark.parametrize("fails", ["the first", "the second"])
def test_a_capture_that_cannot_begin_leaves_what_it_has_not_noted(tmp_path, monkeypatch, fails):
    """Of two gaps it gets no answer for the first, and nobody knows whether that is noted, or
    it cannot note the second. The next one in the process notes the rest."""
    assert run(capture(tmp_path, give("x", 10), progress(11), through=11)) == ([10], [])
    gaps = [replace(OPEN, from_key=key, to_key=key) for key in (13, 15)]
    write_note, tries = LiveHub._write_note, []

    async def write(self, noted, owed):
        tries.append([entry.keys for entry in noted])
        if fails == "the second" and len(tries) == 2:
            raise StorageError("the disk is full")
        is_written = await write_note(self, noted, owed)
        if fails == "the first" and len(tries) == 1:
            raise StorageError("there was no answer")
        return is_written

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        table = (dataset.storage.location, dataset.stream_id)
        facts = {gap.own_name: (11, gap.to_fact()) for gap in gaps}
        _RESTS[table, uuid.uuid4()] = LiveRest(facts=facts)
        monkeypatch.setattr(LiveHub, "_write_note", write)
        with pytest.raises(StorageError):
            await listen(dataset)
        listener = await listen(dataset)
        hub = hub_of(dataset)
        noted = [entry.keys for entry in _from_note(hub._journal._note)]
        twice = noted[:1] if fails == "the first" else []
        assert sorted(noted) == sorted([(13, 13), (15, 15), *twice])
        assert hub._rest().facts == {}
        worker.wire.send(progress(20), shard="one")
        await until(lambda: is_through(dataset, 20, "x"))
        found = [gap for gap in await dataset.declared_gaps() if gap.reason == "source"]
        assert sorted((gap.from_key, gap.to_key) for gap in found) == [(13, 13), (15, 15)]
        await leave(listener)
        await dataset.close()

    run(main())


@pytest.mark.parametrize(
    "other",
    [{"partition": "z"}, {"shard": "two"}, {"symbols": ("ONE", "TWO")}],
    ids=lambda other: next(iter(other)),
)
def test_a_gap_that_the_journal_cannot_keep_stays_in_the_process(tmp_path, other):
    """This capture does not have its partition, its shard or all of its symbols."""

    async def main():
        gap = replace(OPEN, **other)
        async with only_known_here(tmp_path, gap) as (hub, had):
            await hub._note_left()
            assert had == set()
            assert hub._rest().facts == {gap.own_name: (11, gap.to_fact())}
            hub._facts = {}

    run(main())


def test_a_gap_of_fewer_symbols_than_the_shard_has_now_is_noted(tmp_path):
    """After a crash it is one of all of them, which is more than what is missing."""

    async def main():
        gap = replace(OPEN, symbols=("ONE",))
        async with only_known_here(tmp_path, gap) as (hub, had):
            shard = hub._shards["one"]
            shard.spec = replace(shard.spec, symbols=("ONE", "TWO"))
            await hub._note_left()
            assert had == {(13, 30)}
            assert hub._rest().facts == {}

    run(main())


def rests_of(dataset):
    table = (dataset.storage.location, dataset.stream_id)
    return [rest for (owner, _), rest in _RESTS.items() if owner == table]


async def has_key(dataset, key):
    return bool(await stored(dataset, key, key))


async def finish(dataset, listener):
    """Ends a capture, and waits until it has left what it did not publish."""
    await leave(listener)
    await until(lambda: not dataset._backend._runs)
    await dataset.close()


@pytest.mark.parametrize("what", ["a gap", "a conflict", "keys to read again"])
def test_what_is_left_of_another_partition_waits_for_its_capture(tmp_path, what):
    """A capture of only one partition does not have the role of the other one, so it does not
    touch what that one still has to do. The next capture with that partition does it."""
    gap = replace(OPEN, partition="default", shard="two", symbols=("TWO",))
    conflict = "conflict/default/10"
    rest = {
        "a gap": LiveRest(facts={gap.own_name: (11, gap.to_fact())}),
        "a conflict": LiveRest(facts={conflict: (11, "{}")}),
        "keys to read again": LiveRest(spans=(("default", 15, 15),)),
    }[what]

    async def capture_one(name, shard):
        members = {"live_shards": shards(**{shard: [name]})}
        if name == "default" and what == "keys to read again":  # A history has no other one.
            worker = WithHistory.with_wire(history={15: [row(15)[1]]}, **members)
        else:
            worker = LiveOnly.with_wire(**members)
        dataset = live_dataset(tmp_path, worker)
        if name == "x":
            _RESTS[(dataset.storage.location, dataset.stream_id), uuid.uuid4()] = rest
        listener = await listen(dataset)
        worker.wire.send(give(name, 10), progress(20), shard=shard)
        await until(lambda: is_through(dataset, 20, name))
        if name == "default" and what == "keys to read again":
            await until(lambda: has_key(dataset, 15))
        facts = (await dataset._snapshot(pins=False)).facts
        found = await gaps_of(dataset, "default"), conflict in facts
        keys = [key for key, *_ in await stored(dataset, 10, 20, [name])]
        await finish(dataset, listener)
        return *found, sorted(keys), rests_of(dataset)

    async def main():
        assert await capture_one("x", "one") == ([], False, [10], [rest])
        gaps, has_conflict, keys, left = await capture_one("default", "two")
        assert gaps == ([(13, 20)] if what == "a gap" else [])
        assert has_conflict == (what == "a conflict")
        assert keys == ([10, 15] if what == "keys to read again" else [10])
        # Only the keys of the gap that are not complete yet still wait, in the journal.
        assert left == []

    run(main())


def test_what_waits_is_kept_while_nobody_has_published_yet(tmp_path):
    """Until then the columns are not known, and the first attempt of each capture has the
    same name."""

    def capture(name, shard):
        members = {"live_shards": shards(**{shard: [name]}), "schema": None}
        worker = LiveOnly.with_wire(**members)
        return live_dataset(tmp_path, worker), worker.wire

    async def main():
        dataset, wire = capture("y", "two")
        listener, hub = await listen(dataset), hub_of(dataset)
        names = [*hub._attempts.values()]
        refused = leave_no_room(hub)
        wire.send(report_gap(13, 14), shard="two")
        await until(lambda: refused)
        await finish(dataset, listener)
        [rest] = rests_of(dataset)
        assert [gap.partition for gap in events.gaps_among(_texts(rest.facts)).values()] == ["y"]

        dataset, _ = capture("x", "one")
        listener = await listen(dataset)
        assert [*hub_of(dataset)._attempts.values()] == names
        await finish(dataset, listener)
        assert rests_of(dataset) == [rest]

        dataset, wire = capture("y", "two")
        listener = await listen(dataset)
        wire.send(give("y", 20), progress(25), shard="two")
        await until(lambda: is_through(dataset, 25, "y"))
        assert await gaps_of(dataset, "y") == [(13, 14)]
        await finish(dataset, listener)
        assert rests_of(dataset) == []

    run(main())


def conflicts(*partitions):
    return LiveRest(facts={f"conflict/{name}/10": (11, "{}") for name in partitions})


@pytest.fixture
def table():
    """A table of which nobody has left anything."""
    yield (found := uuid.uuid4())
    for key in [key for key in _RESTS if key[0] == found]:
        del _RESTS[key]


def left_of(table):
    return {name: rest for (owner, name), rest in _RESTS.items() if owner == table}


def test_two_captures_at_once_do_not_take_the_same(table, monkeypatch):
    """Their backends are in different threads. The second one begins while the first one looks
    at what is there."""
    _RESTS[table, "before"] = conflicts("x", "y", "z")
    divided, begun, ended = LiveRest.divided, threading.Event(), threading.Event()

    def divide(self, partitions):
        found = divided(self, partitions)
        if "x" in partitions:
            begun.set()
            ended.wait(0.2)  # In vain, if it has to wait for this one.
        return found

    monkeypatch.setattr(LiveRest, "divided", divide)
    with ThreadPoolExecutor() as threads:
        first = threads.submit(_take_rests, (table, "first"), {"x"})
        assert begun.wait(20)
        second = threads.submit(_take_rests, (table, "second"), {"y"})
        second.add_done_callback(lambda _: ended.set())
        assert (first.result(), second.result()) == (conflicts("x"), conflicts("y"))
    own = {"first": conflicts("x"), "second": conflicts("y")}
    assert left_of(table) == {"before": conflicts("z"), **own}


def test_nothing_changes_if_what_is_left_cannot_be_read(table):
    _RESTS[table, "before"] = conflicts("x", "y")
    _RESTS[table, "broken"] = LiveRest(facts={"gap2/x/one/source/13/0": (11, "{")})
    before = left_of(table)
    with pytest.raises(ValueError):
        _take_rests((table, "next"), {"x"})
    assert left_of(table) == before


def test_what_is_taken_from_a_capture_that_ends_does_not_come_back(tmp_path, monkeypatch):
    """Another one begins while the last keys to read again are looked up."""
    still_owed = _Run._still_owed

    async def main():
        worker = WithHistory.with_wire(history={})
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(10), progress(20))
        await until(lambda: is_through(dataset, 20, "default"))
        current, hub = run_of(dataset), hub_of(dataset)
        [attempt] = hub._attempts.values()
        rest = LiveRest(spans=(("default", 15, 15),))
        following = current._rest_key("the next one")

        async def look_up(self, spans):
            assert _take_rests(following, {"default"}) == rest
            return await still_owed(self, spans)

        monkeypatch.setattr(_Run, "_still_owed", look_up)
        assert await current.leave_rest(attempt, rest, True) == LiveRest()
        assert rests_of(dataset) == [rest]
        del _RESTS[following]
        monkeypatch.undo()
        assert await current.leave_rest(attempt, rest, True) == rest
        await current.leave_rest(attempt, LiveRest())
        await finish(dataset, listener)

    run(main())


def test_keys_of_another_partition_that_the_journal_has_wait_for_it(tmp_path):
    """They have to be read again, for which there has to be a capture of the partition."""
    history = {}

    async def look(name, through):
        members = {"live_shards": shards(one=[name])}
        if name == "default":
            worker = WithHistory.with_wire(history=history, **members)
        else:
            worker = LiveOnly.with_wire(**members)
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(give(name, through - 10), progress(through), shard="one")
        await until(lambda: is_through(dataset, through, name))
        if history and name == "default":
            await until(lambda: has_key(dataset, 15))
        keys = [key for key, *_ in await stored(dataset, 10, 20, ["default"])]
        await finish(dataset, listener)
        return sorted(keys)

    assert run(look("default", 20)) == [10]
    [path] = journals(tmp_path)
    journal, content = Journal.open(path, 1 << 30, 4_096)
    owed = _Entry("owed", "one", _Marks(), "default", keys=(15, 15))
    journal.note(_to_note([owed], _stops_in(content.note)))
    journal.close()
    history[15] = [row(15)[1]]
    assert run(look("x", 30)) == [10]
    assert run(look("default", 40)) == [10, 15]


def test_what_the_journal_has_of_another_partition_waits_for_it(tmp_path):
    """Its shard had two partitions, and now it has one."""
    steps = give("x", 10), give("y", 10), progress(11)
    assert run(capture(tmp_path, *steps, through=11)) == ([10], [])
    [path] = journals(tmp_path)
    gap, conflict = replace(OPEN, partition="y"), "conflict/y/10"
    waiting = {gap.own_name: (11, gap.to_fact()), conflict: (11, "{}")}
    write_journal(path, {**take_journal(path), **_noted(waiting)})

    async def look(*partitions):
        worker = LiveOnly.with_wire(live_shards=shards(one=partitions))
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(give("x", 20), progress(30), shard="one")
        for partition in partitions:
            await until(lambda p=partition: is_through(dataset, 30, p))
        facts = (await dataset._snapshot(pins=False)).facts
        found = await gaps_of(dataset, "y"), conflict in facts
        await leave(listener)
        await dataset.close()
        return found

    assert run(look("x")) == ([], False)
    assert run(look("x", "y")) == ([(13, 30)], True)


@pytest.mark.parametrize("places", ["process and journal", "two captures"])
@pytest.mark.parametrize(
    "older, newer, declared",
    [
        # Of each, only what is after the keys that somebody else has published.
        (((28, 40), 15), ((28, 33), 15), [(31, 40)]),
        (((28, 33), 15), ((28, 40), 15), [(31, 40)]),
        # One of them was reported when the keys were published, and the other one before.
        # That somebody else has the records of the longer one is not forgotten.
        (((20, 25), 15), ((20, 22), 30), [(20, 22)]),
        (((20, 22), 30), ((20, 25), 15), [(20, 22)]),
        (((20, 40), 15), ((20, 22), 30), [(20, 22), (31, 40)]),
        # The first keys of one are published since, so both begin with the same one.
        (((28, 40), 15), ((31, 33), 15), [(31, 40)]),
        (((31, 33), 15), ((28, 40), 15), [(31, 40)]),
    ],
)
def test_two_parts_of_one_gap_do_not_replace_each_other(
    tmp_path, older, newer, declared, places
):
    """This process had published up to 15 when it lost the partition, and the other one up
    to 30 since. What it knew is in two places."""
    steps = give("x", 10), give("y", 10), progress(15)
    assert run(capture(tmp_path, *steps, through=15)) == ([10], [])
    steps = [give(name, key) for key in (16, 27) for name in "xy"]
    found = run(capture(tmp_path, *steps, progress(30), through=30, journal="else"))
    assert found == ([10, 16, 27], [])

    [path] = journals(tmp_path)
    state = {**take_journal(path), "lanes": {"x": 15, "y": 15}}
    parts = []
    for keys, complete in (older, newer):
        gap = events.Gap("x", "one", *keys, ("ONE",), "source", 0)
        parts.append({gap.own_name: (complete, gap.to_fact())})
    if places == "process and journal":
        state |= _noted(parts.pop())
    write_journal(path, state)

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        table = (dataset.storage.location, dataset.stream_id)
        for facts in parts:
            _RESTS[table, uuid.uuid4()] = LiveRest(facts=facts)
        listener = await listen(dataset)
        worker.wire.send(give("x", 41), progress(45), shard="one")
        await until(lambda: is_through(dataset, 45, "x"))
        gaps = [g for g in await dataset.declared_gaps() if g.partition == "x"]
        await leave(listener)
        await dataset.close()
        return [(gap.from_key, gap.to_key) for gap in gaps if gap.reason == "source"]

    assert run(main()) == declared


def test_a_gap_that_is_not_missing_still_says_how_far_its_shard_was(tmp_path):
    """Somebody else has published the key of one partition. In the other one of the shard
    the keys before it were complete when the record came."""
    steps = give("x", 10), give("y", 10), progress(15)
    assert run(capture(tmp_path, *steps, through=15)) == ([10], [])

    async def capture_x():
        worker = LiveOnly.with_wire(live_shards=shards(one=["x"]))
        config = LiveConfig(str(tmp_path / "else"), linger=0.05)
        dataset = live_dataset(tmp_path, worker, backend=LocalBackend(live=config))
        listener = await listen(dataset)
        worker.wire.send(give("x", 20), progress(30), shard="one")
        await until(lambda: is_through(dataset, 30, "x"))
        await leave(listener)
        await dataset.close()

    run(capture_x())
    [path] = journals(tmp_path)
    state = take_journal(path)
    state["lanes"] = {"x": 15, "y": 15}
    marks = replace(_Marks(**state["shards"]["one"]), closed=19, highest=20)
    gap = _Entry("gap", "one", marks, "x", keys=(20, 20), reason="overflow", note="0")
    write_journal(path, state, replace(gap, number=state["applied"], complete=15))

    async def look():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(give("y", 31), progress(45), shard="one")
        await until(lambda: is_through(dataset, 45, "y"))
        found = await gaps_of(dataset, "x"), await gaps_of(dataset, "y")
        await leave(listener)
        await dataset.close()
        return found

    of_x, of_y = run(look())
    assert missing_in([20], of_x) == [20]
    assert missing_in(range(16, 31), of_y) == [16, 17, 18, 19]


def test_gaps_in_one_note_keep_the_last_complete_key():
    """In fewer words there is only one for a shard and a partition, and the later one
    leaves nothing out."""
    gap = _Entry("gap", "one", _Marks(), "x", keys=(12, 13), reason="source", note="0")
    gaps = [replace(gap, complete=30), replace(gap, keys=(14, 22), number=1, complete=15)]
    for both in (gaps, gaps[::-1]):
        assert [entry.complete for entry in _from_note(_to_short_note(both, [], []))] == [30, 30]
        [joined] = _near_joined(both)
        assert (joined.keys, joined.number, joined.complete) == ((12, 22), 1, 30)


REPORTS = """
import asyncio, os, sys, pathlib
from live_support import *
from test_live_links import hub_of
from test_live_roles import *

async def publish_meanwhile(worker):
    dataset = live_dataset(pathlib.Path(sys.argv[1]), worker, latency=3600)
    await dataset.start_live()
    hub = hub_of(dataset)
    await hub._ready.wait()
    store = hub._store

    async def publish_first(entries):
        if any(entry.kind == "gap" and entry.reason == "source" for entry in entries):
            hub._hurry()
            await until(lambda: is_through(dataset, 40, "x"))
        return await store(entries)

    hub._store = publish_first
    worker.wire.send(give("x", 36), progress(40), shard="one")
    await until(lambda: hub._lanes["x"].complete_through() == 40)
    worker.wire.send(lambda context: context.report_gap(36, 37), shard="one")
    await until(lambda: any(gap.reason == "source" for gap in hub._gaps_of("x").values()))
    os._exit(7)

async def main():
    worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
    if sys.argv[2] == "published meanwhile":
        return await publish_meanwhile(worker)
    is_lost = sys.argv[2] == "lost"
    latency = 0.05 if is_lost else 3600
    dataset = live_dataset(pathlib.Path(sys.argv[1]), worker, latency=latency)
    await dataset.start_live()
    hub = hub_of(dataset)
    await hub._ready.wait()

    async def take_all(_):
        for partition in "xy":
            await take_over(dataset, partition)

    if is_lost:
        Racing(run_of(dataset), take_all, is_early=True)
    worker.wire.send(lambda context: context.report_gap(20, 22), shard="one")
    await until(lambda: hub._closed.is_set() if is_lost else hub._facts)
    os._exit(7)

asyncio.run(main())
"""


@pytest.mark.parametrize("journal", ["new", "used"])
@pytest.mark.parametrize("then", ["crashed", "crashed earlier", "lost"])
def test_what_a_source_has_lost_of_published_keys_is_always_declared(tmp_path, journal, then):
    """Somebody else has published them, and knows nothing of it. Neither does the table when
    the one who has heard it crashes or loses the partition."""
    if journal == "used":
        assert run(capture(tmp_path, give("x", 10), progress(15), through=15)) == ([10], [])
    steps = give("x", 16), give("x", 25), progress(30)
    found, _ = run(capture(tmp_path, *steps, through=30, journal="else"))
    assert found == [*([10] if journal == "used" else []), 16, 25]
    crash(REPORTS, tmp_path, then)
    if then == "crashed earlier":
        [path] = journals(tmp_path)
        as_from_earlier(path)
    if then == "lost":
        run(capture(tmp_path, progress(35), through=35, journal="else"))
    found, gaps = run(capture(tmp_path, give("x", 31 + 5), progress(45), through=45))
    assert found[-3:] == [16, 25, 36]
    assert missing_in(range(20, 23), gaps) == []
    assert missing_in(range(16, 20), gaps) == [16, 17, 18, 19]
    assert missing_in(range(23, 31), gaps) == [*range(23, 31)]


def test_a_gap_that_comes_during_a_publication_is_not_taken_for_published(tmp_path):
    """The journal can begin a segment right then, and a crash can follow."""

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(give("x", 10), progress(11), shard="one")
        await until(lambda: is_through(dataset, 11, "x"))
        hub, states = hub_of(dataset), []

        async def report(_):
            worker.wire.send(lambda context: context.report_gap(13, 14), shard="one")
            await until(lambda: hub._facts)
            states.append(hub._state())

        Racing(run_of(dataset), report, is_early=True)
        worker.wire.send(progress(20), shard="one")
        await until(lambda: is_through(dataset, 20, "x"))
        await leave(listener)
        await dataset.close()
        return states[0]

    state = run(main())
    assert (state["lanes"]["x"], state["complete"]["gap/x/one/13#source"]) == (11, 20)
    [path] = journals(tmp_path)
    shutil.rmtree(path)
    write_journal(path, state)
    # From 21 on it was not listening.
    found = run(capture(tmp_path, progress(30), through=30))
    assert found == ([10], [(13, 14), (21, 30)])


def test_a_gap_whose_keys_are_published_before_it_is_safe_is_declared(tmp_path):
    """The table has them without it, and then this process crashes."""
    assert run(capture(tmp_path, give("x", 10), progress(15), through=15)) == ([10], [])
    crash(REPORTS, tmp_path, "published meanwhile")
    found, gaps = run(capture(tmp_path, give("x", 41 + 5), progress(55), through=55))
    assert found == [10, 36, 46]
    assert missing_in(range(36, 41), gaps) == [38, 39, 40]


@pytest.mark.parametrize("then", ["crashed", "lost"])
def test_a_gap_before_a_publication_that_was_not_made_is_not_declared(tmp_path, then):
    """It would have been in the same version as its keys. So who has published them since
    had their records, or has said what is missing."""

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(give("x", 10), give("y", 10), progress(11), shard="one")
        for partition in "xy":
            await until(lambda p=partition: is_through(dataset, 11, p))
        worker.wire.send(lambda context: context.report_gap(13, 14), shard="one")
        hub, states = hub_of(dataset), []
        await until(lambda: hub._facts)

        async def look_or_take_over(_):
            states.append(hub._state())
            if then == "lost":
                await take_over(dataset, "x")

        Unanswered(run_of(dataset), look_or_take_over, is_made=False)
        worker.wire.send(progress(20), shard="one")
        await until(lambda: is_through(dataset, 20, "y"))
        await leave(listener)
        await dataset.close()
        return states[0]

    # In a table of its own, if this process does not go on.
    state = run(main())
    if then == "crashed":
        [path] = journals(tmp_path)
        shutil.rmtree(tmp_path)
        tmp_path.mkdir()
        assert run(capture(tmp_path, give("x", 10), progress(11), through=11)) == ([10], [])
        shutil.rmtree(path)
        write_journal(path, state)
    steps = give("x", 12), give("x", 14), progress(30)
    found = [10, 12, 14], []
    assert run(capture(tmp_path, *steps, through=30, journal="else")) == found
    found, gaps = run(capture(tmp_path, give("x", 31), progress(45), through=45))
    assert (found, gaps) == ([10, 12, 14, 31], [])


OTHERS = """
import os, sys, pathlib
from test_live_roles import *

steps = give("x", 16), give("x", 18), progress(18)
found = run(capture(pathlib.Path(sys.argv[1]), *steps, through=18, journal="else"))
assert found == ([10, 16, 18], []), found
os._exit(7)
"""


@pytest.mark.parametrize("knows, then", [("journal", "lost"), ("run", "lost"), ("run", "ended")])
def test_a_gap_goes_only_as_far_as_its_keys_were_published(tmp_path, knows, then):
    """Whoever has the partition next publishes the others. A gap for which the journal had
    no room is known only to the next capture of the same process."""

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(give("x", 10), give("y", 10), progress(15), shard="one")
        for partition in "xy":
            await until(lambda p=partition: is_through(dataset, 15, p))
        hub = hub_of(dataset)
        note, left = hub._note_stops, []

        async def look_and_note():
            if hub._lanes["x"].lost:  # It can end right here.
                gaps = events.gaps_among(_texts(hub._rest().facts)).values()
                left.extend(gap for gap in gaps if gap.partition == "x")
            await note()

        async def leave_it(_):
            hub._note_stops = look_and_note
            hub._left_facts = frozenset(hub._facts if knows == "run" else ())
            if then == "lost":
                return await take_over(dataset, "x")
            racing._competitor = leave_it
            raise StorageError("there was no answer")

        racing = Racing(run_of(dataset), leave_it, is_early=True)
        worker.wire.send(lambda context: context.report_gap(14, 22), shard="one")
        await until(lambda: hub._lanes["x"].lost if then == "lost" else hub._left_facts)
        if (knows, then) == ("run", "lost"):
            assert {(gap.from_key, gap.to_key) for gap in left} == {(14, 15)}
        await leave(listener)
        await dataset.close()

    run(main())
    if knows == "run":
        [path] = journals(tmp_path)
        shutil.rmtree(path)
    crash(OTHERS, tmp_path)
    found, gaps = run(capture(tmp_path, give("x", 26), progress(30), through=30))
    assert found == [10, 16, 18, 26]
    keys = [key for first, last in gaps for key in range(first, last + 1)]
    if then == "ended":
        # It did not hear of the others, so the journal lacks both the gap and the end of its
        # partition. What is missing after them is in two gaps then: that one and the restart.
        keys = sorted(set(keys))
    assert keys == [14, 15, *range(19, 26)]


@pytest.mark.parametrize("is_made", [True, False])
def test_a_gap_after_a_publication_without_an_answer_is_always_declared(tmp_path, is_made):
    """Then somebody else takes the partition over, and the next publication is refused. That
    does not say whether the one before it was made, so the gap may be of published keys."""

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(give("x", 10), give("y", 10), progress(11), shard="one")
        for partition in "xy":
            await until(lambda p=partition: is_through(dataset, 11, p))

        async def report_and_take_over(_):
            worker.wire.send(lambda context: context.report_gap(13, 14), shard="one")
            await until(lambda: hub_of(dataset)._facts)
            await take_over(dataset, "x")

        Unanswered(run_of(dataset), report_and_take_over, is_made)
        worker.wire.send(progress(20), shard="one")
        await until(lambda: is_through(dataset, 20, "y"))
        assert await is_through(dataset, 20, "x") == is_made
        # The journal begins a segment, and then only its state knows of the gap.
        worker.wire.send(give("y", 21, "x" * 10_000), progress(21), shard="one")
        await until(lambda: is_through(dataset, 21, "y"))
        await leave(listener)
        await dataset.close()

    run(main())
    if not is_made:
        # Whoever has the records cannot know of the gap, and here nobody knows of them.
        others = give("x", 12), progress(20)
        assert run(capture(tmp_path, *others, through=20, journal="else")) == ([10, 12], [])
    found, gaps = run(capture(tmp_path, give("x", 47), progress(50), through=50))
    assert found[-1] == 47
    assert gaps == [(13, 14), (21, 21), (22, 46)]


def test_a_gap_of_a_lost_partition_waits_for_the_next_capture(tmp_path):
    """The other partitions go on, but without the role this process says nothing of it."""

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(give("x", 10), give("y", 10), progress(15), shard="one")
        for partition in "xy":
            await until(lambda p=partition: is_through(dataset, 15, p))
        Racing(run_of(dataset), lambda _: take_over(dataset, "x"), is_early=True)
        worker.wire.send(lambda context: context.report_gap(12, 13), shard="one")
        await until(lambda: hub_of(dataset)._lanes["x"].lost is not None)
        worker.wire.send(give("y", 16), progress(20), shard="one")
        await until(lambda: is_through(dataset, 20, "y"))
        found = await gaps_of(dataset, "x"), await gaps_of(dataset, "y")
        await leave(listener)
        await dataset.close()
        return found

    assert run(main()) == ([], [(12, 13)])
    _, gaps = run(capture(tmp_path, progress(30), through=30))
    assert missing_in(range(10, 16), gaps) == [10, 11, 14, 15]


def test_the_rest_of_a_gap_is_left_to_the_next_capture_like_the_whole(tmp_path):
    """When no journal has it, this process remembers it for the next one."""

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(give("x", 10), progress(11), shard="one")
        await until(lambda: is_through(dataset, 11, "x"))
        hub, gap = hub_of(dataset), events.Gap("x", "one", 13, 30, ("A",), "source", 0)
        fill_note(hub)
        hub._facts[gap.own_name] = 11, gap.to_fact()
        hub._left_facts |= {gap.own_name}
        worker.wire.send(progress(20), shard="one")
        await until(lambda: hub._lanes["x"].published == 20)
        assert await gaps_of(dataset, "x") == [(13, 20)]
        [left] = events.gaps_among(_texts(hub._rest().facts)).values()
        assert (left.from_key, left.to_key) == (21, 30)
        await leave(listener)
        await dataset.close()

    run(main())


@pytest.mark.parametrize("starts_again", [None, "from the records", "from the state"])
def test_a_gap_before_the_first_key_waits_for_it(tmp_path, starts_again):
    """The source begins after keys that it has lost. While the table has nothing of the
    partition, somebody else can still publish them, also after another start."""

    async def begin():
        worker = LiveOnly.with_wire(live_shards=shards(one=["x"], two=["y"]))
        dataset = live_dataset(tmp_path, worker)
        return dataset, worker.wire, await listen(dataset)

    async def lose(dataset, wire):
        wire.send(give("y", 10), progress(15), shard="two")
        await until(lambda: is_through(dataset, 15, "y"))
        wire.send(give("x", 20), lambda context: context.report_gap(12, 15), shard="one")

    async def stop():
        dataset, wire, listener = await begin()
        await lose(dataset, wire)
        await until(lambda: hub_of(dataset)._gaps_of("x"))
        state = {**hub_of(dataset)._state(), "applied": 0}
        assert state["lanes"]["x"] == 19
        await leave(listener)
        await dataset.close()
        return state

    async def main():
        dataset, wire, listener = await begin()
        if starts_again is None:
            await lose(dataset, wire)
        await until(lambda: hub_of(dataset)._gaps_of("x"))
        await hub_of(dataset)._publish_now()
        assert (await covered(dataset, "x"), await gaps_of(dataset, "x")) == ([], [])
        wire.send(give("x", 25), progress(30), shard="one")
        await until(lambda: is_through(dataset, 30, "x"))
        assert (12, 15) in await gaps_of(dataset, "x")
        await leave(listener)
        await dataset.close()

    if starts_again is not None:
        state = run(stop())
    if starts_again == "from the state":
        [path] = journals(tmp_path)
        journal, found = Journal.open(path, 1 << 30)
        journal.close()
        shutil.rmtree(path)
        write_journal(path, state, *starmap(_Entry.decode, found.records))
    run(main())


def test_a_gap_that_is_filled_while_it_is_published_does_not_stay(tmp_path):
    """The name of what is left differs from the one that was published."""

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(give("x", 10), progress(11), shard="one")
        await until(lambda: is_through(dataset, 11, "x"))
        hub, gap = hub_of(dataset), events.Gap("x", "one", 13, 16, ("A",), "source", 0)
        fill_note(hub)
        hub._facts[gap.own_name] = 11, gap.to_fact()
        hub._left_facts |= {gap.own_name}

        async def fill_the_first_keys(_):
            hub.hint("x", 1, [replace(gap, to_key=14)])
            [left] = hub._gaps_of("x").values()
            assert (left.from_key, left.to_key) == (15, 16)
            assert hub._left_facts == {left.own_name}

        Racing(run_of(dataset), fill_the_first_keys, is_early=True)
        worker.wire.send(progress(20), shard="one")
        await until(lambda: hub._lanes["x"].published == 20)
        assert hub._facts == hub._rest().facts == {}
        await leave(listener)
        await dataset.close()

    run(main())


def test_what_is_left_of_a_gap_does_not_replace_another_one(tmp_path):
    """Two captures of the same source have told different keys as one loss."""

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(give("x", 10), progress(11), shard="one")
        await until(lambda: is_through(dataset, 11, "x"))
        hub, gap = hub_of(dataset), events.Gap("x", "one", 13, 16, ("A",), "source", 0)
        longer = replace(gap, from_key=15, to_key=20)
        hub._facts = {g.own_name: (11, g.to_fact()) for g in (gap, longer)}
        hub.hint("x", 1, [replace(gap, to_key=14)])
        assert hub._facts == {longer.own_name: (11, longer.to_fact())}
        await leave(listener)
        await dataset.close()

    run(main())


def test_a_gap_with_other_symbols_does_not_forget_what_was_published(tmp_path):
    """An earlier release of the source had other symbols in the shard."""

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(**BOTH))
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(give("x", 10), progress(11), shard="one")
        await until(lambda: is_through(dataset, 11, "x"))
        hub, gap = hub_of(dataset), events.Gap("x", "one", 13, 16, ("B",), "source", 0)
        hub._facts = {gap.own_name: (14, gap.to_fact())}
        hub._losses.declare(gap)
        worker.wire.send(lambda context: context.report_gap(13, 18), shard="one")
        await until(lambda: hub.counts["gaps"])
        both = replace(gap, to_key=18, symbols=("B", "ONE"))
        assert hub._facts[gap.own_name] == (14, both.to_fact())
        await leave(listener)
        await dataset.close()

    run(main())


@pytest.mark.parametrize("is_empty", [False, True])
def test_a_gap_is_published_only_as_far_as_its_keys(tmp_path, is_empty):
    """One shard was further than the other when the partition was lost. What it has dropped
    after the keys that both have can still be published by somebody else."""
    seen = []

    async def lose():
        dataset, wire, listener = await begin_two_of_one(tmp_path)
        if not is_empty:
            for name in "ab":
                wire.send(row(10), progress(11), shard=name)
            await until(lambda: is_through(dataset, 11, "default"))
        Racing(run_of(dataset), lambda _: take_over(dataset, "default"), is_early=True)
        wire.send(row(12), progress(50), shard="a")
        wire.send(row(12), progress(20), shard="b")
        assert (await fenced(listener)).role == "live/default"
        await until(lambda: not dataset._backend._runs)
        await dataset.close()

    async def take_back():
        dataset, wire, listener = await begin_two_of_one(tmp_path)
        wire.send(row(25), shard="b")
        await until(lambda: is_through(dataset, 24, "default"))
        seen.extend(await gaps_of(dataset, "default"))
        await leave(listener)
        await dataset.close()

    async def capture_elsewhere():
        dataset, wire, listener = await begin_two_of_one(tmp_path, "else")
        for name in "ab":
            wire.send(*[row(key) for key in (25, 30, 31, 32)], progress(55), shard=name)
        await until(lambda: is_through(dataset, 55, "default"))
        await leave(listener)
        await dataset.close()

    async def look():
        dataset, wire, listener = await begin_two_of_one(tmp_path)
        for name in "ab":
            wire.send(row(60), progress(65), shard=name)
        await until(lambda: is_through(dataset, 65, "default"))
        found = [(g.shard, g.from_key, g.to_key) for g in await dataset.declared_gaps()]
        await leave(listener)
        await dataset.close()
        return found

    run(lose())
    run(take_back())
    # What is there is missing for sure, and what is not there may still come.
    assert seen and max(last for _, last in seen) == 24
    run(capture_elsewhere())
    gaps = [(first, last) for shard, first, last in run(look()) if shard == "a"]
    assert missing_in(range(21 if is_empty else 12, 25), gaps) == []
    assert missing_in(range(25, 56), gaps) == [*range(25, 56)]


@pytest.mark.parametrize("complete", [None, 15])
@pytest.mark.parametrize(
    "keys, others, declared",
    [
        ((14, 14), (12, 12), [(12, 12), (14, 14)]),
        ((12, 14), (12, 12), [(12, 14)]),
        ((12, 12), (12, 14), [(12, 14)]),
    ],
)
def test_a_gap_among_what_was_published_is_kept_when_journals_become_one(
    tmp_path, keys, others, declared, complete
):
    """One of them knew less of the table than the other, or could not be sure of more.
    Nobody else has published, so neither gap was filled."""
    run(capture_two_of_one(tmp_path, 10, False))
    [path] = journals(tmp_path)
    state = take_journal(path)
    assert {marks["closed"] for marks in state["shards"].values()} == {15}
    for order, published, keys in ("ab", 15, keys), ("ba", 11, others):
        gap = events.Gap("default", "a", *keys, ("A",), "source", 0)
        write_journal(
            path.with_name(journal_name(tmp_path, order)),
            {
                "shards": {name: state["shards"][name] for name in order},
                "lanes": {"default": 11 if complete else published},
                "facts": {gap.own_name: gap.to_fact()},
                "applied": state["applied"],
                **({"complete": {gap.own_name: complete}} if complete else {}),
            },
        )
    found, gaps = run(capture_two_of_one(tmp_path, 16, False))
    assert (found, gaps) == ([10, 16], declared)
    assert journals(tmp_path) == [path]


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
        gaps = await gaps_of(dataset, "x")
        assert missing_in(range(12, 60), gaps) == [*range(41, 50)]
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


@pytest.mark.parametrize("captures", [0, 1])
def test_two_shards_of_a_partition_that_was_never_published(tmp_path, captures):
    """One was further than the other. The table begins where the first of them has records
    again, and says what the other one lacks there. No capture in between changes that."""

    async def lose_at_once():
        worker = LiveOnly.with_wire(live_shards=two_of_one())
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        Racing(run_of(dataset), lambda _: take_over(dataset, "default"), is_early=True)
        worker.wire.send(row(10), progress(50), shard="a")
        worker.wire.send(row(10), progress(20), shard="b")
        assert (await fenced(listener)).role == "live/default"
        assert await covered(dataset) == []
        await until(lambda: not dataset._backend._runs)
        await dataset.close()

    async def capture_both(*steps):
        worker = LiveOnly.with_wire(live_shards=two_of_one())
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        for name, *given in steps:
            worker.wire.send(*given, shard=name)
        if steps:
            await until(lambda: is_through(dataset, 65, "default"))
            assert listener.seqs == [25, 55, 60]
            assert await covered(dataset) == [(21, 65)]
            assert [key for key, *_ in await stored(dataset, 21, 65)] == [25, 55, 60]
            gaps = [(g.shard, g.from_key, g.to_key) for g in await dataset.declared_gaps()]
            assert sorted(gaps) == [("a", 21, 50), ("a", 51, 59), ("b", 21, 24)]
        await leave(listener)
        await dataset.close()

    run(lose_at_once())
    for _ in range(captures):
        run(capture_both())
    slower = "b", row(25), row(55), progress(65)
    run(capture_both(slower, ("a", row(60), progress(65))))


BEGUN = """
import asyncio, os, sys, pathlib
from live_support import *
from test_live_links import hub_of
from test_live_recovery import two_of_one

async def main():
    worker = LiveOnly.with_wire(live_shards=two_of_one("ba"))
    dataset = live_dataset(pathlib.Path(sys.argv[1]), worker, latency=3600)
    listener = await listen(dataset)
    for name in "ab":
        worker.wire.send(progress(5), shard=name)
    await until(lambda: hub_of(dataset)._lanes["default"].watermark == 5)
    for number, name in enumerate("ab"):
        worker.wire.send(row(10, 10 + 1000 * number), shard=name)
    await listener.until(lambda l: sorted(l.seqs) == [10, 1010])
    os._exit(7)

asyncio.run(main())
"""


@pytest.mark.parametrize("is_published", [False, True])
def test_records_in_a_journal_of_an_earlier_release_are_before_what_was_dropped(
    tmp_path, is_published
):
    """Neither capture has published anything. Another one may have since."""

    async def lose_at_once():
        worker = LiveOnly.with_wire(live_shards=two_of_one())
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        Racing(run_of(dataset), lambda _: take_over(dataset, "default"), is_early=True)
        for name in "ab":
            worker.wire.send(row(20), progress(30), shard=name)
        assert (await fenced(listener)).role == "live/default"
        assert await covered(dataset) == []
        await until(lambda: not dataset._backend._runs)
        await dataset.close()

    crash(BEGUN, tmp_path)
    earlier, aside = as_earlier(tmp_path, "ba"), tmp_path / "aside"
    earlier.rename(aside)
    run(lose_at_once())
    if is_published:
        own = tmp_path / "own"
        (tmp_path / "journal").rename(own)
        assert run(capture_two_of_one(tmp_path, 40, False)) == ([40], [])
        shutil.rmtree(tmp_path / "journal")
        own.rename(tmp_path / "journal")
    aside.rename(earlier)
    found, gaps = run(capture_two_of_one(tmp_path, 60, False))
    assert found == [10, *([40] if is_published else []), 60]
    assert missing_in(range(11, 40), gaps) == []


@pytest.mark.parametrize("dropped, first", [(None, 30), (15, 30), (29, 30), (35, 36)])
def test_a_shard_counts_from_its_first_key_or_after_what_was_dropped(dropped, first):
    shard = _Shard("one", 0, LiveShard(("x", "y")))
    shard.dropped = {} if dropped is None else {"x": dropped}
    assert shard.first_key("x") is None
    shard.done = _Marks(first=30)
    assert (shard.first_key("x"), shard.first_key("y")) == (first, 30)


async def begin_two_of_one(tmp_path, journal="journal"):
    worker = LiveOnly.with_wire(live_shards=two_of_one())
    config = LiveConfig(str(tmp_path / journal), linger=0.05)
    dataset = live_dataset(tmp_path, worker, backend=LocalBackend(live=config))
    return dataset, worker.wire, await listen(dataset)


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
            hub._shards["one"].dropped[name] = events.BEFORE_ALL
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


LARGE = 20_000


async def lose_a_large_late_row(tmp_path):
    """There is no room for it, so the journal says that its key has to be read again if it
    is not published. The history has it by then."""
    history = {10: [row(10)[1]]}
    worker = WithHistory.with_wire(history=history)
    dataset = live_dataset(tmp_path, worker, unpublished_bytes=16_000)
    listener = await listen(dataset, 10)
    worker.wire.send(row(10), progress(20))
    await until(lambda: is_through(dataset, 20, "default"))
    await take_over(dataset, "default")
    worker.wire.send(row(15, x="x" * LARGE))
    await fenced(listener)
    await until(lambda: not dataset._backend._runs)
    await dataset.close()


async def capture_after_a_large_row(tmp_path):
    history = {key: [row(key, x="x" * LARGE)[1]] for key in (10, 15, 41)}
    worker = WithHistory.with_wire(history=history)
    dataset = live_dataset(tmp_path, worker, unpublished_bytes=16_000)
    listener, hub = await listen(dataset, 21), hub_of(dataset)
    worker.wire.send(row(41, x="x" * LARGE), progress(45))
    await until(lambda: is_through(dataset, 45, "default"))
    worker.wire.send(END)
    await listener.until(lambda l: l.of(Ended))
    assert not hub._owed
    assert (15, 15) not in worker.wire.ranges
    assert [key for key, *_ in await stored(dataset, 10, 45)] == [10, 41]
    await leave(listener)
    await dataset.close()


@pytest.mark.parametrize("has_crashed", [False, True])
def test_the_keys_of_a_dropped_record_are_not_read_again(tmp_path, has_crashed):
    if has_crashed:
        crash_while_losing(tmp_path, lose_a_large_late_row)
    else:
        run(lose_a_large_late_row(tmp_path))
    run(capture_after_a_large_row(tmp_path))
    run(capture_after_a_large_row(tmp_path))


def test_no_keys_are_noted_to_be_read_again_once_the_partition_is_lost(tmp_path):
    """It can be lost right before a late row for which there is no room is noted."""

    async def lose():
        worker = WithHistory.with_wire(history={10: [row(10)[1]]})
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=16_000)
        lease = await dataset.start_live()
        worker.wire.send(row(10), progress(20))
        await until(lambda: is_through(dataset, 20, "default"))
        current, hub = run_of(dataset), hub_of(dataset)
        change, lost = hub._change_owed, asyncio.Event()

        async def change_later(add=(), drop=()):
            if add and not lost.is_set():
                await take_over(dataset, "default")
                with pytest.raises(FencedError) as caught:
                    claims = [*current._claims.values()]
                    await current._publisher.publish([], {"a": "b"}, claims=claims)
                assert not await hub._stop_lane(caught.value)
                lost.set()
            await change(add, drop)

        hub._change_owed = change_later
        worker.wire.send(row(15, x="x" * LARGE), progress(21))
        await until(lambda: lost.is_set() and hub._shards["default"].done.closed == 21)
        assert not hub._owed
        await dataset.stop_live(lease)
        await dataset.close()

    run(lose())
    run(capture_after_a_large_row(tmp_path))


def test_keys_to_read_again_do_not_count_after_their_partition_was_lost(tmp_path):
    """Whatever the note of the journal has of them."""
    run(lose_a_large_late_row(tmp_path))
    [path] = (tmp_path / "journal").iterdir()
    journal, content = Journal.open(path, 16_000, 4_000)
    stops = _stops_in(content.note)
    assert [stop.partition for stop in stops] == ["default"]
    assert _from_note(content.note) == []
    owed = _Entry("owed", "default", _Marks(), "default", keys=(15, 15))
    journal.note(_to_note([owed], stops))
    journal.close()
    run(capture_after_a_large_row(tmp_path))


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
