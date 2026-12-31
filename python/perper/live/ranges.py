"""Many ranges of keys in little memory."""

from __future__ import annotations

from array import array
from bisect import bisect_left, bisect_right
from collections.abc import Iterator

#: What each range takes: its first and its last key.
RANGE_BYTES = 16


class Ranges:
    """Ranges that neither meet nor follow each other, in the order of their keys."""

    def __init__(self) -> None:
        self._lows = array("q")
        self._highs = array("q")

    def __len__(self) -> int:
        return len(self._lows)

    def __iter__(self) -> Iterator[tuple[int, int]]:
        return zip(self._lows, self._highs, strict=True)

    def add(self, low: int, high: int) -> None:
        """Adds keys. Ranges that they meet or join become one with them."""
        begin = bisect_left(self._highs, low - 1)
        end = bisect_right(self._lows, high + 1)
        if begin < end:
            low, high = min(low, self._lows[begin]), max(high, self._highs[end - 1])
        # Both first, so that a key that is none changes nothing.
        lows, highs = array("q", [low]), array("q", [high])
        self._lows[begin:end], self._highs[begin:end] = lows, highs

    def beyond(self, low: int, high: int) -> Iterator[tuple[int, int]]:
        """The parts of a range that are in none of these."""
        for index in range(bisect_left(self._highs, low), len(self)):
            if self._lows[index] > high:
                break
            if low < self._lows[index]:
                yield low, self._lows[index] - 1
            low = self._highs[index] + 1
        if low <= high:
            yield low, high

    def keep_last(self) -> None:
        """Forgets all but the last range."""
        del self._lows[:-1], self._highs[:-1]
