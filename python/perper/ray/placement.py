"""Whether the cluster has a place for an actor, and until when to wait for it."""

from __future__ import annotations

import asyncio
import time
from collections.abc import Callable, Iterable
from typing import Any

import ray

from perper._aio import end_tasks
from perper.errors import ConfigurationError, ResourcesUnavailableError
from perper.ray.config import ActorResources, RayConfig

#: How long, in seconds, a process may take to begin when its resources were free.
#: Ray does not tell whether an actor has its resources before it runs.
_PROCESS_START = 30.0
#: Ray counts resources in these parts of one.
_PARTS = 10_000


async def wait_for_start(
    actor: Any,
    resources: ActorResources,
    config: RayConfig,
    who: str,
    is_served: Callable[[], bool] = lambda: False,
) -> None:
    """Returns when a new actor runs. After ``start_timeout`` without resources
    for it this is an error, except while ``is_served`` says that others do its
    work, whose resources it can have later."""
    starting = asyncio.ensure_future(_answer(actor.__ray_ready__.remote()))
    needed = resources.totals()
    give_up_at, were_free = time.monotonic() + config.start_timeout, False
    try:
        while True:
            now = time.monotonic()
            if is_served():
                give_up_at, were_free = now + config.start_timeout, False
            elif not were_free and _are_free(needed):
                give_up_at, were_free = max(give_up_at, now + _PROCESS_START), True
            elif now >= give_up_at:
                _report_missing(needed, config, who)
            await asyncio.wait({starting}, timeout=max(min(give_up_at - now, 0.5), 0.01))
            if starting.done():
                return starting.result()
    finally:
        await end_tasks(starting)


async def _answer(answer: Any) -> None:
    await answer


def _are_free(needed: dict[str, float]) -> bool:
    free = ray.available_resources()
    return all(free.get(name, 0.0) >= n for name, n in needed.items())


def _report_missing(needed: dict[str, float], config: RayConfig, who: str) -> None:
    if not any(_count(node, needed) for node in _nodes()):
        raise ConfigurationError(f"{who} needs {needed}, which no node of the cluster offers")
    free = ray.available_resources()
    raise ResourcesUnavailableError(
        f"{who} did not start within {config.start_timeout} s: it needs {needed}, and of these "
        f"the cluster has {({name: free.get(name, 0.0) for name in needed})} free. Other actors "
        "hold the rest: let them end, or reserve less in RayConfig"
    )


async def check_room_beside(hosts: int, config: RayConfig, who: str) -> None:
    """Refuses live actors that would leave no place for a worker. They stay as
    long as somebody listens, and he would wait for a history that cannot come.

    Called in the coordinator, whose node is known. Nodes that are only about to
    join the cluster have ``start_timeout`` for it."""
    here = ray.get_runtime_context().get_node_id()
    give_up_at = time.monotonic() + config.start_timeout
    while not _has_room(hosts, config, here):
        if time.monotonic() >= give_up_at:
            raise ConfigurationError(
                f"{who} needs {config.live.totals()} in each of {hosts} actors that stay, and "
                f"{config.worker.totals()} for a worker that reads the history beside them. The "
                f"cluster has only {[_offers(node, config) for node in ray.nodes()]} on its "
                "nodes: reserve less in RayConfig.live or RayConfig.worker"
            )
        await asyncio.sleep(min(0.5, config.start_timeout / 4))


def _has_room(hosts: int, config: RayConfig, here: str) -> bool:
    nodes = _nodes()
    for index in range(len(nodes)):  # Each can be the one with the worker.
        places = 0
        for other, node in enumerate(nodes):
            taken = [config.coordinator] if node["id"] == here else []
            taken += [config.worker] if other == index else []
            left = _without(node, taken)
            if left is None:
                break
            places += min(_count(left, config.live.totals()), hosts)
        else:
            if places >= hosts:
                return True
    return False


def _nodes() -> list[dict[str, Any]]:
    """What the nodes have in total, in whole parts."""
    return [
        {"id": node["NodeID"], **{name: _parts(n) for name, n in node["Resources"].items()}}
        for node in ray.nodes()
        if node["Alive"]
    ]


def _parts(amount: float) -> int:
    return round(amount * _PARTS)


def _without(node: dict[str, Any], actors: Iterable[ActorResources]) -> dict[str, Any] | None:
    left = dict(node)
    for actor in actors:
        for name, amount in actor.totals().items():
            left[name] = left.get(name, 0) - _parts(amount)
            if left[name] < 0:
                return None
    return left


def _count(node: dict[str, Any], needed: dict[str, float]) -> int:
    """How many actors with these needs fit on a node."""
    found = [node.get(name, 0) // _parts(n) for name, n in needed.items() if _parts(n)]
    return min(found, default=2**31)


def _offers(node: dict[str, Any], config: RayConfig) -> dict[str, float]:
    names = {**config.live.totals(), **config.worker.totals()}
    return {name: node["Resources"].get(name, 0.0) if node["Alive"] else 0.0 for name in names}
