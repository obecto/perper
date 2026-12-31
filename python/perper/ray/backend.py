"""The client side of the shared execution on Ray."""

from __future__ import annotations

import asyncio
import hashlib
import threading
import time
import uuid
from collections.abc import Collection, Mapping
from typing import TYPE_CHECKING, Any

import ray
from ray.exceptions import RayActorError

from perper._aio import end_tasks
from perper.dataset.local import idle_status
from perper.dataset.maintenance import MaintenanceConfig
from perper.dataset.measures import Measures
from perper.errors import ConfigurationError, IdentityMismatchError, PerperError
from perper.live.config import LiveConfig
from perper.live.link import LinkLost
from perper.ray.config import RayConfig
from perper.ray.placement import wait_for_start
from perper.ray.wire import ask

if TYPE_CHECKING:
    from perper.dataset.base import VirtualDataset
    from perper.live.events import Gap
    from perper.ray.coordinator import Progress
    from perper.ray.stream import ActorStream
    from perper.stream import VirtualStream

#: How long, in seconds, a client waits before it looks for a coordinator again.
_RETRY = 0.2
#: The same while nobody works for the dataset.
_NO_COORDINATOR = 0.5


class RayBackend:
    """Computes missing history in a Ray cluster, once for all of its clients.

    The first client that needs work for a dataset starts its coordinator, a
    detached actor with a name that follows from the identity of the dataset.
    It assigns the parts to workers and publishes them. Clients read from the
    storage. A coordinator that is lost is replaced, and the clients go on from
    where they are.

    The actors open the storage and the code of the source themselves, so both
    must be available on every node. The code of the first client is used until
    its coordinator has nothing left to do and ends.
    """

    def __init__(self, config: RayConfig | None = None, live: LiveConfig | None = None) -> None:
        """With ``live`` the records of live sources are kept and shared, see
        :class:`perper.live.LiveConfig`. The journal is on the node where the
        source runs. Choose that node with the resources of ``RayConfig.live``
        if the source has to find it again after the loss of its process."""
        self.config = config or RayConfig()
        self.live = live
        self._coordinators: dict[str, Any] = {}
        self._guard = threading.Lock()

    def __reduce__(self) -> tuple[Any, ...]:
        return type(self), (self.config, self.live)

    def connect(self) -> None:
        """Connects this process to Ray, unless it is. Happens at the first use."""
        with self._guard:
            if ray.is_initialized():
                return
            config = self.config
            if config.address is None:
                raise ConfigurationError(
                    "this process is not connected to Ray: set the address in RayConfig, "
                    "or call ray.init before"
                )
            options = {
                "num_cpus": config.num_cpus,
                "_memory": config.memory,
                "object_store_memory": config.object_store_memory,
            }
            ray.init(
                address=config.address,
                namespace=config.namespace,
                configure_logging=False,
                **{name: value for name, value in options.items() if value is not None},
                **config.init_options,
            )
            self._coordinators.clear()

    # Coordinators

    async def _find(self, dataset: VirtualDataset, *, create: bool = True) -> Any:
        """The coordinator of a dataset, started if necessary."""
        self.connect()
        identity = _identity(dataset)
        name = _actor_name(identity)
        if name in self._coordinators:
            return self._coordinators[name]
        config = self.config
        try:
            actor = ray.get_actor(name, namespace=config.namespace)
        except ValueError:
            if not create:
                return None
            from perper.ray.coordinator import VirtualDatasetActor

            options = config.coordinator.options()
            actor = (
                ray.remote(VirtualDatasetActor)
                .options(
                    name=name,
                    namespace=config.namespace,
                    lifetime="detached",
                    get_if_exists=True,
                    max_restarts=-1,
                    **options,
                )
                .remote(identity, self, dataset)
            )
        # Somebody else may have started it just now.
        who = f"the coordinator of the dataset '{dataset.id}'"
        await wait_for_start(actor, config.coordinator, config, who)
        found = await ask(actor.identify.remote())
        if found != identity:
            what = {key: (found.get(key), identity[key]) for key in identity}
            differing = {key: pair for key, pair in what.items() if pair[0] != pair[1]}
            raise IdentityMismatchError(
                f"the coordinator {name} of the dataset '{dataset.id}' has another identity "
                f"than this client: {differing}"
            )
        self._coordinators[name] = actor
        return actor

    def _forget(self, dataset: VirtualDataset) -> None:
        self._coordinators.pop(_actor_name(_identity(dataset)), None)

    async def _call(self, dataset: VirtualDataset, method: str, *args: Any) -> Any:
        """Calls the coordinator, or the next one when it is lost. So a call may
        arrive twice, and all methods allow it."""
        give_up_at = None
        while True:
            try:
                coordinator = await self._find(dataset)
                return await ask(getattr(coordinator, method).remote(*args))
            except RayActorError as error:
                self._forget(dataset)
                now = time.monotonic()
                give_up_at = give_up_at or now + self.config.start_timeout
                if error.actor_init_failed or now >= give_up_at:
                    raise PerperError(
                        f"the coordinator of the dataset '{dataset.id}' cannot be reached: {error}"
                    ) from error
            await asyncio.sleep(_RETRY)

    def _send(self, dataset: VirtualDataset, method: str, *args: Any) -> None:
        """Calls a coordinator that is known, without waiting."""
        coordinator = self._coordinators.get(_actor_name(_identity(dataset)))
        if coordinator is not None:
            getattr(coordinator, method).remote(*args)

    # See perper.backend.Backend and perper.live.link.LiveBackend

    async def open_request(
        self, dataset: VirtualDataset, from_key: int, to_key: int
    ) -> _RayRequest:
        request = _RayRequest(self, dataset, (from_key, to_key))
        try:
            await request.open()
        except BaseException:
            request.abandon()
            raise
        return request

    async def open_live(self, dataset: VirtualDataset, lease: str) -> list[_RayLink]:
        hosts = await self._call(dataset, "open_live", self.live, lease)
        return [_RayLink(actor, partitions) for actor, partitions in hosts]

    async def add_late(
        self,
        dataset: VirtualDataset,
        partition: str,
        item: Any,
        name: str,
        facts: Mapping[str, str | None],
        filled: Gap | None = None,
    ) -> int:
        return await self._call(dataset, "add_late", partition, item, name, dict(facts), filled)

    async def maintain(
        self, dataset: VirtualDataset, config: MaintenanceConfig
    ) -> dict[str, Any]:
        return await self._call(dataset, "maintain", config)

    async def status(self, dataset: VirtualDataset) -> dict[str, Any]:
        """The state of the coordinator, and its counters since it started."""
        try:
            coordinator = await self._find(dataset, create=False)
            if coordinator is not None:
                return await ask(coordinator.status.remote())
        except RayActorError:
            self._forget(dataset)
        return {**idle_status(Measures()), "coordinator": None}

    async def wait_published(self, dataset: VirtualDataset, seen: Any) -> Any:
        """Returns after the next publication of any client, or when another
        coordinator has begun. See ``LocalBackend.wait_published``."""
        while True:
            try:
                coordinator = await self._find(dataset, create=False)
                if coordinator is not None:
                    timeout = self.config.lease_timeout / 3
                    found = await ask(coordinator.wait_published.remote(seen, timeout))
                    if found != seen:
                        return found
                    continue
            except RayActorError:
                self._forget(dataset)
            if seen != ():
                return ()  # Whatever the last one has published can be read.
            await asyncio.sleep(_NO_COORDINATOR)

    def actor_stream(self, stream: VirtualStream[Any, Any], **options: Any) -> ActorStream:
        """See :class:`perper.ray.ActorStream` for the options."""
        from perper.ray.stream import ActorStream

        return ActorStream(self, stream, **options)


def _identity(dataset: VirtualDataset) -> dict[str, str]:
    from perper import __version__

    return {
        "storage": dataset.storage.location,
        "stream": repr(dataset.stream_id),
        "name": dataset.id,
        "perper": __version__,
    }


def _actor_name(identity: Mapping[str, str]) -> str:
    key = "\n".join([identity["storage"], identity["stream"]])
    return f"perper-{hashlib.sha256(key.encode()).hexdigest()[:40]}"


class _RayRequest:
    """The interest of this client in a range, kept by the coordinator."""

    def __init__(
        self, backend: RayBackend, dataset: VirtualDataset, keys: tuple[int, int]
    ) -> None:
        self._backend = backend
        self._dataset = dataset
        self._keys = keys
        self._id = uuid.uuid4().hex
        self._seen = 0
        self._losses = 0
        self._closing = asyncio.Event()
        self._keeping: asyncio.Future[None] | None = None

    async def open(self) -> None:
        self._seen = 0
        await self._backend._call(self._dataset, "open_request", self._id, *self._keys)
        if self._keeping is None:
            self._keeping = asyncio.ensure_future(self._keep())

    def abandon(self) -> None:
        self._backend._send(self._dataset, "close_request", self._id)

    async def progress(self) -> None:
        while True:
            seen = self._seen
            found = await self._poll(until_listed=False)
            # After a loss the caller looks at the storage again.
            if found is None or found.is_complete or found.changes > seen:
                return

    async def wait(self) -> None:
        while True:
            found = await self._poll(until_listed=True)
            if found is not None and found.is_listed:
                return

    async def close(self) -> None:
        self._closing.set()
        if self._keeping is not None:
            await end_tasks(self._keeping)
        backend, dataset = self._backend, self._dataset
        coordinator = backend._coordinators.get(_actor_name(_identity(dataset)))
        if coordinator is not None:
            try:
                await ask(coordinator.close_request.remote(self._id))
            except RayActorError:
                backend._forget(dataset)  # The request has ended with it.

    async def _poll(self, until_listed: bool) -> Progress | None:
        """What is new, or ``None`` after the coordinator had to be replaced."""
        timeout = self._backend.config.lease_timeout / 3
        call = self._backend._call(
            self._dataset, "poll", self._id, self._seen, until_listed, timeout
        )
        polling, closing = asyncio.ensure_future(call), asyncio.ensure_future(self._closing.wait())
        try:
            await asyncio.wait({polling, closing}, return_when=asyncio.FIRST_COMPLETED)
            if self._closing.is_set():
                raise PerperError(
                    f"the client of the dataset '{self._dataset.id}' was closed before "
                    f"{list(self._keys)} was complete"
                )
            found = polling.result()
        finally:
            await end_tasks(polling, closing)
        if found is None:
            self._losses += 1
            if self._losses > self._backend.config.max_losses:
                raise PerperError(
                    f"the coordinator of the dataset '{self._dataset.id}' was lost "
                    f"{self._losses} times in a row while {list(self._keys)} was filled"
                )
            await self.open()
            return None
        if found.changes > self._seen:
            self._losses = 0
        self._seen = found.changes
        return found

    async def _keep(self) -> None:
        """Shows that this client is still there, also while it reads."""
        while True:
            await asyncio.sleep(self._backend.config.lease_timeout / 3)
            self._backend._send(self._dataset, "keep", self._id)


class _RayLink:
    """A subscriber's way to an actor that captures live input."""

    def __init__(self, actor: Any, partitions: list[str]) -> None:
        self._actor = actor
        self.partitions = partitions

    async def attach(
        self,
        lease: str,
        reached: Mapping[str, int] | None,
        after: Mapping[str, tuple[int, int]] | None = None,
        room: int | None = None,
        partitions: Collection[str] | None = None,
    ) -> Any:
        return await self._call("attach", lease, reached, after, room, partitions)

    async def read(
        self,
        lease: str,
        cursor: int,
        timeout: float,
        room: int | None = None,
        partitions: Collection[str] | None = None,
    ) -> Any:
        return await self._call("read", lease, cursor, timeout, room, partitions)

    async def look_ahead(self, lease: str, from_key: int, rows: int) -> tuple[int | None, bool]:
        return await self._call("look_ahead", lease, from_key, rows)

    async def keep(self, lease: str) -> None:
        await self._call("keep", lease)

    async def release(self, lease: str) -> None:
        await self._call("release", lease)

    async def _call(self, method: str, *args: Any) -> Any:
        try:
            return await ask(getattr(self._actor, method).remote(*args))
        except RayActorError as error:
            raise LinkLost("the process of the live source is gone") from error
