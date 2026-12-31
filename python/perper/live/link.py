"""How a subscriber reaches the hubs of a dataset."""

from __future__ import annotations

from collections.abc import Collection, Mapping
from typing import TYPE_CHECKING, Any, Protocol

if TYPE_CHECKING:
    from perper.live.config import LiveConfig
    from perper.live.events import Gap
    from perper.live.hub import View


class LinkLost(Exception):
    """The hub is gone. Another one may have taken its place."""


class LiveLink(Protocol):
    """One hub. Every call renews the lease it names."""

    partitions: list[str]

    async def attach(
        self,
        lease: str,
        reached: Mapping[str, int] | None,
        after: Mapping[str, tuple[int, int]] | None = None,
        room: int | None = None,
        partitions: Collection[str] | None = None,
    ) -> View: ...

    async def read(
        self,
        lease: str,
        cursor: int,
        timeout: float,
        room: int | None = None,
        partitions: Collection[str] | None = None,
    ) -> Any: ...

    async def look_ahead(self, lease: str, from_key: int, rows: int) -> tuple[int | None, bool]: ...

    async def keep(self, lease: str) -> None: ...

    async def release(self, lease: str) -> None: ...


class LiveBackend(Protocol):
    """What a backend offers besides :class:`perper.backend.Backend` when it
    captures live input."""

    #: ``None`` when live records are not captured.
    live: LiveConfig | None

    async def open_live(self, dataset: Any, lease: str) -> list[LiveLink]:
        """The hubs of a dataset, started if necessary, with a lease on each."""

    async def add_late(
        self,
        dataset: Any,
        partition: str,
        item: Any,
        name: str,
        facts: Mapping[str, str | None],
        filled: Gap | None = None,
    ) -> int:
        """Adds rows to published keys together with facts. They may be all records
        of a gap, which ends it."""
