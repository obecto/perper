"""Rows of one batch that turn up late in parts, links that are lost at the beginning or
come back in another order, the names of journals and what only they have, keys that nobody
can fill any more, and how much one view gives."""

import asyncio
import hashlib
import json
import os
import shutil
from dataclasses import replace

import pytest
from live_support import (
    Listener,
    LiveOnly,
    WithHistory,
    covered,
    kept_bytes,
    listen,
    live_dataset,
    progress,
    published_through,
    reconnect,
    row,
    shards,
    stored,
    until,
)
from support import run
from test_live import crash
from test_live_links import LinkPerPartition, frame, hub_of

from perper import ConfigurationError, LocalBackend, _frames
from perper.dataset.local import _Run
from perper.live import (
    Gap,
    Invalidated,
    LiveConfig,
    Rows,
    SubscriberOverflowError,
    Uncaptured,
    Watermark,
)
from perper.live.events import rows_bytes
from perper.live.hub import Lagged, _Entry, _Log, _to_note
from perper.live.journal import Journal
from perper.live.link import LinkLost
from perper.live.subscription import open_subscription

SETTINGS = {"linger": 0.05, "retry_delay": 0.05, "restart_delay": 0.01}


def two_of_one(order="ab"):
    """Two shards that both give the same partition, listed in this order."""
    return shards(**{name: ["default"] for name in order})


# Late rows of one entry that are found in several steps


class SlowRun(_Run):
    """Its late rows take as long to store as the test wants."""

    def __init__(self, *args):
        super().__init__(*args)
        self.begun, self.may_go_on_storing = asyncio.Event(), asyncio.Event()

    async def revise(self, *args):
        self.begun.set()
        await self.may_go_on_storing.wait()
        return await super().revise(*args)


class SlowRevisions(LocalBackend):
    def _new_run(self, dataset, on_closed, measures):
        return SlowRun(dataset, self._max_workers, on_closed, measures)


def is_told(listener, key):
    spans = [span for event in listener.of(Invalidated) for span in event.intervals]
    return any(low <= key <= high for low, high in spans)


def run_of(dataset):
    [current] = dataset._backend._runs.values()
    return current


@pytest.mark.parametrize("journal", [True, False])
@pytest.mark.parametrize("is_delayed", [True, False])
@pytest.mark.parametrize("trigger", ["two shards", "reconnect"])
def test_what_one_batch_lacks_in_the_history_is_stored_in_several_steps(
    tmp_path, trigger, is_delayed, journal
):
    """The history does not have the live rows yet. The rows of the batch are compared up to
    one key first and then up to a later one, while the first ones may still wait."""
    has_two = trigger == "two shards"
    listed = {"live_shards": two_of_one()} if has_two else {}
    worker = WithHistory.with_wire(history={}, **listed)
    first = "a" if has_two else "default"

    async def main():
        live = LiveConfig(str(tmp_path / "journal") if journal else None, **SETTINGS)
        backend = (SlowRevisions if is_delayed else LocalBackend)(live=live)
        dataset = live_dataset(tmp_path, worker, backend=backend)
        listener = await listen(dataset, 100)
        worker.wire.send(frame(*((key, key, "live") for key in range(100, 201))), shard=first)
        await until(lambda: hub_of(dataset).counts["rows"] == 101)
        if has_two:  # Its first row makes the keys up to 149 complete.
            worker.wire.send(row(150, 1150, "live"), shard="b")
        steps = [progress(200)] if has_two else [reconnect(), row(200, 200, "live")]
        if is_delayed:
            await run_of(dataset).begun.wait()
        worker.wire.send(*steps, shard="b" if has_two else first)
        worker.wire.send(row(300, 300, "live"), progress(300), shard=first)
        if has_two:
            worker.wire.send(progress(300), shard="b")
        if is_delayed:
            # The rest of the batch is found while its first part is still being stored.
            await until(lambda: hub_of(dataset).counts["rows"] == 103)
            await until(lambda: hub_of(dataset)._lanes["default"].base is None)
            run_of(dataset).may_go_on_storing.set()
        wanted = [*range(100, 201), 300, *([1150] if has_two else [])]
        await until(lambda: published_through(dataset, 300))
        await until(lambda: not hub_of(dataset)._late)
        found = [seq for _, seq, _ in await stored(dataset, 100, 300)]
        assert sorted(found) == sorted(wanted)
        reader = await listen(dataset, 100)
        await reader.until(lambda l: len(l.seqs) >= len(wanted))
        assert sorted(reader.seqs) == sorted(wanted)
        # Whoever was there before is given each row, or told to read its key again.
        await listener.until(lambda l: all(s in l.seqs or is_told(l, s % 1000) for s in wanted))
        assert {*listener.seqs} <= {*wanted}
        for each in (listener, reader):
            assert not each.of(Gap) and not each.of(Uncaptured)
            await each.close()

    run(main())


SEVERAL_STEPS = """
import asyncio, os, sys, pathlib
from live_support import *
from perper.live import LiveConfig
from test_live_links import frame, hub_of
from test_live_recovery import SETTINGS, SlowRevisions, run_of, two_of_one

async def main():
    path = pathlib.Path(sys.argv[1])
    worker = WithHistory.with_wire(history={}, live_shards=two_of_one())
    backend = SlowRevisions(live=LiveConfig(str(path / "journal"), **SETTINGS))
    dataset = live_dataset(path, worker, backend=backend)
    listener = await listen(dataset, 100)
    worker.wire.send(frame(*((key, key, "live") for key in range(100, 201))), shard="a")
    await until(lambda: hub_of(dataset).counts["rows"] == 101)
    worker.wire.send(row(150, 1150, "live"), shard="b")
    await run_of(dataset).begun.wait()
    worker.wire.send(progress(200), shard="b")
    worker.wire.send(row(300), progress(300), shard="a")
    await until(lambda: hub_of(dataset)._lanes["default"].base is None)
    # Only the first part is stored. The journal still has to have the second one.
    storing = run_of(dataset)
    storing.begun.clear()
    storing.may_go_on_storing.set()
    storing.may_go_on_storing = asyncio.Event()
    await until(lambda: published_late(dataset))
    await storing.begun.wait()
    os._exit(7)

async def published_late(dataset):
    return len(await stored(dataset, 100, 149)) == 50

asyncio.run(main())
"""


def test_the_journal_keeps_a_batch_until_its_last_late_row_is_stored(tmp_path):
    crash(SEVERAL_STEPS, tmp_path)
    worker = WithHistory.with_wire(history={}, live_shards=two_of_one())

    async def main():
        dataset = live_dataset(tmp_path, worker)
        assert len(await stored(dataset, 100, 149)) == 50
        listener = await listen(dataset, 100)
        worker.wire.send(row(400), shard="a")
        worker.wire.send(row(400, 1400), shard="b")

        async def has_all():
            found = [seq for _, seq, _ in await stored(dataset, 100, 200)]
            return sorted(found) == [*range(100, 201), 1150]

        await until(lambda: published_through(dataset, 200))
        await until(has_all)
        await listener.close()

    run(main())


# A link that is lost before the first view


class LostAtFirst(LocalBackend):
    """The capture ends when a subscriber wants its first view, as its process can."""

    is_lost = False

    async def open_live(self, dataset, lease):
        [link] = await super().open_live(dataset, lease)
        return [LostLink(self, link, hub_of(dataset))]


class LostLink:
    def __init__(self, backend, link, hub):
        self._backend, self._link, self._hub = backend, link, hub
        self.partitions = link.partitions

    def __getattr__(self, name):
        return getattr(self._link, name)

    async def attach(self, lease, reached, *args):
        if reached is not None and not self._backend.is_lost:
            self._backend.is_lost = True
            await self._hub.close()
        return await self._link.attach(lease, reached, *args)


def test_a_reader_whose_first_link_is_lost_gets_the_history_from_the_next_one(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        live = LiveConfig(str(tmp_path / "journal"), **SETTINGS)
        dataset = live_dataset(tmp_path, worker, backend=LostAtFirst(live=live))
        lease = await dataset.start_live()
        worker.wire.send(*(row(key) for key in range(10, 21)), progress(20))
        await until(lambda: published_through(dataset, 20))
        listener = await listen(dataset, 10)
        await until(lambda: len(worker.wire.opened) == 2)
        worker.wire.send(row(21), progress(21))
        await listener.until(lambda l: 21 in l.seqs)
        assert listener.seqs == list(range(10, 22))
        assert dataset._backend.is_lost
        assert not listener.of(Gap) and not listener.of(Uncaptured)
        await listener.close()
        await dataset.stop_live(lease)

    run(main())


class Reordered(LinkPerPartition):
    """The first link is lost before its first view, and the next ones come the other way
    round, as from a source that lists its shards in another order."""

    is_lost = False

    def __init__(self, **options):
        super().__init__(**options)
        self.may_be_lost = asyncio.Event()

    async def open_live(self, dataset, lease):
        links = await super().open_live(dataset, lease)
        if self.is_lost:
            return links[::-1]
        return [LosesItself(self, links[0]), *links[1:]]


class LosesItself:
    def __init__(self, backend, link):
        self._backend, self._link = backend, link
        self.partitions = link.partitions

    def __getattr__(self, name):
        return getattr(self._link, name)

    async def attach(self, *args):
        await self._backend.may_be_lost.wait()
        self._backend.is_lost = True
        raise LinkLost("the process of these shards is gone")


def test_the_links_after_a_loss_may_come_in_another_order(tmp_path):
    """Each partition goes on with the link that has it."""
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["q"]))

    async def main():
        live = LiveConfig(str(tmp_path / "journal"), **SETTINGS)
        dataset = live_dataset(tmp_path, worker, backend=Reordered(live=live), latency=3600)
        lease = await dataset.start_live()
        for shard, begin in (("a", 0), ("b", 1000)):
            worker.wire.send(*(row(key, begin + key) for key in range(10, 21)), shard=shard)
        await until(lambda: hub_of(dataset).counts["rows"] == 22)
        listener = await listen(dataset, 10)
        # The other one is read already.
        await listener.until(lambda l: len(l.seqs) == 11)
        dataset._backend.may_be_lost.set()
        await until(lambda: dataset._backend.is_lost)
        for shard, begin in (("a", 0), ("b", 1000)):
            worker.wire.send(*(row(key, begin + key) for key in range(21, 31)), shard=shard)
        await listener.until(lambda l: len(l.seqs) >= 42)
        await asyncio.sleep(0.2)  # Nothing comes twice.
        for begin in (0, 1000):
            seqs = [seq for seq in listener.seqs if seq // 1000 == begin // 1000]
            assert seqs == [begin + key for key in range(10, 31)]
        assert not listener.of(Gap) and not listener.of(Uncaptured)
        await listener.close()
        await dataset.stop_live(lease)

    run(main())


class Regrouped(Reordered):
    """The next links have the partitions in other groups."""

    async def open_live(self, dataset, lease):
        if self.is_lost:
            return await LocalBackend.open_live(self, dataset, lease)
        return await super().open_live(dataset, lease)


def test_links_with_other_partitions_do_not_replace_the_lost_ones(tmp_path):
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["q"]))

    async def main():
        live = LiveConfig(str(tmp_path / "journal"), **SETTINGS)
        dataset = live_dataset(tmp_path, worker, backend=Regrouped(live=live))
        dataset._backend.may_be_lost.set()
        listener = await listen(dataset, 0)
        with pytest.raises(ConfigurationError, match="subscribe again"):
            await listener.until(lambda l: False)
        await listener.subscription.close()

    run(main())


# The journals of shards that are listed in another order


LEFT = """
import asyncio, os, sys, pathlib
from live_support import *
from test_live_recovery import two_of_one

async def main():
    worker = LiveOnly.with_wire(live_shards=two_of_one(sys.argv[2]))
    dataset = live_dataset(pathlib.Path(sys.argv[1]), worker, latency=3600)
    listener = await listen(dataset)
    key = int(sys.argv[3])
    worker.wire.send(row(key), shard="a")
    worker.wire.send(row(key, 1000 + key), shard="b")
    await listener.until(lambda l: sorted(l.seqs) == [key, 1000 + key])
    os._exit(7)

asyncio.run(main())
"""


def journals(tmp_path):
    return sorted(path for path in (tmp_path / "journal").iterdir() if path.is_dir())


def journal_name(tmp_path, order):
    """How an earlier release named the journal of shards in this order."""
    dataset = live_dataset(tmp_path, LiveOnly.with_wire(live_shards=two_of_one(order)))
    names = [dataset.storage.location, repr(dataset.stream_id), *order]
    return hashlib.sha256("\n".join(names).encode()).hexdigest()[:32]


def as_earlier(tmp_path, order):
    """Makes the only journal one of an earlier release, which named it by the order in
    which the source listed its shards, and wrote its state in that order too."""
    name = journal_name(tmp_path, order)
    [path] = journals(tmp_path)
    journal, found = Journal.open(path, 1 << 30)
    journal.close()
    shutil.rmtree(path)
    state = {**found.state, "shards": {each: found.state["shards"][each] for each in order}}
    journal, _ = Journal.open(path.with_name(name), 1 << 30)
    journal.append(*without_news(found.records, state))
    journal.close()
    return path.with_name(name)


def without_news(records, state):
    """What a journal has, as earlier releases wrote it: without how far the table was."""
    found = []
    for number, content in records:
        entry = _Entry.decode(number, content)
        meta = {name: value for name, value in entry.meta().items() if name != "complete"}
        entry.meta = lambda meta=meta: meta
        found.append((number, entry.encode()))
    return found, {name: value for name, value in state.items() if name != "complete"}


async def recovers(tmp_path, order, keys):
    """The next capture gives and publishes the rows with these keys, each of them once."""
    worker = LiveOnly.with_wire(live_shards=two_of_one(order))
    dataset = live_dataset(tmp_path, worker)
    wanted = sorted([*keys, *(1000 + key for key in keys)])
    listener = await listen(dataset, min(keys))
    await listener.until(lambda l: len(l.seqs) >= len(wanted))
    assert sorted(listener.seqs) == wanted
    for shard in order:
        worker.wire.send(progress(100), shard=shard)
    await until(lambda: published_through(dataset, 100))
    await until(lambda: not hub_of(dataset)._late)
    assert sorted(seq for _, seq, _ in await stored(dataset, min(keys), 100)) == wanted
    await listener.close()
    await until(lambda: not dataset._backend._runs)


@pytest.mark.parametrize("before, after", ["ab", "ba"])
def test_a_journal_is_found_whatever_the_order_of_the_shards_is(tmp_path, before, after):
    order = before + after
    crash(LEFT, tmp_path, order, 10)
    run(recovers(tmp_path, order[::-1], [10]))
    assert len(journals(tmp_path)) == 1


@pytest.mark.parametrize("after", ["ab", "ba"])
@pytest.mark.parametrize("before", ["ab", "ba"])
def test_a_journal_of_an_earlier_release_is_taken_over(tmp_path, before, after):
    crash(LEFT, tmp_path, before, 10)
    as_earlier(tmp_path, before)
    run(recovers(tmp_path, after, [10]))
    assert [path.name for path in journals(tmp_path)] == [journal_name(tmp_path, "ab")]


@pytest.mark.parametrize("stopped", ["not", "while it is written", "when it is complete"])
def test_several_journals_of_the_same_shards_become_one(tmp_path, stopped):
    """An earlier release has left one for each order. The change may have been stopped."""
    crash(LEFT, tmp_path, "ba", 10)
    aside = tmp_path / "aside"
    first = as_earlier(tmp_path, "ba")
    first.rename(aside)
    crash(LEFT, tmp_path, "ab", 20)
    aside.rename(first)
    [last] = {*journals(tmp_path)} - {first}
    if stopped == "while it is written":
        shutil.copytree(first, last.with_suffix(".merging"))
    if stopped == "when it is complete":
        shutil.copytree(tmp_path / "journal", aside)
        crash(OPENED, tmp_path, "ab")
        [whole] = journals(tmp_path)
        whole.rename(last.with_suffix(".merged"))
        for path in (first, last):
            shutil.copytree(aside / path.name, path)
    run(recovers(tmp_path, "ba", [10, 20]))
    assert journals(tmp_path) == [last]


OPENED = """
import asyncio, os, sys, pathlib
from live_support import *
from test_live_recovery import two_of_one

async def main():
    worker = LiveOnly.with_wire(live_shards=two_of_one(sys.argv[2]))
    dataset = live_dataset(pathlib.Path(sys.argv[1]), worker, latency=3600)
    listener = await listen(dataset, 10)
    await listener.until(lambda l: len(l.seqs) == 4)
    os._exit(7)

asyncio.run(main())
"""


class Stops(LocalBackend):
    """Its process ends when it publishes keys before published ones, or adds rows, or adds
    rows the second time."""

    when, what = "before", "publish"

    def _new_run(self, dataset, on_closed, measures):
        run = StoppedRun(dataset, self._max_workers, on_closed, measures)
        run.when, run.what = self.when, self.what
        return run


class StoppedRun(_Run):
    revised = 0

    async def publish_live(self, reports, submissions, facts, is_earlier=False):
        publish = super().publish_live(reports, submissions, facts, is_earlier)
        return await self.stop_at(is_earlier and self.what == "publish", publish)

    async def revise(self, *args):
        self.revised += 1
        is_it = self.what == ("revise", "revise again")[min(self.revised, 2) - 1]
        return await self.stop_at(is_it, super().revise(*args))

    async def stop_at(self, is_it, step):
        if is_it and self.when == "before":
            os._exit(7)
        version = await step
        if is_it:
            os._exit(7)
        return version


STOPPED = """
import asyncio, sys, pathlib
from live_support import *
from perper.live import LiveConfig
from test_live_recovery import SETTINGS, Stops, two_of_one

async def main():
    path = pathlib.Path(sys.argv[1])
    worker = LiveOnly.with_wire(live_shards=two_of_one())
    settings = dict(SETTINGS)
    if len(sys.argv) > 4:
        settings["buffer_bytes"] = int(sys.argv[4])
    backend = Stops(live=LiveConfig(str(path / "journal"), **settings))
    backend.when, backend.what = sys.argv[2], (*sys.argv, "publish")[3]
    await listen(live_dataset(path, worker, backend=backend), 0)
    await asyncio.sleep(30)

asyncio.run(main())
"""


@pytest.mark.parametrize("stopped", ["not", "before", "after"])
@pytest.mark.parametrize("has_both", [True, False])
def test_rows_that_a_later_capture_did_not_know_are_published_before_its_keys(
    tmp_path, has_both, stopped
):
    """An earlier release has left one journal. The next capture had another order, so it
    did not see it, and has published later keys."""
    crash(LEFT, tmp_path, "ba", 10)
    first, aside = as_earlier(tmp_path, "ba"), tmp_path / "aside"
    first.rename(aside)

    async def publish_later():
        worker = LiveOnly.with_wire(live_shards=two_of_one())
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(20), row(30), progress(30), shard="a")
        worker.wire.send(row(20, 1020), row(30, 1030), progress(30), shard="b")
        await until(lambda: published_through(dataset, 30))
        assert await covered(dataset) == [(20, 30)]
        await listener.close()

    run(publish_later())
    if not has_both:
        for path in journals(tmp_path):
            shutil.rmtree(path)
    aside.rename(first)
    if stopped != "not":
        crash(STOPPED, tmp_path, stopped)
        assert journals(tmp_path)

    async def reopen(until_key):
        worker = LiveOnly.with_wire(live_shards=two_of_one())
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset, 0)
        for shard in "ab":
            worker.wire.send(progress(until_key), shard=shard)
        await until(lambda: published_through(dataset, until_key))
        await listener.until(lambda l: len(l.seqs) >= 6)
        gaps = sorted((g.from_key, g.to_key, g.shard) for g in await dataset.declared_gaps())
        wanted = [10, 20, 30, 1010, 1020, 1030]
        assert sorted(listener.seqs) == wanted
        assert sorted(seq for _, seq, _ in await stored(dataset, 10, until_key)) == wanted
        assert await covered(dataset) == [(10, until_key)]
        await listener.close()
        await until(lambda: not dataset._backend._runs)
        return gaps

    gaps = run(reopen(40))
    # Nobody knows what came between the two captures, and readers are told so.
    for shard in "ab":
        assert is_told_of(gaps, shard, 11, 19)
    # The journal does not need the rows any more, and the table has them for good.
    assert run(reopen(50))[: len(gaps)] == gaps
    assert [path.name for path in journals(tmp_path)] == [journal_name(tmp_path, "ab")]


KEPT = """
import asyncio, json, os, sys, pathlib
from live_support import *
from test_live_links import frame
from test_live_recovery import two_of_one

async def main():
    worker = LiveOnly.with_wire(live_shards=two_of_one("ba"))
    dataset = live_dataset(pathlib.Path(sys.argv[1]), worker, latency=3600)
    listener = await listen(dataset)
    count = 0
    for batch in json.loads(sys.argv[2]):
        worker.wire.send(frame(*((key, seq, "x" * size) for key, seq, size in batch)), shard="a")
        count += len(batch)
        await listener.until(lambda l: len(l.seqs) == count)
    os._exit(7)

asyncio.run(main())
"""


async def give(tmp_path, *keys, added=()):
    """A capture gives and publishes the rows with these keys, and adds these entries."""
    worker = LiveOnly.with_wire(live_shards=two_of_one())
    dataset = live_dataset(tmp_path, worker)
    listener = await listen(dataset)
    worker.wire.send(*map(row, keys), progress(30), shard="a")
    worker.wire.send(row(20, 1020), progress(30), shard="b")
    await until(lambda: published_through(dataset, 30))
    hub = hub_of(dataset)
    for entry in added:
        await hub._desk.revise(hub._reports(), "default", entry.rows, entry.positions)
    await listener.close()
    await until(lambda: not dataset._backend._runs)


def entries_of(path):
    journal, found = Journal.open(path, 1 << 30)
    journal.close()
    return [_Entry.decode(*record) for record in found.records]


def left_behind(tmp_path, batches, keys=(20, 30), has_both=False):
    """An earlier release has left a journal with these batches, each an entry of its own.
    A capture that did not find it has published [20, 30] with its rows for ``keys``. Its
    journal is there only if there are to be both."""
    crash(KEPT, tmp_path, json.dumps(batches))
    entries = pass_over(tmp_path, keys, has_both)
    assert [e.rows.num_rows for e in entries if e.kind == "rows"] == list(map(len, batches))


def pass_over(tmp_path, keys, has_both=False, added=()):
    """Has a capture publish [20, 30] without the only journal, whose entries are returned.
    ``added`` are the kinds of those whose rows an earlier release has added to the table."""
    first, aside = as_earlier(tmp_path, "ba"), tmp_path / "aside"
    entries = entries_of(first)
    first.rename(aside)
    run(give(tmp_path, *keys, added=[entry for entry in entries if entry.kind in added]))
    if not has_both:
        for path in journals(tmp_path):
            shutil.rmtree(path)
    aside.rename(first)
    return entries


async def opens(tmp_path, through_key, identity=(), conflicts=0, **config):
    """The next capture ends when it needs no journal any more. Returns what is stored."""
    worker = LiveOnly.with_wire(live_shards=two_of_one(), identity=identity)
    dataset = live_dataset(tmp_path, worker, **config)
    listener = await listen(dataset, 0)
    for shard in "ab":
        worker.wire.send(progress(through_key), shard=shard)
    await until(lambda: published_through(dataset, through_key))
    await until(lambda: not hub_of(dataset)._late)
    assert hub_of(dataset).counts["conflicting_records"] == conflicts
    await listener.close()
    await until(lambda: not dataset._backend._runs)
    [(first, last)] = await covered(dataset)
    return sorted((key, seq) for key, seq, _ in await stored(dataset, first, last))


STOPS = [None, ("before", "publish"), ("after", "publish"), ("before", "revise")]
STOPS.append(("after", "revise"))


@pytest.mark.parametrize("stopped", STOPS)
@pytest.mark.parametrize("has_both", [True, False])
@pytest.mark.parametrize("batches", [[[(10, 1, 1), (25, 2, 1)]], [[(10, 1, 1)], [(25, 2, 1)]]])
def test_rows_among_the_keys_of_a_later_capture_are_not_left_out(
    tmp_path, batches, has_both, stopped
):
    """Only one row of the journal is before the published keys. The other one is among
    them, and the table does not have it."""
    left_behind(tmp_path, batches, has_both=has_both)
    if stopped is not None:
        crash(STOPPED, tmp_path, *stopped)
        assert journals(tmp_path)
    wanted = [(10, 1), (20, 20), (20, 1020), (25, 2), (30, 30)]
    assert run(opens(tmp_path, 40)) == wanted
    assert [path.name for path in journals(tmp_path)] == [journal_name(tmp_path, "ab")]
    assert run(opens(tmp_path, 50)) == wanted


@pytest.mark.parametrize("stopped", [None, "before", "after"])
@pytest.mark.parametrize("has_both", [True, False])
@pytest.mark.parametrize("published", [0, 1])
@pytest.mark.parametrize("entries", [[2], [1, 1], [1, 2]])
def test_equal_rows_of_a_journal_are_stored_as_often_as_it_has_them(
    tmp_path, entries, published, has_both, stopped
):
    """Without an identity each row counts, in whatever entries they are, and also if the
    table has some of them or the process ends before or after it gets them."""
    batches = [[(25, 25, 0)] * count for count in entries]
    left_behind(tmp_path, batches, [20, *[25] * published, 30], has_both)
    if stopped is not None:
        crash(STOPPED, tmp_path, stopped, "revise")
        assert journals(tmp_path)
    wanted = [(20, 20), (20, 1020), *[(25, 25)] * sum(entries), (30, 30)]
    assert run(opens(tmp_path, 40)) == wanted
    assert run(opens(tmp_path, 50)) == wanted


LATE = """
import asyncio, os, sys, pathlib
from live_support import *
from test_live_links import hub_of
from test_live_recovery import two_of_one

async def main():
    worker = LiveOnly.with_wire(live_shards=two_of_one("ba"))
    dataset = live_dataset(pathlib.Path(sys.argv[1]), worker, latency=3600)
    listener = await listen(dataset)

    async def has(name, count):
        await until(lambda: hub_of(dataset).counts[name] == count)

    if sys.argv[2] == "before":
        worker.wire.send(row(25), progress(25), shard="a")
        await has("rows", 1)
        worker.wire.send(row(25), shard="a")
        await has("late_rows", 1)
    else:
        worker.wire.send(progress(24), progress(25), row(25), shard="a")
        await has("late_rows", 1)
        worker.wire.send(row(25), shard="b")
        await listener.until(lambda l: l.seqs == [25])
    os._exit(7)

asyncio.run(main())
"""


@pytest.mark.parametrize("has_both", [True, False])
@pytest.mark.parametrize(
    "published, stopped",
    [(0, None), (0, "revise"), (0, "revise again"), (1, None), (1, "revise")],
)
@pytest.mark.parametrize("is_added", [True, False])
@pytest.mark.parametrize("comes", ["before", "after"])
def test_a_late_row_that_is_stored_does_not_stand_for_an_equal_one(
    tmp_path, comes, is_added, published, has_both, stopped
):
    """A journal has two equal records, one of them late. The release before has added only
    the late one to the table when its process ended, and left out the other one."""
    crash(LATE, tmp_path, comes)
    added = ["late"] if is_added else []
    entries = pass_over(tmp_path, [20, *[25] * published, 30], has_both, added)
    kinds = [entry.kind for entry in entries if entry.rows is not None]
    assert kinds == (["rows", "late"] if comes == "before" else ["late", "rows"])
    if stopped is not None:
        crash(STOPPED, tmp_path, "before", stopped)
        crash(STOPPED, tmp_path, "after", stopped)
        assert journals(tmp_path)
    wanted = [(20, 20), (20, 1020), (25, 25), (25, 25), (30, 30)]
    assert run(opens(tmp_path, 40)) == wanted
    assert run(opens(tmp_path, 50)) == wanted


@pytest.mark.parametrize("has_both", [True, False])
def test_a_record_that_two_captures_were_given_is_stored_once(tmp_path, has_both):
    left_behind(tmp_path, [[(25, 25, 0)]], [20, 25, 30], has_both)
    wanted = [(20, 20), (20, 1020), (25, 25), (30, 30)]
    assert run(opens(tmp_path, 40)) == wanted
    assert run(opens(tmp_path, 50)) == wanted


def test_recovered_rows_with_an_identity_are_stored_once_and_can_contradict(tmp_path):
    """The table has the record 25 with another content, and the record 30 as it is."""
    batches = [[(25, 25, 3)], [(26, 7, 0), (26, 7, 0)], [(26, 7, 0)], [(30, 30, 0)]]
    left_behind(tmp_path, batches, [20, 25, 30])
    wanted = [(20, 20), (20, 1020), (25, 25), (26, 7), (30, 30)]
    assert run(opens(tmp_path, 40, ("seq",), 1)) == wanted
    assert run(opens(tmp_path, 50, ("seq",))) == wanted

    async def main():
        dataset = live_dataset(tmp_path, LiveOnly.with_wire())
        assert await stored(dataset, 25, 25) == [(25, 25, "")]
        facts = (await dataset._snapshot()).facts
        [(name, source)] = [fact for fact in facts.items() if fact[0].startswith("conflict")]
        assert "25" in name and source.startswith("a@")

    run(main())


@pytest.mark.parametrize("stopped", [None, "before", "after"])
def test_recovered_rows_that_take_several_steps_keep_the_rows_of_a_key_together(
    tmp_path, stopped
):
    batches = [[(key, key, 200_000)] for key in (25, 25, 26, 26, 27, 27)]
    left_behind(tmp_path, batches)
    small = {"buffer_bytes": 4 * MIB}
    if stopped is not None:
        crash(STOPPED, tmp_path, stopped, "revise", small["buffer_bytes"])
    twice = [(key, key) for key in (25, 25, 26, 26, 27, 27)]
    wanted = [(20, 20), (20, 1020), *twice, (30, 30)]
    assert run(opens(tmp_path, 40, **small)) == wanted
    assert run(opens(tmp_path, 50, **small)) == wanted


def is_told_of(gaps, shard, first, last):
    keys = {key for low, high, name in gaps if name == shard for key in range(low, high + 1)}
    return {*range(first, last + 1)} <= keys


FULL = """
import asyncio, os, sys, pathlib
from live_support import *
from perper.live import Gap
from test_live_recovery import two_of_one

async def main():
    worker = LiveOnly.with_wire(live_shards=two_of_one(sys.argv[2]))
    path = pathlib.Path(sys.argv[1])
    dataset = live_dataset(path, worker, latency=3600, unpublished_bytes=100_000)
    listener = await listen(dataset)
    worker.wire.send(row(5, x="x" * 200_000), shard="a")
    await listener.until(lambda l: any(gap.reason == "overflow" for gap in l.of(Gap)))
    os._exit(7)

asyncio.run(main())
"""


def leave_notes(tmp_path, order):
    """An earlier release has left a journal that had no room for its first record, also not
    for the gap in place of it, as on a full disk. It has only the note of the gap."""
    crash(FULL, tmp_path, order)
    [path] = journals(tmp_path)
    journal, found = Journal.open(path, 1 << 30)
    journal.close()
    shutil.rmtree(path)
    path = path.with_name(journal_name(tmp_path, order))
    journal, _ = Journal.open(path, 1 << 30, 4096)
    journal.note(_to_note([_Entry.decode(*record) for record in found.records]))
    journal.close()
    assert not list(path.glob("*.wal")) and (path / "notes").exists()
    return path


async def finds_the_loss(tmp_path, order):
    worker = LiveOnly.with_wire(live_shards=two_of_one(order))
    dataset = live_dataset(tmp_path, worker, unpublished_bytes=100_000)
    listener = await listen(dataset, 0)
    for shard in order:
        worker.wire.send(row(20), progress(30), shard=shard)
    lost = Gap("default", "a", 5, 5, ("A",), "overflow")
    await listener.until(lambda l: lost in l.of(Gap))
    await until(lambda: published_through(dataset, 30))
    assert lost in await dataset.declared_gaps()
    await listener.close()
    await until(lambda: not dataset._backend._runs)


@pytest.mark.parametrize("after", ["abc", "cba", "bca"])
@pytest.mark.parametrize("before", ["abc", "cba", "bac"])
def test_a_journal_with_only_notes_is_found_in_every_order(tmp_path, before, after):
    leave_notes(tmp_path, before)
    run(finds_the_loss(tmp_path, after))
    assert [path.name for path in journals(tmp_path)] == [journal_name(tmp_path, "abc")]


def test_a_journal_with_only_notes_of_too_many_shards_is_not_passed_over(tmp_path):
    """There are too many orders to try. Nothing is lost, and the source is told what to do."""
    path = leave_notes(tmp_path, "badcfehgji")
    before = (path / "notes").read_bytes()
    with pytest.raises(ConfigurationError, match=f"{path.name}.*in that order"):
        run(finds_the_loss(tmp_path, "abcdefghij"))
    assert (path / "notes").read_bytes() == before
    run(finds_the_loss(tmp_path, "badcfehgji"))
    run(finds_the_loss(tmp_path, "abcdefghij"))
    assert len(journals(tmp_path)) == 1


# Keys that a reader of the table waits for


def test_a_reader_of_the_table_goes_on_behind_keys_that_nobody_can_fill(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        lease = await dataset.start_live()
        worker.wire.send(*(row(key) for key in range(10, 21)), progress(20))
        await until(lambda: published_through(dataset, 20))
        assert await covered(dataset) == [(10, 20)]
        listener = await listen(dataset, 0, poll_interval=0.02)
        await listener.until(lambda l: len(l.seqs) == 11)
        [missing] = listener.of(Uncaptured)
        assert (missing.partition, missing.from_key, missing.to_key) == ("default", 0, 9)
        worker.wire.send(row(21), row(25), progress(30))
        await listener.until(lambda l: 25 in l.seqs)
        assert listener.seqs == [*range(10, 22), 25]
        assert listener.of(Uncaptured) == [missing]
        await listener.close()
        await dataset.stop_live(lease)

    run(main())


@pytest.mark.parametrize("is_known, first", [(True, 10), (True, 12), (False, 25)])
def test_a_reader_of_the_table_hears_of_keys_that_a_journal_had_before_its_place(
    tmp_path, is_known, first
):
    """It was told that nobody has the first keys, and has passed them, when the rows of an
    earlier journal are stored: before the published keys or among them."""
    left_behind(tmp_path, [[(first, 1, 1)]])

    async def main():
        dataset = live_dataset(tmp_path, LiveOnly.with_wire(live_shards=two_of_one()))
        reader = await listen(dataset, 10, poll_interval=0.02)
        await reader.until(lambda l: len(l.seqs) == 3)
        assert reader.of(Uncaptured) == [Uncaptured("default", 10, 19)]
        assert not reader.of(Invalidated)
        await opens(tmp_path, 40)
        await opens(tmp_path, 50)
        async with asyncio.timeout(20):
            while not is_told(reader, first):
                await asyncio.sleep(0.01)
        [told] = reader.of(Invalidated)
        assert told.intervals == ((first, 19 if is_known else first),)
        # Whoever reads these keys again gets the row, and hears what else is missing.
        [(low, high)] = await covered(dataset)
        assert low == min(first, 20)
        again = [seq for key, seq, _ in await stored(dataset, first, high) if key == first]
        assert again == [1]
        if is_known:
            gaps = [(g.from_key, g.to_key, g.shard) for g in reader.of(Gap)]
            assert is_told_of(gaps, "a", first + 1, 19) and is_told_of(gaps, "b", first, 19)
        assert sorted(reader.seqs) == [20, 30, 1020]
        assert reader.of(Uncaptured) == [Uncaptured("default", 10, 19)]
        await reader.close()

    run(main())


@pytest.mark.parametrize("keys", [[19], [19, 20], [19, 25, 30], [20, 30]])
def test_a_reader_of_the_table_hears_once_of_a_key_that_is_stored_and_revised(tmp_path, keys):
    """The first keys are stored after the reader has passed them, and rows are added to some
    of them or of the others before it looks again."""
    left_behind(tmp_path, [[(19, 19, 1)]])

    async def main():
        worker = LiveOnly.with_wire(live_shards=two_of_one())
        dataset = live_dataset(tmp_path, worker)
        reader = await dataset.subscribe(10, poll_interval=0.02)
        given = [await anext(reader)]
        assert given == [Uncaptured("default", 10, 19)]
        while sum(event.batch.num_rows for event in given if isinstance(event, Rows)) < 3:
            given.append(await anext(reader))
        # It looks at the table again only when it is asked for the next event.
        capture = await listen(dataset)
        for shard in "ab":
            worker.wire.send(progress(40), shard=shard)
        await until(lambda: published_through(dataset, 40))
        await until(lambda: not hub_of(dataset)._late)
        added = frame(*((key, key, "") for key in keys))
        hub = hub_of(dataset)
        [rows] = _frames.to_batches(added, hub._schema)
        positions = [f"test.{key}" for key in keys]
        version = await hub._desk.revise(hub._reports(), "default", rows, positions)
        worker.wire.send(row(45), progress(45), shard="a")
        worker.wire.send(progress(45), shard="b")
        await until(lambda: published_through(dataset, 45))
        listener = Listener(reader)
        await listener.until(lambda l: l.seqs == [45])
        first, *others = listener.of(Invalidated)
        # What is stored now is told as of the version that the reader has found.
        assert first.intervals == ((19, 19),) and first.version >= version
        rest = tuple((key, key) for key in keys if key >= 20)
        assert others == ([Invalidated("default", rest, version)] if rest else [])
        await listener.close()
        await capture.close()

    run(main())


def test_a_reader_of_the_table_waits_for_keys_that_can_still_be_filled(tmp_path):
    history = {key: [row(key)[1]] for key in range(21)}
    worker = WithHistory.with_wire(history=history)

    async def main():
        dataset = live_dataset(tmp_path, worker)
        await dataset.ensure_data(10, 20)
        listener = await listen(dataset, 0, poll_interval=0.02)
        await asyncio.sleep(0.5)
        assert listener.events == []
        await dataset.ensure_data(0, 9)
        await listener.until(lambda l: len(l.seqs) == 21)
        assert listener.seqs == list(range(21))
        assert not listener.of(Uncaptured)
        await listener.close()

    run(main())


# How much a view gives


MIB = 1 << 20


def test_a_view_measures_the_rows_that_it_gives(tmp_path):
    """Large rows with one key, and in the same batches many small ones with a later key
    that is not complete. The average says that the large ones are small."""
    names = [f"s{number:02}" for number in range(16)]
    worker = LiveOnly.with_wire(live_shards=shards(**{name: ["default"] for name in names}))

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=3600, buffer_bytes=MIB)
        lease = await dataset.start_live()
        for number, name in enumerate(names):
            tiny = [(20, 1000 * number + index, "") for index in range(1, 101)]
            large = (10, 1000 * number, "x" * 100 * 1024)
            worker.wire.send(frame(large, *tiny), shard=name)
        hub = hub_of(dataset)
        await until(lambda: hub.counts["rows"] == 16 * 101)
        await until(lambda: hub._lanes["default"].watermark == 19)
        [link] = await dataset._backend.open_live(dataset, "views")
        after, seqs, count = {}, [], 0
        while True:
            view = await link.attach("views", {"default": 9}, after, MIB)
            lane = view.lanes["default"]
            assert sum(each.batch.nbytes for each in lane.rows) <= MIB
            seqs += [value["seq"] for each in lane.rows for _, value in each.rows]
            after, count = {"default": lane.last}, count + 1
            if not view.has_more:
                break
        assert count > 1
        assert sorted(seqs) == [1000 * n + index for n in range(16) for index in range(101)]
        subscription = await dataset.subscribe(10)
        given = 0
        async with asyncio.timeout(20):
            while given < 16 * 101:
                given += len(getattr(await anext(subscription), "rows", ()))
                assert subscription.held_bytes <= MIB and kept_bytes(subscription) <= MIB
        await subscription.close()
        await link.release("views")
        await dataset.stop_live(lease)

    run(main())


@pytest.mark.parametrize("room", [MIB // 4, MIB, 3 * MIB])
def test_a_view_fits_with_rows_of_all_sizes(tmp_path, room):
    """Key by key, as far as the keys are complete."""
    worker = LiveOnly.with_wire(live_shards=two_of_one())

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=3600)
        lease = await dataset.start_live()
        for number, name in enumerate("ab"):
            sizes = [(key * 7919) % 40_000 if key % 3 else 0 for key in range(100)]
            records = [(key, 1000 * number + key, "x" * size) for key, size in enumerate(sizes)]
            worker.wire.send(frame(*records), progress(99), shard=name)
        hub = hub_of(dataset)
        await until(lambda: hub._lanes["default"].watermark == 99)
        [link] = await dataset._backend.open_live(dataset, "views")
        reached, seqs = -1, []
        while True:
            view = await link.attach("views", {"default": reached}, None, room)
            lane = view.lanes["default"]
            assert sum(each.batch.nbytes for each in lane.rows) <= room
            seqs += [value["seq"] for each in lane.rows for _, value in each.rows]
            if not view.has_more:
                break
            assert lane.whole > reached
            reached = lane.whole
        assert sorted(seqs) == [1000 * number + key for number in range(2) for key in range(100)]
        await link.release("views")
        await dataset.stop_live(lease)

    run(main())


async def views_of(link, room):
    """The rows of all views from the beginning."""
    after, seqs = {}, []
    while True:
        view = await link.attach("views", {"default": 9}, after, room)
        lane = view.lanes["default"]
        assert sum(each.batch.nbytes for each in lane.rows) <= room
        seqs.append([value["seq"] for each in lane.rows for _, value in each.rows])
        if not view.has_more:
            return seqs
        after = {"default": lane.last}


@pytest.mark.parametrize("sizes", ["equal", "mixed"])
def test_a_batch_that_is_larger_than_the_buffer_is_given_in_parts(tmp_path, sizes):
    """2 MiB that came at once with one key, which is not complete."""
    worker = LiveOnly.with_wire()
    count = 256
    lengths = [8192] * count if sizes == "equal" else [16384 * (n % 2) for n in range(count)]

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=3600, buffer_bytes=MIB)
        before = await dataset.subscribe(10)
        lease = await dataset.start_live()
        worker.wire.send(frame(*((10, n, "x" * size) for n, size in enumerate(lengths))))
        hub = hub_of(dataset)
        await until(lambda: sum(e.rows.num_rows for e in hub._lanes["default"].held) == count)
        [link] = await dataset._backend.open_live(dataset, "views")
        views = await views_of(link, MIB)
        assert len(views) > 2
        assert sum(views, []) == list(range(count))
        # Many small views do the same, as long as a single row fits.
        assert sum(await views_of(link, 20_000), []) == list(range(count))
        for subscription in (before, await dataset.subscribe(10)):
            seqs = []
            async with asyncio.timeout(20):
                while len(seqs) < count:
                    event = await anext(subscription)
                    seqs += [value["seq"] for _, value in getattr(event, "rows", ())]
                    assert subscription.held_bytes <= MIB and kept_bytes(subscription) <= MIB
            assert seqs == list(range(count))
            await subscription.close()
        await link.release("views")
        await dataset.stop_live(lease)

    run(main())


def test_what_is_read_live_never_takes_more_than_the_room(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=3600, buffer_bytes=8 * MIB)
        lease = await dataset.start_live()
        [link] = await dataset._backend.open_live(dataset, "views")
        cursor = (await link.attach("views", {"default": 9}, None, MIB)).cursor
        worker.wire.send(frame(*((10, n, "x" * 8192) for n in range(256))))
        seqs = []
        while len(seqs) < 256:
            cursor, found = await link.read("views", cursor, 5, MIB)
            found = [each for each in found if isinstance(each, Rows)]
            assert sum(each.batch.nbytes for each in found) <= MIB
            seqs += [value["seq"] for each in found for _, value in each.rows]
        assert seqs == list(range(256))
        worker.wire.send(row(10, 256, "x" * 2 * MIB))
        with pytest.raises(SubscriberOverflowError, match="raise buffer_bytes"):
            await link.read("views", cursor, 5, MIB)
        _, [found] = await link.read("views", cursor, 5, 3 * MIB)  # It is still there.
        assert [value["seq"] for _, value in found.rows] == [256]
        await link.release("views")
        await dataset.stop_live(lease)

    run(main())


class Smaller:
    """A client with less room than whoever captures."""

    def __init__(self, backend, buffer_bytes):
        self._backend = backend
        self.live = replace(backend.live, buffer_bytes=buffer_bytes)

    async def open_live(self, dataset, lease):
        return await self._backend.open_live(dataset, lease)


@pytest.mark.parametrize("comes", ["before the subscription", "after it"])
@pytest.mark.parametrize("ordered", [True, False])
def test_a_client_with_less_room_gets_a_large_batch_in_parts(tmp_path, ordered, comes):
    """The batch is one event for the source, which has room for it many times. Whoever
    wants the order of the keys gets from the storage what has no room to wait for it."""
    worker, count = LiveOnly.with_wire(), 2048

    async def take(subscription, limit, wanted):
        """The rows as the subscriber gets them, up to so many, and in how many parts."""
        seqs, parts = [], 0
        async with asyncio.timeout(20):
            while len(seqs) < wanted:
                event = await anext(subscription)
                seqs += [value["seq"] for _, value in getattr(event, "rows", ())]
                parts += isinstance(event, Rows)
                assert subscription.held_bytes <= limit
                # What is read from the storage comes in the parts of its files.
                assert ordered or kept_bytes(subscription) <= limit
        return seqs, parts

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=64 * MIB)
        lease = await dataset.start_live()
        hub, log = hub_of(dataset), hub_of(dataset)._log
        batch = frame(*((10, n, "x" * 1024) for n in range(count)))
        options = {"partitions": None, "ordered": ordered, "replay": True, "poll_interval": None}
        if comes == "before the subscription":
            worker.wire.send(batch)
            await until(lambda: "default" in hub._lanes and hub._lanes["default"].held)
        few = await open_subscription(dataset, Smaller(dataset._backend, MIB), 10, **options)
        many = await dataset.subscribe(10, ordered=ordered)
        limits = {few: MIB, many: 64 * MIB}
        taking = [asyncio.ensure_future(take(*each, count)) for each in limits.items()]
        if comes == "after it":
            await until(lambda: len(log._readers) == 2)
            worker.wire.send(batch)
            await until(lambda: hub._lanes["default"].held)
        # The key is complete, and is published, only after both have taken all of it.
        await until(lambda: [cursor for cursor, _ in log._readers.values()] == [log.end] * 2)
        assert not ordered or not any(each.done() for each in taking)
        worker.wire.send(progress(10))
        (some, parts), (every, _) = await asyncio.gather(*taking)
        assert some == every == list(range(count))
        assert parts > 2 or ordered
        worker.wire.send(row(11, count), progress(11))
        for subscription, limit in limits.items():  # Both go on behind it.
            assert (await take(subscription, limit, 1))[0] == [count]
            await subscription.close()
        [event] = [e for *_, e in log._events["default"] if rows_bytes(e) > MIB]
        assert event.batch.num_rows == count
        await dataset.stop_live(lease)

    run(main())


def _one_batch(records):
    [batch] = _frames.to_batches(records, _frames.infer_schema([records]))
    return batch


def test_a_reader_goes_on_within_an_event_and_is_told_when_the_rest_is_gone():
    batch = _one_batch(frame(*((10, n, "x" * 1024) for n in range(100))))

    async def main():
        log = _Log(300_000)
        log.add(Watermark("default", 9))
        log.add(Rows("default", batch, "a"))
        log.add(Watermark("default", 10))
        cursor, seqs, others = 0, [], []
        log.follow("reader", cursor, None)
        while cursor != log.end:
            cursor, found = await log.read(cursor, 0, 10_000)
            log.follow("reader", cursor, None)
            assert sum(map(rows_bytes, found)) <= 10_000
            for event in found:
                if isinstance(event, Rows):
                    assert event.shard == "a"
                    seqs += event.batch.column("seq").to_pylist()
                else:
                    others.append((event.through_key, len(seqs)))
        assert seqs == list(range(100))
        assert others == [(9, 0), (10, 100)]
        # Whoever is within an event needs it. It goes only when there is no room at all.
        cursor, [part] = await log.read(1, 0, 10_000)
        log.follow("reader", cursor, None)
        log.add(Rows("default", batch.slice(0, 90)))
        assert (await log.read(cursor, 0, 10_000))[1][0].batch.column("seq")[0].as_py() == 9
        for _ in range(2):
            log.add(Rows("default", batch))
        assert isinstance(await log.read(cursor, 0, 10_000), Lagged)
        assert part.batch.num_rows == 9

    run(main())


@pytest.mark.parametrize("comes", ["before the subscription", "after it"])
def test_a_row_that_is_larger_than_the_buffer_is_an_overflow(tmp_path, comes):
    """A row cannot be given in parts, so the subscriber is told, whatever came before."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=3600, buffer_bytes=MIB)
        lease = await dataset.start_live()
        hub, records = hub_of(dataset), [row(10, 1), row(10, 2, "x" * 2 * MIB), row(10, 3)]

        def has_all():
            return sum(entry.rows.num_rows for entry in hub._lanes["default"].held) == 3

        if comes == "before the subscription":
            worker.wire.send(*records)
            await until(has_all)
        subscription = await dataset.subscribe(10)
        if comes == "after it":
            worker.wire.send(*records)
        seqs = []
        with pytest.raises(SubscriberOverflowError, match="raise buffer_bytes"):
            async with asyncio.timeout(20):
                while True:
                    event = await anext(subscription)
                    seqs += [value["seq"] for _, value in getattr(event, "rows", ())]
                    assert subscription.held_bytes <= MIB and kept_bytes(subscription) <= MIB
        assert seqs in ([], [1])
        await subscription.close()
        await until(has_all)  # The subscriber was told before the last row came.
        [link] = await dataset._backend.open_live(dataset, "views")
        with pytest.raises(SubscriberOverflowError, match="raise buffer_bytes"):
            await views_of(link, MIB)
        assert sum(await views_of(link, 3 * MIB), []) == [1, 2, 3]
        await link.release("views")
        await dataset.stop_live(lease)

    run(main())
