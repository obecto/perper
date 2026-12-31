"""Reading of one or several running enumerations up to a common key."""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterable, AsyncIterator, Mapping
from typing import Any, Generic, TypeVar

from perper._aio import finish_all
from perper.errors import PerperError
from perper.stream.base import VirtualStream

T = TypeVar("T")

_NONE = object()


class StreamClient(Generic[T]):
    """Takes the records of one enumeration step by step.

    Records are taken only when asked for, so a slow consumer slows the source
    down and nothing piles up.
    """

    def __init__(self, records: AsyncIterable[tuple[int, T]]) -> None:
        self._records = aiter(records)
        self._pending: Any = _NONE
        self._ended = False
        self._failure: BaseException | None = None

    async def consume_to(self, to_key: int) -> AsyncIterator[tuple[int, T]]:
        """The records not taken yet with ``key <= to_key``.

        The first record after ``to_key`` is kept for the next call.
        """
        while True:
            if self._pending is _NONE and not await self._advance():
                return
            if self._pending[0] > to_key:
                return
            record, self._pending = self._pending, _NONE
            yield record

    async def _advance(self) -> bool:
        if self._failure is not None:
            # An interrupted source looks as if it had ended.
            raise PerperError("the enumeration was interrupted") from self._failure
        if self._ended:
            return False
        try:
            self._pending = await anext(self._records)
        except StopAsyncIteration:
            self._ended = True
        except BaseException as failure:
            self._failure = failure
            raise
        return not self._ended

    async def close(self) -> None:
        """Ends the enumeration."""
        self._ended = True
        self._pending = _NONE
        close = getattr(self._records, "aclose", None)
        if close is not None:
            await close()

    async def __aenter__(self) -> StreamClient[T]:
        return self

    async def __aexit__(self, *_: object) -> None:
        await self.close()


class StreamCombiner(Generic[T]):
    """Moves several named enumerations forward together."""

    def __init__(self, clients: Mapping[str, StreamClient[T]]) -> None:
        self._clients = dict(clients)
        self._combined: dict[str, T] = {}

    @classmethod
    def from_streams(
        cls, from_key: int, to_key: int, streams: Mapping[str, VirtualStream[int, T]]
    ) -> StreamCombiner[T]:
        """Reads the same range of every stream."""
        return cls(
            {
                name: StreamClient(stream.enumerate_range(from_key, to_key))
                for name, stream in streams.items()
            }
        )

    @property
    def combined_item(self) -> dict[str, T]:
        """The last value of every input that has had one, also of those that
        did not move in the last step."""
        return dict(self._combined)

    def reset_combined_item(self) -> None:
        """Forgets the values so far."""
        self._combined = {}

    def is_ready(self) -> bool:
        """Whether every input has had a value."""
        return self._combined.keys() == self._clients.keys()

    async def consume_to_and_get_last(self, to_key: int) -> dict[str, T]:
        """Moves every input to ``to_key`` and returns the last value of those
        that had new records.

        The first input that fails or is cancelled ends the step, also while
        others wait for records. Those are interrupted and cannot be read further.
        """
        moved: dict[str, T] = {}

        async def move(name: str, client: StreamClient[T]) -> None:
            async for _, value in client.consume_to(to_key):
                moved[name] = value

        tasks = [asyncio.ensure_future(move(*item)) for item in self._clients.items()]
        try:
            await finish_all(*tasks)
        finally:
            self._combined.update(moved)
        return {name: moved[name] for name in self._clients if name in moved}

    async def close(self) -> None:
        """Ends all enumerations."""
        await asyncio.gather(*(client.close() for client in self._clients.values()))

    async def __aenter__(self) -> StreamCombiner[T]:
        return self

    async def __aexit__(self, *_: object) -> None:
        await self.close()
