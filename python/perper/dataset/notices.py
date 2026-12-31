"""Tells those who wait that something was published."""

from __future__ import annotations

import asyncio
import os
import threading
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from collections.abc import Awaitable, Callable
    from pathlib import Path

    from perper._core import LogicalStreamId, Storage

#: How many seconds pass between two looks for the next version in a local log.
_LOOK_INTERVAL = 0.1


class Notices:
    """Counts the publications of each table. Those who publish and those who
    wait may be on different event loops."""

    def __init__(self) -> None:
        self._guard = threading.Lock()
        self._counts: dict[Any, int] = {}
        self._waiting: dict[Any, set[asyncio.Future[None]]] = {}

    def tell(self, table: Any) -> None:
        """Wakes those who wait for a publication of ``table``."""
        with self._guard:
            self._counts[table] = self._counts.get(table, 0) + 1
            waiting = self._waiting.pop(table, set())
        for news in waiting:
            try:
                news.get_loop().call_soon_threadsafe(_finish, news)
            except RuntimeError:
                pass  # The loop is closed, so nobody waits there any more.

    async def wait(self, table: Any, seen: int | None) -> int:
        """The number of publications, once it is not ``seen`` any more."""
        while True:
            news = asyncio.get_running_loop().create_future()
            with self._guard:
                count = self._counts.get(table, 0)
                if count != seen:
                    return count
                self._waiting.setdefault(table, set()).add(news)
            try:
                await news
            finally:
                with self._guard:
                    self._waiting.get(table, set()).discard(news)


def _finish(news: asyncio.Future[None]) -> None:
    if not news.done():
        news.set_result(None)


#: The publications of this process.
NOTICES = Notices()


async def next_version(
    storage: Storage,
    stream_id: LogicalStreamId,
    seen: Any,
    told: Callable[[Any], Awaitable[Any]],
) -> Any:
    """Returns when a table has more versions than what is ``seen``, the result
    of the last call.

    The log on a local disk shows what any process has published. For a store
    of objects ``told`` waits for the news of the backend.
    """
    log = storage.local_log(stream_id)
    if log is None:
        return await told(seen)
    # Older entries may be gone, so the first look is at all of them.
    version = await asyncio.to_thread(_last_version, log)
    while version == seen:
        await asyncio.sleep(_LOOK_INTERVAL)
        if await asyncio.to_thread(os.path.exists, log / f"{version + 1:020}.json"):
            version += 1
    return version


def _last_version(log: Path) -> int:
    """The last version in a log, -1 when there is none."""
    try:
        names = os.listdir(log)
    except FileNotFoundError:
        return -1
    entries = (name.removesuffix(".json") for name in names if name.endswith(".json"))
    return max((int(entry) for entry in entries if entry.isdecimal()), default=-1)
