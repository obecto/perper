"""Keys from the time of arrival."""

from __future__ import annotations

import time
from typing import NamedTuple


class ClockStep(NamedTuple):
    """The clock of the day moved differently from the monotonic clock."""

    utc_ns: int
    #: By how much more the clock of the day moved. Negative for a step back.
    step_ns: int


class ShardClock:
    """The running maximum of the UTC receive time of one connection.

    A key is complete when the time is known to have passed it: a later reading
    lies above every key given so far, and since the reading before it both
    clocks have moved equally far, within the tolerance. A reading that breaks
    this completes nothing.
    """

    def __init__(self, tolerance_ns: int, maximum: int | None = None) -> None:
        self._tolerance = tolerance_ns
        #: The highest key given so far.
        self.maximum = maximum
        #: Every key up to here is complete, as far as the clock can tell.
        self.closed: int | None = None
        #: The steps that nobody has taken note of yet.
        self.steps: list[ClockStep] = []
        # Without an earlier maximum there is no key that could be completed
        # too early. Otherwise the first reading has nothing to agree with.
        self._last: tuple[int, int] | None = None

    def read(self, utc_ns: int | None = None, monotonic_ns: int | None = None) -> int:
        """The key of what arrives now. The clocks are read unless given."""
        utc = time.time_ns() if utc_ns is None else utc_ns
        monotonic = time.monotonic_ns() if monotonic_ns is None else monotonic_ns
        agrees = self.maximum is None
        if self._last is not None:
            step = (utc - self._last[0]) - (monotonic - self._last[1])
            agrees = abs(step) <= self._tolerance
            if not agrees:
                self.steps.append(ClockStep(utc, step))
        self._last = (utc, monotonic)
        if self.maximum is None or utc > self.maximum:
            self.maximum = utc
            if agrees:
                self.closed = utc - 1
        return self.maximum
