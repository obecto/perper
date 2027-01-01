"""Live capture: early delivery, publication, watermarks, gaps and late rows."""

import ast
import asyncio
import contextlib
import json
import random
import shutil
import subprocess
import sys
from collections import Counter
from dataclasses import replace
from pathlib import Path

import pandas as pd
import pyarrow as pa
import pytest
from live_support import (
    END,
    Listener,
    LiveOnly,
    WithHistory,
    at,
    covered,
    fill_journal,
    kept_bytes,
    leave,
    listen,
    live_dataset,
    outage,
    progress,
    published_through,
    reconnect,
    row,
    shards,
    stored,
    tick,
    until,
)
from support import run

from perper import LocalBackend, _core, _frames
from perper.catalog import DatasetResolver
from perper.dataset import MaintenanceConfig
from perper.dataset.local import _RESTS
from perper.errors import ConfigurationError, ConflictingContentError, FencedError
from perper.live import (
    Ended,
    Gap,
    Interrupted,
    Invalidated,
    LiveConfig,
    LiveRows,
    Rows,
    SubscriberOverflowError,
    Uncaptured,
    Watermark,
)
from perper.live.clock import ClockStep
from perper.live.events import fact_name, gaps_among
from perper.live.hub import (
    _GROUP,
    _MOST_SPANS,
    Lagged,
    LiveHub,
    LiveRest,
    _Entry,
    _few_spans,
    _Log,
    _Marks,
)
from perper.live.journal import _STATE, _framed
from perper.live.link import LinkLost
from perper.live.ranges import RANGE_BYTES


def test_a_record_is_given_before_it_is_published(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=3600)
        first = await listen(dataset)
        second = await listen(dataset)
        worker.wire.send(row(1), row(2))
        await first.until(lambda l: l.seqs == [1, 2])
        await second.until(lambda l: l.seqs == [1, 2])
        assert await dataset._snapshot() is None or await covered(dataset) == []
        assert worker.wire.opened == ["default"]  # One source for both.
        await first.close()
        worker.wire.send(row(3))
        await second.until(lambda l: l.seqs == [1, 2, 3])
        await second.close()
        await until(lambda: worker.wire.closed == ["default"])
        # What was complete is published at the end.
        await until(lambda: not dataset._backend._runs)
        assert await covered(dataset) == [(1, 2)]

    run(main())


def test_the_end_of_the_source_completes_its_last_key(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=3600)
        listener = await listen(dataset)
        worker.wire.send(row(1), row(2), END)
        await listener.until(lambda l: l.of(Ended))
        assert await stored(dataset, 1, 2) == [(1, 1, ""), (2, 2, "")]
        await listener.close()

    run(main())


def test_from_history_to_live_without_a_gap_or_a_repetition(tmp_path):
    # The key 100 is cut in two: some of its records came before the connection.
    history = {key: [row(key)[1]] for key in range(100)}
    history[100] = [{"seq": seq, "x": "h"} for seq in (100, 101, 102)]
    history[101] = [{"seq": 103, "x": "h"}]
    worker = WithHistory.with_wire(history=history, identity=("seq",))

    async def main():
        dataset = live_dataset(tmp_path, worker)
        worker.wire.send(row(100, 101, "h"), row(100, 102, "h"))
        listener = await listen(dataset, 50)
        await listener.until(lambda l: len(l.seqs) == 52)
        assert listener.seqs == [*range(50, 100), 101, 102]
        worker.wire.send(row(101, 103, "h"))
        await listener.until(lambda l: len(l.seqs) == 54)
        # The record that nobody had seen live comes with the history.
        assert sorted(listener.seqs) == list(range(50, 104))
        history[102] = [{"seq": 104, "x": "h"}]
        worker.wire.send(row(102, 104, "h"), row(103, 105, "h"))
        await listener.until(lambda l: len(l.seqs) == 56)
        assert not listener.of(Gap) and not listener.of(Invalidated)
        await until(lambda: published_through(dataset, 102))
        assert [seq for _, seq, _ in await stored(dataset, 50, 102)] == list(range(50, 105))
        # The live keys were never asked from the history.
        assert max(to_key for _, to_key in worker.wire.ranges) == 100
        await listener.close()

    run(main())


def test_enumerate_from_reads_one_sequence(tmp_path):
    history = {key: [row(key)[1]] for key in range(10)}
    worker = WithHistory.with_wire(history=history)

    async def main():
        dataset = live_dataset(tmp_path, worker)
        worker.wire.send(row(9), row(10), row(11), END)
        found = [value["seq"] async for _, value in dataset.to_stream().enumerate_from(3)]
        assert found == list(range(3, 12))
        await dataset.close()

    run(main())


@pytest.mark.parametrize("ahead", [1, 2, 65_536])
def test_a_live_input_that_ends_empty_does_not_hide_the_history(tmp_path, monkeypatch, ahead):
    from perper.live import subscription

    monkeypatch.setattr(subscription, "_LOOK_AHEAD", ahead)
    history = {key: [row(key)[1]] for key in (1, 2, 3)}
    history |= {key: [row(key, key + n)[1] for n in (0, 1000)] for key in range(50, 60)}
    worker = WithHistory.with_wire(history=history)
    expected = [1, 2, 3, *(seq for key in range(50, 60) for seq in (key, key + 1000))]

    async def main():
        dataset = live_dataset(tmp_path, worker)
        worker.wire.send(END)
        found = [value["seq"] async for _, value in dataset.to_stream().enumerate_from(1)]
        assert found == expected
        assert worker.wire.ranges
        # Nothing at all is an answer too.
        worker.wire.send(END)
        assert [r async for r in dataset.to_stream().enumerate_from(1000)] == []
        worker.wire.send(END)
        async with await dataset.subscribe(2, ordered=True) as subscription:
            given = [event async for event in subscription]
        assert isinstance(given[-1], Ended)
        batches = [event for event in given if isinstance(event, Rows)]
        assert [value["seq"] for event in batches for _, value in event.rows] == expected[1:]
        await dataset.close()

    run(main())


@pytest.mark.parametrize("is_known", [False, True])
def test_a_contradiction_between_history_and_live_ends_the_reader(tmp_path, is_known):
    history = {key: [row(key, x="h")[1]] for key in range(101)}
    worker = WithHistory.with_wire(history=history, identity=("seq",))

    async def main():
        dataset = live_dataset(tmp_path, worker)
        if is_known:
            await dataset.ensure_data(90, 100)
        reader = await listen(dataset, 95)
        worker.wire.send(row(100, 100, "live"), row(101, 101, "live"), row(102, 102, "live"))
        with pytest.raises(ConflictingContentError, match=r"\(100, .*100.*\).*'default'"):
            await reader.until(lambda l: 101 in l.seqs)
        assert max(reader.seqs) <= 100
        assert await stored(dataset, 100, 100) == [(100, 100, "h")]
        facts = (await dataset._snapshot()).facts
        assert any(name.startswith("conflict/") for name in facts)
        await reader.subscription.close()

    run(main())


@pytest.mark.parametrize("has_journal", [False, True])
def test_a_contradiction_that_comes_again_is_refused_again(tmp_path, has_journal):
    history = {key: [row(key, x="h")[1]] for key in (1, 2, 3)}
    worker = WithHistory.with_wire(history=history, identity=("seq",))

    async def main():
        versions = []
        for _ in range(3):
            dataset = live_dataset(tmp_path, worker, journal=has_journal)
            reader = await listen(dataset, 1)
            worker.wire.send(row(3, 3, "live"), row(4, 4, "live"), row(5, 5, "live"), tick(7))
            with pytest.raises(ConflictingContentError, match=r"\(3, .*3.*\).*'default'"):
                await reader.until(lambda l: 4 in l.seqs)
            assert max(reader.seqs, default=0) <= 3
            await reader.subscription.close()
            await dataset.close()
            snapshot = await dataset._snapshot()
            assert await covered(dataset) == [(1, 3)]
            assert await stored(dataset, 1, 3) == [(key, key, "h") for key in (1, 2, 3)]
            versions.append(snapshot.version)
        # What the table says about it is written once. Afterwards every capture adds
        # one version, in which its coordinator takes the table over.
        facts = [name for name in snapshot.facts if name.startswith("conflict/")]
        assert len(facts) == 1 and versions[2] == versions[1] + 1 == versions[0] + 2

    run(main())


def test_an_ordered_reader_of_a_stalled_shard_keeps_little(tmp_path):
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["p"]))
    wire, limit = worker.wire, 16_384
    records = [row(key, key, "x" * 8192) for key in range(2, 102)]

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=limit)
        patient = await listen(dataset, 1, ordered=True)
        newest = await listen(dataset, ordered=True)
        hasty = await listen(dataset, 1, ordered=True, replay=False)
        plain = await listen(dataset)
        wire.send(row(1, 1), shard="a")
        wire.send(row(1, 1001), shard="b")
        await plain.until(lambda l: len(l.seqs) == 2)
        for number, record in enumerate(records):
            wire.send(record, shard="a")
            await plain.until(lambda l, n=number: len(l.seqs) == n + 3)
            await until(hasty.task.done)  # Later records would displace what it has to read.
            for listener in (patient, newest, hasty, plain):
                assert listener.subscription.held_bytes <= limit
        # Who cannot be served from the storage is told so.
        for listener in (newest, hasty):
            with pytest.raises(SubscriberOverflowError, match="a shard that is behind"):
                await listener.until(lambda l: 101 in l.seqs)
        assert set(patient.seqs) <= {1, 1001}
        # The others get everything in order when the shard goes on.
        wire.send(row(50, 1050), row(102, 1102), shard="b")
        wire.send(row(102, 102), row(103, 103), shard="a")
        wire.send(row(103, 1103), shard="b")
        await patient.until(lambda l: 1102 in l.seqs and 102 in l.seqs)
        keys = [key for key, _ in patient.rows]
        assert keys == sorted(keys)
        assert sorted(patient.seqs) == sorted([*range(1, 103), 1001, 1050, 1102])
        assert patient.subscription.held_bytes <= limit
        assert not patient.of(Gap)
        await patient.close()
        await plain.close()
        for listener in (newest, hasty):
            await listener.subscription.close()

    run(main())


@pytest.mark.parametrize("comes_first", ["records", "reader"])
@pytest.mark.parametrize("ordered", [True, False])
def test_a_reader_keeps_little_before_its_first_read(tmp_path, comes_first, ordered):
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["p"]))
    wire, limit = worker.wire, 16_384
    records = [row(key, key, "x" * 8192) for key in range(2, 102)]

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=limit)
        plain = await listen(dataset)
        wire.send(row(1, 1), shard="a")
        wire.send(row(1, 1001), shard="b")
        await plain.until(lambda l: len(l.seqs) == 2)

        async def send_all():
            for number, record in enumerate(records):
                wire.send(record, shard="a")
                await plain.until(lambda l, n=number: len(l.seqs) == n + 3)

        if comes_first == "records":
            await send_all()
        reader = await dataset.subscribe(ordered=ordered)
        if comes_first == "reader":
            await send_all()
        assert reader.held_bytes == kept_bytes(reader) <= limit
        # Also when the hub does not need them any more.
        wire.send(tick(200), shard="a")
        wire.send(tick(200), shard="b")
        await until(lambda: published_through(dataset, 199, "p"))
        assert reader.held_bytes == kept_bytes(reader) <= limit
        await reader.close()
        await plain.close()

    run(main())


def registered_views(monkeypatch):
    """The bytes of each view that a hub gives to who registers."""
    attach, sizes = LiveHub.attach, []

    async def measured(hub, lease, reached, *args):
        view = await attach(hub, lease, reached, *args)
        if reached is None:
            lanes = view.lanes.values()
            sizes.append(sum(r.batch.nbytes for lane in lanes for r in lane.rows or ()))
        return view

    monkeypatch.setattr(LiveHub, "attach", measured)
    return sizes


@pytest.mark.parametrize("ordered", [True, False])
@pytest.mark.parametrize("width, count", [(8192, 100), (1000, 100), (1000, 4)])
def test_a_registration_fetches_no_more_than_the_buffer(
    tmp_path, monkeypatch, ordered, width, count
):
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["p"]))
    wire, limit = worker.wire, 16_384

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=limit)
        plain = await listen(dataset)
        for key in range(1, count + 1):  # The shard "b" has nothing yet.
            wire.send(row(key, key, "x" * width), shard="a")
            await plain.until(lambda l, k=key: len(l.seqs) == k)
        sizes = registered_views(monkeypatch)
        reader = await dataset.subscribe(ordered=ordered)
        [fetched] = sizes
        fits = count * width < limit * 3 // 8
        assert (count * width < fetched) if fits else (fetched == 0)
        assert fetched <= limit
        assert reader.held_bytes == kept_bytes(reader) == fetched
        # It goes on with what is new, and has nothing of what was there before.
        key = count + 1
        wire.send(row(key, key), row(key + 1, key + 1), shard="a")
        wire.send(row(key, -key), row(key + 1, -key - 1), shard="b")
        async with asyncio.timeout(20):
            async for event in reader:
                assert reader.held_bytes <= limit
                if isinstance(event, Rows):
                    assert {abs(value["seq"]) for _, value in event.rows} <= {key, key + 1}
                    break
        await reader.close()
        await plain.close()

    run(main())


@pytest.mark.parametrize("ordered", [True, False])
def test_other_partitions_take_no_room_of_a_reader(tmp_path, monkeypatch, ordered):
    """Those that it has not chosen, at its registration and after a break."""
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["q"]))
    wire, limit = worker.wire, 16_384

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=limit, latency=3600)
        plain = await listen(dataset)
        wire.send(row(1, 1, "x" * 6100), shard="a")
        await plain.until(lambda l: len(l.seqs) == 1)
        wire.send(row(1, 1001, "x" * 32), shard="b")
        await plain.until(lambda l: len(l.seqs) == 2)
        sizes = registered_views(monkeypatch)
        reader = await dataset.subscribe(ordered=ordered, partitions=["q"])
        assert [rows.batch.nbytes for rows in plain.of(Rows)] == [6120, 52]
        assert reader.held_bytes == kept_bytes(reader) == sizes[0] == 52
        for key in range(2, 8):  # The shared buffer moves on.
            wire.send(row(key, key, "x" * 4096), shard="a")
            await plain.until(lambda l, k=key: k in l.seqs)
        wire.send(row(2, 1002), row(3, 1003), shard="b")
        found = []
        async with asyncio.timeout(20):
            async for event in reader:
                assert reader.held_bytes <= limit
                if isinstance(event, Rows):
                    assert event.partition == "q"
                    found += [value["seq"] for _, value in event.rows]
                if 1002 in found:
                    break
        assert found[0] == 1002
        await reader.close()
        await plain.close()

    run(main())


@pytest.mark.parametrize("ordered", [True, False])
def test_other_partitions_do_not_disturb_a_reader_without_replay(tmp_path, ordered):
    """Neither by what it fetches, nor by what the shared buffer has lost."""
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["q"]))
    wire, limit = worker.wire, 16_384

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=limit, latency=3600)
        plain = await listen(dataset)
        reader = await dataset.subscribe(ordered=ordered, partitions=["q"], replay=False)

        async def send(shard, *entries):
            wire.send(*entries, shard=shard)
            seqs = {entry[1]["seq"] for entry in entries if isinstance(entry, tuple)}
            await plain.until(lambda l: seqs <= set(l.seqs))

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

        await send("b", row(1, 1001, "x" * 32), progress(1))
        await send("a", row(1, 1, "x" * 4096))
        assert [rows.batch.nbytes for rows in plain.of(Rows)] == [52, 4116]
        assert await read(1) == [1001]
        # What it has not read yet is still there when the buffer moves on.
        await send("b", row(2, 1002), progress(2))
        for key in range(2, 8):
            await send("a", row(key, key, "x" * 4096))
        await send("b", row(3, 1003), progress(3))
        assert await read(2) == [1002, 1003]
        await reader.close()
        await plain.close()

    run(main())


@pytest.mark.parametrize("ordered", [True, False])
def test_one_large_record_does_not_displace_another_partition(tmp_path, ordered):
    """Together they do not fit, and nobody has read any of them."""
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["q"]))
    wire = worker.wire

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=4600, latency=3600)
        plain = await listen(dataset)
        reader = await dataset.subscribe(ordered=ordered, partitions=["q"], replay=False)

        async def first_row():
            async with asyncio.timeout(20):
                async for event in reader:
                    if isinstance(event, Rows):
                        assert event.partition == "q"
                        return event.rows

        wire.send(row(1, 1001, "x" * 32), shard="b")
        await plain.until(lambda l: l.seqs == [1001])
        wire.send(row(1, 1, "x" * 4096), shard="a")
        await plain.until(lambda l: l.seqs == [1001, 1])
        if ordered:
            wire.send(progress(1), shard="b")
            wire.send(progress(1), shard="a")
        assert [rows.batch.nbytes for rows in plain.of(Rows)] == [52, 4116]
        [(key, value)] = await first_row()
        assert (key, value["seq"]) == (1, 1001)
        await reader.close()
        await plain.close()

    run(main())


@pytest.mark.parametrize("ordered", [True, False])
def test_what_paused_subscribers_were_given_takes_no_room(tmp_path, ordered):
    """They have it, although they do not ask for more. The subscriber of the
    large record is not ordered: it could not hold so much back itself."""
    worker = LiveOnly.with_wire(live_shards=shards(**{name: [name] for name in "pqrs"}))
    wire = worker.wire

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=5000, latency=3600)
        plain = await listen(dataset)
        readers = {
            name: await dataset.subscribe(
                ordered=ordered and name != "p", partitions=[name], replay=False
            )
            for name in "pqrs"
        }

        async def send(name, size):
            count = len(plain.seqs) + 1
            wire.send(row(1, size, "x" * size), shard=name)
            await plain.until(lambda l: len(l.seqs) == count)
            if ordered:
                wire.send(progress(1), shard=name)

        for name in "qrs":
            await send(name, 32)
            assert await first_seq(readers[name]) == 32
        await send("p", 4096)
        assert [rows.batch.nbytes for rows in plain.of(Rows)] == [52, 52, 52, 4116]
        assert await first_seq(readers["p"]) == 4096
        # The others go on where they were.
        wire.send(row(2, 33), shard="q")
        if ordered:
            wire.send(progress(2), shard="q")
        assert await first_seq(readers["q"]) == 33
        for each in (plain, *readers.values()):
            await each.close()

    run(main())


async def first_seq(reader):
    """Reads one record, and then the subscriber pauses."""
    async with asyncio.timeout(20):
        async for event in reader:
            if isinstance(event, Rows):
                [(_, value)] = event.rows
                return value["seq"]


@pytest.mark.parametrize("has_more", [True, False])
def test_a_subscriber_that_needs_another_view_keeps_nothing(tmp_path, has_more):
    """While it fetches what it lacks, it takes no room from the others."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=3600 if has_more else 0.05)
        plain = await listen(dataset)
        for key in (1, 2):
            worker.wire.send(row(key, key, "x" * 100))
        await plain.until(lambda l: l.seqs == [1, 2])
        [link] = plain.subscription._follower._links
        hub = link._hub
        if not has_more:
            await until(lambda: hub._lanes["default"].readable_through == 1)
        room = 200 if has_more else None
        view = await hub.attach("late", {"default": 0}, {}, room)
        assert view.has_more == has_more
        assert (view.lanes["default"].rows is None) == (not has_more)
        assert "late" not in hub._log._readers
        view = await hub.attach("late", {"default": 2}, {})
        assert hub._log._readers["late"] == (view.cursor, None)
        hub._log._lost["default"] = view.cursor
        assert isinstance(await hub.read("late", view.cursor, 0), Lagged)
        assert "late" not in hub._log._readers
        await hub.give_back("late")
        await plain.close()

    run(main())


def test_what_everybody_has_read_does_not_displace_a_large_record(tmp_path):
    quiet = list("qrstu")
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], **{name: [name] for name in quiet}))
    wire = worker.wire

    async def main():
        # The large record fits alone, but not with what came before it.
        dataset = live_dataset(tmp_path, worker, buffer_bytes=5000, latency=3600)
        plain = await listen(dataset)
        others = [await listen(dataset, partitions=[name], replay=False) for name in quiet]
        reader = await dataset.subscribe(partitions=["p"], replay=False)
        for name, listener in zip(quiet, others, strict=True):
            wire.send(row(1, 1, "x" * 32), shard=name)
            await listener.until(lambda l: l.seqs == [1])
        await plain.until(lambda l: len(l.seqs) == len(quiet))
        wire.send(row(1, 2, "x" * 4096), shard="a")
        await plain.until(lambda l: 2 in l.seqs)
        async with asyncio.timeout(20):
            async for event in reader:
                if isinstance(event, Rows):
                    assert [value["seq"] for _, value in event.rows] == [2]
                    break
        for each in (reader, plain, *others):
            await each.close()

    run(main())


def rows(partition, size):
    batch = pa.record_batch({"x": pa.array([b"x" * size], pa.binary(size))})
    return Rows(partition, batch)


def test_the_newest_event_displaces_nothing_unread_that_is_smaller():
    async def main():
        log = _Log(4600)
        small, large = rows("q", 52), rows("p", 4116)
        for name in "pq":
            log.follow(name, 0, [name])
        for event in (small, large):
            log.add(event)
        assert await log.read(0, 0, None, ["q"]) == (2, [small])
        assert isinstance(await log.read(0, 0, None, ["p"]), Lagged)
        # When "q" has been read, there is room.
        log.follow("q", 1, ["q"])
        log.follow("p", 2, ["p"])
        log.add(large)
        assert await log.read(2, 0, None, ["p"]) == (3, [large])
        assert isinstance(await log.read(0, 0, None, ["q"]), Lagged)
        # The partition that takes the most makes room, also for a smaller event.
        for _ in range(3):
            log.add(rows("q", 1000))
        assert log._bytes <= 4600
        assert isinstance(await log.read(2, 0, None, ["p"]), Lagged)
        assert len((await log.read(1, 0, None, ["q"]))[1]) == 3
        # Without readers nothing has to stay.
        for name in "pq":
            log.leave(name)
        log.add(large)
        assert log._bytes == 0

    run(main())


def test_a_busy_partition_displaces_only_its_own_events():
    async def main():
        log = _Log(4096)
        log.follow("reader", 0, None)
        quiet, last = rows("q", 100), Ended(("p", "q"))
        log.add(quiet)
        for _ in range(20):
            log.add(rows("p", 1000))
        log.add(last)
        assert log._bytes <= 4096
        assert await log.read(0, 0, None, ["q"]) == (22, [quiet, last])
        assert await log.read(1, 0, None, ["q"]) == (22, [last])
        assert isinstance(await log.read(0, 0, None, ["p"]), Lagged)
        assert isinstance(await log.read(0, 0), Lagged)
        # What was passed over is not looked at again, also when the room ends.
        log.add(rows("p", 1000))
        assert await log.read(22, 0, None, ["q"]) == (23, [])
        for _ in range(2):
            log.add(quiet)
        assert await log.read(23, 0, 150, ["q"]) == (24, [quiet])
        assert await log.read(24, 0, 150, ["q"]) == (25, [quiet])
        # An event that is too large for the buffer stays alone until the next one comes.
        large = rows("q", 9000)
        log.follow("reader", 25, None)
        log.add(large)
        with pytest.raises(SubscriberOverflowError, match="raise buffer_bytes"):
            await log.read(25, 0, 150)
        assert await log.read(25, 0, 9000) == (26, [large])
        log.add(last)
        assert isinstance(await log.read(25, 0, None, ["q"]), Lagged)
        assert await log.read(25, 0, None, ["p"]) == (27, [last])

    run(main())


@pytest.mark.parametrize("ordered", [True, False])
def test_an_empty_partition_does_not_disturb_a_large_row_of_another_one(tmp_path, ordered):
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["q"]))
    wire = worker.wire

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=16_384)
        plain = await listen(dataset)
        wire.send(row(1, 1, "x" * 10_000), shard="a")
        await plain.until(lambda l: l.seqs == [1])
        reader = await listen(dataset, 1, ordered=ordered)
        if not ordered:
            await reader.until(lambda l: l.seqs == [1])
        wire.send(row(2, 2), shard="a")
        wire.send(row(2, 3), shard="b")
        for shard in "ab":
            wire.send(tick(10), shard=shard)
        await reader.until(lambda l: len(l.seqs) == 3)
        assert sorted(reader.seqs) == [1, 2, 3]
        await reader.close()
        await plain.close()

    run(main())


def test_what_was_there_at_the_registration_counts_until_it_is_published(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=1 << 20, latency=3600)
        plain = await listen(dataset)
        worker.wire.send(*(row(key, key, "x" * 8192) for key in range(10)))
        await plain.until(lambda l: len(l.seqs) == 10)
        reader = await dataset.subscribe()
        assert reader.held_bytes == kept_bytes(reader) > 10 * 8192
        worker.wire.send(row(10))
        async for event in reader:  # Only what is new is given.
            if isinstance(event, Rows):
                assert [value["seq"] for _, value in event.rows] == [10]
                break
        await reader.close()
        await plain.close()

    run(main())


@pytest.mark.parametrize("is_complete", [True, False])
def test_a_reader_fetches_no_more_than_it_has_room_for(tmp_path, is_complete):
    """More records are held than fit. They come in parts, each of them once."""
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["p"]))
    wire, limit = worker.wire, 65_536

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=limit, latency=3600)
        plain = await listen(dataset)
        wire.send(row(1, 1), row(1, 2), shard="a")
        wire.send(row(1, 1001), shard="b")
        await plain.until(lambda l: len(l.seqs) == 3)
        for key in range(2, 102):
            wire.send(row(key, 7, "x" * 4096), row(key, 7, "x" * 4096), shard="a")
            await plain.until(lambda l, k=key: len(l.seqs) == 2 * k + 1)
        if is_complete:
            for shard in "ab":
                wire.send(tick(200), shard=shard)
            await plain.until(lambda l: l.of(Watermark))
        reader = await dataset.subscribe(1)
        keys, parts = [], 0
        async with asyncio.timeout(20):
            async for event in reader:
                assert reader.held_bytes <= limit
                if isinstance(event, Rows):
                    keys += [key for key, _ in event.rows]
                    if event.shard is not None:  # The storage gives larger batches.
                        assert kept_bytes(reader) <= reader.held_bytes + event.batch.nbytes
                        parts += 1
                if len(keys) > 50 and is_complete:
                    # Now everything is published, also what it does not have yet.
                    wire.send(END, shard="a")
                    wire.send(END, shard="b")
                    await until(lambda: published_through(dataset, 199, "p"))
                if len(keys) == 203:
                    break
        assert sorted(keys) == sorted([1, *(key for key in range(1, 102) for _ in range(2))])
        assert parts > 1
        await reader.close()
        await plain.close()

    run(main())


def test_a_reader_that_forgot_what_it_gave_says_so_after_a_break(tmp_path):
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["p"]))
    limit = 16_384

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=limit)
        reader = await dataset.subscribe()
        other = await listen(dataset)
        worker.wire.send(row(1, 1001), shard="b")
        for key in range(1, 20):
            worker.wire.send(row(key, key, "x" * 4096), shard="a")
            async for event in reader:
                if isinstance(event, Rows) and event.rows[-1][0] == key and event.shard == "a":
                    break
            assert reader.held_bytes <= limit
        # Now it does not read, until the shared records are gone.
        for key in range(20, 60):
            worker.wire.send(row(key, key, "x" * 4096), shard="a")
            await other.until(lambda l, n=key: n in l.seqs)
        with pytest.raises(SubscriberOverflowError, match="subscribe again from"):
            async for _ in reader:
                pass
        await reader.close()
        await other.close()

    run(main())


def test_a_slow_shard_holds_back_nobody_but_the_partition(tmp_path):
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["p"]))
    wire = worker.wire

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        strict = await listen(dataset, ordered=True)
        wire.send(*(at(t, t) for t in (100, 110, 120)), shard="a")
        wire.send(at(101, 1001), shard="b")
        await listener.until(lambda l: sorted(l.seqs) == [100, 110, 120, 1001])
        wire.send(at(130, 130), at(140, 140), shard="a")
        await listener.until(lambda l: 140 in l.seqs)
        assert listener.of(Watermark)[-1].through_key == 100  # B is complete up to here.
        assert strict.seqs in ([], [100])
        # B comes back late with what had waited in it.
        wire.send(at(115, 1002), at(141, 1003), shard="b")
        await strict.until(lambda l: l.seqs == [100, 1001, 110, 1002, 120, 130])
        wire.send(at(142, 142), shard="a")
        await strict.until(lambda l: l.seqs[-1] == 140)
        # Only what came before the first record of B is not known of B.
        assert [(gap.reason, gap.to_key) for gap in listener.of(Gap)] == [("start", 100)]
        assert not listener.of(Invalidated)
        await until(lambda: published_through(dataset, 140, "p"))
        found = [seq for _, seq, _ in await stored(dataset, 100, 140, "p")]
        assert found == [100, 1001, 110, 1002, 120, 130, 140]
        assert len(set(listener.seqs)) == len(listener.seqs)
        await listener.close()
        await strict.close()

    run(main())


def test_a_lossy_reconnect_is_a_gap_of_its_symbols_only(tmp_path):
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["p", "q"]))
    wire = worker.wire

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        wire.send(at(100, 1), at(200, 2), shard="a")
        wire.send(at(100, 11), at(150, 12, partition="q"), reconnect(), at(300, 13), shard="b")
        wire.send(at(310, 3), shard="a")
        await until(lambda: published_through(dataset, 299, "p"))
        gaps = await dataset.declared_gaps()
        assert {(g.partition, g.shard, g.symbols, g.from_key, g.to_key) for g in gaps} == {
            ("p", "b", ("B",), 150, 299),
            ("q", "b", ("B",), 150, 299),
        }
        assert set(listener.of(Gap)) == set(gaps)
        # Records recovered later end the gap. Who has passed it hears where.
        wire.send(tick(400), shard="a")
        wire.send(tick(400), shard="b")
        await until(lambda: published_through(dataset, 399, "p"))
        await listener.until(lambda l: l.of(Watermark)[-1].through_key >= 399)
        pinned = await dataset._snapshot()
        gap = next(gap for gap in gaps if gap.partition == "p")
        await dataset.fill_gap(gap, [row(250, 99)])
        await listener.until(lambda l: l.of(Invalidated))
        [event] = listener.of(Invalidated)
        assert (event.partition, event.intervals) == ("p", ((250, 250),))
        assert 99 not in listener.seqs
        assert [g.partition for g in await dataset.declared_gaps()] == ["q"]
        assert 99 in [seq for _, seq, _ in await stored(dataset, 100, 399, "p")]
        assert "gap/p/b/150" in pinned.facts
        await listener.close()

    run(main())


def test_a_lost_notice_is_found_by_the_versions(tmp_path, monkeypatch):
    from perper.live import hub

    worker = LiveOnly.with_wire()
    monkeypatch.setattr(hub.LiveHub, "hint", lambda *_: None)

    async def main():
        dataset = live_dataset(tmp_path, worker, check_interval=0.1)
        listener = await listen(dataset)
        worker.wire.send(row(1), row(2), reconnect(), row(9), row(10))
        await until(lambda: published_through(dataset, 9))
        [gap] = await dataset.declared_gaps()
        assert (gap.from_key, gap.to_key) == (2, 8)
        await dataset.fill_gap(gap, [row(5)])
        await listener.until(lambda l: l.of(Invalidated))
        assert listener.of(Invalidated)[0].intervals == ((5, 5),)
        await listener.close()

    run(main())


def test_keys_of_a_receive_clock_complete_only_below_the_running_maximum(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(at(100, 1), at(99, 2), at(101, 3))
        await listener.until(lambda l: l.seqs == [1, 2, 3])
        assert [key for key, _ in listener.rows] == [100, 100, 101]
        await until(lambda: published_through(dataset, 100))
        assert await stored(dataset, 100, 100) == [(100, 1, ""), (100, 2, "")]
        # A step of the clock completes nothing, forwards or backwards.
        second = 10**9
        worker.wire.send(at(101 + 10 * second, 4, monotonic_ns=102))
        worker.wire.send(at(50, 5, monotonic_ns=103), tick(60, 113))
        await listener.until(lambda l: len(l.seqs) == 5)
        assert [key for key, _ in listener.rows][3:] == [101 + 10 * second] * 2
        await asyncio.sleep(0.1)
        assert listener.of(Watermark)[-1].through_key == 100
        # A reading above every key that agrees with the one before it does.
        worker.wire.send(tick(60 + 11 * second, 113 + 11 * second))
        await listener.until(lambda l: l.of(Watermark)[-1].through_key == 59 + 11 * second)
        await until(lambda: published_through(dataset, 101 + 10 * second))
        facts = (await dataset._snapshot()).facts
        assert sum(name.startswith("clock-step/") for name in facts) == 2
        await listener.close()

    run(main())


def test_a_late_row_is_a_revision_and_no_live_record(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        # A notice that comes while the reader arrives is made up for by the next look.
        dataset = live_dataset(tmp_path, worker, check_interval=1)
        listener = await listen(dataset)
        worker.wire.send(at(100, 1), tick(101))
        await until(lambda: published_through(dataset, 100))
        await listener.close()
        await until(lambda: not dataset._backend._runs)

        # Another capture that knows nothing of the running maximum.
        import shutil

        shutil.rmtree(tmp_path / "journal")
        reader = await listen(dataset, 100)
        for number, receive_ns in enumerate((100, 99)):
            before = (await dataset._snapshot()).version
            worker.wire.send(at(receive_ns, 7 + number))
            if receive_ns == 99:
                # The clock of this connection has already given 100.
                key = 100
            else:
                key = 100
            await reader.until(lambda l, n=number: len(l.of(Invalidated)) == n + 1)
            snapshot = await dataset._snapshot()
            # The first publication of a capture comes after the claim of its role.
            assert snapshot.version == before + (2 if number == 0 else 1)
            [record] = snapshot.revisions_since(before)
            assert [i.as_closed() for i in record.affected] == [(key, key)]
            assert await covered(dataset) == [(100, 100)]
        assert reader.seqs == [1]
        assert [seq for _, seq, _ in await stored(dataset, 100, 100)] == [1, 7, 8]
        await reader.close()

    run(main())


def test_a_quiet_source_proves_that_it_has_nothing(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        hour = 3600 * 10**9
        worker.wire.send(row(0), *(progress(n * hour) for n in range(1, 6)))
        await until(lambda: published_through(dataset, 5 * hour))
        assert await covered(dataset) == [(0, 5 * hour)]
        assert await dataset.find_gaps(0, 5 * hour) == []
        assert listener.seqs == [0]
        await listener.close()

    run(main())


def test_a_declared_gap_is_published_and_not_complete(tmp_path):
    worker = WithHistory.with_wire(history={})

    async def main():
        dataset = live_dataset(tmp_path, worker)
        assert await dataset.find_incomplete(0, 9) == [(0, 9)]  # Nothing is published yet.
        await dataset.ensure_data(0, 9)
        assert await dataset.find_incomplete(0, 9) == []  # The source has said that it is empty.
        # A capture that has a history would fill the gaps from it.
        capture = live_dataset(tmp_path, LiveOnly.with_wire(worker.wire))
        listener = await listen(capture, 10)
        worker.wire.send(row(10, 1), report_gap(20, 29), report_gap(40, 44))
        worker.wire.send(row(50, 2), progress(60))
        await until(lambda: published_through(dataset, 60))
        await listener.close()
        before = (await dataset.latest_version()).table_version

        # To Perper they are published, and nobody asks the source again.
        asked = list(worker.wire.ranges)
        for _ in range(3):
            assert await dataset.find_gaps(0, 60) == []
            await dataset.ensure_data(0, 60)
        assert worker.wire.ranges == asked
        assert (await dataset.latest_version()).table_version == before
        assert [seq for _, seq, _ in await stored(dataset, 0, 60)] == [1, 2]

        # The answer has the ends of the question, and joins what touches.
        assert await dataset.find_incomplete(0, 60) == [(20, 29), (40, 44)]
        assert await dataset.find_incomplete(25, 42) == [(25, 29), (40, 42)]
        assert await dataset.find_incomplete(30, 39) == []
        assert await dataset.find_gaps(41, 70) == [(61, 70)]
        assert await dataset.find_incomplete(41, 70) == [(41, 44), (61, 70)]

        # The records end a gap, but an earlier version still lacks them.
        gap = next(gap for gap in await dataset.declared_gaps() if gap.from_key == 20)
        await dataset.fill_gap(gap, [row(25, 3)])
        assert await dataset.find_incomplete(0, 60) == [(40, 44)]
        assert await dataset.find_incomplete(0, 60, version=before) == [(20, 29), (40, 44)]
        # Who has no code of the source gets the same answer.
        resolver = DatasetResolver()
        [reader] = await until(lambda: resolver.list_instances("live", storage=dataset.storage))
        assert await reader.find_incomplete(0, 60) == [(40, 44)]

    run(main())


def test_a_gap_next_to_what_is_not_published_is_one_range(tmp_path):
    worker = LiveOnly.with_wire(live_shards=shards(a=["default"], b=["default"]))

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset, 10)
        worker.wire.send(row(10, 1), report_gap(20, 30), progress(30), shard="a")
        worker.wire.send(row(10, 2), report_gap(25, 28), progress(30), shard="b")
        await until(lambda: published_through(dataset, 30))
        gaps = await dataset.declared_gaps()
        assert sorted((gap.from_key, gap.to_key) for gap in gaps) == [(20, 30), (25, 28)]
        assert await dataset.find_gaps(10, 40) == [(31, 40)]
        assert await dataset.find_incomplete(10, 40) == [(20, 40)]
        await listener.close()

    run(main())


def test_a_gap_of_a_partition_that_is_not_read_does_not_count(tmp_path):
    """A dataset with a history needs only its own partition, for ``find_gaps`` and a read too."""
    worker = LiveOnly.with_wire(live_shards=shards(a=["default"], b=["other"]))

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset, 10)
        worker.wire.send(row(10, 1), report_gap(20, 22), progress(60), shard="a")
        worker.wire.send(at(10, 2, partition="other"), report_gap(40, 44), progress(60), shard="b")
        await until(lambda: published_through(dataset, 60))
        await until(lambda: published_through(dataset, 60, "other"))
        assert len(await dataset.declared_gaps()) == 2
        assert await dataset.find_incomplete(10, 60) == [(20, 22), (40, 44)]
        with_history = live_dataset(tmp_path, WithHistory.with_wire(history={}))
        assert await with_history.find_incomplete(10, 60) == [(20, 22)]
        await listener.close()

    run(main())


def test_a_failed_source_starts_again_and_the_others_go_on(tmp_path):
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["q"]))
    wire = worker.wire

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        wire.send(row(1), OSError("the line is down"), row(5), row(6), shard="a")
        wire.send(row(1, 100), row(2, 200), shard="b")
        await listener.until(lambda l: len(l.seqs) == 5)
        [interrupted] = listener.of(Interrupted)
        assert interrupted.shard == "a" and "the line is down" in interrupted.error
        [gap] = await listener.until(lambda l: l.of(Gap))
        assert (gap.partition, gap.from_key, gap.to_key) == ("p", 1, 4)
        assert sorted(wire.opened) == ["a", "a", "b"]
        await listener.close()

    run(main())


@pytest.mark.parametrize("journal", [True, False])
def test_a_break_of_a_source_with_history_is_read_again(tmp_path, journal):
    history = {key: [row(key)[1]] for key in range(100)}
    worker = WithHistory.with_wire(history=history)

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=journal)
        listener = await listen(dataset, 0)
        worker.wire.send(row(10), row(11), row(12))
        await listener.until(lambda l: l.seqs == list(range(13)))
        worker.wire.send(reconnect(), row(20), row(21))
        await listener.until(lambda l: len(l.seqs) == 22)
        assert sorted(listener.seqs) == list(range(22))
        await until(lambda: published_through(dataset, 20))
        assert await covered(dataset) == [(0, 20)]
        assert not listener.of(Gap)
        await listener.close()

    run(main())


CRASH = """
import asyncio, os, sys, pathlib
from live_support import *

async def main():
    worker = LiveOnly.with_wire()
    dataset = live_dataset(pathlib.Path(sys.argv[1]), worker, latency=3600)
    listener = await listen(dataset)
    worker.wire.send(row(1), row(2), row(2, 22), row(3))
    await listener.until(lambda l: l.seqs == [1, 2, 22, 3])
    os._exit(7)

asyncio.run(main())
"""


def crash(script, *args):
    """Runs a script that ends without closing anything."""
    crashed = subprocess.run(
        [sys.executable, "-c", script, *map(str, args)], cwd=Path(__file__).parent, timeout=60
    )
    assert crashed.returncode == 7


def crash_in_an_outage(script, tmp_path, *args):
    """The same for one that ends while the storage is away. Afterwards it is there again, also
    if the script has failed."""
    try:
        crash(script, tmp_path, *args)
    finally:
        if (data := tmp_path / "data").exists():
            data.chmod(0o700)


def test_what_was_given_survives_a_crash(tmp_path):
    crash(CRASH, tmp_path)
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        reader = await listen(dataset, 1)
        await reader.until(lambda l: sorted(l.seqs) == [1, 2, 3, 22])
        worker.wire.send(row(7), row(8))
        await reader.until(lambda l: l.seqs[-1] == 8)
        assert reader.seqs == [1, 2, 22, 3, 7, 8]
        # Other records with the last key may have come while nobody listened.
        [gap] = reader.of(Gap)
        assert (gap.from_key, gap.to_key) == (3, 6)
        await until(lambda: published_through(dataset, 7))
        assert [seq for _, seq, _ in await stored(dataset, 1, 7)] == [1, 2, 22, 3, 7]
        await reader.close()

    run(main())


def journal_bytes(tmp_path):
    """Everything that the journal has on the disk."""
    total = 0
    for path in (tmp_path / "journal").rglob("*"):
        with contextlib.suppress(FileNotFoundError):  # The journal has just removed it.
            total += path.stat().st_size if path.is_file() else 0
    return total


def test_a_full_journal_is_a_gap_and_never_more_than_its_limit(tmp_path):
    # The partition cannot be published while the other shard says nothing.
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["p"]))
    limit = 60_000

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=limit)
        listener = await listen(dataset)
        worker.wire.send(row(1, 1000), shard="b")
        given = 0
        for key in range(1, 200):
            worker.wire.send(row(key, key, "x" * 1000), shard="a")
            given += 1
            await listener.until(
                lambda l, n=given: len([s for s in l.seqs if s != 1000]) + lost(l) >= n
            )
            assert journal_bytes(tmp_path) <= limit
        gaps = listener.of(Gap)
        assert {gap.reason for gap in gaps} == {"overflow"}
        assert {(gap.shard, gap.symbols) for gap in gaps} == {("a", ("A",))}
        assert gaps[-1].to_key == 199
        # When the other one goes on, there is room again.
        worker.wire.send(row(300, 300), shard="b")
        await until(lambda: published_through(dataset, 198, "p"))
        worker.wire.send(row(400, 400), row(401, 401), shard="a")
        await listener.until(lambda l: 401 in l.seqs)
        await until(lambda: published_through(dataset, 299, "p"))
        declared = [g for g in await dataset.declared_gaps() if g.reason == "overflow"]
        declared.sort(key=lambda gap: gap.from_key)
        # Its last key came into the table later than the others, and the gap with it.
        assert [g.to_key for g in declared] == [198, 199] and declared[1].from_key == 199
        found = {seq for _, seq, _ in await stored(dataset, 1, 198, ("p",))}
        assert found == {seq for seq in listener.seqs if seq < declared[0].from_key} | {1000}
        await listener.close()

    def lost(listener):
        return len({gap.to_key for gap in listener.of(Gap)})

    run(main())


OVERFLOW = """
import asyncio, os, sys, pathlib
from live_support import *
from perper.live import Gap

async def main(how):
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["p"]))
    dataset = live_dataset(
        pathlib.Path(sys.argv[1]), worker, latency=3600, unpublished_bytes=8000
    )
    listener = await listen(dataset)
    # While one of the shards is silent, nothing can be published.
    worker.wire.send(at(0), shard="b")
    await listener.until(lambda l: l.rows)
    listener.rows.clear()
    if how == "full":
        worker.wire.send(*(at(1000, seq, "x" * 200) for seq in range(30)), shard="a")
        [run] = dataset._backend._runs.values()
        await listener.until(lambda l: len(l.rows) + run._live.counts["overflows"] == 30)
        await listener.until(lambda l: l.of(Gap)[1:])
        assert listener.rows
    else:
        worker.wire.send(at(1, x="x" * 8000), shard="a")
        await listener.until(lambda l: any(gap.reason == "overflow" for gap in l.of(Gap)))
    if how == "many":
        worker.wire.send(*(at(10 * n, x="x" * 8000) for n in range(1, 50)), shard="a")
        await listener.until(lambda l: any(gap.to_key == 490 for gap in l.of(Gap)))
    os._exit(7)

asyncio.run(main(sys.argv[2]))
"""


@pytest.mark.parametrize("how", ["one", "many", "full"])
def test_a_gap_for_what_did_not_fit_survives_a_crash(tmp_path, how):
    crash(OVERFLOW, tmp_path, how)
    assert journal_bytes(tmp_path) <= 8000
    worker = LiveOnly.with_wire(live_shards=shards(a=["p"], b=["p"]))

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=20_000)
        reader = await listen(dataset, 0)
        for shard in ("b", "a"):
            worker.wire.send(tick(2000), tick(2001), at(2002, 2002), tick(2003), shard=shard)
        await until(lambda: published_through(dataset, 2002, "p"))
        await reader.until(lambda l: l.seqs[-2:] == [2002, 2002])
        lost = [gap for gap in reader.of(Gap) if gap.reason == "overflow"]
        declared = [g for g in await dataset.declared_gaps() if g.reason == "overflow"]
        if how == "one":
            assert lost == declared == [Gap("p", "a", 1, 1, ("A",), "overflow")]
        elif how == "many":
            keys = [(key, key) for key in (1, *range(10, 500, 10))]
            for gaps in (lost, declared):  # No others.
                assert sorted((gap.from_key, gap.to_key) for gap in gaps) == keys
        else:
            assert [(g.from_key, g.to_key) for g in lost] == [(1000, 1000)]
            assert declared == lost
        assert journal_bytes(tmp_path) <= 20_000
        # The table has it now, and the journal does not need it any more.
        await until(lambda: hub_of(dataset)._noted == [])
        await reader.close()

    run(main())


def test_a_break_after_a_gap_does_not_take_its_reason(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=4000)
        listener = await listen(dataset)
        worker.wire.send(row(1, x="x" * 8000), reconnect(), row(5), row(6))
        await listener.until(lambda l: l.seqs == [5, 6])
        await until(lambda: published_through(dataset, 5))
        found = [(gap.from_key, gap.to_key, gap.reason) for gap in await dataset.declared_gaps()]
        # The break can have cost another record with the key 1.
        assert found == [(1, 1, "overflow"), (1, 4, "reconnect")]
        assert [(g.from_key, g.to_key, g.reason) for g in listener.of(Gap)] == found
        await listener.close()

    run(main())


def test_the_input_counts_also_what_has_no_room(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=4000)
        listener = await listen(dataset)
        worker.wire.send(row(1, x="x" * 8000))
        await listener.until(lambda l: l.of(Gap))
        status = await dataset.status()
        live, counters = status["live"], status["counters"]
        assert live["overflows"] == 1 and live["rows"] == counters["input_rows"] == 1
        assert live["bytes"] == counters["input_bytes"] >= 8000
        worker.wire.send(row(2), row(3))
        await listener.until(lambda l: l.seqs == [2, 3])
        await listener.close()

        async def has_ended():
            return (await dataset.status())["live"] is None

        # The input of a capture that has ended stays counted.
        await until(has_ended)
        after = (await dataset.status())["counters"]
        assert after["input_rows"] == 3 and after["input_bytes"] > counters["input_bytes"]

    run(main())


def test_a_journal_without_room_for_the_gaps_is_refused(tmp_path):
    async def main():
        dataset = live_dataset(tmp_path, LiveOnly.with_wire(), unpublished_bytes=500)
        with pytest.raises(ConfigurationError, match="to note what is missing"):
            await listen(dataset)

    run(main())


def hub_of(dataset):
    [current] = dataset._backend._runs.values()
    return current._live


@pytest.mark.parametrize("journal", [True, False])
def test_a_source_with_history_needs_no_room_for_what_does_not_fit(tmp_path, journal):
    history = {key: [row(key, key, "x" * 1000)[1]] for key in range(300)}
    history[100].append(row(100, 1000)[1])
    history[299].append(row(299, 1001)[1])
    worker = WithHistory.with_wire(
        history=history, live_shards=shards(a=["default"], b=["default"])
    )
    limit = 60_000

    async def main():
        dataset = live_dataset(
            tmp_path, worker, journal=journal, latency=3600, unpublished_bytes=limit
        )
        listener = await listen(dataset, 90)
        worker.wire.send(row(100, 1000), shard="b")
        for key in range(100, 300):
            worker.wire.send(row(key, key, "x" * 1000), shard="a")
        await listener.until(
            lambda l: hub_of(dataset).status()["shards"]["a"]["highest_key"] == 299
        )
        # Nothing of the partition was complete, so the other shard has to go on.
        worker.wire.send(row(299, 1001), row(300, 1002), shard="b")
        worker.wire.send(row(300, 300), shard="a")
        await listener.until(lambda l: len(l.seqs) >= 214)
        assert sorted(listener.seqs) == [*range(90, 301), 1000, 1001, 1002]
        assert not listener.of(Gap) and not listener.of(Invalidated)
        assert hub_of(dataset).status()["overflows"]
        if journal:
            assert journal_bytes(tmp_path) <= limit
        else:
            assert not (tmp_path / "journal").exists()
        await listener.close()

    run(main())


def test_only_a_source_with_history_may_have_no_journal(tmp_path):
    async def main():
        dataset = live_dataset(tmp_path, LiveOnly.with_wire(), journal=False)
        with pytest.raises(ConfigurationError, match="journal_dir"):
            await dataset.subscribe()

    run(main())


def test_a_slow_subscriber_continues_from_the_storage(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=20_000)
        slow = await dataset.subscribe()
        strict = await dataset.subscribe(replay=False)
        fast = await listen(dataset)
        for start in range(0, 500, 50):
            worker.wire.send(*(row(key, key, "x" * 100) for key in range(start, start + 50)))
            await fast.until(lambda l, n=start + 50: len(l.seqs) == n)
        with pytest.raises(SubscriberOverflowError):
            async for _ in strict:
                pass
        reader = Listener(slow)
        await reader.until(lambda l: len(l.seqs) == 500)
        assert reader.seqs == fast.seqs == list(range(500))
        for listener in (reader, fast):
            await listener.close()
        await strict.close()

    run(main())


def test_a_lease_keeps_the_source_and_runs_out(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, lease_timeout=1.5)
        lease = await dataset.start_live()
        worker.wire.send(row(1), row(2))
        await until(lambda: published_through(dataset, 1))
        for _ in range(8):
            await asyncio.sleep(0.25)
            await dataset.heartbeat(lease)
        assert worker.wire.closed == []
        await until(lambda: worker.wire.closed == ["default"])
        await dataset.heartbeat(lease)  # Starts it again.
        await until(lambda: len(worker.wire.opened) == 2)
        await dataset.stop_live(lease)
        await until(lambda: len(worker.wire.closed) == 2)

    run(main())


def test_a_read_that_is_still_waiting_does_not_renew_a_returned_lease(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, lease_timeout=60)
        await dataset.initialize()
        [link] = await dataset._backend.open_live(dataset, "one")
        view = await link.attach("one", None)
        reading = asyncio.ensure_future(link.read("one", view.cursor, 20))
        await asyncio.sleep(0)
        await link.release("one")
        worker.wire.send(row(1))
        with contextlib.suppress(LinkLost):  # The capture may end before the row.
            await reading
        await until(lambda: worker.wire.closed == ["default"])

    run(main())


@pytest.mark.parametrize("published", [False, True])
def test_a_subscriber_goes_on_at_the_next_capture(tmp_path, published):
    """Also one that registered before there was any key to begin with."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=0.05 if published else 3600)
        listener = await listen(dataset)
        worker.wire.send(row(1), row(2), row(3))
        await listener.until(lambda l: len(l.seqs) == 3)
        if published:
            await until(lambda: published_through(dataset, 2))
        [live] = [served._live for served in dataset._backend._runs.values()]
        await live.close()
        await until(lambda: len(worker.wire.opened) == 2)
        worker.wire.send(row(7), row(8))
        await listener.until(lambda l: len(l.seqs) >= 5)
        assert listener.seqs == [1, 2, 3, 7, 8]
        assert not listener.of(Uncaptured)
        [gap] = listener.of(Gap)
        assert (gap.from_key, gap.to_key) == (3, 6)
        await listener.close()

    run(main())


def test_a_reader_that_comes_later_gets_everything_from_its_key(tmp_path):
    worker = LiveOnly.with_wire(live_shards=shards(a=["p", "q"]))

    async def main():
        dataset = live_dataset(tmp_path, worker)
        first = await listen(dataset)
        for key in range(20):
            worker.wire.send(at(key, key, partition="pq"[key % 2]), shard="a")
        await until(lambda: published_through(dataset, 18, "q"))
        later = await listen(dataset, 5)
        one = await listen(dataset, 5, partitions=["q"], ordered=True)
        worker.wire.send(at(20, 20, partition="p"), at(21, 21, partition="q"), tick(30), shard="a")
        await later.until(lambda l: len(l.seqs) == 17)
        assert sorted(later.seqs) == list(range(5, 22))
        for rest in (0, 1):  # In order within each partition.
            assert [s for s in later.seqs if s % 2 == rest] == list(range(5 + 1 - rest, 22, 2))
        await one.until(lambda l: l.seqs[-1:] == [21])
        assert one.seqs == [5, 7, 9, 11, 13, 15, 17, 19, 21]
        # What lies before the capture is reported, not silently left out.
        early = await listen(dataset, -10, partitions=["p"])
        await early.until(lambda l: l.seqs[-1:] == [20])
        [missing] = early.of(Uncaptured)
        assert (missing.from_key, missing.to_key) == (-10, -1)
        for listener in (first, later, one, early):
            await listener.close()

    run(main())


def test_another_owner_ends_a_capture(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(1), row(2))
        await until(lambda: published_through(dataset, 1))
        other = live_dataset(
            tmp_path, worker, backend=LocalBackend(live=LiveConfig(str(tmp_path / "second")))
        )
        lease = await other.start_live()
        worker.wire.send(row(3), row(4))
        with pytest.raises(FencedError):
            await listener.until(lambda l: False)
        await other.stop_live(lease)

    run(main())


# The lowest keys

#: The least key there can be. Nothing may take it for "no key".
LOW = -(2**63)


@pytest.mark.parametrize("is_ordered", [False, True])
@pytest.mark.parametrize("from_key", [None, LOW, LOW + 1])
def test_the_lowest_keys_are_given_and_published_like_others(tmp_path, from_key, is_ordered):
    worker = LiveOnly.with_wire()
    expected = [2, 3] if from_key == LOW + 1 else [1, 2, 3]

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset, from_key, ordered=is_ordered)
        worker.wire.send(row(LOW, 1), row(LOW + 1, 2), row(LOW + 2, 3), progress(LOW + 2))
        await listener.until(lambda l: l.of(Watermark)[-1:] == [Watermark("default", LOW + 2)])
        await until(lambda: published_through(dataset, LOW + 2))
        assert await covered(dataset) == [(LOW, LOW + 2)]
        assert await stored(dataset, LOW, LOW + 2) == [(LOW + n, n + 1, "") for n in range(3)]
        later = await listen(dataset, from_key or LOW, ordered=is_ordered)  # From the storage.
        worker.wire.send(row(LOW + 3, 4), progress(LOW + 3))
        for each, begins_with in ((listener, expected), (later, expected)):
            await each.until(lambda l: l.seqs[-1:] == [4])
            assert each.seqs == [*begins_with, 4]
            assert not each.of(Gap) and not each.of(Uncaptured)
            await each.close()

    run(main())


@pytest.mark.parametrize("is_ordered", [False, True])
@pytest.mark.parametrize("from_key", [None, LOW])
@pytest.mark.parametrize("by_clock", [False, True])
def test_the_lowest_key_can_be_the_only_complete_one(tmp_path, by_clock, from_key, is_ordered):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset, from_key, ordered=is_ordered)
        worker.wire.send(at(LOW, 1) if by_clock else row(LOW, 1))
        await until(lambda: hub_of(dataset).counts["rows"] == 1)
        await asyncio.sleep(0.1)
        assert not listener.of(Watermark) and await covered(dataset) == []  # It may have others.
        worker.wire.send(tick(LOW + 1) if by_clock else progress(LOW))
        await listener.until(lambda l: l.of(Watermark) == [Watermark("default", LOW)])
        await until(lambda: published_through(dataset, LOW))
        assert listener.seqs == [1]
        assert await covered(dataset) == [(LOW, LOW)]
        assert await stored(dataset, LOW, LOW) == [(LOW, 1, "")]
        await listener.close()

    run(main())


@pytest.mark.parametrize("is_ordered", [False, True])
@pytest.mark.parametrize("from_key", [None, LOW])
@pytest.mark.parametrize("has_history", [False, True])
def test_a_clock_that_begins_at_the_lowest_key_completes_nothing(
    tmp_path, has_history, from_key, is_ordered
):
    """No key lies before it, so the first tick must not count as progress."""
    history = {LOW: [row(LOW, 1)[1]]}
    worker = WithHistory.with_wire(history=history) if has_history else LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset, from_key, ordered=is_ordered)
        worker.wire.send(tick(LOW), at(LOW, 1))
        await until(lambda: hub_of(dataset).counts["rows"] == 1)
        assert not listener.of(Watermark) and await covered(dataset) == []
        worker.wire.send(tick(LOW + 1))
        await listener.until(lambda l: l.of(Watermark) == [Watermark("default", LOW)])
        await until(lambda: published_through(dataset, LOW))
        assert listener.seqs == [1]
        assert not listener.of(Gap) and not listener.of(Uncaptured)
        assert await covered(dataset) == [(LOW, LOW)]
        assert await stored(dataset, LOW, LOW) == [(LOW, 1, "")]
        await listener.close()

    run(main())


#: The greatest key there can be.
HIGH = 2**63 - 1


@pytest.mark.parametrize("is_ordered", [False, True])
@pytest.mark.parametrize("key", [100, HIGH])
@pytest.mark.parametrize("has_break", [False, True])
@pytest.mark.parametrize("comes_later", [False, True])
def test_the_end_of_the_source_is_the_end_of_what_the_history_is_needed_for(
    tmp_path, comes_later, has_break, key, is_ordered
):
    """Nothing comes after it that could show how far the history has to be read."""
    worker = WithHistory.with_wire(history={key: [row(key, 1)[1]]})
    rest = [reconnect(), progress(key), END] if has_break else [END]

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset, key, ordered=is_ordered)
        worker.wire.send(row(key, 1))
        if comes_later:
            await until(lambda: hub_of(dataset).counts["rows"] == 1)
            await asyncio.sleep(0.1)
        worker.wire.send(*rest)
        await listener.until(lambda l: l.of(Ended))
        assert listener.seqs == [1] and listener.of(Watermark) == [Watermark("default", key)]
        assert not listener.of(Gap) and not listener.of(Uncaptured)
        assert await covered(dataset) == [(key, key)]
        assert await stored(dataset, key, key) == [(key, 1, "")]
        await listener.close()

    run(main())


@pytest.mark.parametrize("journal", [False, True])
@pytest.mark.parametrize("is_ordered", [False, True])
@pytest.mark.parametrize("from_key", [None, "key"])
@pytest.mark.parametrize(
    ("key", "is_stored"), [(100, True), (100, False), (LOW, False), (HIGH, True), (HIGH, False)]
)
def test_a_break_without_a_record_after_it_ends_with_the_source(
    tmp_path, key, is_stored, from_key, is_ordered, journal
):
    """The capture says that a key is complete before it has a record, so its first key is that
    one and not the next, which never comes."""
    worker = WithHistory.with_wire(history={key: [row(key, 1)[1]]})
    from_key = key if from_key else None

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=journal)
        if is_stored:
            await dataset.ensure_data(key - 1, key - 1)  # A capture after that is a restart.
        listener = await listen(dataset, from_key, ordered=is_ordered)
        worker.wire.send(*([] if is_stored else [reconnect()]), progress(key), END)
        await listener.until(lambda l: l.of(Ended))
        # From now on, the stored record is not new.
        assert listener.seqs == ([] if from_key is None else [1])
        assert listener.of(Watermark) == [Watermark("default", key)]
        assert not listener.of(Gap) and not listener.of(Uncaptured)
        assert await covered(dataset) == [(key - 1 if is_stored else key, key)]
        assert await stored(dataset, key, key) == [(key, 1, "")]
        await listener.close()

    run(main())


@pytest.mark.parametrize("has_break", [False, True])
def test_the_highest_key_is_complete_without_the_end_of_the_source(tmp_path, has_break):
    worker = WithHistory.with_wire(history={HIGH: [row(HIGH, 1)[1]]})

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset, HIGH, ordered=True)
        worker.wire.send(row(HIGH, 1), *([reconnect()] if has_break else []))
        await until(lambda: hub_of(dataset).counts["rows"] == 1)
        await asyncio.sleep(0.1)
        worker.wire.send(progress(HIGH))
        await listener.until(lambda l: l.of(Watermark) == [Watermark("default", HIGH)])
        assert listener.seqs == [1] and await covered(dataset) == [(HIGH, HIGH)]
        await listener.close()

    run(main())


@pytest.mark.parametrize("from_key", [None, LOW, LOW + 1])
@pytest.mark.parametrize("to_key", [LOW, LOW + 1])
def test_a_gap_at_the_lowest_keys_is_told(tmp_path, from_key, to_key):
    worker = LiveOnly.with_wire()
    gap = Gap("default", "default", LOW, to_key, (), "source")
    is_wanted = from_key is None or from_key <= to_key

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset, from_key)
        worker.wire.send(lambda c: c.report_gap(LOW, to_key), row(to_key + 1, 1), row(to_key + 2, 2))
        await listener.until(lambda l: l.seqs == [1, 2])
        assert listener.of(Gap) == ([gap] if is_wanted else [])
        await until(lambda: published_through(dataset, to_key + 1))
        assert (await dataset._snapshot()).facts[gap.name] == gap.to_fact()
        later = await listen(dataset, LOW)  # From the storage.
        await later.until(lambda l: l.seqs == [1, 2])
        assert later.of(Gap) == [gap]
        await listener.close()
        await later.close()

    run(main())


@pytest.mark.parametrize("is_complete", [False, True])
def test_a_break_after_the_lowest_key_is_a_gap(tmp_path, is_complete):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        if is_complete:
            worker.wire.send(row(LOW, 1), progress(LOW))
        else:
            worker.wire.send(row(LOW, 1))
        worker.wire.send(reconnect(), row(LOW + 5, 2))
        await listener.until(lambda l: l.seqs == [1, 2])
        # Without a proof others with the lowest key may be missing as well.
        [gap] = listener.of(Gap)
        first = LOW + 1 if is_complete else LOW
        assert (gap.from_key, gap.to_key, gap.reason) == (first, LOW + 4, "reconnect")
        await listener.close()

    run(main())


@pytest.mark.parametrize("journal", [False, True])
@pytest.mark.parametrize("from_key", [LOW, LOW + 1])
@pytest.mark.parametrize("begins_at", [LOW, LOW + 1, LOW + 2])
def test_a_history_at_the_lowest_keys_meets_the_live_records(tmp_path, begins_at, from_key, journal):
    values = {LOW + n: [{"seq": n + 1, "x": ""}] for n in range(3)}
    worker = WithHistory.with_wire(history=values)
    expected = list(range(from_key - LOW + 1, 5))

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=journal)
        listener = await listen(dataset, from_key)
        live = [row(key, value["seq"]) for key, [value] in values.items() if key >= begins_at]
        worker.wire.send(*live, row(LOW + 3, 4), progress(LOW + 3))
        await listener.until(lambda l: len(l.seqs) >= len(expected))
        await until(lambda: published_through(dataset, LOW + 3))
        assert listener.seqs == expected
        assert not listener.of(Gap) and not listener.of(Uncaptured)
        rows = await stored(dataset, from_key, LOW + 3)
        assert [seq for _, seq, _ in rows] == expected
        await listener.close()

    run(main())


@pytest.mark.parametrize("from_key", [None, LOW, LOW + 1])
def test_a_table_is_followed_from_the_lowest_key_on(tmp_path, from_key):
    """None of its rows comes twice, also when only the lowest key was published before."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        writer = await listen(dataset)
        worker.wire.send(row(LOW, 1), progress(LOW))
        await until(lambda: published_through(dataset, LOW))
        follower = await listen(dataset, from_key, poll_interval=0.02)
        worker.wire.send(row(LOW + 1, 2), row(LOW + 2, 3), progress(LOW + 2))
        await follower.until(lambda l: l.seqs[-1:] == [3])
        assert follower.seqs == ([1, 2, 3] if from_key == LOW else [2, 3])
        assert not follower.of(Uncaptured)
        await follower.close()
        await writer.close()

    run(main())


def frame(keys):
    """Several records that come at once. The last one takes the most room."""
    sizes = [100] * (len(keys) - 1) + [9000]
    return pd.DataFrame({"key": keys, "seq": keys, "x": ["x" * size for size in sizes]})


@pytest.mark.parametrize("history", [None, "with a journal", "without one"])
def test_rows_that_wait_for_room_are_not_complete_before_they_are_held(tmp_path, history):
    """Beside the last row of a batch there is no room for the next batch."""
    worker = LiveOnly.with_wire()
    if history:
        earlier = {key: [row(key)[1]] for key in range(6)}
        worker = WithHistory.with_wire(history=earlier)

    async def main():
        dataset = live_dataset(
            tmp_path,
            worker,
            journal=history != "without one",
            latency=3600,
            unpublished_bytes=16_000,
        )
        listener = await listen(dataset, 0)
        worker.wire.send(row(5), progress(5))
        await listener.until(lambda l: l.seqs[-1:] == [5])
        if history:  # The history ends where the capture has begun.
            await until(lambda: hub_of(dataset)._lanes["default"].base is None)
        batches = [list(range(first, first + 10)) for first in range(10, 60, 10)]
        for keys in batches:
            worker.wire.send(frame(keys))
            await listener.until(lambda l, last=keys[-1]: l.seqs[-1:] == [last] or l.of(Gap))
        expected = [*(range(5) if history else ()), 5, *range(10, 60)]
        assert listener.seqs == expected and not listener.of(Gap)
        assert hub_of(dataset).status()["overflows"] == 0
        await listener.close()
        await until(lambda: not dataset._backend._runs)  # The end publishes the rest.
        [(first, last)] = await covered(dataset)
        assert (first, last) == (0 if history else 5, 58)
        assert [seq for _, seq, _ in await stored(dataset, first, last)] == expected[:-1]
        assert await dataset.declared_gaps() == []

    run(main())


@pytest.mark.parametrize("journal", [True, False])
def test_what_does_not_fit_takes_no_later_row_of_another_shard_along(tmp_path, journal):
    """What was held is dropped for it, so the history is needed as far as that goes."""
    history = {key: [row(key)[1]] for key in range(6)}
    history |= {100: [row(100, x="x" * 30_000)[1]], 200: [row(200)[1]]}
    worker = WithHistory.with_wire(
        history=history, live_shards=shards(a=["default"], b=["default"])
    )

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=journal, unpublished_bytes=16_000)
        listener = await listen(dataset, 0)
        for shard in "ab":
            worker.wire.send(row(5), progress(5), shard=shard)
        await until(lambda: published_through(dataset, 5))
        await until(lambda: hub_of(dataset)._lanes["default"].base is None)
        worker.wire.send(row(200), shard="b")
        await listener.until(lambda l: 200 in l.seqs)
        worker.wire.send(row(100, x="x" * 30_000), shard="a")
        await until(lambda: hub_of(dataset).status()["overflows"])
        for shard in "ab":
            worker.wire.send(progress(300), shard=shard)
        await until(lambda: published_through(dataset, 300))
        assert [seq for _, seq, _ in await stored(dataset, 6, 300)] == [100, 200]
        await listener.until(lambda l: 100 in l.seqs)
        assert [seq for seq in listener.seqs if seq > 5] == [200, 100]
        await listener.close()

    run(main())


def is_told_in_order(listener, key):
    """Whether the first row with a key came before anything that calls it complete."""
    for event in listener.events:
        if isinstance(event, Rows) and key in [found for found, _ in event.rows]:
            return True
        if isinstance(event, Watermark) and event.through_key >= key:
            return False
    return False


@pytest.mark.parametrize("journal", [True, False])
@pytest.mark.parametrize("lost", ["reported", "without room"])
def test_records_of_the_history_come_before_later_ones(tmp_path, journal, lost):
    """Shard "b" waits with a later row while shard "a" has lost what the history has."""
    history = {key: [row(key)[1]] for key in (5, 10, 15, 18)}
    worker = WithHistory.with_wire(
        history=history, live_shards=shards(a=["default"], b=["default"])
    )

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=journal, unpublished_bytes=16_000)
        strict = await listen(dataset, 5, ordered=True)
        plain = await listen(dataset, 5)
        for shard in "ab":
            worker.wire.send(row(10), progress(10), shard=shard)
        await until(lambda: published_through(dataset, 10))
        await until(lambda: hub_of(dataset)._lanes["default"].base is None)
        worker.wire.send(row(18), progress(25), shard="b")
        await plain.until(lambda l: 18 in l.seqs)
        if lost == "reported":
            worker.wire.send(report_gap(11, 20), shard="a")
        else:
            frame = pd.DataFrame({"key": [15, 20], "seq": [15, 20], "x": ["x" * 30_000, ""]})
            history[15], history[20] = [row(15, x="x" * 30_000)[1]], [row(20)[1]]
            worker.wire.send(frame, shard="a")
        worker.wire.send(progress(25), shard="a")
        await until(lambda: published_through(dataset, 25))
        later = [15, 18] if lost == "reported" else [15, 18, 20]
        await strict.until(lambda l: l.seqs and l.seqs[-1] == later[-1])
        assert [seq for seq in strict.seqs if seq > 10] == later
        await plain.until(lambda l: 15 in l.seqs)  # It does not wait for the other one.
        assert is_told_in_order(strict, 15) and is_told_in_order(plain, 15)
        assert [seq for _, seq, _ in await stored(dataset, 11, 25)] == later
        for listener in (strict, plain):
            await listener.close()

    run(main())


async def leave_room(hub, wire, key, room, shard):
    """Sends rows with an open key until the journal has about ``room`` bytes left."""

    def left():
        # Room for two more states is always kept.
        head = _framed(_STATE, json.dumps(hub._state()).encode())
        return hub._journal._limit - hub._journal.size - 2 * len(head)

    async def send(size):
        before, count = left(), hub.counts["journal_syncs"]
        wire.send(row(key, x="x" * size), shard=shard)
        await until(lambda: hub.counts["journal_syncs"] > count)
        return before - left() - size

    while left() > room + 5000:
        await send(1000)
    others = await send(0)
    await send(left() - room - others)
    return left()


@pytest.mark.parametrize("room", [0, 100, 300, 500, 1000])
def test_a_gap_that_the_history_fills_is_not_published_without_its_records(tmp_path, room):
    """However much of it finds room in the journal."""
    history = {key: [row(key)[1]] for key in (5, 10, 15)}
    worker = WithHistory.with_wire(
        history=history, live_shards=shards(a=["default"], b=["default"])
    )

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=16_000)
        listener = await listen(dataset, 5)
        for shard in "ab":
            worker.wire.send(row(10), progress(10), shard=shard)
        await until(lambda: published_through(dataset, 10))
        hub = hub_of(dataset)
        await until(lambda: hub._lanes["default"].base is None)
        worker.wire.send(progress(29), shard="b")
        left = await leave_room(hub, worker.wire, 30, room, "b")
        assert room <= left < room + 300
        worker.wire.send(report_gap(11, 20), shard="a")
        await until(lambda: published_through(dataset, 20))
        assert [seq for _, seq, _ in await stored(dataset, 11, 20)] == [15]
        await listener.until(lambda l: 15 in l.seqs)
        assert is_told_in_order(listener, 15)
        assert not hub.counts["overflows"]
        await listener.close()

    run(main())


@pytest.mark.parametrize("journal", [True, False])
@pytest.mark.parametrize("late", [[25], [220], [25, 220]])
@pytest.mark.parametrize("size", [30, 30_000])
def test_a_late_row_that_does_not_fit_is_published(tmp_path, journal, late, size):
    """The partition is published through 199 and shard "a" is complete through 250. The row at
    25 comes too late for the one, the row at 220 only for the other."""
    history = {5: [row(5)[1]]}
    worker = WithHistory.with_wire(
        history=history, live_shards=shards(a=["default"], b=["default"])
    )

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=journal, unpublished_bytes=16_000)
        listener = await listen(dataset, 5)
        for shard in "ab":
            worker.wire.send(row(5), progress(5), progress(50), shard=shard)
        await until(lambda: published_through(dataset, 50))
        await until(lambda: hub_of(dataset)._lanes["default"].base is None)
        worker.wire.send(row(200), shard="b")
        worker.wire.send(progress(250), shard="a")
        await listener.until(lambda l: 200 in l.seqs)
        await until(lambda: published_through(dataset, 199))
        history.update({key: [row(key, x="x" * size)[1]] for key in late} | {200: [row(200)[1]]})
        frame = pd.DataFrame({"key": late, "seq": late, "x": ["x" * size] * len(late)})
        worker.wire.send(frame, shard="a")
        await until(lambda: hub_of(dataset).counts["rows"] == 3 + len(late))
        for shard in "ab":
            worker.wire.send(progress(300), shard=shard)
        await until(lambda: published_through(dataset, 300))
        await until(lambda: not hub_of(dataset)._late)
        assert hub_of(dataset).status()["overflows"] == (size > 16_000)
        assert [seq for _, seq, _ in await stored(dataset, 6, 300)] == sorted([*late, 200])
        assert await covered(dataset) == [(5, 300)]
        assert await dataset.declared_gaps() == []
        if 25 in late:
            await listener.until(lambda l: l.of(Invalidated))
        await listener.close()

    run(main())


class SlowHistory(WithHistory):
    """What is asked for is given later, as it was when somebody asked."""

    gate: asyncio.Event

    async def _retrieve_range(self, from_key, to_key):
        found = [each async for each in super()._retrieve_range(from_key, to_key)]
        await self.gate.wait()
        for each in found:
            yield each


@pytest.mark.parametrize("journal", [True, False])
@pytest.mark.parametrize("base", [50, 5])
def test_a_late_row_that_does_not_fit_can_miss_the_history(tmp_path, journal, base):
    """Its key is among those that are being read when it comes, or that are published next.
    Nobody else would have anything published within an hour."""
    history = {5: [row(5)[1]]}
    worker = SlowHistory.with_wire(
        history=history, live_shards=shards(a=["default"], b=["default"])
    )

    async def main():
        worker.gate = asyncio.Event()
        dataset = live_dataset(
            tmp_path, worker, journal=journal, latency=3600, unpublished_bytes=16_000
        )
        listener = await listen(dataset, 5)
        worker.wire.send(progress(base), shard="b")
        worker.wire.send(row(5), progress(base), shard="a")
        await until(lambda: (5, base) in worker.wire.ranges)
        for shard in "ab":
            worker.wire.send(progress(50), shard=shard)
        await until(lambda: hub_of(dataset)._lanes["default"].complete_through() == 50)
        history[25] = [row(25, x="x" * 30_000)[1]]
        worker.wire.send(row(25, x="x" * 30_000), row(60), progress(60), shard="a")
        worker.wire.send(progress(60), shard="b")
        await until(lambda: hub_of(dataset).status()["overflows"])
        worker.gate.set()
        await until(lambda: hub_of(dataset)._lanes["default"].watermark == 60)
        await hub_of(dataset)._publish_now()
        assert [seq for _, seq, _ in await stored(dataset, 5, 60)] == [5, 25, 60]
        assert await dataset.declared_gaps() == []
        await listener.until(lambda l: 60 in l.seqs)
        await listener.close()

    run(main())


def test_a_late_row_that_does_not_fit_waits_for_the_storage(tmp_path):
    """Until it can be published, no more is taken. The end of the capture does not wait."""
    worker = WithHistory.with_wire(history={5: [row(5)[1]]})

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=16_000)
        listener = await listen(dataset, 5)
        worker.wire.send(row(5), progress(50))
        hub = hub_of(dataset)
        await until(lambda: hub._lanes["default"].published == 50 and not hub._is_cycling)
        with outage(tmp_path / "data"):
            worker.wire.send(row(25, x="x" * 30_000), row(60), progress(70))
            await until(lambda: hub.status()["late_rows_waiting"] == 1)
            failed = hub.counts["publication_failures"]
            await until(lambda: hub.counts["publication_failures"] >= failed + 2)
            assert hub.status()["late_rows_waiting"] == 1 and listener.seqs == [5]
        await listener.until(lambda l: l.seqs[-1:] == [60])
        await until(lambda: hub._lanes["default"].published == 70 and not hub._is_cycling)
        assert [seq for _, seq, _ in await stored(dataset, 6, 70)] == [25, 60]
        with outage(tmp_path / "data"):
            worker.wire.send(row(26, x="x" * 30_000))
            await until(lambda: hub.status()["late_rows_waiting"] == 1)
            async with asyncio.timeout(20):
                await hub.close()
        await listener.subscription.close()
        with contextlib.suppress(Exception):
            await listener.task

    run(main())


def test_a_late_row_that_does_not_fit_is_a_gap_also_in_earlier_captures(tmp_path):
    """Without a history nobody else has it, whoever has published its key."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=16_000)
        listener = await listen(dataset)
        worker.wire.send(row(5), progress(50))
        await until(lambda: published_through(dataset, 50))
        await listener.close()
        await until(lambda: not dataset._backend._runs)
        listener = await listen(dataset)
        worker.wire.send(row(25, x="x" * 30_000), row(60), progress(60))
        await until(lambda: published_through(dataset, 60))
        found = {(g.from_key, g.to_key, g.reason) for g in await dataset.declared_gaps()}
        assert found == {(25, 25, "overflow"), (51, 59, "reconnect")}
        await listener.close()

    run(main())


@pytest.mark.parametrize("has_history", [True, False])
def test_the_end_after_a_break_does_not_complete_a_key_that_may_lack_rows(tmp_path, has_history):
    both = [row(10, seq)[1] for seq in (10, 11)]
    worker = LiveOnly.with_wire()
    if has_history:
        worker = WithHistory.with_wire(history={5: [row(5)[1]], 10: both})

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset, 5)
        worker.wire.send(row(5), progress(5))
        await until(lambda: published_through(dataset, 5))
        await until(lambda: hub_of(dataset)._lanes["default"].base is None)
        worker.wire.send(row(10), reconnect(), reconnect(lossless=True), END)
        await listener.until(lambda l: l.of(Ended))
        assert await covered(dataset) == [(5, 10)]
        found = [seq for _, seq, _ in await stored(dataset, 5, 10)]
        gaps = [] if has_history else [Gap("default", "default", 10, 10, (), "reconnect")]
        assert found == listener.seqs == ([5, 10, 11] if has_history else [5, 10])
        assert await dataset.declared_gaps() == listener.of(Gap) == gaps
        await listener.close()

    run(main())


@pytest.mark.parametrize("has_history", [True, False])
def test_a_gap_of_the_source_does_not_hide_what_a_break_has_cost_before_it(tmp_path, has_history):
    worker = LiveOnly.with_wire()
    if has_history:
        worker = WithHistory.with_wire(history={key: [row(key)[1]] for key in (10, 12, 16, 19, 20)})

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset, 10)
        worker.wire.send(row(10), progress(10))
        await until(lambda: published_through(dataset, 10))
        worker.wire.send(reconnect(), reconnect(lossless=True), lambda c: c.report_gap(15, 17))
        worker.wire.send(row(20), progress(20))
        await until(lambda: published_through(dataset, 20))
        found = [(g.from_key, g.to_key, g.reason) for g in await dataset.declared_gaps()]
        if has_history:
            assert found == []
            assert [seq for _, seq, _ in await stored(dataset, 10, 20)] == [10, 12, 16, 19, 20]
        else:
            known = [(11, 14, "reconnect"), (15, 17, "source"), (18, 19, "reconnect")]
            assert sorted(found) == known
            assert [(g.from_key, g.to_key, g.reason) for g in listener.of(Gap)] == known
        await listener.close()

    run(main())


def test_a_lossless_reconnect_does_not_excuse_a_lossy_one_before_it(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(10), progress(10), reconnect(), reconnect(lossless=True))
        worker.wire.send(row(20), reconnect(lossless=True), row(30), progress(30))
        await until(lambda: published_through(dataset, 30))
        await listener.until(lambda l: l.seqs == [10, 20, 30])
        for gaps in (await dataset.declared_gaps(), listener.of(Gap)):
            assert [(g.from_key, g.to_key, g.reason) for g in gaps] == [(11, 19, "reconnect")]
        await listener.close()

    run(main())


@pytest.mark.parametrize("given, missed", ["pq", "qp"])
def test_the_same_record_in_two_partitions_is_given_once_in_each(tmp_path, given, missed):
    worker = LiveOnly.with_wire(live_shards=shards(a=["p", "q"]))

    async def main():
        dataset = live_dataset(tmp_path, worker, buffer_bytes=20_000)
        slow = await dataset.subscribe(10)
        fast = await listen(dataset, 10)
        same = row(10, 10, "X")
        worker.wire.send(LiveRows(given, same), shard="a")
        # The reader has the record of one partition, and then falls behind.
        async for event in slow:
            if isinstance(event, Rows):
                assert (event.partition, event.rows) == (given, [same])
                break
        worker.wire.send(LiveRows(missed, same), shard="a")
        for key in range(11, 211):
            worker.wire.send(LiveRows("pq"[key % 2], row(key, key, "x" * 1000)), shard="a")
            await fast.until(lambda l, n=key: l.seqs[-1:] == [n])
        worker.wire.send(progress(211), shard="a")
        await until(lambda: published_through(dataset, 211, "q"))
        reader = Listener(slow)
        await reader.until(lambda l: {209, 210} <= set(l.seqs))
        assert sorted(reader.seqs) == list(range(10, 211))
        assert [e.partition for e in reader.of(Rows) if (10, same[1]) in e.rows] == [missed]
        await reader.close()
        await fast.close()

    run(main())


def test_the_gaps_of_names_with_a_slash_are_apart(tmp_path):
    """Partition "a" of shard "b/c", and partition "a/b" of shard "c"."""
    worker = LiveOnly.with_wire(live_shards=shards(**{"b/c": ["a"], "c": ["a/b"]}))
    places = [("a", "b/c"), ("a/b", "c")]

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset, 10)
        for _, shard in places:
            worker.wire.send(row(10), progress(10), reconnect(), row(20), progress(20), shard=shard)
        for partition, _ in places:
            await until(lambda p=partition: published_through(dataset, 20, p))
        await listener.until(lambda l: len(l.seqs) == 4)
        # Also for a reader that finds them in the table.
        later = await listen(dataset, 10, poll_interval=0.02)
        await later.until(lambda l: len(l.seqs) == 4)
        for gaps in (await dataset.declared_gaps(), listener.of(Gap), later.of(Gap)):
            found = sorted((g.partition, g.shard, g.from_key, g.to_key) for g in gaps)
            assert found == [(*place, 11, 19) for place in places]
        [gap] = [gap for gap in await dataset.declared_gaps() if gap.partition == "a"]
        await dataset.fill_gap(gap, [row(15)])
        [left] = await dataset.declared_gaps()
        assert (left.partition, left.shard) == places[1]
        await later.close()
        await listener.close()

    run(main())


def test_gap_names_are_unique_and_mostly_as_before():
    def name(partition, shard):
        return Gap(partition, shard, 5, 9, (), "source").name

    assert name("hall-2.readings", "sensor_1") == "gap/hall-2.readings/sensor_1/5"
    # No other name is one that an earlier release could have given to another gap.
    assert name("a/b", "s") == "gap2/a%2Fb/s/5" and name("a%2Fb", "s") == "gap2/a%252Fb/s/5"
    parts = ["a", "a/b", "b/c", "c", "a%2Fb", "a%b", "", "/"]
    assert len({name(one, other) for one in parts for other in parts}) == len(parts) ** 2


async def earlier_release(dataset):
    """Somebody who publishes facts as they were once."""
    return await _core.Publisher.acquire(
        dataset.storage,
        await _core.WriterLease.start(dataset.storage, dataset.stream_id),
        dataset._spec,
        dataset.schema,
        coordinator_id="earlier",
        key_column="key",
        private=dataset._private,
        publish=dataset.publish_config,
    )


def test_a_gap_of_an_earlier_release_is_not_replaced_by_another_one(tmp_path):
    """It names the partition "a%2Fb" as it is, which is how "a/b" is written now."""
    worker = LiveOnly.with_wire(live_shards=shards(s=["a%2Fb", "a/b"]))
    gap = Gap("a%2Fb", "s", 11, 19, ("S",), "reconnect")

    async def main():
        dataset = live_dataset(tmp_path, worker)
        await dataset.initialize()
        publisher = await earlier_release(dataset)
        await publisher.publish([], {"gap/a%2Fb/s/11": gap.to_fact()})
        listener = await listen(dataset)
        worker.wire.send(LiveRows("a/b", row(10)), progress(10), reconnect(), shard="s")
        worker.wire.send(LiveRows("a/b", row(20)), progress(25), shard="s")
        await until(lambda: published_through(dataset, 25, "a/b"))
        found = [(g.partition, g.from_key, g.to_key) for g in await dataset.declared_gaps()]
        # The break has concerned both, and the earlier gap is there as it was.
        assert sorted(found) == [("a%2Fb", 11, 19), ("a/b", 11, 19)]
        assert (await dataset._snapshot()).facts["gap/a%2Fb/s/11"] == gap.to_fact()
        await dataset.fill_gap(gap, [row(15)])
        assert {g.partition for g in await dataset.declared_gaps()} == {"a/b"}
        await listener.close()

    run(main())


def heard_of(listener, key):
    """It was given a record, or was told to read its key again."""
    again = [keys for event in listener.of(Invalidated) for keys in event.intervals]
    return key in listener.seqs or any(first <= key <= last for first, last in again)


@pytest.mark.parametrize("journal", [True, False])
@pytest.mark.parametrize("size", [30, 30_000])
def test_a_late_row_that_does_not_fit_is_published_while_the_history_is_joined(
    tmp_path, journal, size
):
    """Somebody had the keys through 50 published before the source is complete through 30."""
    history = {5: [row(5)[1]]}
    worker = WithHistory.with_wire(history=history)

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=journal, unpublished_bytes=16_000)
        await dataset.ensure_data(5, 50)
        listener = await listen(dataset, 5)
        worker.wire.send(progress(30))
        lane = hub_of(dataset)._lanes["default"]
        await until(lambda: (lane.published, lane.covered, lane.base) == (30, 50, 50))
        history[40] = [row(40, x="x" * size)[1]]
        worker.wire.send(row(40, x="x" * size))
        if size > 16_000:
            # Nothing else has to come before it is published.
            await until(lambda: hub_of(dataset).counts["revisions"] == 1)
            assert [seq for _, seq, _ in await stored(dataset, 5, 50)] == [5, 40]
        worker.wire.send(row(60), progress(60))
        await until(lambda: published_through(dataset, 60))
        await listener.until(lambda l: l.seqs[-1] == 60 and heard_of(l, 40))
        assert await stored(dataset, 5, 60) == [(5, 5, ""), (40, 40, "x" * size), (60, 60, "")]
        assert await covered(dataset) == [(5, 60)] and await dataset.declared_gaps() == []
        assert worker.wire.ranges[0] == (5, 50)
        await listener.close()

    run(main())


@pytest.mark.parametrize("size", [30, 30_000])
def test_a_late_row_for_keys_that_nobody_has_published_holds_nothing_up(tmp_path, size):
    """The keys 21 to 39 were left out, and the ones before 5 are not in the table either."""
    history = {5: [row(5)[1]]}
    worker = WithHistory.with_wire(history=history)

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=16_000)
        await dataset.ensure_data(5, 20)
        await dataset.ensure_data(40, 50)
        listener = await listen(dataset, 5)
        worker.wire.send(progress(12))
        lane = hub_of(dataset)._lanes["default"]
        await until(lambda: (lane.published, lane.base) == (12, 50))
        late = [3, 30, 45]
        history.update({key: [row(key, x="x" * size)[1]] for key in late})
        worker.wire.send(*(row(key, x="x" * size) for key in late))
        await until(lambda: hub_of(dataset).counts["late_rows"] >= 3 or size < 16_000)
        worker.wire.send(row(60), progress(60))
        await until(lambda: published_through(dataset, 60))
        await until(lambda: not hub_of(dataset)._late)
        await listener.until(lambda l: l.seqs[-1] == 60 and heard_of(l, 30) and heard_of(l, 45))
        assert await covered(dataset) == [(5, 60)]
        assert [seq for _, seq, _ in await stored(dataset, 5, 60)] == [5, 30, 45, 60]
        assert hub_of(dataset).counts["publication_failures"] == 0
        # Whoever wants the first key gets it from the history.
        await dataset.ensure_data(3, 4)
        assert [seq for _, seq, _ in await stored(dataset, 3, 60)] == [3, 5, 30, 45, 60]
        await listener.close()

    run(main())


class EarlyHistory(WithHistory):
    """The history from 21 on was read long before anybody gets it."""

    async def _retrieve_range(self, from_key, to_key):
        found = [each async for each in super()._retrieve_range(from_key, to_key)]
        if from_key == 21:
            await self.wire.gate.wait()
        for each in found:
            yield each


@pytest.mark.parametrize("journal", [True, False])
@pytest.mark.parametrize("size", [30, 30_000])
def test_a_late_row_waits_for_a_history_that_was_read_before_it(tmp_path, journal, size):
    """The keys 21 to 39 are not in the table yet, and who reads them now misses the row."""
    history = {5: [row(5)[1]]}
    worker = EarlyHistory.with_wire(history=history)
    worker.wire.gate = asyncio.Event()

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=journal, unpublished_bytes=16_000)
        await dataset.ensure_data(5, 20)
        await dataset.ensure_data(40, 50)
        listener = await listen(dataset, 45)
        worker.wire.send(row(60), progress(60))
        await until(lambda: published_through(dataset, 60))
        hub = hub_of(dataset)
        await until(lambda: hub._lanes["default"].is_ready)
        reading = asyncio.ensure_future(dataset.ensure_data(21, 39))
        await until(lambda: (21, 39) in worker.wire.ranges)
        history[30] = [row(30, x="x" * size)[1]]
        history[45] = [row(45)[1]]
        worker.wire.send(row(30, x="x" * size), row(45))
        await until(lambda: hub._waits_for_reads)
        if size < 16_000:
            # The other late row does not wait for that.
            await listener.until(lambda l: heard_of(l, 45))
        worker.wire.gate.set()
        await reading
        await listener.until(lambda l: heard_of(l, 45))
        await until(lambda: hub._is_empty())
        assert [seq for _, seq, _ in await stored(dataset, 5, 60)] == [5, 30, 45, 60]
        assert await covered(dataset) == [(5, 60)]
        assert hub.counts["publication_failures"] == 0
        await listener.close()

    run(main())


def test_a_late_row_is_told_to_who_reads_the_table_meanwhile(tmp_path):
    """Who has read the table continues after the notices that came until then."""
    history = {5: [row(5)[1]]}
    worker = WithHistory.with_wire(history=history)

    async def main():
        dataset = live_dataset(tmp_path, worker, check_interval=3600)
        listener = await listen(dataset, 5)
        worker.wire.send(row(5), progress(50))
        # The table has the keys a little before the hub knows it. Whoever comes in between
        # reads them in two parts, and gets the late row as a row of the second one.
        await until(lambda: hub_of(dataset)._lanes["default"].published == 50)
        async with asyncio.timeout(20), await dataset.subscribe(5) as reader:
            events = aiter(reader)
            assert (await anext(events)).rows[0][0] == 5
            history[25] = [row(25)[1]]
            worker.wire.send(row(25))
            await listener.until(lambda l: heard_of(l, 25))
            found = await anext(events)
            while not isinstance(found, Invalidated):
                found = await anext(events)
            assert found.intervals == ((25, 25),)
        await listener.close()

    run(main())


def test_a_late_row_before_the_first_key_of_the_capture_holds_nothing_up(tmp_path, caplog):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(5), progress(50))
        await until(lambda: published_through(dataset, 50))
        worker.wire.send(row(3), row(25), row(60), progress(60))
        await until(lambda: published_through(dataset, 60))
        await until(lambda: not hub_of(dataset)._late)
        assert [seq for _, seq, _ in await stored(dataset, 5, 60)] == [5, 25, 60]
        # The table does not have the key, and it does not say otherwise.
        assert await covered(dataset) == [(5, 60)]
        assert hub_of(dataset).counts["publication_failures"] == 0
        assert "'default' gave late records for the keys [3, 3]" in caplog.text
        await listener.close()

    run(main())


@pytest.mark.parametrize("journal", [True, False])
@pytest.mark.parametrize("size", [30, 30_000])
def test_a_late_row_outlives_a_capture_that_ends_without_the_storage(tmp_path, journal, size):
    """The history is not read again for keys that are published, so the next capture has to
    know that one of them misses a row."""
    history = {5: [row(5)[1]]}
    worker = WithHistory.with_wire(history=history)

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=journal, unpublished_bytes=16_000)
        listener = await listen(dataset, 5)
        worker.wire.send(row(5), progress(50))
        hub = hub_of(dataset)
        await until(lambda: hub._lanes["default"].published == 50 and not hub._is_cycling)
        with outage(tmp_path / "data"):
            history[25] = [row(25, x="x" * size)[1]]
            failed = hub.counts["publication_failures"]
            worker.wire.send(row(25, x="x" * size))
            await until(lambda: hub.counts["publication_failures"] >= failed + 2)
            assert hub.status()["late_rows_waiting"] == 1
            await leave(listener)
            await until(lambda: hub._closed.is_set())
            await until(lambda: not dataset._backend._runs)
        history[60] = [row(60)[1]]
        listener = await listen(dataset, 5)
        worker.wire.send(row(60), progress(70))
        await until(lambda: published_through(dataset, 70))
        await until(lambda: hub_of(dataset).counts["revisions"] == 1)
        assert await stored(dataset, 5, 70) == [(5, 5, ""), (25, 25, "x" * size), (60, 60, "")]
        assert await covered(dataset) == [(5, 70)] and await dataset.declared_gaps() == []
        await listener.until(lambda l: heard_of(l, 25))
        await listener.close()
        await until(lambda: not dataset._backend._runs)
        # That is done now, and the capture after it does not do it again.
        ranges = len(worker.wire.ranges)
        listener = await listen(dataset, 70)
        worker.wire.send(progress(80))
        await until(lambda: published_through(dataset, 80))
        assert not [found for found in worker.wire.ranges[ranges:] if found[0] <= 25]
        assert hub_of(dataset).counts["revisions"] == 0
        await listener.close()

    run(main())


class BrokenHistory(WithHistory):
    """The history cannot be read for a while."""

    is_broken = False

    async def _retrieve_range(self, from_key, to_key):
        if type(self).is_broken:
            raise ConnectionError("the history is not there")
        async for each in super()._retrieve_range(from_key, to_key):
            yield each


@pytest.mark.parametrize("journal", [True, False])
def test_late_rows_outlive_several_captures_without_the_storage(tmp_path, journal):
    history = {5: [row(5)[1]]}
    worker = BrokenHistory.with_wire(history=history)
    late = [25, 35]

    async def lose(dataset, listener, key):
        """A capture that takes a late row and ends before it can store it."""
        hub = hub_of(dataset)
        lane = hub._lanes["default"]
        await until(lambda: 50 in (lane.covered, lane.published) and not hub._is_cycling)
        worker.is_broken = True
        with outage(tmp_path / "data"):
            history[key] = [row(key, x="x" * 30_000)[1]]
            worker.wire.send(row(key, x="x" * 30_000))
            await until(lambda: hub.status()["late_rows_waiting"] == 1)
            await leave(listener)
            await until(lambda: hub._closed.is_set())
            await until(lambda: not dataset._backend._runs)

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=journal, unpublished_bytes=16_000)
        listener = await listen(dataset, 5)
        worker.wire.send(row(5), progress(50))
        for key in late:
            await lose(dataset, listener, key)
            listener = await listen(dataset, 5)
            await until(lambda: hub_of(dataset).counts["publication_failures"])
        worker.is_broken = False
        await until(lambda: hub_of(dataset).counts["revisions"] == 2)
        assert [seq for _, seq, _ in await stored(dataset, 5, 50)] == [5, *late]
        assert await dataset.declared_gaps() == []
        await listener.close()

    run(main())


async def joined_through(dataset, key):
    """The history was compared with the live input, and nothing goes on."""
    lane, hub = hub_of(dataset)._lanes["default"], hub_of(dataset)
    await until(lambda: lane.published == key and lane.base is None and not hub._is_cycling)


@pytest.mark.parametrize("journal", [True, False])
def test_a_late_row_does_not_wait_for_a_later_one_of_its_batch(tmp_path, journal):
    history = {5: [row(5)[1]]}
    worker = WithHistory.with_wire(history=history)

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=journal, latency=3600)
        await dataset.ensure_data(5, 50)
        listener = await listen(dataset, 5)
        worker.wire.send(progress(50), progress(51))
        await joined_through(dataset, 51)
        history.update({key: [row(key)[1]] for key in (25, 75)})
        worker.wire.send(progress(80), pd.DataFrame({"key": [25, 75], "seq": [25, 75], "x": ""}))
        await until(lambda: hub_of(dataset).counts["revisions"] == 1)
        assert await covered(dataset) == [(5, 51)]
        assert [seq for _, seq, _ in await stored(dataset, 5, 51)] == [5, 25]
        assert hub_of(dataset).status()["late_rows_waiting"] == 1
        worker.wire.send(END)
        await listener.until(lambda l: l.of(Ended))
        assert await covered(dataset) == [(5, 80)]
        assert [seq for _, seq, _ in await stored(dataset, 5, 80)] == [5, 25, 75]
        await listener.close()

    run(main())


@pytest.mark.parametrize("journal", [True, False])
@pytest.mark.parametrize("size", [30, 30_000])
def test_a_published_key_does_not_wait_for_an_unpublished_one_of_its_batch(
    tmp_path, journal, size
):
    """The next capture reads the first of them again, also if it never gets to the other."""
    history = {5: [row(5)[1]]}
    worker = WithHistory.with_wire(history=history)

    async def main():
        dataset = live_dataset(
            tmp_path, worker, journal=journal, latency=3600, unpublished_bytes=16_000
        )
        await dataset.ensure_data(5, 50)
        listener = await listen(dataset, 5)
        worker.wire.send(progress(50), progress(51))
        await joined_through(dataset, 51)
        hub = hub_of(dataset)
        with outage(tmp_path / "data"):
            both = {"key": [25, 75], "seq": [25, 75], "x": ["x" * size] * 2}
            history.update({key: [row(key, x="x" * size)[1]] for key in both["key"]})
            worker.wire.send(progress(80), pd.DataFrame(both))
            await until(lambda: hub.status()["late_rows_waiting"] == 2)
            await leave(listener)
            await until(lambda: hub._closed.is_set())
        listener = await listen(dataset, 5)
        worker.wire.send(progress(52), progress(60), END)
        await listener.until(lambda l: l.of(Ended))
        [(first, last)] = await covered(dataset)
        found = [seq for _, seq, _ in await stored(dataset, first, last)]
        assert (first, found) == (5, [5, 25] if last < 75 else [5, 25, 75])
        await listener.close()
        await until(lambda: not dataset._backend._runs)
        assert dataset._backend.is_idle  # Whoever publishes the other one reads its history.
        await dataset.ensure_data(5, 80)
        assert [seq for _, seq, _ in await stored(dataset, 5, 80)] == [5, 25, 75]

    run(main())


@pytest.mark.parametrize("ends", [True, False])
def test_what_the_captures_leave_does_not_grow(tmp_path, ends):
    """Nobody has published these keys, so the history will give them anyway."""
    history = {5: [row(5)[1]]}
    worker = WithHistory.with_wire(history=history)

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=False)
        table = (dataset.storage.location, dataset.stream_id)

        def spans():
            return [s for (owner, _), rest in _RESTS.items() for s in rest.spans if owner == table]

        await dataset.ensure_data(5, 50)
        for key in range(80, 90):
            listener = await listen(dataset, 5)
            worker.wire.send(progress(50), progress(51))
            await joined_through(dataset, 51)
            hub = hub_of(dataset)
            with outage(tmp_path / "data"):
                history[key] = [row(key)[1]]
                worker.wire.send(progress(key), row(key))
                await until(lambda hub=hub: hub.status()["late_rows_waiting"] == 1)
                await leave(listener)
                await until(lambda hub=hub: hub._closed.is_set())
            await until(lambda: not dataset._backend._runs)
            assert LocalBackend().is_idle and not dataset._backend.is_idle
            assert spans() == [("default", 80, key)]
        # The storage is there again, and it shows that nothing is missing.
        listener = await listen(dataset)
        if ends:
            worker.wire.send(END)
            await listener.until(lambda l: l.of(Ended))
        await listener.close()
        await until(lambda: not dataset._backend._runs)
        assert await covered(dataset) == [(5, 51)]
        assert dataset._backend.is_idle and spans() == []
        await dataset.ensure_data(5, 100)
        assert [seq for _, seq, _ in await stored(dataset, 5, 100)] == [5, *range(80, 90)]

    run(main())


def test_a_table_with_many_parts_leaves_few_spans(tmp_path):
    """What is published of the keys to read again are more parts than the limit."""
    parts, big = range(0, 160, 2), "x" * 30_000
    history = {key: [row(key)[1]] for key in parts}
    gate, is_reading = asyncio.Event(), asyncio.Event()

    class Gated(WithHistory):
        async def _retrieve_range(self, from_key, to_key):
            is_reading.set()
            await gate.wait()
            async for each in super()._retrieve_range(from_key, to_key):
                yield each

    worker = Gated.with_wire(history=history)

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=False, unpublished_bytes=16_000)
        table = (dataset.storage.location, dataset.stream_id)

        def spans():
            return [s for (owner, _), rest in _RESTS.items() for s in rest.spans if owner == table]

        gate.set()
        await asyncio.gather(*(dataset.ensure_data(key, key) for key in parts))
        assert await covered(dataset) == [(key, key) for key in parts]
        listener = await listen(dataset)
        with outage(tmp_path / "data"):
            late = [row(0, 1000, big), row(158, 1158, big)]
            for key, value in late:
                history[key].append(value)
            rows = pd.DataFrame([{"key": key, **value} for key, value in late])
            worker.wire.send(LiveRows("default", rows))
            await until(lambda: hub_of(dataset).status()["publication_failures"])
            await leave(listener)
            await until(lambda: not dataset._backend._runs)
        assert spans() == [("default", 0, 158)]
        gate.clear()
        is_reading.clear()
        listener = await listen(dataset)
        await is_reading.wait()
        hub = hub_of(dataset)
        await leave(listener)
        await until(hub._closed.is_set)
        left = spans()
        assert 1 <= len(left) <= _MOST_SPANS
        assert all(any(low <= key <= high for _, low, high in left) for key in parts)
        gate.set()
        listener = await listen(dataset)
        await until(lambda: not spans(), timeout=120)
        await listener.close()
        assert await covered(dataset) == [(key, key) for key in parts]
        for key, value in late:
            assert [seq for _, seq, _ in await stored(dataset, key, key)] == [key, value["seq"]]

    run(main(), timeout=240)


def test_what_the_captures_leave_together_are_few_spans():
    spans = [("p", key * key, key * key) for key in range(200)]
    rest = LiveRest((*spans, ("q", 1, 1)), {"a": "b"})
    few = rest.shortened()
    assert len([span for span in few.spans if span[0] == "p"]) == _MOST_SPANS
    for partition, key, _ in rest.spans:
        assert any(p == partition and low <= key <= high for p, low, high in few.spans)
    assert few.facts == rest.facts and few.shortened() == few


def test_the_published_keys_to_read_again_are_few_spans():
    def rows(*keys):
        batch = pa.RecordBatch.from_pydict({"key": pa.array(keys, pa.int64())})
        return _Entry("late", "s", _Marks(), rows=batch)

    owed = _Entry("owed", "s", _Marks(), keys=(40, 60))
    # The others stay apart, and what is not published is one span.
    found = _few_spans([rows(9, 7, 8, 30, 90), owed, rows(70, 30)], 50)
    assert found == [(7, 9), (30, 30), (40, 50), (51, 90)]
    keys = [key * key for key in range(1000)]
    found = _few_spans([rows(*keys)], 10**6)
    assert len(found) == _MOST_SPANS
    assert all(any(low <= key <= high for low, high in found) for key in keys)
    assert len(_few_spans([rows(*keys)], 10**5)) == _MOST_SPANS
    assert _few_spans([], 50) == []


@pytest.mark.parametrize("journal", [True, False])
@pytest.mark.parametrize("size", [30, 30_000])
def test_a_late_row_does_not_keep_a_source_from_its_end(tmp_path, journal, size):
    """The source ends without a record or a mark after the published keys."""
    history = {5: [row(5)[1]]}
    worker = WithHistory.with_wire(history=history)

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=journal, unpublished_bytes=16_000)
        await dataset.ensure_data(5, 20)
        listener = await listen(dataset, 5)
        history[3] = [row(3, x="x" * size)[1]]
        worker.wire.send(row(3, x="x" * size), END)
        await listener.until(lambda l: l.of(Ended))
        assert listener.seqs == [5] and await covered(dataset) == [(5, 20)]
        await listener.close()
        await dataset.ensure_data(1, 20)  # The history has the row.
        assert [seq for _, seq, _ in await stored(dataset, 1, 20)] == [3, 5]

    run(main())


def test_a_shorter_gap_does_not_replace_a_longer_one(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=16_000)
        listener = await listen(dataset)
        worker.wire.send(row(5), row(10), reconnect(), row(20), progress(21))
        await until(lambda: published_through(dataset, 21))
        longer = Gap("default", "default", 10, 19, (), "reconnect")
        assert await dataset.declared_gaps() == [longer]
        worker.wire.send(row(10, x="x" * 30_000), END)
        await listener.until(lambda l: l.of(Ended))
        shorter = Gap("default", "default", 10, 10, (), "overflow")
        assert listener.of(Gap) == await dataset.declared_gaps() == [longer, shorter]
        # The records of one key do not fill the others.
        await dataset.fill_gap(shorter, [row(10, 11)])
        assert await dataset.declared_gaps() == [longer]
        await dataset.fill_gap(longer, [row(15)])
        assert await dataset.declared_gaps() == []
        assert [seq for _, seq, _ in await stored(dataset, 5, 21)] == [5, 10, 11, 15, 20]
        await listener.close()

    run(main())


def report_gap(from_key, to_key):
    return lambda context: context.report_gap(from_key, to_key)


@pytest.mark.parametrize("comes_first", ["report", "records"])
def test_records_of_a_gap_end_only_their_keys_when_it_goes_on(tmp_path, comes_first):
    """The gap goes on in the moment in which somebody fills the declared part."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(5), report_gap(10, 19), row(21), progress(21))
        await until(lambda: published_through(dataset, 21))
        [gap] = await dataset.declared_gaps()
        assert gap == Gap("default", "default", 10, 19, (), "source")
        publishing = hub_of(dataset)._desk._publishing
        async with publishing:

            async def report():
                worker.wire.send(report_gap(10, 29), progress(31), END)
                await listener.until(lambda l: len(l.of(Gap)) == 2)

            async def waits(count):
                await until(lambda: len(publishing._waiters or ()) == count)

            if comes_first == "report":
                await report()
                await waits(1)
            filled = asyncio.ensure_future(dataset.fill_gap(gap, [row(15)]))
            await waits(2 if comes_first == "report" else 1)
            if comes_first == "records":
                await report()
        await filled
        await listener.until(lambda l: l.of(Ended))
        left = Gap("default", "default", 20, 29, (), "source")
        assert await dataset.declared_gaps() == [left]
        await dataset.fill_gap(left, [row(25)])
        assert await dataset.declared_gaps() == []
        assert [seq for _, seq, _ in await stored(dataset, 5, 31)] == [5, 15, 21, 25]
        await listener.close()

    run(main())


def test_a_gap_that_is_filled_before_it_is_declared_is_not_declared(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=3600, unpublished_bytes=16_000)
        listener = await listen(dataset)
        worker.wire.send(row(5), progress(21))
        await until(lambda: hub_of(dataset).status()["partitions"]["default"]["watermark"] == 21)
        await hub_of(dataset)._publish_now()
        worker.wire.send(row(10, x="x" * 30_000))
        await listener.until(lambda l: l.of(Gap))
        [gap] = listener.of(Gap)
        assert await dataset.declared_gaps() == []  # It waits for the next publication.
        await dataset.fill_gap(gap, [row(10)])
        # Another loss of the same key later is a new one.
        await hub_of(dataset)._publish_now()
        assert await dataset.declared_gaps() == []
        worker.wire.send(row(10, x="x" * 30_000), END)
        await listener.until(lambda l: l.of(Ended))
        assert await dataset.declared_gaps() == [gap]
        assert [seq for _, seq, _ in await stored(dataset, 5, 21)] == [5, 10]
        await listener.close()

    run(main())


async def seqs(dataset, from_key=5, to_key=31):
    return [seq for _, seq, _ in await stored(dataset, from_key, to_key)]


async def open_gaps(dataset):
    return [(gap.from_key, gap.to_key, gap.reason) for gap in await dataset.declared_gaps()]


def keys_of(gaps):
    return sorted(key for low, high, _ in gaps for key in range(low, high + 1))


@pytest.mark.parametrize("poll_interval", [None, 0.02])
def test_a_gap_that_goes_on_is_told_and_filled_in_parts(tmp_path, poll_interval):
    """The same for who follows the live records and who follows the table. What goes on has one
    part or two, for each of them: the capture may publish before the source has come further."""
    worker = LiveOnly.with_wire()
    lost = [*range(10, 30)]

    def told(listener):
        return [(gap.from_key, gap.to_key, gap.reason) for gap in listener.of(Gap)]

    async def main():
        dataset = live_dataset(tmp_path, worker)
        writer = await listen(dataset)
        listener = await listen(dataset, 5, poll_interval=poll_interval)
        worker.wire.send(row(5), report_gap(10, 19), row(21), progress(21))
        await until(lambda: published_through(dataset, 21))
        await listener.until(lambda l: l.of(Gap))
        worker.wire.send(report_gap(10, 29), progress(31))
        await until(lambda: published_through(dataset, 31))
        await listener.until(lambda l: len(keys_of(told(l))) >= len(lost))
        assert keys_of(told(listener)) == keys_of(await open_gaps(dataset)) == lost
        gaps = listener.of(Gap)
        assert told(listener)[0] == (10, 19, "source")
        missing = {15: row(15), 20: row(20), 25: row(25)}
        for gap in gaps:
            chosen = [each for key, each in missing.items() if gap.from_key <= key <= gap.to_key]
            await dataset.fill_gap(gap, chosen)
        assert await dataset.declared_gaps() == []
        assert await seqs(dataset) == [5, 15, 20, 21, 25]
        # Again, and as one gap, as somebody with another list of them has it.
        by_hand = Gap("default", "default", 10, 29, (), "source")
        for gap in (*gaps, replace(gaps[0], to_key=29), by_hand):
            chosen = [each for key, each in missing.items() if gap.from_key <= key <= gap.to_key]
            await dataset.fill_gap(gap, chosen)
        assert await dataset.declared_gaps() == []
        assert await seqs(dataset) == [5, 15, 20, 21, 25]
        await listener.close()
        await writer.close()

    run(main())


def test_a_longer_gap_after_a_fill_has_its_own_records(tmp_path):
    """The source reports the filled keys once more, as a part of a longer gap."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(5), report_gap(10, 19), row(21), progress(21))
        await until(lambda: published_through(dataset, 21))
        [first] = await dataset.declared_gaps()
        await dataset.fill_gap(first, [row(15), row(15)])  # There were two alike.
        worker.wire.send(report_gap(10, 29), progress(31))
        await until(lambda: published_through(dataset, 31))
        gaps = await dataset.declared_gaps()
        assert [(g.from_key, g.to_key, g.occurrence) for g in gaps] == [(10, 19, 1), (20, 29, 0)]
        assert listener.of(Gap)[1:] == gaps
        # The first one is over, whoever still has it.
        await dataset.fill_gap(first, [row(15), row(15)])
        assert await dataset.declared_gaps() == gaps
        assert await seqs(dataset) == [5, 15, 15, 21]
        # What is lost since then can look the same.
        again = Gap("default", "default", 10, 29, (), "source")
        for _ in range(2):
            await dataset.fill_gap(again, [row(15), row(16), row(25)])
            assert await dataset.declared_gaps() == []
            assert await seqs(dataset) == [5, 15, 15, 15, 16, 21, 25]
        await listener.close()

    run(main())


@pytest.mark.parametrize("filled", ["by the running capture", "after its end"])
def test_a_filled_gap_does_not_come_back_with_the_next_capture(tmp_path, filled):
    """The journal of the capture has it as a note."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=3600, unpublished_bytes=16_000)
        listener = await listen(dataset)
        worker.wire.send(row(5), progress(21))
        await until(lambda: hub_of(dataset).status()["partitions"]["default"]["watermark"] == 21)
        await hub_of(dataset)._publish_now()
        worker.wire.send(row(10, x="x" * 30_000))
        await listener.until(lambda l: l.of(Gap))
        [gap] = listener.of(Gap)
        if filled == "after its end":
            with outage(tmp_path / "data"):
                await leave(listener)
                await until(lambda: not dataset._backend._runs)
            await dataset.fill_gap(gap, [row(10)])
        else:
            await dataset.fill_gap(gap, [row(10)])
            await hub_of(dataset)._publish_now()
            assert await dataset.declared_gaps() == []
            await leave(listener)
        await until(lambda: not dataset._backend._runs)
        again = await listen(dataset, 5)
        worker.wire.send(END)
        await again.until(lambda l: l.of(Ended))
        assert again.of(Gap) == await dataset.declared_gaps() == []
        assert again.seqs == await seqs(dataset, 5, 21) == [5, 10]
        await again.close()

    run(main())


def test_keys_that_are_lost_again_after_they_were_filled_are_a_new_gap(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=16_000)
        live = await listen(dataset)
        poller = await listen(dataset, 5, poll_interval=0.02)
        worker.wire.send(row(5), row(21), progress(21))
        await until(lambda: published_through(dataset, 21))
        for count, seq in enumerate((111, 222, 333), 1):
            worker.wire.send(row(10, seq, "x" * 30_000))
            await until(dataset.declared_gaps)
            for listener in (live, poller):
                await listener.until(lambda l, count=count: len(l.of(Gap)) == count)
            if count == 3:  # Also when the capture is a new one.
                await leave(live)
                await until(lambda: not dataset._backend._runs)
            gap = live.of(Gap)[-1] if count == 2 else poller.of(Gap)[-1]
            assert await dataset.declared_gaps() == [gap]
            # Those of the losses before do not end this one.
            for number, earlier in enumerate(poller.of(Gap)[:-1]):
                await dataset.fill_gap(earlier, [row(10, (111, 222)[number])])
            assert await dataset.declared_gaps() == [gap]
            for _ in range(2):
                await dataset.fill_gap(gap, [row(10, seq)])
                assert await dataset.declared_gaps() == []
        assert set(poller.of(Gap)) == {Gap("default", "default", 10, 10, (), "overflow")}
        assert await seqs(dataset, 5, 21) == [5, 111, 222, 333, 21]
        await poller.close()

    run(main())


def test_a_filled_overflow_does_not_end_what_the_source_has_lost(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=16_000)
        listener = await listen(dataset)
        worker.wire.send(row(5), report_gap(10, 10), progress(21))
        await until(lambda: published_through(dataset, 21))
        worker.wire.send(row(10, 111, "x" * 30_000), END)
        await listener.until(lambda l: l.of(Ended))
        source, overflow = listener.of(Gap)
        assert (source.reason, overflow.reason) == ("source", "overflow")
        assert await dataset.declared_gaps() == [source, overflow]
        for _ in range(2):
            await dataset.fill_gap(overflow, [row(10, 111)])
            assert await dataset.declared_gaps() == [source]
        await dataset.fill_gap(source, [row(10, 112)])
        assert await dataset.declared_gaps() == []
        assert await seqs(dataset, 5, 21) == [5, 111, 112]
        await listener.close()

    run(main())


@pytest.mark.parametrize("reader", ["live", "poller", "next capture"])
def test_a_filled_loss_of_the_source_does_not_end_an_overflow(tmp_path, reader):
    """Both have the same key, and the table has the one of the source first."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=16_000)
        live = await listen(dataset)
        worker.wire.send(row(5), report_gap(10, 10), progress(21))
        await until(lambda: published_through(dataset, 21))
        poller = await listen(dataset, 5, poll_interval=0.02)
        worker.wire.send(row(10, 111, "x" * 30_000))
        for listener in (live, poller):
            await listener.until(lambda l: len(l.of(Gap)) == 2)
        if reader == "next capture":
            await leave(live)
            await until(lambda: not dataset._backend._runs)
            live = await listen(dataset, 5)
            await live.until(lambda l: len(l.of(Gap)) == 2)
        found = {gap.reason: gap for gap in (poller if reader == "poller" else live).of(Gap)}
        assert found.keys() == {"source", "overflow"}
        await dataset.fill_gap(found["source"], [row(10, 112)])
        assert await dataset.declared_gaps() == [found["overflow"]]
        late = await listen(dataset, 5, poll_interval=0.02)
        await late.until(lambda l: l.of(Gap) == [found["overflow"]])
        for _ in range(2):
            await dataset.fill_gap(found["overflow"], [row(10, 111)])
            await dataset.fill_gap(found["source"], [row(10, 112)])
            assert await dataset.declared_gaps() == []
        assert sorted(await seqs(dataset, 5, 21)) == [5, 111, 112]
        for listener in (live, poller, late):
            await listener.close()

    run(main())


@pytest.mark.parametrize("filled", ["one by one", "together"])
def test_records_that_look_alike_are_filled_as_often_as_they_were_lost(tmp_path, filled):
    worker = LiveOnly.with_wire()
    lost = row(10, 111, "x" * 30_000)

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=16_000)
        listener = await listen(dataset)
        worker.wire.send(row(5), row(21), progress(21))
        await until(lambda: published_through(dataset, 21))
        hub, fills = hub_of(dataset), []
        for count in (1, 2):
            worker.wire.send(lost)
            await until(lambda count=count: hub.counts["overflows"] == count)
            await until(dataset.declared_gaps)
            if filled == "one by one":
                fills.append((listener.of(Gap)[-1], [lost]))
                await dataset.fill_gap(*fills[-1])
                assert await dataset.declared_gaps() == []
        if filled == "together":  # The key was open, so it is one gap.
            fills.append((*listener.of(Gap), [lost, lost]))
            await dataset.fill_gap(*fills[-1])
        assert await seqs(dataset, 5, 21) == [5, 111, 111, 21]
        assert [gap.occurrence for gap, _ in fills] == list(range(len(fills)))
        for gap, records in (*fills, *reversed(fills)):
            await dataset.fill_gap(gap, records)
        assert await dataset.declared_gaps() == []
        assert await seqs(dataset, 5, 21) == [5, 111, 111, 21]
        await listener.close()

    run(main())


@pytest.mark.parametrize("view", ["live", "table", "after an outage"])
def test_losses_between_two_publications_keep_their_occurrences(tmp_path, view):
    """There are more than a note of the journal has room for."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=3600, unpublished_bytes=16_000)
        listener = await listen(dataset)
        worker.wire.send(row(5), row(14), progress(21))
        await until(lambda: hub_of(dataset).status()["partitions"]["default"]["watermark"] == 21)
        await hub_of(dataset)._publish_now()
        worker.wire.send(row(10, 111, "x" * 30_000))
        await listener.until(lambda l: l.of(Gap))
        await hub_of(dataset)._publish_now()
        [first] = await dataset.declared_gaps()
        await dataset.fill_gap(first, [row(10, 111)])
        lost = {10: 222, 11: 333, 12: 444}

        async def lose():
            worker.wire.send(*(row(key, seq, "x" * 30_000) for key, seq in lost.items()))
            await until(lambda: hub_of(dataset).counts["overflows"] == 4)

        if view == "after an outage":  # Then only the journal has them.
            with outage(tmp_path / "data"):
                await lose()
                await leave(listener)
                await until(lambda: not dataset._backend._runs)
            listener = await listen(dataset, 5)
            await listener.until(lambda l: sum(g.to_key - g.from_key + 1 for g in l.of(Gap)) == 3)
            gaps = listener.of(Gap)
        else:
            await lose()
            await listener.until(lambda l: len(l.of(Gap)) == 4)
            gaps = listener.of(Gap)[1:]
        if view == "table":
            await hub_of(dataset)._publish_now()
            gaps = await dataset.declared_gaps()
        keys = {gap: range(gap.from_key, gap.to_key + 1) for gap in gaps}
        found = [(key, gap.occurrence) for gap in gaps for key in keys[gap]]
        assert sorted(found) == [(10, 1), (11, 0), (12, 0)]
        for gap in gaps:  # Of the same loss, neighbours can be one gap.
            await dataset.fill_gap(gap, [row(key, lost[key]) for key in keys[gap]])
        for _ in range(2):  # Also not with the next publication or capture.
            await hub_of(dataset)._publish_now()
            assert await dataset.declared_gaps() == []
            assert await seqs(dataset, 5, 21) == [5, 111, 222, 333, 444, 14]
            await leave(listener)
            await until(lambda: not dataset._backend._runs)
            listener = await listen(dataset, 5)
            await listener.until(lambda l: len(l.seqs) == 6)
            assert listener.of(Gap) == []
        await listener.close()

    run(main())


def test_a_journal_without_any_room_has_every_gap_as_it_is(tmp_path):
    """Records with an open key take it all, so the gaps are noted beside them."""
    worker = LiveOnly.with_wire()
    keys = [*range(10, 26, 3), 17]

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=3600, unpublished_bytes=16_000)
        listener = await listen(dataset)
        worker.wire.send(row(5), progress(29))
        await until(lambda: hub_of(dataset).status()["partitions"]["default"]["watermark"] == 29)
        hub = hub_of(dataset)
        await hub._publish_now()
        await fill_journal(hub, worker.wire, 30)
        worker.wire.send(*(row(key, x="x" * 30_000) for key in keys))
        await listener.until(lambda l: len(l.of(Gap)) == 1 + len(keys))
        noted = {entry.keys for entry in hub._noted}
        assert noted and noted <= {(30, 30), *((key, key) for key in keys)}
        told = [(gap.from_key, gap.to_key, gap.occurrence) for gap in listener.of(Gap)]
        assert told == [(30, 30, 0), *((key, key, 0) for key in keys)]
        await leave(listener)
        await until(lambda: not dataset._backend._runs)
        listener = await listen(dataset, 5)
        worker.wire.send(progress(30))
        await until(lambda: hub_of(dataset).status()["partitions"]["default"]["watermark"] == 30)
        await hub_of(dataset)._publish_now()
        found = [each for each in await open_gaps(dataset) if each[2] == "overflow"]
        assert keys_of(found) == sorted([*keys, 30])  # Neighbours can be one gap.
        await listener.close()

    run(main())


async def filled_facts(dataset):
    from perper.live.events import fills_among

    return list(fills_among((await dataset._snapshot(pins=False)).facts).values())


@pytest.mark.parametrize("known", ["filled", "table", "live"])
@pytest.mark.parametrize("shard, keys", [("default", (10,)), ("s/1", (10, 11, 13, 13))])
def test_a_fill_of_an_earlier_release_is_not_repeated(tmp_path, known, shard, keys):
    """It named the records in another way and wrote no fact about them. What was lost
    since has records of its own, whether it is told, declared or neither before the
    earlier fill is repeated."""
    worker = LiveOnly.with_wire(live_shards=shards(**{shard: ["default"]}))
    records = [row(key, 111) for key in keys]

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(5), report_gap(10, keys[-1]), progress(21), shard=shard)
        await until(lambda: published_through(dataset, 21))
        [(fact, gap)] = gaps_among((await dataset._snapshot(pins=False)).facts).items()
        gap = replace(gap, occurrence=None)
        name = f"gap/default/{shard}/10"
        frame = _frames.rows_to_frame(records)
        await dataset._backend.add_late(dataset, "default", frame, name, {fact: None})
        assert await dataset.declared_gaps() == await filled_facts(dataset) == []
        await listener.close()
        await until(lambda: not dataset._backend._runs)

        dataset = live_dataset(tmp_path, worker, latency=3600 if known == "live" else 0.05)
        expected = [5, *(111 for _ in keys)]
        if known == "filled":
            for each in (gap, replace(gap, occurrence=0), gap):
                await dataset.fill_gap(each, records)
                assert await seqs(dataset, 5, 21) == expected
                assert await dataset.declared_gaps() == []
        listener = await listen(dataset, 5)
        await listener.until(lambda l: len(l.seqs) == len(expected))
        worker.wire.send(report_gap(10, keys[-1]), shard=shard)
        await listener.until(lambda l: l.of(Gap))
        [again] = listener.of(Gap)
        assert again.occurrence == 1
        if known != "live":
            await until(dataset.declared_gaps)
        for _ in range(2):
            await dataset.fill_gap(again, records)
            await dataset.fill_gap(gap, records)
            assert await seqs(dataset, 5, 21) == [*expected, *(111 for _ in keys)]
            assert await dataset.declared_gaps() == []
        # Others are no repetition, as many as they are.
        await dataset.fill_gap(gap, [row(key, 222) for key in keys])
        assert Counter(await seqs(dataset, 5, 21))[222] == len(keys)
        await listener.close()

    run(main())


async def earlier_fill(dataset, gap, records, facts):
    """What a release before the facts about fills did to fill a gap."""
    name = f"gap/{gap.partition}/{gap.shard}/{gap.from_key}"
    frame = _frames.rows_to_frame(records)
    await dataset._backend.add_late(dataset, gap.partition, frame, name, facts)


@pytest.mark.parametrize("merged", [False, True])
def test_the_rows_of_an_earlier_fill_are_known_in_any_batch(tmp_path, merged):
    """Each record counts for itself, however many come with it and wherever the gap of
    the batch begins or ends. What was lost since has records of its own."""
    worker = LiveOnly.with_wire(live_shards=shards(**{"s/1": ["default"]}))
    records = [row(10, 111), row(11, 222), row(13, 333), row(13, 333)]

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        steps = [row(5), report_gap(10, 13), row(21), progress(21)]
        worker.wire.send(*steps, shard="s/1")
        await until(lambda: published_through(dataset, 21))
        [(fact, gap)] = gaps_among((await dataset._snapshot(pins=False)).facts).items()
        gap = replace(gap, occurrence=None)
        await earlier_fill(dataset, gap, records, {fact: None})
        if merged:
            before = len((await dataset._snapshot(pins=False)).revisions_since(0))
            await dataset.maintain(MaintenanceConfig(min_small_files=2))
            assert len((await dataset._snapshot(pins=False)).revisions_since(0)) == before
        await listener.close()
        await until(lambda: not dataset._backend._runs)

        dataset = live_dataset(tmp_path, worker)
        expected = Counter([5, 111, 222, 333, 333, 21])
        assert Counter(await seqs(dataset, 5, 21)) == expected
        for keys, some in [
            ((10, 11), records[:2]),
            ((11, 13), records[1:3]),
            ((13, 13), records[2:]),
            ((10, 13), records),
            ((12, 20), records[2:]),
        ]:
            for _ in range(2):
                await dataset.fill_gap(replace(gap, from_key=keys[0], to_key=keys[1]), some)
                assert Counter(await seqs(dataset, 5, 21)) == expected
                assert await dataset.declared_gaps() == []
        # A batch with more has only one record that is new.
        for _ in range(2):
            await dataset.fill_gap(gap, [*records, row(13, 333)])
            assert Counter(await seqs(dataset, 5, 21)) == expected + Counter([333])
        # Those of another loss are, however much they are like these.
        listener = await listen(dataset, 5)
        worker.wire.send(report_gap(10, 13), shard="s/1")
        [again] = await until(dataset.declared_gaps)
        assert again.occurrence == 1
        for _ in range(2):
            for some in (records[:2], records):
                await dataset.fill_gap(again, some)
            await dataset.fill_gap(replace(gap, to_key=11), records[:2])
            found = expected + Counter([333]) + Counter(seq["seq"] for _, seq in records)
            assert Counter(await seqs(dataset, 5, 21)) == found
        assert await dataset.declared_gaps() == []
        await listener.close()

    run(main())


@pytest.mark.parametrize("has_checkpoint", [False, True])
def test_a_service_file_that_no_version_has_says_nothing(tmp_path, has_checkpoint):
    """A write that was not committed can leave one behind. This one is of a fill of
    another shard that would have had the same version."""
    worker = LiveOnly.with_wire(live_shards=shards(**{"s/1": ["default"], "other": ["default"]}))
    records = [row(10, 111), row(11, 222), row(13, 333), row(13, 333)]

    def service_files(directory):
        return set((directory / "data").rglob("service/*.parquet"))

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(5), progress(21), shard="other")
        worker.wire.send(row(5), report_gap(10, 13), row(21), progress(21), shard="s/1")
        await until(lambda: published_through(dataset, 21))
        [(fact, gap)] = gaps_among((await dataset._snapshot(pins=False)).facts).items()
        gap = replace(gap, occurrence=None)
        await listener.close()
        await until(lambda: not dataset._backend._runs)
        shutil.copytree(tmp_path / "data", tmp_path / "copy" / "data")

        refused = live_dataset(tmp_path / "copy", worker, journal=False)
        before = service_files(tmp_path / "copy")
        await earlier_fill(refused, replace(gap, shard="other"), records, {fact: None})
        [stray] = service_files(tmp_path / "copy") - before
        dataset = live_dataset(tmp_path, worker)
        before = service_files(tmp_path)
        await earlier_fill(dataset, gap, records, {fact: None})
        [genuine] = service_files(tmp_path) - before
        versions = [(await each._snapshot(pins=False)).version for each in (refused, dataset)]
        assert versions[0] == versions[1]
        # In whatever order the directory lists them.
        for number in range(8):
            shutil.copy(stray, genuine.with_name(f"{number}-{stray.name}"))
        if has_checkpoint:
            await dataset.maintain(MaintenanceConfig(checkpoint_interval=1))
            assert list((tmp_path / "data").rglob("_delta_log/*.checkpoint.parquet"))

        dataset = live_dataset(tmp_path, worker)
        for _ in range(2):
            await dataset.fill_gap(gap, records)
            assert Counter(await seqs(dataset, 5, 21)) == Counter([5, 5, 111, 222, 333, 333, 21])
            assert await dataset.declared_gaps() == []
        run_of_fills = dataset._backend._run_of(dataset, None)
        [found] = await run_of_fills._earlier_fills(await dataset._snapshot(pins=False))
        assert (found.shard, len(found.rows)) == ("s/1", 4)

    run(main())


def test_a_gap_without_an_occurrence_is_the_last_loss_of_each_key(tmp_path):
    """Also when that one is over as well, and only some of its records are known."""
    worker = LiveOnly.with_wire(live_shards=shards(**{"s/1": ["default"]}))
    records = [row(10, 111), row(11, 222), row(13, 333), row(13, 333)]

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(5), report_gap(10, 13), row(21), progress(21), shard="s/1")
        await until(lambda: published_through(dataset, 21))
        [(fact, gap)] = gaps_among((await dataset._snapshot(pins=False)).facts).items()
        gap = replace(gap, occurrence=None)
        await earlier_fill(dataset, gap, records, {fact: None})
        assert sorted(await seqs(dataset, 5, 21)) == [5, 21, 111, 222, 333, 333]
        await listener.close()
        await until(lambda: not dataset._backend._runs)

        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset, 5)
        worker.wire.send(report_gap(10, 13), shard="s/1")
        [again] = await until(dataset.declared_gaps)
        assert again.occurrence == 1
        for some, expected in [
            (records[:1], [5, 21, 111, 111, 222, 333, 333]),
            (records, [5, 21, 111, 111, 222, 222, 333, 333, 333, 333]),
            (records, [5, 21, 111, 111, 222, 222, 333, 333, 333, 333]),
            (records[1:3], [5, 21, 111, 111, 222, 222, 333, 333, 333, 333]),
        ]:
            await dataset.fill_gap(gap, some)
            assert sorted(await seqs(dataset, 5, 21)) == expected
            assert await dataset.declared_gaps() == []
        await listener.close()

    run(main())


@pytest.mark.parametrize("told", ["never", "later", "again"])
def test_an_earlier_fill_of_a_gap_that_was_not_published_is_known(tmp_path, told):
    """The table hears of the gap never, after its records, or from the next capture,
    which finds it in the journal."""
    worker = LiveOnly.with_wire()

    async def main():
        options = {"latency": 3600, "unpublished_bytes": 16_000}
        dataset = live_dataset(tmp_path, worker, **options)
        listener = await listen(dataset)
        worker.wire.send(row(5), row(21), progress(21))
        await until(lambda: hub_of(dataset).status()["partitions"]["default"]["watermark"] == 21)
        await hub_of(dataset)._publish_now()
        worker.wire.send(row(10, x="x" * 30_000))
        await listener.until(lambda l: l.of(Gap))
        gap = replace(listener.of(Gap)[0], occurrence=None)
        assert await dataset.declared_gaps() == []
        await earlier_fill(dataset, gap, [row(10, 111)], {})
        if told == "later":
            worker.wire.send(progress(25))
            await until(
                lambda: hub_of(dataset).status()["partitions"]["default"]["watermark"] == 25
            )
            await hub_of(dataset)._publish_now()
            assert await dataset.declared_gaps() == [gap]
        await listener.close()
        await until(lambda: not dataset._backend._runs)

        dataset = live_dataset(tmp_path, worker, **options)
        if told == "again":
            listener = await listen(dataset, 5)
            await hub_of(dataset)._publish_now()
        for _ in range(2):
            await dataset.fill_gap(gap, [row(10, 111)])
            assert await seqs(dataset, 5, 21) == [5, 111, 21]
            assert await dataset.declared_gaps() == []
        if told != "again":
            listener = await listen(dataset, 5)
        # What is lost now is not what was filled.
        worker.wire.send(row(10, x="x" * 30_000))
        await listener.until(lambda l: any(each.occurrence for each in l.of(Gap)))
        [again] = [each for each in listener.of(Gap) if each.occurrence]
        for _ in range(2):
            await dataset.fill_gap(again, [row(10, 111)])
            await dataset.fill_gap(gap, [row(10, 111)])
            assert await seqs(dataset, 5, 21) == [5, 111, 111, 21]
        await listener.close()

    run(main())


def test_another_reason_does_not_share_an_earlier_fill(tmp_path):
    """Neither does another shard whose name begins in the same way."""
    names = {"s": ["default"], "s/10": ["default"]}
    worker = LiveOnly.with_wire(live_shards=shards(**names))

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        for name in names:
            worker.wire.send(row(5), report_gap(10, 10), progress(21), shard=name)
        await until(lambda: published_through(dataset, 21))
        facts = gaps_among((await dataset._snapshot(pins=False)).facts)
        [(fact, gap)] = [each for each in facts.items() if each[1].shard == "s/10"]
        await earlier_fill(dataset, gap, [row(10, 111)], {fact: None})
        others = [replace(gap, reason="overflow"), replace(gap, shard="s", symbols=("S",))]
        for number, other in enumerate(others, 2):
            for _ in range(2):
                await dataset.fill_gap(other, [row(10, 111)])
                await dataset.fill_gap(gap, [row(10, 111)])
                assert Counter(await seqs(dataset, 6, 21)) == {111: number}
        await listener.close()

    run(main())


async def with_gap(tmp_path, worker, from_key, to_key, **options):
    """A dataset with the rows 5 and 21 and a gap between them, and its listener."""
    dataset = live_dataset(tmp_path, worker, **options)
    listener = await listen(dataset)
    worker.wire.send(row(5), report_gap(from_key, to_key), row(21), progress(21))
    await until(lambda: published_through(dataset, 21))
    return dataset, listener


def test_a_fill_has_every_identity_once(tmp_path):
    worker = LiveOnly.with_wire(identity=("seq",))

    async def main():
        dataset, listener = await with_gap(tmp_path, worker, 10, 12)
        [gap] = await dataset.declared_gaps()
        start = replace(gap, to_key=11)
        before = (await dataset._snapshot(pins=False)).version
        for records in ([row(10), row(10, x="other"), row(11)], [row(11), row(10), row(11, x="b")]):
            with pytest.raises(ConflictingContentError):
                await dataset.fill_gap(start, records)
            assert (await dataset._snapshot(pins=False)).version == before
            assert await dataset.declared_gaps() == [gap]
        await dataset.fill_gap(replace(gap, to_key=10), [row(10, x="a"), row(10, x="a")])
        assert await stored(dataset, 6, 20) == [(10, 10, "a")]
        with pytest.raises(ConflictingContentError):
            await dataset.fill_gap(gap, [row(10, x="b"), row(12)])
        assert await dataset.declared_gaps() == [replace(gap, from_key=11)]
        for _ in range(2):
            twice = [row(10, x="a"), row(10, x="a"), row(10, 9), row(12), row(12)]
            await dataset.fill_gap(gap, twice)
            assert await dataset.declared_gaps() == []
            found = sorted(await stored(dataset, 6, 20))
            assert found == [(10, 9, ""), (10, 10, "a"), (12, 12, "")]
        await listener.close()

    run(main())


def test_a_record_with_two_contents_in_the_table_is_no_match(tmp_path):
    """An earlier release did not compare them. Whichever of them is given, nothing says
    that it is the right one."""
    worker = LiveOnly.with_wire(identity=("seq",))

    async def main():
        dataset, listener = await with_gap(tmp_path, worker, 10, 11)
        [(fact, gap)] = gaps_among((await dataset._snapshot(pins=False)).facts).items()
        await earlier_fill(dataset, gap, [row(10, 111, "a"), row(10, 111, "b")], {fact: None})
        await listener.close()
        await until(lambda: not dataset._backend._runs)
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset, 5)
        worker.wire.send(report_gap(10, 11))
        [gap] = await until(dataset.declared_gaps)
        before = (await dataset._snapshot(pins=False)).version
        for x in ("a", "b", "c"):
            with pytest.raises(ConflictingContentError):
                await dataset.fill_gap(gap, [row(10, 111, x), row(11, 222)])
            assert (await dataset._snapshot(pins=False)).version == before
            assert await stored(dataset, 6, 20) == [(10, 111, "a"), (10, 111, "b")]
            assert await dataset.declared_gaps() == [gap]
        await dataset.fill_gap(replace(gap, from_key=11), [row(11, 222)])
        assert await seqs(dataset, 6, 20) == [111, 111, 222]
        await listener.close()

    run(main())


@pytest.mark.parametrize("identity", [(), ("seq",)])
def test_a_fill_has_only_keys_of_the_gap(tmp_path, identity):
    worker = LiveOnly.with_wire(identity=identity)

    async def main():
        dataset, listener = await with_gap(tmp_path, worker, 12, 12)
        await dataset.fill_gap((await dataset.declared_gaps())[0], [row(12, 1)])
        worker.wire.send(report_gap(12, 12))
        [gap] = await until(dataset.declared_gaps)
        assert gap.occurrence == 1
        before = (await dataset._snapshot(pins=False)).version
        for each in (gap, replace(gap, occurrence=None)):
            for records in ([row(19, 777)], [row(12, 111), row(19, 777)], [row(11), row(12, 111)]):
                with pytest.raises(ValueError, match="not of the gap"):
                    await dataset.fill_gap(each, records)
                assert (await dataset._snapshot(pins=False)).version == before
                [left] = await dataset.declared_gaps()
                assert (left, left.occurrence) == (gap, 1)
        await dataset.fill_gap(gap, [row(12, 111)])
        assert await dataset.declared_gaps() == []
        assert sorted(await seqs(dataset, 6, 20)) == [1, 111]
        await listener.close()

    run(main())


def test_what_was_filled_is_noted_without_an_overlap(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset, listener = await with_gap(tmp_path, worker, 8, 20)
        [gap] = await dataset.declared_gaps()
        steps = [
            ((10, 14), [(10, 14)]),
            ((12, 16), [(10, 16)]),
            ((19, 20), [(10, 16), (19, 20)]),
            ((11, 12), [(10, 16), (19, 20)]),
            ((15, 18), [(10, 20)]),
            ((8, 20), [(8, 20)]),
        ]
        for keys, expected in steps:
            await dataset.fill_gap(replace(gap, from_key=keys[0], to_key=keys[1]), [row(keys[0])])
            for fills in (await filled_facts(dataset), hub_of(dataset)._losses.filled):
                assert sorted((each.from_key, each.to_key) for each in fills) == expected
        assert await dataset.declared_gaps() == []
        await listener.close()

    run(main())


def far_keys(count):
    """Keys that take many digits, and so do the distances between them."""
    return [-(2**62) + 10**15 * number for number in range(count)]


SATURATED = """
import asyncio, os, sys, pathlib
from live_support import *
from perper.live import Gap

async def main(directory, *keys):
    worker = LiveOnly.with_wire()
    dataset = live_dataset(directory, worker, latency=3600, unpublished_bytes=16_000)
    listener = await listen(dataset)
    worker.wire.send(row(5), progress(29))
    await listener.until(lambda l: l.rows)
    [current] = dataset._backend._runs.values()
    hub = current._live
    await until(lambda: hub.status()["partitions"]["default"]["watermark"] == 29)
    await hub._publish_now()
    big = "x" * 30_000
    worker.wire.send(row(10, x=big))
    await listener.until(lambda l: l.of(Gap))
    await hub._publish_now()
    await dataset.fill_gap(listener.of(Gap)[0], [row(10, 111)])
    await fill_journal(hub, worker.wire, 30)
    await hub._publish_now()
    first = len(listener.of(Gap))
    with outage(directory / "data"):
        worker.wire.send(*(row(int(key), x=big) for key in keys))
        await listener.until(lambda l: len(l.of(Gap)) >= first + min(len(keys), 6))
        if len(keys) == 6:
            worker.wire.send(lambda context: context.report_gap(13, 16))
            await listener.until(lambda l: len(l.of(Gap)) == first + 7)
        else:  # The note is full, so the capture waits for the storage.
            await until(lambda: hub._is_short_of_room)
            failures = hub.counts["publication_failures"]
            await until(lambda: hub.counts["publication_failures"] > failures + 3)
            assert len(listener.of(Gap)) < first + len(keys)
        told = [(g.from_key, g.to_key, g.reason, g.occurrence) for g in listener.of(Gap)[1:]]
        (directory / "told").write_text(repr(told))
        os._exit(7)

asyncio.run(main(pathlib.Path(sys.argv[1]), *sys.argv[2:]))
"""


@pytest.mark.parametrize("number", [6, 200])
def test_a_crash_without_any_room_loses_and_adds_nothing(tmp_path, number):
    """The journal is full and the storage is gone. The capture tells only of losses that
    the note has as they are. If there are too many, it waits."""
    keys = [10, 13, 16, 19, 22, 25] if number == 6 else far_keys(number)
    crash_in_an_outage(SATURATED, tmp_path, *keys)
    told = ast.literal_eval((tmp_path / "told").read_text())
    if number == 6:
        lost = [(10, 10, "overflow", 1), *((key, key, "overflow", 0) for key in keys[1:])]
        assert sorted(told) == sorted([(13, 16, "source", 0), (30, 30, "overflow", 0), *lost])
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=16_000)
        listener = await listen(dataset, 5)
        worker.wire.send(progress(30))
        await until(lambda: published_through(dataset, 30))
        await hub_of(dataset)._publish_now()
        gaps = await dataset.declared_gaps()
        found = [(gap.from_key, gap.to_key, gap.reason, gap.occurrence) for gap in gaps]
        # Others with the open key may be missing because of the crash.
        assert sorted(found) == sorted([*told, (30, 30, "reconnect", 0)])
        assert Counter(await seqs(dataset, 5, 21)) == {5: 1, 111: 1}
        await listener.close()

    run(main())


@pytest.mark.parametrize("ends", ["storage", "capture"])
def test_a_capture_without_any_room_for_losses_goes_on_later(tmp_path, ends):
    """Either when the storage is there again, or with the next capture."""
    worker = LiveOnly.with_wire()
    keys = far_keys(60)

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=3600, unpublished_bytes=16_000)
        listener = await listen(dataset)
        worker.wire.send(row(5), progress(29))
        await until(lambda: hub_of(dataset).status()["partitions"]["default"]["watermark"] == 29)
        hub = hub_of(dataset)
        await hub._publish_now()
        await fill_journal(hub, worker.wire, 30)
        await hub._publish_now()
        with outage(tmp_path / "data"):
            worker.wire.send(*(row(key, x="x" * 30_000) for key in keys))
            await until(lambda: hub._is_short_of_room)
            assert 0 < len(listener.of(Gap)) - 1 < len(keys)
            if ends == "capture":
                await leave(listener)
                await until(lambda: not dataset._backend._runs)
        if ends == "capture":
            listener = await listen(dataset, 5)
            await until(lambda: hub_of(dataset).counts["overflows"])
        else:
            await listener.until(lambda l: len(l.of(Gap)) == 1 + len(keys))
        worker.wire.send(progress(30))
        await until(lambda: hub_of(dataset).status()["partitions"]["default"]["watermark"] == 30)
        await hub_of(dataset)._publish_now()
        assert await published_through(dataset, 30)
        gaps = [each for each in await open_gaps(dataset) if each[2] == "overflow"]
        assert keys_of(gaps) == [*keys, 30]
        await listener.close()

    run(main())


@pytest.mark.parametrize("ends", ["storage", "capture"])
def test_what_a_source_says_while_the_capture_waits_is_bounded(tmp_path, ends):
    """Its reports cannot wait. So those that say nothing new take no room, and each
    loss is still declared."""
    worker = LiveOnly.with_wire()
    keys = far_keys(32)

    async def main():
        options = {"latency": 3600, "unpublished_bytes": 16_000, "buffer_bytes": 4096}
        dataset = live_dataset(tmp_path, worker, **options)
        listener = await listen(dataset)
        worker.wire.send(row(5), progress(29))
        await until(lambda: hub_of(dataset).status()["partitions"]["default"]["watermark"] == 29)
        hub = hub_of(dataset)
        await hub._publish_now()
        await fill_journal(hub, worker.wire, 30)
        await hub._publish_now()
        reports = [report_gap(11, 11), report_gap(11, 11)]
        others = [reconnect(lossless=True), report_gap(12, 14), report_gap(13, 15), progress(29)]
        with outage(tmp_path / "data"):
            worker.wire.send(*(report_gap(key, key) for key in keys))
            await until(lambda: hub._is_short_of_room)
            sizes = []
            for steps in ([], [reports[0]], *[reports * 50] * 3, *[others * 50] * 3):
                worker.wire.send(*steps)
                await until(lambda: worker.wire.queues["default"].empty())
                sizes.append((len(hub._inbox._entries), hub._inbox._bytes))
            assert 0 < sizes[1][0] <= 1 + len(keys)
            assert sizes[1] == sizes[2] == sizes[3] == sizes[4]
            assert sizes[5] == sizes[6] == sizes[7] and sizes[7][0] <= sizes[1][0] + 4
            assert all(size > 0 and size >= 100 * count for count, size in sizes[1:])
            # Records wait as long as the reports take the room.
            worker.wire.send(row(30, 777), row(30, 778))
            await until(lambda: worker.wire.queues["default"].qsize() < 2)
            await asyncio.sleep(0.2)
            assert worker.wire.queues["default"].qsize() == (hub._inbox._bytes >= 4096)
            if ends == "capture":
                await leave(listener)
                await until(lambda: not dataset._backend._runs)
        if ends == "capture":
            listener = await listen(dataset, 5)
        worker.wire.send(progress(30))
        await until(lambda: hub_of(dataset).status()["partitions"]["default"]["watermark"] == 30)
        await hub_of(dataset)._publish_now()
        found = keys_of([each for each in await open_gaps(dataset) if each[2] == "source"])
        assert found == [*keys, 11, 12, 13, 14, 15]
        assert not hub_of(dataset)._inbox._entries and not hub_of(dataset)._inbox._bytes
        await listener.close()

    run(main())


@pytest.mark.parametrize(
    "gaps",
    [
        [(11, 11)] * 400,
        [(10, 1010), *((10, 10 + k) for k in range(1, 401))],
        [(1000 - k, 1000 - k) for k in range(400)],
        [(1000 + k, 1000 + k) for k in range(400)],
        [(1000 + k, 1000 + k) for k in (*range(0, 400, 2), *range(1, 400, 2))],
        [(500 - k, 500 + k) for k in range(400)],
    ],
    ids=["exact", "known", "reverse", "forward", "bridges", "longer"],
)
@pytest.mark.parametrize("was_lost", [False, True])
def test_the_reports_of_a_loss_take_the_room_of_one(tmp_path, gaps, was_lost):
    """However often it is told, in whatever parts and order, also where some of its
    keys were filled before."""
    worker = LiveOnly.with_wire()
    low, high = min(low for low, _ in gaps), max(high for _, high in gaps)

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(5), progress(9))
        if was_lost:
            worker.wire.send(report_gap(low, low))
            [first] = await until(dataset.declared_gaps)
            await dataset.fill_gap(first, [row(low, 1)])
        await until(lambda: worker.wire.queues["default"].empty())
        hub = hub_of(dataset)
        await until(lambda: not hub._inbox._entries)
        # Nothing takes from the inbox before this gives way to others.
        for keys in gaps:
            hub._hear(hub._shards["default"], "gap", keys)
        assert (len(hub._inbox._entries), hub._inbox._bytes) == (1, 256)
        worker.wire.send(row(2000), progress(2001))
        await until(lambda: published_through(dataset, 2001))
        assert (len(hub._inbox._entries), hub._inbox._bytes) == (0, 0)
        lost = keys_by_loss(await dataset.declared_gaps())
        place = ("default", "default", "source")
        assert lost == {
            ((*place, int(was_lost and key == low)), key) for key in range(low, high + 1)
        }
        await listener.close()

    run(main())


def test_the_room_of_reports_follows_what_was_lost(tmp_path):
    """Two losses take more room than one until what is between them is lost as well."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(5), progress(9))
        await until(lambda: published_through(dataset, 9))
        hub = hub_of(dataset)
        sizes = []
        for keys in [(20, 22), (30, 30), (12, 12), (31, 33), (21, 29), (13, 19), (12, 33)]:
            hub._hear(hub._shards["default"], "gap", keys)
            sizes.append((len(hub._inbox._entries), hub._inbox._bytes))
        assert sizes == [(1, 256 + RANGE_BYTES * more) for more in (0, 1, 2, 2, 1, 0, 0)]
        worker.wire.send(row(40), progress(41))
        await until(lambda: published_through(dataset, 41))
        assert await open_gaps(dataset) == [(12, 33, "source")]
        assert not hub._inbox._entries and not hub._inbox._bytes
        await listener.close()

    run(main())


def test_a_report_that_still_waits_takes_what_goes_on_with_it(tmp_path):
    """Also when an earlier one of the same shard was just taken."""
    worker = LiveOnly.with_wire(live_shards=shards(a=["default"], b=["default"]))

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        for shard in "ab":
            worker.wire.send(row(5), progress(9), shard=shard)
        await until(lambda: published_through(dataset, 9))
        hub = hub_of(dataset)
        inbox, one, other = hub._inbox, hub._shards["a"], hub._shards["b"]
        # Until its next step the pump takes nothing, and that is one full group.
        hub._hear(one, "gap", (11, 11))
        batch = _frames.record_to_batch(row(20), hub._schema)
        what = ("default", batch, False, None, asyncio.Event())
        await inbox.put((one, "rows", what), batch.nbytes, 9)
        for number in range(_GROUP - 2):
            hub._hear(other, "step", ClockStep(number, 1))
        hub._hear(one, "gap", (30, 30))
        assert len(await inbox.take()) == _GROUP
        assert (len(inbox._entries), inbox._bytes) == (1, 256)
        for keys in [(30, 30), (31, 31), (29, 29)]:
            hub._hear(one, "gap", keys)
            assert (len(inbox._entries), inbox._bytes) == (1, 256)
        [(_, _, said)] = await inbox.take()
        assert list(said.gaps) == [(29, 31)] and inbox._bytes == 0
        # The next one is an entry of its own.
        hub._hear(one, "gap", (40, 40))
        assert (len(inbox._entries), inbox._bytes) == (1, 256)
        await listener.close()

    run(main())


def test_a_report_of_filled_and_open_keys_opens_only_the_filled_ones_again(tmp_path):
    """A key that is still open has not two losses, or its records would come twice."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset, listener = await with_gap(tmp_path, worker, 10, 12)
        [gap] = await dataset.declared_gaps()
        await dataset.fill_gap(replace(gap, to_key=10), [row(10, 111)])
        worker.wire.send(report_gap(10, 12), progress(25))
        await until(lambda: published_through(dataset, 25))
        gaps = await dataset.declared_gaps()
        found = sorted((each.from_key, each.to_key, each.occurrence) for each in gaps)
        assert found == [(10, 10, 1), (11, 12, 0)]
        for each in [*gaps, *gaps]:
            some = [row(key, key * 10) for key in range(each.from_key, each.to_key + 1)]
            await dataset.fill_gap(each, some)
        assert await dataset.declared_gaps() == []
        assert sorted(await seqs(dataset, 6, 20)) == [100, 110, 111, 120]
        await listener.close()

    run(main())


def keys_by_loss(gaps):
    return {(gap.loss, key) for gap in gaps for key in range(gap.from_key, gap.to_key + 1)}


@pytest.mark.parametrize("seed", range(8))
def test_steps_that_wait_together_mean_the_same_as_one_by_one(tmp_path, seed):
    choose = random.Random(seed)
    lossy = choose.random() < 0.7

    def step():
        key = choose.randint(1, 40)
        return choose.choice(
            [
                report_gap(key, key + choose.choice([0, 0, 1, 5])),
                report_gap(key, key),
                progress(key),
                reconnect(lossless=not lossy or choose.random() < 0.3),
            ]
        )

    # Between two rounds some keys are filled, so they can be lost again.
    rounds = [
        (choose.randint(1, 40), [step() for _ in range(count)], choose.randint(1, 30))
        for count in choose.choices(range(1, 15), k=4)
    ]

    async def outcome(name, together):
        (tmp_path / name).mkdir()
        worker = LiveOnly.with_wire()
        dataset = live_dataset(tmp_path / name, worker, latency=3600)
        listener = await listen(dataset)
        hub = hub_of(dataset)

        async def give(*steps):
            """Waits until all of it is done, which the last step shows."""
            count = hub.counts["clock_steps"]
            shard = hub._shards["default"]
            worker.wire.send(*steps)
            await until(lambda: worker.wire.queues["default"].empty())
            hub._inbox.tell((shard, "step", ClockStep(count, 1)))
            await until(lambda: f"clock-step/default/{count}" in hub._facts)

        await give(row(0), progress(1))
        for first, steps, low in rounds:
            await give(row(first))
            for some in [steps] if together else [[each] for each in steps]:
                await give(*some)
            await hub._publish_now()
            high = min(low + 9, (await covered(dataset))[-1][1])
            for reason in ("source", "reconnect") if low <= high else ():
                gap = Gap("default", "default", low, high, (), reason)
                await dataset.fill_gap(gap, [row(low, 1)])
        await give(row(60), progress(61))
        await hub._publish_now()
        lost = keys_by_loss(await dataset.declared_gaps())
        told = keys_by_loss(listener.of(Gap))
        counts = (hub.counts["reconnects"], hub._shards["default"].epoch)
        await listener.close()
        return lost, told, await seqs(dataset, 0, 61), counts

    async def main():
        together, apart = await asyncio.gather(outcome("together", True), outcome("apart", False))
        assert together == apart

    run(main())


def test_what_a_source_loses_again_after_a_restart_is_a_new_gap(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(5), report_gap(10, 10), progress(21))
        await until(lambda: published_through(dataset, 21))
        [first] = await dataset.declared_gaps()
        await dataset.fill_gap(first, [row(10, 111)])
        await listener.close()
        await until(lambda: not dataset._backend._runs)
        listener = await listen(dataset, 5)
        worker.wire.send(report_gap(10, 10), END)
        await listener.until(lambda l: l.of(Ended))
        [again] = await dataset.declared_gaps()
        assert [again] == listener.of(Gap) == [first]
        assert (first.occurrence, again.occurrence, listener.of(Gap)[0].occurrence) == (0, 1, 1)
        await dataset.fill_gap(first, [row(10, 111)])
        assert await dataset.declared_gaps() == [again]
        for _ in range(2):
            await dataset.fill_gap(again, [row(10, 111), row(10, 222)])
            assert await dataset.declared_gaps() == []
            assert sorted(await seqs(dataset, 5, 21)) == [5, 111, 111, 222]
        await listener.close()

    run(main())


def test_a_gap_adds_only_what_others_do_not_say():
    def gap(from_key, to_key, reason="reconnect", symbols=("A",), shard="s", occurrence=0):
        return Gap("p", shard, from_key, to_key, symbols, reason, occurrence)

    old = gap(10, 19)
    assert gap(10, 10).beside([old]) == gap(10, 19).beside([old]) == []
    # One that goes on is two, so each can be filled.
    assert gap(10, 30).beside([old]) == [gap(20, 30)]
    assert gap(5, 30).beside([old]) == [gap(5, 9), gap(20, 30)]
    assert gap(5, 40).beside([gap(25, 30), old]) == [gap(5, 9), gap(20, 24), gap(31, 40)]
    assert gap(30, 40).beside([old]) == [gap(30, 40)]
    # Those of other losses say nothing, and those of fewer symbols say less.
    for other in (gap(5, 30, "overflow"), gap(5, 30, shard="t"), gap(5, 30, occurrence=1)):
        assert other.beside([old]) == other.beyond([old]) == [other]
        assert old.beside([other]) == old.beyond([other]) == [old]
    both = gap(10, 19, symbols=("A", "B"))
    assert gap(10, 12, symbols=("B",)).beside([old]) == [both]
    assert gap(12, 12, symbols=()).beside([old]) == [gap(12, 12, symbols=())]
    assert gap(12, 12).beside([gap(10, 19, symbols=())]) == []
    assert gap(10, 30, symbols=("B",)).beyond([old]) == [gap(10, 30, symbols=("B",))]


def test_every_open_gap_has_a_fact_of_its_own():
    from perper.live import events

    first = Gap("p", "s", 10, 19, (), "overflow", 0)
    # Earlier releases have the same name for the first one and read both values.
    second = replace(first, occurrence=12)
    assert (first.name, second.name) == ("gap/p/s/10", "gap/p/s/10#12")
    assert first.name == replace(first, occurrence=None).name
    assert first.to_fact() == second.to_fact() and "occurrence" not in first.to_fact()
    # Only where another reason has the name already, the reason is a part of it.
    others = [replace(first, reason="source"), replace(second, reason="source", to_key=15)]
    known = {}
    names = [events.add_gap(known, gap) for gap in (first, second, *others)]
    assert names == ["gap/p/s/10", "gap/p/s/10#12", "gap/p/s/10#source", "gap/p/s/10#source#12"]
    found = gaps_among({name: gap.to_fact() for name, gap in known.items()})
    assert found == known
    assert [gap.occurrence for gap in found.values()] == [0, 12, 0, 12]
    # The name stays with the gap, also when the other one is filled first.
    del known["gap/p/s/10"]
    assert events.add_gap(known, others[0]) == "gap/p/s/10#source"
    fills = {gap.fill_name: gap.to_fill() for gap in (first, second, *others)}
    assert len(fills) == 4
    assert [gap.loss for gap in events.fills_among(fills).values()] == [
        gap.loss for gap in (first, second, *others)
    ]


@pytest.mark.parametrize("first", [5, LOW])
def test_a_poller_hears_of_a_gap_among_the_first_keys_of_the_table(tmp_path, first):
    """Also if it has begun before there was a table."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=16_000)
        pollers = [await listen(dataset, key, poll_interval=0.01) for key in (None, first)]
        writer = await listen(dataset)
        worker.wire.send(row(first, 1), progress(first + 45))
        for poller in pollers:
            await poller.until(lambda l: l.seqs == [1])
        worker.wire.send(row(first + 20, x="x" * 30_000), END)
        gap = Gap("default", "default", first + 20, first + 20, (), "overflow")
        for listener in [writer, *pollers]:
            await listener.until(lambda l: l.of(Gap) == [gap])
            await listener.close()

    run(main())


def test_a_gap_from_before_the_registration_is_no_news(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=1.0, check_interval=0.02)
        first = await listen(dataset)
        worker.wire.send(row(5), row(10), reconnect(), row(20), progress(21))
        await first.until(lambda l: l.of(Gap) and l.of(Watermark))
        second = await listen(dataset)
        assert await covered(dataset) == []
        worker.wire.send(row(30), progress(40))
        await until(lambda: published_through(dataset, 40))
        worker.wire.send(END)
        await second.until(lambda l: l.of(Ended))
        assert second.seqs == [30] and not second.of(Gap)
        for listener in (first, second):
            await listener.close()

    run(main())


CRASH_WITHOUT_STORAGE = """
import asyncio, os, sys, pathlib
from live_support import *

async def main():
    directory = pathlib.Path(sys.argv[1])
    worker = WithHistory.with_wire(history={5: [row(5)[1]]})
    dataset = live_dataset(directory, worker, unpublished_bytes=16_000)
    listener = await listen(dataset, 5)
    worker.wire.send(row(5), progress(50))
    [current] = dataset._backend._runs.values()
    hub = current._live
    await until(lambda: hub._lanes["default"].published == 50 and not hub._is_cycling)
    with outage(directory / "data"):
        worker.wire.send(row(25, x="x" * 30_000))
        await until(lambda: hub.counts["publication_failures"])
        os._exit(7)

asyncio.run(main())
"""


def test_a_late_row_outlives_a_crash_without_the_storage(tmp_path):
    """The journal knows of it before the wait for the storage begins."""
    crash_in_an_outage(CRASH_WITHOUT_STORAGE, tmp_path)
    history = {5: [row(5)[1]], 25: [row(25, x="x" * 30_000)[1]]}
    worker = WithHistory.with_wire(history=history)

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset, 5)
        await until(lambda: hub_of(dataset).counts["revisions"] == 1)
        assert await stored(dataset, 5, 50) == [(5, 5, ""), (25, 25, "x" * 30_000)]
        assert await covered(dataset) == [(5, 50)] and await dataset.declared_gaps() == []
        await listener.until(lambda l: heard_of(l, 25))
        await listener.close()

    run(main())


@pytest.mark.parametrize("worker_type", ["journal", "memory", "live"])
@pytest.mark.parametrize("through", [8, 9])
def test_progress_before_the_open_key_does_not_excuse_a_break(tmp_path, worker_type, through):
    """What it says was known already. The key 10 can still miss a record, and so can those
    after it."""
    worker = LiveOnly.with_wire()
    if has_history := worker_type != "live":
        history = {5: [row(5)[1]], 10: [row(10)[1], row(10, 11)[1]]}
        worker = WithHistory.with_wire(history=history)

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=worker_type != "memory")
        listener = await listen(dataset, 5)
        worker.wire.send(row(5), progress(5))
        await until(lambda: published_through(dataset, 5))
        lane = hub_of(dataset)._lanes["default"]
        await until(lambda: lane.base is None)
        worker.wire.send(row(10))
        await until(lambda: published_through(dataset, 9))
        worker.wire.send(reconnect(), reconnect(lossless=True), progress(through), END)
        await listener.until(lambda l: l.of(Ended))
        assert await covered(dataset) == [(5, 10)]
        found = [seq for _, seq, _ in await stored(dataset, 5, 10)]
        assert found == listener.seqs == ([5, 10, 11] if has_history else [5, 10])
        gaps = [] if has_history else [Gap("default", "default", 10, 10, (), "reconnect")]
        assert await dataset.declared_gaps() == listener.of(Gap) == gaps
        await listener.close()

    run(main())


@pytest.mark.parametrize("worker_type", ["journal", "memory", "live"])
def test_progress_before_the_open_key_leaves_the_keys_after_it_open_too(tmp_path, worker_type):
    worker = LiveOnly.with_wire()
    if has_history := worker_type != "live":
        history = {5: [row(5)[1]], **{key: [row(key)[1]] for key in (10, 15, 20)}}
        worker = WithHistory.with_wire(history=history)

    async def main():
        dataset = live_dataset(tmp_path, worker, journal=worker_type != "memory")
        listener = await listen(dataset, 5)
        worker.wire.send(row(5), progress(5))
        await until(lambda: published_through(dataset, 5))
        worker.wire.send(row(10), reconnect(), progress(8), progress(9), row(20), progress(20))
        await until(lambda: published_through(dataset, 20))
        found = [seq for _, seq, _ in await stored(dataset, 5, 20)]
        assert found == ([5, 10, 15, 20] if has_history else [5, 10, 20])
        gaps = [] if has_history else [Gap("default", "default", 10, 19, (), "reconnect")]
        assert await dataset.declared_gaps() == listener.of(Gap) == gaps
        await listener.close()

    run(main())


@pytest.mark.parametrize("ends", [True, False])
def test_a_gap_among_published_keys_gets_into_the_table_without_new_keys(tmp_path, ends):
    worker = LiveOnly.with_wire()
    gap = Gap("default", "default", 25, 25, (), "overflow")

    async def main():
        dataset = live_dataset(tmp_path, worker, unpublished_bytes=16_000)
        listener = await listen(dataset, 5)
        worker.wire.send(row(5), progress(50))
        await until(lambda: published_through(dataset, 50))
        await listener.close()
        await until(lambda: not dataset._backend._runs)
        listener = await listen(dataset, 5)
        follower = await listen(dataset, 5, poll_interval=0.02)
        for each in (listener, follower):
            await each.until(lambda l: l.seqs == [5])
        worker.wire.send(row(25, x="x" * 30_000), *([END] if ends else []))
        if ends:
            await listener.until(lambda l: l.of(Ended))
            assert await dataset.declared_gaps() == [gap]
        await listener.until(lambda l: l.of(Gap))
        await until(lambda: dataset.declared_gaps())
        await follower.until(lambda l: l.of(Gap))
        assert await dataset.declared_gaps() == listener.of(Gap) == follower.of(Gap) == [gap]
        # The journal does not say it again.
        assert hub_of(dataset)._facts == {}
        await until(lambda: hub_of(dataset)._noted == [])
        version = (await dataset._snapshot()).version
        await listener.close()
        await until(lambda: not dataset._backend._runs)
        assert (await dataset._snapshot()).version == version
        assert await dataset.declared_gaps() == [gap]
        later = await listen(dataset, 5, poll_interval=0.02)
        await later.until(lambda l: l.of(Gap) and l.seqs)
        assert later.of(Gap) == [gap] and later.seqs == [5]
        for each in (follower, later):
            await each.close()

    run(main())


def test_a_gap_gets_into_the_table_when_the_last_listener_leaves(tmp_path):
    """Nothing would be published within an hour otherwise."""
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker, latency=3600, unpublished_bytes=16_000)
        listener = await listen(dataset, 5)
        worker.wire.send(row(5), progress(50))
        await listener.until(lambda l: l.seqs == [5])
        await listener.close()
        await until(lambda: not dataset._backend._runs)
        listener = await listen(dataset, 5)
        worker.wire.send(row(25, x="x" * 30_000))
        await listener.until(lambda l: l.of(Gap))
        await listener.close()
        await until(lambda: not dataset._backend._runs)
        found = [(gap.from_key, gap.to_key, gap.reason) for gap in await dataset.declared_gaps()]
        assert found == [(25, 25, "overflow")] and await covered(dataset) == [(5, 50)]

    run(main())


def test_a_missing_name_and_the_word_for_it_have_different_conflicts(tmp_path):
    worker = LiveOnly.with_wire(identity=("x",))

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(10, 1, None), row(10, 1, "None"), progress(20))
        await until(lambda: published_through(dataset, 20))
        assert sorted(await stored(dataset, 10, 20), key=str) == [(10, 1, "None"), (10, 1, None)]
        for count, x in enumerate([None, "None"], 1):
            worker.wire.send(row(10, 2, x))
            await until(lambda n=count: hub_of(dataset).counts["conflicting_records"] == n)
            worker.wire.send(progress(20 + 10 * count))
            await until(lambda n=count: published_through(dataset, 20 + 10 * n))
        facts = (await dataset._snapshot()).facts
        found = [name for name in facts if name.startswith("conflict")]
        assert set(found) == {fact_name("conflict", "default", 10, x) for x in (None, "None")}
        assert len(found) == 2
        # An earlier release gave both of them this one.
        assert "conflict/default/10/None" not in found
        await listener.close()

    run(main())


@pytest.mark.parametrize(
    "name", [("a/b", 7), ("a%b", 7), (None, 7), ("None", 7), ("%N", 7), ("%", 7), ("a", "b/7")]
)
def test_no_two_facts_have_one_name(name):
    def told(parts):
        return tuple(part if part is None else str(part) for part in parts)

    parts = ["a", "a/b", "b", "b/7", "7", 7, "a%2Fb", "%", "%25", "", "/"]
    parts += [None, "None", "%N", "%4Eone", "N"]
    others = [(one, other) for one in parts for other in parts]
    alike = [o for o in others if fact_name("late", *o) == fact_name("late", *name)]
    assert {told(other) for other in alike} <= {told(name)}
    # What an earlier release gave to other parts is none of these names either.
    earlier = {"/".join(["late", *map(str, o)]) for o in others if o not in alike}
    assert fact_name("late", *name) not in earlier


def test_the_conflicts_of_names_with_a_slash_are_apart(tmp_path):
    places = [("p", 10, "20/X"), ("p/10", 20, "X")]
    worker = LiveOnly.with_wire(
        identity=("x",), live_shards=shards(**{name: [name] for name, _, _ in places})
    )

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        for name, key, x in places:
            worker.wire.send(row(key, 1, x), progress(30), shard=name)
            await until(lambda name=name: published_through(dataset, 30, name))
        for count, (name, key, x) in enumerate(places, 1):
            worker.wire.send(row(key, 2, x), progress(30 + count), shard=name)
            await until(lambda n=count: hub_of(dataset).counts["conflicting_records"] == n)
            worker.wire.send(row(40, 3), progress(40), shard=name)
            await until(lambda name=name: published_through(dataset, 40, name))
        facts = (await dataset._snapshot()).facts
        assert len([name for name in facts if name.startswith(("conflict/", "conflict2/"))]) == 2
        await listener.close()

    run(main())


#: The journal has a small disk of its own, which gets full after a record is safe.
FULL_DISK = """
import asyncio, os, pathlib, sys
from live_support import *

async def main(tmp_path):
    worker = LiveOnly.with_wire()
    dataset = live_dataset(tmp_path, worker, latency=3600)
    listener = await listen(dataset)
    worker.wire.send(row(10, x="x" * 9000), progress(10))
    [run] = dataset._backend._runs.values()
    hub = run._live
    await listener.until(lambda l: l.seqs == [10])
    await until(lambda: hub._lanes["default"].watermark == 10)
    segments = lambda: [path.name for path in (tmp_path / "journal").rglob("*.wal")]
    before, size = segments(), hub._journal.size
    ballast = tmp_path / "journal" / "ballast"
    with open(ballast, "wb", buffering=0) as file:
        for part in (1 << 16, 1):
            try:
                while True:
                    file.write(bytes(part))
            except OSError as error:
                print(error.strerror, flush=True)
    await hub._publish_now()
    assert await covered(dataset) == [(10, 10)]
    assert segments() == before and hub._journal.size == size
    assert not listener.task.done() and not hub._closed.is_set()
    # The gap for what has no room now is noted all the same.
    worker.wire.send(row(11, x="x" * 5000))
    await until(lambda: hub.counts["overflows"] == 1)
    ballast.unlink()
    worker.wire.send(row(12), progress(12))
    await listener.until(lambda l: l.seqs == [10, 12])
    await hub._publish_now()
    assert await covered(dataset) == [(10, 12)]
    assert [(g.from_key, g.to_key, g.reason) for g in await dataset.declared_gaps()] == [
        (11, 11, "overflow")
    ]
    assert segments() != before and hub._journal.size < size
    await listener.close()
    os._exit(7)

asyncio.run(main(pathlib.Path(sys.argv[1])))
"""


def test_a_full_disk_of_the_journal_does_not_end_the_capture(tmp_path):
    """What is published does not need the journal, so that can get smaller later."""
    (tmp_path / "journal").mkdir()
    mount = 'mount -t tmpfs -o size=8m journal "$1/journal" && exec "$2" -c "$3" "$1"'
    unshared = ["unshare", "--user", "--map-root-user", "--mount"]
    if shutil.which("unshare") is None or subprocess.run([*unshared, "true"]).returncode:
        pytest.skip("only a user who may have mounts of its own can fill a disk")
    done = subprocess.run(
        [*unshared, "sh", "-c", mount, "sh", str(tmp_path), sys.executable, FULL_DISK],
        cwd=Path(__file__).parent,
        timeout=60,
        capture_output=True,
        text=True,
    )
    assert done.returncode == 7, done.stderr
    assert "No space left on device" in done.stdout


def test_a_gap_under_the_name_of_an_earlier_release_can_be_filled(tmp_path):
    worker = LiveOnly.with_wire(live_shards=shards(**{"b/c": ["a"]}))

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(10), progress(30), shard="b/c")
        await until(lambda: published_through(dataset, 30, "a"))
        await listener.close()
        await until(lambda: not dataset._backend._runs)
        gap = Gap("a", "b/c", 11, 19, ("B/C",), "reconnect")
        publisher = await earlier_release(dataset)
        await publisher.publish([], {"gap/a/b/c/11": gap.to_fact()})
        assert await dataset.declared_gaps() == [gap]
        await dataset.fill_gap(gap, [row(15)])
        assert await dataset.declared_gaps() == []
        assert [seq for _, seq, _ in await stored(dataset, 10, 30, ["a"])] == [10, 15]

    run(main())


def test_a_table_without_its_code_is_followed_in_order(tmp_path):
    worker = LiveOnly.with_wire()

    async def main():
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(1), row(2), progress(2))
        await until(lambda: published_through(dataset, 2))
        resolver = DatasetResolver()  # The catalog hears of a new table a little later.
        [found] = await until(lambda: resolver.list_instances("live", storage=dataset.storage))
        assert found._producer is None
        follower = await listen(found, 1, ordered=True, poll_interval=0.02)
        await follower.until(lambda l: l.seqs == [1, 2])
        worker.wire.send(row(3), row(4), progress(4))
        await follower.until(lambda l: l.seqs == [1, 2, 3, 4])
        await follower.close()
        await listener.close()

    run(main())


@pytest.mark.parametrize("start", [None, 5, 21, 24])
@pytest.mark.parametrize("how", ["waiting", "in the table", "after a restart"])
def test_who_comes_later_hears_of_a_gap_after_the_complete_keys(tmp_path, start, how):
    """The table can have a gap before its keys, for which another shard is still due: from an
    earlier release, or because the journal needed the room."""

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(a=["default"], b=["default"]))
        dataset = live_dataset(tmp_path, worker, latency=3600)
        first = await listen(dataset)
        for shard in "ab":
            worker.wire.send(row(5, 0), progress(20), shard=shard)
        worker.wire.send(lambda context: context.report_gap(23, 25), shard="a")
        await first.until(lambda l: l.of(Gap) and l.of(Watermark))
        if how != "waiting":
            [run_of_it] = dataset._backend._runs.values()
            await run_of_it._live._publish_now()
            assert await dataset.declared_gaps() == []
            await run_of_it._live._make_room()
            assert [gap.from_key for gap in await dataset.declared_gaps()] == [23]
        if how == "after a restart":
            await leave(first)
            await until(lambda: not dataset._backend._runs)
        second = await listen(dataset, start)
        for shard in "ab":
            worker.wire.send(progress(30), shard=shard)
        await second.until(lambda l: l.of(Watermark) and l.of(Watermark)[-1].through_key == 30)
        [gap] = [gap for gap in second.of(Gap) if gap.reason == "source"]
        assert (gap.shard, gap.from_key, gap.to_key) == ("a", 23, 25)
        await leave(second)
        await leave(first)

    run(main())
