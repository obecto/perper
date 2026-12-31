"""Reading of a dataset as a stream."""

from __future__ import annotations

import copy
import logging
from collections.abc import Mapping
from typing import TYPE_CHECKING, Any

from perper import _core, _frames
from perper._aio import closing, until_cancelled
from perper.dataset.worker import LiveRows, WorkerContext
from perper.errors import MissingProducerError, UnsupportedOperationError
from perper.stream.base import IntKeyVirtualStream, apply_offsets

if TYPE_CHECKING:
    from perper.dataset.base import VirtualDataset


class VirtualDatasetStream(IntKeyVirtualStream[Any]):
    """The rows of a dataset in the order of their keys.

    Every enumeration has its own position. Published rows are read straight
    from the storage, without the process that produced them. A missing range is
    filled on the way, and rows are given only as far as the coverage is proven.
    """

    def __init__(
        self,
        dataset: VirtualDataset,
        version: int | None = None,
        snapshot: _core.Snapshot | None = None,
        *,
        pin: bool = True,
        input_versions: Mapping[str, int] | None = None,
    ) -> None:
        self.dataset = dataset
        self.version = version
        self._pins = pin
        self._input_versions = dict(input_versions or {})
        # Holds a pinned version, so that its files are not cleaned up.
        self._pinned = snapshot
        self._offsets = dataset._offsets

    def __getstate__(self):
        # The pin of a version belongs to the process that holds it.
        return {**self.__dict__, "_pinned": None}

    @property
    def schema(self):
        return self.dataset.schema

    def _lift_offsets(self):
        if not self._offsets:
            return [], self
        # The same rows, asked for with the stored keys.
        bare = copy.copy(self)
        bare._offsets, bare._pinned = [], self._pinned
        return self._offsets, bare

    async def _snapshot(self) -> _core.Snapshot | None:
        # Without a pin the version may be gone since the last time.
        if self.version is None or not self._pins:
            return await self.dataset._snapshot(self.version, pins=self._pins)
        if self._pinned is None:
            self._pinned = await self.dataset._snapshot(self.version)
        return self._pinned

    async def enumerate_range_batched(self, from_key, to_key, cancellation_token=None):
        wanted = apply_offsets(self._offsets, from_key, to_key)
        if wanted is None:
            return
        async with closing(self._batches(*wanted)) as batches:
            async for batch in batches:
                yield _frames.batch_to_frame(batch.rows, self.dataset._descriptor.key_column)

    async def _batches(self, next_key: int, last_key: int):
        """The published batches of stored keys, as they get ready."""
        dataset = self.dataset
        await dataset.initialize()
        request = None
        try:
            while True:
                snapshot = await self._snapshot()
                input_versions = dataset._checked_roles(self._input_versions)
                gaps = dataset._gaps_of(snapshot, next_key, last_key, input_versions)
                readable = gaps[0][0] - 1 if gaps else last_key
                if snapshot is not None and readable >= next_key:
                    partitions = dataset._partitions(snapshot)
                    scan = snapshot.read_batches(
                        next_key,
                        readable,
                        partitions,
                        input_versions=input_versions,
                        batch_rows=self.batch_rows,
                        reuse_downloads=True,
                    )
                    async with closing(scan) as batches:
                        async for batch in batches:
                            yield batch
                    next_key = readable + 1
                if not gaps:
                    return
                if self.version is not None or input_versions or not self._pins:
                    version = self.version if snapshot is None else snapshot.version
                    raise dataset._uncovered(gaps[0], version, input_versions)
                if request is None:
                    request = await dataset._open_request(gaps[0], next_key, last_key)
                else:
                    await request.progress()
        finally:
            if request is not None:
                await dataset._release(request)

    def enumerate_from(self, key, cancellation_token=None):
        """The stored records from ``key`` on and then the live ones, without a
        gap and without a repetition.

        Needs a backend that keeps live records. A stretch that is missing for
        good raises :class:`perper.live.GapError` where it is reached. Late
        records for keys that were already given are only logged here; the
        events of ``dataset.subscribe`` report both.
        """
        dataset = self.dataset
        if dataset._live_backend() is None:
            raise UnsupportedOperationError(
                f"the dataset '{dataset.id}' cannot continue from its history to live "
                "records here: give its backend a LiveConfig, or read the history with "
                "enumerate_range and the live records with enumerate_live"
            )
        self._check_live()
        return self._follow(key, cancellation_token)

    def _check_live(self) -> None:
        if not self._pins:
            raise UnsupportedOperationError(
                f"live records of the dataset '{self.dataset.id}' need a running source, "
                "which pin=False forbids: read with enumerate_range"
            )
        if self._input_versions:
            raise UnsupportedOperationError(
                f"live records of the dataset '{self.dataset.id}' are not computed from fixed "
                "versions of its inputs: read with enumerate_range"
            )

    async def _follow(self, key, cancellation_token):
        from perper.live import events

        async with await self.dataset.subscribe(key) as subscription:
            found = subscription
            if cancellation_token is not None:
                found = until_cancelled(subscription, cancellation_token)
            async for event in found:
                if isinstance(event, events.Rows):
                    for row in event.rows:
                        yield row
                elif isinstance(event, (events.Gap, events.Uncaptured)):
                    raise events.GapError(event)
                elif isinstance(event, events.Invalidated):
                    logging.getLogger("perper.live").warning(
                        "the dataset %r has late records that a reader has passed: %s",
                        self.dataset.id,
                        event,
                    )

    async def enumerate_live(self, cancellation_token=None):
        """The live records of the source from now on. All readers share the
        source if the backend keeps live records. Otherwise each reader has one
        of its own, and nothing is stored."""
        self._check_live()
        producer = self.dataset._producer
        if producer is None:
            raise MissingProducerError(
                f"this process has no code for the live input of '{self.dataset.id}'"
            )
        if not producer.traits.has_live:
            raise UnsupportedOperationError(
                f"the source of the dataset '{self.dataset.id}' has no live input"
            )
        if self.dataset._live_backend() is not None:
            async with closing(self._follow(None, cancellation_token)) as rows:
                async for row in rows:
                    yield row
            return
        await self.dataset.initialize()
        worker = producer.create_worker()
        worker.context = WorkerContext(from_key=None, to_key=None)
        stop = worker.context.cancellation_event
        try:
            await worker._initialize()
            async with closing(worker._retrieve_live(stop)) as items:
                async for item in items:
                    if isinstance(item, LiveRows):
                        item = item.rows
                    if isinstance(item, tuple):
                        yield item
                    else:
                        for row in _frames.item_rows(item):
                            yield row
        finally:
            stop.set()
            await worker._close()
