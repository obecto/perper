"""The live capture of a dataset.

A hub has one connection per shard. Their records pass through one pump: it
decides which keys they complete, syncs them to the journal, and only then
shows them to the subscribers. So nobody waits for a slow shard. A partition is
published as far as all shards that feed it are complete.

A hub works on one event loop. Its :class:`LiveDesk` publishes, in this process
or in another one.
"""

from __future__ import annotations

import asyncio
import contextlib
import copy
import hashlib
import itertools
import json
import logging
import secrets
import shutil
import struct
import time
from bisect import bisect_right
from collections import Counter, defaultdict, deque
from collections.abc import AsyncIterator, Callable, Collection, Iterable, Iterator, Mapping
from dataclasses import asdict, dataclass, field, fields, replace
from functools import partial
from pathlib import Path
from typing import TYPE_CHECKING, Any, NamedTuple, Protocol, TypeAlias

from perper import _core, _frames
from perper._aio import Paced, closing, completed, end_tasks, paced
from perper.dataset.execution import read_again
from perper.dataset.measures import writer_stats
from perper.dataset.worker import DEFAULT_PARTITION, LiveRows, LiveShard, WorkerContext
from perper.errors import (
    ConfigurationError,
    ConflictingContentError,
    FencedError,
    IdentityMismatchError,
    InvalidInputError,
    LeaseLostError,
    RetrievalError,
    StorageError,
    UninitializedError,
    UnsupportedOperationError,
    UnsupportedSchemaError,
)
from perper.live import events
from perper.live.clock import ShardClock
from perper.live.config import LiveConfig
from perper.live.identity import row_names
from perper.live.journal import (
    Journal,
    JournalBusy,
    JournalFull,
    Recovered,
    first_state,
    last_note,
    last_written,
    move,
)
from perper.live.link import LinkLost
from perper.live.ranges import RANGE_BYTES, Ranges
from perper.live.source import LiveContext

if TYPE_CHECKING:
    import pyarrow as pa

    from perper.dataset.base import VirtualDataset

#: The attempts of live capture, apart from those of the coordinator.
LIVE_ATTEMPTS = 1 << 40
#: How many entries go to the journal with one sync at most.
_GROUP = 1024
#: About how much memory a gap or another step of a source takes that is no record.
_STEP_BYTES = 256
_LAST_KEY = 2**63 - 1
#: The most room that is set aside in the journal for gaps, as a share of it and
#: in bytes. Every shard has room for one gap in each partition in any case.
_NOTE_SHARE, _NOTE_BYTES = 32, 64 << 10
#: From which part of the journal on the facts have to leave it to make room.
_FACTS_SHARE = 16
#: Which part of the buffer the records that are kept together may take.
_ENTRY_SHARE = 8
#: In how many parts at most the published keys are that have to be read again.
_MOST_SPANS = 64
#: Up to how many shards every order is tried to find who has made a journal.
_MOST_ORDERED = 9
#: The place behind every row of an entry.
_ALL_ROWS = 2**63 - 1
#: The reason of rows that an earlier capture has left, for keys that are published. In
#: a journal it goes on with a name for the journal that they were in.
_EARLIER = "earlier"
#: Later than every entry of a journal.
_NEVER = 2**63 - 1
#: The failures of the storage that another try would only repeat.
_FINAL = (
    ConflictingContentError,
    FencedError,
    IdentityMismatchError,
    LeaseLostError,
    UninitializedError,
    UnsupportedSchemaError,
)


def _log() -> logging.Logger:
    return logging.getLogger("perper.live")


@dataclass(frozen=True)
class ShardReport:
    """Who has captured a shard, and how far it is complete."""

    attempt: _core.AttemptId
    epoch: int
    through_key: int | None


#: Facts for the next version by their names. Before the text of a gap there is the last key
#: up to which the table can have its keys without it, see :attr:`_Entry.complete`.
_Waiting: TypeAlias = Mapping[str, tuple[int, str | None]]


@dataclass(frozen=True)
class LiveRest:
    """What a hub has not published yet and has no journal for."""

    #: Keys that may be published without all of their rows, as a partition with
    #: the first and the last one. The history has the rows.
    spans: tuple[tuple[str, int, int], ...] = ()
    #: See :data:`_Waiting`.
    facts: _Waiting = field(default_factory=dict)

    def shortened(self) -> LiveRest:
        """The same with a limited number of spans in each partition."""
        found: defaultdict[str, list[tuple[int, int]]] = defaultdict(list)
        for partition, *keys in self.spans:
            found[partition].append(tuple(keys))
        if all(len(spans) <= _MOST_SPANS for spans in found.values()):
            return self
        few = {partition: _joined_spans(spans) for partition, spans in found.items()}
        return replace(self, spans=tuple((p, *span) for p, spans in few.items() for span in spans))

    def divided(self, partitions: Collection[str]) -> tuple[LiveRest, LiveRest]:
        """What a capture of these partitions can do of it, and what it leaves to others."""

        def part(is_of_others: bool) -> LiveRest:
            return LiveRest(
                tuple(span for span in self.spans if (span[0] not in partitions) == is_of_others),
                {
                    name: fact
                    for name, fact in self.facts.items()
                    if events.is_of_others(name, fact[1], partitions) == is_of_others
                },
            )

        return part(False), part(True)


@dataclass(frozen=True)
class LiveTerms:
    """What a hub is told when it begins."""

    #: The attempt of every shard and the number of its first connection.
    attempts: Mapping[str, tuple[_core.AttemptId, int]]
    #: The last key of each partition that is published already.
    covered: Mapping[str, int]
    #: The name of the writer that protects its files.
    writer: str
    #: What the hubs before it have left.
    rest: LiveRest = LiveRest()
    #: The declared gaps of the table, and those that were filled.
    gaps: tuple[events.Gap, ...] = ()
    fills: tuple[events.Gap, ...] = ()
    #: What earlier releases have filled, which its facts do not say.
    earlier: tuple[events.Gap, ...] = ()
    #: The partitions that others have taken over from hubs of this desk.
    lost: Mapping[str, FencedError] = field(default_factory=dict)


def live_role(partition: str) -> str:
    """The role of whoever publishes what comes live for a partition."""
    return f"live/{partition}"


class LiveDesk(Protocol):
    """Whoever publishes for a hub."""

    @property
    def schema(self) -> pa.Schema | None: ...

    async def open_table(self, schema: pa.Schema | None) -> pa.Schema | None: ...

    async def begin_live(self, shards: Mapping[str, LiveShard]) -> LiveTerms:
        """Gives the shards to this hub. Whoever had them is refused."""

    async def being_read(self, from_key: int, to_key: int) -> list[tuple[int, int]]:
        """The parts of the history that somebody reads or publishes now, with some of
        these keys. What came live since they began may be missing in them."""

    async def leave_rest(
        self, attempt: _core.AttemptId, rest: LiveRest, is_over: bool = False
    ) -> LiveRest:
        """Remembers what is still to do for a hub, in place of what it told before.
        The next hub gets it, also after a crash, as long as the process of the desk
        exists. With the end of the hub, keys that nobody has published or reads
        now are left out: whoever publishes them reads their history then. Returns
        what is remembered. ``attempt`` is that of the first shard of the hub."""

    async def publish_live(
        self,
        reports: Mapping[str, ShardReport],
        submissions: list[_core.Submission],
        facts: Mapping[str, str | None],
        is_earlier: bool = False,
    ) -> int:
        """Publishes complete keys together with facts. Returns the version. What
        was filled meanwhile is not declared again. With ``is_earlier`` the keys lie
        before published ones, and the facts say what the shards may lack in them."""

    async def revise(
        self,
        reports: Mapping[str, ShardReport],
        partition: str,
        rows: pa.RecordBatch,
        positions: list[str],
    ) -> int:
        """Adds late rows to published keys. Returns the version. The positions
        name the rows, so nothing is added twice."""

    async def covered(self, partitions: list[str]) -> dict[str, int]:
        """The last published key of each partition that has any."""


@dataclass(frozen=True)
class _Marks:
    """How far a shard is."""

    #: Where its capture began.
    first: int | None = None
    #: The highest key of a record.
    highest: int | None = None
    #: Every key up to here is complete.
    closed: int | None = None
    #: The highest key its clock has given.
    clock: int | None = None
    ended: bool = False


@dataclass
class _Heard:
    """What the marks of a shard will be when all that is in the inbox is taken."""

    highest: int
    closed: int
    may_have_lost: bool

    def rows(self, keys: Any, uses_clock: bool, closed: int | None, covered: int) -> None:
        """Records came, of which only those behind the complete keys count."""
        fresh = keys[keys > max(self.closed, covered)]
        if not uses_clock:
            fresh = fresh[fresh >= self.highest]
        if not len(fresh):
            return
        self.may_have_lost = self.may_have_lost and int(fresh.min()) < self.highest
        self.highest = max(self.highest, int(fresh.max()))
        through = closed if uses_clock else self.highest - 1
        self.closed = max(self.closed, _least(through))


@dataclass
class _Said:
    """What a source says between two records, in as few words as have the same
    meaning. So its size depends on how much was lost, not on how often it is told."""

    #: The reported gaps. With a history only the last one counts: up to there it is
    #: read again.
    gaps: Ranges = field(default_factory=Ranges)
    #: The keys that breaks may have cost besides. With a history it is one range, with
    #: the first and the last key up to which it is read again.
    breaks: Ranges = field(default_factory=Ranges)
    #: The first and the last key that it calls complete.
    first: int | None = None
    closed: int | None = None
    connects: int = 0
    may_have_lost: bool = False

    @property
    def size(self) -> int:
        """One range is a part of the step. Any others take room of their own."""
        return _STEP_BYTES + RANGE_BYTES * max(0, len(self.gaps) + len(self.breaks) - 1)

    def add(self, heard: _Heard, kind: str, what: Any, replayable: bool) -> None:
        if kind == "connect":
            self.connects += 1
            heard.may_have_lost = heard.may_have_lost or not what
        elif kind == "gap":
            self.gaps.add(*what)
            if replayable:
                self.gaps.keep_last()
            elif what[0] > heard.highest:
                # It says nothing of what a break has cost before and after it.
                self._break(heard, what[0] - 1)
            self._close(heard, *what)
        else:
            through_key, _ = what
            if heard.may_have_lost:
                if replayable:
                    known = [through_key, *(key for keys in self.breaks for key in keys)]
                    self.breaks.add(min(known), max(known))
                elif through_key >= heard.highest:
                    self._break(heard, through_key)
                # Before the last record nothing was open.
                heard.may_have_lost = through_key < heard.highest
            self._close(heard, through_key, through_key)
        self.may_have_lost = heard.may_have_lost

    def _break(self, heard: _Heard, through_key: int) -> None:
        if not heard.may_have_lost or through_key <= heard.closed:
            return
        self.breaks.add(heard.closed + 1, through_key)
        heard.closed = through_key

    def _close(self, heard: _Heard, first: int, through_key: int) -> None:
        self.first = _first(self.first, first)
        self.closed = max(through_key, _least(self.closed))
        heard.closed = max(through_key, heard.closed)


@dataclass(eq=False)
class _Shard:
    name: str
    index: int
    spec: LiveShard
    #: How far it is with everything that has been received.
    marks: _Marks = field(default_factory=_Marks)
    #: How far it is with everything that is safe in the journal.
    done: _Marks = field(default_factory=_Marks)
    epoch: int = 1
    sequence: int = 0
    #: Whether something may be missing before the next record.
    may_have_lost: bool = False
    restarts: int = 0
    clock: ShardClock | None = None
    #: The last key that is complete with what the source has given so far.
    given: int | None = None
    #: The same with all that waits in the inbox.
    heard: _Heard | None = None
    #: By partition the key up to which it lacks everything that is not published. It has
    #: dropped what it had before somebody else took the partition, and late rows before
    #: published keys, and it had nothing before its first key. The marks do not say so.
    dropped: dict[str, int] = field(default_factory=dict)

    @property
    def through_key(self) -> int | None:
        return _LAST_KEY if self.done.ended else self.done.closed

    def first_key(self, partition: str) -> int | None:
        """Where it begins to count for a partition."""
        first = self.done.first
        if first is None or partition not in self.dropped:
            return first
        return max(first, self.dropped[partition] + 1)


@dataclass(eq=False)
class _Entry:
    """One step of a shard, as it goes to the journal."""

    #: rows, late, close, gap, note or rebase. The note of the journal also has
    #: ``owed``: ``keys`` for which late rows may not be published.
    kind: str
    shard: str
    marks: _Marks
    partition: str = ""
    rows: pa.RecordBatch | None = None
    #: Where the rows are in the source: a text and the number of the first.
    position: tuple[str, int] = ("", 0)
    #: The keys of a gap, or the first key after a break.
    keys: tuple[int, int] = (0, 0)
    #: Why there is a gap, the value of a fact, or where rows are from.
    reason: str = ""
    #: The name of a fact, or the occurrence of a gap.
    note: str = ""
    number: int = 0
    #: Which rows of the original ones these are, unless they are all of them.
    offsets: list[int] | None = None
    #: The entries whose rows were joined to the original ones here, if there are several.
    origins: _Origins | None = None
    #: Of a gap, the last key that was complete or published when it came, if some of its
    #: own were. Up to there the table can have them without it.
    complete: int = events.BEFORE_ALL

    def meta(self) -> dict[str, Any]:
        """Everything but the number and the rows."""
        names = ("kind", "shard", "partition", "position", "keys", "reason", "note")
        names += ("complete",) if self.kind == "gap" else ()
        return {**{name: getattr(self, name) for name in names}, "marks": asdict(self.marks)}

    @classmethod
    def from_meta(cls, number: int, meta: dict[str, Any], rows: Any = None) -> _Entry:
        marks = _Marks(**meta["marks"])
        position, keys = tuple(meta["position"]), tuple(meta["keys"])
        known = {**meta, "marks": marks, "position": position, "keys": keys}
        if meta["kind"] == "gap":
            known.setdefault("complete", _LAST_KEY)  # An earlier release did not note it.
        return cls(**known, rows=rows, number=number)

    def encode(self) -> bytes:
        head = json.dumps(self.meta()).encode()
        body = b"" if self.rows is None else _to_ipc(self.rows)
        return struct.pack("<I", len(head)) + head + body

    @classmethod
    def decode(cls, number: int, content: bytes) -> _Entry:
        [size] = struct.unpack_from("<I", content)
        meta = json.loads(content[4 : 4 + size])
        body = content[4 + size :]
        return cls.from_meta(number, meta, _from_ipc(body) if body else None)

    @property
    def positions(self) -> list[str]:
        text, first = self.position
        offsets = range(self.rows.num_rows) if self.offsets is None else self.offsets
        if self.origins is not None:
            return [self.origins.position(offset) for offset in offsets]
        return [f"{text}.{first + offset}" for offset in offsets]


class _Origins:
    """Where the rows of several entries are in the source, one entry after the other."""

    def __init__(self, entries: list[_Entry]) -> None:
        counts = [entry.rows.num_rows for entry in entries]
        self._starts = [0, *itertools.accumulate(counts)]
        self._places = [(*entry.position, entry.offsets) for entry in entries]

    def position(self, index: int) -> str:
        origin = bisect_right(self._starts, index) - 1
        (text, first, offsets), offset = self._places[origin], index - self._starts[origin]
        return f"{text}.{first + (offset if offsets is None else offsets[offset])}"


class _Apart(NamedTuple):
    """Late rows for which there was no room. The pump waits for them, so until
    then no more keys become complete."""

    number: int
    #: The last key that is complete.
    complete: int
    #: What the next capture finds if this one ends before.
    owed: _Entry


@dataclass(eq=False)
class _Lane:
    """The live part of a partition."""

    partition: str
    shards: list[_Shard]
    #: The last key that was published before this capture.
    covered: int | None = None
    #: The keys before ``covered`` that the table does not have, with what the journal
    #: has for them and the gaps in it that belong to such keys.
    holes: list[tuple[int, int]] = field(default_factory=list)
    earlier: list[_Entry] = field(default_factory=list)
    earlier_gaps: list[_Entry] = field(default_factory=list)
    #: What the journal has for the other keys before ``covered``. Whoever has published
    #: them may not have known of these rows.
    unsure: list[_Entry] = field(default_factory=list)
    #: The last key that is published, or the one before the first.
    published: int | None = None
    #: Whether it is the one before the first, and the table has no key yet.
    is_empty: bool = False
    #: The last key that the writer has.
    pushed: int | None = None
    is_assigned: bool = False
    #: The records that are not published, in the order of their arrival.
    held: deque[_Entry] = field(default_factory=deque)
    #: Set while the keys up to ``base`` are read from the history. Before the
    #: first publication the held records begin with ``floor``.
    base: int | None = None
    #: Without a history it is the first key of the capture.
    floor: int | None = None
    #: The last key for which both the history and the live input answer.
    met: int | None = None
    #: Whether live records came for keys that had been published before.
    overlaps: bool = False
    has_dropped: bool = False
    is_joining: bool = True
    #: The last entry of which rows are not held any more.
    left: int = -1
    settling: asyncio.Task[None] | None = None
    watermark: int | None = None
    #: Says who has taken the partition over. Then nothing more is done for it here.
    lost: FencedError | None = None
    #: The first entry of the journal that counts, because somebody else had the
    #: partition before it, or ``_NEVER`` as long as somebody else has it.
    begun: int = 0

    @property
    def is_ready(self) -> bool:
        return self.published is not None and self.base is None and self.lost is None

    @property
    def known_through(self) -> int:
        """The table goes up to here, but before the first publication of this
        capture some keys may be missing in it."""
        return max(_least(self.published), _least(self.covered))

    @property
    def readable_through(self) -> int | None:
        """The storage answers up to here, the held records beyond it."""
        if self.published is not None:
            return self.published
        return self.covered if self.base is None else self.floor - 1

    @property
    def limit(self) -> int | None:
        """Live records beyond it wait until the ones before are compared with
        the history."""
        if self.base is None:
            return None
        return min(self.base, self.covered) if self.overlaps else self.base

    @property
    def waits(self) -> bool:
        """Whether something complete is not published."""
        if self.lost is not None:
            return False
        return bool(self.held) or _least(self.watermark) > _least(self.published)

    def has_ended(self) -> bool:
        return all(shard.done.ended for shard in self.shards)

    def complete_through(self) -> int | None:
        going = [shard.done.closed for shard in self.shards if not shard.done.ended]
        if not going:
            ends = [shard.done.closed for shard in self.shards]
            return max((end for end in ends if end is not None), default=None)
        return None if None in going else min(going)


class LaneView(NamedTuple):
    """What a subscriber finds when it arrives."""

    #: Everything up to here is in the storage. ``None`` before the first record.
    through_key: int | None
    #: The records beyond it, or ``None`` if the subscriber is not that far yet.
    rows: list[events.Rows] | None
    #: The end of the keys that are being compared with the history.
    base: int | None
    #: The records beyond it wait for that.
    limit: int | None
    watermark: int | None
    #: The gaps that whoever reads the storage up to ``through_key`` does not find:
    #: those that are not published yet, and those that go beyond this key.
    gaps: list[events.Gap]
    #: The first live key, once it is known.
    floor: int | None
    #: The rows are all that there will ever be up to this key, and nothing else.
    whole: int | None
    #: Otherwise the last row that they have, as the number of its entry and its place
    #: there. The next view goes on after it.
    last: tuple[int, int]
    #: The last key of the rows of which some were left out, or ``None`` if all
    #: are here. A client that only registers does not get them. Otherwise those
    #: of a partition with a ``limit`` come after the comparison, and the others
    #: with the next view.
    cut_through: int | None


class View(NamedTuple):
    cursor: int
    lanes: dict[str, LaneView]
    has_ended: bool
    #: Whether another view has to follow before the events after ``cursor``.
    has_more: bool


class Lagged(NamedTuple):
    """The next events are not in the buffer any more."""


class _Log:
    """The recent events, for all subscribers together.

    When there is no room, what every reader was given goes first. Then the partition
    that takes the most room loses its oldest event, even if that is the newest
    of all. So neither a busy partition nor a large event displaces what is
    unread of a smaller one. A single event stays whatever its size, and whoever has
    no room for it is told so."""

    def __init__(self, limit: int) -> None:
        self._limit = limit
        # By partition, each with its number and size. ``None`` has what concerns all.
        # Every row has a number, so a reader can continue within an event.
        self._events: defaultdict[str | None, deque[tuple[int, int, Any]]] = defaultdict(deque)
        self._sizes: Counter[str | None] = Counter()
        self._bytes = 0
        # The last event of each partition that is not here any more.
        self._lost: dict[str | None, int] = {}
        # Where each reader continues, and its partitions or ``None`` for all.
        self._readers: dict[str, tuple[int, Collection[str] | None]] = {}
        self.end = 0
        self._news = asyncio.Event()

    def add(self, event: Any) -> None:
        partition, size = getattr(event, "partition", None), 256 + events.rows_bytes(event)
        self._events[partition].append((self.end, size, event))
        self._sizes[partition] += size
        self._bytes += size
        self.end += _numbers(event)
        if self._bytes > self._limit:
            self._drop_read()
        while self._bytes > self._limit and sum(map(len, self._events.values())) > 1:
            self._drop(max(self._sizes, key=self._sizes.__getitem__))
        self.wake()

    def _drop(self, partition: str | None) -> None:
        """Drops the oldest event of a partition."""
        number, size, event = self._events[partition].popleft()
        self._lost[partition] = number + _numbers(event) - 1
        self._sizes[partition] -= size
        self._bytes -= size

    def _drop_read(self) -> None:
        """Drops what no reader needs any more."""
        for partition, kept in self._events.items():
            cursors = [
                cursor
                for cursor, chosen in self._readers.values()
                if partition is None or chosen is None or partition in chosen
            ]
            needed = min(cursors, default=self.end)
            while kept and kept[0][0] + _numbers(kept[0][2]) <= needed:
                self._drop(partition)

    def follow(self, reader: str, cursor: int, partitions: Collection[str] | None) -> None:
        """Keeps the events from a cursor on for a reader, while there is room."""
        self._readers[reader] = (cursor, partitions)

    def leave(self, reader: str) -> None:
        self._readers.pop(reader, None)

    def wake(self) -> None:
        self._news.set()
        self._news = asyncio.Event()

    async def read(
        self,
        cursor: int,
        timeout: float,
        room: int | None = None,
        partitions: Collection[str] | None = None,
    ) -> tuple[int, list[Any]] | Lagged:
        """The events after a cursor, or none when nothing happens in time. Their
        rows have up to ``room`` bytes, and never more: of an event that does not fit
        alone there are the first rows that do, and the next read begins with the others.
        If not even one row fits, this raises :class:`SubscriberOverflowError`. Those of
        other ``partitions`` are passed over: they take no room, and it does not matter
        whether they are still here."""
        if cursor == self.end:
            try:
                async with asyncio.timeout(timeout):
                    await self._news.wait()
            except TimeoutError:
                pass
        chosen = list(self._events) if partitions is None else [None, *partitions]
        if any(self._lost.get(partition, -1) >= cursor for partition in chosen):
            return Lagged()
        found: list[tuple[int, Any]] = []
        for partition in chosen:
            for number, _, event in reversed(self._events.get(partition, ())):
                if number + _numbers(event) <= cursor:
                    break
                found.append((number, event))
        found.sort(key=lambda entry: entry[0])
        taken, size = [], 0
        for number, event in found:
            if number < cursor:  # Its first rows were given before.
                rest = event.batch.slice(cursor - number)
                event = replace(event, batch=_first_rows(rest, rest.num_rows))
                number = cursor
            size += events.rows_bytes(event)
            if room is not None and size > room:
                if taken:
                    return number, taken
                part = _fitting_rows(event.batch, room)
                if part.nbytes > room:
                    raise _too_large(event.partition, part.nbytes, room)
                return number + part.num_rows, [replace(event, batch=part)]
            taken.append(event)
        return self.end, taken


def _numbers(event: Any) -> int:
    """How many numbers an event takes in the log: one for each row."""
    return max(1, event.batch.num_rows) if isinstance(event, events.Rows) else 1


class _Inbox:
    """What the shards have received, with a bounded size. Records wait for room. What
    a source says besides them cannot wait, so it takes room as well, and all that it
    says until its next records is one entry. That one has every range of keys that was
    lost, however many there are, and only steps of the clock are entries of their own.
    When all this fills the inbox, the source is not continued after its next pause, or
    started again, see :meth:`has_room_after`."""

    def __init__(self, limit: int) -> None:
        self._limit = limit
        #: The size and the content of each.
        self._entries: deque[list[Any]] = deque()
        #: The entry of each shard to which it can still add something.
        self._open: dict[str, list[Any]] = {}
        self._bytes = 0
        #: The part of it that each shard has said besides its records.
        self._said: Counter[str] = Counter()
        self._filled = asyncio.Event()
        self._drained = asyncio.Event()
        self._is_ending = False

    def tell(self, entry: Any, size: int = 0) -> None:
        self._entries.append([size, entry])
        self._charge(entry, size)
        self._filled.set()

    def _charge(self, entry: Any, size: int) -> None:
        self._bytes += size
        if entry and entry[1] != "rows":
            self._said[entry[0].name] += size

    async def put(self, entry: Any, size: int, covered: int) -> None:
        while self._bytes >= self._limit:
            await self._next_room()
        shard, _, (_, batch, uses_clock, closed, _) = entry
        shard.heard.rows(_keys(batch), uses_clock, closed, covered)
        self._open.pop(shard.name, None)
        self.tell(entry, size)

    async def _next_room(self) -> None:
        self._drained.clear()
        await self._drained.wait()

    async def has_room_after(self, shard: _Shard) -> None:
        """Waits for room as long as more than one step of what the shard has said is
        still here, whatever it was. Whoever has not said so much does not wait for the
        others."""
        while (
            self._said[shard.name] > _STEP_BYTES
            and self._bytes >= self._limit
            and not self._is_ending
        ):
            await self._next_room()

    def let_all_go_on(self) -> None:
        """The sources are about to be ended. What they still do for that, and say
        meanwhile, waits for no room: it may be that nobody takes anything any more."""
        self._is_ending = True
        self._drained.set()

    def say(self, shard: _Shard, kind: str, what: Any, replayable: bool) -> None:
        if shard.name not in self._open:
            self.tell((shard, "said", _Said()))
            self._open[shard.name] = self._entries[-1]
        entry = self._open[shard.name]
        said = entry[1][-1]
        said.add(shard.heard, kind, what, replayable)
        self._charge(entry[1], said.size - entry[0])
        entry[0] = said.size

    async def take(self) -> list[Any]:
        await self._filled.wait()
        taken = []
        while self._entries and len(taken) < _GROUP:
            item = self._entries.popleft()
            size, entry = item
            self._charge(entry, -size)
            taken.append(entry)
            # A later one of the same shard can still be waiting.
            if entry and self._open.get(entry[0].name) is item:
                del self._open[entry[0].name]
        if not self._entries:
            self._filled.clear()
        self._drained.set()
        return taken


class LiveHub:
    """Captures the shards of a dataset while somebody has a lease."""

    def __init__(
        self,
        dataset: VirtualDataset,
        desk: LiveDesk,
        config: LiveConfig,
        shards: Mapping[str, LiveShard],
        on_closed: Callable[[LiveHub], None] = lambda hub: None,
    ) -> None:
        producer = dataset._producer
        self._dataset = dataset
        self._desk = desk
        self._config = config
        self._on_closed = on_closed
        self._replayable = producer.traits.has_history
        # By name, so nothing depends on the order in which the source lists them.
        self._shards = {
            name: _Shard(name, index, shard)
            for index, (name, shard) in enumerate(sorted(shards.items(), key=lambda item: item[0]))
        }
        # Earlier releases named the journal in one of these orders: as the source lists
        # the shards or, on Ray, as they were put into groups.
        listed = [list(shards), *map(list, groups_as_listed(shards))]
        self._listed = [order for order in listed if len(order) == len(shards)]
        if not self._shards:
            raise ConfigurationError(f"the dataset '{dataset.id}' has no live shard")
        if config.journal_dir is None and not self._replayable:
            raise ConfigurationError(
                f"the source of the dataset '{dataset.id}' has no history, so its live "
                "records need a journal: set journal_dir"
            )
        self._lanes: dict[str, _Lane] = {}
        for shard in self._shards.values():
            for partition in shard.spec.partitions:
                lane = self._lanes.setdefault(partition, _Lane(partition, []))
                lane.shards.append(shard)

        if self._replayable and self.partitions != [DEFAULT_PARTITION]:
            raise ConfigurationError(
                f"the source of the dataset '{dataset.id}' has history, which has only the "
                f"partition '{DEFAULT_PARTITION}', but its live shards name {self.partitions}"
            )

        self._attempts: Mapping[str, _core.AttemptId] = {}
        self._writer_id = ""
        self._schema: pa.Schema | None = None
        self._writer: _core.BatchWriter | None = None
        self._writers = 0
        #: The highest memory of any writer so far.
        self._peak_bytes = 0
        self._journal: Journal | None = None
        self._writing = asyncio.Lock()
        self._next_number = 0
        # Every entry before this one is part of the state.
        self._applied = 0
        # Rows for keys that were complete. One entry can have several parts here, which
        # were found one after the other. The journal keeps it until all are published.
        self._late: list[_Entry] = []
        # The names of late rows that the table has by now, by partition and by where they
        # are in the source, while others with their keys still have to be compared.
        self._placed: defaultdict[str, dict[str, Any]] = defaultdict(dict)
        # Whether some of them wait for the end of a read of the history.
        self._waits_for_reads = False
        self._facts: dict[str, tuple[int, str | None]] = {}  # See _Waiting.
        # Since when some of them wait that no new keys have to come with.
        self._facts_since: float | None = None
        # The names of those that an earlier capture without a journal has left.
        self._left_facts: frozenset[str] = frozenset()
        # The gaps among them that the journal has as a note, not as records.
        self._noted: list[_Entry] = []
        # Whether the pump waits for the room that all facts take in the journal.
        self._is_short_of_room = False
        # The keys that have to be read again, and whether the note has them too.
        self._owed: list[_Entry] = []
        self._is_owed_noted = True
        # The same for the partitions that others have taken over, and their room there.
        self._are_stops_noted = True
        self._stops_room = 0
        # What the desk remembers of all this for the next capture.
        self._told_rest = LiveRest()
        self._telling = asyncio.Lock()
        # What the pump is about to apply, and the shards that wait until it is safe.
        self._arriving: list[_Entry] = []
        self._unsafe: dict[str, asyncio.Event] = {}
        # The gaps that were told or that the table has, and those that were filled.
        self._losses = events.Losses()
        # Some of their rows, until they are published, and how many there were.
        self._again: _Entry | None = None
        self._reread = 0
        self._apart: _Apart | None = None

        self._log = _Log(config.buffer_bytes)
        self._inbox = _Inbox(config.buffer_bytes)
        self._stop = asyncio.Event()
        self._leases: dict[str, float] = {}
        # Calls of these clients may still be on their way. They renew nothing.
        self._given_back: dict[str, float] = {}
        self._left_at = time.monotonic()
        self._task: asyncio.Task[None] | None = None
        self._ready = asyncio.Event()
        self._closed = asyncio.Event()
        self._failure: BaseException | None = None
        # For the publisher: something to do, a cycle at once, and its outcomes.
        self._wake = asyncio.Event()
        self._is_urgent = False
        self._cycles = 0
        self._is_cycling = False
        self._cycled = asyncio.Event()
        self._is_drained = False
        self._has_ended = False
        self.counts: Counter[str] = Counter()

    # Subscribers

    @property
    def partitions(self) -> list[str]:
        return list(self._lanes)

    @property
    def is_open(self) -> bool:
        return not self._stop.is_set() and self._failure is None

    def start(self) -> None:
        if self._task is None:
            self._task = asyncio.ensure_future(self._run())

    def lease(self, name: str) -> None:
        """Keeps the source running for a client, until the lease is given back
        or not renewed for some time."""
        self._raise_failure()
        if name not in self._given_back:
            self._leases[name] = time.monotonic() + self._config.lease_timeout

    async def keep(self, name: str) -> None:
        self.lease(name)

    async def give_back(self, name: str) -> None:
        self._given_back[name] = time.monotonic() + self._config.lease_timeout
        self.release(name)

    def release(self, name: str) -> None:
        self._leases.pop(name, None)
        self._log.leave(name)
        if not self._leases:
            self._left_at = time.monotonic()

    async def attach(
        self,
        lease: str,
        reached: Mapping[str, int] | None,
        after: Mapping[str, tuple[int, int]] | None = None,
        room: int | None = None,
        partitions: Collection[str] | None = None,
    ) -> View:
        """The current state. ``reached`` is how far the client has read each
        partition. Without it the client wants only what comes from now on, and
        the rows tell it what was there before: all of a partition, or none.
        ``after`` is the last row that it has from the views before this one.
        The rows have up to ``room`` bytes, and never more: a row that does not fit
        alone raises :class:`SubscriberOverflowError`. What does not fit follows key by
        key as far as the keys are complete, so that a publication between two views
        makes no difference to the client, and otherwise row by row. Only the chosen
        ``partitions`` are there and take room."""
        self.lease(lease)
        await self._ready.wait()
        self._raise_failure()
        self._raise_lost(partitions)
        self.counts["attached"] += 1
        lanes, size, has_more = {}, 0, False
        for lane in self._lanes.values():
            if partitions is not None and lane.partition not in partitions:
                continue
            through = lane.readable_through
            is_there = reached is None or through is None or reached[lane.partition] >= through
            whole, last, rows, cut_through = None, (-1, _ALL_ROWS), None, None
            if after is not None and lane.partition in after:
                last = after[lane.partition]
                # It may have everything that was published meanwhile.
                is_there = is_there or last >= (lane.left, _ALL_ROWS)
            if is_there:
                start = _least(None if reached is None else reached[lane.partition])
                left = [_after(entry, last) for entry in lane.held]
                left = [_beyond(entry, start) for entry in left if entry is not None]
                chosen = [entry for entry in left if entry is not None]
                needed = size + sum(entry.rows.nbytes for entry in chosen)
                if chosen and room is not None and needed > room:
                    cut_through = max(int(_keys(entry.rows).max()) for entry in chosen)
                    free = room - size
                    if lane.base is None and reached is not None:
                        whole = _fitting(chosen, _least(lane.watermark), free)
                    if reached is None:
                        chosen = []
                    elif whole is not None:
                        parts = [_through(entry, whole) for entry in chosen]
                        chosen = [entry for entry in parts if entry.rows.num_rows]
                    else:
                        sizes = itertools.accumulate(entry.rows.nbytes for entry in chosen)
                        count = sum(total <= free for total in sizes)
                        part = None if count else next(_in_parts(chosen[0], free))
                        if part is not None and part.rows.nbytes > free:
                            if size == 0 and lane.limit is None:
                                raise _too_large(lane.partition, part.rows.nbytes, room)
                            part = None  # The next view has more room for it.
                        chosen = chosen[:count] if part is None else [part]
                rows = [events.Rows(e.partition, e.rows, e.shard) for e in chosen]
                size += sum(entry.rows.nbytes for entry in chosen)
                if chosen and whole is None:
                    is_part = cut_through is not None and count == 0
                    last = chosen[-1].number, chosen[-1].offsets[-1] if is_part else _ALL_ROWS
                has_more = has_more or (cut_through is not None and lane.limit is None)
            gaps = list(self._gaps_of(lane.partition).values())
            # The table can have a gap before its keys are published.
            gaps += [
                gap
                for gap in self._losses.open
                if gap.partition == lane.partition and gap.to_key > _least(through)
            ]
            watermark = lane.watermark if lane.base is None else None
            lanes[lane.partition] = LaneView(
                through,
                rows,
                lane.base,
                lane.limit,
                watermark,
                gaps,
                lane.floor,
                whole,
                last,
                cut_through,
            )
        if has_more or any(lane.rows is None for lane in lanes.values()):
            self._log.leave(lease)  # The client asks for a later view before it reads.
        else:
            self._follow(lease, self._log.end, partitions)
        return View(self._log.end, lanes, self._has_ended, has_more)

    def _follow(self, lease: str, cursor: int, partitions: Collection[str] | None) -> None:
        if lease in self._leases:
            self._log.follow(lease, cursor, partitions)

    async def read(
        self,
        lease: str,
        cursor: int,
        timeout: float,
        room: int | None = None,
        partitions: Collection[str] | None = None,
    ) -> Any:
        """The events of some partitions after a cursor, or :class:`Lagged`."""
        self.lease(lease)
        self._raise_lost(partitions)
        self._follow(lease, cursor, partitions)
        timeout = min(timeout, self._config.lease_timeout / 3)
        found = await self._log.read(cursor, timeout, room, partitions)
        self._raise_failure()
        self._raise_lost(partitions)
        self.lease(lease)
        if isinstance(found, Lagged):
            self.counts["subscriber_overflows"] += 1
            self._log.leave(lease)  # It cannot go on from here.
        else:
            # What it was given needs no room any more, also when it pauses now.
            self._follow(lease, found[0], partitions)
        return found

    async def look_ahead(self, lease: str, from_key: int, rows: int) -> tuple[int | None, bool]:
        """How far the history goes from a key on, for a source whose live input
        has ended before it showed that: the last complete key among about
        ``rows`` records, and whether there are no more."""
        self.lease(lease)
        producer = self._dataset._producer
        if producer.inputs:
            raise UnsupportedOperationError(
                f"the live input of the dataset '{self._dataset.id}' has ended without a record, "
                "and its history ends where its inputs do: read it with enumerate_range"
            )
        first = last = None
        try:
            worker = producer.create_worker()
            worker.context = WorkerContext(
                from_key=from_key, to_key=_LAST_KEY, cancellation_event=self._stop
            )
            try:
                await worker._initialize()
                async with closing(worker._retrieve_range(from_key, _LAST_KEY)) as items:
                    async for item in items:
                        if (key := _frames.last_key(item)) is None:
                            continue
                        first, last = key if first is None else first, key
                        rows -= 1 if isinstance(item, tuple) else len(item)
                        if rows <= 0 and last > first:
                            return last - 1, False
            finally:
                await worker._close()
        except Exception as error:
            raise RetrievalError(
                f"the history of the dataset '{self._dataset.id}' from {from_key} on cannot be "
                f"read: {type(error).__name__}: {error}",
                self._dataset.id,
                DEFAULT_PARTITION,
                from_key - 1,
            ) from error
        return last, True

    def _raise_failure(self) -> None:
        if self._failure is not None:
            raise self._failure
        if self._stop.is_set():
            raise self._lost()  # It only publishes its rest.

    def _raise_lost(self, partitions: Collection[str] | None) -> None:
        """Whoever follows a partition that somebody else captures now would otherwise
        miss it without notice."""
        for lane in self._lanes.values():
            if lane.lost is not None and (partitions is None or lane.partition in partitions):
                raise copy.copy(lane.lost)

    def _lost(self) -> LinkLost:
        return LinkLost(f"the live capture of the dataset '{self._dataset.id}' has ended")

    def status(self) -> dict[str, Any]:
        """The state and the counters."""
        return {
            "shards": {
                shard.name: {
                    "epoch": shard.epoch,
                    "through_key": shard.done.closed,
                    "highest_key": shard.done.highest,
                    "ended": shard.done.ended,
                    "restarts": shard.restarts,
                }
                for shard in self._shards.values()
            },
            "partitions": {
                lane.partition: {
                    "watermark": lane.watermark,
                    "published_through": lane.published,
                    "unpublished_rows": sum(entry.rows.num_rows for entry in lane.held),
                    "is_joining_history": lane.base is not None,
                }
                for lane in self._lanes.values()
            },
            "writers": self._look_at_writer(),
            "journal_bytes": 0 if self._journal is None else self._journal.size,
            "journal_truncations": 0 if self._journal is None else self._journal.truncations,
            "unpublished_bytes": self._held_bytes(),
            "late_rows_waiting": sum(entry.rows.num_rows for entry in self._late),
            "leases": len(self._leases),
            **{name: self.counts[name] for name in _COUNTERS},
        }

    def _look_at_writer(self) -> dict[str, dict[str, int]]:
        if self._writer is None:
            return {}
        stats = writer_stats(self._writer)
        self._peak_bytes = max(self._peak_bytes, stats["peak_memory_bytes"])
        return {",".join(self._shards): {**stats, "peak_memory_bytes": self._peak_bytes}}

    # Life cycle

    async def _run(self) -> None:
        tasks: list[asyncio.Future[Any]] = []
        try:
            await self._begin()
            readers = [asyncio.ensure_future(self._capture(s)) for s in self._shards.values()]
            pump = asyncio.ensure_future(self._pump())
            publisher = asyncio.ensure_future(self._publish_all())
            watch = asyncio.ensure_future(self._watch_leases())
            payer = asyncio.ensure_future(self._pay_owed())
            tasks += [*readers, pump, publisher, watch, payer]
            self._ready.set()
            waiting = {pump, publisher, watch, payer, *readers}
            while not watch.done():
                done, waiting = await asyncio.wait(waiting, return_when=asyncio.FIRST_COMPLETED)
                for task in done:
                    task.result()
            # Nobody listens any more. What is complete is still published.
            self._inbox.let_all_go_on()
            await end_tasks(*readers, payer)
            self._inbox.tell(None)
            self._tell_cycled()  # The pump does not wait for the storage any more.
            await pump
            self._is_drained = True
            self._hurry()
            await publisher
        except asyncio.CancelledError:
            raise
        except Exception as error:
            _log().warning("the live capture of %r ended: %s", self._dataset.id, error)
            self._failure = error
        finally:
            self._stop.set()
            self._inbox.let_all_go_on()
            settling = [lane.settling for lane in self._lanes.values() if lane.settling]
            await end_tasks(*tasks, *settling)
            await self._leave_rest()
            if self._journal is not None:
                self._journal.close()
            if self._failure is None:
                self._failure = self._lost()
            self._ready.set()
            self._log.wake()
            self._closed.set()
            self._on_closed(self)

    def _rest(self) -> LiveRest:
        """What is not published and in no journal. The history has every row, but
        nobody reads it again for published keys."""
        entries, facts = [*self._owed], dict(self._facts)
        if self._journal is not None:
            entries = [] if self._is_owed_noted else entries
            # The journal has only its own ones for sure.
            facts = {name: fact for name, fact in facts.items() if name in self._left_facts}
        else:
            entries += self._late
            entries += [entry for entry in self._arriving if entry.kind == "late"]
            arriving = [entry for entry in self._arriving if entry.kind == "rows"]
            for lane in self._lanes.values():
                if lane.base is not None:
                    # Not compared yet with what the history has given.
                    entries += [_through(entry, lane.base) for entry in [*lane.held, *arriving]]
        spans = []
        for partition, lane in self._lanes.items():
            if lane.lost is not None:
                facts = _without_partition(facts, partition)  # Also before this hub has.
                continue
            own = [entry for entry in entries if entry.partition == partition]
            spans += [(partition, *span) for span in _few_spans(own, lane.known_through)]
        return LiveRest(tuple(spans), facts)

    async def _tell_rest(self) -> None:
        """Has the desk remember what a crash of this process would lose, and forget
        what is published or safe in the journal."""
        if not self._attempts:
            return  # The desk has given nothing yet.
        async with self._telling:
            rest = self._rest()
            if rest != self._told_rest:
                await self._desk.leave_rest(next(iter(self._attempts.values())), rest)
                self._told_rest = rest

    async def _leave_rest(self) -> None:
        """Gives the next capture what is still to do."""
        rest = self._rest()
        if not self._attempts or rest == self._told_rest == LiveRest():
            return
        try:
            attempt = next(iter(self._attempts.values()))
            rest = await self._desk.leave_rest(attempt, rest, is_over=True)
        except Exception:
            _log().exception("the next live capture of %r does not get %s", self._dataset.id, rest)
        else:
            if rest != LiveRest():
                _log().warning(
                    "the live capture of %r ended before everything was published. The next "
                    "one in this process does the rest: %s",
                    self._dataset.id,
                    rest,
                )

    async def close(self) -> None:
        """Ends the capture. What is complete is published first."""
        self._leases.clear()
        self._left_at = float("-inf")
        self._stop.set()
        if self._task is not None:
            await self._closed.wait()

    async def wait_closed(self) -> bool:
        """Returns after the end of the capture, and whether it has failed."""
        await self._closed.wait()
        return not isinstance(self._failure, LinkLost)

    async def _watch_leases(self) -> None:
        while not self._stop.is_set():
            now = time.monotonic()
            for name in [name for name, until in self._leases.items() if until < now]:
                self.counts["expired_leases"] += 1
                self.release(name)
            for name in [name for name, until in self._given_back.items() if until < now]:
                del self._given_back[name]
            if not self._leases and now - self._left_at >= self._config.linger:
                self._stop.set()
                return
            try:
                async with asyncio.timeout(min(0.05 + self._config.linger / 4, 1.0)):
                    await self._stop.wait()
            except TimeoutError:
                pass

    async def _begin(self) -> None:
        self._schema = self._desk.schema
        if self._config.journal_dir is not None:
            self._journal, recovered = await self._open_journal(self._config.journal_dir)
        else:
            recovered = Recovered()
        specs = {shard.name: shard.spec for shard in self._shards.values()}
        terms = await self._desk.begin_live(specs)
        self._schema = self._desk.schema
        self._told_rest = terms.rest
        meanwhile = self._losses.filled
        self._losses = events.Losses(terms.gaps, terms.fills, terms.earlier)
        for gap in meanwhile:  # Somebody can have filled these since the desk answered.
            self._losses.fill(gap)
        for name, (_, epoch) in terms.attempts.items():
            self._shards[name].epoch = epoch
        for lane in self._lanes.values():
            lane.covered = terms.covered.get(lane.partition)
        if not self._replayable:
            snapshot = await self._dataset._snapshot(pins=False)
            for lane in self._lanes.values():
                if lane.covered is not None:
                    lane.holes = _holes(snapshot, lane.partition, lane.covered)
        self._recover(recovered, terms.rest)
        for partition, error in terms.lost.items():
            if partition in self._lanes and not await self._stop_lane(copy.copy(error)):
                raise error
        await self._note_stops()
        # Before this the desk keeps what it has. After it, what is noted is not left again if
        # the rest fails.
        self._attempts = {name: attempt for name, (attempt, _) in terms.attempts.items()}
        await self._note_left()
        self._writer_id = terms.writer
        for shard in self._shards.values():
            known = [self._lanes[p].covered for p in shard.spec.partitions]
            shard.may_have_lost = shard.marks.first is not None or any(
                covered is not None for covered in known
            )
            marks = shard.marks
            shard.heard = _Heard(
                _least(marks.highest), _least(marks.closed), shard.may_have_lost
            )
        await self._publish_earlier()

    async def _publish_earlier(self) -> None:
        """Publishes what the journal has for keys before published ones that the table
        lacks: another capture went on without knowing this journal. They are covered up
        to the next published key, and the same version declares what the shards may lack
        there. The journal stays as it is until then, so whatever stops this, the next
        capture does it."""
        for lane in self._lanes.values():
            for hole in lane.holes:
                while lane.lost is None:
                    try:
                        await self._fill_hole(lane, hole)
                        break
                    except FencedError as error:
                        if not await self._stop_lane(error):
                            raise
            lane.earlier, lane.earlier_gaps = [], []

    async def _fill_hole(self, lane: _Lane, hole: tuple[int, int]) -> None:
        known = [shard.first_key(lane.partition) for shard in lane.shards]
        firsts = [first for first in known if first is not None]
        if not firsts:
            return
        rows = _within(lane.earlier, hole)
        late = [entry for entry in self._late if entry.partition == lane.partition]
        # Rows from before the capture belong to no keys that it has seen.
        known = [*rows, *_within(late, (max(hole[0], min(firsts)), hole[1]))]
        if known:
            first = max(hole[0], min(*firsts, *(_span(entry)[0] for entry in known)))
            await self._publish_hole(lane, rows, first, hole[1])

    async def _publish_hole(
        self, lane: _Lane, rows: list[_Entry], first: int, last: int
    ) -> None:
        gaps = [
            replace(gap, keys=(max(gap.keys[0], first), min(gap.keys[1], last)))
            for gap in lane.earlier_gaps
        ]
        for shard in lane.shards:
            lost = _Entry("gap", shard.name, shard.done, lane.partition)
            marks = replace(shard.done, first=shard.first_key(lane.partition))
            for reason, *keys in _lacking(marks, first, last):
                gaps.append(replace(lost, keys=tuple(keys), reason=reason))
        for gap in gaps:
            if gap.keys[0] <= gap.keys[1]:
                self._declare(replace(gap, number=self._next_number))
        found = _Lane(lane.partition, lane.shards, held=deque(rows), pushed=first - 1)
        writer = self._new_writer()
        await self._write_lane(writer, found, last)
        facts = self._facts_for({})
        submission = await writer.flush()
        await self._desk.publish_live(self._reports(), [submission], facts, True)
        self._drop_facts(facts)
        self.counts["publications"] += 1
        _log().warning(
            "the journal of %r had records for the keys %s of the partition %r, which another "
            "capture has left out: they are published now, with what may be missing as gaps",
            self._dataset.id,
            [first, last],
            lane.partition,
        )

    async def _open_journal(self, directory: str) -> tuple[Journal, Recovered]:
        limit = self._config.unpublished_bytes
        self._stops_room = self._room_for_stops()
        room = self._note_room() + self._stops_room
        if 4 * room > limit:
            raise ConfigurationError(
                f"unpublished_bytes is {limit}, but the {len(self._shards)} live shards of the "
                f"dataset '{self._dataset.id}' need at least {4 * room} to note what is missing"
            )
        room = max(room, min(limit // _NOTE_SHARE, _NOTE_BYTES) + self._stops_room)
        give_up_at = time.monotonic() + self._config.lease_timeout
        while True:
            try:
                return await asyncio.to_thread(self._take_journal, Path(directory), limit, room)
            except JournalBusy:
                # The process before this one is about to end.
                if time.monotonic() > give_up_at:
                    raise
                await asyncio.sleep(0.1)

    def _journal_name(self, shards: Iterable[str]) -> str:
        """One journal for each group of shards of a dataset at one place."""
        names = [self._dataset.storage.location, repr(self._dataset.stream_id), *shards]
        return hashlib.sha256("\n".join(names).encode()).hexdigest()[:32]

    def _take_journal(self, directory: Path, limit: int, room: int) -> tuple[Journal, Recovered]:
        """Opens the journal of these shards. Earlier releases named it in the order in
        which the source listed them, so there can be others, each with records that
        nobody else has. They become a part of this one first."""
        path = directory / self._journal_name(self._shards)
        merged = path.with_suffix(".merged")
        others = [each for each in directory.glob("*") if each != path and self._is_own(each)]
        if others or merged.exists():
            with contextlib.ExitStack() as opened:
                self._unite(path, others, merged, limit, room, opened)
        return Journal.open(path, limit, room)

    def _is_own(self, path: Path) -> bool:
        """Whether an earlier release has made this journal for the same shards. Its state
        lists them in the order that its name was made of. One that was full before its
        first record has only a note, which does not say the order."""
        state = first_state(path)
        if state is not None:
            order = list(state.get("shards", ()))
            return sorted(order) == list(self._shards) and path.name == self._journal_name(order)
        note = last_note(path)
        if note is not None and not _from_note(note):
            # It has nothing at all.
            return any(path.name == self._journal_name(order) for order in self._listed)
        names = list(self._shards)
        if len(names) <= _MOST_ORDERED:
            return any(path.name == self._journal_name(o) for o in itertools.permutations(names))
        likely = [names, *self._listed]
        if any(path.name == self._journal_name(o) for each in likely for o in (each, each[::-1])):
            return True
        if path.suffix or (
            note is not None and not {entry.shard for entry in _from_note(note)} <= {*names}
        ):
            return False
        raise ConfigurationError(
            f"the journal {path} of an earlier release says what is missing, and it can be one "
            f"of the {len(names)} live shards of the dataset '{self._dataset.id}' or of another "
            "dataset with such shards. Its name depends on the order in which they were listed: "
            "open that dataset once with its shards in that order, or move the journal away if "
            "it is not needed"
        )

    def _unite(
        self,
        path: Path,
        others: list[Path],
        merged: Path,
        limit: int,
        room: int,
        opened: contextlib.ExitStack[None],
    ) -> None:
        """Leaves one journal with what several have. Until it is complete all of them
        stay as they are, and a crash at any moment loses nothing."""
        found = []
        for each in sorted([*others, *([path] if path.exists() else [])], key=last_written):
            journal, content = Journal.open(each, limit, room)
            opened.callback(journal.close)
            if content.state is not None or _from_note(content.note):
                found = [(e, c) for e, c in found if _has_rest(c)]
                found.append((each, content))
        if len(found) > 1 and not merged.exists():
            begun = path.with_suffix(".merging")
            shutil.rmtree(begun, ignore_errors=True)
            contents = [content for _, content in found]
            state, entries, owed, stops = self._joined_captures(contents)
            # What is open keeps all of it for a while, so there has to be room beside it.
            journal, _ = Journal.open(begun, limit // 2, room)
            try:
                journal.append([(entry.number, entry.encode()) for entry in entries], state)
                journal.note(_to_note(_joined(owed), stops))
            except JournalFull as error:
                raise ConfigurationError(
                    f"the journals {[str(each) for each, _ in found]} of the dataset "
                    f"'{self._dataset.id}' have to become one, which does not fit into half "
                    f"of unpublished_bytes, {limit}: raise it until their records are published"
                ) from error
            finally:
                journal.close()
            move(begun, merged)
        kept = merged if merged.exists() else found[0][0] if found else path
        for each in [*others, path]:
            if each != kept and each.exists():
                shutil.rmtree(each)
        if kept != path:
            move(kept, path)
            _log().info("the journal %s of %r is now %s", kept, self._dataset.id, path)

    def _joined_captures(
        self, found: list[Recovered]
    ) -> tuple[dict[str, Any], list[_Entry], list[_Entry], list[_Stop]]:
        """What captures after each other have left, each without knowing of the ones
        before, as if one had gone on: a state, the entries after it, the keys to read
        again, and what others had meanwhile."""
        parts = []
        dropped: dict[tuple[str, str], int] = {}
        for content in found:
            state, entries = self._what_counts(content)
            for pair, through in self._dropped_in(content, state, entries).items():
                dropped[pair] = max(through, dropped.get(pair, through))
            before = {name: _Marks(**marks) for name, marks in state["shards"].items()}
            parts.append((state, before, entries, _owed_in(content.note)))

        firsts: dict[str, int] = {}
        for _, before, entries, _ in parts:
            known = [*before.items(), *((entry.shard, entry.marks) for entry in entries)]
            for name, marks in known:
                if marks.first is not None:
                    firsts[name] = min(marks.first, firsts.get(name, marks.first))
        # How far each shard is with all of them so far. Nothing in them has ended it.
        done = {name: _Marks(first=firsts.get(name)) for name in self._shards}

        def follow(name: str, marks: _Marks) -> _Marks:
            both = done[name], marks
            highest, closed, clock = (
                max((v for m in both if (v := getattr(m, mark)) is not None), default=None)
                for mark in ("highest", "closed", "clock")
            )
            done[name] = _Marks(firsts.get(name), highest, closed, clock)
            return done[name]

        joined: list[_Entry] = []
        # Tells the rows of each journal from equal ones in the others, also later.
        marks_of = [f"{_EARLIER} {secrets.token_hex(8)}" for _ in parts]
        begun = {name: asdict(follow(name, marks)) for name, marks in parts[0][1].items()}
        for index, (state, before, entries, _) in enumerate(parts):
            is_last = index == len(parts) - 1
            # The shards that had begun before, but this capture did not know it. Most
            # often the table told it so, and then it has declared what was lost.
            gaps = events.gaps_among(state["facts"]).values()
            told = {gap.shard for gap in gaps if gap.reason == "restart"}
            told |= {e.shard for e in entries if (e.kind, e.reason) == ("gap", "restart")}
            unknown = {n for n, m in done.items() if (m.highest, m.closed) != (None, None)}
            unknown -= told if index else set(done)
            steps = [_Entry("close", name, marks) for name, marks in before.items() if index]
            for entry in [*steps, *entries]:
                name = entry.shard
                if name in unknown and entry.marks.first is not None:
                    unknown.discard(name)
                    joined += self._lost_between(name, done[name], entry.marks.first)
                reason = entry.reason
                if entry.kind == "rows" and not is_last:
                    reason = reason or marks_of[index]
                marks = follow(name, entry.marks)
                joined.append(replace(entry, marks=marks, reason=reason))
        joined = [replace(entry, number=number) for number, entry in enumerate(joined)]

        lanes: dict[str, int | None] = {}
        known: dict[str, int | None] = {}
        for partition in self._lanes:
            starts = [state["lanes"].get(partition) for state, *_ in parts]
            lanes[partition] = None if None in starts else min(starts)
            ends = [_known_in(state).get(partition) for state, *_ in parts]
            known[partition] = max((key for key in ends if key is not None), default=None)
        facts = joined_facts(*(_facts_in(state, known) for state, *_ in parts))
        state = {"shards": begun, "lanes": lanes, "known": known, **_noted(facts), "applied": 0}
        stops = [_Stop(0, *pair, through) for pair, through in dropped.items()]
        return state, joined, [entry for *_, owed in parts for entry in owed], stops

    def _lost_between(self, name: str, marks: _Marks, key: int) -> list[_Entry]:
        """What may be missing between two captures, of which the later one began with
        ``key`` and did not know of the one before."""
        if self._replayable:
            return [_Entry("rebase", name, marks, keys=(key, key))]
        keys = _least(marks.closed) + 1, key - 1
        if _least(marks.highest) > _least(marks.closed):
            keys = marks.highest, max(marks.highest, key - 1)
        gap = _Entry("gap", name, marks, keys=keys, reason="reconnect", complete=_LAST_KEY)
        partitions = self._shards[name].spec.partitions if keys[0] <= keys[1] else ()
        return [replace(gap, partition=partition) for partition in partitions]

    def _room_for_stops(self) -> int:
        """The length that a note needs if others take over every partition."""
        shards = self._shards.items()
        pairs = [(name, p) for name, shard in shards for p in shard.spec.partitions]
        return len(json.dumps([_Stop(_NEVER, *pair, events.BEFORE_ALL) for pair in pairs]))

    def _note_room(self) -> int:
        """The length of a note with the longest gap of every shard."""
        low = -(2**63)
        marks = _Marks(low, low, low, low, False)
        return len(
            _to_note(
                [
                    _Entry(
                        "gap",
                        name,
                        marks,
                        p,
                        keys=(low, low),
                        reason="reconnect",
                        note="9" * 6,
                        number=low,
                        complete=low,
                    )
                    for name, shard in self._shards.items()
                    for p in shard.spec.partitions
                ]
            )
        )

    def _what_counts(self, content: Recovered) -> tuple[dict[str, Any], list[_Entry]]:
        """The state in a journal and the entries after it, without what is not published
        of a partition that somebody else had meanwhile. For its shards there is only how
        far they were, and what they have lost of complete keys, which nobody else may
        know. With a history they begin anew: it is read again."""
        state = content.state or {"shards": {}, "lanes": {}, "facts": {}, "applied": 0}
        entries = [_Entry.decode(number, record) for number, record in content.records]
        noted = [entry for entry in _from_note(content.note) if entry.kind != "owed"]
        entries += [entry for entry in noted if entry.number >= state["applied"]]
        entries.sort(key=lambda entry: entry.number)
        begun = {stop.partition: stop.begun for stop in _stops_in(content.note)}
        lost = [partition for partition, number in begun.items() if 0 < number >= state["applied"]]
        if not lost:
            return state, entries

        def is_old(entry: _Entry) -> bool:
            # With a history there is only one partition, also where an entry names none.
            partition = DEFAULT_PARTITION if self._replayable else entry.partition
            return entry.number < begun.get(partition, 0)

        def without_rows(entry: _Entry) -> _Entry:
            if entry.kind == "gap" and entry.keys[0] <= entry.complete and not self._replayable:
                return replace(entry, keys=(entry.keys[0], min(entry.keys[1], entry.complete)))
            marks = _Marks() if self._replayable else entry.marks
            return _Entry("close", entry.shard, marks, number=entry.number)

        known = _known_in(state)
        facts = _facts_in(state, known)
        for partition in lost:
            facts = _without_partition(facts, partition)
        lanes = {name: key for name, key in state["lanes"].items() if name not in lost}
        found = {**state, "lanes": lanes, "known": known, **_noted(facts)}
        if self._replayable:
            found["shards"] = {}
        return found, [without_rows(entry) if is_old(entry) else entry for entry in entries]

    def _dropped_in(
        self, content: Recovered, state: dict[str, Any], entries: list[_Entry]
    ) -> dict[tuple[str, str], int]:
        """See :attr:`_Shard.dropped`, by shard and partition. While somebody else has a
        partition it is everything that comes. The last key is open if it is not complete,
        and like after every break that is declared with the next step of the shard. A
        history has what was dropped."""
        if self._replayable:
            return {}
        last = {name: _Marks(**marks) for name, marks in state["shards"].items()}
        last |= {entry.shard: entry.marks for entry in entries}
        found = {}
        for stop in _stops_in(content.note):
            through, marks = stop.dropped, last.get(stop.shard, _Marks())
            if stop.begun == _NEVER and marks.first is not None:
                through = max(_least(marks.closed), _least(marks.highest) - 1)
            if through is not None:
                found[stop.shard, stop.partition] = through
        return found

    def _still_missing(self, gap: _Entry) -> list[_Entry]:
        """What a gap in the journal still has to declare. Its keys after ``complete`` were
        not published when it came. By now they are only together with it, or by somebody
        else, who has them or says what is missing. Those before that key were published
        without it."""
        lane = self._lanes[gap.partition]
        covered, (first, last) = _least(lane.covered), gap.keys
        if covered <= gap.complete:
            return [replace(gap, complete=covered)]  # Nobody but this capture goes on.
        fresh = max(first, gap.complete + 1)
        cut = [(max(fresh, low), min(last, high)) for low, high in lane.holes]
        lane.earlier_gaps += [replace(gap, keys=keys) for keys in cut if keys[0] <= keys[1]]
        parts = (first, min(last, gap.complete)), (max(first, covered + 1), last)
        return [replace(gap, keys=keys) for keys in parts if keys[0] <= keys[1]]

    def _still_waiting_of(self, name: str, complete: int, text: str | None) -> _Waiting:
        """What a fact that an earlier capture has left still has to declare: a gap without
        the parts that were filled or are not missing any more."""
        gaps = events.gaps_among({name: text})
        if not gaps:
            return {name: (complete, text)}
        [gap] = gaps.values()
        keys, note = (gap.from_key, gap.to_key), str(gap.occurrence)
        entry = _Entry("gap", gap.shard, _Marks(), gap.partition, keys=keys, reason=gap.reason)
        parts = [replace(entry, note=note, complete=complete)]
        if gap.partition in self._lanes and gap.shard in self._shards:
            parts = self._still_missing(parts[0])
        found = {}
        for part in parts:
            missing = replace(gap, from_key=part.keys[0], to_key=part.keys[1])
            for left in missing.beyond(self._losses.filled):
                found[left.own_name] = part.complete, left.to_fact()
        return found

    def _recover(self, recovered: Recovered, rest: LiveRest) -> None:
        """Continues with what earlier captures have left, in the journal or not."""
        for stop in _stops_in(recovered.note):
            if stop.partition in self._lanes:
                self._lanes[stop.partition].begun = stop.begun
        noted = _from_note(recovered.note)
        self._owed = _owed_in(recovered.note)
        self._noted = [entry for entry in noted if entry.kind != "owed"]
        for partition, *keys in rest.spans:
            shard = self._lanes[partition].shards[0]
            owed = _Entry("owed", shard.name, _Marks(), partition=partition, keys=tuple(keys))
            self._owed.append(owed)
            self._is_owed_noted = False
        state, entries = self._what_counts(recovered)
        dropped = self._dropped_in(recovered, state, entries)
        for (name, partition), through in dropped.items():
            if name in self._shards:
                self._shards[name].dropped[partition] = through
        for name, marks in state["shards"].items():
            if name in self._shards:
                self._shards[name].done = _Marks(**marks)
        known = _known_in(state)
        firsts = {name: marks["first"] for name, marks in state["shards"].items()}
        firsts |= {entry.shard: entry.marks.first for entry in entries}
        for partition, lane in self._lanes.items():
            begun = lane.covered
            if begun is None:
                begun = state["lanes"].get(partition)
            if begun is not None and not self._replayable:
                lane.published = lane.pushed = begun
                lane.is_empty = lane.covered is None
                if known.get(partition) is None:
                    # It began while the table was empty, and somebody else has published
                    # since. So it did not say what it lacks before its first key.
                    for shard in lane.shards:
                        first, through = firsts.get(shard.name), shard.dropped.get(partition)
                        if first is not None and first - 1 > max(begun, _least(through)):
                            shard.dropped[partition] = first - 1
        left = [self._still_waiting_of(name, *fact) for name, fact in rest.facts.items()]
        self._left_facts = frozenset(name for facts in left for name in facts)
        left += [self._still_waiting_of(n, *f) for n, f in _facts_in(state, known).items()]
        self._facts = joined_facts(*left)
        for gap in events.gaps_among(_texts(self._facts)).values():
            self._losses.declare(gap)
        self._next_number = self._applied = state["applied"]
        self._declare_dropped()
        for entry in entries:
            self._next_number = entry.number + 1
            if entry.shard not in self._shards or (
                entry.partition and entry.partition not in self._lanes
            ):
                raise ConfigurationError(
                    f"the journal of the dataset '{self._dataset.id}' has records of the shard "
                    f"'{entry.shard}' and the partition '{entry.partition}', which are not "
                    "among its live shards any more"
                )
            self.counts["recovered_entries"] += 1
            for part in self._replayed(entry):
                self._apply(part, is_replayed=True)
        self._applied = self._next_number
        for lane in self._lanes.values():
            if lane.begun == _NEVER:
                lane.begun, self._are_stops_noted = self._next_number, False
        # An equal late row must not stand for one of these. Without an identity the late
        # ones are first: the table can have them from before a crash, and only after they
        # were added once more, which changes nothing then, is it sure that it does.
        compared = [rows for lane in self._lanes.values() for rows in self._to_compare(lane)]
        if self._identity:
            self._late[:0] = compared
        else:
            # The journal keeps the late rows until the others are compared.
            oldest = min((entry.number for entry in self._late), default=self._next_number)
            self._late += [replace(e, number=min(e.number, oldest)) for e in compared]
        if self._late:
            self._wake.set()  # They wait for nothing that is still to come.
        for shard in self._shards.values():
            # The connection is new, so nothing has ended.
            shard.done = replace(shard.done, ended=False)
            shard.marks = shard.done
            known = [_least(shard.marks.closed), _least(shard.marks.highest) - 1]
            shard.given = max(known)
            tolerance = round(self._config.clock_tolerance * 1e9)
            shard.clock = ShardClock(tolerance, maximum=shard.marks.clock)
        for lane in self._lanes.values():
            if any(lane.partition in shard.dropped for shard in lane.shards):
                self._advance(lane)  # What is declared is complete, whatever comes now.

    def _declare_dropped(self) -> None:
        """Declares what was dropped of the partitions that others had for a while, as far
        as nobody has published it. The journal knows this from its note and never has it
        as a record. So each capture finds what is still missing then, also after a crash.
        Where nothing is published, it depends on where the partition will begin."""
        for shard in self._shards.values():
            for partition, through in shard.dropped.items():
                lane = self._lanes[partition]
                gap = _Entry("gap", shard.name, shard.done, partition, reason="restart")
                if lane.published is not None and lane.published < through:
                    self._declare(replace(gap, keys=(lane.published + 1, through)))

    def _replayed(self, entry: _Entry) -> list[_Entry]:
        """What an entry of the journal still says."""
        if entry.kind != "gap":
            return [entry]
        close = _Entry("close", entry.shard, entry.marks, number=entry.number)
        return self._still_missing(entry) or [close]

    def _to_compare(self, lane: _Lane) -> list[_Entry]:
        """The recovered rows whose keys are published, as late ones that are compared with
        the table. All rows of a key are in one entry, in which each counts, and are stored
        at once. So a crash leaves all of them to compare again, or none. Another journal
        can have the same records once more, so its rows are entries of their own."""
        most = self._config.buffer_bytes // _ENTRY_SHARE
        journals: defaultdict[str, list[_Entry]] = defaultdict(list)
        for entry in lane.unsure:
            journals[entry.reason].append(entry)
        lane.unsure = []
        return [part for rows in journals.values() for part in _by_keys(rows, most)]

    # Shards

    async def _capture(self, shard: _Shard) -> None:
        """Keeps one connection of a shard going."""
        while True:
            worker = None
            try:
                tell = partial(self._hear, shard)
                context = LiveContext(shard.name, shard.spec, shard.clock, tell, self._stop)
                worker = self._dataset._producer.create_worker()
                worker.context = context
                has_room = partial(self._inbox.has_room_after, shard)
                await Paced(worker._initialize(), has_room)
                self.counts["retrieve_live_calls"] += 1
                async with (
                    closing(worker._retrieve_live(self._stop)) as source,
                    closing(paced(source, has_room)) as items,
                ):
                    async for item in items:
                        await self._receive(shard, context, item)
                if not self._stop.is_set():
                    self._inbox.tell((shard, "end", None))
                return
            except (ConfigurationError, InvalidInputError, TypeError):
                raise  # Another try would give the same.
            except Exception as error:
                shard.restarts += 1
                self.counts["worker_failures"] += 1
                _log().warning("the live shard %r failed: %s", shard.name, error, exc_info=True)
                self._log.add(events.Interrupted(shard.name, f"{type(error).__name__}: {error}"))
            finally:
                if worker is not None:
                    try:
                        await worker._close()
                    except Exception:
                        _log().exception("the live shard %r did not close", shard.name)
            await asyncio.sleep(self._config.restart_delay)
            # A source can fail before its first pause each time, and say something before.
            await self._inbox.has_room_after(shard)
            self._hear(shard, "connect", False)

    def _hear(self, shard: _Shard, kind: str, what: Any) -> None:
        if kind in ("close", "gap"):
            through_key = what[0] if kind == "close" else what[1]
            shard.given = max(through_key, _least(shard.given))
        if kind == "step":
            self._inbox.tell((shard, kind, what), _STEP_BYTES)
        else:
            self._inbox.say(shard, kind, what, self._replayable)

    async def _receive(self, shard: _Shard, context: LiveContext, item: Any) -> None:
        """Takes records from a source. It goes on at once, but after a record for
        complete keys only when that one is safe: nobody would miss it."""
        partition, rows = shard.spec.partitions[0], item
        if isinstance(item, LiveRows):
            partition, rows = item.partition, item.rows
            if partition not in shard.spec.partitions:
                raise InvalidInputError(
                    f"the shard '{shard.name}' gave records of the partition '{partition}', "
                    f"but it is declared for {list(shard.spec.partitions)}"
                )
        if _frames.last_key(rows) is None:
            return
        uses_clock, closed = context._gave(rows)
        if self._schema is None:
            if isinstance(rows, tuple):
                rows = _frames.rows_to_frame([rows])
            self._schema = await self._desk.open_table(_frames.infer_schema([rows]))
            if self._schema is None:
                raise ConfigurationError(
                    f"the first live record of the dataset '{self._dataset.id}' does not show "
                    "the type of every column: declare the schema"
                )
        for batch in (
            [_frames.record_to_batch(rows, self._schema)]
            if isinstance(rows, tuple)
            else _frames.to_batches(rows, self._schema)
        ):
            # All input counts, also what will find no room.
            self.counts["rows"] += batch.num_rows
            self.counts["bytes"] += batch.nbytes
            what = (partition, batch, uses_clock, closed)
            is_safe = asyncio.Event()
            if not self._may_be_late(shard, self._lanes[partition], *what[1:]):
                is_safe.set()
            covered = _least(self._lanes[partition].covered)
            await self._inbox.put((shard, "rows", (*what, is_safe)), batch.nbytes, covered)
            await is_safe.wait()

    def _may_be_late(
        self, shard: _Shard, lane: _Lane, batch: Any, uses_clock: bool, closed: int | None
    ) -> bool:
        """Whether some rows have keys that were complete before, or that the history
        may have published without them."""
        keys, given = _keys(batch), shard.given
        if not uses_clock:
            closed = max(int(keys.max()) - 1, events.BEFORE_ALL)
        if closed is not None:
            shard.given = max(closed, _least(given))
        is_unordered = not uses_clock and bool((keys[1:] < keys[:-1]).any())
        known_through = max(_least(given), lane.known_through, _least(lane.base))
        return is_unordered or int(keys.min()) <= known_through

    # The pump

    async def _pump(self) -> None:
        while True:
            taken = await self._inbox.take()
            is_last = taken[-1] is None
            entries = [entry for item in taken if item for entry in self._plan(*item)]
            # Only the last rows of a shard can wait for this.
            self._unsafe = {
                shard.name: what[-1] for shard, kind, what in filter(None, taken) if kind == "rows"
            }
            if self._journal is None and any(self._needs_history(entry) for entry in entries):
                # Before anybody sees them, and before the source goes on.
                self._arriving = entries
                await self._tell_rest()
                self._let_go_on(*self._unsafe)
            most = self._config.buffer_bytes // _ENTRY_SHARE
            if entries and not await self._accept(_merged(entries, most)):
                # What fits alone must not get lost with a group that does not.
                for entry in entries:
                    if not await self._accept([entry]) and not await self._accept_later(entry):
                        await self._overflow(entry)
            self._arriving = []
            self._let_go_on(*self._unsafe)
            self._wake.set()
            if is_last:
                return

    def _needs_history(self, entry: _Entry) -> bool:
        """Whether the history may be published without these rows."""
        if entry.kind != "rows":
            return entry.kind == "late"
        base = self._lanes[entry.partition].base
        return base is not None and int(_keys(entry.rows).min()) <= base

    def _let_go_on(self, *shards: str) -> None:
        """Tells the sources of these shards that what they gave is safe."""
        for shard in shards:
            if shard in self._unsafe:
                self._unsafe.pop(shard).set()

    def _still_captured(self, entry: _Entry) -> _Entry:
        """An entry as it is, or only how far its shard is if somebody else captures
        the partition now."""
        lane = self._lanes.get(entry.partition)
        if lane is None or lane.lost is None:
            return entry
        return _Entry("close", entry.shard, entry.marks, number=entry.number)

    def _plan(self, shard: _Shard, kind: str, what: Any) -> list[_Entry]:
        """What a step means for the keys that are complete."""
        entries: list[_Entry] = []
        shard.marks = replace(shard.marks, clock=shard.clock.maximum)

        def add(kind: str, **values: Any) -> None:
            entries.append(_Entry(kind, shard.name, shard.marks, **values))

        if kind == "said":
            shard.epoch += what.connects
            self.counts["reconnects"] += what.connects
            for first, last in what.breaks if self._replayable else ():
                add("rebase", keys=(first, min(last + 1, _LAST_KEY)))
            before, lost = shard.marks, []
            if not self._replayable:
                source = _Entry("gap", shard.name, before, reason="source")
                for keys, partition in itertools.product(what.gaps, shard.spec.partitions):
                    lost.append(replace(source, partition=partition, keys=keys))
                for first, through_key in what.breaks:
                    if first - 1 > events.BEFORE_ALL:
                        self._close(shard, first - 1)
                    shard.may_have_lost = True
                    lost += self._resume(shard, through_key + 1, through_key)
                    self._close(shard, through_key)
            # The keys are complete when all of the gaps are safe.
            lost.sort(key=lambda entry: entry.keys)
            entries += [replace(entry, marks=before) for entry in lost]
            shard.may_have_lost = what.may_have_lost
            if what.closed is not None:
                self._close(shard, what.closed, first=what.first)
                if self._replayable and what.gaps:
                    # One entry, so nobody takes the keys for complete, or publishes
                    # them, before it is known that the history has records for them.
                    [(_, last)] = what.gaps
                    add("rebase", keys=(last, last))
                else:
                    add("close")
        elif kind == "step":
            self.counts["clock_steps"] += 1
            name = f"clock-step/{shard.name}/{what.utc_ns}"
            add("note", note=name, reason=str(what.step_ns))
        elif kind == "end":
            highest = shard.marks.highest
            if highest is not None:
                if highest > _least(shard.marks.closed):
                    # A break may have cost others with the last key.
                    entries += self._resume(shard, highest)
                self._close(shard, highest)
            shard.marks = replace(shard.marks, ended=True)
            add("close")
        else:
            partition, batch, uses_clock, closed, _ = what
            entries += self._plan_rows(shard, partition, batch, uses_clock, closed)
        return entries

    def _plan_rows(
        self, shard: _Shard, partition: str, batch: Any, uses_clock: bool, closed: int | None
    ) -> list[_Entry]:
        import numpy as np

        keys = _keys(batch)
        marks, lane = shard.marks, self._lanes[partition]
        bounds = [bound for bound in (marks.closed, lane.covered) if bound is not None]
        is_late = keys <= max(bounds) if bounds else np.zeros(len(keys), dtype=bool)
        if not uses_clock:
            # In a sequence of keys a higher one completes those before it.
            is_late[1:] |= keys[1:] < np.maximum.accumulate(keys)[:-1]
            if marks.highest is not None:
                is_late |= keys < marks.highest
        entries = []
        if not is_late.all():
            entries += self._resume(shard, int(keys[~is_late].min()))
        for late in (True, False):
            chosen = is_late == late
            if not chosen.any():
                continue
            rows = batch if chosen.all() else batch.filter(_array(chosen))
            if not late:
                highest = int(keys[chosen].max())
                shard.marks = replace(
                    shard.marks,
                    highest=max(highest, _least(shard.marks.highest)),
                    first=_first(shard.marks.first, int(keys[chosen].min())),
                )
                through = closed if uses_clock else highest - 1
                if through is not None and through > events.BEFORE_ALL:
                    self._close(shard, through)
            position = (f"{shard.name}@{self._place(shard)}", shard.sequence)
            shard.sequence += rows.num_rows
            entries.append(
                _Entry(
                    "late" if late else "rows",
                    shard.name,
                    shard.marks,
                    partition=partition,
                    rows=rows,
                    position=position,
                )
            )
        return entries

    def _close(self, shard: _Shard, through_key: int, first: int | None = None) -> None:
        marks = shard.marks
        shard.marks = replace(
            marks,
            closed=max(through_key, _least(marks.closed)),
            first=_first(marks.first, first) if first is not None else marks.first,
        )

    def _resume(self, shard: _Shard, key: int, first: int | None = None) -> list[_Entry]:
        """After a break: declares what may be missing before the first new key,
        or reads it from the history. ``first`` is a key before it that is
        complete, if the shard says that before it has a record."""
        if not shard.may_have_lost:
            return []
        marks = shard.marks
        # Before the last record nothing was open. What the break has cost with its
        # key or later is still to be found out.
        shard.may_have_lost = (key if first is None else first) < _least(marks.highest)
        if self._replayable:
            # After the last key nothing comes that the history could be read up to.
            key = min(key, _LAST_KEY)
            keys = (key if first is None else first, key)
            return [_Entry("rebase", shard.name, marks, keys=keys)]
        if shard.may_have_lost:
            return []
        entries = []
        for partition in shard.spec.partitions:
            if self._lanes[partition].lost is not None:
                continue
            complete = max(_least(marks.closed), _least(self._lanes[partition].covered))
            if marks.highest is not None and marks.highest > complete:
                # Others with the last key may be missing as well.
                from_key, reason = marks.highest, "reconnect"
                to_key = max(from_key, key - 1)
            else:
                if complete == events.BEFORE_ALL:
                    continue
                from_key, to_key = complete + 1, key - 1
                reason = "reconnect" if marks.closed is not None else "restart"
            if from_key <= to_key:
                entries.append(
                    _Entry(
                        "gap",
                        shard.name,
                        marks,
                        partition=partition,
                        keys=(from_key, to_key),
                        reason=reason,
                    )
                )
        return entries

    async def _accept(self, entries: list[_Entry]) -> bool:
        """Applies entries that are safe. False if there is no room for them."""
        entries = [part for e in entries for part in self._counted(self._still_captured(e))]
        for number, entry in enumerate(entries, self._next_number):
            entry.number = number
        if not await self._keep(entries):
            return False
        self._next_number += len(entries)
        for entry in entries:
            self._apply(entry)
        await self._note_stops()
        await self._note_left()
        return True

    async def _accept_later(self, entry: _Entry) -> bool:
        """Another try after the keys that are complete before the entry are
        published. Its own ones are not, as long as nobody holds its rows."""
        done = self._shards[entry.shard].done
        if entry.kind != "rows" or entry.marks.closed is None:
            return False
        closed = min(entry.marks.closed, int(_keys(entry.rows).min()) - 1)
        if closed <= _least(done.closed):
            return False
        marks = replace(entry.marks, highest=done.highest, closed=closed)
        self._apply(replace(entry, kind="close", rows=None, marks=marks))
        self._next_number = entry.number + 1
        return await self._accept([entry])

    async def _keep(self, entries: list[_Entry]) -> bool:
        """Makes entries safe before anybody sees them. False if there is no
        room, also after a publication."""
        while not await self._store(entries):
            # Every segment of the journal begins with them.
            is_crowded = self._schema is not None and (
                self._facts_bytes() > self._config.unpublished_bytes // _FACTS_SHARE
            )
            if not self._late and not is_crowded and not any(
                lane.is_ready and _least(lane.watermark) > lane.published
                for lane in self._lanes.values()
            ):
                return False
            before = self._used_bytes()
            await (self._make_room() if is_crowded else self._publish_now())
            if self._used_bytes() >= before:
                return False
        return True

    async def _make_room(self) -> None:
        """Has everything published that can be, with every fact."""
        self._is_short_of_room = True
        await self._publish_now()
        self._is_short_of_room = False

    async def _store(self, entries: list[_Entry]) -> bool:
        if self._journal is None:
            size = sum(entry.rows.nbytes for entry in entries if entry.rows is not None)
            return size == 0 or self._held_bytes() + size <= self._config.unpublished_bytes
        records = [(entry.number, entry.encode()) for entry in entries]
        try:
            async with self._writing:
                await asyncio.to_thread(self._journal.append, records, self._state())
        except JournalFull:
            return False
        self.counts["journal_syncs"] += 1
        return True

    async def _overflow(self, entry: _Entry) -> None:
        """Goes on without records that do not fit."""
        entry = self._still_captured(entry)
        entry.number = self._next_number
        self._next_number += 1
        if entry.kind == "gap":
            await self._note_gap(entry)
            return
        if entry.kind not in ("rows", "late"):
            self._apply(entry)  # After a crash there is a gap instead.
            return
        self.counts["overflows"] += 1
        if self._replayable and entry.kind == "late":
            entry = await self._publish_apart(entry)
            if entry is None:
                return
        span = _span(entry)
        if self._replayable:
            # The history has everything, so nothing has to be held.
            self._shards[entry.shard].done = entry.marks
            lane = self._lanes[entry.partition]
            # Another shard can be further, and its rows are left to it as well.
            dropped = [int(_keys(held.rows).max()) for held in lane.held]
            lane.held.clear()
            lane.left = self._next_number
            lane.has_dropped = True
            self._rebase(lane, max(span[1], _least(lane.base), *dropped), span[0])
            # Only now, so nobody takes the keys for complete without the history.
            self._apply(replace(entry, kind="close", rows=None))
            await self._release_journal()
            return
        gap = replace(
            entry, kind="gap", rows=None, position=("", 0), keys=span, reason="overflow"
        )
        if not await self._accept([gap]):  # Most often there is room for that.
            gap.number = self._next_number
            self._next_number += 1
            await self._note_gap(gap)

    async def _publish_apart(self, entry: _Entry) -> _Entry | None:
        """Has late rows published for which there is no room. The history is not
        read again for keys that are complete or that others had published before
        this capture, so meanwhile nothing else is taken. Returns the rows whose
        keys are still to be read, or ``None``."""
        self._apply(replace(entry, kind="close", rows=None))
        lane = self._lanes[entry.partition]
        begun, complete = lane.readable_through, _least(lane.complete_through())
        if begun is None or complete <= begun:
            # Before its first publication ``begun`` can lie below the first key.
            complete = _least(lane.covered if lane.published is None else lane.published)
        complete = max(complete, _least(lane.covered))
        early = _through(entry, complete)
        if early.rows.num_rows:
            owed = replace(early, kind="owed", rows=None, position=("", 0), keys=_span(early))
            await self._change_owed(add=[owed])
            self._let_go_on(entry.shard)
            self._apart = _Apart(entry.number, _least(lane.complete_through()), owed)
            self._apply(early)
            self._hurry()
            while self._has_late(entry.number) and not self._stop.is_set():
                await self._cycled.wait()
                if lane.is_ready:
                    self._hurry()  # The keys before it may be published only now.
        return _beyond(entry, complete)

    async def _note_gap(self, gap: _Entry) -> None:
        """Declares a gap for which the journal has no room as a record. If its note
        has none either, nobody hears of the gap and nothing else is taken until the
        table has those before it, so a crash loses nothing that somebody was told."""
        for tries in itertools.count():
            if self._lanes[gap.partition].lost is not None:
                self._apply(gap)
                return
            parts = self._counted(gap)
            async with self._writing:
                is_noted = await self._write_note([*self._noted, *parts], self._owed)
                if is_noted:
                    self._noted = [*self._noted, *parts]
                    for part in parts:
                        self._apply(part)
            if is_noted:
                await self._note_stops()
                return
            if tries and self._stop.is_set():
                break
            if tries:
                await asyncio.sleep(self._config.retry_delay)
            await self._make_room()
        # Nobody listens any more, and the storage does not answer. What still comes is
        # little, and the next capture in the process of the desk declares it.
        self._is_short_of_room = True
        for part in self._counted(gap):
            lost = self._gap(part)
            _log().warning("neither the journal nor the table has %s yet", lost)
            self._apply(part)
            waiting = self._waiting_gaps(part).items()
            self._left_facts |= {n for n, g in waiting if g.loss == lost.loss and g.meets(lost)}

    async def _note_left(self) -> None:
        """Has the journal keep the gaps that only this process knows, as soon as its note has
        room. They wait for their keys already, so nothing else changes. What the note has
        already does not matter: it can be for fewer keys than it says, see :meth:`_what_counts`."""
        if self._journal is None or not self._left_facts:
            return
        async with self._writing:
            # Looked up anew for each one, since meanwhile it can be published, or filled in
            # part, and then what is left has another name.
            while left := self._left_gaps():
                complete, gap = next(iter(left.values()))
                entry = _Entry("gap", gap.shard, self._shards[gap.shard].done, gap.partition)
                entry = replace(entry, keys=(gap.from_key, gap.to_key), reason=gap.reason)
                entry = replace(entry, note=str(gap.occurrence), complete=complete)
                entry.number = self._next_number
                if not await self._write_note([*self._noted, entry], self._owed):
                    return
                self._noted = [*self._noted, entry]
                self._next_number = self._applied = entry.number + 1
                self._left_facts -= {
                    name
                    for name, (through, part) in self._left_gaps().items()
                    if through <= complete and not part.beyond([gap])
                }

    def _left_gaps(self) -> dict[str, tuple[int, events.Gap]]:
        """The gaps that only this process knows and its journal can keep, by name, and up to
        where the table can have their keys without them."""
        facts = {name: self._facts[name] for name in self._left_facts & self._facts.keys()}
        found = {}
        for name, gap in events.gaps_among(_texts(facts)).items():
            shard = self._shards.get(gap.shard)
            # The others are left to a capture that has their partition, shard and symbols. The
            # journal names no symbols. If the shard has more now, the gap is one of all of
            # them after a crash: too much is declared then, and not too little.
            if gap.partition in self._lanes and shard is not None:
                if not gap.beyond([replace(gap, symbols=shard.spec.symbols)]):
                    found[name] = facts[name][0], gap
        return found

    async def _write_note(self, gaps: list[_Entry], owed: list[_Entry]) -> bool:
        """Writes the note of the journal, in fewer words if there is not enough
        room. It has every gap as it is. False if there is no room for that, and then
        the one before stays. Keys to read again can be more than necessary. For the
        partitions that others take over there is always room."""
        stops = self._stops()
        most = self._journal.note_bytes - self._stops_room + len(json.dumps(stops))
        for shorten in (
            lambda: _to_note([*gaps, *owed], stops),
            lambda: _to_short_note(gaps, _joined(owed), stops),
            lambda: _to_short_note(_near_joined(gaps), _joined(owed), stops),
        ):
            if len(note := shorten()) <= most:
                await asyncio.to_thread(self._journal.note, note)
                return True
        return False

    def _stops(self) -> list[_Stop]:
        """What the journal has to know of the partitions that somebody else had."""
        return [
            _Stop(lane.begun, shard.name, lane.partition, shard.dropped.get(lane.partition))
            for lane in self._lanes.values()
            for shard in lane.shards
            if lane.begun or lane.partition in shard.dropped
        ]

    async def _note_stops(self) -> None:
        if self._journal is None or self._are_stops_noted:
            return
        async with self._writing:
            self._are_stops_noted = await self._write_note(self._noted, self._owed)
        if not self._are_stops_noted:
            raise StorageError(
                f"the journal of the dataset '{self._dataset.id}' has no room to note which "
                "partitions another process has taken over: raise unpublished_bytes"
            )

    async def _change_owed(
        self, add: Collection[_Entry] = (), drop: Collection[_Entry] = ()
    ) -> None:
        """Notes for which keys late rows may not be published. If this fails, only
        the end of the process loses it, so the capture goes on. For a partition that
        somebody else has now nothing is added."""
        async with self._writing:
            kept = [entry for entry in self._owed if not any(entry is gone for gone in drop)]
            added = [entry for entry in add if self._lanes[entry.partition].lost is None]
            self._owed = [*kept, *added]
        if self._journal is not None:
            await self._note_owed()
        # Only now, because until then nothing else has it.
        await self._tell_rest()

    async def _note_owed(self) -> None:
        async with self._writing:
            reason: object = "its note is full"
            try:
                self._is_owed_noted = await self._write_note(self._noted, self._owed)
            except StorageError as error:
                self._is_owed_noted, reason = False, error
            if not self._is_owed_noted:
                keys = [entry.keys for entry in self._owed]
                _log().warning("the journal does not say that %s are read again: %s", keys, reason)

    def _apply(self, entry: _Entry, is_replayed: bool = False) -> None:
        """Shows what is safe now, or was safe when an earlier capture ended."""
        entry = self._still_captured(entry)
        shard = self._shards[entry.shard]
        shard.done = entry.marks
        self._applied = max(self._applied, entry.number + 1)
        if self._replayable:
            for partition in shard.spec.partitions:
                self._join_history(self._lanes[partition])
        if entry.kind == "rows":
            lane = self._lanes[entry.partition]
            if not self._replayable and lane.published is not None:  # After a recovery only.
                early = _through(entry, lane.published)
                lane.earlier += _within([early], *lane.holes)
                # Others may have published the other keys without the rows.
                is_there = ~is_within(_keys(early.rows), lane.holes)
                if is_there.any():
                    lane.unsure.append(_only(early, is_there))
                entry = _beyond(entry, lane.published)
            if entry is not None:
                lane.held.append(entry)
                # In parts, because nobody can read less than one event.
                for part in _in_parts(entry, self._config.buffer_bytes // _ENTRY_SHARE):
                    self._log.add(events.Rows(part.partition, part.rows, part.shard))
        elif entry.kind == "late":
            self._late.append(entry)
            self.counts["late_rows"] += entry.rows.num_rows
            self._note_overlap(self._lanes[entry.partition], entry)
        elif entry.kind == "note":
            self._facts[entry.note] = (entry.complete, entry.reason)
        elif entry.kind == "gap":
            self._declare(entry, is_replayed)
        elif entry.kind == "rebase":
            for partition in shard.spec.partitions:
                self._rebase(self._lanes[partition], entry.keys[1], entry.keys[0])
        for partition in shard.spec.partitions:
            lane = self._lanes[partition]
            self._advance(lane)
            if lane.settling is not None:
                self._log.wake()  # The history may be read further now.

    def _declare(self, entry: _Entry, is_replayed: bool = False) -> None:
        gaps = [self._gap(entry)]
        if not is_replayed:
            gaps = self._losses.count(gaps[0])
            if entry.note and any(str(gap.occurrence) != entry.note for gap in gaps):
                self._hurry()  # It was filled just now, which the journal does not say.
                noted = [self._counted(e) if e is entry else [e] for e in self._noted]
                self._noted = [each for parts in noted for each in parts]
        for new in (part for gap in gaps for part in self._losses.declare(gap)):
            self._log.add(new)
            self.counts["gaps"] += 1
            self._note_loss(entry, new)

    def _note_loss(self, entry: _Entry, gap: events.Gap) -> None:
        """Has the next publication declare a gap."""
        # A gap that goes on stays one fact, if the table cannot have the new keys without it.
        for name, earlier in self._waiting_gaps(entry).items():
            kind = (earlier.reason, earlier.occurrence, earlier.to_key + 1)
            is_next = kind == (gap.reason, gap.occurrence, gap.from_key)
            if is_next and entry.complete < gap.from_key:
                gap = replace(earlier, to_key=gap.to_key)
                self._facts[name] = (self._facts[name][0], gap.to_fact())
                return
        self._facts = joined_facts(self._facts, {gap.own_name: (entry.complete, gap.to_fact())})

    def _counted(self, entry: _Entry) -> list[_Entry]:
        """A new loss in parts, each with its occurrence, so that they are still the
        same ones when the journal is read again."""
        if entry.kind != "gap":
            return [entry]
        lane = self._lanes[entry.partition]
        # What is published until the gap is safe is complete now. So is what may have been
        # published without an answer.
        complete = max(lane.known_through, _least(lane.complete_through()))
        parts = [
            replace(entry, keys=(gap.from_key, gap.to_key), note=str(gap.occurrence))
            for gap in self._losses.count(self._gap(entry))
        ]
        return [
            replace(e, complete=complete if e.keys[0] <= complete else events.BEFORE_ALL)
            for e in parts
        ]

    def _gap(self, entry: _Entry) -> events.Gap:
        symbols, occurrence = self._shards[entry.shard].spec.symbols, int(entry.note or 0)
        place = (entry.partition, entry.shard, *entry.keys)
        return events.Gap(*place, symbols, entry.reason, occurrence)

    def _waiting_gaps(self, entry: _Entry) -> dict[str, events.Gap]:
        """The gaps of a shard that are not published yet, by name."""
        return {
            name: gap
            for name, gap in self._gaps_of(entry.partition).items()
            if gap.shard == entry.shard
        }

    def _gaps_of(self, partition: str) -> dict[str, events.Gap]:
        """The same of all shards. The value says whose gap it is, since a name
        from an earlier release can stand for several."""
        gaps = events.gaps_among(_texts(self._facts))
        return {name: gap for name, gap in gaps.items() if gap.partition == partition}

    def _advance(self, lane: _Lane) -> None:
        """Moves a partition as far as all of its shards are complete."""
        through = lane.complete_through()
        if lane.lost is not None or through is None or through <= _least(lane.watermark):
            return
        if lane.published is None and not self._replayable:
            self._start_lane(lane, through)
            if lane.published is None:
                return
        lane.watermark = through
        if lane.base is None:
            self._log.add(events.Watermark(lane.partition, through))
        self._wake.set()

    def _start_lane(self, lane: _Lane, through: int) -> None:
        """Begins with the first key that any shard counts for. What was dropped before it
        is no part of the table."""
        known = {shard: shard.first_key(lane.partition) for shard in lane.shards}
        firsts = {shard: first for shard, first in known.items() if first is not None}
        # An earlier release can have left records in another journal.
        first = min([*firsts.values(), *(_span(entry)[0] for entry in lane.held)])
        if through < first - 1:
            return
        lane.floor = first
        lane.published = lane.pushed = first - 1
        lane.is_empty = True
        for shard, began in firsts.items():
            if began > first:
                entry = _Entry(
                    "gap",
                    shard.name,
                    shard.done,
                    partition=lane.partition,
                    keys=(first, began - 1),
                    reason="restart" if lane.partition in shard.dropped else "start",
                    number=self._next_number,
                )
                self._declare(entry)

    # Where the history ends and the live records begin

    def _join_history(self, lane: _Lane) -> None:
        """The history ends where the last of the shards has begun."""
        firsts = [shard.done.first for shard in lane.shards if shard.done.first is not None]
        if lane.published is not None or not firsts:
            return
        base = max([*firsts, _least(lane.covered)])
        if lane.base is None or base > lane.base:
            self._rebase(lane, base)

    def _note_overlap(self, lane: _Lane, entry: _Entry) -> None:
        """Records for keys that were published before this capture. While it is
        joining the history, those after them wait for their comparison too."""
        is_joining = lane.published is None or lane.base is not None
        if not self._replayable or not is_joining or lane.overlaps:
            return
        if int(_keys(entry.rows).min()) <= _least(lane.covered):
            lane.overlaps = True
            if lane.base is not None:
                self._log.add(events.Joined(lane.partition, lane.limit))

    def _rebase(self, lane: _Lane, base: int, first: int | None = None) -> None:
        """Leaves the keys up to ``base`` to the history. The capture begins at
        ``first`` if nothing has begun before."""
        if lane.published is not None and base <= lane.published:
            return
        begun = [shard.done.first for shard in lane.shards if shard.done.first is not None]
        begun += [first] if first is not None else []
        lane.floor = min([base, *begun, *([] if lane.base is None else [lane.floor])])
        lane.base = max(base, _least(lane.base))
        lane.met = max(lane.base, _least(lane.met))
        lane.left = self._next_number  # The history may have others besides.
        self._log.add(events.Joined(lane.partition, lane.limit))
        if lane.settling is None:
            lane.settling = asyncio.ensure_future(self._settle(lane))

    async def _settle(self, lane: _Lane) -> None:
        """Fills the history up to the base and compares the records that came
        live for the same keys."""
        try:
            while True:
                from_key = lane.floor if lane.published is None else lane.published + 1
                while (complete := _least(lane.complete_through())) < from_key:
                    if lane.has_ended():
                        complete = from_key - 1  # Nothing more becomes complete.
                        break
                    await self._log._news.wait()
                    from_key = lane.floor if lane.published is None else from_key
                base = min(lane.base, complete)
                if lane.has_ended():
                    lane.base = base  # Nothing comes for the keys after it.
                try:
                    # A contradiction must not make more keys complete.
                    await self._check_overlap(lane)
                    if from_key <= base:
                        await self._tell_rest()  # The history may not have the held rows.
                        await self._dataset.ensure_data(from_key, base)
                    earlier = [entry for entry in lane.held if _span(entry)[0] <= base]
                    missing = [await self._not_stored(_through(entry, base)) for entry in earlier]
                    if lane.overlaps:
                        await self._check_overlap(lane)
                except (StorageError, RetrievalError) as error:
                    if isinstance(error, _FINAL):
                        raise
                    self.counts["publication_failures"] += 1
                    _log().warning("the history up to %d is not there yet: %s", base, error)
                    await asyncio.sleep(self._config.retry_delay)
                    continue
                # Only now, because another try finds the same rows again. They stay
                # beside those of the same entries that an earlier part has left.
                self._late += [entry for entry in missing if entry is not None]
                self._settled(lane, base)
                if lane.base is None:
                    return
        except asyncio.CancelledError:
            raise
        except Exception as error:
            self._failure = error
            self._stop.set()

    def _settled(self, lane: _Lane, base: int) -> None:
        """The storage has everything up to a key."""
        is_beginning = lane.is_joining and not lane.has_dropped
        lane.published = max(base, _least(lane.published))
        # What the writer has of this partition ends before the new beginning.
        self._restart_writer()
        self._trim(lane)
        lane.left = self._next_number
        if lane.base == base:
            lane.base = lane.settling = None
            lane.has_dropped = lane.is_joining = lane.overlaps = False
        self._log.add(events.Reread(lane.partition, base, is_beginning))
        if lane.base is None and lane.watermark is not None:
            self._log.add(events.Watermark(lane.partition, lane.watermark))
        self._wake.set()

    async def _check_overlap(self, lane: _Lane) -> None:
        """Compares live records with keys that were published before."""
        if lane.covered is None:
            return
        snapshot = await self._dataset._snapshot()
        late = [entry for entry in self._late if entry.partition == lane.partition]
        for entry in [*lane.held, *late]:
            early = _through(entry, lane.covered)
            if not early.rows.num_rows:
                continue
            keys = _keys(early.rows)
            if not snapshot.find_gaps(int(keys.min()), int(keys.max()), [lane.partition]):
                await self._not_stored(early)

    async def _not_stored(self, entry: _Entry) -> _Entry | None:
        """The rows of an entry that are not published yet. Their keys are. With an
        identity a record is there once, so the entry is also compared with itself, and
        it makes no difference which rows came together. Without one each row counts."""
        snapshot = await self._dataset._snapshot()
        stored: Counter[Any] = Counter()
        # An earlier release can have stored several contents of one record. Then nothing
        # says which one is right, so whatever comes contradicts them, as in a fill.
        contents: defaultdict[Any, set[Any]] = defaultdict(set)
        for keys in covered_parts(snapshot, entry.partition, *_span(entry)):
            async with closing(snapshot.read_batches(*keys, [entry.partition])) as scan:
                async for batch in scan:
                    for name, row in row_names(batch.rows, self._identity):
                        stored[name] += 1
                        contents[name].add(row)
        fresh, conflicts, places = [], [], {}
        if entry.reason == _EARLIER:
            stored.subtract(self._placed[entry.partition].values())
        for index, (name, row) in enumerate(row_names(entry.rows, self._identity)):
            is_new = stored[name] <= 0
            fresh.append(is_new)
            if is_new and self._identity:
                stored[name] = 1
                contents[name].add(row)
            elif self._identity and contents[name] != {row} and not (
                entry.reason == _EARLIER and row in contents[name]  # It is what was stored.
            ):
                conflicts.append(name)
                places[name] = index
            elif not is_new and not self._identity:
                stored[name] -= 1
        lane = self._lanes[entry.partition]
        met = max(_least(lane.covered), _least(lane.met))
        new = [name for name in conflicts if _conflict_fact(entry, name) not in snapshot.facts]
        # What is read again meets nothing: the history itself was corrected since.
        is_meeting = self._replayable and entry is not self._again
        if is_meeting and any(name[0] <= met for name in conflicts):
            await self._refuse_conflicts(entry, conflicts, new)
        for name in new:
            self._note_conflict(entry, name, places[name])
        if not any(fresh):
            return None
        return entry if all(fresh) else _only(entry, fresh)

    async def _refuse_conflicts(
        self, entry: _Entry, names: list[Any], new: list[Any]
    ) -> None:
        """The history and the live input contradict each other where they meet,
        so nobody can say which of them the next records follow. The capture
        fails, and so does every later one that gets the same contradiction. The
        table keeps what is published and says what there was besides. ``new``
        are the records for which it does not say so yet."""
        self.counts["conflicting_records"] += len(names)
        if new:
            facts = {_conflict_fact(entry, name): entry.position[0] for name in new}
            await self._desk.publish_live(self._reports(), [], facts)
        raise ConflictingContentError(
            f"the history of the dataset '{self._dataset.id}' and its live shard "
            f"'{entry.shard}' have different contents for the record {names[0]} of the "
            f"partition '{entry.partition}'"
            + (f" and for {len(names) - 1} more" if names[1:] else "")
        )

    def _note_conflict(self, entry: _Entry, name: Any, index: int) -> None:
        """What is published stays, and the table says that there was more. ``index`` is
        that of the row, because the rows of one entry can be from several connections."""
        source, _, _ = _at(entry, [index]).positions[0].rpartition(".")
        _log().warning(
            "the connection %r gave the record %s of the partition %r with a content that "
            "differs from the published one, which stays",
            source,
            name,
            entry.partition,
        )
        self.counts["conflicting_records"] += 1
        self._facts[_conflict_fact(entry, name)] = (events.BEFORE_ALL, source)

    @property
    def _identity(self) -> tuple[str, ...]:
        return self._dataset._producer.identity

    # Publication

    async def _publish_all(self) -> None:
        """Publishes complete keys when there is enough or it is time."""
        has_tried = False
        while True:
            deadline = None
            if self._writer is not None:
                deadline = await self._writer.time_to_deadline()
            if deadline == 0 and has_tried:
                deadline = None  # Only new rows can change anything.
            has_tried = deadline == 0
            retry = self._config.retry_delay if self._waits_for_reads else None
            waits = [w for w in (deadline, retry, self._time_to_facts()) if w is not None]
            try:
                async with asyncio.timeout(min(waits, default=None)):
                    await self._wake.wait()
            except TimeoutError:
                pass
            self._wake.clear()
            is_last, is_urgent = self._is_drained, self._is_urgent or self._is_drained
            self._is_urgent, self._is_cycling = False, True
            await self._tell_rest()
            try:
                await self._cycle(is_urgent)
                await self._publish_late()
                await self._publish_facts(is_urgent)
            except StorageError as error:
                if isinstance(error, FencedError) and await self._stop_lane(error):
                    # The cycle goes on, so whoever waits for it finds the others published.
                    self._restart_writer()
                    self._hurry()
                    continue
                if isinstance(error, _FINAL):
                    raise
                self.counts["publication_failures"] += 1
                _log().warning("a live publication failed: %s", error)
                self._restart_writer()
                if is_last:
                    return  # The journal has it, or the next capture gets it.
                self._finish_cycle()
                await asyncio.sleep(self._config.retry_delay)
                self._wake.set()
                continue
            await self._tell_rest()
            self._finish_cycle()
            if is_last:
                return
            if all(shard.done.ended for shard in self._shards.values()):
                if self._is_empty():
                    self._has_ended = True
                    self._log.add(events.Ended(tuple(self.partitions)))
                    await self._stop.wait()
                    return
                if self._due_facts() or any(
                    lane.is_ready and lane.waits for lane in self._lanes.values()
                ):
                    self._hurry()

    async def _stop_lane(self, error: FencedError) -> bool:
        """Ends the capture of the partition whose role somebody else has now. What is
        not published of it can never be, so it is dropped. Only what was lost of published
        keys is kept for the next capture that has the partition, since nobody else may know
        of it. False if nothing goes on here: it was not a role, or the last one."""
        going = {live_role(p): lane for p, lane in self._lanes.items() if lane.lost is None}
        lane = going.pop(error.role, None)
        if lane is None:
            return False
        lane.lost = error
        self._log.wake()

        def is_own(entry: _Entry) -> bool:
            return entry.partition == lane.partition

        async with self._writing:
            lane.begun, self._are_stops_noted = _NEVER, False
            self._owed = [entry for entry in self._owed if not is_own(entry)]
        # In one step with the keys to read again, whose rows are dropped too, and before
        # any are. Until then the next capture finds all of it in the journal.
        await self._note_stops()
        dropped = [*lane.held, *lane.earlier, *lane.unsure, *filter(is_own, self._late)]
        lane.held, lane.earlier, lane.unsure = deque(), [], []
        self._late = [entry for entry in self._late if not is_own(entry)]
        self._placed.pop(lane.partition, None)
        self._facts = _without_partition(self._facts, lane.partition)
        self._left_facts = self._left_facts.intersection(self._facts)
        spans = [_span(entry) for entry in dropped]
        _log().warning(
            "another process captures the partition %r of %r now, so %s: %s",
            lane.partition,
            self._dataset.id,
            f"{sum(entry.rows.num_rows for entry in dropped)} records with the keys "
            f"{[min(low for low, _ in spans), max(high for _, high in spans)]} are dropped"
            if spans
            else "it ends here with nothing to drop",
            error,
        )
        await self._release_journal()
        return bool(going)

    def _is_empty(self) -> bool:
        waits = self._late or self._again or self._due_owed() or self._due_facts()
        return not waits and all(
            lane.base is None and not lane.waits for lane in self._lanes.values()
        )

    async def _give_way(self, submission: _core.Submission) -> bool:
        """Leaves the keys to the history that somebody has filled meanwhile."""
        self._restart_writer()
        covered = await self._desk.covered(self.partitions)
        for partition, interval, _ in submission.parts:
            through = _least(covered.get(partition))
            if through < interval.as_closed()[0]:
                return False
            self._rebase(self._lanes[partition], through)
        return True

    def _hurry(self) -> None:
        self._is_urgent = True
        self._wake.set()

    def _finish_cycle(self) -> None:
        self._is_cycling = False
        self._cycles += 1
        self._tell_cycled()

    def _tell_cycled(self) -> None:
        self._cycled.set()
        self._cycled = asyncio.Event()

    async def _publish_now(self) -> None:
        """Has everything that is complete published, or finds that it fails."""
        # The cycle that may be under way does not have everything.
        until = self._cycles + (2 if self._is_cycling else 1)
        while self._cycles < until:
            self._hurry()
            await self._cycled.wait()
        await self._release_journal()

    def _restart_writer(self) -> None:
        """Leaves the files of a writer behind, whose rows are still held."""
        self._look_at_writer()  # For the peak.
        self._writer = None
        for lane in self._lanes.values():
            lane.pushed = lane.published
            lane.is_assigned = False

    async def _cycle(self, is_urgent: bool) -> None:
        for lane in self._lanes.values():
            if lane.is_ready and _least(lane.watermark) > lane.pushed:
                await self._write(lane)
        writer = self._writer
        if writer is None:
            return
        submission = await (writer.flush() if is_urgent else writer.poll())
        # Meanwhile the history may have got there, and a new writer begins.
        if submission is not None and self._writer is writer:
            await self._commit(submission)

    async def _write(self, lane: _Lane) -> None:
        through = lane.watermark
        if self._writer is None:
            if self._schema is None:
                self._schema = await self._desk.open_table(None)
                if self._schema is None:
                    return  # Nothing but proofs of emptiness so far.
            self._writer = self._new_writer()
        await self._write_lane(self._writer, lane, through)

    def _new_writer(self) -> _core.BatchWriter:
        generation = next(iter(self._attempts.values())).generation
        number = LIVE_ATTEMPTS + self._attempt_base() + self._writers
        self._writers += 1
        return _core.BatchWriter(
            self._dataset.storage,
            self._dataset.stream_id,
            self._schema,
            _core.AttemptId(generation, number),
            writer=self._writer_id,
            key_column=_frames.KEY,
            publish=self._dataset.publish_config,
        )

    async def _write_lane(self, writer: _core.BatchWriter, lane: _Lane, through: int) -> None:
        after, is_assigned = lane.pushed, lane.is_assigned
        lane.pushed, lane.is_assigned = through, True
        rows = _in_order(lane, after, through, self._shards)
        places = {
            shard.name: f"{self._place(shard)}.{shard.sequence}"
            for shard in lane.shards
        }
        position = json.dumps(places, sort_keys=True)
        if not is_assigned:
            scope = _core.computation_scope(self._dataset.stream_id, lane.partition)
            await writer.assign(lane.partition, scope, after + 1)
        if rows is not None:
            await writer.push(lane.partition, rows)
        await writer.prove(lane.partition, through, source_position=position)

    def _place(self, shard: _Shard) -> str:
        """The name of a connection, which no other process has given to one of its own."""
        attempt = self._attempts[shard.name]
        return f"{self._writer_id}.{attempt.generation}.{attempt.attempt}.{shard.epoch}"

    def _attempt_base(self) -> int:
        """Numbers for the files of this hub that no other one uses."""
        return min(attempt.attempt for attempt in self._attempts.values()) << 20

    def _reports(self) -> dict[str, ShardReport]:
        return {
            shard.name: ShardReport(self._attempts[shard.name], shard.epoch, shard.through_key)
            for shard in self._shards.values()
        }

    async def _commit(self, submission: _core.Submission) -> None:
        ends = {name: interval.as_closed()[1] for name, interval, _ in submission.parts}
        facts = self._facts_for(ends)
        try:
            version = await self._desk.publish_live(self._reports(), [submission], facts)
        except ConflictingContentError:
            self.counts["conflicts"] += 1
            if not self._replayable or not await self._give_way(submission):
                raise
            return
        # Without a pause, so that who attaches finds a gap here or in the table.
        self._drop_facts(facts)
        for partition, end in ends.items():
            lane = self._lanes[partition]
            lane.published, lane.is_empty = max(end, _least(lane.published)), False
            self._trim(lane)
            self._log.add(events.Published(partition, lane.published, version))
        self.counts["publications"] += 1
        await self._forget_published()
        await self._release_journal()

    def _drop_facts(self, published: Mapping[str, str | None]) -> None:
        """Forgets what the table has now. The rest of a gap still waits."""
        gaps = events.gaps_among(published)
        for name, text in published.items():
            if name in gaps:
                # Somebody can have filled its first keys meanwhile, which changes the name.
                names = [name] if name in self._facts else self._gaps_of(gaps[name].partition)
                for each in names:
                    self._replace_gap(each, [gaps[name]])
            elif name in self._facts and self._facts[name][1] == text:
                del self._facts[name]

    def _replace_gap(self, name: str, known: Collection[events.Gap]) -> None:
        """Leaves only those parts of a gap waiting that are not known."""
        complete, text = self._facts[name]
        [gap] = events.gaps_among({name: text}).values()
        left = gap.beyond(known)
        if left == [gap]:
            return
        del self._facts[name]
        parts = {part.own_name: (complete, part.to_fact()) for part in left}
        self._facts = joined_facts(self._facts, parts)
        if name in self._left_facts:
            self._left_facts = self._left_facts - {name} | {part.own_name for part in left}

    async def _forget_published(self) -> bool:
        """Takes gaps from the note that the table has now. Whether there are any."""
        done = [entry for entry in self._noted if not self._is_waiting(entry)]
        if done:
            async with self._writing:
                self._noted = [entry for entry in self._noted if entry not in done]
                await self._write_note(self._noted, self._owed)
        return bool(done)

    def _facts_for(self, ends: Mapping[str, int]) -> dict[str, str | None]:
        """The facts for a version in which partitions go up to ``ends``, and the others as
        far as they do now. A gap in later keys waits for them, because somebody else can
        still publish them with their records. Only if the journal needs its room is it
        declared at once."""
        found = {}
        for name, (_, text) in self._facts.items():
            if events.is_of_others(name, text, self._lanes):
                continue  # The journal has it from a capture with more partitions.
            if text is not None and name.startswith(events.GAPS):
                gap = events.Gap.from_fact(text)
                lane, through = self._lanes[gap.partition], _LAST_KEY
                if not self._is_short_of_room:
                    through = events.BEFORE_ALL if lane.is_empty else lane.known_through
                    through = max(through, _least(ends.get(gap.partition)))
                if lane.lost is not None or gap.from_key > through:
                    continue
                if gap.to_key > through:
                    text = replace(gap, to_key=through).to_fact()
            found[name] = text
        return found

    def _due_facts(self) -> dict[str, str | None]:
        """The facts that wait for no new keys: contradictions, steps of a clock, and gaps
        among published keys. Without a table there is nothing yet that they could belong
        to."""
        return {} if self._schema is None else self._facts_for({})

    def _time_to_facts(self) -> float | None:
        if self._facts_since is None:
            return None
        waited = time.monotonic() - self._facts_since
        return max(0.0, self._dataset.publish_config.flush_interval - waited)

    async def _publish_facts(self, is_urgent: bool) -> None:
        """Publishes facts that no new keys have taken along in time. The journal
        forgets the gaps that are published or were filled."""
        facts = self._due_facts()
        if facts and self._facts_since is None:
            self._facts_since = time.monotonic()
        if facts and not is_urgent and self._time_to_facts():
            facts = {}
        elif facts:
            await self._desk.publish_live(self._reports(), [], facts)
            self._drop_facts(facts)
            self._facts_since = None
        else:
            self._facts_since = None
        if await self._forget_published() or facts:
            await self._release_journal()

    def _is_waiting(self, gap: _Entry) -> bool:
        """Whether something of a noted gap still has to get into the table."""
        lost = self._gap(gap)
        return lost.beyond(self._waiting_gaps(gap).values()) != [lost]

    async def _publish_late(self) -> None:
        self._waits_for_reads = False
        for entry in list(self._late):
            lane = self._lanes[entry.partition]
            # The others belong to a version after the one with their keys.
            waits = _keys(entry.rows) > lane.known_through
            if waits.all() or (waits.any() and not self._replayable):
                continue  # Without a history the positions of all rows name them.
            # Asked first, so that what ends just now is in the version after it.
            reads = await self._desk.being_read(*_span(entry)) if self._replayable else []
            is_covered = _is_covered(await self._dataset._snapshot(pins=False), entry) & ~waits
            if is_covered.any():
                await self._add_late(_only(entry, is_covered))
            is_open = ~is_covered & ~waits
            if is_open.any():
                waits[is_open] = self._still_waiting(lane, _only(entry, is_open), reads)
                if not self._replayable:
                    await self._note_left_out(_only(entry, is_open))
            if waits.any():
                self._replace_late(entry, [_only(entry, waits)])
                continue
            if self._apart is not None and self._apart.number == entry.number:
                await self._change_owed(drop=[self._apart.owed])
                self._apart = None
            self._replace_late(entry, [])
            await self._release_journal()
        if not any(entry.reason == _EARLIER for entry in self._late):
            self._placed.clear()
        if self._again is not None:
            await self._add_late(self._again)
            self._again = None

    async def _note_left_out(self, entry: _Entry) -> None:
        """The journal forgets these late rows now. If it has others before published keys,
        the next capture publishes those keys, and may not call the ones of these complete."""
        dropped, (_, last) = self._shards[entry.shard].dropped, _span(entry)
        async with self._writing:
            dropped[entry.partition] = max(last, dropped.get(entry.partition, last))
            self._are_stops_noted = False
        await self._note_stops()

    def _replace_late(self, entry: _Entry, left: list[_Entry]) -> None:
        """Forgets what was done of some late rows, and nothing that came meanwhile."""
        index = next(index for index, late in enumerate(self._late) if late is entry)
        self._late[index : index + 1] = left

    def _has_late(self, number: int) -> bool:
        return any(entry.number == number for entry in self._late)

    async def _add_late(self, entry: _Entry) -> None:
        """Adds rows to published keys, unless they are there."""
        fresh: _Entry | None = entry
        if self._replayable or self._identity or entry.reason == _EARLIER:
            fresh = await self._not_stored(entry)
        if fresh is None:
            return
        fresh = _sorted(fresh)
        version = await self._desk.revise(
            self._reports(), entry.partition, fresh.rows, fresh.positions
        )
        self.counts["revisions"] += 1
        self._log.add(events.Revised(entry.partition, version))
        if entry.reason != _EARLIER and not self._identity:
            self._leave_out(entry)

    def _leave_out(self, entry: _Entry) -> None:
        """Remembers late rows that were added, if others with their keys are still to be
        compared with the table: these stand for none of the others."""
        import numpy as np

        waiting = [e for e in self._late if e.reason == _EARLIER and e.partition == entry.partition]
        if waiting:
            keys = np.concatenate([_keys(each.rows) for each in waiting])
            same = _only(entry, np.isin(_keys(entry.rows), keys))
            names = (name for name, _ in row_names(same.rows, self._identity))
            self._placed[entry.partition].update(zip(same.positions, names, strict=True))

    def _still_waiting(self, lane: _Lane, entry: _Entry, reads: list[tuple[int, int]]) -> Any:
        """Which of these late rows, whose keys the table does not have, wait until
        it has them. The history gives the others when somebody begins to read
        their keys. A source without history was not captured then, and the table
        does not say that these keys are complete."""
        import numpy as np

        keys = _keys(entry.rows)
        is_apart = self._apart is not None and self._apart.number == entry.number
        # Without a record or a mark of the live input it begins nowhere. After its
        # end nothing here publishes these keys any more.
        is_over = lane.base is None and lane.has_ended()
        if not (lane.is_ready or is_apart or is_over):
            return np.ones(len(keys), dtype=bool)
        if self._replayable:
            # Who reads these keys already may be past the rows.
            chosen = is_within(keys, reads)
            self._waits_for_reads |= bool(chosen.any())
            if lane.base is not None:
                # The capture is about to read these, and no others before the pump
                # goes on.
                through = min(lane.base, self._apart.complete)
                chosen |= (keys >= lane.floor) & (keys <= through)
            return chosen
        _log().warning(
            "the shard %r gave late records for the keys %s of the partition %r, which were "
            "not captured, so they are left out",
            entry.shard,
            list(_span(entry)),
            entry.partition,
        )
        return np.zeros(len(keys), dtype=bool)

    # What an earlier capture could not publish

    def _due_owed(self) -> list[tuple[_Entry, int]]:
        """The keys to read again now, each time up to the last published one. Those
        after it wait until they are published, or until nothing more comes: then what
        is still not published is left to the history. The keys of the late rows that
        the pump waits for are read only if the capture ends before they are published.
        Those of a partition that is not captured here stay in the note of the journal."""
        if self._apart is not None:
            return []
        due = []
        for entry in self._owed:
            if (lane := self._lanes.get(entry.partition)) is None:
                continue
            first, last = entry.keys
            is_over = lane.has_ended() and lane.base is None and not lane.waits
            through = last if is_over else min(last, lane.known_through)
            if first <= through:
                due.append((entry, through))
        return due

    async def _pay_owed(self) -> None:
        """Reads keys again that may be published without their late rows."""
        if self._owed and not self._is_owed_noted:
            await completed(self._change_owed())
        while not self._stop.is_set():
            cycled = self._cycled
            for owed, through in self._due_owed():
                first, last = owed.keys
                try:
                    await self._read_owed(replace(owed, keys=(first, through)))
                except (StorageError, RetrievalError) as error:
                    self.counts["publication_failures"] += 1
                    _log().warning("the keys %s are not read again yet: %s", owed.keys, error)
                    await asyncio.sleep(self._config.retry_delay)
                    break
                left = [replace(owed, keys=(through + 1, last))] if through < last else []
                await completed(self._change_owed(add=left, drop=[owed]))
                self._hurry()  # The source may have ended meanwhile.
            else:
                await cycled.wait()

    async def _read_owed(self, owed: _Entry) -> None:
        source = f"{owed.shard}@{self._place(self._shards[owed.shard])}"
        # Who reads some of these keys already may be past the rows. Whoever begins
        # later gets them.
        while await self._desk.being_read(*owed.keys):
            await asyncio.sleep(self._config.retry_delay)
        snapshot = await self._dataset._snapshot()
        for keys in covered_parts(snapshot, owed.partition, *owed.keys):
            async with closing(self._read_history(*keys)) as parts:
                async for rows in parts:
                    self._again = replace(
                        owed, kind="late", rows=rows, position=(f"{source}/again", self._reread)
                    )
                    self._reread += rows.num_rows
                    self._wake.set()
                    while self._again is not None:
                        await self._cycled.wait()

    async def _read_history(self, from_key: int, to_key: int) -> AsyncIterator[pa.RecordBatch]:
        """The history of some keys, in parts of whole keys."""
        import pyarrow as pa

        def joined() -> pa.RecordBatch:
            [batch] = pa.Table.from_batches(held).combine_chunks().to_batches()
            return batch

        most, held = self._config.buffer_bytes // _ENTRY_SHARE, []
        try:
            async with closing(read_again(self._dataset, from_key, to_key, self._stop)) as items:
                async for item in items:
                    if _frames.last_key(item) is None:
                        continue
                    if isinstance(item, tuple):
                        held.append(_frames.record_to_batch(item, self._schema))
                    else:
                        held += _frames.to_batches(item, self._schema)
                    if sum(batch.nbytes for batch in held) < most:
                        continue
                    batch = joined()
                    keys = _keys(batch)
                    if whole := int((keys < keys[-1]).sum()):
                        yield batch.slice(0, whole)
                        held = [batch.slice(whole)]
        except Exception as error:
            raise RetrievalError(
                f"the history of the dataset '{self._dataset.id}' from {from_key} to {to_key} "
                f"cannot be read again: {type(error).__name__}: {error}",
                self._dataset.id,
                DEFAULT_PARTITION,
                from_key - 1,
            ) from error
        if held:
            yield joined()

    def hint(self, partition: str, version: int, filled: Collection[events.Gap] = ()) -> None:
        """Tells the subscribers that somebody has added late rows. They may have
        ``filled`` gaps. What is lost with these keys from now on is a new loss."""
        if filled:
            for gap in filled:
                self._losses.fill(gap)
            for name in self._gaps_of(partition):
                self._replace_gap(name, filled)
            self._wake.set()  # The journal does not need its note any more.
        self._log.add(events.Revised(partition, version))

    # What is held

    def _trim(self, lane: _Lane) -> None:
        held = [_beyond(entry, lane.published) for entry in lane.held]
        gone = [old.number for old, new in zip(lane.held, held, strict=True) if new is not old]
        lane.left = max([lane.left, *gone])
        lane.held = deque(entry for entry in held if entry is not None)

    def _held_bytes(self) -> int:
        held = [entry for lane in self._lanes.values() for entry in lane.held]
        return sum(entry.rows.nbytes for entry in [*held, *self._late])

    def _used_bytes(self) -> int:
        if self._journal is None:
            return self._held_bytes()
        return self._journal.size + self._facts_bytes()

    def _facts_bytes(self) -> int:
        """How much room the facts take in the journal."""
        if self._journal is None:
            return 0
        facts = _noted(self._facts)
        texts = sum(len(name) + len(text or "") for name, text in facts["facts"].items())
        return texts + sum(len(name) for name in facts["complete"])

    def _state(self) -> dict[str, Any]:
        return {
            "shards": {shard.name: asdict(shard.done) for shard in self._shards.values()},
            "lanes": {lane.partition: lane.published for lane in self._lanes.values()},
            **_noted(self._facts),
            "applied": self._applied,
        }

    async def _release_journal(self) -> None:
        if self._journal is None:
            return
        async with self._writing:
            held = [entry for lane in self._lanes.values() for entry in lane.held]
            needed = [entry.number for entry in [*held, *self._late]]
            oldest = min(needed, default=self._applied)
            await asyncio.to_thread(self._journal.release, oldest, self._state())


def groups_as_listed(shards: Mapping[str, LiveShard]) -> list[dict[str, LiveShard]]:
    """The shards in groups that have no partition in common. Only the shards of
    one partition have to be watched together. The order in a group depends on the one
    of all shards, and journals of earlier releases are named by it."""
    groups: list[tuple[set[str], dict[str, LiveShard]]] = []
    for name, shard in shards.items():
        partitions, members = set(shard.partitions), {name: shard}
        others = []
        for group in groups:
            if group[0] & partitions:
                partitions |= group[0]
                members = {**group[1], **members}
            else:
                others.append(group)
        groups = [*others, (partitions, members)]
    return [members for _, members in groups]


_COUNTERS = (
    "rows",
    "bytes",
    "late_rows",
    "publications",
    "publication_failures",
    "conflicts",
    "conflicting_records",
    "revisions",
    "gaps",
    "overflows",
    "clock_steps",
    "reconnects",
    "worker_failures",
    "retrieve_live_calls",
    "journal_syncs",
    "recovered_entries",
    "attached",
    "subscriber_overflows",
    "expired_leases",
)


def _has_rest(content: Recovered) -> bool:
    """Whether something in a journal can still be missing in the table."""
    facts = (content.state or {}).get("facts")
    return bool(content.records or facts or _from_note(content.note))


class _Stop(NamedTuple):
    """What the note says of a partition that somebody else had."""

    #: See :attr:`_Lane.begun` and :attr:`_Shard.dropped`.
    begun: int
    shard: str
    partition: str
    dropped: int | None


def _known_in(state: dict[str, Any]) -> dict[str, int | None]:
    """How far each partition was published. In a state of several captures the first of them
    can have been less far, and ``lanes`` has none that somebody else took over."""
    return state.get("known", state["lanes"])


def _texts(facts: _Waiting) -> dict[str, str | None]:
    return {name: text for name, (_, text) in facts.items()}


def _noted(facts: _Waiting) -> dict[str, Any]:
    """The facts as a state of the journal has them."""
    complete = {n: key for n, (key, _) in facts.items() if key > events.BEFORE_ALL}
    return {"facts": _texts(facts), "complete": complete}


def _facts_in(
    state: dict[str, Any], known: Mapping[str, int | None]
) -> dict[str, tuple[int, str | None]]:
    """The facts in a state. An earlier release did not note how much the table can have of
    a gap without it. That is what the whole partition had by then, which is in ``known``."""
    facts, complete = state["facts"], state.get("complete")
    if complete is None:
        gaps = events.gaps_among(facts)
        complete = {name: _least(known.get(gap.partition)) for name, gap in gaps.items()}
    return {name: (complete.get(name, events.BEFORE_ALL), text) for name, text in facts.items()}


def joined_facts(*several: _Waiting) -> dict[str, tuple[int, str | None]]:
    """What waits in several places. Two gaps with one name become one that says all that
    either of them does: it goes as far as the longer one, and the table can have its keys
    without it as far as it can have those of one of them. Of other facts the last counts."""
    found: dict[str, tuple[int, str | None]] = {}
    for facts in several:
        gaps = events.gaps_among(_texts(facts))
        for name, (complete, text) in facts.items():
            gap = gaps.get(name)
            if gap is not None and (name := gap.own_name) in found:
                before, earlier = found[name]
                [other] = events.gaps_among({name: earlier}).values()
                # One can say nothing of the keys after it.
                complete = max(min(before, other.to_key), min(complete, gap.to_key))
                text = other.joined(gap).to_fact()
            found[name] = complete, text
    return found


def _without_partition(facts: _Waiting, partition: str) -> dict[str, tuple[int, str | None]]:
    """Facts without those of a partition, except for its gaps as far as the table can have
    their keys without them."""
    found = {}
    for name, (complete, text) in facts.items():
        if events.partitions_of({name: text}, [partition]):
            gap = events.gaps_among({name: text}).get(name)
            if gap is None or gap.from_key > complete:
                continue
            text = replace(gap, to_key=min(gap.to_key, complete)).to_fact()
        found[name] = complete, text
    return found


def _to_note(gaps: list[_Entry], stops: Iterable[_Stop] = ()) -> bytes:
    return json.dumps([*([entry.number, entry.meta()] for entry in gaps), *stops]).encode()


def _stops_in(note: bytes) -> list[_Stop]:
    return [_Stop(*found) for found in json.loads(note or b"[]") if len(found) == 4]


def _to_short_note(gaps: list[_Entry], owed: list[_Entry], stops: Iterable[_Stop]) -> bytes:
    """The same in fewer words. The gaps of a shard in a partition have the marks and
    the number of the last one, which stand for those before. Of each gap there is
    the distance from the one before it and how far it goes."""
    groups: defaultdict[tuple[str, str], list[_Entry]] = defaultdict(list)
    for gap in gaps:
        groups[gap.shard, gap.partition].append(gap)
    found = json.loads(_to_note(owed, stops))
    for (shard, partition), group in groups.items():
        last = max(group, key=lambda gap: gap.number)
        complete = max(gap.complete for gap in group)
        losses: defaultdict[tuple[str, str], list[int]] = defaultdict(list)
        ends: Counter[tuple[str, str]] = Counter()
        for gap in sorted(group, key=lambda gap: gap.keys):
            loss, (first, end) = (gap.reason, gap.note), gap.keys
            losses[loss] += [first - ends[loss], end - first]
            ends[loss] = end
        marks = [*asdict(last.marks).values(), complete]
        texts = [[*loss, *numbers] for loss, numbers in losses.items()]
        found.append([last.number, shard, partition, marks, texts])
    return json.dumps(found, separators=(",", ":")).encode()


def _from_note(note: bytes) -> list[_Entry]:
    entries = []
    for number, *found in json.loads(note or b"[]"):
        if len(found) == 1:
            entries.append(_Entry.from_meta(number, *found))
        if len(found) != 4:
            continue
        shard, partition, marks, losses = found
        complete = marks.pop() if len(marks) > len(fields(_Marks)) else _LAST_KEY
        for reason, name, *numbers in losses:
            end = 0
            for distance, length in zip(numbers[::2], numbers[1::2], strict=True):
                first = end + distance
                end = first + length
                gap = _Entry("gap", shard, _Marks(*marks), partition, keys=(first, end))
                gap = replace(gap, reason=reason, note=name, complete=complete)
                entries.append(replace(gap, number=number))
    return entries


def _owed_in(note: bytes) -> list[_Entry]:
    """The keys to read again, without those of partitions that somebody else has taken
    over since: their rows were dropped."""
    lost = {stop.partition for stop in _stops_in(note) if stop.begun == _NEVER}
    owed = [entry for entry in _from_note(note) if entry.kind == "owed"]
    return [entry for entry in owed if entry.partition not in lost]


def _joined(owed: list[_Entry]) -> list[_Entry]:
    """One entry for all keys of a shard in a partition that have to be read again,
    from the first to the last."""
    joined: dict[tuple[str, str], _Entry] = {}
    for entry in owed:
        earlier = joined.pop((entry.partition, entry.shard), entry)
        first, last = zip(earlier.keys, entry.keys, strict=True)
        # The marks and the number are those of the last one.
        joined[entry.partition, entry.shard] = replace(entry, keys=(min(first), max(last)))
    return list(joined.values())


def _near_joined(gaps: list[_Entry]) -> list[_Entry]:
    """One gap for those of the same loss that have no key between them. Another
    reason or occurrence is another loss."""
    joined: dict[Any, list[_Entry]] = defaultdict(list)
    for gap in sorted(gaps, key=lambda gap: gap.keys):
        parts = joined[gap.partition, gap.shard, gap.reason, gap.note]
        if parts and gap.keys[0] <= parts[-1].keys[1] + 1:
            first, last = zip(parts[-1].keys, gap.keys, strict=True)
            # The marks and the number are those of the last one.
            both = parts.pop(), gap
            later = max(both, key=lambda gap: gap.number)
            complete = max(gap.complete for gap in both)
            gap = replace(later, keys=(min(first), max(last)), complete=complete)
        parts.append(gap)
    return sorted(itertools.chain(*joined.values()), key=lambda gap: gap.number)


def _few_spans(entries: list[_Entry], known_through: int) -> list[tuple[int, int]]:
    """The keys of entries, in a limited number of spans. What is not published yet
    is one of them, because most often the history has it before anybody reads
    these keys."""
    import numpy as np

    found: list[tuple[int, int]] = []
    for entry in entries:
        if entry.rows is None:
            first, last = entry.keys
            parts = [(first, min(last, known_through)), (max(first, known_through + 1), last)]
            found += [(low, high) for low, high in parts if low <= high]
        else:
            found += [(key, key) for key in np.unique(_keys(entry.rows)).tolist()]
    beyond = [span for span in found if span[1] > known_through]
    most = _MOST_SPANS - bool(beyond)
    few = _joined_spans([span for span in found if span[1] <= known_through], most)
    if beyond:
        few.append((min(beyond)[0], max(high for _, high in beyond)))
    return few


def _joined_spans(spans: list[tuple[int, int]], most: int = _MOST_SPANS) -> list[tuple[int, int]]:
    """At most so many spans with all keys of these. Only the widest distances
    between them stay. What lies in the others is read again too."""
    known: list[tuple[int, int]] = []
    for low, high in sorted(spans):
        if known and low <= known[-1][1] + 1:
            low, last = known.pop()
            high = max(high, last)
        known.append((low, high))
    distances = [after[0] - before[1] for before, after in itertools.pairwise(known)]
    widest = sorted(range(len(distances)), key=distances.__getitem__)[-most + 1 :]
    cuts = [0, *(index + 1 for index in sorted(widest)), len(known)]
    return [(known[a][0], known[b - 1][1]) for a, b in itertools.pairwise(cuts) if a < b]


def _least(key: int | None) -> int:
    return events.BEFORE_ALL if key is None else key


def _first(known: int | None, key: int) -> int:
    return key if known is None else known


def _conflict_fact(entry: _Entry, name: Any) -> str:
    return events.fact_name("conflict", entry.partition, *name)


def _keys(batch: pa.RecordBatch) -> Any:
    return batch.column(0).to_numpy()


def _span(entry: _Entry) -> tuple[int, int]:
    """The first and the last key of an entry."""
    if entry.rows is None:
        return entry.keys
    keys = _keys(entry.rows)
    return int(keys.min()), int(keys.max())


def covered_parts(
    snapshot: _core.Snapshot | None, partition: str, from_key: int, to_key: int
) -> list[tuple[int, int]]:
    """The keys of a range that are published."""
    if snapshot is None:
        return []
    parts = [interval.as_closed() for interval in snapshot.coverage(partition).intervals]
    cut = [(max(low, from_key), min(high, to_key)) for low, high in parts]
    return [(low, high) for low, high in cut if low <= high]


def _holes(
    snapshot: _core.Snapshot | None, partition: str, covered: int
) -> list[tuple[int, int]]:
    """The keys before ``covered`` that are not published."""
    found, first = [], events.BEFORE_ALL + 1
    for low, high in covered_parts(snapshot, partition, first, covered):
        if first < low:
            found.append((first, low - 1))
        first = high + 1
    return found


def _lacking(marks: _Marks, first: int, last: int) -> list[tuple[str, int, int]]:
    """What a shard with these marks may lack between two keys, as the reason of a gap
    with its first and its last key."""
    if marks.first is None or marks.first > last:
        return [("start", first, last)]
    found = [("start", first, marks.first - 1)] if marks.first > first else []
    if _least(marks.closed) < last:
        # Others with the last key may be missing as well.
        begin = max(_least(marks.closed) + 1, _least(marks.highest), marks.first, first)
        found.append(("reconnect", begin, last))
    return found


def _is_covered(snapshot: _core.Snapshot | None, entry: _Entry) -> Any:
    """Which rows of an entry have published keys."""
    return is_within(_keys(entry.rows), covered_parts(snapshot, entry.partition, *_span(entry)))


def is_within(keys: Any, parts: list[tuple[int, int]]) -> Any:
    """Which keys are in one of the parts."""
    import numpy as np

    found = np.zeros(len(keys), dtype=bool)
    for low, high in parts:
        found |= (keys >= low) & (keys <= high)
    return found


def _array(values: Any) -> pa.Array:
    import pyarrow as pa

    return pa.array(values)


def _at(entry: _Entry, indices: Any) -> _Entry:
    """The rows of an entry at some indices. They keep their positions."""
    offsets = range(entry.rows.num_rows) if entry.offsets is None else entry.offsets
    rows = entry.rows.take(_array(indices))
    return replace(entry, rows=rows, offsets=[offsets[index] for index in indices])


def _only(entry: _Entry, chosen: Any) -> _Entry:
    import numpy as np

    return _at(entry, np.flatnonzero(chosen))


def _beyond(entry: _Entry, key: int) -> _Entry | None:
    chosen = _keys(entry.rows) > key
    if chosen.all():
        return entry
    return _only(entry, chosen) if chosen.any() else None


def _within(entries: Iterable[_Entry], *parts: tuple[int, int]) -> list[_Entry]:
    """What some entries have in one of the parts."""
    chosen = [(entry, is_within(_keys(entry.rows), list(parts))) for entry in entries]
    return [_only(entry, is_in) for entry, is_in in chosen if is_in.any()]


def _after(entry: _Entry, last: tuple[int, int]) -> _Entry | None:
    """The rows behind a place, see :attr:`LaneView.last`."""
    import numpy as np

    number, offset = last
    if entry.number != number or offset == _ALL_ROWS:
        return entry if entry.number > number else None
    offsets = np.arange(entry.rows.num_rows) if entry.offsets is None else entry.offsets
    chosen = np.asarray(offsets) > offset
    return _only(entry, chosen) if chosen.any() else None


def _through(entry: _Entry, key: int) -> _Entry:
    chosen = _keys(entry.rows) <= key
    return entry if chosen.all() else _only(entry, chosen)


def _fitting(entries: list[_Entry], through_key: int, room: int) -> int | None:
    """The last key up to which all rows have at most ``room`` bytes together."""
    import numpy as np

    keys = np.concatenate([_keys(entry.rows) for entry in entries])
    sizes = np.concatenate([_row_sizes(entry.rows) for entry in entries])
    order = np.argsort(keys, kind="stable")
    keys, totals = keys[order], np.cumsum(sizes[order])
    is_last = np.append(keys[1:] != keys[:-1], True) & (keys <= through_key)
    keys, totals = keys[is_last], totals[is_last]
    most = room
    while count := int(np.searchsorted(totals, most, side="right")):
        found = int(keys[count - 1])
        parts = [_through(entry, found) for entry in entries]
        # What the rows take besides their values shows only when they are taken.
        excess = sum(part.rows.nbytes for part in parts) - room
        if excess <= 0:
            return found
        most = min(totals[count - 1] - excess, np.nextafter(totals[count - 1], -np.inf))
    return None


def _by_keys(entries: list[_Entry], most: int) -> Iterator[_Entry]:
    """The rows of some entries as late ones in the order of their keys, each with all
    rows of its keys. Only one that has a single key takes more than ``most`` bytes."""
    import numpy as np
    import pyarrow as pa

    table = pa.Table.from_batches([entry.rows for entry in entries])
    keys = np.concatenate([_keys(entry.rows) for entry in entries])
    sizes = np.concatenate([_row_sizes(entry.rows) for entry in entries])
    numbers = np.repeat([e.number for e in entries], [e.rows.num_rows for e in entries])
    order, origins = np.argsort(keys, kind="stable"), _Origins(entries)
    keys, totals = keys[order], np.concatenate([[0.0], np.cumsum(sizes[order])])
    ends = np.append(np.flatnonzero(keys[1:] != keys[:-1]) + 1, len(keys))
    start = 0
    while start < len(keys):
        fitting = ends[(ends > start) & (totals[ends] <= totals[start] + most)]
        end = int(fitting[-1] if len(fitting) else ends[ends > start][0])
        chosen = order[start:end]
        [rows] = table.take(_array(chosen)).combine_chunks().to_batches()
        number, offsets = int(numbers[chosen].min()), chosen.tolist()
        yield replace(
            entries[0],
            kind="late",
            rows=rows,
            reason=_EARLIER,
            number=number,
            offsets=offsets,
            origins=origins,
        )
        start = end


def _in_parts(entry: _Entry, most: int) -> Iterator[_Entry]:
    """An entry in parts of whole rows, in their order, that take up to ``most`` bytes
    each. Only a part that is a single row can take more."""
    import numpy as np

    count = entry.rows.num_rows
    if count == 1 or entry.rows.nbytes <= most:
        yield entry
        return
    totals = _totals(entry.rows)
    start = 0
    while start < count:
        end = start + _fitting_rows(entry.rows, most, start, totals).num_rows
        yield _at(entry, np.arange(start, end))
        start = end


def _totals(batch: pa.RecordBatch) -> Any:
    """How many bytes the values of the rows before each place take together."""
    import numpy as np

    return np.concatenate([[0.0], np.cumsum(_row_sizes(batch))])


def _fitting_rows(
    batch: pa.RecordBatch, most: int, start: int = 0, totals: Any = None
) -> pa.RecordBatch:
    """The rows from a place on that take up to ``most`` bytes, at least one."""
    import numpy as np

    totals = _totals(batch) if totals is None else totals
    end = max(start + 1, int(np.searchsorted(totals, totals[start] + most, "right")) - 1)
    while True:
        part = _first_rows(batch.slice(start), end - start)
        # What the rows take besides their values shows only when they are taken.
        excess = part.nbytes - most
        if excess <= 0 or end == start + 1:
            return part
        fitting = int(np.searchsorted(totals, totals[end] - excess, "right")) - 1
        end = max(start + 1, min(end - 1, fitting))


def _first_rows(batch: pa.RecordBatch, count: int) -> pa.RecordBatch:
    """The first rows of a batch without the memory of the others."""
    import numpy as np

    return batch.take(_array(np.arange(count)))


def _too_large(partition: str, size: int, room: int) -> events.SubscriberOverflowError:
    return events.SubscriberOverflowError(
        f"the next record of the partition '{partition}' takes {size} bytes, and the subscriber "
        f"has room for {room}: raise buffer_bytes"
    )


def _row_sizes(batch: pa.RecordBatch) -> Any:
    """How many bytes the values of each row take."""
    return sum(_value_sizes(column) for column in batch.columns)


def _value_sizes(column: pa.Array) -> Any:
    import numpy as np
    import pyarrow as pa
    import pyarrow.compute as pc

    kind, count = column.type, len(column)
    if pa.types.is_dictionary(kind):
        return _value_sizes(column.indices)
    if pa.types.is_struct(kind):
        return sum((_value_sizes(part) for part in column.flatten()), np.zeros(count))
    is_large = pa.types.is_large_list(kind) or pa.types.is_large_string(kind)
    offset = 8 if is_large or pa.types.is_large_binary(kind) else 4
    has_offsets = pa.types.is_list(kind) or pa.types.is_large_list(kind)
    if has_offsets or pa.types.is_fixed_size_list(kind):
        lengths = pc.list_value_length(column).fill_null(0).to_numpy(zero_copy_only=False)
        ends = np.cumsum(lengths, dtype=np.int64)
        totals = np.concatenate([[0.0], np.cumsum(_value_sizes(column.flatten()))])
        return totals[ends] - totals[ends - lengths] + offset * has_offsets
    checks = pa.types.is_string, pa.types.is_binary, pa.types.is_large_string
    if any(check(kind) for check in (*checks, pa.types.is_large_binary)):
        lengths = pc.binary_length(column).fill_null(0).to_numpy(zero_copy_only=False)
        return lengths + float(offset)
    # All others have one width.
    return np.full(count, column.nbytes / max(count, 1))


def _sorted(entry: _Entry) -> _Entry:
    """The rows in the order of their keys."""
    import numpy as np

    return _at(entry, np.argsort(_keys(entry.rows), kind="stable"))


def _merged(entries: list[_Entry], most: int) -> list[_Entry]:
    """Joins the rows that follow each other on one connection, up to ``most``
    bytes, because the larger an entry is, the more has to be kept with it."""
    import pyarrow as pa

    size, part = 0, 0

    def belongs_to(entry: _Entry) -> Any:
        nonlocal size, part
        if not entry.rows:
            return id(entry)
        size += entry.rows.nbytes
        if size > most:
            size, part = entry.rows.nbytes, part + 1
        return entry.kind, entry.shard, entry.partition, entry.position[0], part

    merged: list[_Entry] = []
    for _, group in itertools.groupby(entries, belongs_to):
        first, *others = group
        if others:
            table = pa.Table.from_batches([first.rows, *(entry.rows for entry in others)])
            [rows] = table.combine_chunks().to_batches()
            first = replace(first, rows=rows, marks=others[-1].marks)
        merged.append(first)
    return merged


def _in_order(lane: _Lane, after: int, through: int, shards: Mapping[str, _Shard]) -> Any:
    """The held rows of some keys by key, shard and arrival."""
    import numpy as np
    import pyarrow as pa

    chosen = [_beyond(entry, after) for entry in lane.held if _span(entry)[0] <= through]
    parts = [_through(entry, through) for entry in chosen if entry is not None]
    parts = [entry.rows for entry in sorted(parts, key=lambda entry: shards[entry.shard].index)]
    parts = [rows for rows in parts if rows.num_rows]
    if not parts:
        return None
    [batch] = pa.Table.from_batches(parts).combine_chunks().to_batches()
    keys = _keys(batch)
    if (keys[1:] >= keys[:-1]).all():
        return batch
    return batch.take(_array(np.argsort(keys, kind="stable")))


def _to_ipc(batch: pa.RecordBatch) -> bytes:
    import pyarrow as pa

    sink = pa.BufferOutputStream()
    with pa.ipc.new_stream(sink, batch.schema) as stream:
        stream.write_batch(batch)
    return sink.getvalue().to_pybytes()


def _from_ipc(content: bytes) -> pa.RecordBatch:
    import pyarrow as pa

    with pa.ipc.open_stream(content) as stream:
        return stream.read_next_batch()


def private_client(dataset: VirtualDataset) -> VirtualDataset:
    """The same dataset as a client of its own, which nobody else closes."""
    client = object.__new__(type(dataset))
    client.__dict__.update(dataset.__dict__)
    client._start_client()
    return client
