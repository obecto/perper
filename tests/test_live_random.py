"""Random captures of the same source, one after the other, that lose partitions to each
other and crash. Whatever happens, what is missing is declared, and nothing else is."""

import asyncio
import json
import os
import random
import shutil
import subprocess
import sys
import traceback
from collections import defaultdict
from pathlib import Path

import pytest
from live_support import (
    LiveOnly,
    covered,
    live_dataset,
    progress,
    row,
    shards,
    stored,
    until,
)

from perper import LocalBackend
from perper.errors import FencedError
from perper.live import LiveConfig, LiveRows
from perper.live.journal import Journal
from perper.live.link import LinkLost

LAYOUTS = (
    {"a": ["x"]},
    {"a": ["x", "y"]},
    {"a": ["x"], "b": ["x"]},
    {"a": ["x", "y"], "b": ["x", "y"]},
    {"a": ["x", "y"], "b": ["x"]},
)
#: The records of the shard with the index 1 begin here in the column ``seq``.
APART = 1_000_000


def make_plan(seed):
    """What the source has, and what each of several captures gets of it. Two journals
    take turns. Every connection begins somewhere behind the one before it with the same
    journal, and goes on without leaving anything out."""
    chance = random.Random(seed)
    layout = chance.choice(LAYOUTS)
    source = {
        shard: {p: [k for k in range(1, 1000) if chance.random() < 0.12] for p in partitions}
        for shard, partitions in layout.items()
    }
    at = {journal: dict.fromkeys(layout, 0) for journal in ("own", "other")}
    captures = []

    def advance(journal, shard, to, is_closing):
        found = sorted((k, p) for p, keys in source[shard].items() for k in keys)
        steps = [("row", shard, p, k) for k, p in found if at[journal][shard] < k <= to]
        at[journal][shard] = to
        return [*steps, ("progress", shard, to)] if is_closing or not steps else steps

    for number in range(chance.randint(2, 5)):
        journal = "own" if number == 0 or chance.random() < 0.6 else "other"
        steps = []
        for shard in layout:
            at[journal][shard] += chance.choice([0, 0, chance.randint(1, 15)])
        for _ in range(chance.randint(1, 7)):
            what, shard = chance.random(), chance.choice([*layout])
            if what < 0.55:
                to = at[journal][shard] + chance.randint(1, 25)
                steps += advance(journal, shard, to, chance.random() < 0.6)
            elif what < 0.6:
                first = at[journal][shard] + 1
                at[journal][shard] += chance.randint(1, 8)
                steps.append(("gap", shard, first, at[journal][shard]))
            elif what < 0.8:
                steps.append(("lose", chance.choice(["x", *layout["a"]])))
            else:
                steps.append(("publish",))
        # Right before or after something is written, at the end, or not at all.
        crash = chance.choice([None, None, chance.randint(1, 30), chance.randint(1, 60), 0])
        captures.append((journal, steps, crash))
    last = [*{journal: 0 for journal, *_ in captures}]
    chance.shuffle(last)
    for journal in last:
        end = max(at[journal].values()) + chance.randint(1, 20)
        steps = [step for shard in layout for step in advance(journal, shard, end, True)]
        captures.append((journal, [*steps, ("publish",)], None))
    return layout, source, captures


class Crash:
    """Ends the process before or after something is written, or never."""

    def __init__(self, moment):
        self._left = moment

    def __call__(self):
        if self._left:
            self._left -= 1
            if not self._left:
                os._exit(7)


class Watched:
    """A publisher that somebody can come before, or a crash."""

    def __init__(self, publisher, crash):
        self._publisher, self._crash = publisher, crash
        self.competitors = []

    def __getattr__(self, name):
        found = getattr(self._publisher, name)
        if name not in ("claim", "publish", "publish_revision"):
            return found

        async def call(*args, **options):
            if name != "claim":
                while self.competitors:
                    await self.competitors.pop(0)(self._publisher)
            self._crash()
            result = await found(*args, **options)
            self._crash()
            return result

        return call


def crash_in_journal(crash):
    for name in ("append", "note", "_begin"):

        def stopped(self, *args, write=getattr(Journal, name)):
            crash()
            write(self, *args)
            crash()

        setattr(Journal, name, stopped)


def open_dataset(path, layout, journal):
    worker = LiveOnly.with_wire(live_shards=shards(**layout))
    config = LiveConfig(str(path / journal), linger=0.05, retry_delay=0.05)
    backend = LocalBackend(live=config)
    return worker.wire, live_dataset(path, worker, backend=backend, latency=3600)


async def take_over(publisher, partition):
    snapshot = await publisher.refresh()
    name = f"role/live%2F{partition}"
    held = {**json.loads(snapshot.facts[name]), "holder": "0" * 32}
    held["epoch"] += 1
    await publisher.publish([], {name: json.dumps(held)}, expected={name: snapshot.facts[name]})


async def capture(path, layout, journal, steps, moment, tell):
    """One process. It tells what is certain: how far each shard is after every step, and
    who has lost a partition."""
    wire, dataset = open_dataset(path, layout, journal)
    tell("covered", {p: await covered(dataset, p) for p in layout["a"]})
    tell("gaps", await declared(dataset))
    crash = Crash(moment)
    crash_in_journal(crash)
    lease = await dataset.start_live()
    [current] = dataset._backend._runs.values()
    current._publisher = watched = Watched(current._publisher, crash)
    hub = current._live
    is_over = asyncio.ensure_future(hub._closed.wait())
    await hub._ready.wait()

    for number, (kind, *step) in enumerate(steps):
        if kind == "lose":

            async def lose(publisher, partition=step[0]):
                await take_over(publisher, partition)
                tell("lost", partition)

            if hub._lanes[step[0]].lost is None:
                watched.competitors.append(lose)
        elif kind == "publish":
            doing = asyncio.ensure_future(hub._publish_now())
            await asyncio.wait([doing, is_over], return_when=asyncio.FIRST_COMPLETED)
            doing.cancel()
        else:
            shard, *step = step
            applied = hub._applied
            if kind == "row":
                partition, key = step
                seq = key + APART * (shard == "b")
                wire.send(LiveRows(partition, row(key, seq)), shard=shard)
            elif kind == "progress":
                wire.send(progress(*step), shard=shard)
            else:
                wire.send(lambda context, keys=step: context.report_gap(*keys), shard=shard)
            await until(lambda n=applied: hub._applied > n or is_over.done())
        if is_over.done():
            break
        lost = [p for p, lane in hub._lanes.items() if lane.lost is not None]
        tell("done", number, {name: s.done.closed for name, s in hub._shards.items()}, lost)
    if moment == 0:
        os._exit(7)
    await dataset.stop_live(lease)
    await is_over
    if hub._failure is not None and not isinstance(hub._failure, FencedError | LinkLost):
        raise hub._failure
    await dataset.close()


async def declared(dataset):
    gaps = await dataset.declared_gaps()
    return [(gap.partition, gap.shard, gap.from_key, gap.to_key) for gap in gaps]


async def look(path, layout, tell):
    _, dataset = open_dataset(path, layout, "own")
    found = {}
    for partition in layout["a"]:
        parts = await covered(dataset, partition)
        rows = [r for part in parts for r in await stored(dataset, *part, [partition])]
        found[partition] = parts, [seq for _, seq, _ in rows]
    tell("covered", {partition: parts for partition, (parts, _) in found.items()})
    tell("stored", {partition: rows for partition, (_, rows) in found.items()})
    tell("gaps", await declared(dataset))
    await dataset.close()


def in_process(path, main, *args):
    """Runs it in a copy of this process. Returns what it told."""
    told = path / "told"
    told.write_bytes(b"")
    child = os.fork()
    if not child:
        try:
            with open(told, "ab", buffering=0) as file:

                def tell(*what):
                    file.write(json.dumps(what).encode() + b"\n")

                asyncio.run(asyncio.wait_for(main(path, *args, tell), 60))
            os._exit(0)
        except BaseException:
            traceback.print_exc()
            os._exit(1)
    _, status = os.waitpid(child, 0)
    if os.waitstatus_to_exitcode(status) not in (0, 7):
        raise RuntimeError("the capture has failed")
    return [json.loads(line) for line in told.read_text().splitlines()]


def keys_in(parts):
    return {key for low, high in parts for key in range(low, high + 1)}


def run_plan(path, layout, source, captures):
    """Returns what is wrong in the end."""
    pairs = [(shard, p) for shard, partitions in layout.items() for p in partitions]
    # What each journal has of the source: the keys that were captured without a break,
    # and the records that were taken. Whoever loses a partition loses what is not
    # published of it.
    seen = {journal: defaultdict(set) for journal in ("own", "other")}
    taken = {journal: defaultdict(set) for journal in ("own", "other")}
    # The same of what is published. A gap can be told apart from its keys: for published
    # ones a source can still say that it has not given their records, and the table can
    # have a gap before somebody else gets its keys.
    known, kept, said = defaultdict(set), defaultdict(set), defaultdict(set)
    before, lost = {p: set() for p in layout["a"]}, set()

    for index, (journal, steps, moment) in enumerate([*captures, (None, [], None)]):
        if journal is None:
            told = in_process(path, look, layout)
        else:
            told = in_process(path, capture, layout, journal, steps, moment)
        now = {partition: keys_in(parts) for partition, parts in told[0][1].items()}
        for shard, partition in pairs if index else ():
            pair, last = (shard, partition), captures[index - 1][0]
            new = now[partition] - before[partition]
            known[pair] |= new & seen[last][pair]
            kept[pair] |= new & taken[last][pair]
            if partition in lost:
                seen[last][pair].clear()
                taken[last][pair].clear()
        if journal is None:
            break
        before, lost, begun, reported = now, set(), {}, defaultdict(set)
        for partition, shard, first, last in told[1][1]:
            said[shard, partition] |= {*range(first, last + 1)} - now[partition]
        for kind, *what in told[2:]:
            if kind == "lost":
                lost.add(what[0])
                continue
            number, closed, gone = what
            step, shard, *keys = steps[number] if len(steps[number]) > 2 else (None, None)
            if step == "row":
                partition, key = keys
                if key <= max(before[partition], default=0):
                    continue  # It is a late one, with which no connection begins.
                begun.setdefault(shard, key)
                if partition not in lost:
                    taken[journal][shard, partition].add(key)
            elif step == "progress":
                begun.setdefault(shard, keys[0] + 1)
            elif step == "gap":  # It says nothing of the keys around it.
                gap = {*range(keys[0], keys[1] + 1)}
                reported[shard] |= gap
                for partition in layout[shard]:
                    late = {key for key in gap if key <= max(before[partition], default=0)}
                    said[shard, partition] |= late
            for pair in pairs:
                if pair[0] in begun and pair[1] not in {*lost, *gone}:
                    keys = {*range(begun[pair[0]], (closed[pair[0]] or 0) + 1)}
                    seen[journal][pair] |= keys - reported[pair[0]]

    rows = {p: {*found} for p, found in told[1][1].items()}
    declared = defaultdict(set)
    for partition, shard, first, last in told[2][1]:
        declared[shard, partition] |= {*range(first, last + 1)}
    wrong, given = [], [kept, *taken.values()]
    for shard, partition in pairs:
        pair, apart = (shard, partition), APART * (shard == "b")
        there = {seq - apart for seq in rows[partition] if (seq > APART) == bool(apart)}
        absent = {*source[shard][partition]} - there - declared[pair]
        for what, keys in (
            ("missing in silence", absent & now[partition]),
            ("taken and left out", absent & set().union(*(each[pair] for each in given))),
            ("declared, but not missing", declared[pair] & known[pair] - said[pair]),
            ("declared, but not covered", declared[pair] - now[partition] - said[pair]),
        ):
            if keys:
                wrong.append(f"{shard}/{partition}: {what}: {sorted(keys)}")
    return wrong


def main(path, first, count):
    for seed in range(int(first), int(first) + int(count)):
        place = Path(path) / str(seed)
        place.mkdir()
        layout, source, captures = make_plan(seed)
        try:
            wrong = run_plan(place, layout, source, captures)
        except RuntimeError as error:
            wrong = [str(error)]
        if wrong:
            print(f"seed {seed}: {layout}")
            for journal, steps, moment in captures:
                print(f"  {journal} until {moment}: {steps}")
            print(*(f"  {each}" for each in wrong), sep="\n", flush=True)
        shutil.rmtree(place)


@pytest.mark.parametrize("first", range(0, 120, 20))
def test_what_is_missing_is_declared_and_nothing_else(tmp_path, first):
    """Each capture is a process of its own. They are copies of one that has not computed
    anything, so no other thread of it has a lock, as one of this process may have."""
    done = subprocess.run(
        [sys.executable, __file__, str(tmp_path), str(first), "20"],
        cwd=Path(__file__).parent,
        env={**os.environ, "OPENBLAS_NUM_THREADS": "1"},
        capture_output=True,
        text=True,
        timeout=300,
    )
    assert (done.returncode, done.stdout) == (0, ""), done.stdout + done.stderr


if __name__ == "__main__":
    main(*sys.argv[1:])
