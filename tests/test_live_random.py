"""Random captures of the same source, one after the other, that lose partitions to each
other and crash. Whatever happens, these rules hold for the gaps in the table:

1. No version has a gap for keys after those that it covers. Somebody else can still
   publish them with their records.
2. What a source reports as lost for keys that were published by then stays declared,
   whoever has published them.
3. Any other key that somebody has published with all of its records has no gap. One that
   is not needed may stay in two cases, in which the keys may have been published without it:
   the source had called them complete before it reported them as lost, or a journal with
   little room has noted several gaps in fewer words, with one such key for all of them.
4. A record that was captured, or whose key is covered, is there or is in a gap. It is
   there once if it has an identity, and otherwise not more often than it was given.

A gap for which neither the journal nor its note has room is known only to the process, until
its next capture has begun and the note has room. If the process ends or loses the partition
before that, nobody knows of the gap.

They are checked with what the source has and says, what each capture has published, and the
table. What a capture knows of itself does not count.
"""

import asyncio
import json
import os
import random
import shutil
import subprocess
import sys
import traceback
from collections import Counter, defaultdict
from functools import partial
from pathlib import Path

import pytest
from live_support import (
    LiveOnly,
    covered,
    leave_no_room,
    live_dataset,
    progress,
    row,
    shards,
    stored,
    until,
    watch,
)

from perper import LocalBackend
from perper.errors import ConflictingContentError, FencedError, StorageError
from perper.live import LiveConfig, LiveRows
from perper.live.hub import LiveHub
from perper.live.journal import Journal, JournalFull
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
#: There is never room for a record of the size of the journal.
ROOM = 1 << 18
#: Plans that were random once, without what they do not need. Few others find the same.
FOUND = {
    # Late records before the first key of the table are left out, and one more of them is
    # in the journal when the process ends.
    "left out before the table": (
        ({"a": ["x", "y"]}, ()),
        {"a": {"x": [11, 43, 69], "y": [35, 72]}},
        [
            ("own", [("row", "a", "x", 69), ("row", "a", "y", 72), ("lose", "y")], None),
            (
                "other",
                [
                    ("row", "a", "x", 11),
                    ("progress", "a", 11),
                    ("row", "a", "y", 35),
                    ("row", "a", "x", 43),
                ],
                None,
            ),
            ("other", [("progress", "a", 54)], None),
        ],
    ),
    "a hole after what was left out": (
        ({"a": ["x", "y"], "b": ["x"]}, ()),
        {"a": {"x": [8, 9], "y": [17]}, "b": {"x": []}},
        [
            ("own", [("progress", "a", 62)], None),
            ("other", [("row", "a", "x", 8), ("row", "a", "x", 9), ("row", "a", "y", 17)], None),
            ("other", [("progress", "b", 29)], None),
            ("own", [("progress", "b", 71)], None),
        ],
    ),
    # The keys of the gap are not in the table, which somebody else has begun after them.
    "a gap before the table": (
        ({"a": ["x"]}, ()),
        {"a": {"x": [10, 12, 41]}},
        [
            (
                "own",
                [("unanswered", False), ("row", "a", "x", 10), ("gap", "a", 12, 13)]
                + [("progress", "a", 15)],
                0,
            ),
            ("other", [("row", "a", "x", 41), ("progress", "a", 45), ("publish",)], None),
            ("own", [("progress", "a", 60), ("publish",)], None),
        ],
    ),
    # It did not say what it lacks before its first key, because there was no table yet.
    "begun before the table": (
        ({"a": ["x", "y"]}, ()),
        {"a": {"x": [], "y": [6, 15]}},
        [
            ("own", [("row", "a", "y", 15)], None),
            ("other", [("progress", "a", 4)], None),
            ("own", [("progress", "a", 29)], None),
        ],
    ),
    # Then the next publication is refused, and the journal begins a segment.
    "lost after no answer": (
        ({"a": ["x", "y"]}, ()),
        {"a": {"x": [1], "y": [1, *range(21, 41)]}},
        [
            (
                "own",
                [
                    ("row", "a", "x", 1),
                    ("row", "a", "y", 1),
                    ("progress", "a", 11),
                    ("publish",),
                    ("progress", "a", 20),
                    ("unanswered", True),
                    ("gap", "a", 13, 14),
                    ("lose", "x"),
                    ("publish",),
                    *(("row", "a", "y", key) for key in range(21, 41)),
                    ("publish",),
                ],
                None,
            ),
            ("own", [("progress", "a", 50), ("publish",)], None),
        ],
    ),
    # The journal has the gap as it was before, and the process all of it.
    "goes on without room": (
        ({"a": ["x", "y"], "b": ["x"]}, ()),
        {"a": {"x": [18], "y": [30]}, "b": {"x": []}},
        [
            (
                "own",
                [
                    ("progress", "a", 11),
                    ("progress", "b", 11),
                    ("publish",),
                    ("gap", "a", 13, 15),
                    ("row", "a", "y", 30),
                    ("progress", "a", 30),
                    ("publish",),
                ],
                None,
            ),
            (
                "own",
                [
                    ("progress", "a", 31),
                    ("no room", "a", 16, 20, False),
                    ("progress", "a", 50),
                    ("progress", "b", 50),
                    ("publish",),
                ],
                None,
            ),
        ],
    ),
    # The note has the longer gap from before the keys of the shorter one were published.
    "noted before others published": (
        ({"a": ["x"]}, ()),
        {"a": {"x": [10, 13, 40]}},
        [
            (
                "own",
                [("row", "a", "x", 10), ("progress", "a", 11), ("publish",)]
                + [("noted", "a", 13, 30)],
                0,
            ),
            (
                "other",
                [("row", "a", "x", 10), ("row", "a", "x", 13), ("progress", "a", 20)]
                + [("publish",)],
                None,
            ),
            ("own", [("no room", "a", 13, 14, False)], 0),
            ("own", [("progress", "a", 45), ("publish",)], None),
        ],
    ),
    # What is left of the second gap has another name once the first one is noted.
    "published in part while another is noted": (
        ({"a": ["x"], "b": ["x"]}, ()),
        {"a": {"x": [10, 65]}, "b": {"x": [10]}},
        [
            (
                "own",
                [
                    ("row", "a", "x", 10),
                    ("row", "b", "x", 10),
                    ("progress", "a", 71),
                    ("progress", "b", 49),
                    ("publish",),
                    ("no room", "a", 50, 55, True),
                    ("no room", "a", 57, 70, True),
                    ("progress", "b", 60),
                    ("room", True),
                    ("progress", "a", 71),
                ],
                None,
            ),
            ("own", [("progress", "a", 75), ("progress", "b", 75), ("publish",)], None),
        ],
    ),
}


def make_plan(seed):
    """What the source has, and what each of several captures gets of it. Two journals
    take turns. Every connection begins somewhere behind the one before it with the same
    journal, and goes on without leaving anything out that it does not report right after."""
    chance, more = random.Random(seed), random.Random(f"no room {seed}")
    fewer = random.Random(f"fewer keys {seed}")
    layout, identity = chance.choice(LAYOUTS), chance.choice([(), ("seq",)])
    source = {
        shard: {p: [k for k in range(1, 1000) if chance.random() < 0.12] for p in partitions}
        for shard, partitions in layout.items()
    }
    at = {journal: dict.fromkeys(layout, 0) for journal in ("own", "other")}
    last_gaps = {"own": {}, "other": {}}
    captures = []

    def advance(journal, shard, to, is_closing, without=()):
        found = sorted((k, p) for p, keys in source[shard].items() for k in keys)
        steps = [("row", shard, p, k) for k, p in found if at[journal][shard] < k <= to]
        steps = [step for step in steps if step[-1] not in without]
        if to > at[journal][shard] and (is_closing or not steps):
            steps.append(("progress", shard, to))
        at[journal][shard] = to
        return steps

    for number in range(chance.randint(2, 5)):
        journal = "own" if number == 0 or chance.random() < 0.6 else "other"
        steps, last_gap = [], last_gaps[journal]
        for shard in layout:
            at[journal][shard] += chance.choice([0, 0, chance.randint(1, 15)])
        for _ in range(chance.randint(1, 7)):
            what, shard = chance.random(), chance.choice([*layout])
            if what < 0.55:
                to = at[journal][shard] + chance.randint(1, 25)
                steps += advance(journal, shard, to, chance.random() < 0.6)
            elif what < 0.65:
                # It can also begin with keys that were called complete.
                first = max(1, at[journal][shard] + 1 - chance.choice([0, chance.randint(1, 15)]))
                at[journal][shard] = max(at[journal][shard], first + chance.randint(0, 7))
                steps.append(("gap", shard, first, at[journal][shard]))
                last_gap[shard] = at[journal][shard]
            elif what < 0.7:
                found = [(k, p) for p, keys in source[shard].items() for k in keys]
                key, partition = min(each for each in found if each[0] > at[journal][shard])
                steps += advance(journal, shard, key - 1, True)
                steps.append(("large", shard, partition, key))
                steps += [("row", shard, p, k) for k, p in found if k == key and p != partition]
                at[journal][shard] = key
            elif what < 0.85:
                steps.append(("lose", chance.choice(["x", *layout["a"]])))
            elif what < 0.93:
                steps.append(("publish",))
            else:
                steps.append(("unanswered", chance.random() < 0.5))
            if last_gap and more.random() < 0.4:
                # Most often a gap goes on, at least through the next record of each
                # partition. The source may have called its keys complete.
                shard = more.choice([*last_gap])
                first = max(1, last_gap[shard] + more.choice([1, 1, 1, more.randint(-3, 9)]))
                following = [min(k for k in keys if k >= first) for keys in source[shard].values()]
                last_gap[shard] = more.choice([first + more.randint(0, 7), max(following)])
                if more.random() < 0.7:
                    to = max(at[journal][shard], last_gap[shard]) + more.randint(1, 15)
                    keys = range(first, last_gap[shard] + 1)
                    steps += advance(journal, shard, to, True, without=keys)
                at[journal][shard] = max(at[journal][shard], last_gap[shard])
                others = [other for other in layout if at[journal][other] < at[journal][shard]]
                for other in others:  # They may still be behind the gap then.
                    if more.random() < 0.5:
                        to = more.randint(at[journal][other], at[journal][shard])
                        steps += [*advance(journal, other, to, True), ("publish",)]
                steps.append(("no room", shard, first, last_gap[shard], False))
                # Then the source says once more how far it is.
                steps.append(("progress", shard, at[journal][shard]))
                for other in others:
                    if more.random() < 0.5:
                        steps += advance(journal, other, at[journal][shard], True)
        # Right before or after something is written, at the end, or not at all.
        crash = chance.choice([None, None, chance.randint(1, 30), chance.randint(1, 60), 0])
        if any(what == "no room" for what, *_ in steps):
            crash = more.choice([None, more.randint(1, 60)])
        captures.append((journal, steps, crash))
        if fewer.random() < 0.15:
            captures += note_says_more(fewer, layout, at, advance)
        if fewer.random() < 0.3 and len(layout) == 2:
            captures.append(part_is_published(fewer, at, advance))
    last = [*{journal: 0 for journal, *_ in captures}]
    chance.shuffle(last)
    for journal in last:
        end = max(at[journal].values()) + chance.randint(1, 20)
        steps = [step for shard in layout for step in advance(journal, shard, end, True)]
        captures.append((journal, [*steps, ("publish",)], None))
    return (layout, identity), source, captures


def note_says_more(chance, layout, at, advance):
    """The note has a gap of keys that are not published. Then somebody else publishes some of
    them, and the source says of a few of these that they are lost. The note has them already,
    but from before they were published."""
    shard = chance.choice([*layout])
    first = at["own"][shard] + chance.randint(1, 3)
    last = at["own"][shard] = first + chance.randint(3, 15)
    there, steps = chance.randint(first, last), []
    for each in layout:  # It can be further already.
        steps += advance("other", each, max(there, at["other"][each]), True)
    low = chance.randint(first, there)
    again = ("no room", shard, low, chance.randint(low, there), False)
    return [
        ("own", [("noted", shard, first, last)], 0),
        ("other", [*steps, ("publish",)], None),
        ("own", [again], chance.choice([0, 0, None])),
    ]


def part_is_published(chance, at, advance):
    """Two captures end without room, and the one after them has none either at first. While
    it notes one of the two gaps, the first keys of the other one are published, as far as
    the other shard is."""
    behind, ahead = chance.sample([*at["own"]], 2)
    start = max(at["own"].values())
    first = start + chance.randint(1, 3)
    last = first + chance.randint(0, 4)
    later = last + chance.randint(2, 4)
    end = later + chance.randint(2, 15)
    keys = {*range(first, last + 1), *range(later, end + 1)}
    steps = advance("own", ahead, end + chance.randint(0, 5), True, without=keys)
    steps += [*advance("own", behind, start, True), ("publish",)]
    steps.append(("no room", ahead, first, last, True))
    steps.append(("no room", ahead, later, end, True))
    steps += advance("own", behind, chance.randint(later, end), True)
    steps += [("room", chance.random() < 0.7), ("progress", ahead, at["own"][ahead])]
    return "own", steps, None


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
    """A publisher that somebody can come before, or a crash, and that may not answer. It
    tells what each version has."""

    def __init__(self, publisher, crash, tell, tell_version):
        self._publisher, self._crash = publisher, crash
        self._tell, self._tell_version = tell, tell_version
        self.competitors = []
        self.answers = True
        #: Without answers the next publication may still be made.
        self.makes_one = False
        #: What ends a capture without a loss.
        self.ends_with = (FencedError, LinkLost)

    def __getattr__(self, name):
        found = getattr(self._publisher, name)
        if name not in ("claim", "publish", "publish_revision"):
            return found

        async def call(*args, **options):
            is_answered = self.answers or name == "claim"
            if is_answered and name != "claim":
                while self.competitors:
                    await self.competitors.pop(0)(self._publisher)
            self._crash()
            if is_answered or self.makes_one:
                if not is_answered:
                    # The same keys look different if records have come when it is repeated.
                    self.ends_with += (ConflictingContentError,)
                self.makes_one = False
                result = await found(*args, **options)
                if name != "claim":
                    await self._tell_version()
            self._crash()
            if not is_answered:
                raise StorageError("there was no answer")
            return result

        return call


def crash_in_journal(crash):
    for name in ("append", "note", "_begin"):

        def stopped(self, *args, write=getattr(Journal, name)):
            crash()
            write(self, *args)
            crash()

        setattr(Journal, name, stopped)


class Room:
    """Whether the note has room for more gaps. It tells when a capture has noted what those
    before it could not."""

    def __init__(self, tell):
        self.is_full = self.waits = False
        #: Publishes what is complete while the next gap is noted.
        self.publishes = False
        #: Ends the process as soon as everything is noted.
        self.crashes = False
        write_note, note_left = LiveHub._write_note, LiveHub._note_left

        async def write(hub, gaps, owed):
            is_new = len(gaps) > len(hub._noted)
            if is_new and self.is_full:
                return False
            is_written = await write_note(hub, gaps, owed)
            if is_new and self.publishes:
                self.publishes = False
                doing = asyncio.ensure_future(hub._publish_now())
                # After the publication it waits until the note is written.
                await until(lambda: hub._writing._waiters or doing.done())
            return is_written

        async def note(hub):
            await note_left(hub)
            if self.waits and not self.is_full:
                self.waits = False
                tell("remembers")
                if self.crashes:
                    os._exit(7)

        LiveHub._write_note, LiveHub._note_left = write, note


def open_dataset(path, kind, journal):
    layout, identity = kind
    worker = LiveOnly.with_wire(live_shards=shards(**layout), identity=identity)
    config = LiveConfig(
        str(path / journal), linger=0.05, retry_delay=0.05, unpublished_bytes=ROOM
    )
    backend = LocalBackend(live=config)
    return worker.wire, live_dataset(path, worker, backend=backend, latency=3600)


async def take_over(publisher, partition):
    snapshot = await publisher.refresh()
    name = f"role/live%2F{partition}"
    held = {**json.loads(snapshot.facts[name]), "holder": "0" * 32}
    held["epoch"] += 1
    await publisher.publish([], {name: json.dumps(held)}, expected={name: snapshot.facts[name]})


def no_room(records, state):
    raise JournalFull("there is no room for a record")


async def capture(path, kind, journal, steps, moment, tell):
    """One process. It tells what each version has, when a step begins and when it is safe,
    and who has lost a partition."""
    wire, dataset = open_dataset(path, kind, journal)
    tell_version = partial(tell_what_is_there, dataset, kind[0]["a"], tell)
    await tell_version()
    crash, room = Crash(moment), Room(tell)
    crash_in_journal(crash)

    async def begin():
        lease = await dataset.start_live()
        [current] = dataset._backend._runs.values()
        current._publisher = watched = Watched(current._publisher, crash, tell, tell_version)
        hub = current._live  # Without any partition it is soon over.
        await hub._ready.wait()
        return lease, watched, hub, watch(hub), asyncio.ensure_future(hub._closed.wait())

    async def end():
        await dataset.stop_live(lease)
        await is_over
        if hub._failure is not None and not isinstance(hub._failure, watched.ends_with):
            raise hub._failure

    lease, watched, hub, is_idle, is_over = await begin()
    for number, (what, *step) in enumerate(steps):
        if is_over.done():
            break
        tell("begins", number, [name for name, lane in hub._lanes.items() if lane.lost])
        if what == "lose":

            async def lose(publisher, partition=step[0]):
                await take_over(publisher, partition)
                tell("lost", partition)

            if hub._lanes[step[0]].lost is None:
                watched.competitors.append(lose)
        elif what == "no room":
            # Neither in the journal nor in the table. The next capture of this process goes on.
            watched.answers, room.is_full, (shard, *keys, stays_full) = False, True, step
            refused = leave_no_room(hub)
            wire.send(lambda context, keys=keys: context.report_gap(*keys), shard=shard)
            await until(lambda refused=refused, is_over=is_over: refused or is_over.done())
            await end()
            tell("is safe", number)
            tell("ends")
            room.is_full, room.waits = stays_full, True
            lease, watched, hub, is_idle, is_over = await begin()
            continue
        elif what == "room":
            room.is_full, room.publishes, [room.crashes] = False, True, step
            continue
        elif what in ("publish", "unanswered"):
            watched.answers, watched.makes_one = what == "publish", step == [True]
            doing = asyncio.ensure_future(hub._publish_now())
            await asyncio.wait([doing, is_over], return_when=asyncio.FIRST_COMPLETED)
            doing.cancel()
        else:
            shard, *step = step
            applied, append = hub._applied, hub._journal.append
            if what in ("row", "large"):
                partition, key = step
                # With longer ones the journal begins its segments more often.
                seq, x = key + APART * (shard == "b"), "x" * 1000 * (key % 3)
                x = "x" * ROOM if what == "large" else x
                wire.send(LiveRows(partition, row(key, seq, x=x)), shard=shard)
            elif what == "progress":
                wire.send(progress(*step), shard=shard)
            else:
                if what == "noted":
                    hub._journal.append = no_room
                wire.send(lambda context, keys=step: context.report_gap(*keys), shard=shard)
            await until(lambda n=applied: hub._applied > n and is_idle() or is_over.done())
            hub._journal.append = append
        if is_over.done():
            break
        tell("is safe", number)
    if moment == 0:
        os._exit(7)
    watched.answers = True
    await end()
    await dataset.close()


async def tell_what_is_there(dataset, partitions, tell):
    parts = {partition: await covered(dataset, partition) for partition in partitions}
    gaps = await dataset.declared_gaps()
    tell("version", parts, [(g.partition, g.shard, g.from_key, g.to_key) for g in gaps])


async def look(path, kind, tell):
    _, dataset = open_dataset(path, kind, "own")
    await tell_what_is_there(dataset, kind[0]["a"], tell)
    rows = {}
    for partition in kind[0]["a"]:
        parts = await covered(dataset, partition)
        found = [r for part in parts for r in await stored(dataset, *part, [partition])]
        rows[partition] = [seq for _, seq, _ in found]
    tell("stored", rows)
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


class Account:
    """What is certain of a shard in a partition, without asking the captures."""

    def __init__(self):
        # By journal the keys that were captured without a break, and the records. Whoever
        # loses the partition loses what is not published of them.
        self.seen, self.taken = defaultdict(set), defaultdict(set)
        #: The same of what is published.
        self.known, self.kept = set(), set()
        # The published keys that the source has called lost, and those of which a capture
        # may have heard it right before a crash, or could not tell whether they were
        # published.
        self.reported, self.maybe_reported = set(), set()
        #: What the source has called lost when there was no room for that, in this process,
        #: and what of it nobody can know any more.
        self.remembered, self.unknown = set(), set()
        #: By journal the last key that was called complete.
        self.closed = Counter()
        self.given = Counter()

    def forget(self, keys):
        self.unknown |= self.remembered & keys
        self.remembered.clear()

    def publish(self, journal, keys):
        self.known |= keys & self.seen[journal]
        self.kept |= keys & self.taken[journal]


class Connection:
    """How far a shard is in one capture."""

    def __init__(self):
        self.first = self.closed = None
        #: By partition what it says that it has lost, or for which there was no room.
        self.left_out = defaultdict(set)

    def take(self, accounts, journal, there, is_safe, kind, *step):
        """``accounts`` and the keys in the table are those of its partitions."""
        if kind in ("gap", "noted", "no room"):
            keys = {*range(step[0], step[1] + 1)}
            for partition, account in accounts.items():
                late = {key for key in keys if key <= max(there[partition], default=0)}
                account.maybe_reported |= late
                account.maybe_reported |= {key for key in keys if key <= account.closed[journal]}
                account.reported |= late if is_safe else set()
                account.seen[journal] -= keys  # They may have been called complete before.
                self.left_out[partition] |= keys
            if kind == "no room":
                for account in accounts.values():
                    account.remembered |= keys
                return  # So the next capture does not know either how far this one was.
            through = step[1]
        elif kind == "progress":
            [through] = step
            self.first = self.first or through + 1
        else:
            partition, key = step
            if key <= max(there[partition], default=0):
                if kind == "large" and partition in accounts:
                    accounts[partition].maybe_reported.add(key)
                return  # It is a late one, which completes nothing.
            through = key - 1
            self.first = self.first or key
            if kind == "large":
                self.left_out[partition].add(key)
            elif is_safe and partition in accounts:
                accounts[partition].taken[journal].add(key)
        self.closed = max(through, self.closed or 0)
        for account in accounts.values():
            account.closed[journal] = max(account.closed[journal], through)
        if is_safe and self.first:
            for partition, account in accounts.items():
                keys = {*range(self.first, self.closed + 1)}
                account.seen[journal] |= keys - self.left_out[partition]


def run_plan(path, kind, source, captures):
    """Returns what is wrong."""
    layout, identity = kind
    accounts = {shard: {p: Account() for p in found} for shard, found in layout.items()}
    pairs = [(s, p, account) for s, found in accounts.items() for p, account in found.items()]
    there, early, before = {p: set() for p in layout["a"]}, {}, None
    for journal, steps, moment in [*captures, (None, [], None)]:
        if journal is None:
            told = in_process(path, look, kind)
        else:
            told = in_process(path, capture, kind, journal, steps, moment)
        connections, lost = defaultdict(Connection), set()
        for event, *what in [*told, ("ends",)]:
            if event == "ends":
                for _, partition, account in pairs:
                    if partition in lost:
                        account.seen[journal].clear()
                        account.taken[journal].clear()
                connections = defaultdict(Connection)  # The process does not get them back.
            elif event == "remembers":  # The next capture has noted it in its journal.
                for _, partition, account in pairs:
                    if partition not in lost:
                        account.remembered.clear()
            elif event == "lost":
                lost.add(what[0])
                for shard, partition, account in pairs:
                    if partition == what[0]:
                        account.forget(account.remembered - declared[shard, partition])
            elif event == "version":
                now = {partition: keys_in(parts) for partition, parts in what[0].items()}
                for _, partition, account in pairs:
                    account.publish(before, now[partition] - there[partition])
                there, before, declared = now, journal, defaultdict(set)
                for partition, shard, low, high in what[1]:
                    declared[shard, partition] |= {*range(low, high + 1)}
                    if high > max(there[partition], default=0):
                        early[f"{shard}/{partition}: too early: {[low, high]}"] = None
            elif event in ("begins", "is safe") and len(steps[what[0]]) > 2:
                step, shard, *rest = steps[what[0]]
                if step in ("row", "large") and event == "begins":
                    partition, key = rest  # A capture may not know yet that it has lost it.
                    accounts[shard][partition].given[key] += 1
                own = {p: account for p, account in accounts[shard].items() if p not in lost}
                if step in ("gap", "noted", "no room") and event == "begins":
                    # It counts as of published keys if the capture does not know yet.
                    for partition in lost & accounts[shard].keys() - {*what[1]}:
                        account = accounts[shard][partition]
                        account.maybe_reported |= {*range(rest[0], rest[1] + 1)}
                if step == "no room" and event == "begins":
                    for partition in lost & accounts[shard].keys():
                        accounts[shard][partition].unknown |= {*range(rest[0], rest[1] + 1)}
                connections[shard].take(own, journal, there, event == "is safe", step, *rest)
        for shard, partition, account in pairs:
            account.forget(account.remembered - declared[shard, partition])
        # The source may have called keys complete right before it says that they are lost.
        begun = {what[0] for event, *what in told if event == "begins"}
        for number, (step, *rest) in enumerate(steps):
            if step == "no room" and number not in begun:
                for account in accounts[rest[0]].values():
                    account.unknown |= {*range(rest[1], rest[2] + 1)}

    [_, (_, stored_rows)], wrong = told, [*early]
    for shard, partition, account in pairs:
        apart, gaps = APART * (shard == "b"), declared[shard, partition]
        found = [seq - apart for seq in stored_rows[partition] if (seq > APART) == bool(apart)]
        absent = {*source[shard][partition]} - {*found} - gaps
        most = {key: 1 if identity else account.given[key] for key in found}
        for name, keys in (
            ("missing in silence", absent & there[partition] - account.unknown),
            ("taken and left out", absent & account.kept.union(*account.taken.values())),
            ("there too often", {key for key in found if found.count(key) > most[key]}),
            ("reported, but not declared", account.reported - account.unknown - gaps),
            ("declared, but not missing", gaps & account.known - account.maybe_reported),
        ):
            if keys:
                wrong.append(f"{shard}/{partition}: {name}: {sorted(keys)}")
    return wrong


def main(path, first, count=1):
    """Runs a plan that is known by its name, or random ones."""
    if first in FOUND:
        plans = {first: FOUND[first]}
    else:
        plans = {seed: make_plan(seed) for seed in range(int(first), int(first) + int(count))}
    for name, (kind, source, captures) in plans.items():
        place = Path(path) / str(name)
        place.mkdir()
        try:
            wrong = run_plan(place, kind, source, captures)
        except RuntimeError as error:
            wrong = [str(error)]
        if wrong:
            print(f"plan {name}: {kind}")
            for journal, steps, moment in captures:
                print(f"  {journal} until {moment}: {steps}")
            print(*(f"  {each}" for each in wrong), sep="\n", flush=True)
        shutil.rmtree(place)


@pytest.mark.parametrize("plans", [*FOUND, *((first, 10) for first in range(0, 120, 10))], ids=str)
def test_what_is_missing_is_declared_and_nothing_else(tmp_path, plans):
    """Each capture is a process of its own. They are copies of one that has not computed
    anything, so no other thread of it has a lock, as one of this process may have."""
    which = [plans] if plans in FOUND else map(str, plans)
    done = subprocess.run(
        [sys.executable, __file__, str(tmp_path), *which],
        cwd=Path(__file__).parent,
        # What is in a set has the same order in each run.
        env={**os.environ, "OPENBLAS_NUM_THREADS": "1", "PYTHONHASHSEED": "0"},
        capture_output=True,
        text=True,
        timeout=300,
    )
    assert (done.returncode, done.stdout) == (0, ""), done.stdout + done.stderr


if __name__ == "__main__":
    main(*sys.argv[1:])
