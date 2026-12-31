"""Random sequences of losses, fills and restarts against a model of them.

The model knows single keys and nothing of intervals, facts, journals or versions. It
says after every step what the table has, which gaps it declares, and what those who
follow the live records or the table were told. A failure names the seed, and every
sequence is the same each time.
"""

import asyncio
import random
import shutil
from collections import Counter, defaultdict
from dataclasses import replace

import pytest
from live_support import (
    END,
    LiveOnly,
    fill_journal,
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
    until,
)
from support import run

from perper.dataset.local import _RESTS
from perper.errors import ConflictingContentError, InvalidInputError
from perper.live import Ended, Gap
from perper.live.events import fills_among

FIRST, BEGUN = 5, 20
BIG = "x" * 30_000


class Losses:
    """What is lost and filled of every key, by shard and reason.

    A key that is lost gets the occurrence after those that were filled, unless it is
    still open. It is open until somebody fills this occurrence, and nothing else has a
    say in it, also not the other keys that are lost with it."""

    def __init__(self):
        self.open, self.filled = set(), set()
        #: How often each part of a loss was told, as (shard, reason, occurrence, key).
        self.told = Counter()
        #: The most of each record that somebody has given for a loss.
        self.given = defaultdict(Counter)

    def lose(self, shard, reason, low, high):
        lost = {key: 0 for key in range(low, high + 1)}
        for parts, more in ((self.filled, 1), (self.open, 0)):
            for *place, occurrence, key in parts:
                if place == [shard, reason] and key in lost:
                    lost[key] = max(lost[key], occurrence + more)
        parts = {(shard, reason, occurrence, key) for key, occurrence in lost.items()}
        self.told.update(parts - self.open)
        self.open |= parts
        return parts

    def due(self, through):
        """What the table has to declare when keys are published. A gap that goes on
        beyond them can wait for the rest of its keys."""

        def is_due(shard, reason, occurrence, key):
            while (shard, reason, occurrence, key) in self.open:
                key += 1
            return key <= through + 1

        return {part for part in self.open if is_due(*part)}

    def parts(self, gap, table=None):
        """The keys of a gap, each with the occurrence that it stands for. Without one
        it is the last that is filled or that the ``table`` declares."""
        found, opened = {}, self.open if table is None else self.open & table
        for key in range(gap.from_key, gap.to_key + 1):
            known = [
                occurrence
                for shard, reason, occurrence, each in opened | self.filled
                if (shard, reason, each) == (gap.shard, gap.reason, key)
            ]
            last = max(known, default=0)
            found[key] = last if gap.occurrence is None else gap.occurrence
        return {(gap.shard, gap.reason, number, key) for key, number in found.items()}

    def fill(self, gap, records, table=None):
        parts = self.parts(gap, table)
        for part in parts:
            found = Counter(record for record in records if record[0] == part[-1])
            self.given[part] |= found  # The most of both.
        self.open -= parts
        self.filled |= parts


class Shard:
    """How far a shard is, and what a break of its connection costs."""

    def __init__(self, name, losses):
        self.name, self.losses = name, losses
        self.highest, self.closed, self.is_broken = FIRST, BEGUN, False

    def resume(self, key, first=None):
        if not self.is_broken:
            return
        self.is_broken = (key if first is None else first) < self.highest
        if self.is_broken:
            return
        keys = (self.closed + 1, key - 1)
        if self.highest > self.closed:  # Others with the open key may be missing.
            keys = (self.highest, max(self.highest, key - 1))
        if keys[0] <= keys[1]:
            self.losses.lose(self.name, "reconnect", *keys)

    def record(self, key):
        if key > self.closed and key >= self.highest:
            self.resume(key)
            self.highest, self.closed = key, max(self.closed, key - 1)

    def report(self, low, high):
        is_broken = self.is_broken
        if low > self.highest:
            self.resume(low)
        self.is_broken = is_broken
        self.losses.lose(self.name, "source", low, high)
        self.closed = max(self.closed, high)

    def progress(self, key):
        self.resume(key + 1, key)
        self.closed = max(self.closed, key)

    def end(self):
        if self.highest > self.closed:
            self.resume(self.highest)
            self.closed = self.highest


def parts_of(gaps):
    """The same of gaps: how often each key of each loss is there."""
    return Counter(
        (gap.shard, gap.reason, gap.occurrence, key)
        for gap in gaps
        for key in range(gap.from_key, gap.to_key + 1)
    )


class Sequence:
    """One random sequence for a capture and its model."""

    def __init__(self, directory, seed):
        self.random = random.Random(seed)
        self.log = [f"seed {seed}"]
        names = ["a", "b"][: self.random.choice([1, 1, 2])]
        self.identity = self.random.choice([(), (), ("seq",)])
        self.worker = LiveOnly.with_wire(
            live_shards=shards(**{n: ["default"] for n in names}), identity=self.identity
        )
        self.directory = directory
        self.dataset = live_dataset(
            directory, self.worker, latency=3600, unpublished_bytes=16_000 * len(names)
        )
        self.losses = Losses()
        self.shards = {name: Shard(name, self.losses) for name in names}
        self.records = Counter()  # Those that came and found room.
        self.identified = {}  # What was given to fill, by identity, if there is one.
        self.rows = self.overflows = self.reconnects = 0

    @property
    def published(self):
        return min(shard.closed for shard in self.shards.values())

    @property
    def hub(self):
        [current] = self.dataset._backend._runs.values()
        return current._live

    def send(self, shard, *steps):
        self.worker.wire.send(*steps, shard=shard.name)

    async def begin(self):
        self.live = await listen(self.dataset, FIRST if self.records else None)
        self.poller = await listen(self.dataset, FIRST, poll_interval=0.03)
        self.rows = self.overflows = self.reconnects = 0
        self.losses.told = Counter(self.losses.open)
        self.polled = Counter()

    # Steps

    def record(self, shard, key, size=""):
        # With an identity a record comes only once.
        seq = 1000 + self.records.total() if self.identity else self.random.randint(1, 2)
        value = (key, seq, size)
        self.send(shard, row(*value))
        self.rows += 1
        shard.record(key)
        if size:
            self.overflows += 1
            self.losses.lose(shard.name, "overflow", key, key)
        else:
            self.records[value] += 1

    def lose(self, shard):
        """One of the ways to lose something, or a record among them."""
        end = self.published
        low = self.random.randint(FIRST, end)
        kind = self.random.choices(
            ["big", "big again", "small", "source", "goes on", "ahead", "open", "break", "on"],
            [6, 3, 3, 3, 2, 1, 2, 1, 2],
        )[0]
        self.log.append((kind, shard.name, low, end, shard.closed))
        if kind == "big":
            self.record(shard, low, BIG)
        elif kind == "big again":
            known = {key for *_, key in self.losses.filled | self.losses.open if key <= end}
            self.record(shard, self.random.choice(sorted(known) or [low]), BIG)
        elif kind == "small":
            self.record(shard, low)
        elif kind == "open":  # Keys after the published ones, of which the last stays open.
            self.record(shard, shard.closed + 1, self.random.choice(["", BIG]))
        elif kind == "break":
            self.send(shard, reconnect())
            self.reconnects += 1
            shard.is_broken = True
        elif kind == "on":
            self.go_on(shard, shard.closed + self.random.randint(1, 3))
        else:
            known = self.losses.open | self.losses.filled
            known = {key for _, reason, _, key in known if reason == "source" and key <= end}
            if kind == "goes on" and known:
                low = self.random.choice(sorted(known))
            high = low + self.random.randint(0, 6)
            if kind == "ahead":
                low, high = shard.closed + 2, shard.closed + 4
            self.log.append(("report", low, high))
            self.send(shard, lambda context: context.report_gap(low, high))
            shard.report(low, high)

    def go_on(self, shard, key):
        self.send(shard, progress(key))
        shard.progress(key)

    async def arrive(self):
        """Waits until those who follow the capture know what was lost. This publishes
        nothing, so a fill can still be too early."""
        await self.take()
        told = set(self.losses.told)
        await self.live.until(lambda l: told <= set(parts_of(l.of(Gap))))

    async def take(self):
        """Waits until the capture has taken all that was sent."""
        for _ in range(2):  # The second is taken once everything before the first is done.
            for shard in self.shards.values():
                self.send(shard, reconnect(lossless=True))
                self.reconnects += 1
            await until(lambda: self.hub.counts["reconnects"] >= self.reconnects)

    async def fill(self):
        """Somebody fills a gap that the table declares, one that they were told of now
        or long ago, or one that they have made up."""
        kind = self.random.choice(["table", "told", "told", "part", "made up"])
        losses, is_running = self.losses, bool(self.dataset._backend._runs)
        known = losses.open if kind == "table" else losses.open | losses.filled
        if is_running:
            await self.arrive()
        if is_running and (kind == "made up" or not known):
            low = self.random.randint(FIRST, self.published)
            reason = self.random.choice(["overflow", "source", "reconnect"])
            shard = self.random.choice(list(self.shards))
            high = min(self.published, low + self.random.randint(0, 9))
            gap = Gap("default", shard, low, high, (shard.upper(),), reason)
            await self.settle()
        elif not known:
            return
        else:
            shard, reason, occurrence, low = self.random.choice(sorted(known))
            high = low
            while (shard, reason, occurrence, low - 1) in known:
                low -= 1
            while (shard, reason, occurrence, high + 1) in known:
                high += 1
            gap = Gap("default", shard, low, high, (shard.upper(),), reason, occurrence)
        if kind == "part":
            low = self.random.randint(gap.from_key, gap.to_key)
            gap = replace(gap, from_key=low, to_key=self.random.randint(low, gap.to_key))
        await self.give(gap)

    async def give(self, gap, kind=None):
        """Some records can be of no key of the gap, or contradict each other, which
        changes nothing."""
        keys = [self.random.randint(gap.from_key, gap.to_key) for _ in range(3)]
        records = [(key, self.random.randint(1, 2), "") for key in keys]
        records += records[: self.random.randint(0, 2)]  # Some are alike.
        kind = kind or self.random.choices(["right", "outside", "another"], [6, 1, 1])[0]
        if kind == "outside":
            key = self.random.choice([gap.from_key - 1, gap.to_key + 1])
            records.insert(self.random.randint(0, 3), (key, 1, ""))
        elif kind == "another" and self.identity:
            records.append((*records[0][:2], "another"))
        self.log.append(("fill", kind, gap, records))
        table = set(parts_of(await self.dataset.declared_gaps()))
        try:
            await self.dataset.fill_gap(gap, [row(*record) for record in records])
        except ConflictingContentError:
            assert kind == "another" and self.identity
        except InvalidInputError:
            # Or it was too early. Whatever it was, everything is still open.
            assert kind == "outside" or max(keys) > self.published_before
        else:
            assert kind == "right" or not self.identity and kind == "another"
            self.losses.fill(gap, records, table)
            self.identified |= {record[:2]: record for record in records}

    async def restart(self, is_down):
        """The capture ends, and the next one goes on. With the storage down only the
        journal knows what was lost last."""
        self.log.append(("restart", is_down))
        if is_down == "crash":
            await self.crash()
        elif is_down:
            before = self.hub.counts["rows"]
            with outage(self.directory / "data"):
                for _ in range(self.random.randint(1, 2)):
                    shard = self.random.choice(list(self.shards.values()))
                    self.log.append(("while down", shard.name))
                    self.record(shard, self.random.randint(FIRST, self.published), BIG)
                await until(lambda: self.hub.counts["overflows"] == self.overflows)
                assert self.hub.counts["rows"] > before
                await self.leave()
        else:
            await self.leave()
        for shard in self.shards.values():
            shard.is_broken = True
        if self.random.random() < 0.5:
            await self.fill()  # Nobody captures now.
        await self.begin()
        if is_down == "crash":  # Then there is room again.
            for shard in self.shards.values():
                self.go_on(shard, max(shard.closed + 1, shard.highest))
            await self.settle()

    async def crash(self):
        """The journal is full of records with an open key, so only its note has what is
        lost while the storage is down. The next capture has nothing but the directory
        of the journal, as it was when somebody had been told of everything."""
        shard = self.random.choice(list(self.shards.values()))
        key = max(shard.closed + 1, shard.highest)
        seq = 1000 + self.records.total()
        kept = await fill_journal(self.hub, self.worker.wire, key, shard.name, seq)
        self.records += Counter(kept)
        shard.record(key)
        self.losses.lose(shard.name, "overflow", key, key)
        self.rows += len(kept) + 1
        self.overflows += 1
        await self.settle()
        journal, copy = self.directory / "journal", self.directory / "copy"
        with outage(self.directory / "data"):
            for _ in range(self.random.randint(1, 6)):
                shard = self.random.choice(list(self.shards.values()))
                low = self.random.randint(FIRST, self.published)
                if self.random.random() < 0.7:
                    self.log.append(("lost while down", shard.name, low))
                    self.record(shard, low, BIG)
                else:
                    high = self.random.randint(low, self.published)
                    self.log.append(("reported while down", shard.name, low, high))
                    self.send(shard, lambda c, keys=(low, high): c.report_gap(*keys))
                    shard.report(low, high)
            # Who follows it may have failed, because the table cannot be read.
            await self.take()
            assert parts_of(self.hub._losses.open) == Counter(self.losses.open)
            shutil.copytree(journal, copy)
            await self.leave()
        shutil.rmtree(journal)
        copy.rename(journal)
        location = self.dataset.storage.location
        for place in [place for place in _RESTS if place[0][0] == location]:
            del _RESTS[place]

    async def leave(self):
        await leave(self.live)
        await leave(self.poller)
        await until(lambda: not self.dataset._backend._runs)

    # Comparison

    async def differences(self):
        """Everything in which the capture and the model differ."""
        if self.hub.counts["rows"] < self.rows or self.hub.counts["overflows"] < self.overflows:
            return "not everything came"
        if not self.live.of(Ended):  # Then everything is published.
            await self.hub._publish_now()
        through, losses = self.published, self.losses
        if not await published_through(self.dataset, through):
            return f"published less than up to {through}"
        given = Counter(self.identified.values())
        if not self.identity:
            given = sum(losses.given.values(), Counter())
        expected = self.records + given
        expected = Counter({each: n for each, n in expected.items() if each[0] <= through})
        found = Counter(await stored(self.dataset, FIRST, through))
        if found != expected:
            return f"rows: more {found - expected}, less {expected - found}"
        gaps = await self.dataset.declared_gaps()
        declared, due = parts_of(gaps), losses.due(through)
        # The table can also know of a gap before its keys are published.
        if not due <= set(declared) <= losses.open or max(declared.values(), default=1) > 1:
            return f"declared: {gaps}, expected {sorted(due)}"
        facts = (await self.dataset._snapshot(pins=False)).facts
        for filled in (fills_among(facts).values(), self.hub._losses.filled):
            if parts_of(filled) != Counter(losses.filled):  # Each key once.
                return f"filled: {filled}, expected {sorted(losses.filled)}"
        told = parts_of(self.live.of(Gap))
        if told != losses.told:
            return f"live: more {told - losses.told}, less {losses.told - told}"
        self.polled |= Counter(part for part in declared if part[-1] <= through)
        polled = parts_of(self.poller.of(Gap))
        if not self.polled <= polled <= losses.told | self.polled:
            return f"poller: {polled}, expected {self.polled}"
        return None

    async def settle(self):
        """Waits until the capture has done everything and is as the model says."""
        found = "the capture does not publish"

        async def is_equal():
            nonlocal found
            if new := await self.differences():
                found = new
            return new is None

        try:
            await until(is_equal, timeout=60)
        except TimeoutError:
            raise AssertionError(found) from None
        self.published_before = self.published

    async def play(self, steps):
        await self.begin()
        for shard in self.shards.values():
            self.send(shard, row(FIRST, 0), progress(BEGUN))
            self.records[FIRST, 0, ""] += 1
            self.rows += 1
        await self.settle()
        for _ in range(steps):
            steps = ["lose", "fill", "restart", "down", "crash"]
            step = self.random.choices(steps, [5, 5, 1, 1, 1])[0]
            if step == "lose":
                # Several between two publications, for which the note has no room.
                for _ in range(self.random.choice([1, 1, 2, 5])):
                    self.lose(self.random.choice(list(self.shards.values())))
            elif step == "fill":
                for _ in range(self.random.randint(1, 3)):
                    await self.fill()
            else:
                await self.settle()
                await self.restart(is_down=step if step != "restart" else "")
            if self.random.random() < 0.7:
                await self.settle()
        await self.finish()

    async def finish(self):
        """The source ends, everything is filled, and nothing of it comes back."""
        await self.settle()
        for shard in self.shards.values():
            self.send(shard, END)
            shard.end()
        await self.live.until(lambda l: l.of(Ended))
        last = max(shard.closed for shard in self.shards.values())
        for shard in self.shards.values():
            shard.closed = last
        await self.settle()
        gaps = await self.dataset.declared_gaps()
        assert parts_of(gaps) == Counter(self.losses.open)
        self.random.shuffle(gaps)
        for gap in [*gaps, *gaps[:2]]:
            await self.give(gap, "right")
        await self.settle()
        assert await self.dataset.declared_gaps() == []
        await self.leave()
        await self.begin()
        await self.settle()
        assert self.live.of(Gap) == self.poller.of(Gap) == []
        await self.leave()


@pytest.mark.parametrize("seed", range(5))
def test_the_state_of_the_losses_is_what_the_model_says(seed):
    """Many short sequences without a capture. ``journal`` has what was lost, and it
    is read again now and then, in any order."""
    from perper.live import events

    source = random.Random(seed)
    for _ in range(200):
        model, found, journal, told = Losses(), events.Losses(), [], Counter()
        for _ in range(source.randint(1, 25)):
            low = source.randint(0, 12)
            place = ("default", source.choice("ab"), low, low + source.randint(0, 4), ())
            gap = Gap(*place, source.choice(["source", "overflow"]))
            step = source.choice(["lose", "lose", "fill", "fill again", "replay"])
            if step == "lose":
                parts = found.count(gap)
                lost = model.lose(gap.shard, gap.reason, gap.from_key, gap.to_key)
                assert parts_of(parts) == Counter(lost)
                told += parts_of(part for each in parts for part in found.declare(each))
                journal += parts
            elif step == "replay":
                found = events.Losses((), found.filled)
                for each in source.sample(journal, len(journal)):
                    found.declare(each)
            else:
                if step == "fill again" and journal:
                    gap = replace(source.choice(journal), to_key=gap.to_key)
                    gap = replace(gap, from_key=min(gap.from_key, gap.to_key))
                parts = parts_of(found.fill(gap))
                assert parts == Counter(model.parts(gap))
                model.fill(gap, [])
            assert parts_of(found.open) == Counter(model.open)  # Each key once.
            assert parts_of(found.filled) == Counter(model.filled) and told == model.told


@pytest.mark.parametrize("first", range(0, 120, 6))
def test_captures_and_tables_do_what_the_model_says(tmp_path, first):
    async def play(seed):
        directory = tmp_path / str(seed)
        directory.mkdir()
        sequence = Sequence(directory, seed)
        try:
            await sequence.play(steps=8)
        except Exception as error:
            steps = "\n".join(map(str, sequence.log))
            raise AssertionError(f"{type(error).__name__}: {error}\n{steps}") from error

    async def main():
        found = await asyncio.gather(
            *(play(seed) for seed in range(first, first + 6)), return_exceptions=True
        )
        failed = [error for error in found if error is not None]
        assert not failed, "\n\n".join(str(error)[:3000] for error in failed)

    run(main(), timeout=120)
