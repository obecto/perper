"""One canonical stream from two captures: cuts, holds, switches and readers."""

import asyncio
import json
import random
import time
import uuid
from dataclasses import replace

import pyarrow as pa
import pytest
from live_support import (
    Listener,
    LiveOnly,
    WithHistory,
    covered,
    live_dataset,
    outage,
    progress,
    published_through,
    tick,
    until,
)
from s3_server import S3Server
from support import run

from perper import Storage, StorageConfig, VirtualDataset, _core
from perper.errors import (
    ConfigurationError,
    DeadlinePassedError,
    FactChangedError,
    FencedError,
    StorageError,
)
from perper.live import Gap, Invalidated, SplicePending
from perper.live.canonical import Canonical, CanonicalWriter, Channel, Cursor
from perper.live.splice import SpliceConflict, SpliceRefused, find_cuts, lacking


def names(*sides):
    return [[name.encode() for name in side] for side in sides]


def cuts(outgoing, incoming, min_rows=2, after=-1, claimed=None):
    """The cuts of two captures that begin at the same key. Each calls everything
    of the other one complete, unless ``claimed`` says how many rows of it."""
    sides = names(outgoing, incoming)
    found = find_cuts(*sides, min_rows=min_rows, after=after, claimed=claimed)
    ours, theirs = (side[:end] for side, end in zip(sides, found[0].first, strict=True))
    for name, lost in (("outgoing", lacking(theirs, ours)), ("incoming", lacking(ours, theirs))):
        if lost:
            raise SpliceRefused(f"the {name} capture lacks {lost.total()}")
    return [(cut.outgoing, cut.incoming) for cut in found]


def spliced(outgoing, incoming, **options):
    """What every proven cut makes of two captures."""
    return ["".join([*outgoing[: i + 1], *incoming[j + 1 :]])
            for i, j in cuts(outgoing, incoming, **options)]


def test_every_balanced_cut_keeps_equal_rows_as_often_as_they_came():
    assert cuts("axxxb", "axxxb") == [(0, 0), (1, 1), (2, 2), (3, 3)]
    # The outgoing capture does not call the keys from "c" on complete.
    assert spliced("axxxb", "axxxbc", claimed=(5, 5)) == ["axxxbc"] * 4
    with pytest.raises(SpliceRefused):
        cuts("axxxb", "axxb")


def test_a_late_row_moves_the_cut():
    # The row "l" came before "b" and "c" on one side and after them on the other.
    outgoing, incoming = "albcdef", "abcldefg"
    assert cuts(outgoing, incoming, claimed=(7, 7)) == [(0, 0), (3, 3), (4, 4), (5, 5)]
    for result in spliced(outgoing, incoming, claimed=(7, 7)):
        assert sorted(result) == list("abcdefgl")
    [first, *_] = find_cuts(*names(outgoing, incoming), min_rows=2, claimed=(7, 7))
    assert first.swaps == 2


def test_the_cut_is_not_before_the_hold():
    assert cuts("abcdef", "abcdef", after=3) == [(3, 3), (4, 4)]
    with pytest.raises(SpliceRefused, match="after the hold"):
        cuts("abcdef", "abcde", after=5)


def test_a_row_that_only_one_capture_has_is_never_dropped():
    # Both captures call these keys complete, so "x" would vanish without a word.
    with pytest.raises(SpliceRefused, match="incoming capture lacks 1"):
        cuts("abcx", "abcy")
    with pytest.raises(SpliceRefused, match="incoming capture lacks 1"):
        cuts("abcx", "abc")
    with pytest.raises(SpliceRefused, match="outgoing capture lacks 1"):
        cuts("abc", "yabc")
    # An equal row makes up for it only as often as it came.
    with pytest.raises(SpliceRefused, match="incoming capture lacks 1"):
        cuts("abcxx", "abcxy")
    # What the incoming capture does not call complete may still come.
    assert len(cuts("abcx", "abc", claimed=(3, 3))) == 2


def test_a_row_that_only_the_incoming_capture_has_is_refused_everywhere():
    # Without a switch nobody would ever have "x", so one of the two is wrong.
    for incoming in ("xabc", "abcx"):
        with pytest.raises(SpliceRefused, match="outgoing capture lacks 1"):
            cuts("abc", incoming)
    with pytest.raises(SpliceRefused, match="outgoing capture lacks 1"):
        cuts("abcx", "abcxx")
    # What the outgoing capture does not call complete may still come there.
    assert spliced("abc", "abcx", claimed=(3, 3)) == ["abcx"] * 2


def test_a_row_does_not_come_again_after_the_change():
    # The outgoing capture had "x" before the matched rows, the other one after them.
    with pytest.raises(SpliceRefused, match="has 1 rows after"):
        cuts("xabc", "abcx")
    with pytest.raises(SpliceRefused, match="incoming capture lacks 1"):
        cuts("xabc", "abc")
    assert spliced("xabcx", "xabcx") == ["xabcx"] * 2


def test_older_rows_than_a_capture_calls_complete_may_be_missing_there():
    rows, others = names("xyyab", "ab")
    assert lacking(rows, others) == {b"x": 1, b"y": 2}
    assert lacking(rows, others, 2) == {b"y": 1}
    assert not lacking(others, rows)


@pytest.mark.parametrize(
    "outgoing, incoming, reason",
    [
        ("abab", "abab", "exactly once"),
        ("xyzxy", "zxyzx", "exactly once|more than one way|same rows"),
        ("abcdefg", "abcefg", "lacks"),
        ("abc", "xyz", "exactly once"),
        ("ab", "ab", "matched rows"),
    ],
)
def test_a_window_without_a_proof_is_refused(outgoing, incoming, reason):
    with pytest.raises(SpliceRefused, match=reason):
        cuts(outgoing, incoming, min_rows=3)


def test_random_captures_of_one_source_lose_and_repeat_nothing():
    source = random.Random(7)
    proven = 0
    for _ in range(400):
        messages = [source.choice("xyz") + str(source.randrange(60)) for _ in range(40)]

        def received(messages=messages):
            order = sorted(range(40), key=lambda i: i + source.random() * 3)
            return [messages[i] for i in order][source.randrange(3) :]

        outgoing, incoming = received(), received()
        try:
            found = cuts(outgoing, incoming, min_rows=5)
        except SpliceRefused:
            continue
        proven += 1
        # Both have everything up to the end, so the change must add nothing.
        for i, j in found:
            assert sorted([*outgoing[: i + 1], *incoming[j + 1 :]]) == sorted(outgoing)
    assert proven > 50


# The writer


class Capture(LiveOnly):
    schema = pa.schema([("t", pa.int64()), ("what", pa.string()), ("raw", pa.int64())])


def message(receive_ns, what, t=None):
    """What a capture receives. The raw time is stored beside the key."""

    def step(context):
        key = context.receive_key(receive_ns, receive_ns)
        return key, {"t": ord(what[0]) if t is None else t, "what": what, "raw": receive_ns}

    return step


CHANNEL = Channel("air", min_rows=2, fingerprint=("t", "what"), look_back=10**6)


class Captures:
    """Two live captures and the canonical dataset."""

    def __init__(self, tmp_path, storage=None, captured=None):
        self.storage = storage or StorageConfig.local(str(tmp_path / "data"))
        self.workers = {name: Capture.with_wire() for name in ("old", "new")}
        self.datasets = {}
        for name, worker in self.workers.items():
            dataset = live_dataset(tmp_path, worker, id=name, storage=captured)
            self.datasets[name] = dataset
        self.leases = {}

    async def start(self):
        for name, dataset in self.datasets.items():
            self.leases[name] = await dataset.start_live()

    async def stop(self):
        for name, dataset in self.datasets.items():
            await dataset.stop_live(self.leases[name])

    async def receive(self, name, *messages, through):
        """Waits until the keys up to ``through`` are published."""
        self.workers[name].wire.send(*(message(*m) for m in messages), tick(through + 1))
        await until(lambda: published_through(self.datasets[name], through))

    def canonical(self):
        return VirtualDataset.create("canonical", Canonical, storage=self.storage)

    def writer(self, channel=CHANNEL, begin_with="old"):
        return CanonicalWriter(self.canonical(), self.datasets, [channel], begin_with=begin_with)

    async def read(self):
        dataset = self.canonical()
        snapshot = await dataset._snapshot()
        [(first, last)] = await covered(dataset, "air")
        found = []
        async for batch in snapshot.read_batches(first, last, ["air"]):
            found += [(r["key"], r["what"], r["raw"]) for r in batch.rows.to_pylist()]
        return found


def said(listener):
    return "".join(value["what"] for _, value in listener.rows)


def with_captures(tmp_path, scenario, storage=None, captured=None):
    async def main():
        captures = Captures(tmp_path, storage, captured)
        await captures.start()
        try:
            await scenario(captures)
        finally:
            await captures.stop()

    run(main())


async def follow(captures, from_key=100):
    return Listener(await captures.canonical().subscribe(from_key, poll_interval=0.02))


def is_steady(listener):
    keys = [key for key, _ in listener.rows]
    return keys == sorted(keys) and not listener.of(Invalidated)


def test_a_switch_and_back_with_a_reader_attached(tmp_path):
    async def scenario(c):
        await c.receive("old", (100, "a"), (110, "b"), (120, "c"), through=125)
        await c.receive("new", (103, "a"), (113, "b"), (123, "c"), through=125)
        async with c.writer() as writer:
            await writer.advance()
            reader = await follow(c)
            await reader.until(lambda l: said(l) == "abc")
            hold = await writer.hold("air", "new")
            assert (hold.after, hold.through_key) == (Cursor(120, 0), 125)
            await reader.until(lambda l: l.of(SplicePending))

            # Both go on. Nothing of it is canonical before the cut is proven.
            await c.receive("old", (130, "d"), (140, "e"), (150, "f"), through=155)
            await writer.advance()
            await c.receive("new", (128, "d"), (143, "e"), (149, "f"), (160, "g"), through=165)
            await asyncio.sleep(0.1)
            assert said(reader) == "abc"
            cut = await writer.try_commit("air")
            assert cut.matched == 6 and writer.capture_of("air") == "new"
            await reader.until(lambda l: said(l) == "abcdefg")

            # And back, while both are healthy.
            await c.receive("old", (161, "g"), through=170)
            await c.receive("new", through=170)
            await writer.advance()
            await writer.hold("air", "old")
            await c.receive("old", (171, "h"), (172, "i"), (190, "j"), through=195)
            await c.receive("new", (173, "h"), (174, "i"), through=180)
            await writer.try_commit("air")
            await reader.until(lambda l: said(l) == "abcdefghij")
            assert is_steady(reader) and len(reader.of(SplicePending)) == 2
            status = writer.status()
            assert (status["switches"], status["holds"]) == (2, 2)
            await reader.close()
        # The evidence is stored with the segments.
        facts = (await c.canonical()._snapshot()).facts
        assert {"canonical/segment/air/1", "canonical/segment/air/2"} <= set(facts)
        assert not any(name.startswith("canonical/pending/") for name in facts)

    with_captures(tmp_path, scenario)


@pytest.mark.parametrize(
    "is_quiet, is_refused, keys",
    [
        (False, False, [300, 300, 305]),
        (True, False, [301, 301, 305]),
        (True, True, [301, 302, 310]),
    ],
)
def test_the_canonical_key_never_goes_back(tmp_path, is_quiet, is_refused, keys):
    """The next capture has received its rows before the last key of this one."""

    async def scenario(c):
        # With an open key the capture is complete only up to the one before.
        frontier = 300 if is_quiet else 299
        c.workers["old"].wire.send(message(280, "a"), message(290, "b"), message(300, "c"))
        if is_quiet:
            c.workers["old"].wire.send(tick(301))
        await until(lambda: published_through(c.datasets["old"], frontier))
        await c.receive("new", (270, "a"), (280, "b"), (290, "c"), through=291)
        async with c.writer() as writer:
            await writer.advance()
            reader = await follow(c, 280)
            await reader.until(lambda l: said(l) == ("abc" if is_quiet else "ab"))
            hold = await writer.hold("air", "new")
            assert hold.through_key == frontier
            c.workers["new"].wire.send(message(295, "d"), message(298, "e"), message(305, "f"))
            if is_refused:
                await c.receive("old", (301, "d"), (302, "e"), (310, "f"), through=311)
                await writer.release("air")
            else:
                # The cut is in the middle of the matched rows.
                await c.receive("old", (301, "d"), (302, "e"), (310, "f"), through=311)
                await c.receive("new", through=310)
                await writer.commit_at("air", Cursor(300, 0), Cursor(290, 0))
            await reader.until(lambda l: said(l) == "abcdef")
            assert [key for key, _ in reader.rows][3:] == keys
            raw = [value["raw"] for _, value in reader.rows][3:]
            assert raw == ([301, 302, 310] if is_refused else [295, 298, 305])
            assert is_steady(reader)

            # A reader that starts at the change loses and repeats nothing.
            again = Listener(await c.canonical().subscribe(300, poll_interval=0.02))
            await again.until(lambda l: said(l) == "cdef")
            await again.close()
            await reader.close()

    with_captures(tmp_path, scenario)


class Clock:
    """The time of a writer. The test can make it go ahead of the real one."""

    ahead = 0.0

    def rule(self):
        return Channel("air", 2, ("t", "what"), look_back=10**6, hold_limit=60)

    def writer(self, captures):
        writer = captures.writer(self.rule())
        writer._now = lambda: time.time() + self.ahead
        return writer

    def pass_the_limit(self):
        self.ahead += 60


def test_a_switch_waits_for_a_row_that_the_next_capture_lacks(tmp_path):
    async def scenario(c):
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), through=115)
        clock = Clock()
        async with clock.writer(c) as writer:
            await writer.advance()
            reader = await follow(c)
            await reader.until(lambda l: said(l) == "ab")
            hold = await writer.hold("air", "new")
            await c.receive("old", (120, "c"), (140, "x"), through=140)
            await c.receive("new", (120, "c"), through=140)
            with pytest.raises(SpliceRefused, match="incoming capture lacks 1"):
                await writer.try_commit("air")
            with pytest.raises(SpliceRefused, match="incoming capture lacks 1"):
                await writer.commit_at("air", Cursor(120, 0), Cursor(120, 0))
            assert writer.pending == {"air": hold}

            # It was only late, so now nothing gets lost.
            await c.receive("new", (150, "x"), (152, "y"), through=155)
            await writer.try_commit("air")
            await reader.until(lambda l: len(said(l)) == 5)
            assert said(reader) == "abcxy" and is_steady(reader)
            await reader.close()

    with_captures(tmp_path, scenario)


def test_a_row_that_never_comes_keeps_the_capture(tmp_path):
    async def scenario(c):
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), through=115)
        clock = Clock()
        async with clock.writer(c) as writer:
            await writer.advance()
            await writer.hold("air", "new")
            await c.receive("old", (120, "c"), (140, "x"), through=140)
            await c.receive("new", (120, "c"), (140, "y"), through=140)
            clock.pass_the_limit()
            assert await writer.settle("air") is None
            assert writer.pending == {} and writer.capture_of("air") == "old"
            assert [what for _, what, _ in await c.read()] == list("abcx")

    with_captures(tmp_path, scenario)


def test_a_row_that_only_the_next_capture_has_is_not_lost_silently(tmp_path):
    async def scenario(c):
        await c.receive("old", (100, "a"), (110, "b"), through=115)
        await c.receive("new", (107, "x"), (108, "a"), (110, "b"), through=115)
        async with Clock().writer(c) as writer:
            await writer.advance()
            hold = await writer.hold("air", "new")
            for name in ("old", "new"):
                await c.receive(name, (120, "c"), (130, "d"), through=135)
            with pytest.raises(SpliceRefused, match="outgoing capture lacks 1"):
                await writer.try_commit("air")
            with pytest.raises(SpliceRefused, match="outgoing capture lacks 1"):
                await writer.commit_at("air", Cursor(120, 0), Cursor(120, 0))
            assert writer.pending == {"air": hold} and writer.capture_of("air") == "old"

            # The outgoing capture was only late with it, so now nobody lacks it.
            await c.receive("old", (140, "x"), (150, "e"), through=155)
            await c.receive("new", (150, "e"), through=155)
            with pytest.raises(SpliceRefused):
                await writer.try_commit("air")  # But no place has it on both sides.
            await writer.release("air")
            assert [what for _, what, _ in await c.read()] == list("abcdxe")

    with_captures(tmp_path, scenario)


@pytest.mark.parametrize("lacks", ["old", "new"])
def test_a_row_that_one_capture_lacks_after_the_matched_ones(tmp_path, lacks):
    """Both call the keys up to 135 complete, so the row "x" is not only late."""

    async def scenario(c):
        has = "new" if lacks == "old" else "old"
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), through=115)
        async with Clock().writer(c) as writer:
            await writer.advance()
            hold = await writer.hold("air", "new")
            await c.receive(has, (120, "c"), (130, "d"), (132, "x"), through=135)
            await c.receive(lacks, (120, "c"), (130, "d"), through=135)
            side = "outgoing" if lacks == "old" else "incoming"
            with pytest.raises(SpliceRefused, match=f"{side} capture lacks 1"):
                await writer.try_commit("air")
            with pytest.raises(SpliceRefused, match=f"{side} capture lacks 1"):
                await writer.commit_at("air", Cursor(120, 0), Cursor(120, 0))
            assert writer.pending == {"air": hold} and writer.capture_of("air") == "old"
            await writer.release("air")
            assert [what for _, what, _ in await c.read()] == list(
                "abcd" if lacks == "old" else "abcdx"
            )

    with_captures(tmp_path, scenario)


def test_a_row_that_only_the_outgoing_capture_has_before_the_matched_ones(tmp_path):
    async def scenario(c):
        await c.receive("old", (100, "s"), (107, "x"), (108, "a"), (110, "b"), through=115)
        await c.receive("new", (100, "s"), (108, "a"), (110, "b"), through=115)
        async with Clock().writer(c) as writer:
            await writer.advance()
            hold = await writer.hold("air", "new")
            for name in ("old", "new"):
                await c.receive(name, (120, "c"), (130, "d"), through=135)
            with pytest.raises(SpliceRefused, match="incoming capture lacks 1"):
                await writer.try_commit("air")
            assert writer.pending == {"air": hold} and writer.capture_of("air") == "old"

    with_captures(tmp_path, scenario)


@pytest.mark.parametrize("earlier", ["old", "new"])
@pytest.mark.parametrize("is_lost", [False, True])
def test_the_comparison_may_begin_between_two_receive_times(tmp_path, is_lost, earlier):
    """The row "x" lies before the look back in one capture and in it in the other."""

    async def scenario(c):
        rule = Channel("air", 2, ("t", "what"), look_back=100)
        # The last published key is 1000, so the comparison begins at 900.
        early = [(500, "s"), (895, "o" if is_lost else "x")]
        later = "new" if earlier == "old" else "old"
        await c.receive(earlier, *early, (950, "a"), (1000, "b"), through=1005)
        await c.receive(later, (500, "s"), (905, "x"), (950, "a"), (1000, "b"), through=1005)
        async with c.writer(rule) as writer:
            await writer.advance()
            await writer.hold("air", "new")
            for name in ("old", "new"):
                await c.receive(name, (1010, "c"), (1020, "d"), through=1025)
            if is_lost:
                side = "outgoing" if earlier == "old" else "incoming"
                with pytest.raises(SpliceRefused, match=f"{side} capture lacks 1"):
                    await writer.try_commit("air")
                return
            await writer.try_commit("air")
            await writer.advance()
            assert [what for _, what, _ in await c.read()] == list("sxabcd")

    with_captures(tmp_path, scenario)


@pytest.mark.parametrize("step", ["try_commit", "commit_at", "settle"])
def test_nothing_is_changed_after_the_limit_of_a_hold(tmp_path, step):
    async def scenario(c):
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), through=115)
        clock = Clock()
        async with clock.writer(c) as writer:
            await writer.advance()
            await writer.hold("air", "new")
            await c.receive("old", (120, "c"), (130, "d"), through=135)
            with pytest.raises(SpliceRefused):
                await writer.try_commit("air")
            clock.pass_the_limit()
            # Now a cut could be proven, but it is too late.
            await c.receive("new", (120, "c"), (130, "d"), through=135)
            if step == "settle":
                assert await writer.settle("air") is None
            else:
                places = [Cursor(120, 0)] * 2 if step == "commit_at" else []
                with pytest.raises(SpliceRefused, match="limit of the hold has passed"):
                    await getattr(writer, step)("air", *places)
            assert writer.pending == {} and writer.capture_of("air") == "old"
            status = writer.status()
            assert (status["switches"], status["releases"]) == (0, 1)
            assert [what for _, what, _ in await c.read()] == list("abcd")

    with_captures(tmp_path, scenario)


def test_a_comparison_that_ends_after_the_limit_changes_nothing(tmp_path):
    async def scenario(c):
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), through=115)
        clock = Clock()
        async with clock.writer(c) as writer:
            await writer.advance()
            await writer.hold("air", "new")
            for name in ("old", "new"):
                await c.receive(name, (120, "c"), (130, "d"), through=135)
            compare = writer._cuts

            async def slowly(*args):
                found = await compare(*args)
                clock.pass_the_limit()
                return found

            writer._cuts = slowly
            with pytest.raises(SpliceRefused, match="limit of the hold has passed"):
                await writer.try_commit("air")
            assert writer.pending == {} and writer.capture_of("air") == "old"

    with_captures(tmp_path, scenario)


@pytest.mark.parametrize("step", ["try_commit", "commit_at"])
def test_a_limit_that_passes_while_files_are_written_changes_nothing(tmp_path, step):
    async def scenario(c):
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), through=115)
        clock = Clock()
        async with clock.writer(c) as writer:
            await writer.advance()
            await writer.hold("air", "new")
            for name in ("old", "new"):
                await c.receive(name, (120, "c"), (130, "d"), through=135)
            write, written = writer._write, []

            async def slowly(*args):
                found = await write(*args)
                if not written:
                    clock.pass_the_limit()
                written.append(args)
                return found

            writer._write = slowly
            places = [Cursor(120, 0)] * 2 if step == "commit_at" else []
            with pytest.raises(SpliceRefused, match="limit of the hold has passed"):
                await getattr(writer, step)("air", *places)
            assert written and writer.pending == {} and writer.capture_of("air") == "old"
            status = writer.status()
            assert (status["switches"], status["releases"]) == (0, 1)
        # The table says the same, also to the next writer.
        async with clock.writer(c) as writer:
            assert writer.pending == {} and writer.capture_of("air") == "old"
            assert [what for _, what, _ in await c.read()] == list("abcd")
            # And a new hold may still end with the change.
            await writer.hold("air", "new")
            for name in ("old", "new"):
                await c.receive(name, (140, "e"), (150, "f"), through=155)
            await writer.try_commit("air")
            assert writer.capture_of("air") == "new"

    with_captures(tmp_path, scenario)


async def put(publisher, facts):
    """Changes facts, whatever their values are."""
    known = (await publisher.refresh()).facts
    await publisher.publish([], facts, expected={name: known.get(name) for name in facts})


class LatePublisher:
    """Passes everything on, but a transaction with a hold only when it is over."""

    def __init__(self, publisher, hold):
        self._publisher, self._hold = publisher, hold

    def __getattr__(self, name):
        return getattr(self._publisher, name)

    async def publish(self, submissions, facts, **options):
        if "canonical/segment/air/1" in facts:
            await asyncio.sleep(max(0.0, self._hold.until - time.time()) + 0.01)
        return await self._publisher.publish(submissions, facts, **options)


@pytest.mark.parametrize("is_paused", [True, False])
@pytest.mark.parametrize("step", ["try_commit", "commit_at"])
def test_a_limit_that_passes_right_before_the_transaction_changes_nothing(
    tmp_path, step, is_paused
):
    async def scenario(c):
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), through=115)
        async with c.writer() as writer:
            await writer.advance()
            hold = await writer.hold("air", "new")
            for name in ("old", "new"):
                await c.receive(name, (120, "c"), (130, "d"), through=135)
            write, written = writer._write, []

            async def write_and_leave_little(*args):
                found = await write(*args)
                if not written:
                    # The last check in Python comes in time, all else too late.
                    left = 0.2 if is_paused else 0.0003
                    object.__setattr__(hold, "until", time.time() + left)
                written.append(args)
                return found

            writer._write = write_and_leave_little
            if is_paused:
                writer._publisher = LatePublisher(writer._publisher, hold)
            places = [Cursor(120, 0)] * 2 if step == "commit_at" else []
            with pytest.raises(SpliceRefused, match="limit of the hold has passed"):
                await getattr(writer, step)("air", *places)
            assert writer.pending == {} and writer.capture_of("air") == "old"
            status = writer.status()
            assert (status["switches"], status["releases"]) == (0, 1)
        async with c.writer() as writer:
            assert writer.pending == {} and writer.capture_of("air") == "old"
            assert [what for _, what, _ in await c.read()] == list("abcd")

    with_captures(tmp_path, scenario)


class SilentStore:
    """Passes everything on, but the answer to one publication is lost. That one
    has taken effect, never does, or does so before the next one arrives. While
    the store is away, nothing after it arrives either."""

    def __init__(self, publisher, fate, is_away):
        self._publisher, self._fate, self.is_away = publisher, fate, is_away
        self._is_next, self._late = True, None

    def __getattr__(self, name):
        return getattr(self._publisher, name)

    async def publish(self, submissions, facts, **options):
        if self._is_next:
            self._is_next = False
            if self._fate == "lands":
                await self._publisher.publish(submissions, facts, **options)
            elif self._fate == "lands late":
                self._late = submissions, facts, options
            raise StorageError("the answer was lost")
        if self.is_away:
            raise StorageError("the store does not answer")
        if self._late is not None:
            (late, stored, how), self._late = self._late, None
            await self._publisher.publish(late, stored, **how)
        return await self._publisher.publish(submissions, facts, **options)


@pytest.mark.parametrize("is_away", [False, True])
@pytest.mark.parametrize("fate", ["lands", "lands late", "is lost"])
@pytest.mark.parametrize("step", ["advance", "hold", "release", "try_commit", "commit_at"])
def test_a_writer_continues_from_what_is_stored_after_an_unknown_outcome(
    tmp_path, step, fate, is_away
):
    async def scenario(c):
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), through=115)
        async with c.writer() as writer:
            await writer.advance()
            hold = None if step in ("advance", "hold") else await writer.hold("air", "new")
            if step != "hold":
                for name in ("old", "new"):
                    await c.receive(name, (120, "c"), (130, "d"), through=135)
            options = {
                "hold": ["air", "new"],
                "commit_at": ["air", Cursor(120, 0), Cursor(120, 0)],
            }.get(step, [] if step == "advance" else ["air"])
            real = writer._publisher
            store = writer._publisher = SilentStore(real, fate, is_away)
            with pytest.raises(StorageError, match="the answer was lost"):
                await getattr(writer, step)(*options)
            if is_away:
                # Nothing is published from a state that may be an old one.
                version = (await real.refresh()).version
                for again in (writer.advance(), writer.release("air"), writer.hold("air", "new")):
                    with pytest.raises(StorageError, match="does not answer"):
                        await again
                assert (await real.refresh()).version == version
                store.is_away = False
                await writer.advance()

            # It knows now what is stored.
            has_landed = fate != "is lost"
            is_switched = has_landed and step in ("try_commit", "commit_at")
            is_held = has_landed if step == "hold" else hold is not None and not has_landed
            taken = "new" if is_switched else "old"
            assert writer.capture_of("air") == taken
            assert set(writer.pending) == ({"air"} if is_held else set())
            if is_held and hold is not None:
                assert writer.pending["air"] is hold  # Who waits for it still can.
            facts = (await real.snapshot()).facts
            assert facts["canonical/state/air"] == writer._states["air"].to_fact()

            # What comes next continues from there, without a loss or a repetition.
            if is_held:
                await writer.release("air")
            await writer.advance()
            for name, what in (("old", "o"), ("new", "n")):
                await c.receive(name, (150, what), through=155)
            await writer.advance()
            common = "ab" if step == "hold" else "abcd"
            assert "".join(what for _, what, _ in await c.read()) == common + taken[0]
            states = writer._states
        async with c.writer() as writer:
            assert writer._states == states and writer.pending == {}

    with_captures(tmp_path, scenario)


def test_a_switch_goes_on_after_the_unknown_outcome_of_another_channel(tmp_path):
    """The hold that it waits for is still the same one."""

    async def scenario(c):
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), through=115)
        other = Channel("sea", min_rows=2, fingerprint=("t", "what"), look_back=10**6)
        writer = CanonicalWriter(c.canonical(), c.datasets, [CHANNEL, other], begin_with="old")
        async with writer:
            await writer.advance()
            switching = asyncio.ensure_future(writer.switch("air", "new", interval=0.01))
            await until(lambda: writer.pending)
            await c.receive("old", (120, "c"), (130, "d"), through=135)
            writer._publisher = SilentStore(writer._publisher, "is lost", False)
            with pytest.raises(StorageError):
                await writer.advance()
            await c.receive("new", (120, "c"), (130, "d"), through=135)
            await switching
            assert writer.capture_of("air") == "new" and writer.pending == {}

    with_captures(tmp_path, scenario)


@pytest.mark.parametrize("step", ["try_commit", "commit_at"])
def test_files_that_are_written_slowly_do_not_hold_a_channel(tmp_path, step):
    async def scenario(c):
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), through=115)
        async with c.writer() as writer:
            await writer.advance()
            hold = await writer.hold("air", "new")
            for name in ("old", "new"):
                await c.receive(name, (120, "c"), (130, "d"), through=135)
            write, written = writer._write, []

            async def first_slowly(*args):
                written.append(args)
                if len(written) == 1:
                    await asyncio.sleep(20)
                return await write(*args)

            writer._write = first_slowly
            object.__setattr__(hold, "until", time.time() + 1)
            places = [Cursor(120, 0)] * 2 if step == "commit_at" else []
            async with asyncio.timeout(10):
                with pytest.raises(SpliceRefused, match="limit of the hold has passed"):
                    await getattr(writer, step)("air", *places)
            assert writer.pending == {} and writer.capture_of("air") == "old"
            assert [what for _, what, _ in await c.read()] == list("abcd")

    with_captures(tmp_path, scenario)


@pytest.mark.parametrize("step", ["try_commit", "commit_at"])
def test_the_upload_of_a_file_ends_at_the_limit(tmp_path, step):
    """The upload itself, not only the waiting for it."""

    async def scenario(c):
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), through=115)
        async with c.writer() as writer:
            await writer.advance()
            hold = await writer.hold("air", "new")
            for name in ("old", "new"):
                await c.receive(name, (120, "c"), (130, "d"), through=135)
            places = [Cursor(120, 0)] * 2 if step == "commit_at" else []
            server.delays["/part-"] = 3
            limit = time.time() + 1
            object.__setattr__(hold, "until", limit)
            switching = asyncio.ensure_future(getattr(writer, step)("air", *places))
            await until(lambda: server.waiting)
            server.delays.clear()  # What the writer uploads after it has no limit.
            await until(lambda: server.delayed)
            with pytest.raises(SpliceRefused, match="limit of the hold has passed"):
                await switching
            assert time.time() < limit + 1
            [(key, is_stored, ended)] = server.delayed
            assert not is_stored and limit <= ended < limit + 1
            assert writer.pending == {} and writer.capture_of("air") == "old"
            assert [what for _, what, _ in await c.read()] == list("abcd")
            assert key not in server.objects

    with S3Server() as server:
        with_captures(tmp_path, scenario, server.storage(tmp_path / "cache"))


@pytest.mark.parametrize("earlier_limit", [None, 1])
def test_a_flush_that_waits_for_another_one_ends_at_its_own_limit(tmp_path, earlier_limit):
    """Whether it still waits then, or has begun its upload late."""

    async def main():
        stream = _core.LogicalStreamId("ab" * 32)
        schema = pa.schema([pa.field("key", pa.int64(), nullable=False), ("x", pa.int64())])
        opened = Storage(server.storage(tmp_path / "cache"))
        lease = await _core.WriterLease.start(opened, stream)
        kept = set(server.objects)
        attempt = _core.AttemptId(1, 1)
        writer = _core.BatchWriter(opened, stream, schema, attempt, writer=lease.id)
        await writer.assign("default", _core.computation_scope(stream, "default"), 0, 9)
        await writer.push("default", pa.record_batch([range(10)] * 2, schema=schema))
        await writer.prove("default", 9)
        server.delays["/part-"] = 4

        async def flush(limit):
            try:
                return await writer.flush(upload_before=limit)
            except DeadlinePassedError:
                return time.time()

        begun = time.time()
        limit = begun + 2
        earlier = begun + earlier_limit if earlier_limit else None
        first = asyncio.ensure_future(flush(earlier))
        await until(lambda: server.waiting)
        ended = await flush(limit)
        assert limit <= ended < limit + 0.6
        if earlier_limit:
            assert earlier <= await first < earlier + 0.6
            await until(lambda: len(server.delayed) == 2)
            assert [is_stored for _, is_stored, _ in server.delayed] == [False, False]
            assert server.delayed[1][2] < limit + 0.6
            assert set(server.objects) == kept
        else:
            assert len((await first).files) == 1
            assert [is_stored for _, is_stored, _ in server.delayed] == [True]
            assert len(set(server.objects) - kept) == 1

    with S3Server() as server:
        run(main())


def test_a_publication_that_waits_for_another_one_ends_at_its_own_limit(tmp_path):
    async def main():
        spec = _core.LogicalStreamSpec("default", "queued")
        schema = pa.schema([pa.field("key", pa.int64(), nullable=False), ("x", pa.int64())])
        opened = Storage(server.storage(tmp_path / "cache"))
        lease = await _core.WriterLease.start(opened, spec.logical_stream_id())
        publisher = await _core.Publisher.acquire(
            opened, lease, spec, schema, coordinator_id="one"
        )
        server.delays["_delta_log/"] = 3
        first = asyncio.ensure_future(publisher.publish([], {"first": "1"}))
        await until(lambda: server.waiting)
        limit = time.time() + 1
        with pytest.raises(DeadlinePassedError):
            await publisher.publish([], {"second": "2"}, commit_before=limit)
        assert limit <= time.time() < limit + 0.6
        await first
        assert [is_stored for _, is_stored, _ in server.delayed] == [True]

    with S3Server() as server:
        run(main())


@pytest.mark.parametrize("is_quick", [True, False])
def test_a_cancelled_switch_does_not_keep_the_channel(tmp_path, is_quick):
    """Whether it is cancelled before its hold is stored or after that."""

    async def scenario(c):
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), through=115)
        async with Clock().writer(c) as writer:
            stop = asyncio.Event()
            running = asyncio.ensure_future(writer.run(stop, 0.02))
            reader = await follow(c)
            await reader.until(lambda l: said(l) == "ab")
            switching = asyncio.ensure_future(writer.switch("air", "new", interval=0.02))
            if is_quick:
                await asyncio.sleep(0)
            else:
                await reader.until(lambda l: l.of(SplicePending))
            switching.cancel()
            with pytest.raises(asyncio.CancelledError):
                await switching
            # The limit has not passed, and still nothing is held.
            assert writer.pending == {}
            await c.receive("old", (120, "c"), through=125)
            await reader.until(lambda l: said(l) == "abc")
            assert writer.capture_of("air") == "old" and is_steady(reader)
            stop.set()
            await running
            await reader.close()

    with_captures(tmp_path, scenario)


def test_a_hold_that_nobody_ends_is_released_after_its_limit(tmp_path):
    async def scenario(c):
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), through=115)
        clock = Clock()
        async with clock.writer(c) as writer:
            stop = asyncio.Event()
            running = asyncio.ensure_future(writer.run(stop, 0.02))
            reader = await follow(c)
            await reader.until(lambda l: said(l) == "ab")
            # It begins after ``run``, and whoever asked for it is gone.
            await writer.hold("air", "new")
            await reader.until(lambda l: l.of(SplicePending))
            await c.receive("old", (120, "c"), through=125)
            await asyncio.sleep(0.1)
            assert said(reader) == "ab" and set(writer.pending) == {"air"}
            clock.pass_the_limit()
            await reader.until(lambda l: said(l) == "abc")
            assert writer.status()["releases"] == 1 and is_steady(reader)
            stop.set()
            await running
            await reader.close()

    with_captures(tmp_path, scenario)


def test_a_cancelled_step_is_still_done_completely(tmp_path):
    async def scenario(c):
        await c.receive("old", (100, "a"), through=105)
        async with c.writer() as writer:
            step = asyncio.ensure_future(writer.advance())
            await asyncio.sleep(0)
            step.cancel()
            with pytest.raises(asyncio.CancelledError):
                await step
            assert [what for _, what, _ in await c.read()] == ["a"]
            await c.receive("old", (110, "b"), through=115)
            await writer.advance()
            assert [what for _, what, _ in await c.read()] == ["a", "b"]

    with_captures(tmp_path, scenario)


def test_a_hold_that_cannot_be_decided_is_released(tmp_path):
    async def scenario(c):
        await c.receive("old", (100, "a"), (110, "b"), through=115)
        await c.receive("new", (100, "a"), (110, "b"), through=115)
        clock = Clock()
        async with clock.writer(c) as writer:
            await writer.advance()
            reader = await follow(c)
            switching = asyncio.ensure_future(writer.switch("air", "new", interval=0.05))
            await reader.until(lambda l: l.of(SplicePending))
            await c.receive("old", (120, "c"), through=125)  # The other one is silent.
            clock.pass_the_limit()
            with pytest.raises(SpliceRefused):
                await switching
            assert writer.capture_of("air") == "old"
            await reader.until(lambda l: said(l) == "abc")
            assert is_steady(reader)
            await reader.close()

    with_captures(tmp_path, scenario)


@pytest.mark.parametrize("comes", [True, False])
def test_the_next_writer_decides_an_open_hold(tmp_path, comes):
    async def scenario(c):
        await c.receive("old", (100, "a"), (110, "b"), through=115)
        await c.receive("new", (100, "a"), (110, "b"), through=115)
        clock = Clock()
        dead = await clock.writer(c).open()
        await dead.advance()
        reader = await follow(c)
        await dead.hold("air", "new")
        await c.receive("old", (120, "c"), (130, "d"), through=135)
        if comes:
            await c.receive("new", (121, "c"), (131, "d"), through=135)

        else:
            clock.pass_the_limit()

        async with clock.writer(c) as writer:
            assert set(writer.pending) == {"air"}
            # The one before it is shut out.
            with pytest.raises(FencedError):
                await dead.release("air")
            stop = asyncio.Event()
            running = asyncio.ensure_future(writer.run(stop, 0.05))
            await reader.until(lambda l: said(l) == "abcd")
            assert writer.capture_of("air") == ("new" if comes else "old")
            assert is_steady(reader)
            stop.set()
            await running
        await reader.close()

    with_captures(tmp_path, scenario)


def test_a_cut_before_the_hold_or_at_a_complete_key_is_refused(tmp_path):
    async def scenario(c):
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), (120, "c"), through=125)
        async with c.writer() as writer:
            await writer.advance()
            await writer.hold("air", "new")
            for name in ("old", "new"):
                await c.receive(name, (130, "d"), (140, "e"), through=145)
            with pytest.raises(SpliceRefused, match="before the hold"):
                await writer.commit_at("air", Cursor(110, 0), Cursor(110, 0))
            with pytest.raises(SpliceRefused, match="not a balanced cut"):
                await writer.commit_at("air", Cursor(130, 0), Cursor(120, 0))
            state = writer._states["air"]
            state.least = 0
            state.cursor = Cursor(110, 0)
            writer._holds["air"] = writer._holds["air"].__class__(
                "air", "new", Cursor(110, 0), 125, 2**40
            )
            with pytest.raises(Exception, match="which is complete"):
                await writer.commit_at("air", Cursor(110, 0), Cursor(110, 0))
            assert [what for _, what, _ in await c.read()] == list("abc")

    with_captures(tmp_path, scenario)


def test_messages_with_a_number(tmp_path):
    async def scenario(c):
        rule = Channel(
            "air", 2, ("t", "what"), identity=("t",), follows=("t", "t", 1), look_back=10**6
        )
        for name in ("old", "new"):
            await c.receive(name, (100, "a", 1), (110, "b", 2), (120, "c", 3), through=125)
        async with c.writer(rule) as writer:
            await writer.advance()
            await writer.hold("air", "new")
            await c.receive("old", (130, "d", 4), through=135)
            await c.receive("new", (130, "x", 4), through=135)
            with pytest.raises(SpliceConflict, match="different contents"):
                await writer.try_commit("air")
            await writer.release("air")
            assert [what for _, what, _ in await c.read()] == list("abcd")

    with_captures(tmp_path, scenario)


def test_a_capture_that_ended_is_left_with_a_gap(tmp_path):
    async def scenario(c):
        await c.receive("old", (100, "a"), (110, "b"), through=115)
        await c.receive("new", (101, "a"), (111, "b"), (150, "d"), through=155)
        async with c.writer() as writer:
            await writer.advance()
            reader = await follow(c)
            gap = await writer.fail_over("air", "new")
            assert (gap.from_key, gap.to_key, gap.reason) == (110, 150, "switch")
            await reader.until(lambda l: said(l) == "abd")
            assert reader.of(Gap) == [gap] and is_steady(reader)
            await reader.close()

    with_captures(tmp_path, scenario)


#: The least key there can be. Nothing may take it for "no key".
LOW = -(2**63)


def test_the_lowest_key_can_be_the_only_canonical_one(tmp_path):
    async def scenario(c):
        await c.receive("old", (LOW, "a", 1), through=LOW)
        async with c.writer() as writer:
            await writer.advance()
            assert await covered(c.canonical(), "air") == [(LOW, LOW)]
            assert await c.read() == [(LOW, "a", LOW)]
            await c.receive("old", (LOW + 1, "b", 2), through=LOW + 1)
            await writer.advance()
            assert await c.read() == [(LOW, "a", LOW), (LOW + 1, "b", LOW + 1)]

    with_captures(tmp_path, scenario)


def test_a_capture_is_left_at_the_lowest_key(tmp_path):
    """All that the current capture does not call complete comes from the next one."""

    async def scenario(c):
        await c.receive("old", (LOW, "a", 1), through=LOW)
        await c.receive("new", (LOW, "a", 1), (LOW + 1, "b", 2), (LOW + 2, "c", 3), through=LOW + 3)
        async with c.writer() as writer:
            gap = await writer.fail_over("air", "new")
            assert (gap.from_key, gap.to_key) == (LOW, LOW + 1)
            reader = await follow(c, LOW)
            await reader.until(lambda l: said(l) == "abc")
            assert reader.of(Gap) == [gap] and is_steady(reader)
            assert await c.read() == [(LOW + n, "abc"[n], LOW + n) for n in range(3)]
            await reader.close()

    with_captures(tmp_path, scenario)


def test_the_lowest_key_of_the_next_capture_is_not_left_out(tmp_path):
    """The current one has nothing at all, so the change is before every key."""

    async def scenario(c):
        await c.receive("new", (LOW, "a", 1), (LOW + 1, "b", 2), through=LOW + 1)
        async with c.writer() as writer:
            gap = await writer.fail_over("air", "new")
            assert (gap.from_key, gap.to_key) == (LOW, LOW)
            await writer.advance()
            assert await c.read() == [(LOW, "a", LOW), (LOW + 1, "b", LOW + 1)]
            assert await covered(c.canonical(), "air") == [(LOW, LOW + 1)]
            await c.receive("new", (LOW + 5, "c", 3), through=LOW + 5)
            await writer.advance()
            assert [what for _, what, _ in await c.read()] == list("abc")

    with_captures(tmp_path, scenario)


def spoken(key, what):
    """A record with a key of its own, whatever the clock says."""
    return key, {"t": ord(what[0]), "what": what, "raw": key}


@pytest.mark.parametrize("ends", ["at once", "after a hold", "before any row"])
def test_a_late_row_in_the_quiet_end_of_a_capture_is_told_and_stops_nothing(tmp_path, ends):
    """The last row lies before the last complete key, and the late one between them."""

    async def scenario(c):
        old = c.workers["old"].wire
        if ends == "before any row":
            old.send(progress(9), progress(20))
        else:
            old.send(spoken(9, "a"), spoken(10, "b"), progress(20))
        await c.receive("new", (9, "a"), (10, "b"), through=20)
        await until(lambda: published_through(c.datasets["old"], 20))
        async with c.writer() as writer:
            await writer.advance()
            assert await covered(c.canonical(), "air") == [(9, 20)]
            if ends == "after a hold":
                await writer.hold("air", "new")
            version = (await c.datasets["old"]._snapshot()).version
            old.send(spoken(15, "x"))
            await until(lambda: has_version(c.datasets["old"], version + 1))
            if ends == "after a hold":
                await writer.release("air")
            await writer.advance()
            old.send(spoken(21, "c"), progress(25))
            await until(lambda: published_through(c.datasets["old"], 25))
            await writer.advance()
            told = [] if ends == "before any row" else [(9, "a", 9), (10, "b", 10)]
            assert await c.read() == [*told, (21, "c", 21)]
            assert await covered(c.canonical(), "air") == [(9, 25)]
            facts = (await c.canonical()._snapshot()).facts
            [late] = [text for name, text in facts.items() if name.startswith("canonical/late/")]
            assert json.loads(late) == [[15, 15]]
            assert writer.status()["late_revisions"] == 1

    with_captures(tmp_path, scenario)


@pytest.mark.parametrize("step", ["advance", "fail_over"])
def test_a_state_of_an_earlier_release_takes_a_late_row_too(tmp_path, step):
    async def scenario(c):
        old = c.workers["old"].wire
        old.send(spoken(10, "a"), progress(20))
        await until(lambda: published_through(c.datasets["old"], 20))
        version = (await c.datasets["old"]._snapshot()).version
        async with c.writer() as writer:
            await writer.advance()
            stored = {
                "segments": [
                    {"number": 1, "capture": "old", "after": None, "through": None, "evidence": {}}
                ],
                "cursor": [10, writer._states["air"].cursor.seq],
                "least": 10,
                "through": 20,
                "first": writer._states["air"].first,
                "holds": [],
                "versions": {"old": version},
            }
            await put(writer._publisher, {"canonical/state/air": json.dumps(stored)})
        old.send(spoken(15, "x"))
        await until(lambda: has_version(c.datasets["old"], version + 1))
        old.send(spoken(21, "b"), progress(25))
        await until(lambda: published_through(c.datasets["old"], 25))
        c.workers["new"].wire.send(spoken(26, "c"), progress(30))
        await until(lambda: published_through(c.datasets["new"], 30))
        told = [(10, "a", 10), (21, "b", 21)]
        async with c.writer() as writer:
            if step == "fail_over":
                gap = await writer.fail_over("air", "new")
                assert (gap.from_key, gap.to_key) == (21, 26)
                told.append((26, "c", 26))
            await writer.advance()
            assert await c.read() == told
            assert writer.status()["late_revisions"] == 1

    with_captures(tmp_path, scenario)


def test_a_change_that_is_published_in_parts_repeats_nothing(tmp_path):
    """The clock of the next capture is behind, so the last row before the cut has to wait."""

    async def scenario(c):
        await c.receive("old", (100, "a"), (110, "b"), (120, "c"), through=125)
        await c.receive("new", (70, "a"), (80, "b"), (90, "c"), through=95)
        async with c.writer() as writer:
            await writer.advance()
            await writer.hold("air", "new")
            await c.receive("old", (130, "d"), (140, "e"), (150, "f"), through=155)
            await c.receive("new", (100, "d"), (110, "e"), (120, "f"), through=125)
            await writer.commit_at("air", Cursor(140, 0), Cursor(110, 0))
            assert [what for _, what, _ in await c.read()] == list("abcd")
            await c.receive("new", (145, "g"), through=160)
            await writer.advance()
            assert [what for _, what, _ in await c.read()] == list("abcdefg")

    with_captures(tmp_path, scenario)


@pytest.mark.parametrize("begins", ["a", "a/b"])
def test_the_late_rows_of_names_with_a_slash_are_apart(tmp_path, begins):
    """Channel "a" of the capture "b/c", and channel "a/b" of the capture "c"."""
    places = {"a": "b/c", "a/b": "c"}
    [other] = set(places) - {begins}

    async def main():
        workers = {name: Capture.with_wire() for name in places.values()}
        captures = {
            name: live_dataset(tmp_path, worker, id=f"capture{n}")
            for n, (name, worker) in enumerate(workers.items())
        }
        leases = {name: await dataset.start_live() for name, dataset in captures.items()}

        async def receive(name, *steps, through):
            workers[name].wire.send(*steps, progress(through))
            await until(lambda: published_through(captures[name], through))

        await receive(places[begins], spoken(10, "a"), through=30)
        await receive(places[other], spoken(10, "a"), spoken(31, "b"), through=40)
        canonical = VirtualDataset.create("canonical", Canonical, storage=captures["c"].storage)
        channels = [Channel(name, 2, ("t", "what")) for name in places]
        writer = CanonicalWriter(canonical, captures, channels, begin_with=places[begins])
        async with writer:
            await writer.advance()
            await writer.fail_over(other, places[other])
            await writer.advance()
            versions = [(await dataset._snapshot()).version for dataset in captures.values()]
            assert versions[0] == versions[1]
            # The second one has the keys after 30 of its channel, and none before.
            for name, key in ((places[begins], 15), (places[other], 35)):
                workers[name].wire.send(spoken(key, "x"))
                await until(lambda n=name: has_version(captures[n], versions[0] + 1))
            await writer.advance()
            # Both channels have the first one.
            assert writer.status()["late_revisions"] == 3
            facts = (await canonical._snapshot()).facts
            late = [v for name, v in facts.items() if name.startswith("canonical/late")]
            assert sorted(map(json.loads, late)) == [[[15, 15]], [[15, 15]], [[35, 35]]]
        for name, dataset in captures.items():
            await dataset.stop_live(leases[name])

    run(main())


async def has_version(dataset, version):
    return (await dataset._snapshot(pins=False)).version >= version


class Kept(WithHistory):
    schema = Capture.schema


def test_keys_that_a_capture_lacks_in_the_middle_are_a_gap(tmp_path):
    history = {key: [spoken(key, "abcdef"[n])[1]] for n, key in enumerate((10, 12, 14, 16, 20))}

    async def main():
        capture = live_dataset(tmp_path, Kept.with_wire(history=history), id="old")
        for keys in ((10, 12), (16, 20)):
            await capture.ensure_data(*keys)
        assert await covered(capture) == [(10, 12), (16, 20)]
        canonical = VirtualDataset.create("canonical", Canonical, storage=capture.storage)
        writer = CanonicalWriter(canonical, {"old": capture}, [CHANNEL], begin_with="old")
        async with writer:
            await writer.advance()
            snapshot = await canonical._snapshot()
            assert await covered(canonical, "air") == [(10, 20)]
            found = []
            async for batch in snapshot.read_batches(10, 20, ["air"]):
                found += [(r["key"], r["what"]) for r in batch.rows.to_pylist()]
            assert found == [(10, "a"), (12, "b"), (16, "d"), (20, "e")]
            [gap] = await canonical.declared_gaps()
            assert (gap.from_key, gap.to_key, gap.reason) == (13, 15, "uncaptured")

    run(main())


def test_only_the_gaps_of_the_chosen_capture_are_canonical(tmp_path):
    """The next capture lacks keys that this one has, which nobody misses."""
    keys = {"old": [(10, 12), (16, 20)], "new": [(10, 10), (21, 25)]}
    history = {key: [spoken(key, "x")[1]] for key in (10, 12, 14, 16, 20, 21, 25)}

    async def main():
        captures = {}
        for name, parts in keys.items():
            captures[name] = live_dataset(tmp_path, Kept.with_wire(history=history), id=name)
            for part in parts:
                await captures[name].ensure_data(*part)
        storage = captures["old"].storage
        canonical = VirtualDataset.create("canonical", Canonical, storage=storage)
        async with CanonicalWriter(canonical, captures, [CHANNEL], begin_with="old") as writer:
            await writer.fail_over("air", "new")
            await writer.advance()
            assert await covered(canonical, "air") == [(10, 25)]
            gaps = await canonical.declared_gaps()
            found = sorted((g.shard, g.from_key, g.to_key, g.reason) for g in gaps)
            assert found == [("new", 20, 21, "switch"), ("old.", 13, 15, "uncaptured")]

    run(main())


def report_gap(from_key, to_key):
    return lambda context: context.report_gap(from_key, to_key)


async def lost(dataset):
    gaps = await dataset.declared_gaps()
    return sorted((gap.shard, gap.from_key, gap.to_key, gap.reason) for gap in gaps)


async def lose(capture, wire, from_key, to_key):
    """Waits until the capture has declared the loss."""
    wire.send(report_gap(from_key, to_key))

    async def is_declared():
        gaps = await capture.declared_gaps()
        found = {key for gap in gaps for key in range(gap.from_key, gap.to_key + 1)}
        return found.issuperset(range(from_key, to_key + 1))

    await until(is_declared)


@pytest.mark.parametrize("goes_on", [True, False])
def test_a_loss_among_canonical_keys_becomes_canonical(tmp_path, goes_on):
    """The capture finds out about it when the keys are canonical. Whoever begins later
    declares the same, and it makes no difference whether there are new keys."""

    async def scenario(c):
        old, wire = c.datasets["old"], c.workers["old"].wire
        wire.send(*(spoken(key, "x") for key in (1, 39, 43)), progress(100))
        await until(lambda: published_through(old, 100))
        async with c.writer() as writer:
            await writer.advance()
            assert await covered(c.canonical(), "air") == [(1, 100)]
            assert await lost(c.canonical()) == []
            await lose(old, wire, 40, 42)
            if goes_on:
                await writer.advance()
                wire.send(spoken(105, "y"), progress(110))
                await until(lambda: published_through(old, 110))
            await writer.advance()
            assert await covered(c.canonical(), "air") == [(1, 110 if goes_on else 100)]
            assert await lost(c.canonical()) == [("old.default", 40, 42, "source")]
            count = writer.counts["publications"]
            version = (await c.canonical()._snapshot()).version
            await writer.advance()  # Nothing is said twice.
            assert writer.counts["publications"] == count
            assert (await c.canonical()._snapshot()).version == version
        fresh = VirtualDataset.create("fresh", Canonical, storage=c.storage)
        async with CanonicalWriter(fresh, c.datasets, [CHANNEL], begin_with="old") as writer:
            await writer.advance()
        assert await lost(fresh) == await lost(c.canonical())
        assert await covered(fresh, "air") == await covered(c.canonical(), "air")

    with_captures(tmp_path, scenario)


def test_a_loss_that_grows_among_canonical_keys_is_declared_once(tmp_path):
    async def scenario(c):
        old, wire = c.datasets["old"], c.workers["old"].wire
        wire.send(spoken(1, "x"), progress(100))
        await until(lambda: published_through(old, 100))
        async with c.writer() as writer:
            for keys in ((40, 42), (41, 45), (38, 39), (60, 60)):
                await lose(old, wire, *keys)
                await writer.advance()
        async with c.writer() as writer:  # Another one knows what was declared.
            await writer.advance()
            assert writer.counts["publications"] == 0
        gaps = await lost(c.canonical())
        found = [key for _, low, high, _ in gaps for key in range(low, high + 1)]
        assert sorted(found) == [*range(38, 46), 60]

    with_captures(tmp_path, scenario)


@pytest.mark.parametrize("is_filled", [True, False])
def test_what_is_lost_again_after_a_fill_becomes_canonical_again(tmp_path, is_filled):
    """The same keys of the capture, once more. It is another loss than the one before,
    whether that one was filled in the canonical dataset too or is still open there."""

    async def declared(c):
        gaps = await c.canonical().declared_gaps()
        return sorted((gap.shard, gap.from_key, gap.to_key, gap.occurrence) for gap in gaps)

    async def scenario(c):
        old, wire = c.datasets["old"], c.workers["old"].wire
        wire.send(spoken(1, "x"), progress(100))
        await until(lambda: published_through(old, 100))
        for number in range(3):
            async with c.writer() as writer:  # A fill shuts out the one before.
                await writer.advance()
                open_ones = range(number if is_filled else 0, number)
                assert await declared(c) == [("old.default", 40, 42, each) for each in open_ones]
                await lose(old, wire, 40, 42)
                [gap] = await old.declared_gaps()
                assert gap.occurrence == number
                await writer.advance()
                expected = [("old.default", 40, 42, each) for each in (*open_ones, number)]
                assert await declared(c) == expected
                count = writer.counts["publications"]
                await writer.advance()  # It stays, and nothing is said twice.
                assert await declared(c) == expected
                assert writer.counts["publications"] == count
            await old.fill_gap(gap, [spoken(41, "y")])
            if is_filled:
                [gap] = await c.canonical().declared_gaps()
                key, value = spoken(41, "y")
                places = {"segment": 1, "capture_key": 41, "capture_seq": number}
                await c.canonical().fill_gap(gap, [(key, {**value, **places})])
                assert await declared(c) == []

    with_captures(tmp_path, scenario)


def test_a_loss_of_a_capture_that_was_left_becomes_canonical(tmp_path):
    """Only as far as the canonical keys come from it."""

    async def scenario(c):
        for name, first in (("old", 1), ("new", 2)):
            wire = c.workers[name].wire
            wire.send(spoken(first, "x"), spoken(90, "y"), progress(100))
            await until(lambda n=name: published_through(c.datasets[n], 100))
        async with c.writer() as writer:
            await writer.advance()
            wire.send(spoken(150, "z"), progress(200))
            await until(lambda: published_through(c.datasets["new"], 200))
            await writer.fail_over("air", "new")
            await writer.advance()
            [switch] = await lost(c.canonical())
            assert switch[-1] == "switch" and switch[1] > 45
            old = c.datasets["old"], c.workers["old"].wire
            old[1].send(progress(200))
            await until(lambda: published_through(old[0], 200))
            await lose(*old, 40, 42)
            await lose(*old, 160, 170)  # These come from the other one,
            await lose(c.datasets["new"], wire, 20, 30)  # and these do not.
            await writer.advance()
            assert await lost(c.canonical()) == [switch, ("old.default", 40, 42, "source")]

    with_captures(tmp_path, scenario)


def test_a_capture_that_was_left_and_is_gone_holds_nothing_up(tmp_path, caplog):
    """What it has lost is found when it is there again."""

    async def main():
        captures, workers, leases = {}, {}, {}
        for name in ("old", "new"):
            (tmp_path / name).mkdir()
            workers[name] = Capture.with_wire()
            captures[name] = live_dataset(tmp_path / name, workers[name], id=name)
            leases[name] = await captures[name].start_live()
            workers[name].wire.send(spoken(1, "x"), spoken(90, "y"), progress(100))
            await until(lambda n=name: published_through(captures[n], 100))
        (tmp_path / "canonical").mkdir()
        canonical = VirtualDataset.create(
            "canonical", Canonical, storage=StorageConfig.local(str(tmp_path / "canonical"))
        )
        async with CanonicalWriter(canonical, captures, [CHANNEL], begin_with="old") as writer:
            await writer.advance()
            workers["new"].wire.send(spoken(150, "z"), progress(200))
            await until(lambda: published_through(captures["new"], 200))
            await writer.fail_over("air", "new")
            await writer.advance()
            await lose(captures["old"], workers["old"].wire, 40, 42)
            await captures["old"].stop_live(leases.pop("old"))
            with outage(tmp_path / "old" / "data"):
                workers["new"].wire.send(spoken(250, "z"), progress(300))
                await until(lambda: published_through(captures["new"], 300))
                await writer.advance()
                assert await covered(canonical, "air") == [(1, 300)]
                assert "is looked at again later" in caplog.text
            await writer.advance()
            assert ("old.default", 40, 42, "source") in await lost(canonical)
        await captures["new"].stop_live(leases["new"])

    run(main())


# What a channel is made of


LEVELS = Channel("levels", 2, ("t", "what"), where=(("what", "AIR"),), look_back=10**6)


async def publish_levels(c):
    """The levels of AIR through 100. There are some of SEA after them."""
    old = c.workers["old"].wire
    old.send(spoken(50, "AIR"), spoken(60, "SEA"), spoken(100, "AIR"), progress(100))
    await until(lambda: published_through(c.datasets["old"], 100))
    async with c.writer(LEVELS) as writer:
        await writer.advance()
    old.send(spoken(110, "SEA"), spoken(120, "AIR"), progress(150))
    await until(lambda: published_through(c.datasets["old"], 150))


async def levels(c):
    snapshot = await c.canonical()._snapshot()
    [(first, last)] = await covered(c.canonical(), "levels")
    found = []
    async for batch in snapshot.read_batches(first, last, ["levels"]):
        found += [(r["key"], r["what"]) for r in batch.rows.to_pylist()]
    return found


@pytest.mark.parametrize(
    "change",
    [
        {"where": (("what", "SEA"),)},
        {"where": ()},
        {"partition": "other"},
        {"fingerprint": ("what",)},
        {"identity": ("raw",)},
        {"follows": ("raw", "raw", 1)},
    ],
    ids=lambda change: "-".join(map(str, *change.items())),
)
def test_a_channel_does_not_go_on_with_another_definition(tmp_path, change):
    async def scenario(c):
        await publish_levels(c)
        async with c.writer(LEVELS) as owner:
            version = (await c.canonical()._snapshot()).version
            with pytest.raises(ConfigurationError, match=f"'levels'.*{next(iter(change))}"):
                await c.writer(replace(LEVELS, **change)).open()
            assert (await c.canonical()._snapshot()).version == version
            assert await levels(c) == [(50, "AIR"), (100, "AIR")]
            # Whoever has the dataset keeps it.
            await owner.advance()
        assert await levels(c) == [(50, "AIR"), (100, "AIR"), (120, "AIR")]

    with_captures(tmp_path, scenario)


def test_a_channel_goes_on_with_the_same_definition(tmp_path):
    """How a switch is proven says nothing about the rows, so that can be another way."""

    async def scenario(c):
        await publish_levels(c)
        same = replace(LEVELS, min_rows=3, look_back=10, hold_limit=1.0, fingerprint=("what", "t"))
        async with c.writer(same) as writer:
            await writer.advance()
        assert await levels(c) == [(50, "AIR"), (100, "AIR"), (120, "AIR")]

    with_captures(tmp_path, scenario)


def test_a_channel_does_not_go_on_with_another_dataset_as_its_capture(tmp_path):
    async def scenario(c):
        await publish_levels(c)
        for name in ("old", "new"):  # Only the first one has given something.
            swapped = {**c.datasets, name: live_dataset(tmp_path, Capture.with_wire(), id="next")}
            writer = CanonicalWriter(c.canonical(), swapped, [LEVELS], begin_with="old")
            if name == "old":
                with pytest.raises(ConfigurationError, match="'levels'.*captures"):
                    await writer.open()
                continue
            async with writer:
                await writer.advance()
        assert await levels(c) == [(50, "AIR"), (100, "AIR"), (120, "AIR")]
        c.workers["new"].wire.send(spoken(200, "AIR"), progress(300))
        await until(lambda: published_through(c.datasets["new"], 300))
        async with c.writer(LEVELS) as writer:
            await writer.fail_over("levels", "new")
            await writer.advance()
        swapped = {**c.datasets, "new": live_dataset(tmp_path, Capture.with_wire(), id="next")}
        with pytest.raises(ConfigurationError, match="'levels'.*captures"):
            await CanonicalWriter(c.canonical(), swapped, [LEVELS], begin_with="old").open()

    with_captures(tmp_path, scenario)


def test_a_channel_does_not_go_on_with_the_same_capture_from_another_store(tmp_path):
    """The same source with the same parameters is the same stream in every store."""

    async def scenario(c):
        await publish_levels(c)
        (tmp_path / "other").mkdir()
        other = StorageConfig.local(str(tmp_path / "other"))
        wire = c.workers["old"].wire
        again = live_dataset(tmp_path, Capture.with_wire(), id="old", storage=other)
        assert again.stream_id == c.datasets["old"].stream_id
        lease = await again.start_live()
        async with c.writer(LEVELS) as owner:
            version = (await c.canonical()._snapshot()).version
            swapped = {**c.datasets, "old": again}
            with pytest.raises(ConfigurationError, match="'levels'.*captures"):
                await CanonicalWriter(c.canonical(), swapped, [LEVELS], begin_with="old").open()
            assert (await c.canonical()._snapshot()).version == version
            await owner.advance()  # Nobody has taken the dataset from its owner.
        await again.stop_live(lease)
        # Another way to write the same place is the same place.
        same = StorageConfig.local(str(tmp_path / "other" / ".." / "data"))
        renamed = live_dataset(tmp_path, Capture.with_wire(wire), id="old", storage=same)
        swapped = {**c.datasets, "old": renamed}
        async with CanonicalWriter(c.canonical(), swapped, [LEVELS], begin_with="old") as writer:
            await writer.advance()
        assert await levels(c) == [(50, "AIR"), (100, "AIR"), (120, "AIR")]

    with_captures(tmp_path, scenario)


@pytest.mark.parametrize("where", ["another stream", "another store"])
def test_the_first_step_of_a_channel_can_be_to_leave_its_capture(tmp_path, where):
    """Both captures have given rows in one version, and only the next one goes on."""

    async def scenario(c):
        await c.receive("old", (100, "a"), (110, "b"), through=115)
        await c.receive("new", (101, "a"), (111, "b"), (150, "d"), through=155)
        async with c.writer() as writer:
            await writer.fail_over("air", "new")
            assert [segment.number for segment in writer._states["air"].segments] == [2]
            version = (await c.canonical()._snapshot()).version
            (tmp_path / "other").mkdir()
            place = {"id": "next"}
            if where == "another store":
                place = {"id": "old", "storage": StorageConfig.local(str(tmp_path / "other"))}
            swapped = {**c.datasets, "old": live_dataset(tmp_path, Capture.with_wire(), **place)}
            with pytest.raises(ConfigurationError, match="'air'.*captures"):
                await CanonicalWriter(c.canonical(), swapped, [CHANNEL], begin_with="old").open()
            assert (await c.canonical()._snapshot()).version == version
            await writer.advance()
        async with c.writer() as writer:
            await writer.advance()
        assert [what for _, what, _ in await c.read()] == list("abd")

    with_captures(tmp_path, scenario)


def test_a_channel_of_an_earlier_release_gets_its_definition(tmp_path):
    """Nothing says what it was, so the first one to go on with it does."""

    async def scenario(c):
        await publish_levels(c)
        async with c.writer(LEVELS) as writer:
            await put(writer._publisher, {"canonical/channel/levels": None})
        async with c.writer(LEVELS) as writer:
            await writer.advance()
        assert await levels(c) == [(50, "AIR"), (100, "AIR"), (120, "AIR")]
        with pytest.raises(ConfigurationError, match="SEA"):
            await c.writer(replace(LEVELS, where=(("what", "SEA"),))).open()

    with_captures(tmp_path, scenario)


def test_a_definition_names_the_storage_of_its_captures_as_it_always_did(tmp_path):
    """Another text for the same storage would refuse the tables that are there."""

    async def scenario(c):
        await publish_levels(c)
        async with c.writer(LEVELS) as writer:
            await writer.advance()
        facts = (await c.canonical()._snapshot()).facts
        captures = json.loads(facts["canonical/channel/levels"])["captures"]
        endpoint = f"http://127.0.0.1:{server.server_port}"
        assert captures["old"]["storage"] == f"s3://bucket@{endpoint}/ as default"

    with S3Server() as server:
        with_captures(tmp_path, scenario, captured=server.storage(tmp_path / "cache"))


# Late rows of a capture that was left


async def late_keys(c):
    """The keys of the late rows that the canonical dataset tells of, by capture."""
    found = {}
    for name, text in sorted((await c.canonical()._snapshot()).facts.items()):
        if name.startswith("canonical/late/"):
            found.setdefault(name.split("/")[3], []).extend(map(tuple, json.loads(text)))
    return found


async def add_late(c, name, *late):
    dataset = c.datasets[name]
    version = (await dataset._snapshot()).version
    for number, key in enumerate(late, 1):
        c.workers[name].wire.send(spoken(key, "x"))
        await until(lambda n=number: has_version(dataset, version + n))


async def both_begin(c):
    for name in ("old", "new"):
        await goes_through(c, name, 1)


async def goes_through(c, name, key):
    """A capture has a row there, and everything up to this key."""
    c.workers[name].wire.send(spoken(key, "y"), progress(key))
    await until(lambda: published_through(c.datasets[name], key))


@pytest.mark.parametrize("is_reopened", [False, True])
def test_the_late_rows_of_a_capture_that_was_left_are_told(tmp_path, is_reopened):
    async def scenario(c):
        await both_begin(c)
        await goes_through(c, "old", 100)
        async with c.writer() as writer:
            await writer.advance()
            await goes_through(c, "new", 200)
            await writer.fail_over("air", "new")
            await writer.advance()
            assert [segment.number for segment in writer._states["air"].segments] == [2]
            await goes_through(c, "old", 200)
            if not is_reopened:
                await add_late(c, "old", 40, 150)
                await writer.advance()
        if is_reopened:  # The next writer goes on from what is stored.
            await add_late(c, "old", 40, 150)
        async with c.writer() as writer:
            await writer.advance()
            assert await late_keys(c) == {"old": [(40, 40)]}
            version = (await c.canonical()._snapshot()).version
            await writer.advance()  # It is told once.
            assert (await c.canonical()._snapshot()).version == version
            # The one in use has its own keys, and nothing before them.
            await add_late(c, "new", 50, 160)
            await goes_through(c, "new", 300)
            await writer.advance()
            assert await late_keys(c) == {"new": [(160, 160)], "old": [(40, 40)]}
            assert await covered(c.canonical(), "air") == [(1, 300)]

    with_captures(tmp_path, scenario)


def test_the_late_rows_of_a_capture_that_came_back_are_of_both_its_parts(tmp_path):
    async def scenario(c):
        await both_begin(c)
        await goes_through(c, "old", 100)
        async with c.writer() as writer:
            await writer.advance()
            for name, key in (("new", 200), ("old", 300)):
                await goes_through(c, name, key)
                await writer.fail_over("air", name)
                await writer.advance()
            await add_late(c, "old", 40, 150, 250)
            await add_late(c, "new", 50, 160, 260)
            await writer.advance()
            assert await late_keys(c) == {"new": [(160, 160)], "old": [(40, 40), (250, 250)]}

    with_captures(tmp_path, scenario)


def test_the_late_rows_of_a_capture_that_cannot_be_read_are_told_later(tmp_path):
    async def scenario(c):
        await both_begin(c)
        await goes_through(c, "old", 100)
        async with c.writer() as writer:
            await writer.advance()
            await goes_through(c, "new", 200)
            await writer.fail_over("air", "new")
            await writer.advance()
        await add_late(c, "old", 40)
        await goes_through(c, "new", 300)
        without = {"new": c.datasets["new"]}
        async with CanonicalWriter(c.canonical(), without, [CHANNEL], begin_with="new") as writer:
            await writer.advance()
        assert await covered(c.canonical(), "air") == [(1, 300)]
        assert await late_keys(c) == {}
        async with c.writer() as writer:
            await writer.advance()
        assert await late_keys(c) == {"old": [(40, 40)]}

    with_captures(tmp_path, scenario)


class Interrupted(CanonicalWriter):
    """Something happens after a cut was chosen and before it is published."""

    meanwhile = None

    async def _change(self, *args, **options):
        if self.meanwhile is not None:
            happens, self.meanwhile = self.meanwhile, None
            await happens()
        await super()._change(*args, **options)


@pytest.mark.parametrize("step", ["fail_over", "commit_at"])
def test_a_late_row_between_the_choice_of_a_cut_and_its_publication_is_told(tmp_path, step):
    """The capture that is left gets it for a key that it has called complete already, and
    nobody reads that part of it again."""
    late = 95 if step == "fail_over" else 75  # Behind its last row, or before the cut.

    async def scenario(c):
        for name in ("old", "new"):
            c.workers[name].wire.send(spoken(40, "a"), spoken(50, "b"), progress(50))
            await until(lambda name=name: published_through(c.datasets[name], 50))
        async with Interrupted(c.canonical(), c.datasets, [CHANNEL], begin_with="old") as writer:
            await writer.advance()
            if step == "commit_at":
                await writer.hold("air", "new")
            for name, key in (("old", 100), ("new", 200)):
                records = [spoken(80, "c"), spoken(90, "d")]
                if name == "new" and step == "fail_over":
                    records.append(spoken(150, "e"))
                c.workers[name].wire.send(*records, progress(key))
                await until(lambda name=name, key=key: published_through(c.datasets[name], key))
            writer.meanwhile = lambda: add_late(c, "old", late)
            if step == "fail_over":
                await writer.fail_over("air", "new")
            else:
                await writer.commit_at("air", Cursor(80, 0), Cursor(80, 0))
            assert writer.meanwhile is None
            await goes_through(c, "new", 300)
            await writer.advance()
        async with c.writer() as writer:
            await writer.advance()
        keys = [key for key, *_ in await c.read()]
        assert keys == [40, 50, 80, 90, *([150] if step == "fail_over" else []), 300]
        assert await covered(c.canonical(), "air") == [(40, 300)]
        assert await late_keys(c) == {"old": [(late, late)]}

    with_captures(tmp_path, scenario)


def test_who_has_lost_the_role_appends_nothing(tmp_path):
    """Also not the change with which a writer finds out what is stored."""

    async def scenario(c):
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), through=115)
        async with c.writer() as writer:
            await writer.advance()
            taken = json.dumps({"epoch": 2, "holder": uuid.uuid4().hex})
            await put(writer._publisher, {"role/canonical": taken})
            before = (await writer._publisher.refresh()).version
            for name in ("old", "new"):
                await c.receive(name, (120, "c"), through=135)
            for _ in range(2):
                with pytest.raises(FencedError) as caught:
                    await writer.advance()
                assert (caught.value.role, caught.value.epoch) == ("canonical", 1)
            assert (await writer._publisher.refresh()).version == before
            assert [what for _, what, _ in await c.read()] == list("ab")

    with_captures(tmp_path, scenario)


def test_a_writer_does_not_go_on_from_a_state_that_was_changed(tmp_path):
    """Not even if it still has the role. It takes what is stored and goes on from there."""

    async def scenario(c):
        for name in ("old", "new"):
            await c.receive(name, (100, "a"), (110, "b"), through=115)
        async with c.writer() as writer:
            await writer.advance()
            name = "canonical/state/air"
            stored = (await writer._publisher.snapshot()).facts[name]
            changed = json.dumps({**json.loads(stored), "least": 7})
            await put(writer._publisher, {name: changed})
            for name_of in ("old", "new"):
                await c.receive(name_of, (120, "c"), through=135)
            with pytest.raises(FactChangedError) as caught:
                await writer.advance()
            assert (caught.value.name, caught.value.expected) == (name, stored)
            assert caught.value.found == changed
            assert (await writer._publisher.refresh()).facts["role/canonical"]
            assert [what for _, what, _ in await c.read()] == list("ab")
            assert writer._states["air"].to_fact() == changed
            await writer.advance()
            assert [what for _, what, _ in await c.read()] == list("abc")

    with_captures(tmp_path, scenario)
