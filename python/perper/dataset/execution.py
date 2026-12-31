"""One attempt to compute a part, wherever it runs.

The attempt pins the inputs, reads the source, writes the files and hands them
to a :class:`Desk`. The desk decides whether they are still needed and publishes
them. It is a run in this process or, for a worker elsewhere, the coordinator.
"""

from __future__ import annotations

import asyncio
import itertools
from collections import deque
from collections.abc import AsyncIterator
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, Protocol

from perper import _core, _frames
from perper._aio import closing, end_tasks
from perper.dataset.stream import VirtualDatasetStream
from perper.dataset.worker import DEFAULT_PARTITION, VirtualDatasetWorker, WorkerContext
from perper.errors import ConfigurationError, PerperError

if TYPE_CHECKING:
    import pyarrow as pa

    from perper.dataset.base import VirtualDataset

#: How many rows may wait between a source and the writer.
_FEED_ROWS = 65_536
#: How many rows may be read before every column has shown its type.
_INFERENCE_ROWS = 65_536

#: The pinned inputs of a part by role: the stream, its version and the keys.
Provenance = dict[str, tuple[_core.LogicalStreamId, int, list[_core.Interval]]]
#: The last complete key, the position of the source and the artifacts.
Proof = tuple[int, str | None, tuple[_core.ArtifactRef, ...]]


class SourceFailure(Exception):
    """Marks an error as one of the source. The error is the ``__cause__``."""


class WorkerLost(Exception):
    """The process of a worker is gone. The source itself has not failed."""


@dataclass(frozen=True)
class Task:
    """What an attempt has to compute."""

    attempt: _core.AttemptId
    from_key: int
    to_key: int
    start: _core.StartState
    #: The name of the writer that protects the files.
    writer: str


class Desk(Protocol):
    """Whoever gave an attempt out."""

    @property
    def schema(self) -> pa.Schema | None:
        """The columns, once they are known."""

    def check(self) -> None:
        """Stops the attempts nobody needs any more."""

    def watch(self, attempt: _core.AttemptId, writer: _core.BatchWriter) -> None:
        """Shows the writer of an attempt, for the measurements."""

    async def open_table(self, schema: pa.Schema | None) -> pa.Schema | None:
        """Makes the table with these columns, unless it exists. Returns those
        it has, or ``None`` when neither side knows any."""

    async def accept(self, attempt: _core.AttemptId, submission: _core.Submission) -> None:
        """Publishes what an attempt has written, if somebody still needs it."""

    async def hold_empty(self, task: Task, provenance: Provenance, proofs: list[Proof]) -> None:
        """Keeps a part without rows until the columns are known. Then
        :func:`write_empty` writes it, with everything that was proven."""


async def execute(
    dataset: VirtualDataset,
    desk: Desk,
    worker: VirtualDatasetWorker,
    task: Task,
    stop: asyncio.Event,
) -> None:
    """Computes a part and publishes it as it gets ready."""
    inputs, provenance = await _pin_inputs(dataset, task.from_key, task.to_key)
    feed = _Feed()
    worker.context = WorkerContext(
        from_key=task.from_key,
        to_key=task.to_key,
        inputs=inputs,
        start=task.start,
        cancellation_event=stop,
        prove=feed.prove,
        artifacts=dataset.artifacts,
        dataset=dataset,
    )
    # Cancels this attempt when it was for nobody else.
    desk.check()
    source = asyncio.ensure_future(_retrieve(worker, task, feed))
    try:
        await _store(dataset, desk, task, provenance, feed, source)
    finally:
        await end_tasks(source)


async def open_writer(
    dataset: VirtualDataset, schema: pa.Schema, task: Task, provenance: Provenance
) -> _core.BatchWriter:
    """The writer of the files of one attempt."""
    writer = _core.BatchWriter(
        dataset.storage,
        dataset.stream_id,
        schema,
        task.attempt,
        writer=task.writer,
        key_column=_frames.KEY,
        publish=dataset.publish_config,
    )
    await writer.assign(
        DEFAULT_PARTITION,
        _core.computation_scope(dataset.stream_id, DEFAULT_PARTITION),
        task.from_key,
        task.to_key,
        inputs=provenance,
    )
    return writer


async def write_empty(
    dataset: VirtualDataset,
    schema: pa.Schema,
    task: Task,
    provenance: Provenance,
    proofs: list[Proof],
) -> list[_core.Submission]:
    """A part without rows, written like every other one."""
    writer = await open_writer(dataset, schema, task, provenance)
    await _write(writer, schema, task, [("proof", proof) for proof in proofs])
    submissions, _ = await writer.finish()
    return submissions


async def create_worker(dataset: VirtualDataset) -> VirtualDatasetWorker:
    """A ready instance of the source."""
    try:
        worker = dataset._producer.create_worker()
        await worker._initialize()
    except Exception as error:
        raise SourceFailure from error
    return worker


async def read_again(
    dataset: VirtualDataset, from_key: int, to_key: int, stop: asyncio.Event
) -> AsyncIterator[Any]:
    """What the source gives for some keys, whether they are published or not."""
    inputs, _ = await _pin_inputs(dataset, from_key, to_key)
    worker = await create_worker(dataset)
    worker.context = WorkerContext(
        from_key=from_key,
        to_key=to_key,
        inputs=inputs,
        cancellation_event=stop,
        artifacts=dataset.artifacts,
        dataset=dataset,
    )
    try:
        async with closing(worker._retrieve_range(from_key, to_key)) as items:
            async for item in items:
                yield item
    finally:
        await worker._close()


class _Feed:
    """The items and proofs of a worker in their order, with a bounded size."""

    def __init__(self) -> None:
        self._entries: deque[tuple[str, Any]] = deque()
        self._rows = 0
        self._filled = asyncio.Event()
        self._drained = asyncio.Event()

    async def put(self, item: Any) -> None:
        while self._rows >= _FEED_ROWS:
            self._drained.clear()
            await self._drained.wait()
        self._rows += 1 if isinstance(item, tuple) else len(item)
        self._entries.append(("rows", item))
        self._filled.set()

    def prove(
        self,
        through_key: int,
        source_position: str | None,
        artifacts: tuple[_core.ArtifactRef, ...] = (),
    ) -> None:
        if self._entries and self._entries[-1][0] == "proof" and not self._entries[-1][1][2]:
            # A later proof includes the earlier one, but not its artifacts.
            self._entries.pop()
        self._entries.append(("proof", (through_key, source_position, artifacts)))
        self._filled.set()

    def end(self) -> None:
        self._entries.append(("end", None))
        self._filled.set()

    async def take(self, timeout: float | None) -> list[tuple[str, Any]]:
        """Everything that waits. Empty when nothing came within the time."""
        try:
            async with asyncio.timeout(timeout):
                await self._filled.wait()
        except TimeoutError:
            return []
        self._filled.clear()
        entries = _join_rows(self._entries)
        self._entries.clear()
        self._rows = 0
        self._drained.set()
        return entries


def _join_rows(entries: deque[tuple[str, Any]]) -> list[tuple[str, Any]]:
    """Makes one frame of single records that follow each other."""
    joined: list[tuple[str, Any]] = []
    for is_record, group in itertools.groupby(
        entries, lambda entry: entry[0] == "rows" and isinstance(entry[1], tuple)
    ):
        if is_record:
            rows = [item for _, item in group]
            joined.append(("rows", _frames.rows_to_frame(rows)))
        else:
            joined.extend(group)
    return joined


async def _pin_inputs(
    dataset: VirtualDataset, from_key: int, to_key: int
) -> tuple[dict[str, VirtualDatasetStream], Provenance]:
    """Fills the needed range of every input and fixes its version."""
    producer = dataset._producer
    ranges = producer.input_ranges(from_key, to_key)
    inputs, provenance = {}, {}
    for role, source in producer.inputs.items():
        needed = ranges.get(role, (from_key, to_key))
        await source.ensure_data(*needed)
        stored = source._stored_range(*needed)
        snapshot = await source._snapshot()
        if stored is None or snapshot is None:
            raise ConfigurationError(
                f"nothing is left of the range {list(needed)} of the input '{role}'"
            )
        inputs[role] = VirtualDatasetStream(source, snapshot.version, snapshot)
        used = [_core.Interval(*stored)]
        provenance[role] = (source.stream_id, snapshot.version, used)
    return inputs, provenance


async def _store(
    dataset: VirtualDataset,
    desk: Desk,
    task: Task,
    provenance: Provenance,
    feed: _Feed,
    source: asyncio.Future[None],
) -> None:
    """Writes what the source gives."""
    writer: _core.BatchWriter | None = None
    schema: pa.Schema | None = None
    held: list[tuple[str, Any]] = []
    is_waiting_for_proof = False
    try:
        while True:
            timeout = None
            if writer is not None and not is_waiting_for_proof:
                timeout = await writer.time_to_deadline()
            entries = await feed.take(timeout)
            desk.check()
            has_ended = bool(entries) and entries[-1][0] == "end"
            if has_ended:
                entries.pop()
            if writer is None:
                held += entries
                schema = await know_columns(dataset.id, desk, held, has_ended)
                if schema is None:
                    if not has_ended:
                        continue
                    await source
                    proofs = [item for kind, item in held if kind == "proof"]
                    await desk.hold_empty(task, provenance, proofs)
                    return
                writer = await open_writer(dataset, schema, task, provenance)
                desk.watch(task.attempt, writer)
                entries, held = held, []
            await _write(writer, schema, task, entries)
            submission = await writer.poll()
            if submission is not None:
                await desk.accept(task.attempt, submission)
            # The time is over, but only a proof allows a publication.
            is_waiting_for_proof = submission is None and timeout == 0
            if has_ended:
                await source
                submissions, _ = await writer.finish()
                for submission in submissions:
                    await desk.accept(task.attempt, submission)
                return
    except Exception as error:
        if writer is not None:
            await _save_proven(writer, desk, task, error)
        raise


async def _save_proven(
    writer: _core.BatchWriter, desk: Desk, task: Task, error: Exception
) -> None:
    """Publishes the complete keys before the failure."""
    try:
        submissions, _ = await writer.stop()
        for submission in submissions:
            await desk.accept(task.attempt, submission)
    except PerperError as second:
        error.add_note(f"what was complete could not be published either: {second}")


async def know_columns(
    dataset_id: str, desk: Desk, held: list[tuple[str, Any]], has_ended: bool
) -> pa.Schema | None:
    """Makes the table when the first rows show its columns."""
    if desk.schema is not None:
        return desk.schema
    rows = [item for kind, item in held if kind == "rows" and len(item)]
    schema = await desk.open_table(_frames.infer_schema(rows))
    if schema is not None:
        return schema
    if rows and (has_ended or sum(map(len, rows)) >= _INFERENCE_ROWS):
        raise ConfigurationError(
            f"a column of the dataset '{dataset_id}' has only missing "
            "values, so its type is unknown: declare the schema"
        )
    return None


async def _write(
    writer: _core.BatchWriter, schema: pa.Schema, task: Task, entries: list[tuple[str, Any]]
) -> None:
    for kind, item in entries:
        if kind == "proof":
            through_key, position, artifacts = item
            await writer.prove(
                DEFAULT_PARTITION,
                through_key,
                source_position=position,
                artifacts=list(artifacts),
            )
            continue
        for batch in _frames.to_batches(item, schema):
            await writer.push(DEFAULT_PARTITION, batch)
            # The keys are in order, so all before the last one are complete.
            last_key = batch.column(0)[-1].as_py()
            if last_key > task.from_key:
                await writer.prove(DEFAULT_PARTITION, last_key, through_included=False)


async def _retrieve(worker: VirtualDatasetWorker, task: Task, feed: _Feed) -> None:
    try:
        async with closing(worker._retrieve_range(task.from_key, task.to_key)) as items:
            async for item in items:
                last_key = _frames.last_key(item)
                if last_key is not None:
                    await feed.put(item)
                    worker.context._saw_row(last_key)
    except Exception as error:
        raise SourceFailure from error
    finally:
        feed.end()
