"""Datasets that a stream fills."""

from __future__ import annotations

from collections.abc import Mapping
from functools import partial
from typing import TYPE_CHECKING, Any

from perper import _frames
from perper._aio import closing
from perper._core import PublishConfig, Storage, StorageConfig
from perper.backend import Backend
from perper.dataset.base import VirtualDataset, resolve_version
from perper.dataset.stream import VirtualDatasetStream
from perper.dataset.worker import (
    Producer,
    VirtualDatasetWorker,
    WorkerTraits,
    resolve_params,
)
from perper.stream.base import VirtualStream

if TYPE_CHECKING:
    import pyarrow as pa


class StreamWorker(VirtualDatasetWorker):
    """Reads the wrapped stream itself, never its stored results."""

    def __init__(self, dataset_id: str, stream: VirtualStream[int, Any]) -> None:
        super().__init__(dataset_id, {})
        self._stream = stream

    async def _retrieve_range(self, from_key, to_key):
        stream = self._stream
        # Single records are not held back to fill a batch.
        read = stream.enumerate_range_batched if stream._reads_batches else stream.enumerate_range
        async with closing(read(from_key, to_key)) as items:
            async for item in items:
                yield item

    async def _retrieve_live(self, cancellation_event):
        async with closing(self._stream.enumerate_live(cancellation_event)) as items:
            async for item in items:
                yield item


class StreamDatasetStream(VirtualDatasetStream):
    """The stored results of a stream, which can also continue to live records."""

    def enumerate_from(self, key, cancellation_token=None):
        """The records of the stream itself, computed anew and not stored."""
        self._check_live()
        dataset = self.dataset
        stream = dataset.stream if self._offsets else dataset._bare_stream
        return stream.enumerate_from(key, cancellation_token)


class VirtualStreamDataset(VirtualDataset):
    """The stored results of a stream.

    A missing range is divided by the ``split_range`` of the stream, once, and
    each part is read directly from the stream. An offset applies to the whole
    request before that, so the stored keys are those of the input.
    """

    def __init__(
        self,
        stream: VirtualStream[int, Any],
        id: str,
        *,
        version: str | None = None,
        params: Mapping[str, Any] | None = None,
        schema: pa.Schema | None = None,
        schema_version: str = "1",
        inputs: Mapping[str, VirtualDataset] | None = None,
        storage: Storage | StorageConfig | None = None,
        publish_config: PublishConfig | None = None,
        namespace: str = "default",
        backend: Backend | None = None,
        retention: float | None = None,
    ) -> None:
        """``id``, ``version``, ``params`` and ``inputs`` identify the results.

        A stream made of functions cannot be compared with another one. So
        change the ``version`` when the computation changes, and name in
        ``params`` every value it depends on. ``schema`` is needed only when no
        rows show it, for example when the first range is empty.
        """
        if not isinstance(stream, VirtualStream):
            raise TypeError(f"expected a VirtualStream, got {type(stream).__name__}")
        self.stream = stream
        self._offsets, source = stream._lift_offsets()
        self._bare_stream = source
        schema = source.schema if schema is None else schema
        producer = Producer(
            split=source.split_range,
            create_worker=partial(StreamWorker, id, source),
            traits=WorkerTraits(split_takes_params=False, has_history=True, has_live=True),
            schema=None if schema is None else _frames.normalize_schema(schema),
            inputs=dict(inputs or {}),
        )
        self._define(
            producer,
            id=id,
            version=resolve_version(id, None, version),
            schema_version=schema_version,
            params=resolve_params(None, None, params),
            private=(),
            namespace=namespace,
            storage=storage,
            publish_config=publish_config,
            backend=backend,
            retention=retention,
        )

    def to_stream(
        self,
        *,
        version: int | None = None,
        pin: bool = True,
        input_versions: Mapping[str, int] | None = None,
    ) -> VirtualStream[int, Any]:
        kind = StreamDatasetStream if version is None else VirtualDatasetStream
        return kind(self, version, pin=pin, input_versions=input_versions)
