"""What a subscriber hears."""

from __future__ import annotations

import json
from collections.abc import Iterable, Mapping
from dataclasses import asdict, dataclass, field, replace
from typing import TYPE_CHECKING, Any

from perper import _frames
from perper.errors import PerperError

if TYPE_CHECKING:
    import pandas as pd
    import pyarrow as pa


@dataclass(frozen=True)
class Rows:
    """New records of one partition."""

    partition: str
    #: The records as an Arrow record batch.
    batch: pa.RecordBatch = field(repr=False)
    #: The connection they came from, or ``None`` for records from the storage.
    shard: str | None = None

    @property
    def frame(self) -> pd.DataFrame:
        return _frames.batch_to_frame(self.batch, _frames.KEY)

    @property
    def rows(self) -> list[tuple[Any, Any]]:
        return _frames.item_rows(self.batch)


#: How the names of declared gaps begin, see :func:`fact_name`.
GAPS = ("gap/", "gap2/")
#: The same for those that were filled.
FILLS = ("filled/", "filled2/")
#: The same for records that had another content than the published ones.
CONFLICTS = ("conflict/", "conflict2/")


def fact_name(kind: str, *parts: Any) -> str:
    """A name that only a fact with these parts has. Earlier releases joined the
    parts as they were. Where that could mean something else, the name has a kind
    of its own, so it is none of theirs. Most names stay as they were."""
    escaped = [_escaped(part) for part in parts]
    is_plain = escaped == [str(part) for part in parts]
    return "/".join([kind if is_plain else f"{kind}2", *escaped])


def _escaped(part: Any) -> str:
    if part is None:
        return "%N"  # No text gives this.
    if part == "None":
        return "%4Eone"  # Earlier releases wrote a missing value like this text.
    return str(part).replace("%", "%25").replace("/", "%2F")


@dataclass(frozen=True)
class Gap:
    """Keys in which records of some symbols may be missing for good."""

    partition: str
    shard: str
    from_key: int
    to_key: int
    #: What the shard carries. The gap says nothing about other records of the
    #: partition.
    symbols: tuple[str, ...]
    #: ``reconnect``, ``restart``, ``start``, ``overflow``, ``source``,
    #: ``uncaptured`` or ``switch``.
    reason: str
    #: How often records with these keys were lost again after they had been
    #: filled. Tells a new loss from the one before. ``None`` is the last one.
    occurrence: int | None = field(default=None, compare=False)

    @property
    def name(self) -> str:
        """The name of its fact. Only a gap with another reason can have the same,
        see :func:`add_gap`."""
        name = fact_name("gap", self.partition, self.shard, self.from_key)
        # Earlier releases read such a fact too. Theirs end with the key.
        return f"{name}#{self.occurrence}" if self.occurrence else name

    @property
    def own_name(self) -> str:
        """A name that no other open gap has."""
        name = fact_name("gap", self.partition, self.shard, self.from_key)
        return "#".join([name, self.reason, *([str(self.occurrence)] if self.occurrence else [])])

    @property
    def fill_name(self) -> str:
        """The name of the fact that says that it was filled."""
        keys = (self.from_key, self.to_key)
        name = fact_name("filled", self.partition, self.shard, *keys, self.reason)
        return f"{name}#{self.occurrence}" if self.occurrence else name

    def to_fact(self) -> str:
        """The value of its fact. The name has the occurrence, because earlier
        releases refuse a value that has more than they know."""
        found = asdict(self)
        del found["occurrence"]
        return json.dumps(found, sort_keys=True)

    def to_fill(self) -> str:
        """The value of the fact that says that it was filled."""
        return json.dumps(asdict(self), sort_keys=True)

    def beside(self, declared: Iterable[Gap]) -> list[Gap]:
        """What this gap adds to declared ones, which keep their keys."""
        # One stands for all with the same name.
        same = {gap.own_name: gap for gap in sorted(declared, key=lambda gap: gap.to_key)}
        parts = self.beyond(declared)
        return [same[p.own_name].joined(p) if p.own_name in same else p for p in parts]

    def beyond(self, known: Iterable[Gap]) -> list[Gap]:
        """The parts of this gap that are in no known one of the same loss."""
        parts, start = [], self.from_key
        for gap in sorted((g for g in known if g.loss == self.loss), key=lambda gap: gap.from_key):
            if gap._concerns(self.symbols) and start <= gap.to_key and self.meets(gap):
                if start < gap.from_key:
                    parts.append(replace(self, from_key=start, to_key=gap.from_key - 1))
                start = gap.to_key + 1
        if start <= self.to_key:
            parts.append(replace(self, from_key=start))
        return parts

    @property
    def loss(self) -> tuple[str, str, str, int]:
        """Which loss it is a part of. Gaps of different losses have nothing to do
        with each other, see :class:`Losses`."""
        return self.partition, self.shard, self.reason, self.occurrence or 0

    def repeats(self, other: Gap) -> bool:
        """Whether both are the same loss but for the occurrence."""
        return self.loss[:-1] == other.loss[:-1]

    def meets(self, other: Gap) -> bool:
        """Whether some keys are in both."""
        return self.from_key <= other.to_key and other.from_key <= self.to_key

    def _around(self, other: Gap) -> list[Gap]:
        """What another gap has before and after this one."""
        parts = [(other.from_key, self.from_key - 1), (self.to_key + 1, other.to_key)]
        return [replace(other, from_key=a, to_key=b) for a, b in parts if a <= b]

    def _concerns(self, symbols: tuple[str, ...]) -> bool:
        """Whether records of all these symbols may be missing. None are all."""
        return not self.symbols or (bool(symbols) and set(symbols) <= set(self.symbols))

    def joined(self, other: Gap) -> Gap:
        """One gap for two that begin with the same key."""
        both = self.symbols and other.symbols
        symbols = tuple(dict.fromkeys([*self.symbols, *other.symbols])) if both else ()
        return replace(self, to_key=max(self.to_key, other.to_key), symbols=symbols)

    @classmethod
    def from_fact(cls, text: str) -> Gap:
        found = json.loads(text)
        return cls(**{**found, "symbols": tuple(found["symbols"])})


class Losses:
    """What is missing and what was given since, for the capture and for the table.

    Records are lost with a partition, a shard, a reason and an occurrence, see
    :attr:`Gap.loss`, and each of these losses is on its own. No other one hides it,
    goes on with it, ends it or takes its records, also if both have the same keys.
    Of one loss a key is either open or filled:

    * Whoever hears of a new loss counts it first. A key that was filled before gets
      the next occurrence, so what is new is always declared. One that is still open
      goes on with that loss.
    * To declare a loss that was counted before changes nothing where it is open or
      filled. So a journal can be read again.
    * To fill moves keys from open to filled. Nothing moves them back, so this can be
      repeated, in any order and with any keys.
    """

    def __init__(
        self,
        declared: Iterable[Gap] = (),
        filled: Iterable[Gap] = (),
        earlier: Iterable[Gap] = (),
    ) -> None:
        #: No two of the same loss and with the same symbols have a key in common,
        #: neither here nor among the filled ones.
        self.open = list(declared)
        self.filled = _united(filled)
        #: What earlier releases filled. They can declare such a gap after that, so only
        #: what is lost from now on is told from it.
        self._earlier = list(earlier)

    def count(self, gap: Gap) -> list[Gap]:
        """A loss that somebody hears of now, in parts with their occurrences. Each key
        is counted for itself: it goes on with what is open, or is lost once more than
        it was filled. So it does not matter which keys are told together."""
        done = [*self.filled, *self._earlier]
        again = [replace(each, occurrence=each.loss[-1] + 1) for each in done]
        return _united(_last_of(gap, [*self.open, *again]))

    def declare(self, gap: Gap) -> list[Gap]:
        """Opens a loss. Returns the parts that were neither open nor filled."""
        new = [part for left in gap.beyond(self.filled) for part in left.beside(self.open)]
        self.open += new
        return new

    def fill(self, gap: Gap) -> list[Gap]:
        """Ends a loss. A gap without an occurrence stands for the last loss of each of
        its keys. Returns the parts with theirs."""
        parts = [gap]
        if gap.occurrence is None:
            parts = _last_of(gap, [*self.open, *self.filled])
        self.open = [left for each in self.open for left in each.beyond(parts)]
        for part in parts:
            kept = [left for each in self.filled for left in each.beyond([part])]
            self.filled = _united([*kept, *part.beyond(kept)])
        return parts


def _last_of(gap: Gap, known: Iterable[Gap]) -> list[Gap]:
    """A gap in parts, each with the highest occurrence that is known of its keys."""
    known = [each for each in known if each.repeats(gap)]
    found, left = [], [gap]
    for last in sorted(known, key=lambda each: each.loss[-1], reverse=True):
        for part in [part for part in left if part.meets(last)]:
            keys = max(part.from_key, last.from_key), min(part.to_key, last.to_key)
            cut = replace(part, from_key=keys[0], to_key=keys[1])
            found.append(replace(cut, occurrence=last.loss[-1]))
            left += cut._around(part)
            left.remove(part)
    return [*found, *(replace(part, occurrence=0) for part in left)]


def _united(gaps: Iterable[Gap]) -> list[Gap]:
    """The same keys with one gap for those of a loss and its symbols that overlap or
    follow each other."""
    united: dict[Any, list[Gap]] = {}
    for gap in sorted(gaps, key=lambda gap: gap.from_key):
        parts = united.setdefault((gap.loss, frozenset(gap.symbols)), [])
        if parts and gap.from_key <= parts[-1].to_key + 1:
            gap = replace(parts[-1], to_key=max(parts.pop().to_key, gap.to_key))
        parts.append(gap)
    return [gap for parts in united.values() for gap in parts]


def gaps_among(facts: Mapping[str, str | None]) -> dict[str, Gap]:
    """The gaps by the names of their facts, which an earlier release wrote in
    another way."""
    found = {n: Gap.from_fact(text) for n, text in facts.items() if text and n.startswith(GAPS)}
    return {name: replace(gap, occurrence=_occurrence_in(name)) for name, gap in found.items()}


def add_gap(gaps: dict[str, Gap], gap: Gap) -> str:
    """Adds a gap to others and returns the name for its fact. Most have the name
    that earlier releases know, and so those can end them too. Where a gap with
    another reason has it, the reason is a part of the name."""
    is_taken = gap.name in gaps and gaps[gap.name].reason != gap.reason
    name = gap.own_name if is_taken or gap.own_name in gaps else gap.name
    gaps[name] = gap
    return name


def _occurrence_in(name: str) -> int:
    last = name.rpartition("#")[2]
    return int(last) if last.isdecimal() and "#" in name else 0


def fills_among(facts: Mapping[str, str | None]) -> dict[str, Gap]:
    """The gaps that were filled, by the names of the facts that say so."""
    return {n: Gap.from_fact(text) for n, text in facts.items() if text and n.startswith(FILLS)}


def partitions_of(facts: Mapping[str, str | None], among: Iterable[str]) -> list[str]:
    """Which of some partitions these facts are about."""
    gaps = [*gaps_among(facts).values(), *fills_among(facts).values()]
    found = {_escaped(gap.partition) for gap in gaps}
    found |= {name.split("/")[1] for name in facts if name.startswith(CONFLICTS)}
    return [partition for partition in among if _escaped(partition) in found]


def is_of_others(name: str, text: str | None, partitions: Iterable[str]) -> bool:
    """Whether a fact that waits is about a partition, and that is none of these."""
    return name.startswith((*GAPS, *CONFLICTS)) and not partitions_of({name: text}, partitions)


@dataclass(frozen=True)
class Uncaptured:
    """Keys that nobody has stored: the capture began later or stood still."""

    partition: str
    from_key: int
    to_key: int


@dataclass(frozen=True)
class Watermark:
    """Every shard of the partition is complete up to this key, except for
    declared gaps. This does not say that the records are published."""

    partition: str
    through_key: int


@dataclass(frozen=True)
class Invalidated:
    """Late records were added among keys that were already given. Whoever
    needs them reads these keys again."""

    partition: str
    intervals: tuple[tuple[int, int], ...]
    version: int


@dataclass(frozen=True)
class Interrupted:
    """The source of a shard failed and is started again."""

    shard: str
    error: str


@dataclass(frozen=True)
class SplicePending:
    """The canonical writer changes the source of a partition, which has
    nothing new until this is decided."""

    partition: str
    through_key: int


@dataclass(frozen=True)
class Ended:
    """The source of these partitions has ended, and nothing awaits publication.
    Declared gaps may remain. Other partitions may continue, and each partition
    ends once."""

    partitions: tuple[str, ...]


# Only between a hub and its subscribers.

#: Before every key there can be, and not a key itself. The least key is
#: ``BEFORE_ALL + 1``. It does not fit into 64 bits, so it must not get into the core.
BEFORE_ALL = -(2**63) - 1


def rows_bytes(event: Any) -> int:
    return event.batch.nbytes if isinstance(event, Rows) else 0


@dataclass(frozen=True)
class Published:
    partition: str
    through_key: int
    version: int


@dataclass(frozen=True)
class Joined:
    """It is known up to where the history is read and compared with the live
    records. Those beyond ``through_key`` wait for it."""

    partition: str
    through_key: int


@dataclass(frozen=True)
class Reached:
    """Everything of a partition up to a key was given or is in the storage."""

    partition: str
    through_key: int


@dataclass(frozen=True)
class Reread:
    """The storage now has more below the live records than was given."""

    partition: str
    through_key: int
    #: Whether the live records were all given, and only older ones are new.
    is_beginning: bool


@dataclass(frozen=True)
class Revised:
    """A hint to look for new versions."""

    partition: str
    version: int


class GapError(PerperError, LookupError):
    """Records are missing for good between history and live input.

    ``gap`` says where. Continue after its ``to_key``, or use ``subscribe``,
    which reports gaps as events.
    """

    def __init__(self, gap: Gap | Uncaptured) -> None:
        super().__init__(f"records are missing: {gap}")
        self.gap = gap

    def __reduce__(self):
        return type(self), (self.gap,)


class SubscriberOverflowError(PerperError, BufferError):
    """What waits for the subscriber does not fit into its buffer, and it
    cannot be read again from the storage without a gap or a repetition."""
