"""What several links, late batches, slow readers and long reports have lost or held up."""

import asyncio
import time
from collections import Counter

import pandas as pd
import pytest
from live_support import (
    LiveOnly,
    WithHistory,
    listen,
    live_dataset,
    progress,
    published_through,
    row,
    shards,
    stored,
    tick,
    until,
)
from support import run

from perper import LocalBackend
from perper._aio import merged
from perper.errors import ConflictingContentError
from perper.live import Gap, Invalidated, LiveConfig, LiveRows, Rows, Watermark
from perper.live.events import Published


def hub_of(dataset):
    [current] = dataset._backend._runs.values()
    return current._live


def report_gap(from_key, to_key):
    return lambda context: context.report_gap(from_key, to_key)


class PartLink:
    """One partition of a hub."""

    def __init__(self, link, partition):
        self._link = link
        self.partitions = [partition]

    def __getattr__(self, name):
        return getattr(self._link, name)


class LinkPerPartition(LocalBackend):
    """Reaches every partition by a link of its own, as a cluster does for shards
    that have none in common."""

    async def open_live(self, dataset, lease):
        [link] = await super().open_live(dataset, lease)
        return [PartLink(link, partition) for partition in link.partitions]


def two_links(tmp_path, worker, **options):
    settings = {"linger": 0.05, "retry_delay": 0.05, "restart_delay": 0.01, **options}
    live = LiveConfig(str(tmp_path / "journal"), **settings)
    return live_dataset(tmp_path, worker, backend=LinkPerPartition(live=live))


def frame(*records):
    """Records that come at once, as (key, seq, x)."""
    keys, numbers, texts = zip(*records, strict=True)
    return pd.DataFrame({"key": keys, "seq": numbers, "x": texts})


def told_of(events, partition, key):
    """How a reader has heard of the late row 777 or of its key."""
    found = []
    for event in events:
        if isinstance(event, Invalidated) and event.partition == partition:
            found += [event for low, high in event.intervals if low <= key <= high]
        if isinstance(event, Rows) and event.partition == partition:
            found += [event for _, value in event.rows if value["seq"] == 777]
    return found


# Late rows while the storage is read


def test_a_late_row_is_told_while_two_partitions_are_read(tmp_path):
    """The partition "y" hears of a late row and looks at the table while "x" is still being
    read from an earlier version. What the table has for "x" by then is not lost for it."""
    worker = LiveOnly.with_wire(live_shards=shards(x=["x"], y=["y"]))

    async def main():
        dataset = two_links(tmp_path, worker)
        keeper = await listen(dataset, 1)
        for last in range(10, 130, 10):  # Several files, so "x" is read in several steps.
            for name in "xy" if last == 10 else "x":
                worker.wire.send(row(last - 9), progress(last), shard=name)
                await until(lambda n=name, k=last: published_through(dataset, k, n))
        reader = await dataset.subscribe(1)
        seen = []
        for kind, name in ((Watermark, "y"), (Rows, "x")):
            while not any(isinstance(e, kind) and e.partition == name for e in seen):
                seen.append(await anext(reader))
        # The version that "x" is read from does not have the first one.
        for name in "xy":
            worker.wire.send(row(5, 777), shard=name)

            async def is_stored(name=name):
                return (5, 777, "") in await stored(dataset, 1, 9, [name])

            await until(is_stored)
        await asyncio.sleep(0.3)  # Nobody takes anything from "x" while "y" hears of it.
        worker.wire.send(row(145), progress(150), shard="x")
        async with asyncio.timeout(20):
            for last in (150, 200):  # When it has the second one, it had to hear of the row.
                while not any(isinstance(e, Watermark) and e.through_key == last for e in seen):
                    seen.append(await anext(reader))
                worker.wire.send(row(195), progress(200), shard="x")
        assert told_of(seen, "x", 5) and told_of(seen, "y", 5)
        await reader.close()
        await keeper.close()

    run(main())


def test_a_late_row_is_told_when_the_table_is_ahead_of_the_reader(tmp_path):
    """The reader hears of the first late row when the table has another one already, for
    keys of which it does not know yet that they are published."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        keeper = await listen(dataset)
        reader = await dataset.subscribe(1)
        worker.wire.send(row(1), row(5), progress(10))
        await until(lambda: published_through(dataset, 10))
        seen = []
        while not any(isinstance(e, Watermark) and e.through_key == 10 for e in seen):
            seen.append(await anext(reader))

        async def is_stored(key, seq):
            return (key, seq, "") in await stored(dataset, 1, key)

        worker.wire.send(row(5, 6))
        await until(lambda: is_stored(5, 6))
        worker.wire.send(row(15), progress(20))
        await until(lambda: published_through(dataset, 20))
        worker.wire.send(row(15, 777))
        await until(lambda: is_stored(15, 777))
        worker.wire.send(row(25), progress(30))
        async with asyncio.timeout(20):
            while not any(isinstance(e, Watermark) and e.through_key == 30 for e in seen):
                seen.append(await anext(reader))
            while not told_of(seen, "default", 15):
                seen.append(await anext(reader))
        assert told_of(seen, "default", 5)
        await reader.close()
        await keeper.close()

    run(main())


@pytest.mark.parametrize("held_at", ["x", "y"])
def test_a_late_row_is_told_when_more_is_given_during_a_look_at_the_table(tmp_path, held_at):
    """One link looks at the table and is held up, as the subscriber takes its event. The
    link of "y" looks meanwhile, and only then it hears that the keys 11 to 20 are
    published, in a version that does not have their late row."""
    worker = LiveOnly.with_wire(live_shards=shards(x=["x"], y=["y"]))

    async def main():
        dataset = two_links(tmp_path, worker)
        keeper = await listen(dataset, 1)
        reader = await dataset.subscribe(1)  # The test moves its links one by one.
        follower = reader._follower

        async def version():
            return (await dataset._snapshot(pins=False)).version

        async def publish(name, last):
            worker.wire.send(row(last - 9), progress(last), shard=name)
            await until(lambda: published_through(dataset, last, name))
            return Published(name, last, await version())

        async def add_late(name, key):
            worker.wire.send(row(key, 777), shard=name)

            async def is_stored():
                return (key, 777, "") in await stored(dataset, key, key, [name])

            await until(is_stored)

        async def look():
            return [event async for event in follower._find_revisions()]

        for name in "xy":
            follower._hear(await publish(name, 10))
        delayed = await publish("y", 20)
        await add_late("y", 15)
        assert await look() == []  # Nobody was given the key 15 yet.
        assert delayed.version < await version()
        await add_late(held_at, 5)
        looking = follower._find_revisions()
        seen = [await anext(looking)]
        assert told_of(seen, held_at, 5)
        seen += await look()
        follower._hear(delayed)
        seen += [event async for event in looking]
        seen += await look()
        assert len(told_of(seen, "y", 15)) == 1
        assert len(told_of(seen, held_at, 5)) == 1
        assert await look() == []
        await reader.close()
        await keeper.close()

    run(main())


# Late rows in one batch


@pytest.mark.parametrize("together", [True, False])
@pytest.mark.parametrize("identity", [("seq",), ()])
def test_equal_late_rows_are_stored_alike_in_any_batches(tmp_path, identity, together):
    """With an identity they are one record. Without one each of them counts."""
    worker = LiveOnly.with_wire(identity=identity)

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(5), progress(100))
        await until(lambda: published_through(dataset, 100))
        if together:
            worker.wire.send(frame((50, 7, "same"), (50, 7, "same")))
        else:
            worker.wire.send(row(50, 7, "same"))
            await until(lambda: published_late(dataset, 1))
            worker.wire.send(row(50, 7, "same"))
        await until(lambda: hub_of(dataset).counts["rows"] == 3)
        await until(lambda: published_late(dataset, 1))
        worker.wire.send(row(150), progress(200))
        await until(lambda: published_through(dataset, 200))
        assert await stored(dataset, 50, 50) == [(50, 7, "same")] * (1 if identity else 2)
        assert hub_of(dataset).counts["conflicting_records"] == 0
        await listener.close()

    async def published_late(dataset, count):
        return not hub_of(dataset)._late and len(await stored(dataset, 50, 50)) >= count

    run(main())


@pytest.mark.parametrize("together", [True, False])
def test_late_rows_that_contradict_each_other_are_a_conflict_in_any_batches(tmp_path, together):
    worker = LiveOnly.with_wire(identity=("seq",))

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(5), progress(100))
        await until(lambda: published_through(dataset, 100))
        if together:
            worker.wire.send(frame((50, 7, "same"), (50, 7, "conflict"), (50, 8, "other")))
        else:
            worker.wire.send(row(50, 7, "same"), row(50, 8, "other"))
            await until(lambda: has_both(dataset))
            worker.wire.send(row(50, 7, "conflict"))
        await until(lambda: has_both(dataset))
        await until(lambda: hub_of(dataset).counts["rows"] == 4)
        worker.wire.send(row(150), progress(200))
        await until(lambda: published_through(dataset, 200))
        assert sorted(await stored(dataset, 50, 50)) == [(50, 7, "same"), (50, 8, "other")]
        assert hub_of(dataset).counts["conflicting_records"] == 1
        facts = (await dataset._snapshot()).facts
        assert len([name for name in facts if name.startswith("conflict")]) == 1
        await listener.close()

    async def has_both(dataset):
        return not hub_of(dataset)._late and len(await stored(dataset, 50, 50)) >= 2

    run(main())


@pytest.mark.parametrize("x", ["a", "b", "c"])
def test_a_late_row_contradicts_a_record_with_two_contents(tmp_path, x):
    """An earlier release has stored both. Nothing says that one of them is right, so it is
    as in a fill, see ``test_a_record_with_two_contents_in_the_table_is_no_match``."""
    worker = LiveOnly.with_wire(identity=("seq",))

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(5), progress(100))
        await until(lambda: published_through(dataset, 100))
        both = [(50, 7, "a"), (50, 7, "b")]
        await dataset._backend.add_late(dataset, "default", frame(*both), "earlier", {})
        worker.wire.send(row(50, 7, x), row(50, 8, "other"))
        await until(lambda: has_other(dataset))
        assert sorted(await stored(dataset, 50, 50)) == [*both, (50, 8, "other")]
        assert hub_of(dataset).counts["conflicting_records"] == 1
        worker.wire.send(row(150), progress(200))
        await until(lambda: published_through(dataset, 200))
        facts = (await dataset._snapshot()).facts
        assert len([name for name in facts if name.startswith("conflict")]) == 1
        await listener.close()

    async def has_other(dataset):
        return (50, 8, "other") in await stored(dataset, 50, 50)

    run(main())


@pytest.mark.parametrize("x", ["a", "b", "c"])
def test_live_records_do_not_go_on_from_one_with_two_contents(tmp_path, x):
    """The history has published both, and the live records meet it there."""
    history = {key: [row(key)[1]] for key in range(90, 100)}
    worker = WithHistory.with_wire(history=history, identity=("seq",))

    async def main():
        dataset = live_dataset(tmp_path, worker)
        await dataset.ensure_data(90, 100)
        both = [(100, 7, "a"), (100, 7, "b")]
        await dataset._backend.add_late(dataset, "default", frame(*both), "earlier", {})
        reader = await listen(dataset, 95)
        worker.wire.send(row(100, 7, x), row(101), row(102))
        with pytest.raises(ConflictingContentError, match=r"\(100, .*7.*\).*'default'"):
            await reader.until(lambda l: 101 in l.seqs)
        assert await stored(dataset, 100, 100) == both
        facts = (await dataset._snapshot()).facts
        assert len([name for name in facts if name.startswith("conflict")]) == 1
        await reader.subscription.close()

    run(main())


# The end of a reader


def test_a_busy_reader_of_two_links_closes_at_once(tmp_path):
    worker = LiveOnly.with_wire(live_shards=shards(x=["x"], y=["y"]))

    async def main():
        dataset = two_links(tmp_path, worker)
        reader = await dataset.subscribe(1)
        for key in range(1, 60):
            for name in "xy":
                worker.wire.send(row(key), progress(key), shard=name)
        async with asyncio.timeout(20):
            while not isinstance(await anext(reader), Rows):
                pass
        await asyncio.sleep(0.3)  # Both have more, and there is room for one of them.
        begin = time.monotonic()
        async with asyncio.timeout(2):
            await reader.close()
        assert time.monotonic() - begin < 2
        await until(lambda: not dataset._backend._runs)  # No lease is left.
        assert sorted(worker.wire.closed) == ["x", "y"]

    run(main())


@pytest.mark.parametrize("taken", [1, 2, 5])
def test_whoever_leaves_merged_sources_ends_all_of_them(taken):
    ended = []

    async def numbers(name):
        try:
            number = 0
            while True:
                await asyncio.sleep(0)
                yield name, number
                number += 1
        finally:
            ended.append(name)

    async def main():
        items = merged([numbers("a"), numbers("b"), numbers("c")])
        found = [await anext(items) for _ in range(taken)]
        await asyncio.sleep(0.02)  # All of them wait for room.
        async with asyncio.timeout(2):
            await items.aclose()
        assert len(found) == taken and sorted(ended) == ["a", "b", "c"]

    run(main())


def test_merged_sources_give_everything_and_then_the_error():
    async def some(name, count, error=None):
        for number in range(count):
            yield name, number
        if error is not None:
            raise error

    async def main():
        items = merged([some("a", 5), some("b", 3)])
        found = Counter([name async for name, _ in items])
        assert found == {"a": 5, "b": 3}
        with pytest.raises(LookupError, match="broken"):
            async for _ in merged([some("a", 2, LookupError("broken"))]):
                pass

    run(main())


# The order of the watermarks


def test_a_late_publication_does_not_move_the_watermark_back(tmp_path):
    """The reader has no room for the keys from 101 on. The storage gets to 10 only then,
    and everything up to 100 was complete before."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=65_536, latency=0.02)
        listener = await listen(dataset, 1, ordered=True)
        worker.wire.send(row(1), progress(1))
        await until(lambda: published_through(dataset, 1))
        publishing = hub_of(dataset)._desk._publishing
        async with publishing:
            worker.wire.send(row(5), progress(10))
            await until(lambda: len(publishing._waiters or ()) == 1)
            worker.wire.send(row(50), progress(100))
            await listener.until(lambda l: marks(l)[-1:] == [100])
            for number in range(40):
                worker.wire.send(row(101, 1000 + number, "x" * 1000))
            ordering = listener.subscription._ordering
            await until(lambda: ordering._queues["default"].dropped is not None)
        worker.wire.send(progress(200))
        await listener.until(lambda l: marks(l)[-1:] == [200])
        assert marks(listener) == sorted(marks(listener))
        assert listener.seqs == [1, 5, 50, *range(1000, 1040)]
        await listener.close()

    def marks(listener):
        return [event.through_key for event in listener.of(Watermark)]

    run(main())


# Many losses


def far(count):
    """Keys that do not follow each other."""
    return list(range(2, 2 * count + 1, 2))


async def lost_keys(dataset):
    gaps = [gap for gap in await dataset.declared_gaps() if gap.reason == "source"]
    return sorted(key for gap in gaps for key in range(gap.from_key, gap.to_key + 1))


def test_a_thousand_losses_at_once_stay_within_the_inbox(tmp_path):
    """The source reports them without a pause, so nothing can hold it back."""
    worker = LiveOnly.with_wire()
    sizes = []

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=65_536)
        listener = await listen(dataset)
        worker.wire.send(row(1), progress(1))
        await until(lambda: published_through(dataset, 1))
        inbox = hub_of(dataset)._inbox

        def report_all(context):
            for key in far(1000):
                context.report_gap(key, key)
                sizes.append(inbox._bytes)

        worker.wire.send(report_all, row(3000), progress(3001))
        await until(lambda: published_through(dataset, 3001), 60)
        assert len(sizes) == 1000 and max(sizes) <= 65_536
        assert await lost_keys(dataset) == far(1000)
        told = {(key, key) for key in far(1000)}
        await listener.until(lambda l: {(g.from_key, g.to_key) for g in l.of(Gap)} == told)
        assert (len(inbox._entries), inbox._bytes) == (0, 0)
        await listener.close()

    run(main(), 150)


class Reporter(LiveOnly):
    """Reports losses one by one, and gives way to others after each of them."""

    count = 600
    reported = 0
    pause_ends = "at once"

    async def _pause(self):
        """A pause can also end with an error that the source knows how to handle."""
        if self.pause_ends == "at once":
            await asyncio.sleep(0)
        elif self.pause_ends == "with an error":
            failing = asyncio.get_running_loop().create_future()
            asyncio.get_running_loop().call_soon(failing.set_exception, LookupError())
            with pytest.raises(LookupError):
                await failing
        else:
            with pytest.raises(TimeoutError):
                async with asyncio.timeout(0):
                    await self.wire.queues["never"].get()

    async def _retrieve_live(self, cancellation_event):
        yield row(1)
        self.context.report_progress(1)
        await self.wire.queues["begin"].get()
        for key in far(self.count):
            self.context.report_gap(key, key)
            type(self).reported += 1
            await self._pause()
        yield row(5000)
        self.context.report_progress(5001)
        await self.wire.queues["end"].get()


@pytest.mark.parametrize("pause_ends", ["at once", "with an error", "at a time limit"])
def test_a_source_with_many_losses_waits_for_room(tmp_path, pause_ends):
    """Nobody takes from the inbox. So the source stops at one of its own pauses, and every
    loss is declared once there is room."""
    worker = Reporter.with_wire(pause_ends=pause_ends)

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=4096)
        listener = await listen(dataset)
        await until(lambda: published_through(dataset, 1))
        inbox, writing = hub_of(dataset)._inbox, hub_of(dataset)._writing
        async with writing:  # So nobody takes from the inbox for a while.
            worker.wire.send(None, shard="begin")
            await until(lambda: inbox._bytes >= 4096)
            await asyncio.sleep(0.2)
            assert inbox._bytes <= 4096 + 256
            assert worker.reported < worker.count
        await until(lambda: published_through(dataset, 5001), 60)
        assert await lost_keys(dataset) == far(worker.count)
        await listener.close()

    run(main())


class Leaver(LiveOnly):
    """The shard "a" fills the inbox with losses. When it is ended, it says goodbye, which
    takes several pauses."""

    live_shards = shards(a=["a"], b=["b"])
    pauses = 0
    has_begun = False
    goodbyes = 0

    async def _retrieve_live(self, cancellation_event):
        if self.context.shard == "b":
            async for item in super()._retrieve_live(cancellation_event):
                yield item
            return
        yield row(1)
        await self.wire.queues["begin"].get()
        self.context.report_gap(2, 2)
        type(self).has_begun = True
        await self.wire.queues["go on"].get()
        try:
            for key in far(600)[1:]:
                self.context.report_gap(key, key)
            for _ in range(self.pauses):
                await asyncio.sleep(0)
            await self.wire.queues["never"].get()
        finally:
            for key in (2001, 2003, 2005):
                await asyncio.sleep(0.01)
                self.context.report_gap(key, key)
            type(self).goodbyes += 1


@pytest.mark.parametrize("pauses", [0, 1])  # Whether it waits for room when it is ended.
@pytest.mark.parametrize("ends", ["fails", "is left"])
def test_a_source_that_says_goodbye_ends_with_a_full_inbox(tmp_path, ends, pauses):
    """Nobody takes anything from the inbox any more after a failure."""
    worker = Leaver.with_wire(pauses=pauses)

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=4096)
        listener = await listen(dataset)
        await listener.until(lambda l: l.seqs == [1])
        hub = hub_of(dataset)
        async with hub._writing:  # So the journal takes a while.
            worker.wire.send(None, shard="begin")
            await until(lambda: worker.has_begun and not hub._inbox._entries)
            worker.wire.send(None, shard="go on")
            await until(lambda: hub._inbox._bytes > 4096)
            await asyncio.sleep(0.05)
            if ends == "fails":
                worker.wire.send(LiveRows("nowhere", row(1)), shard="b")
                await until(lambda: not dataset._backend._runs, 5)
                assert worker.goodbyes == 1
        if ends == "fails":
            with pytest.raises(ValueError, match="nowhere"):
                await listener.task
            await listener.subscription.close()
        else:
            async with asyncio.timeout(20):
                await listener.close()
            await until(lambda: not dataset._backend._runs)
            assert worker.goodbyes == 1
        assert sorted(worker.wire.closed) == ["a", "b"]

    run(main())


def failing(count):
    """Steps of a source that reports a loss and fails at once, each time it is started."""
    return [step for key in far(count) for step in (report_gap(key, key), ConnectionError())]


def test_a_source_that_fails_again_and_again_waits_for_room(tmp_path):
    """It never pauses itself. So it is not started again while nobody takes from the inbox,
    and then it goes on until every loss is declared."""
    worker, count = LiveOnly.with_wire(), 300

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=4096, restart_delay=0.001)
        listener = await listen(dataset)
        worker.wire.send(row(1), progress(1))
        await until(lambda: published_through(dataset, 1))
        hub = hub_of(dataset)
        async with hub._writing:  # So nobody takes from the inbox for a while.
            worker.wire.send(*failing(count), row(5000), progress(5001))
            await until(lambda: hub._inbox._bytes >= 4096)
            started = len(worker.wire.opened)
            await asyncio.sleep(0.5)
            assert hub._inbox._bytes <= 4096 + 256
            assert len(worker.wire.opened) == started < count
        await until(lambda: published_through(dataset, 5001), 60)
        assert len(worker.wire.opened) == count + 1
        assert hub.counts["worker_failures"] == count
        assert await lost_keys(dataset) == far(count)
        assert (len(hub._inbox._entries), hub._inbox._bytes) == (0, 0)
        await listener.close()

    run(main())


@pytest.mark.parametrize("ends", ["fails", "is left"])
def test_a_source_that_waits_to_be_started_again_ends_at_once(tmp_path, ends):
    worker = LiveOnly.with_wire(live_shards=shards(a=["a"], b=["b"]))

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=4096, restart_delay=0.001)
        listener = await listen(dataset)
        worker.wire.send(row(1), progress(1), shard="a")
        await until(lambda: published_through(dataset, 1, "a"))
        hub = hub_of(dataset)
        async with hub._writing:
            worker.wire.send(*failing(300), shard="a")
            await until(lambda: hub._inbox._bytes >= 4096)
            await asyncio.sleep(0.1)
            started = hub.counts["worker_failures"]
            if ends == "fails":  # Nobody takes anything from the inbox any more.
                worker.wire.send(LiveRows("nowhere", row(1)), shard="b")
                await until(lambda: not dataset._backend._runs, 5)
            else:
                closing = asyncio.ensure_future(listener.close())
                await until(hub._stop.is_set)
        if ends == "fails":
            with pytest.raises(ValueError, match="nowhere"):
                await listener.task
            await listener.subscription.close()
        else:
            async with asyncio.timeout(20):
                await closing
            await until(lambda: not dataset._backend._runs)
            assert await lost_keys(dataset) == far(started)
        assert hub.counts["worker_failures"] == started < 300
        assert sorted(worker.wire.closed) == sorted(worker.wire.opened)

    run(main())


def told_steps(count):
    """Ticks of clocks that never agree by a nanosecond, so all but the first tell a step."""
    return [tick(at * 1_000_000 + at % 2, at * 1_000_000) for at in range(1, count + 1)]


async def step_facts(dataset):
    facts = (await dataset._snapshot()).facts
    return {int(name.split("/")[-1]) for name in facts if name.startswith("clock-step/a/")}


class Ticker(LiveOnly):
    """The shard "a" says a step of its clock before each of its pauses, or each time it is
    started before it fails, or while it still opens its resources."""

    live_shards = shards(a=["a"], b=["b"])
    count = 300
    said = 0
    begins = "a pause"

    async def _initialize(self):
        if self.context.shard == "a" and self.begins == "its opening":
            await self._tick()

    async def _retrieve_live(self, cancellation_event):
        if self.context.shard == "a" and self.begins != "its opening":
            await self._tick()
        async for item in super()._retrieve_live(cancellation_event):
            yield item

    async def _tick(self):
        if not self.said:
            await self.wire.queues["begin"].get()
        for step in told_steps(self.count)[self.said :]:
            step(self.context)
            type(self).said += 1
            if self.begins == "a retry":
                raise ConnectionError
            await asyncio.sleep(0)


async def with_steps(tmp_path, worker):
    options = {"buffer_bytes": 4096, "restart_delay": 0.001, "clock_tolerance": 0}
    dataset = live_dataset(tmp_path, worker, **options)
    listener = await listen(dataset)
    worker.wire.send(row(1), progress(1), shard="b")
    await until(lambda: published_through(dataset, 1, "b"))
    return dataset, listener, hub_of(dataset)


async def held_back(hub, worker):
    """Waits until the shard "a" is held back. Returns how many steps it has said."""
    worker.wire.send(None, shard="begin")
    await until(lambda: hub._inbox._bytes >= 4096)
    said = worker.said
    await asyncio.sleep(0.3)
    assert worker.said == said < worker.count
    assert hub._inbox._bytes <= 4096 + 256
    return said


@pytest.mark.parametrize("begins", ["a pause", "a retry", "its opening"])
def test_a_source_whose_clock_steps_again_and_again_waits_for_room(tmp_path, begins):
    """Another shard goes on meanwhile. Every step is told once there is room."""
    worker = Ticker.with_wire(begins=begins)

    async def main():
        dataset, listener, hub = await with_steps(tmp_path, worker)
        async with hub._writing:  # So nobody takes from the inbox for a while.
            said = await held_back(hub, worker)
            for key in range(2, 50):  # Each of them after a pause of "b".
                worker.wire.send(progress(key), shard="b")
                await until(lambda: worker.wire.queues["b"].empty(), 5)
            assert hub._shards["b"].heard.closed == 49
            assert hub._inbox._bytes <= 4096 + 2 * 256
            assert worker.said == said
        steps = {at * 1_000_000 + at % 2 for at in range(2, worker.count + 1)}

        async def all_are_told():
            return await step_facts(dataset) == steps

        await until(all_are_told, 60)
        await until(lambda: published_through(dataset, 49, "b"))
        assert hub.counts["clock_steps"] == len(steps)
        assert hub.counts["worker_failures"] == (worker.count if begins == "a retry" else 0)
        inbox = hub._inbox
        assert (len(inbox._entries), inbox._bytes, inbox._said.total()) == (0, 0, 0)
        await listener.close()

    run(main())


@pytest.mark.parametrize("begins", ["a pause", "a retry", "its opening"])
@pytest.mark.parametrize("ends", ["fails", "is left"])
def test_a_source_that_waits_with_steps_of_its_clock_ends_at_once(tmp_path, ends, begins):
    worker = Ticker.with_wire(begins=begins)

    async def main():
        dataset, listener, hub = await with_steps(tmp_path, worker)
        async with hub._writing:
            said = await held_back(hub, worker)
            if ends == "fails":  # Nobody takes anything from the inbox any more.
                worker.wire.send(LiveRows("nowhere", row(1)), shard="b")
                await until(lambda: not dataset._backend._runs, 5)
            else:
                closing = asyncio.ensure_future(listener.close())
                await until(hub._stop.is_set)
        if ends == "fails":
            with pytest.raises(ValueError, match="nowhere"):
                await listener.task
            await listener.subscription.close()
        else:
            async with asyncio.timeout(20):
                await closing
            await until(lambda: not dataset._backend._runs)
            assert len(await step_facts(dataset)) == said - 1
        assert worker.said == said
        assert worker.wire.closed.count("a") == (said if begins == "a retry" else 1)

    run(main())


# Rows that are not in the order of their keys


@pytest.mark.parametrize("read_again", [False, True])
def test_a_frame_that_does_not_begin_with_its_least_key_loses_nothing(tmp_path, read_again):
    """The keys through 199 are complete when it comes, so the row at 100 is published
    before the one at 200. With ``read_again`` the history is read up to 150 before."""
    worker = LiveOnly.with_wire()
    if read_again:
        worker = WithHistory.with_wire(history={5: [row(5)[1]]})

    def unordered(context):
        keys = [context.receive_key(key, key) for key in (100, 200)]
        return frame((keys[1], 2, ""), (keys[0], 1, ""))

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=3600)
        listener = await listen(dataset, 5)
        worker.wire.send(lambda context: row(context.receive_key(5, 5)), tick(6, 6))
        await listener.until(lambda l: l.seqs == [5])
        hub = hub_of(dataset)
        await until(lambda: hub._lanes["default"].watermark == 5)
        await until(lambda: hub._lanes["default"].base is None)
        await hub._publish_now()
        worker.wire.send(unordered)
        await listener.until(lambda l: len(l.seqs) == 3)
        if read_again:
            worker.wire.send(report_gap(20, 150))
            await until(lambda: (hub._lanes["default"].published or 0) >= 150)
        worker.wire.send(tick(301, 301))
        await until(lambda: hub._lanes["default"].watermark == 300)
        await hub._publish_now()
        await until(lambda: published_through(dataset, 300))
        await until(lambda: not hub._late)
        assert await stored(dataset, 6, 300) == [(100, 1, ""), (200, 2, "")]
        await listener.close()

    run(main())
