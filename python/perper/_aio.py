"""Helpers for asynchronous iteration."""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterable, AsyncIterator, Awaitable, Callable, Coroutine, Generator
from contextlib import asynccontextmanager
from typing import Any, Protocol


class CancellationToken(Protocol):
    """What a caller uses to end an enumeration, such as ``asyncio.Event``."""

    def is_set(self) -> bool: ...

    async def wait(self) -> Any: ...


@asynccontextmanager
async def closing(iterable: AsyncIterable[Any]) -> AsyncIterator[AsyncIterator[Any]]:
    """Iterates and releases the source at once, also when left early."""
    if not hasattr(iterable, "__aiter__"):
        if asyncio.iscoroutine(iterable):
            iterable.close()
        raise TypeError(
            f"expected an asynchronous iterable, got {type(iterable).__name__}; "
            "an 'async def' method has to use 'yield'"
        )
    iterator = aiter(iterable)
    try:
        yield iterator
    finally:
        close = getattr(iterator, "aclose", None)
        if close is not None:
            await close()


_END = object()


async def _step(iterator: AsyncIterator[Any]) -> Any:
    return await anext(iterator, _END)


class Paced:
    """Does some work, and goes on after each of its pauses only when that is wanted, also
    when the pause ends with an error. The work can catch it, and a cancellation as well if
    it is from a time limit of its own. Everything happens in the task that waits for it, as
    without this class."""

    def __init__(self, work: Coroutine[Any, Any, Any], go_on: Callable[[], Awaitable[Any]]) -> None:
        self._work = work
        self._go_on = go_on

    def __await__(self) -> Generator[Any, None, Any]:
        error: BaseException | None = None
        while True:
            try:
                pause = self._work.send(None) if error is None else self._work.throw(error)
            except StopIteration as end:
                return end.value
            error = None
            try:
                yield pause
            except BaseException as raised:  # It is for the work, once that goes on.
                error = raised
            while not isinstance(error, GeneratorExit):  # After this one nothing can wait.
                try:
                    yield from self._go_on().__await__()
                    break
                except asyncio.CancelledError as raised:
                    error = raised  # Nothing says that it comes from outside.


async def paced(
    iterator: AsyncIterator[Any], go_on: Callable[[], Awaitable[Any]]
) -> AsyncIterator[Any]:
    """The items of a source that says more than its items. Before it continues after a
    pause of its own, it waits for ``go_on``. A cancellation does not end this wait, so
    whoever ends the source lets ``go_on`` return at once before that."""
    while (item := await Paced(_step(iterator), go_on)) is not _END:
        yield item


async def end_tasks(*tasks: asyncio.Future[Any]) -> None:
    """Cancels tasks and waits until they have ended."""
    for task in tasks:
        task.cancel()
    if tasks:
        await asyncio.wait(tasks)
    for task in tasks:
        if not task.cancelled():
            task.exception()  # The caller already has a reason to stop.


async def completed(work: Coroutine[Any, Any, Any]) -> Any:
    """Does the work to its end even when the caller is cancelled meanwhile. The
    cancellation is raised after it, and an error of the work goes with it."""
    task = asyncio.ensure_future(work)
    cancelled: asyncio.CancelledError | None = None
    while not task.done():
        try:
            await asyncio.wait({task})
        except asyncio.CancelledError as error:
            cancelled = error
    if cancelled is None:
        return task.result()
    raise cancelled from (None if task.cancelled() else task.exception())


async def finish_all(*tasks: asyncio.Future[Any]) -> None:
    """Waits for all tasks, but not beyond the first one that fails or is
    cancelled: this ends the others and is raised."""
    waiting = set(tasks)
    try:
        while waiting:
            _, waiting = await asyncio.wait(waiting, return_when=asyncio.FIRST_COMPLETED)
            for task in tasks:
                if task.done():
                    task.result()
    finally:
        await end_tasks(*tasks)


async def merged(iterables: list[AsyncIterable[Any]]) -> AsyncIterator[Any]:
    """The items of several sources as they come, until all have ended."""
    items: asyncio.Queue[Any] = asyncio.Queue()
    # Only items wait for room. The end always has some, so whoever leaves early never
    # waits for a source that waits for room itself.
    room = asyncio.Semaphore(1)

    async def read(iterable: AsyncIterable[Any]) -> None:
        async with closing(iterable) as iterator:
            async for item in iterator:
                await room.acquire()
                items.put_nowait(item)

    async def read_all() -> None:
        await finish_all(*(asyncio.ensure_future(read(each)) for each in iterables))

    reading = asyncio.ensure_future(read_all())
    reading.add_done_callback(lambda _: items.put_nowait(_END))
    try:
        while (item := await items.get()) is not _END:
            room.release()
            yield item
        await reading
    finally:
        await end_tasks(reading)


async def until_cancelled(
    iterable: AsyncIterable[Any], token: CancellationToken
) -> AsyncIterator[Any]:
    """The items until the token is set, even while the source is silent."""
    async with closing(iterable) as iterator:
        stop = asyncio.ensure_future(token.wait())
        step: asyncio.Future[Any] | None = None
        try:
            while not token.is_set():
                step = asyncio.ensure_future(_step(iterator))
                await asyncio.wait({step, stop}, return_when=asyncio.FIRST_COMPLETED)
                if token.is_set() or not step.done():
                    return
                item = step.result()
                step = None
                if item is _END:
                    return
                yield item
        finally:
            await end_tasks(stop)
            if step is not None:
                await end_tasks(step)
