"""Where one capture of a source can take over from another one.

Both captures have received the same messages, each at its own times and perhaps
in a slightly different order. A cut is a place in each list such that nothing
is lost or doubled when the first list ends and the second one goes on there.
No receive time is compared: only what the messages say, and how often.
"""

from __future__ import annotations

import hashlib
import secrets
from collections import Counter, defaultdict
from collections.abc import Sequence
from dataclasses import dataclass

from perper.errors import PerperError

_MODULUS = 1 << 128


class SpliceRefused(PerperError):
    """No cut can be proven in this window. A later one may do."""


class SpliceConflict(SpliceRefused):
    """The captures contradict each other about one message."""


@dataclass(frozen=True)
class Cut:
    """The last row of each capture before the change, as an index."""

    outgoing: int
    incoming: int
    #: The first and the last matched row, as indices of both lists.
    first: tuple[int, int]
    last: tuple[int, int]
    #: How many rows of the captures were matched with each other.
    matched: int
    #: How many of them the captures have in a different order.
    swaps: int
    #: The hashes of the matched rows of both captures.
    digests: tuple[str, str]


def find_cuts(
    outgoing: Sequence[bytes],
    incoming: Sequence[bytes],
    *,
    min_rows: int,
    after: int = -1,
    claimed: tuple[int, int] | None = None,
    is_final: bool = True,
) -> list[Cut]:
    """All proven cuts, the earliest first. The rows are given by fingerprints
    of what they say. ``after`` is the last outgoing row that was published
    already, and no cut lies before it.

    The window begins and ends with a row that occurs exactly once on each side.
    Every row of the window must occur equally often on both sides: in it, before
    it and after it.

    A cut drops what the outgoing capture has after it and what the incoming one
    has before it. The rows after the window are checked here: none of those that
    are dropped may be missing on the other side, none that came before the window
    may come again, and a capture that lacks a row in keys that it calls complete
    proves nothing. ``claimed`` is how many outgoing and incoming rows lie in the
    keys that the other capture calls complete, all by default. For the rows
    before the window see :func:`lacking`. Without ``is_final`` nothing is dropped
    yet, and it is enough that the captures match somewhere.
    """
    first, last = _anchors(outgoing, incoming)
    matched = last[0] - first[0] + 1
    if matched < min_rows:
        raise SpliceRefused(f"only {matched} matched rows, and {min_rows} are needed")
    _refuse_other_alignment(outgoing, incoming, first[1] - first[0], min_rows)

    ours = outgoing[first[0] : last[0] + 1]
    theirs = incoming[first[1] : last[1] + 1]
    _refuse_straddling(outgoing, incoming, first, last)
    swaps = _swaps(ours, theirs)
    digests = _digest(ours), _digest(theirs)
    cuts = []
    # How much more often a row came on one side so far. Empty in a balance.
    difference: Counter[bytes] = Counter()
    for index, (our, their) in enumerate(zip(ours[:-1], theirs[:-1], strict=True)):
        for name, step in ((our, 1), (their, -1)):
            difference[name] += step
            if not difference[name]:
                del difference[name]
        at = first[0] + index, first[1] + index
        if not difference and at[0] >= after:
            cuts.append(Cut(*at, first, last, matched, swaps, digests))
    if not cuts:
        raise SpliceRefused("both captures agree, but not at any place after the hold")
    if is_final:
        ends = claimed or (len(outgoing), len(incoming))
        late = outgoing[last[0] + 1 :], incoming[last[1] + 1 :]
        early = lacking(outgoing[: first[0]], incoming[: first[1]])
        if again := (early & lacking(late[1], late[0])).total():
            raise SpliceRefused(
                f"the incoming capture has {again} rows after the matched ones "
                "that the outgoing one has before them"
            )
        for name, rows, others in (
            ("incoming", outgoing[last[0] + 1 : ends[0]], late[1]),
            ("outgoing", incoming[last[1] + 1 : ends[1]], late[0]),
        ):
            if missing := lacking(rows, others).total():
                raise SpliceRefused(
                    f"the {name} capture lacks {missing} rows after the matched ones, "
                    "in keys that it calls complete"
                )
    return cuts


def lacking(rows: Sequence[bytes], others: Sequence[bytes], begin: int = 0) -> Counter[bytes]:
    """The rows that the other capture lacks, each as often as it is missing. The
    first ``begin`` ones may be missing: they are older than what the other
    capture calls complete."""
    return (Counter(rows) - Counter(others)) & Counter(rows[begin:])


def _anchors(
    outgoing: Sequence[bytes], incoming: Sequence[bytes]
) -> tuple[tuple[int, int], tuple[int, int]]:
    """The widest window that begins and ends with a unique row and has the same
    rows on both sides."""
    ours, theirs = Counter(outgoing), Counter(incoming)
    places = {name: index for index, name in enumerate(incoming) if theirs[name] == 1}
    unique = [
        (i, places[name])
        for i, name in enumerate(outgoing)
        if ours[name] == 1 and name in places
    ]
    if len(unique) < 2:
        raise SpliceRefused("there are no two rows that occur exactly once in both captures")
    # The sum of a random number for every row before a place tells whether two
    # places enclose the same rows, however often each of them occurs.
    weights: defaultdict[bytes, int] = defaultdict(lambda: secrets.randbits(128))
    before = [_sums(rows, weights) for rows in (outgoing, incoming)]
    by_imbalance: dict[int, list[tuple[int, int]]] = {}
    for i, j in unique:
        by_imbalance.setdefault((before[0][i] - before[1][j]) % _MODULUS, []).append((i, j))
    windows = [(places[0], places[-1]) for places in by_imbalance.values() if len(places) > 1]
    windows = [(a, b) for a, b in windows if a[1] < b[1] and b[0] - a[0] == b[1] - a[1]]
    if not windows:
        raise SpliceRefused("the captures do not have the same rows between any two unique ones")
    first, last = max(windows, key=lambda window: window[1][0] - window[0][0])
    for other in windows:
        if other[1][0] < first[0] or other[0][0] > last[0]:
            # A swap lies inside of the window. This is a row that one side lacks.
            raise SpliceRefused("one capture has rows that the other one lacks")
    return first, last


def _sums(rows: Sequence[bytes], weights: defaultdict[bytes, int]) -> list[int]:
    total, sums = 0, []
    for name in rows:
        sums.append(total)
        total = (total + weights[name]) % _MODULUS
    return sums


def _refuse_other_alignment(
    outgoing: Sequence[bytes], incoming: Sequence[bytes], shift: int, min_rows: int
) -> None:
    """A pattern that repeats itself fits at several places."""
    for other in range(min_rows - len(outgoing), len(incoming) - min_rows + 1):
        start, end = max(0, -other), min(len(outgoing), len(incoming) - other)
        if other == shift or end - start < min_rows:
            continue
        if all(outgoing[i] == incoming[i + other] for i in range(start, end)):
            raise SpliceRefused("the captures fit together in more than one way")


def _refuse_straddling(
    outgoing: Sequence[bytes],
    incoming: Sequence[bytes],
    first: tuple[int, int],
    last: tuple[int, int],
) -> None:
    """A row may lie before the window on one side and inside of it on the other.
    That stays unseen if an equal row makes up for it. But then the rows around
    the window differ in it too."""
    inside = set(outgoing[first[0] : last[0] + 1])
    for ours, theirs in (
        (outgoing[: first[0]], incoming[: first[1]]),
        (outgoing[last[0] + 1 :], incoming[last[1] + 1 :]),
    ):
        ours, theirs = Counter(ours), Counter(theirs)
        if inside & ((ours - theirs) | (theirs - ours)).keys():
            raise SpliceRefused("it is not clear which of several equal rows belong together")


def _swaps(ours: Sequence[bytes], theirs: Sequence[bytes]) -> int:
    """How many rows come after one that they precede on the other side."""
    places: dict[bytes, list[int]] = defaultdict(list)
    for index in range(len(theirs) - 1, -1, -1):
        places[theirs[index]].append(index)
    swaps, highest = 0, -1
    for name in ours:
        place = places[name].pop()  # The n-th occurrence of both.
        swaps += place < highest
        highest = max(highest, place)
    return swaps


def _digest(rows: Sequence[bytes]) -> str:
    digest = hashlib.sha256()
    for name in rows:
        digest.update(name)
    return digest.hexdigest()
