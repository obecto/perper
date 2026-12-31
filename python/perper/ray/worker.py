"""The actors that run the code of a source: for history and for live input.

They belong to the coordinator and end with it. What they produce they hand to
its desk, which refuses it when the work was given to somebody else.
"""

from __future__ import annotations

import asyncio
from collections.abc import Collection, Mapping
from typing import TYPE_CHECKING, Any

from perper import _core
from perper._aio import end_tasks
from perper.backend import use_backend
from perper.dataset.execution import Proof, Provenance, Task, create_worker, execute
from perper.dataset.measures import writer_stats
from perper.dataset.worker import LiveShard, VirtualDatasetWorker
from perper.live.config import LiveConfig
from perper.live.hub import LiveHub, LiveRest, LiveTerms, ShardReport, private_client
from perper.ray.wire import answering, ask

if TYPE_CHECKING:
    import pyarrow as pa

    from perper.dataset.base import VirtualDataset
    from perper.live.events import Gap
    from perper.ray.backend import RayBackend


class RemoteDesk:
    """The run of a coordinator, seen from an actor that works for it. See
    ``perper.dataset.execution.Desk`` and ``perper.live.hub.LiveDesk``."""

    def __init__(self, coordinator: Any, run: str) -> None:
        self._coordinator = coordinator
        self._run = run
        self.schema: pa.Schema | None = None
        #: The writer of the last attempt.
        self.writer: _core.BatchWriter | None = None

    async def _call(self, method: str, *args: Any) -> Any:
        return await ask(self._coordinator.desk.remote(self._run, method, *args))

    def check(self) -> None:
        """The coordinator itself stops what nobody needs."""

    def watch(self, attempt: _core.AttemptId, writer: _core.BatchWriter) -> None:
        self.writer = writer

    async def open_table(self, schema: pa.Schema | None) -> pa.Schema | None:
        if self.schema is None:
            self.schema = await self._call("open_table", schema)
        return self.schema

    async def accept(self, attempt: _core.AttemptId, submission: _core.Submission) -> None:
        await self._call("accept", attempt, submission)

    async def hold_empty(self, task: Task, provenance: Provenance, proofs: list[Proof]) -> None:
        await self._call("hold_empty", task, provenance, proofs)

    async def begin_live(self, shards: Mapping[str, LiveShard]) -> LiveTerms:
        terms = await self._call("begin_live", dict(shards))
        await self.open_table(None)  # Somebody else may have made it.
        return terms

    async def being_read(self, from_key: int, to_key: int) -> list[tuple[int, int]]:
        return await self._call("being_read", from_key, to_key)

    async def leave_rest(
        self, attempt: _core.AttemptId, rest: LiveRest, is_over: bool = False
    ) -> LiveRest:
        return await self._call("leave_rest", attempt, rest, is_over)

    async def publish_live(
        self,
        reports: Mapping[str, ShardReport],
        submissions: list[_core.Submission],
        facts: Mapping[str, str | None],
        is_earlier: bool = False,
    ) -> int:
        return await self._call("publish_live", reports, submissions, facts, is_earlier)

    async def revise(
        self,
        reports: Mapping[str, ShardReport],
        partition: str,
        rows: pa.RecordBatch,
        positions: list[str],
    ) -> int:
        return await self._call("revise", reports, partition, rows, positions)

    async def covered(self, partitions: list[str]) -> dict[str, int]:
        return await self._call("covered", partitions)


class VirtualDatasetWorkerActor:
    """One instance of a source. It computes one part after another."""

    def __init__(
        self, backend: RayBackend, dataset: VirtualDataset, coordinator: Any, run: str
    ) -> None:
        use_backend(backend)  # For the inputs of the dataset.
        self._dataset = dataset
        self._desk = RemoteDesk(coordinator, run)
        self._worker: VirtualDatasetWorker | None = None
        self._stop = asyncio.Event()
        self._attempt: asyncio.Future[None] | None = None

    @answering
    async def create(self) -> None:
        self._worker = await create_worker(self._dataset)

    @answering
    async def compute(self, task: Task, schema: pa.Schema | None) -> dict[str, int] | None:
        """Computes a part. Returns what its writer has measured."""
        self._desk.schema, self._desk.writer = schema, None
        attempt = execute(self._dataset, self._desk, self._worker, task, self._stop)
        self._attempt = asyncio.ensure_future(attempt)
        await asyncio.wait({self._attempt})
        if not self._attempt.cancelled():
            self._attempt.result()
        return self._measured()

    def _measured(self) -> dict[str, int] | None:
        writer = self._desk.writer
        return None if writer is None else writer_stats(writer)

    @answering
    async def look_at_writer(self) -> dict[str, int] | None:
        """What the writer of the last attempt has measured until now."""
        return self._measured()

    @answering
    async def close(self) -> None:
        self._stop.set()
        if self._attempt is not None:
            await end_tasks(self._attempt)
        if self._worker is not None:
            await self._worker._close()


class LiveHostActor:
    """Holds the connections of some shards and serves their subscribers."""

    def __init__(
        self,
        backend: RayBackend,
        dataset: VirtualDataset,
        coordinator: Any,
        run: str,
        config: LiveConfig,
        shards: Mapping[str, LiveShard],
    ) -> None:
        use_backend(backend)
        self._dataset = private_client(dataset)
        self._desk = RemoteDesk(coordinator, run)
        self._config = config
        self._shards = shards
        self._hub: LiveHub | None = None
        self._has_begun = asyncio.Event()

    @answering
    async def open(self, lease: str) -> None:
        """Starts the capture at the first call, and takes a lease on it."""
        if self._hub is None:
            self._hub = LiveHub(self._dataset, self._desk, self._config, self._shards)
            self._hub.start()
            self._has_begun.set()
        self._hub.lease(lease)

    @answering
    async def wait_closed(self) -> bool:
        """Returns after the end of the capture, and whether it has failed."""
        await self._has_begun.wait()
        return await self._hub.wait_closed()

    @answering
    async def attach(
        self,
        lease: str,
        reached: Mapping[str, int] | None,
        after: Mapping[str, tuple[int, int]] | None = None,
        room: int | None = None,
        partitions: Collection[str] | None = None,
    ) -> Any:
        return await self._hub.attach(lease, reached, after, room, partitions)

    @answering
    async def read(
        self,
        lease: str,
        cursor: int,
        timeout: float,
        room: int | None = None,
        partitions: Collection[str] | None = None,
    ) -> Any:
        return await self._hub.read(lease, cursor, timeout, room, partitions)

    @answering
    async def look_ahead(self, lease: str, from_key: int, rows: int) -> tuple[int | None, bool]:
        return await self._hub.look_ahead(lease, from_key, rows)

    @answering
    async def keep(self, lease: str) -> None:
        await self._hub.keep(lease)

    @answering
    async def release(self, lease: str) -> None:
        await self._hub.give_back(lease)

    @answering
    async def hint(self, partition: str, version: int, filled: Collection[Gap] = ()) -> None:
        self._hub.hint(partition, version, filled)

    @answering
    async def status(self) -> dict[str, Any] | None:
        return None if self._hub is None else self._hub.status()

    @answering
    async def close(self) -> None:
        if self._hub is not None:
            await self._hub.close()
