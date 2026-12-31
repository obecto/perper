"""One canonical stream from several captures of the same source.

Every capture publishes only to a dataset of its own. The canonical stream is a
list of segments of them, and exactly one :class:`CanonicalWriter` appends to
it. A change to another capture first holds the partition, then proves a place
where one capture can take over from the other, and appends both sides in one
version. So a switch only appends, and no reader has to read anything again.
"""

from __future__ import annotations

import asyncio
import functools
import hashlib
import json
import logging
import os
import time
import uuid
from collections import Counter
from collections.abc import AsyncIterator, Callable, Iterable, Mapping, Sequence
from contextlib import asynccontextmanager
from dataclasses import asdict, dataclass, field, replace
from typing import TYPE_CHECKING, Any, NamedTuple, NoReturn, Self

from perper import _core, _frames
from perper._aio import closing, completed
from perper.dataset.maintenance import MaintenanceConfig, Upkeep, next_merge
from perper.dataset.notices import NOTICES, next_version
from perper.dataset.worker import VirtualDatasetWorker
from perper.errors import (
    ConfigurationError,
    ConflictingContentError,
    DeadlinePassedError,
    FactChangedError,
    PerperError,
    StorageError,
)
from perper.live.events import (
    BEFORE_ALL,
    Gap,
    Losses,
    add_gap,
    fact_name,
    fills_among,
    gaps_among,
)
from perper.live.identity import row_names
from perper.live.splice import Cut, SpliceConflict, SpliceRefused, find_cuts, lacking
from perper.live.subscription import SPLICE_PENDING

if TYPE_CHECKING:
    import pyarrow as pa

    from perper.dataset.base import VirtualDataset

#: Who has it is the only one that appends.
_ROLE = "canonical"
_STATE = "canonical/state/"
_SEGMENT = "canonical/segment/"
_LATE = "canonical/late"
#: What a channel is made of, see :meth:`Channel.definition`.
_DEFINED = "canonical/channel/"
_SETTLED = "canonical/settled"
#: The columns a canonical row has besides those of its capture.
SEGMENT, CAPTURE_KEY, CAPTURE_SEQ = "segment", "capture_key", "capture_seq"
_LIMIT_PASSED = "the limit of the hold has passed"
_LAST_KEY = 2**63 - 1
#: Behind every row of a key.
_LAST_SEQ = 2**62


def _log() -> logging.Logger:
    return logging.getLogger("perper.live")


def _whole(step: Callable[..., Any]) -> Callable[..., Any]:
    """A step that a cancelled caller cannot leave in the middle. Otherwise nobody
    would know whether its version was published."""

    @functools.wraps(step)
    async def finish(*args: Any, **options: Any) -> Any:
        return await completed(step(*args, **options))

    return finish


class Canonical(VirtualDatasetWorker):
    """The worker type of a dataset that a :class:`CanonicalWriter` fills."""


class Cursor(NamedTuple):
    """The exact place of a row in its capture."""

    key: int
    seq: int


@dataclass(frozen=True)
class Channel:
    """One series of messages. It is a partition of the canonical dataset."""

    name: str
    #: How many rows of both captures have to agree before a switch.
    min_rows: int
    #: What a message says: the columns that both captures have the same,
    #: also its time at the source, but not the time of its arrival.
    fingerprint: tuple[str, ...]
    #: The partition of the captures.
    partition: str = "default"
    #: The rows of the partition that belong to it, as pairs (column, value).
    where: tuple[tuple[str, Any], ...] = ()
    #: Its name among the symbols of a live shard, to tell which gaps concern it.
    symbol: str | None = None
    #: The columns that name a message, if the source numbers them.
    identity: tuple[str, ...] = ()
    #: How a message shows that none is missing before it: a column, a column of
    #: the message before it, and the difference, as ``("a", "a", 1)``.
    follows: tuple[str, str, int] | None = None
    #: How many keys before the hold the comparison begins.
    look_back: int = 60 * 10**9
    #: How long a hold may last, in seconds.
    hold_limit: float = 60.0

    def __post_init__(self) -> None:
        if self.min_rows < 2:
            raise ConfigurationError("min_rows must be at least 2")
        if not self.fingerprint:
            raise ConfigurationError(f"the channel '{self.name}' needs a fingerprint")

    def definition(self) -> dict[str, Any]:
        """What must stay as it is while the partition exists: which rows belong to it,
        and what makes two of them the same message. All else can be changed."""
        return {
            "version": 1,
            "partition": self.partition,
            "where": sorted([column, _text_of(value)] for column, value in self.where),
            "fingerprint": sorted(self.fingerprint),
            "identity": sorted(self.identity),
            "follows": None if self.follows is None else list(self.follows),
        }


@dataclass
class _Segment:
    number: int
    capture: str
    #: The rows after this one belong to the segment, up to the next one.
    after: Cursor | None = None
    through: Cursor | None = None
    evidence: dict[str, Any] = field(default_factory=dict)

    def to_json(self) -> dict[str, Any]:
        return asdict(self)

    @classmethod
    def from_json(cls, found: dict[str, Any]) -> _Segment:
        for name in ("after", "through"):
            found[name] = None if found[name] is None else Cursor(*found[name])
        return cls(**found)


@dataclass
class _State:
    """How far a channel is."""

    #: The segments that are not completely published.
    segments: list[_Segment]
    #: The last published row of the first of them, or the one before it.
    cursor: Cursor | None = None
    #: No later row may have a smaller canonical key.
    least: int = BEFORE_ALL
    #: Complete up to here, from ``first`` on.
    through: int | None = None
    first: int | None = None
    #: Every hold so far: the last row before it and the last complete key.
    holds: list[tuple[int, Cursor | None, int]] = field(default_factory=list)
    #: The version of each capture up to which its late rows are known.
    versions: dict[str, int] = field(default_factory=dict)

    @property
    def after(self) -> Cursor | None:
        """The rows of the first segment after this one are still to come. What
        it gets later for keys that are complete is late, also behind the last row."""
        if self.through is None:
            return self.cursor
        complete = Cursor(self.through, _LAST_SEQ)
        return complete if self.cursor is None else max(self.cursor, complete)

    def to_fact(self) -> str:
        return json.dumps(
            {**asdict(self), "segments": [segment.to_json() for segment in self.segments]}
        )

    @classmethod
    def from_fact(cls, text: str) -> _State:
        found = json.loads(text)
        found["segments"] = [_Segment.from_json(segment) for segment in found["segments"]]
        found["cursor"] = None if found["cursor"] is None else Cursor(*found["cursor"])
        return cls(**found)


@dataclass(frozen=True)
class Hold:
    """A change of the capture that is not decided yet."""

    channel: str
    to: str
    #: The last canonical row, and the last complete key.
    after: Cursor | None
    through_key: int
    #: When it is given up, as seconds since the epoch.
    until: float

    def to_fact(self) -> str:
        return json.dumps(asdict(self))

    @classmethod
    def from_fact(cls, text: str) -> Hold:
        found = json.loads(text)
        after = None if found["after"] is None else Cursor(*found["after"])
        return cls(**{**found, "after": after})


class _Row(NamedTuple):
    cursor: Cursor
    batch: pa.RecordBatch
    index: int


class CanonicalWriter:
    """Appends to a canonical dataset. A later writer shuts an earlier one out.

    ``captures`` are the datasets of the captures by name. ``begin_with`` is the
    one that a channel starts from. Everything else is stored with the dataset,
    so a writer can take over at any moment, also in the middle of a switch.
    Its channels have to select the same rows of the same captures as before.

    When it stays unknown whether a version was published, the step raises the
    error, and the writer continues from what is stored. If that cannot be read
    yet, the next step does it first, and fails as long as it is not possible. After
    a :class:`perper.errors.LeaseLostError` that is until the writer is opened again.

    A writer that is not used with ``async with`` has to be closed, otherwise it goes
    on protecting its files for as long as anybody refers to it.
    """

    def __init__(
        self,
        dataset: VirtualDataset,
        captures: Mapping[str, VirtualDataset],
        channels: Sequence[Channel],
        *,
        begin_with: str,
    ) -> None:
        if begin_with not in captures:
            raise ConfigurationError(f"there is no capture '{begin_with}'")
        if len({channel.name for channel in channels}) != len(channels) or not channels:
            raise ConfigurationError("the channels need names that differ")
        self._dataset = dataset
        self._captures = dict(captures)
        self._channels = {channel.name: channel for channel in channels}
        self._begin_with = begin_with
        self._writer: _core.WriterLease | None = None
        self._publisher: _core.Publisher | None = None
        self._claims: list[_core.RoleClaim] = []
        self._schema: pa.Schema | None = None
        #: The stored facts that the states below were made from.
        self._facts: dict[str, str] = {}
        self._states: dict[str, _State] = {}
        self._holds: dict[str, Hold] = {}
        # What is stored of the definition of each channel.
        self._defined: dict[str, dict[str, Any]] = {}
        # Every capture that each channel has ever taken rows from.
        self._used: dict[str, set[str]] = {}
        # Whether the stored state may be another one than the two above.
        self._is_uncertain = False
        self._attempts = 0
        # Those that were refused. Nobody publishes their files any more.
        self._ended: set[_core.AttemptId] = set()
        self._upkeep: Upkeep | None = None
        self._lock = asyncio.Lock()
        # The seconds since the epoch, which the next writer has to know too.
        self._now: Callable[[], float] = time.time
        self.counts: Counter[str] = Counter()

    # Life cycle

    async def open(self) -> Self:
        """Takes the canonical dataset over and continues where it is."""
        async with self._lock:
            await self._dataset.initialize()
            self._schema = await self._make_schema()
            # Before the writer that has it is shut out.
            snapshot = await self._dataset._snapshot(pins=False)
            self._check_definitions({} if snapshot is None else snapshot.facts)
            await self._end_writer()
            try:
                await self._take_over()
            except BaseException:
                await self._end_writer()
                raise
        return self

    @_whole
    async def _take_over(self) -> None:
        storage = self._dataset.storage
        self._writer = await _core.WriterLease.start(storage, self._dataset.stream_id)
        self._publisher = await _core.Publisher.acquire(
            storage,
            self._writer,
            self._dataset._spec,
            self._schema,
            coordinator_id=f"canonical-{os.getpid()}-{id(self)}",
            key_column=_frames.KEY,
            private=self._dataset._private,
            publish=self._dataset.publish_config,
            retention=self._dataset.retention,
        )
        self._claims = await self._publisher.claim({_ROLE: None})
        self._upkeep = Upkeep(self._publisher, self.counts)
        await self._load()

    @_whole
    async def close(self) -> None:
        """Ends the writer after the step that runs. Everything is stored, and the
        next writer takes over. It can be opened again."""
        async with self._lock:
            await self._end_writer()

    @_whole
    async def _end_writer(self) -> None:
        if self._writer is None:
            return
        # The only work that does not hold the lock.
        if self._upkeep is not None and self._upkeep.running is not None:
            await asyncio.wait({self._upkeep.running})
        await self._writer.release()
        self._writer = None

    async def _load(self) -> None:
        """Takes the state from the version that the publisher knows."""
        facts = (await self._publisher.snapshot()).facts
        defined = self._check_definitions(facts)
        states, holds = {}, {}
        used = {name: _captures_in(facts, name) for name in self._channels}
        for name in self._channels:
            if _STATE + name in facts:
                states[name] = _State.from_fact(facts[_STATE + name])
            else:
                states[name] = _State([_Segment(1, self._begin_with)])
            if SPLICE_PENDING + name in facts:
                hold = Hold.from_fact(facts[SPLICE_PENDING + name])
                # Whoever waits for this hold knows it by its object.
                known = self._holds.get(name)
                holds[name] = known if known == hold else hold
        self._facts, self._states, self._holds = dict(facts), states, holds
        self._defined, self._used = defined, used
        self._is_uncertain = False

    def _check_definitions(self, facts: Mapping[str, str]) -> dict[str, dict[str, Any]]:
        """What is stored of the channels. Another definition would continue the rows
        that are there with those of something else. An earlier release has stored
        nothing of it, so there the present one counts from now on."""
        defined = {}
        for name, channel in self._channels.items():
            if _DEFINED + name not in facts:
                continue
            stored = defined[name] = json.loads(facts[_DEFINED + name])
            captures = {**stored["captures"], **self._identities(stored["captures"])}
            now = {**channel.definition(), "captures": captures}
            if differing := sorted(k for k in {*stored, *now} if stored.get(k) != now.get(k)):
                was, wanted = ({k: each.get(k) for k in differing} for each in (stored, now))
                raise ConfigurationError(
                    f"the channel '{name}' of the canonical dataset '{self._dataset.id}' was "
                    f"published with {was}, not with {wanted}: open it as it was, or give "
                    "what is new a channel with another name"
                )
        return defined

    def _identities(self, names: Iterable[str]) -> dict[str, dict[str, str]]:
        """What tells the datasets of some captures from others: where they are, and
        their stream there. The same parameters give the same stream in every storage.
        One that is left may be gone, and it is not among them."""
        found = {}
        for name in sorted(names):
            if (capture := self._captures.get(name)) is not None:
                where = capture.storage.location
                found[name] = {"stream": str(capture.stream_id), "storage": where}
        return found

    def _define(self, facts: Mapping[str, str | None]) -> dict[str, dict[str, Any]]:
        """The definitions that belong to the states among some facts, if they are not
        stored yet: those of new channels, and of channels with another capture. They
        name each capture that has a segment, also one that is completely published."""
        found = {}
        for name, channel in self._channels.items():
            if facts.get(_STATE + name) is None:
                continue
            captures = self._identities(self._used[name] | _captures_in(facts, name))
            earlier = self._defined.get(name, {}).get("captures", {})
            definition = {**channel.definition(), "captures": {**captures, **earlier}}
            if definition != self._defined.get(name):
                found[name] = definition
        return found

    async def __aenter__(self) -> Self:
        return await self.open()

    async def __aexit__(self, *_: object) -> None:
        await self.close()

    async def _make_schema(self) -> pa.Schema:
        import pyarrow as pa

        schemas = {}
        for name, capture in self._captures.items():
            await capture.initialize()
            snapshot = await capture._snapshot(pins=False)
            schemas[name] = capture.schema if snapshot is None else snapshot.schema
        known = {name: schema for name, schema in schemas.items() if schema is not None}
        if not known:
            raise ConfigurationError("no capture has published anything yet")
        first, *others = known.values()
        if any(not other.equals(first) for other in others):
            raise ConfigurationError(f"the captures have different columns: {known}")
        taken = {SEGMENT, CAPTURE_KEY, CAPTURE_SEQ} & set(first.names)
        if taken:
            raise ConfigurationError(f"a capture must not have columns named {sorted(taken)}")
        for channel in self._channels.values():
            used = {*channel.fingerprint, *channel.identity, *(name for name, _ in channel.where)}
            used |= set(channel.follows[:2] if channel.follows else ())
            if unknown := sorted(used - set(first.names)):
                raise ConfigurationError(f"the captures have no columns {unknown}")
        added = [(SEGMENT, pa.int64()), (CAPTURE_KEY, pa.int64()), (CAPTURE_SEQ, pa.int64())]
        for name, kind in added:
            first = first.append(pa.field(name, kind, nullable=False))
        return first

    # State

    def capture_of(self, channel: str) -> str:
        """The capture that the channel takes its new rows from."""
        return self._states[channel].segments[-1].capture

    @property
    def pending(self) -> dict[str, Hold]:
        """The switches that are not decided yet, by channel."""
        return dict(self._holds)

    def status(self) -> dict[str, Any]:
        """The state and the counters."""
        return {
            "channels": {
                name: {
                    "capture": state.segments[-1].capture,
                    "segment": state.segments[-1].number,
                    "through_key": state.through,
                    "is_held": name in self._holds,
                }
                for name, state in self._states.items()
            },
            **{name: self.counts[name] for name in _COUNTERS},
        }

    # Steps

    @asynccontextmanager
    async def _turn(self) -> AsyncIterator[None]:
        """One step at a time, and each begins with what is stored."""
        async with self._lock:
            if self._is_uncertain:
                await self._reconcile()
            yield

    async def _reconcile(self) -> None:
        """Finds out what is stored after an unknown outcome. The request for that
        version may still take effect, so reading alone proves nothing. Once
        there is a later version, it cannot any more."""
        while True:
            facts = (await self._publisher.refresh()).facts
            settled = {_SETTLED: uuid.uuid4().hex}
            expected = {_SETTLED: facts.get(_SETTLED)}
            try:
                await self._publisher.publish([], settled, expected=expected, claims=self._claims)
                break
            except FactChangedError:  # By an earlier such request, which came late.
                continue
        await self._load()
        NOTICES.tell(self._table)

    async def _send(
        self,
        submissions: list[_core.Submission],
        facts: dict[str, str | None],
        limit: float | None = None,
    ) -> None:
        """Publishes one version, if the facts still have the values that the new ones
        were made from. After an error it may be there all the same, so the state is
        taken from the dataset again."""
        self._is_uncertain = True
        defined = self._define(facts)
        facts = {**facts, **{_DEFINED + n: json.dumps(found) for n, found in defined.items()}}
        expected = {name: self._facts.get(name) for name in facts}
        try:
            await self._publisher.publish(
                submissions, facts, expected=expected, claims=self._claims, commit_before=limit
            )
        except DeadlinePassedError:  # It was not sent.
            self._is_uncertain = False
            raise
        except PerperError:
            try:
                await self._reconcile()
            except PerperError as error:
                _log().warning("the stored state is read before the next step: %s", error)
            raise
        self._facts.update(facts)
        self._defined.update(defined)
        for name, used in self._used.items():
            used |= _captures_in(facts, name)
        self._is_uncertain = False

    @_whole
    async def advance(self) -> None:
        """Publishes what is complete in the captures. A channel in the middle
        of a switch stays where it is."""
        async with self._turn():
            names = [name for name in self._channels if name not in self._holds]
            await self._publish({name: self._states[name] for name in names}, {})

    @_whole
    async def hold(self, channel: str, to: str) -> Hold:
        """Begins a switch. Raises :class:`SpliceRefused` while the captures do
        not agree on enough rows. Then nothing has changed."""
        async with self._turn():
            rule = self._channels[channel]
            state = self._states[channel]
            if to not in self._captures:
                raise ConfigurationError(f"there is no capture '{to}'")
            if channel in self._holds:
                raise PerperError(f"the channel '{channel}' is in the middle of a switch")
            if to == state.segments[-1].capture:
                raise ConfigurationError(f"the channel '{channel}' already comes from '{to}'")
            # Everything before the hold is published, so that one segment is left.
            await self._publish({channel: state}, {})
            state = self._states[channel]
            if state.through is None or len(state.segments) > 1:
                raise SpliceRefused("the last switch is not completely published yet")
            await self._compare(channel, to, needs_cut=False)
            state = _State.from_fact(self._states[channel].to_fact())
            hold = Hold(channel, to, state.cursor, state.through, self._now() + rule.hold_limit)
            state.holds.append((state.segments[-1].number, hold.after, hold.through_key))
            state.least = max(state.least, hold.through_key + 1)
            facts = {SPLICE_PENDING + channel: hold.to_fact(), _STATE + channel: state.to_fact()}
            await self._send([], facts)
            self._states[channel] = state
            self._holds[channel] = hold
            self.counts["holds"] += 1
            return hold

    async def try_commit(self, channel: str) -> Cut:
        """Ends a hold with the change to the other capture. Raises
        :class:`SpliceRefused` while no cut can be proven. After the limit of the
        hold it is released instead, and :class:`SpliceRefused` says so."""
        return await self._try_commit(channel, await self._known_hold(channel))

    @_whole
    async def _try_commit(self, channel: str, hold: Hold) -> Cut:
        async with self._turn():
            if self._holds.get(channel) is not hold:
                raise SpliceRefused(f"the hold of '{channel}' is over")
            await self._refuse_after_limit(channel, hold)
            cut, ours, theirs, views = await self._compare(channel, hold.to, needs_cut=True)
            evidence = {
                "matched": cut.matched,
                "swaps": cut.swaps,
                "digests": cut.digests,
                "outgoing_anchors": [ours[cut.first[0]].cursor, ours[cut.last[0]].cursor],
                "incoming_anchors": [theirs[cut.first[1]].cursor, theirs[cut.last[1]].cursor],
            }
            through, after = ours[cut.outgoing].cursor, theirs[cut.incoming].cursor
            await self._change(channel, hold, through, after, evidence, views)
            self.counts["switches"] += 1
            self.counts["swapped_rows"] += cut.swaps
            return cut

    @_whole
    async def commit_at(self, channel: str, through: Cursor, after: Cursor) -> None:
        """Ends a hold at a given pair of rows, which must be a balanced cut."""
        async with self._turn():
            hold = self._hold_of(channel)
            await self._refuse_after_limit(channel, hold)
            if hold.after is not None and through < hold.after:
                raise SpliceRefused(f"{through} lies before the hold at {hold.after}")
            cuts, ours, theirs, views = await self._cuts(channel, hold.to)
            for cut in cuts:
                if (ours[cut.outgoing].cursor, theirs[cut.incoming].cursor) == (through, after):
                    evidence = {"matched": cut.matched}
                    await self._change(channel, hold, through, after, evidence, views)
                    self.counts["switches"] += 1
                    return
            raise SpliceRefused(f"{through} and {after} are not a balanced cut")

    async def release(self, channel: str, reason: str = "given up") -> None:
        """Ends a hold without a change. What had waited is appended."""
        await self._release(channel, await self._known_hold(channel), reason)

    @_whole
    async def _release(self, channel: str, hold: Hold, reason: str) -> None:
        async with self._turn():
            if self._holds.get(channel) is hold:  # Nobody has ended it meanwhile.
                await self._keep_capture(channel, reason)

    async def _keep_capture(self, channel: str, reason: str) -> None:
        _log().info("the channel %r keeps its capture: %s", channel, reason)
        await self._publish({channel: self._states[channel]}, {SPLICE_PENDING + channel: None})
        del self._holds[channel]
        self.counts["releases"] += 1

    async def _refuse_after_limit(self, channel: str, hold: Hold) -> None:
        """No change is made any more once the limit of its hold has passed, even
        if a cut can be proven by now."""
        if self._is_over(hold):
            await self._refuse(channel)

    async def _refuse(self, channel: str) -> NoReturn:
        await self._keep_capture(channel, _LIMIT_PASSED)
        raise SpliceRefused(f"the channel '{channel}' keeps its capture: {_LIMIT_PASSED}")

    @_whole
    async def fail_over(self, channel: str, to: str) -> Gap:
        """Changes to another capture without a proof, because the current one
        has ended. What it has is appended, and then comes a declared gap: rows
        around it may be missing or come twice."""
        async with self._turn():
            state, rule = self._states[channel], self._channels[channel]
            if to not in self._captures or to == state.segments[-1].capture:
                raise ConfigurationError(f"the channel '{channel}' cannot change to '{to}'")
            segment = state.segments[-1]
            old = await self._capture(segment.capture, rule)
            new = await self._capture(to, rule)
            last = state.cursor or Cursor(BEFORE_ALL, 0)
            async for row in self._rows(old, rule, state.after, None):
                last = row.cursor
            begin = max(BEFORE_ALL if old.through is None else old.through, _least(state.through))
            if new.through is None or new.through <= begin:
                raise SpliceRefused(f"the capture '{to}' has nothing after {begin}")
            after = Cursor(begin, _LAST_SEQ)
            first = new.through
            async for row in self._rows(new, rule, after, None):
                first = row.cursor.key
                break
            start = begin if last.key == BEFORE_ALL else last.key
            symbols = (rule.symbol or channel,)
            gap = Gap(channel, to, max(start, BEFORE_ALL + 1), first, symbols, "switch")
            hold = Hold(channel, to, state.cursor, _least(state.through), 0)
            views = {segment.capture: old, to: new}
            await self._change(channel, hold, last, after, {"gap": gap.name}, views, gap)
            self.counts["failovers"] += 1
            return gap

    async def switch(self, channel: str, to: str, *, interval: float = 0.5) -> Cut:
        """Holds the channel, waits for a proven cut and changes to the other
        capture. If the limit of the channel passes first, the current capture
        stays, and :class:`SpliceRefused` says why. A switch that is cancelled
        ends its hold too."""
        holding = asyncio.ensure_future(self.hold(channel, to))
        try:
            hold = await asyncio.shield(holding)
            while True:
                try:
                    return await self._try_commit(channel, hold)
                except SpliceRefused as error:
                    if self._is_over(hold, error):
                        await self._release(channel, hold, str(error))
                    if self._holds.get(channel) is not hold:
                        raise
                await asyncio.sleep(min(interval, max(0.0, hold.until - self._now())))
        except asyncio.CancelledError:
            await completed(self._abandon(channel, holding))
            raise

    async def _abandon(self, channel: str, holding: asyncio.Future[Hold]) -> None:
        """Ends the hold of a cancelled switch, unless it was decided."""
        try:
            await self._release(channel, await holding, "the switch was cancelled")
        except PerperError as error:
            # Without a hold there is nothing to end. Otherwise ``run`` does it.
            _log().warning("the cancelled switch of %r: %s", channel, error)

    def _is_over(self, hold: Hold, error: SpliceRefused | None = None) -> bool:
        return isinstance(error, SpliceConflict) or self._now() >= hold.until

    async def run(self, stop: asyncio.Event, interval: float = 0.5) -> None:
        """Publishes until ``stop`` is set, and decides the switches that a
        writer before this one has left open. A hold whose limit has passed is
        ended, whoever began it, so a channel never stays held for good."""
        await self._be_certain()
        left = dict(self._holds)
        while not stop.is_set():
            await self.advance()
            for channel, hold in self.pending.items():
                if left.get(channel) is hold:
                    await self._settle(channel, hold)
                elif self._is_over(hold):
                    await self._release(channel, hold, _LIMIT_PASSED)
            limits = [hold.until - self._now() for hold in self._holds.values()]
            try:
                async with asyncio.timeout(max(0.0, min([interval, *limits]))):
                    await stop.wait()
            except TimeoutError:
                pass

    async def settle(self, channel: str) -> Cut | None:
        """Decides an open switch if that is possible now, or gives it up after
        its limit."""
        return await self._settle(channel, await self._known_hold(channel))

    async def _settle(self, channel: str, hold: Hold) -> Cut | None:
        try:
            return await self._try_commit(channel, hold)
        except SpliceRefused as error:
            if self._is_over(hold, error):
                await self._release(channel, hold, str(error))
        return None

    async def maintain(self, config: MaintenanceConfig | None = None) -> dict[str, Any]:
        """Merges small files of the canonical dataset and removes old ones, see
        :class:`perper.dataset.MaintenanceRunner`."""
        async with self._lock:
            ended = set(self._ended)
        config = config or MaintenanceConfig()
        return await self._upkeep.run(config, self._dataset.publish_config, ended)

    @property
    def _table(self) -> Any:
        return self._dataset.storage.location, self._dataset.stream_id

    async def wait_published(self, seen: Any = None) -> Any:
        """See ``VirtualDataset.wait_published``."""
        told = functools.partial(NOTICES.wait, self._table)
        return await next_version(self._dataset.storage, self._dataset.stream_id, seen, told)

    async def next_merge(self, config: MaintenanceConfig) -> float | None:
        """See ``VirtualDataset.next_merge``."""
        snapshot = await self._publisher.snapshot()
        return next_merge(snapshot, self._dataset.publish_config, config)

    def _hold_of(self, channel: str) -> Hold:
        if channel not in self._holds:
            raise PerperError(f"the channel '{channel}' is not held")
        return self._holds[channel]

    async def _known_hold(self, channel: str) -> Hold:
        await self._be_certain()
        return self._hold_of(channel)

    async def _be_certain(self) -> None:
        if self._is_uncertain:
            async with self._turn():
                pass

    async def _change(
        self,
        channel: str,
        hold: Hold,
        through: Cursor,
        after: Cursor,
        evidence: dict[str, Any],
        views: Mapping[str, _View],
        gap: Gap | None = None,
    ) -> None:
        """Appends both sides of a cut in one version, from the ``views`` that it was
        found in. What a capture has got since then is no part of them, so the next step
        finds it as late rows. A change without a gap is refused when the limit of its
        hold passes before its transaction is sent."""
        if hold.after is not None and through < hold.after:
            raise SpliceRefused(f"the cut at {through} lies before the hold at {hold.after}")
        state = _State.from_fact(self._states[channel].to_fact())
        ending = state.segments[-1]
        ending.through = through
        ending.evidence = evidence
        state.segments.append(_Segment(ending.number + 1, hold.to, after=after))
        name = f"{_SEGMENT}{channel}/{ending.number}"
        facts: dict[str, str | None] = {name: json.dumps(ending.to_json())}
        if channel in self._holds:
            facts[SPLICE_PENDING + channel] = None
        if gap is not None:
            facts[gap.name] = gap.to_fact()
        try:
            await self._publish({channel: state}, facts, hold if gap is None else None, views)
        except DeadlinePassedError:
            await self._refuse(channel)
        self._holds.pop(channel, None)

    # Comparing two captures

    async def _compare(
        self, channel: str, to: str, *, needs_cut: bool
    ) -> tuple[Cut, list[_Row], list[_Row], dict[str, _View]]:
        cuts, *compared = await self._cuts(channel, to, needs_cut)
        return cuts[0], *compared

    async def _cuts(
        self, channel: str, to: str, needs_cut: bool = True
    ) -> tuple[list[Cut], list[_Row], list[_Row], dict[str, _View]]:
        """The balanced cuts, the rows of both captures, and the views they are from."""
        rule, state = self._channels[channel], self._states[channel]
        segment = state.segments[-1]
        old = await self._capture(segment.capture, rule)
        new = await self._capture(to, rule)
        if old.through is None or new.through is None:
            raise SpliceRefused("a capture has published nothing yet")
        begin = max(old.first, new.first) if state.cursor is None else state.cursor.key
        begin -= rule.look_back
        for name, capture in ((segment.capture, old), (to, new)):
            for gap in capture.gaps(rule, begin):
                raise SpliceRefused(f"the capture '{name}' declares {gap}")
        ours, theirs = [
            [row async for row in self._rows(capture, rule, Cursor(begin, -1), None)]
            for capture in (old, new)
        ]
        names = [self._fingerprints(rows, rule.fingerprint) for rows in (ours, theirs)]
        if rule.identity:
            ids = [self._fingerprints(rows, rule.identity) for rows in (ours, theirs)]
            known = dict(zip(ids[0], names[0], strict=True))
            for row, name, content in zip(theirs, ids[1], names[1], strict=True):
                if known.get(name, content) != content:
                    raise SpliceConflict(
                        f"the captures have different contents for one message of '{channel}', "
                        f"in '{to}' at {row.cursor}"
                    )
        after = -1
        if needs_cut and state.cursor is not None:
            after = max((i for i, row in enumerate(ours) if row.cursor <= state.cursor), default=-1)
        rows, views = (ours, theirs), (old, new)
        claimed = tuple(
            sum(row.cursor.key <= other.through for row in found)
            for found, other in zip(rows, (new, old), strict=True)
        )
        cuts = find_cuts(
            *names, min_rows=rule.min_rows, after=after, claimed=claimed, is_final=needs_cut
        )
        if needs_cut:
            before = [found[:end] for found, end in zip(names, cuts[0].first, strict=True)]
            for side, has, lacks in (("outgoing", 1, 0), ("incoming", 0, 1)):
                first = views[lacks].first
                start = sum(row.cursor.key < first for row in rows[has])
                lost = lacking(before[has], before[lacks], start)
                if lost and begin > first:
                    lost -= await self._received_before(rule, views[lacks], views[has], begin)
                if lost:
                    raise SpliceRefused(
                        f"the {side} capture lacks {lost.total()} rows before the matched "
                        "ones, in keys that it calls complete"
                    )
        if rule.follows:
            cuts = [cut for cut in cuts if self._is_unbroken(rule, ours, theirs, cut)]
            if not cuts:
                raise SpliceRefused(f"messages of '{channel}' are missing around every cut")
        return cuts, ours, theirs, {segment.capture: old, to: new}

    async def _received_before(
        self, rule: Channel, one: _View, other: _View, begin: int
    ) -> Counter[bytes]:
        """The rows that one capture has received just before ``begin``, and the
        other one not. Those it may have a little later."""
        start = begin - rule.look_back
        found = []
        # An equal message that is older belongs to an older one of the other side.
        for capture, first in ((one, start), (other, start - rule.look_back)):
            after, through = Cursor(first, -1), Cursor(begin, -1)
            rows = [row async for row in self._rows(capture, rule, after, through)]
            found.append(Counter(self._fingerprints(rows, rule.fingerprint)))
        return found[0] - found[1]

    @staticmethod
    def _fingerprints(rows: list[_Row], columns: tuple[str, ...]) -> list[bytes]:
        found = []
        by_batch: dict[int, list[bytes]] = {}
        for row in rows:
            if id(row.batch) not in by_batch:
                chosen = row.batch.select([_frames.KEY, *columns])
                contents = (content[1:] for _, content in row_names(chosen, ()))
                by_batch[id(row.batch)] = [
                    hashlib.sha256(repr(content).encode()).digest() for content in contents
                ]
            found.append(by_batch[id(row.batch)][row.index])
        return found

    @staticmethod
    def _is_unbroken(rule: Channel, ours: list[_Row], theirs: list[_Row], cut: Cut) -> bool:
        column, earlier, step = rule.follows
        joined = [*ours[cut.first[0] : cut.outgoing + 1]]
        joined += theirs[cut.incoming + 1 : cut.last[1] + 1]
        values = [
            tuple(row.batch.column(name)[row.index].as_py() for name in (column, earlier))
            for row in joined
        ]
        return all(
            now[0] == before[1] + step for before, now in zip(values, values[1:], strict=False)
        )

    # Reading the captures

    async def _capture(self, name: str, rule: Channel) -> _View:
        if name not in self._captures:
            raise ConfigurationError(f"the canonical dataset needs the capture '{name}'")
        snapshot = await self._captures[name]._snapshot()
        return _View(name, snapshot, rule.partition)

    async def _rows(
        self, capture: _View, rule: Channel, after: Cursor | None, through: Cursor | None
    ) -> AsyncIterator[_Row]:
        """The rows of a channel in the order of their capture. What the capture
        does not cover is one of its gaps, see :meth:`_View.gaps`."""
        import pyarrow.compute as pc

        for first, last in capture.intervals:
            start = first if after is None else max(after.key, first)
            last = last if through is None else min(through.key, last)
            if start > last:
                continue
            scan = capture.snapshot.read_batches(start, last, [rule.partition])
            async with closing(scan) as batches:
                async for found in batches:
                    chosen = None
                    for column, value in rule.where:
                        is_equal = pc.equal(found.rows.column(column), value).fill_null(False)
                        chosen = is_equal if chosen is None else pc.and_(chosen, is_equal)
                    keys, positions = found.rows.column(0).to_pylist(), found.positions
                    is_chosen = [True] * len(keys) if chosen is None else chosen.to_pylist()
                    for index, key in enumerate(keys):
                        cursor = Cursor(key, positions[index])
                        if not is_chosen[index] or (after is not None and cursor <= after):
                            continue
                        if through is not None and cursor > through:
                            return
                        yield _Row(cursor, found.rows, index)

    # Publishing

    async def _publish(
        self,
        states: Mapping[str, _State],
        facts: dict[str, str | None],
        hold: Hold | None = None,
        views: Mapping[str, _View] | None = None,
    ) -> None:
        """Appends what is complete, with facts, in one version, and continues the
        ``states`` of the channels. With a ``hold`` its transaction is not sent
        any more after the limit. The ``views`` are what the captures have, unless it
        is to be looked up now."""
        facts = dict(facts)
        parts, after_all = [], {}
        for name, before in states.items():
            state = _State.from_fact(before.to_fact())
            async with self._within(hold):
                part = await self._collect(self._channels[name], state, facts, views or {})
            if part is not None:
                parts.append((name, *part))
            if part is not None or facts:
                after_all[name] = state
        if not after_all:
            return
        for name, state in after_all.items():
            facts[_STATE + name] = state.to_fact()
        self._attempts += 1
        attempt = _core.AttemptId(self._publisher.generation, self._attempts)
        try:
            async with self._within(hold):
                limit = None if hold is None else hold.until
                submissions = await self._write(attempt, parts, limit) if parts else []
            await self._send(submissions, facts, None if hold is None else hold.until)
        except BaseException:
            self._ended.add(attempt)
            raise
        self._states.update(after_all)
        NOTICES.tell(self._table)
        self.counts["publications"] += 1
        self.counts["rows"] += sum(0 if rows is None else rows.num_rows for *_, rows in parts)

    @asynccontextmanager
    async def _within(self, hold: Hold | None) -> AsyncIterator[None]:
        """Gives up what is still going on when the limit of the hold passes."""
        if hold is None:
            yield
            return
        try:
            async with asyncio.timeout(hold.until - self._now()) as time_left:
                yield
        except TimeoutError as error:
            if not time_left.expired():
                raise
            raise DeadlinePassedError(_LIMIT_PASSED) from error
        if self._is_over(hold):
            raise DeadlinePassedError(_LIMIT_PASSED)

    async def _collect(
        self,
        rule: Channel,
        state: _State,
        facts: dict[str, str | None],
        known: Mapping[str, _View],
    ) -> tuple[int, int, pa.RecordBatch | None] | None:
        """The rows of a channel that no earlier key can follow any more."""
        rows: list[tuple[int, int, _Row]] = []
        # One version of each capture, whatever it is needed for.
        names = {segment.capture for segment in state.segments}
        current = {name: known.get(name) or await self._capture(name, rule) for name in names}
        views = [current[segment.capture] for segment in state.segments]
        least = state.least
        for segment, view in zip(state.segments, views, strict=True):
            after = state.after if segment is state.segments[0] else segment.after
            if segment is state.segments[-1] and len(state.segments) > 1:
                before = BEFORE_ALL if not rows else rows[-1][0] - 1
                through = max(_least(state.through), before, _least(view.through))
            elif len(state.segments) == 1:
                through = max(_least(state.through), _least(view.through))
            async for row in self._rows(view, rule, after, segment.through):
                least = max(least, row.cursor.key)
                rows.append((least, segment.number, row))
        published = (await self._publisher.snapshot()).facts
        parts = await self._earlier_parts(rule, state, published, current)
        parts += zip(state.segments, views, strict=True)
        self._note_late(rule, state, parts, facts)
        first = state.first
        if first is None:  # A capture that was left can have nothing at all.
            first = next((view.first for view in views if view.first is not None), None)
        if first is None or through < first:
            return None
        self._declare_gaps(rule, parts, published, facts, first, through)
        if through <= _least(state.through):
            return None
        start = first if state.through is None else state.through + 1
        ready = [entry for entry in rows if entry[0] <= through]
        if any(key < start for key, *_ in ready):
            raise ConflictingContentError(
                f"a row of '{rule.name}' would get a key before {start}, which is complete"
            )
        state.first, state.through = first, through
        if ready:
            state.least, number, last = ready[-1]
            state.cursor = last.cursor
            state.segments = [s for s in state.segments if s.number >= number]
        if len(ready) == len(rows):
            # Whatever comes next belongs to the last segment.
            if state.segments[0].number != state.segments[-1].number:
                state.segments = state.segments[-1:]
                state.cursor = state.segments[0].after
        return start, through, self._batch(ready)

    @staticmethod
    def _declare_gaps(
        rule: Channel,
        parts: list[tuple[_Segment, _View | None]],
        published: Mapping[str, str],
        facts: dict[str, str | None],
        first: int,
        through: int,
    ) -> None:
        """Declares what the captures lack among the canonical keys, unless it is
        declared or was filled. A capture can find out about a loss when its keys are
        canonical already, or after another one took over. So every segment is looked at
        each time."""
        known = gaps_among({**published, **facts})
        losses = Losses(known.values(), fills_among(published).values())
        # Gaps are equal whatever their occurrence is, but a later loss is another one.
        declared = {(gap, gap.loss) for gap in losses.open}
        for number, (segment, view) in enumerate(parts):
            following = [each for each, _ in parts[number + 1 : number + 2]]
            for gap in view.gaps(rule, first) if view is not None else ():
                gap = _taken_from(gap, segment, *following)
                if gap.from_key > min(gap.to_key, through):
                    continue
                moved = replace(gap, partition=rule.name, shard=f"{view.name}.{gap.shard}")
                # Most are, and this is the quick way to see it.
                if (moved, moved.loss) not in declared:
                    for part in losses.declare(moved):
                        facts[add_gap(known, part)] = part.to_fact()

    async def _earlier_parts(
        self,
        rule: Channel,
        state: _State,
        facts: Mapping[str, str],
        current: Mapping[str, _View],
    ) -> list[tuple[_Segment, _View | None]]:
        """The segments that are completely published, with what their captures have
        now, which is the ``current`` view for those in use. It is ``None`` for one that
        nobody can read at the moment: the channel does not need it any more, so it must
        not stop."""
        parts: list[tuple[_Segment, _View | None]] = []
        views: dict[str, _View | None] = dict(current)
        for number in range(1, state.segments[0].number):
            text = facts.get(f"{_SEGMENT}{rule.name}/{number}")
            if text is None:
                continue
            segment = _Segment.from_json(json.loads(text))
            name = segment.capture
            if name not in views:
                views[name] = None
                if name in self._captures:
                    try:
                        views[name] = await self._capture(name, rule)
                    except StorageError as error:
                        _log().warning(
                            "whether the capture %r has lost more of the canonical channel %r "
                            "is looked at again later: %s",
                            name,
                            rule.name,
                            error,
                        )
            parts.append((segment, views[name]))
        return parts

    def _note_late(
        self,
        rule: Channel,
        state: _State,
        parts: list[tuple[_Segment, _View | None]],
        facts: dict[str, str | None],
    ) -> None:
        """Rows that a capture has added to keys that are canonical already
        are not appended. The dataset says where they are. This concerns all keys that
        the channel has ever taken from a capture, also before another one took over."""
        taken: dict[str, list[tuple[int, int]]] = {}
        views = {view.name: view for _, view in parts if view is not None}
        for number, (segment, view) in enumerate(parts):
            if view is None or segment.number > state.segments[0].number:
                continue  # Of those after the first one nothing is published yet.
            following = parts[number + 1][0] if number + 1 < len(parts) else None
            first, last = _keys_of(segment, following)
            if segment is state.segments[0]:
                last = min(last, BEFORE_ALL if state.after is None else state.after.key)
            taken.setdefault(view.name, []).append((first, last))
        for name, view in views.items():
            if view.snapshot is None:
                continue
            known = state.versions.get(name)
            state.versions[name] = view.snapshot.version
            if known is None:
                continue
            for record in view.snapshot.revisions_since(known):
                if record.partition != rule.partition:
                    continue
                keys = [
                    (max(low, first), min(high, last))
                    for low, high in (interval.as_closed() for interval in record.affected)
                    for first, last in taken.get(name, ())
                    if max(low, first) <= min(high, last)
                ]
                if keys:
                    self.counts["late_revisions"] += 1
                    facts[fact_name(_LATE, rule.name, name, record.version)] = json.dumps(keys)
                    _log().warning(
                        "the capture %r has late rows for %s of the canonical channel %r",
                        name,
                        keys,
                        rule.name,
                    )

    def _batch(self, rows: list[tuple[int, int, _Row]]) -> pa.RecordBatch | None:
        import pyarrow as pa

        if not rows:
            return None
        taken: list[pa.RecordBatch] = []
        start = 0
        for end in range(1, len(rows) + 1):
            if end < len(rows) and rows[end][2].batch is rows[start][2].batch:
                continue
            indices = [row.index for _, _, row in rows[start:end]]
            taken.append(rows[start][2].batch.take(pa.array(indices)))
            start = end
        [batch] = pa.Table.from_batches(taken).combine_chunks().to_batches()
        columns = [
            pa.array([key for key, *_ in rows], pa.int64()),
            *batch.columns[1:],
            pa.array([number for _, number, _ in rows], pa.int64()),
            pa.array([row.cursor.key for *_, row in rows], pa.int64()),
            pa.array([row.cursor.seq for *_, row in rows], pa.int64()),
        ]
        return pa.RecordBatch.from_arrays(columns, schema=self._schema)

    async def _write(
        self,
        attempt: _core.AttemptId,
        parts: list[tuple[str, int, int, pa.RecordBatch | None]],
        limit: float | None,
    ) -> list[_core.Submission]:
        """Stores the rows in files. Their upload ends at the limit by itself,
        because it would go on when only the waiting for it ended."""
        stream = self._dataset.stream_id
        writer = _core.BatchWriter(
            self._dataset.storage,
            stream,
            self._schema,
            attempt,
            writer=self._publisher.writer,
            key_column=_frames.KEY,
            publish=self._dataset.publish_config,
        )
        found = []
        for name, first, through, rows in parts:
            await writer.assign(name, _core.computation_scope(stream, name), first)
            if rows is not None:
                await writer.push(name, rows)
            await writer.prove(name, through)
        if (submission := await writer.flush(upload_before=limit)) is not None:
            found.append(submission)
        return found


class _View:
    """What a capture has published of a partition."""

    def __init__(self, name: str, snapshot: _core.Snapshot | None, partition: str) -> None:
        self.name = name
        self.snapshot = snapshot
        intervals: list[tuple[int, int]] = []
        if snapshot is not None:
            intervals = [i.as_closed() for i in snapshot.coverage(partition).intervals]
        self.intervals = intervals
        self.first = intervals[0][0] if intervals else None
        self.through = intervals[-1][1] if intervals else None
        self._holes = [
            Gap(partition, "", before[1] + 1, after[0] - 1, (), "uncaptured")
            for before, after in zip(intervals, intervals[1:], strict=False)
        ]

    def gaps(self, rule: Channel, from_key: int) -> list[Gap]:
        """The keys from ``from_key`` on in which something may be missing."""
        facts = {} if self.snapshot is None else self.snapshot.facts
        return [
            gap
            for gap in [*self._holes, *gaps_among(facts).values()]
            if gap.partition == rule.partition
            and gap.to_key >= from_key
            and (rule.symbol is None or not gap.symbols or rule.symbol in gap.symbols)
        ]


_COUNTERS = (
    "rows",
    "publications",
    "holds",
    "switches",
    "releases",
    "failovers",
    "swapped_rows",
    "late_revisions",
    "maintenance_runs",
    "optimize_runs",
    "vacuum_runs",
    "bytes_reclaimed",
)


def _taken_from(gap: Gap, segment: _Segment, following: _Segment | None = None) -> Gap:
    """The part of a gap in the keys for which the channel has this segment. It is
    empty if ``to_key`` lies before ``from_key``."""
    from_key, to_key = gap.from_key, gap.to_key
    if segment.after is not None:
        # Others with the key of a row can still come, but none after the last one.
        is_whole = segment.after.seq == _LAST_SEQ
        from_key = max(from_key, segment.after.key + is_whole)
    if following is not None:
        # Without a row the end of the segment says nothing.
        to_key = min(to_key, max(segment.through.key, following.after.key))
    return replace(gap, from_key=from_key, to_key=to_key)


def _keys_of(segment: _Segment, following: _Segment | None) -> tuple[int, int]:
    """The first and the last key of its capture that a segment can have rows of."""
    first, last = BEFORE_ALL, _LAST_KEY
    if segment.after is not None:
        first = segment.after.key + (segment.after.seq == _LAST_SEQ)
    if segment.through is not None:
        last = segment.through.key
        if following is not None and following.after.seq == _LAST_SEQ:
            # It was left without a proof, after everything that was complete.
            last = max(last, following.after.key)
    return first, last


def _captures_in(facts: Mapping[str, str | None], channel: str) -> set[str]:
    """The captures of all segments of a channel that some facts tell of."""
    found = set()
    if (text := facts.get(_STATE + channel)) is not None:
        found |= {segment.capture for segment in _State.from_fact(text).segments}
    begin = f"{_SEGMENT}{channel}/"
    for name, text in facts.items():
        # The name of another channel can begin like this one.
        if text is not None and name.startswith(begin) and name[len(begin) :].isdigit():
            found.add(_Segment.from_json(json.loads(text)).capture)
    return found


def _text_of(value: Any) -> str:
    """A value that a column is compared with. Equal ones have the same text."""
    import pyarrow as pa

    scalar = pa.scalar(value)
    return f"{scalar.type}:{scalar.as_py()!r}"


def _least(key: int | None) -> int:
    return BEFORE_ALL if key is None else key
