"""One subscriber: first the history, then what comes live."""

from __future__ import annotations

import asyncio
import time
import uuid
from collections import Counter, defaultdict, deque
from collections.abc import AsyncIterator, Awaitable, Callable, Collection, Iterable, Mapping
from dataclasses import dataclass, field, replace
from typing import TYPE_CHECKING, Any, Self

from perper._aio import closing, end_tasks, merged, until_cancelled
from perper.errors import ConfigurationError, PerperError, UnsupportedOperationError
from perper.live import events
from perper.live.config import LiveConfig
from perper.live.hub import Lagged, LaneView, View
from perper.live.identity import row_names
from perper.live.link import LinkLost, LiveBackend, LiveLink
from perper.live.ranges import Ranges

if TYPE_CHECKING:
    import pyarrow as pa

    from perper import _core
    from perper.dataset.base import VirtualDataset

#: How many records of a history without a known end are looked at first.
_LOOK_AHEAD = 65_536
#: The facts of partitions whose canonical writer changes its source.
SPLICE_PENDING = "canonical/pending/"


class Subscription:
    """The events of a dataset for one subscriber, see ``subscribe``.

    Iterate it once, and close it, for example with ``async with``. The
    classes of the events are in :mod:`perper.live`.
    """

    def __init__(self, dataset: VirtualDataset, follower: _Follower, ordered: bool) -> None:
        follower.tells_reached = ordered
        self._dataset = dataset
        self._follower = follower
        self._is_over = asyncio.Event()
        source = follower.events()
        self._ordering = _Ordering(dataset, follower) if ordered else None
        if self._ordering is not None:
            follower.ordering = self._ordering
            source = self._ordering.events(source)
        self._events = until_cancelled(source, self._is_over)
        self._is_reading = False

    def __aiter__(self) -> Self:
        return self

    async def __anext__(self) -> Any:
        if self._is_reading:
            raise RuntimeError("one subscription cannot be read by several tasks at once")
        self._is_reading = True
        try:
            return await anext(self._events)
        finally:
            self._is_reading = False
            if self._is_over.is_set():
                await self._events.aclose()

    @property
    def held_bytes(self) -> int:
        """The bytes of records that are kept for this subscriber alone, from its
        registration on: what it was given, what waits for its order, and what
        was fetched for it. They stay within ``LiveConfig.buffer_bytes``. A single
        record that does not fit there raises :class:`SubscriberOverflowError`."""
        return self._follower.held_bytes

    async def close(self) -> None:
        """Ends the subscription. The source stops after the last one."""
        self._is_over.set()
        self._dataset._subscriptions.discard(self)
        if not self._is_reading:
            await self._events.aclose()
        await self._follower.close()

    async def __aenter__(self) -> Self:
        return self

    async def __aexit__(self, *_: object) -> None:
        await self.close()


async def open_subscription(
    dataset: VirtualDataset,
    backend: LiveBackend | None,
    from_key: int | None,
    *,
    partitions: Iterable[str] | None,
    ordered: bool,
    replay: bool,
    poll_interval: float | None,
) -> Subscription:
    """Registers a subscriber. Records from this moment on do not escape it."""
    follower: _Follower
    chosen = None if partitions is None else list(partitions)
    if poll_interval is not None:
        follower = _TableFollower(dataset, from_key, chosen, poll_interval)
    else:
        follower = _LiveFollower(dataset, backend, from_key, chosen, replay)
    try:
        await follower.begin()
    except BaseException:
        await follower.close()
        raise
    subscription = Subscription(dataset, follower, ordered)
    dataset._subscriptions.add(subscription)
    return subscription


class _Follower:
    """The position in the storage and what was given beyond it."""

    #: Whether the subscriber needs to know how far the storage was read.
    tells_reached = False
    #: Where the records wait for their order, if the subscriber wants one.
    ordering: _Ordering | None = None

    def __init__(
        self,
        dataset: VirtualDataset,
        from_key: int | None,
        partitions: list[str] | None,
        limit: int | None = None,
        replay: bool = True,
    ) -> None:
        self._dataset = dataset
        self.from_key = from_key
        #: How many bytes of records may be kept, here and for their order.
        self.limit = limit
        #: Whether the subscriber wants to read again what it was too slow for.
        self.replay = replay
        self._chosen = partitions
        self._replayable = dataset.can_produce
        producer = dataset._producer
        self._identity = () if producer is None else producer.identity
        # By partition: everything up to this key was given or is known.
        self._reached: dict[str, int] = {}
        # The first key that the subscriber wants.
        self._first: dict[str, int] = {}
        # The records beyond it that were given, and the last key of those for
        # which there was no room.
        self._given: dict[str, list[pa.RecordBatch]] = {}
        self._forgotten: dict[str, int] = {}
        # The version of the table when the partition was begun.
        self._begun: dict[str, int] = {}
        # What was given, in parts: the first key of each, and the version up to which
        # its late rows are accounted for. Only given keys have one. What the table gets
        # for others while they are read or before they are published is told later.
        self._checked: dict[str, list[tuple[int, int]]] = {}
        # The version from which each partition was read last.
        self._read_at: dict[str, int] = {}
        # The gaps that were told, by partition, shard and reason.
        self._told_gaps: defaultdict[Any, list[events.Gap]] = defaultdict(list)
        # The keys of each partition that it was told nobody has stored.
        self._uncaptured: defaultdict[str, Ranges] = defaultdict(Ranges)

    async def begin(self) -> None: ...

    async def close(self) -> None: ...

    def events(self) -> AsyncIterator[Any]:
        raise NotImplementedError

    def _choose(self, available: Iterable[str]) -> list[str]:
        available = list(available)
        if self._chosen is None:
            return available
        return [partition for partition in available if partition in self._chosen]

    def _begin_at(self, partition: str, key: int, version: int) -> None:
        self._reached[partition] = key
        self._first[partition] = key + 1
        self._given[partition] = []
        self._begun[partition] = version
        self._checked[partition] = []

    def _reach(self, partition: str, key: int, version: int | None = None) -> None:
        """Everything up to a key was given. A later ``version`` than this one can have
        more among these keys. Without it, that is any since the beginning."""
        if key <= self._reached[partition]:
            return
        version = self._begun[partition] if version is None else version
        self._checked[partition].append((self._reached[partition] + 1, version))
        self._reached[partition] = key
        beyond = (_beyond(batch, key) for batch in self._given[partition])
        self._given[partition] = [batch for batch in beyond if batch.num_rows]
        if self._forgotten.get(partition, key) <= key:
            self._forgotten.pop(partition, None)

    def _remember(self, partition: str, batch: pa.RecordBatch) -> None:
        """Keeps what was given, to tell it from what is new after a break. A
        partition whose publication is held up can need more than there is room
        for. Its records are forgotten, and only a break makes a difference."""
        self._given[partition].append(batch)
        sizes = {p: sum(b.nbytes for b in given) for p, given in self._given.items()}
        while self.limit is not None and sum(sizes.values()) > self.limit:
            largest = max(sizes, key=sizes.__getitem__)
            self._forget(largest)
            sizes[largest] = 0

    def _forget(self, partition: str) -> None:
        keys = [int(batch.column(0).to_numpy().max()) for batch in self._given[partition]]
        if keys:
            known = self._forgotten.get(partition, events.BEFORE_ALL)
            self._forgotten[partition] = max(known, *keys)
            self._given[partition] = []

    @property
    def given_bytes(self) -> int:
        return sum(batch.nbytes for given in self._given.values() for batch in given)

    @property
    def held_bytes(self) -> int:
        return self.given_bytes + (self.ordering.waiting_bytes if self.ordering else 0)

    def _known(self, partition: str) -> Counter[Any]:
        if partition in self._forgotten:
            raise events.SubscriberOverflowError(
                f"a subscriber of the dataset '{self._dataset.id}' has to continue after a "
                f"break, and more than {self.limit} bytes of the partition '{partition}' were "
                f"given and are not published yet: subscribe again from {self._reached[partition]}"
            )
        given = self._given[partition]
        return Counter(name for batch in given for name, _ in row_names(batch, self._identity))

    def _fresh(self, batch: pa.RecordBatch, known: Counter[Any]) -> pa.RecordBatch:
        """The rows that were not given yet, each as often as it is there."""
        import pyarrow as pa

        if not known:
            return batch
        chosen = []
        for name, _ in row_names(batch, self._identity):
            chosen.append(known[name] == 0)
            if known[name]:
                known[name] -= 1
        return batch.filter(pa.array(chosen, pa.bool_()))

    def _tell_gap(self, gap: events.Gap) -> list[events.Gap]:
        """What is new in a gap. What the hub declares piece by piece is one fact in
        the table. Keys that are lost again after they were filled are new."""
        told = self._told_gaps[gap.partition, gap.shard, gap.reason]
        parts = gap.beyond(told)
        for new in parts:
            joined, apart = new, []
            for each in told:
                is_near = each.from_key - 1 <= new.to_key and new.from_key <= each.to_key + 1
                if is_near and (each.occurrence, each.symbols) == (new.occurrence, new.symbols):
                    first = min(joined.from_key, each.from_key)
                    joined = replace(joined, from_key=first, to_key=max(joined.to_key, each.to_key))
                else:
                    apart.append(each)
            told[:] = [*apart, joined]
        return [part for part in parts if part.to_key >= self._first[gap.partition]]

    async def _catch_up(self, targets: dict[str, int]) -> AsyncIterator[Any]:
        """Reads from the storage up to a key of each partition, together as
        far as possible, so that the keys stay in their order."""
        behind = {p: key for p, key in targets.items() if key > self._reached[p]}
        while behind:
            low = min(self._reached[p] for p in behind)
            group = [p for p in behind if self._reached[p] == low]
            stops = [behind[p] for p in group] + [self._reached[p] for p in behind]
            through = min(stop for stop in stops if stop > low)
            async for event in self._read(group, low + 1, through):
                yield event
            for partition in group:
                self._reach(partition, through, self._read_at[partition])
                if self.tells_reached:
                    yield events.Reached(partition, through)
                if behind[partition] <= through:
                    del behind[partition]

    async def _read(self, partitions: list[str], from_key: int, to_key: int) -> AsyncIterator[Any]:
        dataset = self._dataset
        snapshot = await dataset._snapshot()
        for partition in partitions:
            version = self._begun[partition] if snapshot is None else snapshot.version
            self._read_at[partition] = version
        async for event in self._find_revisions(snapshot):
            yield event
        if self._replayable:
            [partition] = partitions
            known = self._known(partition)
            stream = dataset.to_stream()
            if snapshot is not None:
                for event in self._facts(snapshot, partitions, from_key, to_key):
                    yield event
            async with closing(stream._batches(from_key, to_key)) as batches:
                async for batch in batches:
                    rows = self._fresh(batch.rows, known)
                    if rows.num_rows:
                        yield events.Rows(partition, rows)
            return
        missing = {p: _uncovered(snapshot, from_key, to_key, p) for p in partitions}
        if any(missing.values()) and len(partitions) > 1:
            for partition in partitions:  # Each has its own covered keys.
                async for event in self._read([partition], from_key, to_key):
                    yield event
            return
        if snapshot is not None:
            for event in self._facts(snapshot, partitions, from_key, to_key):
                yield event
        # The same record can be in several partitions, and each has its own.
        known = {partition: self._known(partition) for partition in partitions}
        start = from_key
        for gap in [*missing[partitions[0]], (to_key + 1, to_key + 1)]:
            if gap[0] > start:
                async for event in self._scan(snapshot, partitions, start, gap[0] - 1, known):
                    yield event
            if gap[0] <= to_key:
                self._uncaptured[partitions[0]].add(*gap)
                yield events.Uncaptured(partitions[0], *gap)
            start = gap[1] + 1

    async def _scan(
        self,
        snapshot: _core.Snapshot,
        partitions: list[str],
        from_key: int,
        to_key: int,
        known: Mapping[str, Counter[Any]],
    ) -> AsyncIterator[events.Rows]:
        found = snapshot.read_batches(from_key, to_key, partitions, reuse_downloads=True)
        async with closing(found) as scan:
            async for batch in scan:
                start = 0
                owners = batch.partitions if len(partitions) > 1 else [partitions[0]] * len(batch)
                for end in range(1, len(owners) + 1):
                    if end < len(owners) and owners[end] == owners[start]:
                        continue
                    owner = owners[start]
                    rows = self._fresh(batch.rows.slice(start, end - start), known[owner])
                    if rows.num_rows:
                        yield events.Rows(owner, rows)
                    start = end

    def _facts(
        self, snapshot: _core.Snapshot, partitions: list[str], from_key: int, to_key: int
    ) -> list[events.Gap]:
        """The declared gaps that touch some keys."""
        found = []
        for gap in events.gaps_among(snapshot.facts).values():
            if gap.partition in partitions and gap.from_key <= to_key and gap.to_key >= from_key:
                found += self._tell_gap(gap)
        return found

    def _stored_since(self, snapshot: _core.Snapshot, partition: str) -> Ranges:
        """The keys that nobody had stored when they were passed, and that the table has
        now. A journal that was found later can have them. They are told once."""
        told, stored = self._uncaptured.pop(partition, Ranges()), Ranges()
        if not told:
            return stored
        parts = list(told)
        missing = deque(_uncovered(snapshot, parts[0][0], parts[-1][1], partition))
        for low, high in parts:
            while missing and missing[0][0] <= high:
                first, last = missing[0]
                if last >= low:
                    if low < first:
                        stored.add(low, first - 1)
                    self._uncaptured[partition].add(max(low, first), min(high, last))
                    low = last + 1
                if last > high:
                    break  # The next part can have more of it.
                missing.popleft()
            if low <= high:
                stored.add(low, high)
        return stored

    async def _find_revisions(
        self, snapshot: _core.Snapshot | None = None
    ) -> AsyncIterator[events.Invalidated | events.Gap]:
        """What is new among the keys that were given, from the versions of the
        table. A notice that got lost makes no difference, because it is only a
        hint to do this earlier."""
        if snapshot is None:
            snapshot = await self._dataset._snapshot(pins=False)
        if snapshot is None:
            return
        for partition in list(self._checked):
            # Whoever takes an event from here can look at the table and give more before
            # this goes on. So what is known of a partition is read when it is its turn,
            # and it is replaced before the first event of it, not after.
            checked = self._checked[partition]
            since = min((version for _, version in checked), default=snapshot.version)
            if snapshot.version <= since:
                continue
            first, last = self._first[partition], self._reached[partition]
            ends = [*(low - 1 for low, _ in checked[1:]), last]
            parts = [
                (max(low, first), end, version)
                for (low, version), end in zip(checked, ends, strict=True)
            ]
            later: list[tuple[int, int]] = []
            for low, version in checked:
                version = max(version, snapshot.version)  # It can be read from a later one.
                if not later or later[-1][1] != version:
                    later.append((low, version))
            self._checked[partition] = later
            stored = self._stored_since(snapshot, partition)
            if stored:
                yield events.Invalidated(partition, tuple(stored), snapshot.version)
            for record in snapshot.revisions_since(since):
                if record.partition != partition:
                    continue
                seen = Ranges()
                for low, high in (interval.as_closed() for interval in record.affected):
                    for start, end, version in parts:
                        if version < record.version:
                            # The keys that were told just now are told as of this snapshot.
                            for each in stored.beyond(max(low, start), min(high, end)):
                                seen.add(*each)
                if seen:
                    yield events.Invalidated(partition, tuple(seen), record.version)
            if first <= last:
                for gap in self._facts(snapshot, [partition], first, last):
                    yield gap


class _LiveFollower(_Follower):
    """Follows the hubs of a dataset."""

    def __init__(
        self,
        dataset: VirtualDataset,
        backend: LiveBackend,
        from_key: int | None,
        partitions: list[str] | None,
        replay: bool,
    ) -> None:
        # The rest of the buffer is for what is fetched, see ``_room``.
        limit = backend.live.buffer_bytes * 3 // 8
        super().__init__(dataset, from_key, partitions, limit, replay)
        self._backend = backend
        self._config: LiveConfig = backend.live
        self._lease = uuid.uuid4().hex
        self._links: list[LiveLink] = []
        # Where each link continues, and what was fetched from it.
        self._arrivals: dict[int, _Arrival] = {}
        # The partitions of which a part comes after their comparison only.
        self._cut: set[str] = set()
        self._heartbeat: asyncio.Task[None] | None = None
        # The partitions whose history comes first, once it is known where it ends.
        self._waiting: set[str] = set()
        # Live records beyond these keys wait until the history was compared.
        self._limits: dict[str, int] = {}
        # How many bytes the links may give at the moment. Only one of them at a time
        # gives what needs more than its share.
        self._asked = 0
        self._fetching = asyncio.Lock()

    async def begin(self) -> None:
        dataset = self._dataset
        snapshot = await dataset._snapshot(pins=False)
        version = 0 if snapshot is None else snapshot.version
        self._links = await self._backend.open_live(dataset, self._lease)
        self._heartbeat = asyncio.ensure_future(self._keep_leases())
        if self._chosen is not None:
            offered = [partition for link in self._links for partition in link.partitions]
            unknown = sorted(set(self._chosen) - set(offered))
            if unknown:
                raise ConfigurationError(
                    f"the live source of '{dataset.id}' has the partitions {offered}, "
                    f"not {unknown}"
                )
        for index, link in enumerate(self._links):
            chosen = self._choose(link.partitions)
            for partition in chosen:
                key = events.BEFORE_ALL if self.from_key is None else self.from_key - 1
                self._begin_at(partition, key, version)
            if self.from_key is None and chosen:
                room = self.limit - self.given_bytes
                view = await link.attach(self._lease, None, None, room, chosen)
                self._register(index, view)

    def _register(self, index: int, view: View) -> None:
        """Begins with what comes from now on. What the hub has already counts as
        given, and it takes room like everything else that was given. What there
        is no room for was not even fetched, and it is as good as forgotten."""
        self._arrivals[index] = _Arrival(view.cursor, view.has_ended, self._links[index])
        for partition, lane in view.lanes.items():
            known = [key for key in (lane.through_key, lane.base) if key is not None]
            key = max(known, default=events.BEFORE_ALL)
            self._begin_at(partition, key, self._begun[partition])
            for rows in lane.rows:
                batch = _beyond(rows.batch, self._reached[partition])
                if batch.num_rows:
                    self._remember(partition, batch)
            if lane.cut_through is not None and lane.cut_through > self._reached[partition]:
                self._forgotten[partition] = lane.cut_through
            for gap in lane.gaps:
                if lane.watermark is not None and gap.to_key <= lane.watermark:
                    self._tell_gap(gap)  # It is over, like the records before.
                else:
                    self._arrivals[index].gaps.append(gap)

    @property
    def held_bytes(self) -> int:
        return super().held_bytes + sum(each.bytes for each in self._arrivals.values())

    def _room(self) -> int:
        """How many bytes may be fetched at once. They can be kept twice then: as
        given, and until it is their turn."""
        used = super().held_bytes + 2 * sum(each.bytes for each in self._arrivals.values())
        followed = sum(1 for link in self._links if self._choose(link.partitions))
        share = max(0, self._config.buffer_bytes - used) // (2 * followed)
        return min(share, self._free())

    def _free(self) -> int:
        """How many bytes are neither kept nor on their way."""
        return max(0, self._config.buffer_bytes - self.held_bytes - self._asked)

    async def _fetch(
        self,
        method: Callable[..., Awaitable[Any]],
        *args: Any,
        partitions: Collection[str],
        may_forget: bool = False,
    ) -> Any:
        """What a method of a link gives for the room there is. A single record can need
        more than the share of its link. Then it gets all that is free, if necessary in
        place of what is only kept for a break."""

        async def ask(room: int) -> Any:
            self._asked += room
            try:
                return await method(*args, room, partitions)
            finally:
                self._asked -= room

        try:
            return await ask(self._room())
        except events.SubscriberOverflowError:
            async with self._fetching:
                try:
                    return await ask(self._free())
                except events.SubscriberOverflowError:
                    if not may_forget or not self.given_bytes:
                        raise
                    for partition in list(self._given):
                        self._forget(partition)
                    return await ask(self._free())

    async def close(self) -> None:
        if self._heartbeat is not None:
            await end_tasks(self._heartbeat)
        for link in self._links:
            try:
                await link.release(self._lease)
            except (LinkLost, PerperError):
                pass  # It is gone, and its leases with it.
        self._links = []

    async def _keep_leases(self) -> None:
        while True:
            await asyncio.sleep(self._config.lease_timeout / 3)
            for link in list(self._links):
                try:
                    await link.keep(self._lease)
                except (LinkLost, PerperError):
                    pass  # The reader finds out and says why.

    def events(self) -> AsyncIterator[Any]:
        followed = [
            self._follow(index)
            for index, link in enumerate(self._links)
            if self._choose(link.partitions)
        ]
        return followed[0] if len(followed) == 1 else merged(followed)

    async def _follow(self, index: int) -> AsyncIterator[Any]:
        while True:
            link = self._links[index]
            try:
                async with closing(self._follow_link(index, link)) as followed:
                    async for event in followed:
                        yield event
                return
            except LinkLost:
                if self._links[index] is link:
                    # The position is kept, so nothing is given twice or left out.
                    links = await self._backend.open_live(self._dataset, self._lease)
                    self._links = self._in_place(links)

    def _in_place(self, links: list[LiveLink]) -> list[LiveLink]:
        """New links in the order of those they replace. Which one a link replaces follows
        from its partitions, because no two links have one in common."""
        by_partitions = {frozenset(link.partitions): link for link in links}
        wanted = [frozenset(link.partitions) for link in self._links]
        if set(by_partitions) != set(wanted):
            raise ConfigurationError(
                f"the live source of '{self._dataset.id}' has its partitions in the groups "
                f"{sorted(map(sorted, by_partitions))} now, and a subscriber began with "
                f"{sorted(map(sorted, wanted))}: subscribe again"
            )
        return [by_partitions[partitions] for partitions in wanted]

    async def _follow_link(self, index: int, link: LiveLink) -> AsyncIterator[Any]:
        arrival = self._arrivals.get(index)
        if arrival is None or arrival.registered_on is not link:
            # Also after a link that was lost before it had given everything: what it
            # has given is known, and the storage or the next one has the others.
            arrival = self._arrivals[index] = _Arrival()
            async for event in self._arrive(link, arrival):
                yield event
        arrival.registered_on = None
        for gap in arrival.gaps:
            for part in self._tell_gap(gap):
                yield part
        own = self._choose(link.partitions)
        check_at = time.monotonic() + self._config.check_interval
        while True:
            if arrival.has_ended:
                for partition in own:
                    if partition in self._waiting:
                        async for event in self._read_rest(link, partition):
                            yield event
                async for event in self._find_revisions():
                    yield event
                yield events.Ended(tuple(own))
                return
            timeout = max(0.0, check_at - time.monotonic())
            found = await self._fetch(
                link.read, self._lease, arrival.cursor, timeout, partitions=own, may_forget=True
            )
            has_to_arrive = isinstance(found, Lagged)
            if has_to_arrive:
                if not self.replay:
                    raise events.SubscriberOverflowError(
                        f"a subscriber of the dataset '{self._dataset.id}' was too slow, and "
                        "the buffer does not have its next records any more"
                    )
            else:
                arrival.cursor, news = found
                arrival.fetch(news)
                del found, news  # They are released one by one.
                while arrival.fetched:
                    event = arrival.take()
                    if isinstance(event, events.Joined):
                        if event.partition in self._waiting:
                            has_to_arrive = True
                            break
                        self._limits[event.partition] = event.through_key
                    elif isinstance(event, events.Reread):
                        is_cut = event.partition in self._cut
                        if self.from_key is None and event.is_beginning and not is_cut:
                            self._reach(event.partition, event.through_key)
                            continue
                        has_to_arrive = True
                        break
                    elif isinstance(event, events.Revised):
                        async for late in self._find_revisions():
                            yield late
                    elif isinstance(event, events.Ended):
                        arrival.has_ended = True
                    else:
                        for heard in self._hear(event):
                            yield heard
            if has_to_arrive:
                async for event in self._arrive(link, arrival):
                    yield event
            if time.monotonic() >= check_at:
                async for event in self._find_revisions():
                    yield event
                check_at = time.monotonic() + self._config.check_interval

    def _hear(self, event: Any) -> list[Any]:
        """What the subscriber hears of an event."""
        if isinstance(event, events.Interrupted):
            return [event]
        if event.partition in self._waiting:
            return []
        if isinstance(event, events.Rows):
            batch = _beyond(event.batch, self._reached[event.partition])
            if self.from_key is not None:
                batch = _through(batch, self._limits.get(event.partition))
            if not batch.num_rows:
                return []
            self._remember(event.partition, batch)
            return [events.Rows(event.partition, batch, event.shard)]
        if isinstance(event, events.Published):
            self._reach(event.partition, event.through_key, event.version)
            if not self.tells_reached:
                return []
            return [events.Reached(event.partition, event.through_key)]
        if isinstance(event, events.Gap):
            return self._tell_gap(event)
        return [event]

    async def _arrive(self, link: LiveLink, arrival: _Arrival) -> AsyncIterator[Any]:
        """Closes the distance to the live records, at the beginning or after
        the buffer has moved on. The hub gives them in parts that fit."""
        arrival.fetch([])
        after: dict[str, tuple[int, int]] = {}
        # What was given before the first part. The parts repeat nothing.
        known: dict[str, Counter[Any]] = {}
        has_more, chosen = True, self._choose(link.partitions)
        while has_more:
            reached = {partition: self._reached[partition] for partition in chosen}
            view = await self._fetch(
                link.attach, self._lease, reached, after, partitions=chosen
            )
            lanes = view.lanes
            arrival.fetch([rows for lane in lanes.values() for rows in lane.rows or ()])
            counts = {p: None if lane.rows is None else len(lane.rows) for p, lane in lanes.items()}
            for lane in lanes.values():
                if lane.rows:
                    lane.rows.clear()  # They are released one by one.
            for partition, lane in lanes.items():
                if partition in after and counts[partition] is not None:
                    async for event in self._pass(partition, lane.through_key):
                        yield event
            targets = await self._targets(lanes)
            if targets or None in counts.values():
                arrival.fetch([])
                async for event in self._catch_up(targets):
                    yield event
                continue
            has_more = view.has_more
            arrival.cursor, arrival.has_ended = view.cursor, view.has_ended
            for partition, lane in lanes.items():
                self._waiting.discard(partition)
                self._limits.pop(partition, None)
                self._cut.discard(partition)
                if self._replayable and self.from_key is not None and lane.floor is None:
                    self._waiting.add(partition)
                    for _ in range(counts[partition]):
                        arrival.take()
                    continue
                if lane.limit is not None:
                    self._limits[partition] = lane.limit
                    if lane.cut_through is not None:
                        self._cut.add(partition)
                for gap in lane.gaps:
                    for part in self._tell_gap(gap):
                        yield part
                if partition not in known:
                    known[partition] = self._known(partition)
                if self.tells_reached and lane.through_key is not None:
                    yield events.Reached(partition, lane.through_key)
                if lane.whole is None:
                    after[partition] = lane.last
                for _ in range(counts[partition]):
                    rows = arrival.take()
                    batch = _beyond(rows.batch, self._reached[partition])
                    if self.from_key is not None:
                        batch = _through(batch, lane.limit)
                    batch = self._fresh(batch, known[partition])
                    if batch.num_rows:
                        self._remember(partition, batch)
                        yield events.Rows(partition, batch, rows.shard)
                if lane.whole is not None:
                    self._reach(partition, lane.whole)
                if lane.watermark is not None and not has_more:
                    yield events.Watermark(partition, lane.watermark)
        # The hub continues after the notices that came meanwhile.
        async for event in self._find_revisions():
            yield event

    async def _pass(self, partition: str, through_key: int | None) -> AsyncIterator[Any]:
        """What was given is published now. The table may have gaps besides."""
        reached = self._reached[partition]
        if through_key is None or through_key <= reached:
            return
        snapshot = await self._dataset._snapshot()
        for gap in self._facts(snapshot, [partition], reached + 1, through_key):
            yield gap
        self._reach(partition, through_key)

    async def _read_rest(self, link: LiveLink, partition: str) -> AsyncIterator[Any]:
        """The whole history, after the live input has ended without a record to
        show how far it goes. It is read ahead for that, further each time."""
        rows, is_all = _LOOK_AHEAD, False
        while not is_all:
            start = self._reached[partition] + 1
            through, is_all = await link.look_ahead(self._lease, start, rows)
            if through is not None:
                async for event in self._catch_up({partition: through}):
                    yield event
            rows *= 2
        self._waiting.discard(partition)

    async def _targets(self, lanes: Mapping[str, LaneView]) -> dict[str, int]:
        """Up to which keys the storage has to be read."""
        targets = {}
        for partition, lane in lanes.items():
            through = lane.through_key
            if self.from_key is None and self._reached[partition] == events.BEFORE_ALL:
                # Registered before there was anything. What it wants begins here.
                start = await self._beginning(partition, lane)
                if start is not None:
                    self._reached[partition], self._first[partition] = start - 1, start
            if through is None:
                # Nothing came live yet. What is published does not have to wait.
                snapshot = await self._dataset._snapshot(pins=False)
                through = _covered_from(snapshot, self._reached[partition] + 1, partition)
            if through is not None and through > self._reached[partition]:
                targets[partition] = through
        return targets

    async def _beginning(self, partition: str, lane: LaneView) -> int | None:
        """The first key since the registration. A hub that is gone may have
        given or published records that its successor does not begin with."""
        starts = [batch.column(0).to_numpy().min() for batch in self._given[partition]]
        if lane.floor is not None:
            starts.append(lane.floor)
        if lane.through_key is not None and not self._replayable:
            snapshot = await self._dataset._snapshot(pins=False)
            if snapshot is not None:
                starts.append(_first_covered(snapshot, partition))
        known = [int(start) for start in starts if start is not None]
        return min(known, default=None)


@dataclass
class _Arrival:
    """Where to continue in the buffer of a hub, and what comes before that."""

    cursor: int = 0
    has_ended: bool = False
    #: The link that has given the cursor to a new subscriber, until that one reads there.
    #: The cursor means nothing on any other one.
    registered_on: LiveLink | None = None
    #: What was lost before, among keys that are not complete yet.
    gaps: list[events.Gap] = field(default_factory=list)
    #: The events that were fetched and not looked at yet.
    fetched: deque[Any] = field(default_factory=deque)
    bytes: int = 0

    def fetch(self, found: Iterable[Any]) -> None:
        self.fetched = deque(found)
        self.bytes = sum(events.rows_bytes(event) for event in self.fetched)

    def take(self) -> Any:
        event = self.fetched.popleft()
        self.bytes -= events.rows_bytes(event)
        return event


class _TableFollower(_Follower):
    """Follows the versions of a table, whoever writes it."""

    def __init__(
        self,
        dataset: VirtualDataset,
        from_key: int | None,
        partitions: list[str] | None,
        interval: float,
    ) -> None:
        super().__init__(dataset, from_key, partitions)
        self._replayable = False  # It only looks.
        # Without the code of the source nobody knows that here, so it waits.
        producer = dataset._producer
        self._is_final = producer is not None and not producer.traits.has_history
        self._interval = interval
        self._holds: dict[str, str] = {}

    async def begin(self) -> None:
        self._start(await self._dataset._snapshot(pins=False), is_first=True)

    def _start(self, snapshot: _core.Snapshot | None, is_first: bool = False) -> None:
        if snapshot is None:
            return
        for partition in self._choose(self._dataset._partitions(snapshot)):
            if partition in self._reached:
                continue
            key = events.BEFORE_ALL if self.from_key is None else self.from_key - 1
            if self.from_key is None and is_first:
                covered = _last_covered(snapshot, partition)
                key = events.BEFORE_ALL if covered is None else covered
            self._begin_at(partition, key, snapshot.version)

    async def events(self) -> AsyncIterator[Any]:
        while True:
            snapshot = await self._dataset._snapshot(pins=False)
            if snapshot is not None:
                self._start(snapshot)
                async for event in self._find_revisions(snapshot):
                    yield event
                targets = {}
                for partition, reached in self._reached.items():
                    start = reached + 1
                    if self.from_key is None and reached == events.BEFORE_ALL:
                        start = _first_covered(snapshot, partition)
                    through = _covered_from(snapshot, start, partition)
                    if through is None and start is not None and self._is_final:
                        # Nobody can fill these keys any more: a live source without a
                        # history is published in the order of its keys.
                        through = _covered_after(snapshot, start, partition)
                    if through is not None and through > reached:
                        if reached == events.BEFORE_ALL:
                            self._first[partition] = start
                        self._reached[partition] = start - 1
                        targets[partition] = through
                async for event in self._catch_up(targets):
                    yield event
                holds = {}
                for partition, reached in self._reached.items():
                    hold = snapshot.facts.get(SPLICE_PENDING + partition)
                    if hold is not None:
                        holds[partition] = hold
                        if self._holds.get(partition) != hold:
                            yield events.SplicePending(partition, reached)
                self._holds = holds
            await asyncio.sleep(self._interval)


@dataclass
class _Queue:
    """The live records of a partition that wait for earlier ones."""

    #: Everything up to here was given.
    through: int
    rows: list[events.Rows] = field(default_factory=list)
    #: The last key of those for which there was no room. They come from the
    #: storage when they are published.
    dropped: int | None = None
    watermark: events.Watermark | None = None
    #: The last key that a watermark has told.
    told: int = events.BEFORE_ALL

    @property
    def size(self) -> int:
        return sum(rows.batch.nbytes for rows in self.rows)


class _Ordering:
    """Gives live records only when no shard can add earlier ones."""

    def __init__(self, dataset: VirtualDataset, follower: _Follower) -> None:
        self._dataset = dataset
        self._follower = follower
        self._ranks: dict[str | None, int] = {None: -1}  # From the storage.
        # Without its code a dataset is only followed in the storage.
        shards = () if dataset._producer is None else dataset._producer.live_shards()
        self._ranks |= {name: i for i, name in enumerate(sorted(shards))}
        start = events.BEFORE_ALL if follower.from_key is None else follower.from_key - 1
        self._queues: defaultdict[str, _Queue] = defaultdict(lambda: _Queue(start))

    async def events(self, source: AsyncIterator[Any]) -> AsyncIterator[Any]:
        async with closing(source) as given:
            async for event in given:
                if isinstance(event, events.Ended):
                    # The others go on, so what they hold back stays held.
                    for partition in event.partitions:
                        async for ready in self._finish(partition):
                            yield ready
                    yield event
                elif isinstance(event, events.Rows):
                    queue = self._queues[event.partition]
                    if event.shard is None and not queue.rows and queue.dropped is None:
                        yield event
                    else:
                        queue.rows.append(event)
                        self._make_room()
                elif isinstance(event, events.Reached):
                    async for ready in self._reach(event):
                        yield ready
                elif isinstance(event, events.Watermark):
                    queue = self._queues[event.partition]
                    queue.watermark = event
                    if queue.dropped is None:
                        for ready in self._release(event.partition, event.through_key):
                            yield ready
                        for mark in self._tell(event):
                            yield mark
                else:
                    yield event

    @property
    def waiting_bytes(self) -> int:
        return sum(queue.size for queue in self._queues.values())

    def _make_room(self) -> None:
        """Leaves the longest queue to the storage when all together get too long."""
        limit, follower = self._follower.limit, self._follower
        while limit is not None and self.waiting_bytes > limit:
            partition = max(self._queues, key=lambda name: self._queues[name].size)
            queue = self._queues[partition]
            if not follower.replay or follower.from_key is None:
                raise events.SubscriberOverflowError(
                    f"the records of the partition '{partition}' of '{self._dataset.id}' wait for "
                    f"a shard that is behind, and more than {limit} bytes of them do not fit: "
                    "subscribe with a from_key and replay to have them read from the storage"
                )
            keys = [int(rows.batch.column(0).to_numpy().max()) for rows in queue.rows]
            queue.dropped = max(keys if queue.dropped is None else [*keys, queue.dropped])
            queue.rows = []

    async def _reach(self, event: events.Reached) -> AsyncIterator[Any]:
        """The storage has the records up to a key."""
        partition, queue = event.partition, self._queues[event.partition]
        if queue.dropped is None:
            if all(_beyond(rows.batch, event.through_key) is rows.batch for rows in queue.rows):
                queue.through = max(queue.through, event.through_key)
            return
        async for ready in self._read(partition, event.through_key):
            yield ready
        if event.through_key < queue.dropped:
            for mark in self._tell(events.Watermark(partition, event.through_key)):
                yield mark
            return
        queue.dropped = None
        if queue.watermark is not None:
            for ready in self._release(partition, queue.watermark.through_key):
                yield ready
            for mark in self._tell(queue.watermark):
                yield mark

    def _tell(self, mark: events.Watermark) -> list[events.Watermark]:
        """A watermark, unless a higher one was told. The storage can get to keys that
        were complete and given long before."""
        queue = self._queues[mark.partition]
        if mark.through_key < queue.told:
            return []
        queue.told = mark.through_key
        return [mark]

    async def _read(self, partition: str, through_key: int) -> AsyncIterator[events.Rows]:
        """What was published after the last given key, instead of what waits."""
        queue = self._queues[partition]
        snapshot = await self._dataset._snapshot()
        for interval in snapshot.coverage(partition).intervals:
            first, last = interval.as_closed()
            first, last = max(first, queue.through + 1), min(last, through_key)
            if first > last:
                continue
            found = snapshot.read_batches(first, last, [partition], reuse_downloads=True)
            async with closing(found) as scan:
                async for batch in scan:
                    if batch.rows.num_rows:
                        yield events.Rows(partition, batch.rows)
        queue.through = max(queue.through, through_key)
        rest = [replace(rows, batch=_beyond(rows.batch, through_key)) for rows in queue.rows]
        queue.rows = [rows for rows in rest if rows.batch.num_rows]

    async def _finish(self, partition: str) -> AsyncIterator[Any]:
        """The source of the partition has ended, and nothing awaits publication.
        Declared gaps may remain."""
        queue = self._queues[partition]
        if queue.dropped is not None:
            async for ready in self._read(partition, queue.dropped):
                yield ready
            queue.dropped = None
        for ready in self._release(partition, 2**63 - 1):
            yield ready

    def _release(self, partition: str, through_key: int) -> list[events.Rows]:
        """The rows that wait, up to a key, by key, shard and arrival."""
        import numpy as np
        import pyarrow as pa

        queue = self._queues[partition]
        queue.through = max(queue.through, through_key)
        waiting = sorted(queue.rows, key=lambda rows: self._ranks[rows.shard])
        ready = [_through(rows.batch, through_key) for rows in waiting]
        rest = [replace(rows, batch=_beyond(rows.batch, through_key)) for rows in queue.rows]
        queue.rows = [rows for rows in rest if rows.batch.num_rows]
        ready = [batch for batch in ready if batch.num_rows]
        if not ready:
            return []
        [batch] = pa.Table.from_batches(ready).combine_chunks().to_batches()
        order = np.argsort(batch.column(0).to_numpy(), kind="stable")
        return [events.Rows(partition, batch.take(pa.array(order)))]


def _through(batch: pa.RecordBatch, key: int | None) -> pa.RecordBatch:
    import pyarrow as pa

    if key is None:
        return batch
    chosen = batch.column(0).to_numpy() <= key
    return batch if chosen.all() else batch.filter(pa.array(chosen))


def _beyond(batch: pa.RecordBatch, key: int) -> pa.RecordBatch:
    import pyarrow as pa

    chosen = batch.column(0).to_numpy() > key
    return batch if chosen.all() else batch.filter(pa.array(chosen))


def _uncovered(
    snapshot: _core.Snapshot | None, from_key: int, to_key: int, partition: str
) -> list[tuple[int, int]]:
    if snapshot is None:
        return [(from_key, to_key)]
    return [gap.as_closed() for gap in snapshot.find_gaps(from_key, to_key, [partition])]


def _covered_from(
    snapshot: _core.Snapshot | None, key: int | None, partition: str
) -> int | None:
    """The last key that is published without a gap from ``key`` on."""
    if snapshot is None or key is None:
        return None
    for interval in snapshot.coverage(partition).intervals:
        first, last = interval.as_closed()
        if first <= key <= last:
            return last
    return None


def _covered_after(snapshot: _core.Snapshot, key: int, partition: str) -> int | None:
    """The last key of the first published interval behind ``key``."""
    for interval in snapshot.coverage(partition).intervals:
        first, last = interval.as_closed()
        if first > key:
            return last
    return None


def _first_covered(snapshot: _core.Snapshot, partition: str) -> int | None:
    return min((i.as_closed()[0] for i in snapshot.coverage(partition).intervals), default=None)


def _last_covered(snapshot: _core.Snapshot, partition: str) -> int | None:
    return max((i.as_closed()[1] for i in snapshot.coverage(partition).intervals), default=None)


def check_live(dataset: VirtualDataset, backend: Any) -> LiveBackend:
    """The backend, if it can keep the live records of the dataset."""
    producer = dataset._producer
    if producer is None:
        raise UnsupportedOperationError(
            f"this process has no code for the live input of '{dataset.id}': follow what "
            "others publish with poll_interval"
        )
    if not producer.traits.has_live:
        raise UnsupportedOperationError(
            f"the source of the dataset '{dataset.id}' has no live input"
        )
    if getattr(backend, "live", None) is None:
        raise UnsupportedOperationError(
            f"the backend does not keep live records of '{dataset.id}': give it a LiveConfig"
        )
    return backend
