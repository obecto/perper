"""A stream that is computed in a process of its own."""

from __future__ import annotations

import asyncio
from collections import deque
from typing import TYPE_CHECKING, Any

from ray.exceptions import RayActorError

from perper._aio import closing, end_tasks
from perper.backend import use_backend
from perper.errors import ConfigurationError, PerperError
from perper.ray.config import ActorResources
from perper.ray.wire import answering, ask, dismiss
from perper.stream.base import VirtualStream

if TYPE_CHECKING:
    from perper.ray.backend import RayBackend


class ActorStream(VirtualStream[Any, Any]):
    """The records of a stream, computed in a Ray actor.

    Every enumeration has an actor of its own, which ends with it. Nothing is
    stored or shared with other readers. The actor works ahead of the reader by
    at most ``buffer_rows`` records and the item that is just being computed.
    The other options are those of :class:`perper.ray.ActorResources`.
    """

    def __init__(
        self,
        backend: RayBackend,
        stream: VirtualStream[Any, Any],
        *,
        buffer_rows: int = 65_536,
        **resources: Any,
    ) -> None:
        if buffer_rows < 1:
            raise ConfigurationError("buffer_rows must be positive")
        self.source = stream
        self.batch_rows = stream.batch_rows
        self.schema = stream.schema
        self._backend = backend
        self._buffer_rows = buffer_rows
        self._resources = ActorResources(**resources)

    @property
    def _reads_batches(self) -> bool:
        return self.source._reads_batches

    def _check_range(self, from_key, to_key):
        return self.source._check_range(from_key, to_key)

    def split_range(self, from_key, to_key):
        return self.source.split_range(from_key, to_key)

    def _lift_offsets(self):
        offsets, source = self.source._lift_offsets()
        if not offsets:
            return [], self
        bare = object.__new__(type(self))
        bare.__dict__.update(self.__dict__, source=source)
        return offsets, bare

    def enumerate_range(self, from_key, to_key, cancellation_token=None):
        return self._run("enumerate_range", from_key, to_key)

    def enumerate_range_batched(self, from_key, to_key, cancellation_token=None):
        return self._run("enumerate_range_batched", from_key, to_key)

    def enumerate_from(self, key, cancellation_token=None):
        return self._run("enumerate_from", key)

    def enumerate_live(self, cancellation_token=None):
        return self._run("enumerate_live")

    async def _run(self, method: str, *args: Any):
        from perper.ray.coordinator import start
        from perper.ray.placement import wait_for_start

        backend, resources = self._backend, self._resources
        backend.connect()
        actor = start(
            _StreamActor, resources, backend, self.source, method, args, self._buffer_rows
        )
        try:
            who = f"the actor of {type(self.source).__name__}"
            await wait_for_start(actor, resources, backend.config, who)
            await ask(actor.open.remote())
            is_over = False
            while not is_over:
                items, is_over = await ask(actor.pull.remote())
                for item in items:
                    yield item
        except RayActorError as error:
            raise PerperError(
                f"the actor that computes {type(self.source).__name__} is gone: {error}"
            ) from error
        finally:
            await dismiss(actor, backend.config.close_timeout)


class _StreamActor:
    """One enumeration of a stream."""

    def __init__(
        self,
        backend: RayBackend,
        stream: VirtualStream[Any, Any],
        method: str,
        args: tuple[Any, ...],
        buffer_rows: int,
    ) -> None:
        use_backend(backend)
        self._stream = stream
        self._method = method
        self._args = args
        self._limit = buffer_rows
        self._items: deque[Any] = deque()
        self._rows = 0
        self._changed = asyncio.Event()
        self._reading: asyncio.Future[None] | None = None

    @answering
    async def open(self) -> None:
        self._reading = asyncio.ensure_future(self._read())

    async def _read(self) -> None:
        try:
            async with closing(getattr(self._stream, self._method)(*self._args)) as items:
                async for item in items:
                    while self._rows >= self._limit:
                        await self._changed.wait()
                    self._items.append(item)
                    self._rows += 1 if isinstance(item, tuple) else len(item)
                    self._tell()
        finally:
            self._tell()

    def _tell(self) -> None:
        self._changed.set()
        self._changed = asyncio.Event()

    @answering
    async def pull(self) -> tuple[list[Any], bool]:
        """What is ready, and whether it is the rest. Waits for something."""
        while not self._items and not self._reading.done():
            waiting = asyncio.ensure_future(self._changed.wait())
            try:
                await asyncio.wait({waiting, self._reading}, return_when=asyncio.FIRST_COMPLETED)
            finally:
                await end_tasks(waiting)
        items, self._items, self._rows = list(self._items), deque(), 0
        self._tell()
        if not items:
            self._reading.result()
        return items, not items

    @answering
    async def close(self) -> None:
        if self._reading is not None:
            await end_tasks(self._reading)
