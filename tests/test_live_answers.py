"""A publication whose answer is lost: the table says whether it was made, and it is repeated
before anything else of its keys is published."""

import asyncio
import os
import pathlib
import sys
from collections import deque
from dataclasses import replace

import pyarrow as pa
import pytest
from live_support import (
    LiveOnly,
    WithHistory,
    leave,
    listen,
    live_dataset,
    outage,
    progress,
    reconnect,
    row,
    shards,
    stored,
    until,
)
from support import run
from test_live import crash, published_through
from test_live_links import hub_of
from test_live_roles import give, run_of

from perper.errors import ConflictingContentError, StorageError


class Silent:
    """The publisher of a run, whose next publications get no answer. ``outcomes`` says of
    each whether it is made. ``meanwhile`` happens before the first one of them fails."""

    def __init__(self, current, outcomes, meanwhile=None, name="publish"):
        self._publisher, self._name = current._publisher, name
        self.outcomes, self._meanwhile = [*outcomes], meanwhile
        current._publisher = self

    def __getattr__(self, name):
        found = getattr(self._publisher, name)
        if name != self._name:
            return found

        async def call(*args, **options):
            if not self.outcomes:
                return await found(*args, **options)
            if self.outcomes.pop(0):
                await found(*args, **options)
            if self._meanwhile is not None:
                meanwhile, self._meanwhile = self._meanwhile, None
                await meanwhile()
            raise StorageError("there was no answer")

        return call


async def begin(tmp_path, source=LiveOnly, **options):
    """A capture that has published the keys up to 10."""
    worker = source.with_wire() if source is LiveOnly else source.with_wire(history={})
    dataset = live_dataset(tmp_path, worker, **options)
    listener = await listen(dataset)
    worker.wire.send(row(5), progress(10))
    await until(lambda: published_through(dataset, 10))
    return dataset, listener, worker.wire, hub_of(dataset)


def hears(hub, wire, *steps):
    """Has the source give something, and waits until the capture has taken it."""

    async def hear():
        taken = hub._applied
        wire.send(*steps)
        await until(lambda: hub._applied >= taken + len(steps))

    return hear


async def goes_on(hub, through, partition="default"):
    """Waits for a publication, and raises what has ended the capture instead."""
    lane = hub._lanes[partition]
    await until(lambda: hub._failure or lane.published == through and not hub._late)
    if hub._failure is not None:
        raise hub._failure


async def seqs(dataset, through):
    return [seq for _, seq, _ in await stored(dataset, 5, through)]


MORE = {
    "nothing": ([], 20),
    "a later row": ([row(25)], 24),
    "later keys are complete": ([progress(25)], 25),
    "a later row and its key": ([row(25), progress(30)], 30),
    "a late row": ([row(15)], 20),
}


def other(tmp_path):
    """The inputs of a source that computes its live records from another dataset."""
    return {"src": live_dataset(tmp_path, WithHistory.with_wire(history={}), id="src")}


OUTCOMES = [[True], [False], [True, True], [False, True]]


@pytest.mark.parametrize("inputs", [None, other], ids=["no inputs", "inputs"])
@pytest.mark.parametrize("outcomes", OUTCOMES, ids=str)
@pytest.mark.parametrize("source", [LiveOnly, WithHistory])
@pytest.mark.parametrize("more", MORE)
def test_a_capture_goes_on_after_a_lost_answer(tmp_path, more, source, outcomes, inputs):
    """Whatever it hears before it can publish the same keys again."""
    steps, through = MORE[more]

    async def main():
        given = inputs and inputs(tmp_path)
        dataset, listener, wire, hub = await begin(tmp_path, source, inputs=given)
        silent = Silent(run_of(dataset), outcomes, hears(hub, wire, *steps))
        wire.send(row(12), progress(20))
        await until(lambda: not silent.outcomes)
        await goes_on(hub, through)
        wire.send(row(40), progress(50))
        await goes_on(hub, 50)
        more_seqs = [15] if more == "a late row" else [25] if "row" in more else []
        assert sorted(await seqs(dataset, 50)) == sorted([5, 12, *more_seqs, 40])
        await leave(listener)
        await dataset.close()

    run(main())


@pytest.mark.parametrize("outcomes", OUTCOMES, ids=str)
@pytest.mark.parametrize(
    "more, seqs", [(give("x", 25), [25]), (reconnect(), [])], ids=["a row", "a break"]
)
def test_a_shard_that_is_ahead_does_not_change_what_was_published(tmp_path, more, seqs, outcomes):
    """No key of the partition is complete until the other shard has got there too."""

    async def main():
        worker = LiveOnly.with_wire(live_shards=shards(a=["x"], b=["x"]))
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        hub, wire = hub_of(dataset), worker.wire
        wire.send(give("x", 5), progress(10), shard="a")
        wire.send(progress(10), shard="b")
        await until(lambda: published_through(dataset, 10, "x"))

        async def hear():
            shard = hub._shards["a"]
            before = shard.epoch, shard.sequence
            wire.send(more, shard="a")
            await until(lambda: (shard.epoch, shard.sequence) != before)

        silent = Silent(run_of(dataset), outcomes, hear)
        wire.send(give("x", 12), progress(20), shard="a")
        wire.send(progress(20), shard="b")
        await until(lambda: not silent.outcomes)
        await goes_on(hub, 20, "x")
        wire.send(give("x", 40), progress(50), shard="a")
        wire.send(progress(50), shard="b")
        await goes_on(hub, 50, "x")
        found = [seq for _, seq, _ in await stored(dataset, 5, 50, ["x"])]
        assert found == [5, 12, *seqs, 40]
        await leave(listener)
        await dataset.close()

    run(main())


@pytest.mark.parametrize("identity", [(), ("seq",)])
def test_a_late_row_without_an_answer_is_added_once(tmp_path, identity):
    """After the answer for its keys, the one for the row itself is lost. With an identity
    the table says that the row is there. Without one it is added again at the same position."""

    async def main():
        worker = LiveOnly.with_wire(identity=identity)
        dataset = live_dataset(tmp_path, worker)
        listener = await listen(dataset)
        worker.wire.send(row(5), progress(10))
        await until(lambda: published_through(dataset, 10))
        hub = hub_of(dataset)
        outcomes = [True] if identity else [True, True]
        late = Silent(run_of(dataset), outcomes, name="publish_revision")
        Silent(run_of(dataset), [True], hears(hub, worker.wire, row(15)))
        worker.wire.send(row(12), progress(20))
        await until(lambda: hub._failure or not late.outcomes)
        await goes_on(hub, 20)
        assert sorted(await seqs(dataset, 20)) == [5, 12, 15]
        await leave(listener)
        await dataset.close()

    run(main())


CRASH = """
from test_live_answers import *

run(crash_after_a_lost_answer(pathlib.Path(sys.argv[1]), *sys.argv[2:]))
"""


async def crash_after_a_lost_answer(tmp_path, when, *has_inputs):
    dataset, _, wire, hub = await begin(tmp_path, inputs=has_inputs and other(tmp_path))
    hear = hears(hub, wire, row(15))

    async def hear_and_end():
        await hear()
        if when.startswith("it was"):  # Nobody knows that yet.
            os._exit(7)

    revise = hub._desk.revise

    async def end(*args):
        if when == "after the row is added":
            await revise(*args)
        os._exit(7)

    hub._desk.revise = end
    Silent(run_of(dataset), [when != "it was not made"], hear_and_end)
    wire.send(row(12), progress(20))
    await goes_on(hub, 20)


@pytest.mark.parametrize("has_inputs", [[], ["inputs"]], ids=["no inputs", "inputs"])
@pytest.mark.parametrize(
    "when",
    ["it was made", "it was not made", "before the row is added", "after the row is added"],
)
def test_a_late_row_is_there_once_after_a_lost_answer_and_a_crash(tmp_path, when, has_inputs):
    """What the table has the next capture does not publish again. Anything else it publishes as
    its own."""
    crash(CRASH, tmp_path, when, *has_inputs)

    async def main():
        worker = LiveOnly.with_wire()
        dataset = live_dataset(tmp_path, worker, inputs=has_inputs and other(tmp_path))
        listener = await listen(dataset)
        worker.wire.send(row(40), progress(50))
        await until(lambda: published_through(dataset, 50))
        await goes_on(hub_of(dataset), 50)
        assert sorted(await seqs(dataset, 50)) == [5, 12, 15, 40]
        await leave(listener)
        await dataset.close()

    run(main())


@pytest.mark.parametrize("is_made", [True, False])
def test_nothing_is_taken_for_published_while_the_storage_is_away(tmp_path, is_made):
    async def main():
        dataset, listener, wire, hub = await begin(tmp_path)
        lane, away = hub._lanes["default"], outage(tmp_path / "data")
        hear = hears(hub, wire, row(15))

        async def lose_the_storage():
            await hear()
            away.__enter__()

        Silent(run_of(dataset), [is_made], lose_the_storage)
        wire.send(row(12), progress(20))
        await until(lambda: hub.counts["publication_failures"] >= 4)
        waiting = [int(key) for e in [*lane.held, *hub._late] for key in e.rows.column("key")]
        assert (lane.published, waiting, hub._failure) == (10, [12, 15], None)
        away.__exit__(None, None, None)
        await goes_on(hub, 20)
        assert sorted(await seqs(dataset, 20)) == [5, 12, 15]
        await leave(listener)
        await dataset.close()

    run(main())


@pytest.mark.parametrize("differs", ["content", "position"])
def test_the_rows_say_whether_somebody_else_has_published_the_same(tmp_path, differs):
    """That the keys are there does not say that the publication was made. Equal rows do, from
    wherever they were read."""

    async def main():
        dataset, listener, wire, hub = await begin(tmp_path)
        current, lane = run_of(dataset), hub._lanes["default"]
        publisher, [shard] = current._publisher, lane.shards

        async def publish_another():
            held, sequence = lane.held, shard.sequence
            [entry] = held
            if differs == "content":
                other = entry.rows.set_column(
                    entry.rows.schema.get_field_index("x"), "x", pa.array(["other"])
                )
                lane.held = deque([replace(entry, rows=other)])
            else:
                shard.sequence = 99
            lane.pushed, lane.is_assigned = 10, False
            writer = hub._new_writer()
            await hub._write_lane(writer, lane, 20)
            await publisher.publish([await writer.flush()], {})
            lane.held, shard.sequence = held, sequence

        Silent(current, [False], publish_another)
        wire.send(row(12), progress(20))
        if differs == "position":
            await goes_on(hub, 20)
            assert await seqs(dataset, 20) == [5, 12]
            await leave(listener)
            return await dataset.close()
        with pytest.raises(ConflictingContentError):
            await goes_on(hub, 20)
        assert [x for _, _, x in await stored(dataset, 11, 20)] == ["other"]
        with pytest.raises(ConflictingContentError):
            await listener.task
        await listener.subscription.close()
        await dataset.close()

    run(main())
