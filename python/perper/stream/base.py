"""Streams and the operations that derive one stream from another."""

from __future__ import annotations

import functools
from collections.abc import AsyncIterator, Callable
from typing import TYPE_CHECKING, Any, Generic, TypeVar

from perper import _frames
from perper._aio import CancellationToken, closing, until_cancelled
from perper._core import OffsetSpec, default_split_range
from perper._frames import int_key
from perper.errors import (
    ConfigurationError,
    InvalidInputError,
    InvalidRangeError,
    UnsupportedOperationError,
)

if TYPE_CHECKING:
    import pandas as pd
    import pyarrow as pa

    from perper.dataset import VirtualStreamDataset

K = TypeVar("K")
V = TypeVar("V")
R = TypeVar("R")

_RANGE_METHODS = ("enumerate_range", "enumerate_range_batched")
_OPEN_METHODS = ("enumerate_from", "enumerate_live")


def apply_offsets(offsets: list[OffsetSpec], from_key: int, to_key: int) -> tuple[int, int] | None:
    """The range after all shifts, or ``None`` when nothing is left of it."""
    shifted: tuple[int, int] | None = (from_key, to_key)
    for offset in offsets:
        if shifted is None:
            return None
        shifted = offset.apply_offset_once(*shifted)
    return shifted


def _guard_range(method: Callable[..., Any], watches_token: bool) -> Callable[..., Any]:
    @functools.wraps(method)
    def guarded(self, from_key, to_key, cancellation_token=None):
        from_key, to_key = self._check_range(from_key, to_key)
        records = method(self, from_key, to_key, cancellation_token)
        if cancellation_token is None or not watches_token:
            return records
        return until_cancelled(records, cancellation_token)

    return guarded


def _guard_open(method: Callable[..., Any]) -> Callable[..., Any]:
    @functools.wraps(method)
    def guarded(self, *args, cancellation_token=None, **kwargs):
        # The token may also stand last among the positional arguments.
        expected = 1 if method.__name__ == "enumerate_from" else 0
        if len(args) == expected + 1:
            *args, cancellation_token = args
        records = method(self, *args, cancellation_token=cancellation_token, **kwargs)
        if cancellation_token is None:
            return records
        return until_cancelled(records, cancellation_token)

    return guarded


class VirtualStream(Generic[K, V]):
    """A description of how pairs of a key and a value are obtained.

    To write a stream, override ``enumerate_range`` or
    ``enumerate_range_batched`` as an asynchronous generator. The other one
    follows from it. The records come in the order of their keys, and equal keys
    in a stable order. Creating a stream reads nothing.

    A reversed range is refused at the call, before any work. When the
    ``cancellation_token`` is set, the enumeration ends without an error.

    The operations can be called as ``stream.map(f)`` or as
    ``VirtualStream.map(stream, f)``.
    """

    #: The number of records in a batch made from single records. It never
    #: changes a result.
    batch_rows: int = 8192

    #: The columns, as a ``pyarrow.Schema``, when they are known in advance.
    schema: pa.Schema | None = None

    def __init_subclass__(cls, *, _forwards_token: bool = False, **kwargs: Any) -> None:
        super().__init_subclass__(**kwargs)
        for name in _RANGE_METHODS:
            if name in cls.__dict__:
                guarded = _guard_range(cls.__dict__[name], not _forwards_token)
                setattr(cls, name, guarded)
        if not _forwards_token:
            for name in _OPEN_METHODS:
                if name in cls.__dict__:
                    setattr(cls, name, _guard_open(cls.__dict__[name]))

    def _check_range(self, from_key: K, to_key: K) -> tuple[K, K]:
        if from_key > to_key:
            raise InvalidRangeError(
                f"the range [{from_key!r}, {to_key!r}] is reversed: "
                "from_key must not be greater than to_key"
            )
        return from_key, to_key

    @property
    def _reads_batches(self) -> bool:
        """Whether batches are what the stream produces by itself."""
        batched = type(self).enumerate_range_batched
        return batched is not VirtualStream.enumerate_range_batched

    # Reading

    def enumerate_range(
        self,
        from_key: K,
        to_key: K,
        cancellation_token: CancellationToken | None = None,
    ) -> AsyncIterator[tuple[K, V]]:
        """The records with ``from_key <= key <= to_key``, both included."""
        if not self._reads_batches:
            raise UnsupportedOperationError(
                f"{type(self).__name__} reads no history: it overrides neither "
                "enumerate_range nor enumerate_range_batched"
            )
        return self._rows_of_batches(from_key, to_key, cancellation_token)

    async def _rows_of_batches(self, from_key, to_key, token):
        frames = self.enumerate_range_batched(from_key, to_key, token)
        async with closing(frames) as frames:
            async for frame in frames:
                for row in _frames.frame_rows(frame):
                    yield row

    def enumerate_range_batched(
        self,
        from_key: K,
        to_key: K,
        cancellation_token: CancellationToken | None = None,
    ) -> AsyncIterator[pd.DataFrame]:
        """The same records as data frames with an explicit column ``key``.

        Where a batch ends has no meaning, and neither has the index.
        """
        rows = self.enumerate_range(from_key, to_key, cancellation_token)
        return _batches(rows, self.batch_rows)

    def enumerate_from(
        self, key: K, cancellation_token: CancellationToken | None = None
    ) -> AsyncIterator[tuple[K, V]]:
        """The history from ``key`` on, and then the new records."""
        raise UnsupportedOperationError(
            f"{type(self).__name__} cannot continue from its history to live records"
        )

    def enumerate_live(
        self, cancellation_token: CancellationToken | None = None
    ) -> AsyncIterator[tuple[K, V]]:
        """The records that appear after the subscription."""
        raise UnsupportedOperationError(f"{type(self).__name__} has no live records")

    def split_range(self, from_key: K, to_key: K) -> list[tuple[K, K]]:
        """How a missing range is divided into independent parts.

        The parts include their ends, are ordered and leave no key out. By
        default a range is never divided. Only the filling of a dataset asks.
        """
        return [(from_key, to_key)]

    def _lift_offsets(self) -> tuple[list[OffsetSpec], VirtualStream[K, V]]:
        """The shifts that apply to a request, in their order, and the stream
        without them.

        A shift applies once to a whole request. So whoever divides a request
        has to shift it first and then read the parts from the bare stream.
        """
        return [], self

    # Deriving

    def map(
        self, function: Callable[[K, V], R], *, schema: pa.Schema | None = None
    ) -> VirtualStream[K, R]:
        """A stream with ``function(key, value)`` as the value of each record."""
        return MapStream(self, function, schema)

    def map_batches(
        self,
        function: Callable[[pd.DataFrame], pd.DataFrame],
        *,
        schema: pa.Schema | None = None,
    ) -> VirtualStream[K, Any]:
        """A stream computed a whole batch at a time.

        The function gets a frame with the column ``key`` and returns a frame
        with the same keys in the same order. It must not depend on where a
        batch ends.
        """
        return MapBatchesStream(self, function, schema)

    def reduce(self, condition: Callable[[V], bool]) -> VirtualStream[K, V]:
        """A stream with only the values that satisfy ``condition``."""
        return ReduceStream(self, condition)

    def offset(self, start_delta: int, end_delta: int) -> VirtualStream[K, V]:
        """A stream that answers ``[a, b]`` with the records of
        ``[a + start_delta, b + end_delta]``, under their own keys.

        The shift applies once to the request, before it is divided. When
        nothing is left of the range, the answer is empty.
        """
        return OffsetStream(self, start_delta, end_delta)

    def in_actor(self, **options: Any) -> VirtualStream[K, V]:
        """A stream that runs in a Ray actor. This stores nothing."""
        from perper.backend import current_backend

        return current_backend().actor_stream(self, **options)

    def to_dataset(self, dataset_id: str, **options: Any) -> VirtualStreamDataset:
        """A durable dataset that this stream fills.

        ``dataset_id`` with the ``version`` and the ``params`` among the options
        identifies the result. A changed computation needs another version. See
        :class:`perper.dataset.VirtualStreamDataset` for all options.
        """
        from perper.dataset import VirtualStreamDataset

        return VirtualStreamDataset(self, dataset_id, **options)

    def cache(self, dataset_id: str, **options: Any) -> VirtualStream[K, V]:
        """This stream, with its results stored and read back when asked again.

        The first read initializes the dataset.
        """
        return self.to_dataset(dataset_id, **options).to_stream()


for _name in _RANGE_METHODS:
    setattr(VirtualStream, _name, _guard_range(VirtualStream.__dict__[_name], False))


async def _batches(rows: Any, size: int) -> AsyncIterator[pd.DataFrame]:
    if size < 1:
        raise ConfigurationError("batch_rows must be positive")
    pending: list[tuple[Any, Any]] = []
    async with closing(rows) as rows:
        async for row in rows:
            pending.append(row)
            if len(pending) >= size:
                yield _frames.rows_to_frame(pending)
                pending = []
    if pending:
        yield _frames.rows_to_frame(pending)


class IntKeyVirtualStream(VirtualStream[int, V]):
    """A stream whose keys are integers. Every durable dataset has such keys."""

    def _check_range(self, from_key: int, to_key: int) -> tuple[int, int]:
        return super()._check_range(int_key(from_key), int_key(to_key))

    def split_range(self, from_key: int, to_key: int) -> list[tuple[int, int]]:
        return default_split_range(from_key, to_key)


class _DerivedStream(VirtualStream[K, V], _forwards_token=True):
    """A stream over one source."""

    def __init__(self, source: VirtualStream[Any, Any]) -> None:
        if not isinstance(source, VirtualStream):
            raise TypeError(f"expected a VirtualStream, got {type(source).__name__}")
        self.source = source
        self.batch_rows = source.batch_rows

    def _over(self, source: VirtualStream[Any, Any]) -> VirtualStream[K, V]:
        """The same operation over another source."""
        raise NotImplementedError

    def _check_range(self, from_key: K, to_key: K) -> tuple[K, K]:
        return self.source._check_range(from_key, to_key)

    def _lift_offsets(self) -> tuple[list[OffsetSpec], VirtualStream[K, V]]:
        offsets, source = self.source._lift_offsets()
        return (offsets, self._over(source)) if offsets else ([], self)


class MapStream(_DerivedStream[K, V], _forwards_token=True):
    """See :meth:`VirtualStream.map`."""

    def __init__(self, source, function, schema=None) -> None:
        super().__init__(source)
        self._function = function
        self.schema = schema

    def _over(self, source):
        return MapStream(source, self._function, self.schema)

    async def _map(self, records):
        async with closing(records) as records:
            async for key, value in records:
                yield key, self._function(key, value)

    def enumerate_range(self, from_key, to_key, cancellation_token=None):
        records = self.source.enumerate_range(from_key, to_key, cancellation_token)
        return self._map(records)

    def enumerate_from(self, key, cancellation_token=None):
        return self._map(self.source.enumerate_from(key, cancellation_token))

    def enumerate_live(self, cancellation_token=None):
        return self._map(self.source.enumerate_live(cancellation_token))


class ReduceStream(_DerivedStream[K, V], _forwards_token=True):
    """See :meth:`VirtualStream.reduce`."""

    def __init__(self, source, condition) -> None:
        super().__init__(source)
        self._condition = condition
        self.schema = source.schema

    def _over(self, source):
        return ReduceStream(source, self._condition)

    @property
    def _reads_batches(self):
        return self.source._reads_batches

    async def _filter(self, records):
        async with closing(records) as records:
            async for key, value in records:
                if self._condition(value):
                    yield key, value

    def enumerate_range(self, from_key, to_key, cancellation_token=None):
        records = self.source.enumerate_range(from_key, to_key, cancellation_token)
        return self._filter(records)

    async def enumerate_range_batched(self, from_key, to_key, cancellation_token=None):
        frames = self.source.enumerate_range_batched(from_key, to_key, cancellation_token)
        async with closing(frames) as frames:
            async for frame in frames:
                rows = _frames.frame_rows(frame)
                kept = [bool(self._condition(value)) for _, value in rows]
                if any(kept):
                    yield frame[kept].reset_index(drop=True)

    def enumerate_from(self, key, cancellation_token=None):
        return self._filter(self.source.enumerate_from(key, cancellation_token))

    def enumerate_live(self, cancellation_token=None):
        return self._filter(self.source.enumerate_live(cancellation_token))


class OffsetStream(_DerivedStream[K, V], _forwards_token=True):
    """See :meth:`VirtualStream.offset`."""

    def __init__(self, source, start_delta: int, end_delta: int) -> None:
        super().__init__(source)
        self._offset = OffsetSpec(int_key(start_delta), int_key(end_delta))
        self.schema = source.schema

    @property
    def _reads_batches(self):
        return self.source._reads_batches

    def split_range(self, from_key, to_key):
        # The keys are those of the source, so its rule fits.
        return self.source.split_range(from_key, to_key)

    def _lift_offsets(self):
        offsets, source = self.source._lift_offsets()
        return [self._offset, *offsets], source

    def enumerate_range(self, from_key, to_key, cancellation_token=None):
        shifted = self._offset.apply_offset_once(from_key, to_key)
        if shifted is None:
            return nothing()
        return self.source.enumerate_range(*shifted, cancellation_token)

    def enumerate_range_batched(self, from_key, to_key, cancellation_token=None):
        shifted = self._offset.apply_offset_once(from_key, to_key)
        if shifted is None:
            return nothing()
        return self.source.enumerate_range_batched(*shifted, cancellation_token)

    def enumerate_from(self, key, cancellation_token=None):
        start = int_key(key) + self._offset.start_delta
        return self.source.enumerate_from(start, cancellation_token)

    def enumerate_live(self, cancellation_token=None):
        return self.source.enumerate_live(cancellation_token)


async def nothing() -> AsyncIterator[Any]:
    return
    yield


def _typed(keys: pd.Series) -> list[tuple[type, Any]]:
    # Python counts 1, 1.0 and True as equal.
    return [(type(key), key) for key in keys.tolist()]


def _difference(expected: list[Any], returned: list[Any]) -> str:
    for one, other in zip(expected, returned, strict=False):
        if one != other:
            return f"it got {one[1]!r} and returned {other[1]!r}"
    return f"it got {len(expected)} rows and returned {len(returned)}"


class MapBatchesStream(_DerivedStream[K, V], _forwards_token=True):
    """See :meth:`VirtualStream.map_batches`."""

    def __init__(self, source, function, schema=None) -> None:
        super().__init__(source)
        self._function = function
        self.schema = schema

    def _over(self, source):
        return MapBatchesStream(source, self._function, self.schema)

    def _apply(self, frame: pd.DataFrame) -> pd.DataFrame:
        keys = frame[_frames.KEY].copy()
        result = _frames.check_frame(self._function(frame.copy(deep=False)))
        expected, returned = _typed(keys), _typed(result[_frames.KEY])
        if returned != expected:
            raise InvalidInputError(
                "the function of map_batches must return the same keys, of the same type "
                "and in the same order: " + _difference(expected, returned)
            )
        result = result.reset_index(drop=True)
        result[_frames.KEY] = keys.array
        return result

    async def _apply_to_rows(self, records):
        # Live records are not held back to fill a batch.
        async with closing(records) as records:
            async for record in records:
                frame = self._apply(_frames.rows_to_frame([record]))
                yield _frames.frame_rows(frame)[0]

    async def enumerate_range_batched(self, from_key, to_key, cancellation_token=None):
        frames = self.source.enumerate_range_batched(from_key, to_key, cancellation_token)
        async with closing(frames) as frames:
            async for frame in frames:
                yield self._apply(frame)

    def enumerate_from(self, key, cancellation_token=None):
        return self._apply_to_rows(self.source.enumerate_from(key, cancellation_token))

    def enumerate_live(self, cancellation_token=None):
        return self._apply_to_rows(self.source.enumerate_live(cancellation_token))
