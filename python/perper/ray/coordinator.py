"""The coordinator of one dataset: a named actor that all clients share.

Inside it works the same run as in :mod:`perper.dataset.local`. Only the
instances of the source live in actors of their own. A coordinator that takes the
place of another one gets the next generation from the table, so whatever the
earlier one or its workers still do is refused.
"""

from __future__ import annotations

import asyncio
import contextlib
import logging
import time
import uuid
import weakref
from collections import Counter
from collections.abc import Awaitable, Callable, Collection, Mapping
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, NamedTuple

import ray
from ray.exceptions import RayActorError

from perper import _core
from perper._aio import end_tasks
from perper.backend import use_backend
from perper.dataset.execution import Task, WorkerLost
from perper.dataset.local import LocalBackend, _Run
from perper.dataset.maintenance import MaintenanceConfig
from perper.dataset.measures import Measures
from perper.dataset.worker import LiveShard
from perper.errors import ConfigurationError, FencedError
from perper.live.config import LiveConfig
from perper.live.hub import groups_as_listed
from perper.live.link import LinkLost
from perper.ray.config import ActorResources, RayConfig
from perper.ray.placement import check_room_beside, wait_for_start
from perper.ray.wire import answering, ask, dismiss
from perper.ray.worker import LiveHostActor, VirtualDatasetWorkerActor

if TYPE_CHECKING:
    from perper.dataset.base import VirtualDataset
    from perper.live.events import Gap
    from perper.ray.backend import RayBackend


def _log() -> logging.Logger:
    return logging.getLogger("perper.ray")


def start(
    actor: type, resources: ActorResources, *args: Any, max_pending_calls: int = -1
) -> Any:
    """Starts an actor that ends with this process."""
    options = {**resources.options(), "max_restarts": 0, "max_pending_calls": max_pending_calls}
    return ray.remote(actor).options(**options).remote(*args)


def connected_shards(shards: Mapping[str, LiveShard]) -> list[dict[str, LiveShard]]:
    """The shards in groups that have no partition in common. Only the shards of
    one partition have to be watched together. The order of the groups and of what is in
    them does not depend on the order in which the source lists its shards."""
    return sorted((dict(sorted(g.items())) for g in groups_as_listed(shards)), key=tuple)


@dataclass(eq=False)
class _Host:
    """The actor that captures some shards."""

    actor: Any
    partitions: list[str]
    #: Done when another actor may take the shards.
    ended: asyncio.Future[None]


class _RayRun(_Run):
    """A run whose sources live in other processes."""

    def __init__(
        self,
        dataset: VirtualDataset,
        backend: RayBackend,
        on_closed: Callable[[_Run], None],
        measures: Measures,
    ) -> None:
        self._config: RayConfig = backend.config
        super().__init__(dataset, self._config.max_workers, on_closed, measures)
        self._max_losses = self._config.max_losses
        self._ray = backend
        self._me = ray.get_runtime_context().current_actor
        self.id = uuid.uuid4().hex
        self._name = f"ray-{self.id}"
        self._hosts: dict[tuple[str, ...], _Host] = {}
        #: The workers of the running attempts.
        self._computing: dict[_core.AttemptId, Any] = {}
        #: The calls that ask workers for their measurements.
        self._looks: dict[Any, asyncio.Future[Any]] = {}
        #: How many workers have their resources.
        self._staffed = 0

    # History

    async def _missing_inputs(self, task: Task) -> list[tuple[Any, tuple[int, int]]]:
        # A worker that waits for an input would hold what its source needs.
        ranges = self._producer.input_ranges(task.from_key, task.to_key)
        missing = []
        for role, source in self._producer.inputs.items():
            needed = ranges.get(role, (task.from_key, task.to_key))
            if await source.find_gaps(*needed):
                missing.append((source, needed))
        return missing

    async def _create_worker(self) -> Any:
        resources = self._config.worker
        worker = start(
            VirtualDatasetWorkerActor,
            resources,
            self._ray,
            self._dataset,
            self._me,
            self.id,
            max_pending_calls=self._config.max_pending_tasks + 1,  # And one look.
        )
        try:
            who = f"a worker of the dataset '{self._dataset.id}'"
            # While others compute, it can wait for the resources of one of them.
            await wait_for_start(worker, resources, self._config, who, lambda: self._staffed > 0)
            await ask(worker.create.remote())
        except BaseException as error:
            ray.kill(worker)
            if isinstance(error, RayActorError):
                raise WorkerLost(str(error)) from error
            raise
        self._staffed += 1
        return worker

    async def _compute(self, worker: Any, task: Task, stop: asyncio.Event) -> None:
        self._computing[task.attempt] = worker
        try:
            self._saw_writer(task, await ask(worker.compute.remote(task, self._schema)))
        except RayActorError as error:
            raise WorkerLost(str(error)) from error
        except Exception:
            with contextlib.suppress(RayActorError):
                self._saw_writer(task, await ask(worker.look_at_writer.remote()))
            raise
        finally:
            del self._computing[task.attempt]

    def _saw_writer(self, task: Task, stats: dict[str, int] | None) -> None:
        if stats is not None:
            self.measures.saw_writer(task.attempt, stats)

    async def _look_at_writers(self) -> dict[_core.AttemptId, dict[str, int]]:
        workers = dict(self._computing)
        found = await asyncio.gather(
            *(self._look(self._look_at_writer, worker) for worker in workers.values())
        )
        return {
            attempt: stats for attempt, stats in zip(workers, found, strict=True) if stats
        }

    async def _look_at_writer(self, worker: Any) -> dict[str, int] | None:
        """All who ask at the same time share one call, also when it takes longer
        than they wait. A worker takes few calls, and one of them may stop it."""
        look = self._looks.get(worker)
        if look is None:
            look = asyncio.ensure_future(ask(worker.look_at_writer.remote()))
            self._looks[worker] = look

            def forget(look: asyncio.Future[Any]) -> None:
                del self._looks[worker]
                if not look.cancelled():
                    look.exception()  # Perhaps nobody waits for it any more.

            look.add_done_callback(forget)
        return await asyncio.shield(look)

    async def _look(self, ask_it: Callable[[Any], Awaitable[Any]], actor: Any) -> Any:
        """What an actor tells about itself, or ``None`` if it does not answer."""
        try:
            async with asyncio.timeout(self._config.close_timeout):
                return await ask_it(actor)
        except (RayActorError, TimeoutError):
            return None

    async def _dismiss_worker(self, worker: Any) -> None:
        try:
            await dismiss(worker, self._config.close_timeout)
        finally:
            self._staffed -= 1

    # Live capture

    async def open_hosts(self, config: LiveConfig, lease: str) -> list[tuple[Any, list[str]]]:
        """The actors that capture the dataset, with a lease on each."""
        listed = self._producer.live_shards()
        groups = connected_shards(listed)
        if not groups:
            raise ConfigurationError(f"the dataset '{self._dataset.id}' has no live shard")
        if self._dataset.can_produce:
            who = f"the live source of the dataset '{self._dataset.id}'"
            await check_room_beside(len(groups), self._config, who)
        # Each host gets its shards as the source lists them, because the journals of
        # earlier releases are named in that order. Nothing else depends on it.
        chosen = [{name: listed[name] for name in listed if name in group} for group in groups]
        hosts = await asyncio.gather(*(self._join(shards, config, lease) for shards in chosen))
        return [(host.actor, host.partitions) for host in hosts]

    async def _join(self, shards: dict[str, LiveShard], config: LiveConfig, lease: str) -> _Host:
        names, losses = tuple(sorted(shards)), 0
        while True:
            host = self._hosts.get(names)
            if host is None:
                host = self._start_host(names, shards, config)
            who = f"the live source of the dataset '{self._dataset.id}'"
            try:
                await wait_for_start(host.actor, self._config.live, self._config, who)
                await ask(host.actor.open.remote(lease))
                return host
            except LinkLost:
                await asyncio.shield(host.ended)  # The next one begins after it.
            except RayActorError as error:
                losses += 1
                if losses > self._config.max_losses:
                    raise WorkerLost(str(error)) from error
                await asyncio.shield(host.ended)
            except Exception:
                ray.kill(host.actor)
                raise

    def _start_host(
        self, names: tuple[str, ...], shards: dict[str, LiveShard], config: LiveConfig
    ) -> _Host:
        actor = start(
            LiveHostActor,
            self._config.live,
            self._ray,
            self._dataset,
            self._me,
            self.id,
            config,
            shards,
        )
        partitions = dict.fromkeys(p for name in names for p in shards[name].partitions)
        host = _Host(actor, list(partitions), asyncio.ensure_future(self._watch(names, actor)))
        self._hosts[names] = host
        self._keepers.add(actor)
        self.counts["live_sources_started"] += 1
        return host

    async def _watch(self, names: tuple[str, ...], actor: Any) -> None:
        """Forgets the actor of some shards when it has ended."""
        has_failed = False
        try:
            has_failed = await ask(actor.wait_closed.remote())
            await self._look_at_host(names, self._hosts[names])
        except RayActorError as error:
            self.counts["live_source_failures"] += 1
            _log().warning("a live source of %r is gone: %s", self._dataset.id, error)
        finally:
            self.measures.forget(self._hosts.pop(names, None))
            self._keepers.discard(actor)
            if has_failed:
                # Its subscribers come for the reason until their leases end.
                asyncio.get_running_loop().call_later(self._config.lease_timeout, ray.kill, actor)
            else:
                ray.kill(actor)
            self._end_if_idle()

    async def _tell_live(self, partition: str, version: int, filled: Collection[Gap]) -> None:
        hosts = [host for host in self._hosts.values() if partition in host.partitions]
        hints = [host.actor.hint.remote(partition, version, filled) for host in hosts]
        if filled:
            # One that is gone learns it from the table when it begins again.
            await asyncio.gather(*(self._look(ask, hint) for hint in hints))

    async def _live_status(self) -> dict[str, Any] | None:
        found = await asyncio.gather(
            *(self._look_at_host(*item) for item in self._hosts.items())
        )
        merged: dict[str, Any] = {}
        for status in filter(None, found):
            for name, value in status.items():
                if isinstance(value, dict):
                    merged[name] = {**merged.get(name, {}), **value}
                else:
                    merged[name] = merged.get(name, 0) + value
        return merged or None

    async def _look_at_host(self, names: tuple[str, ...], host: _Host) -> dict[str, Any] | None:
        status = await self._look(lambda actor: ask(actor.status.remote()), host.actor)
        # One that has ended meanwhile is counted.
        if status is not None and self._hosts.get(names) is host:
            self.measures.saw_live(host, status)
        return status


class _CoordinatorBackend(LocalBackend):
    """The runs of a coordinator. There is one at a time."""

    def __init__(self, backend: RayBackend) -> None:
        super().__init__(backend.config.max_workers)
        self._ray = backend
        self._by_id: weakref.WeakValueDictionary[str, _RayRun] = weakref.WeakValueDictionary()

    def _new_run(
        self, dataset: VirtualDataset, on_closed: Callable[[_Run], None], measures: Measures
    ) -> _RayRun:
        run = _RayRun(dataset, self._ray, on_closed, measures)
        self._by_id[run.id] = run
        return run

    def run_of(self, id: str) -> _RayRun:
        run = self._by_id.get(id)
        if run is None or run._closed.is_set():
            raise FencedError("the work was withdrawn: its coordinator does not run any more")
        return run


class Progress(NamedTuple):
    """How far a request is."""

    #: How often more was published.
    changes: int
    is_complete: bool
    #: Whether the dataset can also be found by its name.
    is_listed: bool


class _Served:
    """The request of a client elsewhere."""

    def __init__(self, backend: LocalBackend, dataset: VirtualDataset, keys: tuple[int, int]):
        self.state = Progress(0, False, False)
        self.expires_at = 0.0
        self._is_over = False
        self._failure: Exception | None = None
        self._news = asyncio.Event()
        self._following = asyncio.ensure_future(self._follow(backend, dataset, keys))

    async def _follow(
        self, backend: LocalBackend, dataset: VirtualDataset, keys: tuple[int, int]
    ) -> None:
        request = None
        try:
            request = await backend.submit(dataset, *keys, lambda: not self._is_over)
            while not self.state.is_complete:
                await request.progress()
                self._tell(Progress(self.state.changes + 1, request.is_settled, False))
            await request.wait()
            self._tell(self.state._replace(is_listed=True))
        except Exception as error:
            self._failure = error
            self._tell(self.state)
        finally:
            if request is not None:
                await request.close()

    def _tell(self, state: Progress) -> None:
        self.state = state
        self._news.set()
        self._news = asyncio.Event()

    async def poll(self, seen: int, until_listed: bool, timeout: float) -> Progress:
        """The state, once it has something new or the time is over."""
        try:
            async with asyncio.timeout(timeout):
                while self._failure is None:
                    changes, is_complete, is_listed = self.state
                    if is_listed or (not until_listed and (is_complete or changes > seen)):
                        break
                    await self._news.wait()
        except TimeoutError:
            pass
        if self._failure is not None:
            raise self._failure
        return self.state

    async def close(self) -> None:
        self._is_over = True
        await end_tasks(self._following)


class VirtualDatasetActor:
    """Plans, assigns and publishes the work for one dataset."""

    def __init__(self, identity: dict[str, str], backend: RayBackend, dataset: VirtualDataset):
        use_backend(backend)  # For the inputs of the dataset.
        self._identity = identity
        self._dataset = dataset
        self._config = backend.config
        self._runs = _CoordinatorBackend(backend)
        self._requests: dict[str, _Served] = {}
        self._calls = 0
        self._used_at = time.monotonic()
        self._counts: Counter[str] = Counter()
        self._watching: asyncio.Future[None] | None = None
        self._me = ray.get_runtime_context().current_actor
        # Also when the client that created it has gone before its first call.
        self._me.begin.remote()

    async def begin(self) -> None:
        if self._watching is None:
            self._watching = asyncio.ensure_future(self._watch())

    @answering
    async def identify(self) -> dict[str, str]:
        self._used_at = time.monotonic()
        return self._identity

    # Clients

    @answering
    async def open_request(self, id: str, from_key: int, to_key: int) -> None:
        """Takes the request of a client. The same ``id`` counts once."""
        if id not in self._requests:
            self._requests[id] = _Served(self._runs, self._dataset, (from_key, to_key))
            self._counts["requests"] += 1
        self._renew(id)

    @answering
    async def poll(
        self, id: str, seen: int, until_listed: bool, timeout: float
    ) -> Progress | None:
        """What is new for a request, or ``None`` if it is not known here."""
        served = self._requests.get(id)
        if served is None:
            return None
        self._renew(id)
        try:
            return await served.poll(seen, until_listed, timeout)
        finally:
            self._renew(id)

    @answering
    async def keep(self, id: str) -> None:
        self._renew(id)

    @answering
    async def close_request(self, id: str) -> None:
        await self._end_request(id)

    def _renew(self, id: str) -> None:
        if id in self._requests:
            self._requests[id].expires_at = time.monotonic() + self._config.lease_timeout

    async def _end_request(self, id: str) -> None:
        served = self._requests.pop(id, None)
        if served is not None:
            await served.close()

    @answering
    async def open_live(self, config: LiveConfig, lease: str) -> list[tuple[Any, list[str]]]:
        return await self._serve("open_hosts", config, lease)

    @answering
    async def add_late(
        self,
        partition: str,
        item: Any,
        name: str,
        facts: Mapping[str, str | None],
        filled: Gap | None = None,
    ) -> int:
        return await self._serve("add_late", partition, item, name, facts, filled)

    @answering
    async def maintain(self, config: MaintenanceConfig) -> dict[str, Any]:
        return await self._serve("maintain", config)

    async def _serve(self, method: str, *args: Any) -> Any:
        self._calls += 1
        try:
            _, result = await self._runs._serve(self._dataset, method, *args)
            return result
        finally:
            self._calls -= 1
            self._used_at = time.monotonic()

    @answering
    async def status(self) -> dict[str, Any]:
        found = await self._runs.status(self._dataset)
        context = ray.get_runtime_context()
        found["coordinator"] = {
            "actor": context.get_actor_id(),
            "node": context.get_node_id(),
            "clients": len(self._requests),
            "requests": self._counts["requests"],
            "expired_leases": self._counts["expired_leases"],
        }
        return found

    @answering
    async def wait_published(self, seen: Any, timeout: float) -> Any:
        """Returns after the next publication, or ``seen`` when the time is
        over. Whoever only waits does not keep the coordinator."""
        actor, count = seen or (None, None)
        me = ray.get_runtime_context().get_actor_id()
        try:
            async with asyncio.timeout(timeout):
                now = await self._runs.wait_published(
                    self._dataset, count if actor == me else None
                )
        except TimeoutError:
            return seen
        return me, now

    # Workers

    @answering
    async def desk(self, run: str, method: str, *args: Any) -> Any:
        """Serves a worker, as long as its run goes on."""
        found = self._runs.run_of(run)
        return await getattr(found, method)(*args)

    # The end

    async def _watch(self) -> None:
        """Ends the requests of clients that have gone, and then itself."""
        interval = min(self._config.lease_timeout, self._config.idle_timeout) / 4
        while True:
            await asyncio.sleep(min(interval, 1.0))
            now = time.monotonic()
            for id in [id for id, served in self._requests.items() if served.expires_at < now]:
                self._counts["expired_leases"] += 1
                await self._end_request(id)
            now = time.monotonic()
            if self._requests or not self._runs.is_idle:
                self._used_at = now
            is_idle = not self._requests and not self._calls and self._runs.is_idle
            if is_idle and now - self._used_at >= self._config.idle_timeout:
                # Nothing is lost. Whoever calls just now finds the next one.
                ray.kill(self._me)
                return
