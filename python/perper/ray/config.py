"""The settings of the execution on Ray."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass, field
from typing import Any

from perper.errors import ConfigurationError


@dataclass(frozen=True)
class ActorResources:
    """What one actor reserves in the cluster."""

    num_cpus: float = 1.0
    num_gpus: float = 0.0
    #: Bytes. Ray places the actor where they are free, but does not enforce them.
    memory: int | None = None
    #: Resources of the cluster with names of their own, for example to choose a node.
    resources: Mapping[str, float] = field(default_factory=dict)
    runtime_env: Mapping[str, Any] | None = None

    def __post_init__(self) -> None:
        amounts = {"num_cpus": self.num_cpus, "num_gpus": self.num_gpus, **self.resources}
        for name, amount in {**amounts, "memory": self.memory or 0}.items():
            if amount < 0:
                raise ConfigurationError(f"{name} must not be negative")

    def options(self) -> dict[str, Any]:
        """The arguments of ``options`` of a Ray actor."""
        options: dict[str, Any] = {"num_cpus": self.num_cpus, "num_gpus": self.num_gpus}
        if self.memory is not None:
            options["memory"] = self.memory
        if self.resources:
            options["resources"] = dict(self.resources)
        if self.runtime_env is not None:
            options["runtime_env"] = dict(self.runtime_env)
        return options

    def totals(self) -> dict[str, float]:
        """The same amounts under the names of the resources of a Ray node."""
        amounts = {"CPU": self.num_cpus, "GPU": self.num_gpus, "memory": self.memory or 0}
        return {name: n for name, n in {**amounts, **self.resources}.items() if n}


@dataclass(frozen=True)
class RayConfig:
    """Which cluster is used and how much of it.

    If the process is connected to Ray already, that connection is used.
    Otherwise ``address`` has to say where to connect: the address of a cluster,
    ``"auto"`` for the one that runs on this machine, or ``"local"`` for a new
    one, which ends with this process. Nothing is connected or started by guess.
    """

    address: str | None = None
    #: The coordinators have their names in this namespace of Ray.
    namespace: str = "perper"
    #: How much a new cluster offers. Not allowed for one that runs already.
    num_cpus: float | None = None
    memory: int | None = None
    object_store_memory: int | None = None
    #: More arguments of ``ray.init``.
    init_options: Mapping[str, Any] = field(default_factory=dict)

    #: How many parts of one dataset are computed at the same time.
    max_workers: int = 4
    #: How many calls may wait at one worker. It computes one part at a time, and
    #: a second call can tell it to stop. The question for its measurements has a
    #: place of its own.
    max_pending_tasks: int = 2
    #: What each kind of actor reserves. The coordinator computes nothing.
    coordinator: ActorResources = ActorResources(num_cpus=0.0)
    worker: ActorResources = ActorResources()
    #: One actor per group of connected shards, for as long as anybody listens. If
    #: the source has a history too, one worker has to fit into the cluster beside
    #: them.
    live: ActorResources = ActorResources()

    #: After how many seconds without a sign a client counts as gone.
    lease_timeout: float = 30.0
    #: How long a coordinator without any work stays.
    idle_timeout: float = 60.0
    #: How long an actor may wait for resources that others hold, and how long to
    #: look for a coordinator that was lost. After that it is an error. Only a
    #: worker beside others of its dataset waits until one of them is done.
    start_timeout: float = 60.0
    #: How long a stopped source may take to release its resources before its
    #: process is ended.
    close_timeout: float = 10.0
    #: How often in a row the same work may lose its process before it fails.
    max_losses: int = 3

    def __post_init__(self) -> None:
        for name in (
            "max_workers",
            "lease_timeout",
            "idle_timeout",
            "start_timeout",
            "close_timeout",
        ):
            if getattr(self, name) <= 0:
                raise ConfigurationError(f"{name} must be positive")
        if self.max_pending_tasks < 2:
            raise ConfigurationError("max_pending_tasks must be at least 2")
        if self.max_losses < 0:
            raise ConfigurationError("max_losses must not be negative")
        if not self.namespace:
            raise ConfigurationError("namespace must not be empty")
        for name in ("num_cpus", "memory", "object_store_memory"):
            value = getattr(self, name)
            if value is None:
                continue
            if value <= 0:
                raise ConfigurationError(f"{name} must be positive")
            if self.address != "local":
                raise ConfigurationError(
                    f"{name} describes a new cluster, so it needs address='local'"
                )
