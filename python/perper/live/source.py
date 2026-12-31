"""What a live source is told and what it may report."""

from __future__ import annotations

import asyncio
from collections import deque
from collections.abc import Callable
from typing import Any

from perper import _frames
from perper._frames import int_key
from perper.dataset.worker import LiveShard, WorkerContext
from perper.errors import InvalidRangeError
from perper.live import events
from perper.live.clock import ShardClock


class LiveContext(WorkerContext):
    """The context of one connection of a shard."""

    def __init__(
        self,
        name: str,
        shard: LiveShard,
        clock: ShardClock,
        tell: Callable[[str, Any], None],
        stop: asyncio.Event,
    ) -> None:
        super().__init__(
            from_key=None,
            to_key=None,
            partition=shard.partitions[0],
            cancellation_event=stop,
            prove=lambda through_key, position: tell("close", (through_key, position)),
        )
        #: The name of the shard, its partitions and what it carries.
        self.shard = name
        self.partitions = shard.partitions
        self.symbols = shard.symbols
        self._clock = clock
        self._tell = tell
        self._uses_clock = False
        # The keys that were given out and have not come back with a record.
        self._open_keys: deque[int] = deque()

    def receive_key(self, utc_ns: int | None = None, monotonic_ns: int | None = None) -> int:
        """The key of a record that arrives now: the UTC time in nanoseconds,
        but never below an earlier key of this shard.

        Call it once for each record, in the order of their arrival, and store
        the time itself in a column if it is needed.
        """
        key = self._read(utc_ns, monotonic_ns)
        self._open_keys.append(key)
        return key

    def tick(self, utc_ns: int | None = None, monotonic_ns: int | None = None) -> None:
        """States that the connection works and has nothing at this moment.

        It completes the earlier keys of a quiet shard, which would otherwise
        hold back the partitions it shares with others.
        """
        self._read(utc_ns, monotonic_ns)
        closed = self._closed()
        if closed is not None:
            self._tell("close", (closed, None))

    def report_reconnect(self, *, lossless: bool = False) -> None:
        """States that the source has connected again. Records may be missing
        from the last one before to the first one after, unless the source
        continues exactly where it was."""
        self._tell("connect", lossless)

    def report_gap(self, from_key: int, to_key: int) -> None:
        """States that records of this shard are missing in ``[from_key,
        to_key]``."""
        from_key, to_key = int_key(from_key), int_key(to_key)
        if from_key > to_key:
            raise InvalidRangeError(f"the gap [{from_key}, {to_key}] is reversed")
        self._tell("gap", (from_key, to_key))

    def _read(self, utc_ns: int | None, monotonic_ns: int | None) -> int:
        self._uses_clock = True
        key = self._clock.read(utc_ns, monotonic_ns)
        for step in self._clock.steps:
            self._tell("step", step)
        self._clock.steps.clear()
        return key

    def _closed(self) -> int | None:
        closed = self._clock.closed
        if closed is not None and self._open_keys:
            closed = min(closed, self._open_keys[0] - 1)
        # A clock at the least key completes nothing: there is no key before it.
        return None if closed == events.BEFORE_ALL else closed

    def _gave(self, item: Any) -> tuple[bool, int | None]:
        """Takes note of records. Returns whether the clock decides which keys
        are complete and not their order, and through which key they are."""
        if not self._uses_clock:
            return False, None
        count = 1 if isinstance(item, tuple) else len(item)
        first = item[0] if isinstance(item, tuple) else _frames.first_key(item)
        while self._open_keys and self._open_keys[0] < first:
            self._open_keys.popleft()  # Given out, but for nothing.
        while self._open_keys and count:
            self._open_keys.popleft()
            count -= 1
        return True, self._closed()
