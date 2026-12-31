"""Where missing history is computed.

A dataset hands every request to a backend. The built-in one works inside this
process. Another one, such as a shared Ray coordinator, implements
:class:`Backend` and is chosen with :func:`use_backend` or per dataset.
"""

from __future__ import annotations

import importlib.util
import threading
from typing import TYPE_CHECKING, Any, Protocol

if TYPE_CHECKING:
    from perper.dataset import MaintenanceConfig, VirtualDataset
    from perper.stream import VirtualStream


class Request(Protocol):
    """The interest of one client in a range."""

    async def wait(self) -> None:
        """Returns when the whole range is covered. Raises when it cannot be.
        Declared gaps count as covered."""

    async def progress(self) -> None:
        """Returns when more has been published since the last call, or when the
        request is complete. Raises when it cannot be completed."""

    async def close(self) -> None:
        """Gives the interest up. Work that others need goes on. Whoever still
        waits gets a :class:`perper.errors.PerperError`."""


class Backend(Protocol):
    """Plans and runs the work for datasets."""

    async def open_request(self, dataset: VirtualDataset, from_key: int, to_key: int) -> Request:
        """Asks for a range. The keys are those of the stored rows."""

    async def maintain(self, dataset: VirtualDataset, config: MaintenanceConfig) -> dict[str, Any]:
        """One cycle of merging and cleaning up the files of a dataset."""

    async def status(self, dataset: VirtualDataset) -> dict[str, Any]:
        """The work for a dataset now, and its counters."""

    async def wait_published(self, dataset: VirtualDataset, seen: Any) -> Any:
        """Returns when more is published than what is ``seen``: the result of
        the last call, or ``None``."""

    def actor_stream(
        self, stream: VirtualStream[Any, Any], **options: Any
    ) -> VirtualStream[Any, Any]:
        """The stream, executed in an actor."""


def refuse_actor(stream: VirtualStream[Any, Any]) -> RuntimeError:
    """Why a stream cannot run in an actor here."""
    name = type(stream).__name__
    if importlib.util.find_spec("ray") is None:
        return RuntimeError(
            f"{name}.in_actor needs Ray, which is not installed: install the extra 'perper[ray]'"
        )
    return RuntimeError(
        f"{name}.in_actor needs a backend that runs actors: choose a "
        "perper.ray.RayBackend with perper.backend.use_backend"
    )


_current: Backend | None = None
_choosing = threading.Lock()


def current_backend() -> Backend:
    """The backend of datasets that do not name one."""
    from perper.dataset.local import LocalBackend

    global _current
    with _choosing:  # Two local backends would not share their work.
        if _current is None:
            _current = LocalBackend()
        return _current


def use_backend(backend: Backend | None) -> None:
    """Chooses the backend of this process. ``None`` restores the local one."""
    global _current
    with _choosing:
        _current = backend


__all__ = ["Backend", "Request", "current_backend", "use_backend"]
