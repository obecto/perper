"""The sum of the last three measurements, computed by the Rust operator."""

from __future__ import annotations

import asyncio
import copy
from typing import TYPE_CHECKING, Any

from perper import _core, _frames
from perper._aio import closing
from perper.errors import ConfigurationError
from perper._frames import int_key
from perper.stream.base import IntKeyVirtualStream, VirtualStream, apply_offsets

if TYPE_CHECKING:
    import pyarrow as pa


class RollingSum3Stream(IntKeyVirtualStream[int | None], _forwards_token=True):
    """For every measurement the sum of it and the two before it.

    The first two measurements of the history have no sum, so their value is
    ``None``. ``start_key`` states where the history of the source begins. A
    request that starts later first reads the two measurements before it, so a
    key has the same result in every request.

    The measurements are int64 values in the column ``column``. A batch runs in
    Rust without holding up other Python threads.
    """

    def __init__(
        self,
        source: VirtualStream[int, Any],
        *,
        start_key: int,
        column: str = _frames.VALUE,
        namespace: str = "default",
        input_id: _core.LogicalStreamId | None = None,
    ) -> None:
        if not isinstance(source, VirtualStream):
            raise TypeError(f"expected a VirtualStream, got {type(source).__name__}")
        # A shift belongs to the whole request. Below it the operator reads its
        # own past with the true keys.
        self._offsets, self.source = source._lift_offsets()
        self.start_key = int_key(start_key)
        self.batch_rows = source.batch_rows
        self._column = column
        self._namespace = namespace
        self._input_id = input_id or _core.LogicalStreamSpec(namespace, "input").logical_stream_id()

    @property
    def schema(self) -> pa.Schema:
        import pyarrow as pa

        return pa.schema([_frames.key_field(), pa.field(_frames.VALUE, pa.int64())])

    def _lift_offsets(self):
        if not self._offsets:
            return [], self
        bare = copy.copy(self)
        bare._offsets = []
        return self._offsets, bare

    def _new_operator(self) -> _core.RollingSum3:
        return _core.RollingSum3(self._namespace, self._input_id)

    def _columns(self, frame: Any) -> tuple[pa.Array, pa.Array]:
        import pyarrow as pa

        _frames.check_frame(frame)
        if self._column not in frame.columns:
            raise ConfigurationError(
                f"the rolling sum needs the column '{self._column}'; the source has "
                f"{list(frame.columns)}"
            )
        keys = _frames.to_arrow(frame[_frames.KEY], pa.int64())
        return keys, _frames.to_arrow(frame[self._column], pa.int64())

    async def _prepare(self, from_key: int, token: Any) -> _core.RollingSum3:
        """An operator that has seen the measurements just before the key."""
        operator = self._new_operator()
        width = operator.LOOKBACK
        while from_key > self.start_key:
            start = max(self.start_key, from_key - width)
            before: list[tuple[int, int]] = []
            frames = self.source.enumerate_range_batched(start, from_key - 1, token)
            async with closing(frames) as frames:
                async for frame in frames:
                    keys, values = self._columns(frame)
                    tail = slice(-operator.LOOKBACK, None)
                    before += zip(keys[tail].to_pylist(), values[tail].to_pylist(), strict=True)
                    before = before[tail]
            if len(before) == operator.LOOKBACK or start == self.start_key:
                for key, value in before:
                    operator.step(key, value)
                break
            width *= 4
        return operator

    async def enumerate_range_batched(self, from_key, to_key, cancellation_token=None):
        import pandas as pd

        shifted = apply_offsets(self._offsets, from_key, to_key)
        if shifted is None:
            return
        from_key, to_key = shifted
        operator = await self._prepare(from_key, cancellation_token)
        frames = self.source.enumerate_range_batched(from_key, to_key, cancellation_token)
        async with closing(frames) as frames:
            async for frame in frames:
                keys, values = self._columns(frame)
                sums = await asyncio.to_thread(operator.process_batch, keys, values)
                yield pd.DataFrame(
                    {
                        _frames.KEY: pd.arrays.ArrowExtensionArray(keys),
                        _frames.VALUE: pd.arrays.ArrowExtensionArray(sums),
                    }
                )

    async def _follow(self, operator, records):
        async with closing(records) as records:
            async for key, value in records:
                measurement = value if self._column == _frames.VALUE else value[self._column]
                yield key, operator.step(key, measurement)

    async def enumerate_from(self, key, cancellation_token=None):
        key = int_key(key) + sum(offset.start_delta for offset in self._offsets)
        operator = await self._prepare(key, cancellation_token)
        records = self.source.enumerate_from(key, cancellation_token)
        async with closing(self._follow(operator, records)) as sums:
            async for item in sums:
                yield item

    def enumerate_live(self, cancellation_token=None):
        records = self.source.enumerate_live(cancellation_token)
        return self._follow(self._new_operator(), records)
