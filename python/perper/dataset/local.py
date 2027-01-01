"""Filling of datasets inside this process.

One run per dataset owns the right to publish. The Rust coordinator decides
which keys are free, so requests that overlap share the work. A run exists only
while somebody waits for it.

A run lives on the event loop of its first client. Clients on other loops send
their calls there. When that loop ends, they move to a new run of their own.
"""

from __future__ import annotations

import asyncio
import copy
import hashlib
import itertools
import logging
import os
import threading
import time
import uuid
import weakref
from collections import Counter, defaultdict
from collections.abc import Callable, Collection, Coroutine, Iterable, Mapping
from dataclasses import replace
from typing import TYPE_CHECKING, Any, NoReturn

from perper import _core, _frames
from perper._aio import closing, end_tasks
from perper.backend import refuse_actor
from perper.dataset.earlier import EarlierFill, ServiceFiles
from perper.dataset.execution import (
    Proof,
    Provenance,
    SourceFailure,
    Task,
    WorkerLost,
    create_worker,
    execute,
    write_empty,
)
from perper.dataset.maintenance import MaintenanceConfig, Upkeep
from perper.dataset.measures import Measures, writer_stats
from perper.dataset.notices import NOTICES
from perper.dataset.worker import DEFAULT_PARTITION, LiveShard
from perper.errors import (
    ConfigurationError,
    ConflictingContentError,
    CoordinatorError,
    FactChangedError,
    FencedError,
    InvalidInputError,
    PerperError,
    RetrievalError,
    SplitRangeError,
    StorageError,
    UncoveredError,
)
from perper._frames import int_key
from perper.live.config import LiveConfig
from perper.live.events import (
    Gap,
    Losses,
    add_gap,
    fact_name,
    fills_among,
    gaps_among,
    partitions_of,
)
from perper.live.hub import (
    LiveHub,
    LiveRest,
    LiveTerms,
    ShardReport,
    covered_parts,
    joined_facts,
    live_role,
    private_client,
)
from perper.live.identity import row_names
from perper.live.link import LinkLost

if TYPE_CHECKING:
    import pyarrow as pa

    from perper.dataset.base import VirtualDataset


def _log() -> logging.Logger:
    # Not at the import, which must not change the logging of the program.
    return logging.getLogger("perper.dataset")


#: The attempts that add late rows, apart from those of the coordinator, of live
#: capture and of the maintenance.
LATE_ATTEMPTS = 1 << 41
#: What live captures still have to do, see :class:`perper.live.hub.LiveRest`, by
#: the table and who captures it: a run and the attempt in it. Runs of one table can
#: have the same attempts. It outlives the runs and their backends.
_RESTS: dict[tuple[Any, Any], LiveRest] = {}
#: Held for every change of it. The backends can be in several threads.
_RESTS_LOCK = threading.Lock()
#: How long, in seconds, a client waits before it checks that the loop of its run
#: still turns.
_LOOP_CHECK = 1.0


class LocalBackend:
    """Computes missing history with workers in this process.

    ``max_workers`` limits the parts of one dataset that run at the same time.
    Clients share the work also from several event loops and threads. The source
    then runs on the loop of the client that came first.
    Another process that fills the same dataset takes the right to publish over,
    and the requests here then end with a :class:`perper.errors.FencedError`. When the
    storage was out of reach for so long that unpublished files are not protected any
    more, they end with a :class:`perper.errors.LeaseLostError`, and the next ones do
    the rest.
    """

    def __init__(self, max_workers: int = 4, live: LiveConfig | None = None) -> None:
        """With ``live`` the records of live sources are kept and shared, see
        :class:`perper.live.LiveConfig`."""
        if max_workers < 1:
            raise ConfigurationError("max_workers must be positive")
        self._max_workers = max_workers
        self.live = live
        # The event loop of a run owns it. A strong reference from here would keep
        # a loop that was dropped in the middle of its work.
        self._runs: weakref.WeakValueDictionary[Any, _Run] = weakref.WeakValueDictionary()
        self._guard = threading.Lock()
        # The measurements of each dataset, over all of its runs.
        self._measures: dict[Any, Measures] = {}
        # The live roles of each dataset that others have taken over. They are not claimed
        # again from here, or two processes would take them from each other forever.
        self._lost: dict[Any, dict[str, FencedError]] = {}

    async def open_request(
        self, dataset: VirtualDataset, from_key: int, to_key: int
    ) -> _LocalRequest | _DistantRequest:
        request = await self.submit(dataset, from_key, to_key, lambda: not dataset._is_closed)
        if request.run.is_here:
            return request
        return _DistantRequest(self, dataset, request)

    async def submit(
        self,
        dataset: VirtualDataset,
        from_key: int,
        to_key: int,
        is_wanted: Callable[[], bool],
        given_up: _Run | None = None,
    ) -> _LocalRequest:
        """Hands a request to the run of the dataset, on whichever loop it is.

        A run that begins takes the table over. So a client that has closed
        meanwhile gets an error, also between the attempts, and a loop that
        stands still is given up only after some time.
        """
        while True:
            if not is_wanted():
                raise _closed_early(dataset, (from_key, to_key))
            run = self._run_of(dataset, given_up)
            request = _LocalRequest(run, from_key, to_key, is_wanted)
            try:
                if await run.call(run.submit, request):
                    return request
            except _LoopEnded:
                # Perhaps it was taken, and only the answer is missing.
                run.forget(request)
                given_up = run
            except asyncio.CancelledError:
                run.forget(request)
                raise

    def _run_of(self, dataset: VirtualDataset, given_up: _Run | None) -> _Run:
        key = (dataset.storage.location, dataset.stream_id)

        def remove(run: _Run) -> None:
            with self._guard:
                if self._runs.get(key) is not run:
                    return
                del self._runs[key]
                # Without a new owner the table still belongs to the run before.
                if not run.has_taken_over and earlier is not None and earlier.may_go_on:
                    self._runs[key] = earlier

        with self._guard:
            earlier = self._runs.get(key)
            if earlier is not None and (
                earlier.is_alive or (earlier.may_go_on and earlier is not given_up)
            ):
                return earlier
            measures = self._measures.setdefault(key, Measures())
            run = self._runs[key] = self._new_run(dataset, remove, measures)
            run.lost = self._lost.setdefault(key, {})
            return run

    def _new_run(
        self, dataset: VirtualDataset, on_closed: Callable[[_Run], None], measures: Measures
    ) -> _Run:
        return _Run(dataset, self._max_workers, on_closed, measures)

    @property
    def is_idle(self) -> bool:
        """Whether nothing runs for any dataset, and nothing waits in this process
        for the next live capture of one that this backend has worked for."""
        return not self._runs and not any(table in self._measures for table, _ in list(_RESTS))

    async def _serve(self, dataset: VirtualDataset, method: str, *args: Any) -> tuple[_Run, Any]:
        """Calls a method of the run that may publish the dataset. The method
        may be repeated when the loop of the run ends in the middle of it."""
        given_up = None
        while True:
            run = self._run_of(dataset, given_up)
            try:
                is_done, result = await run.call(run.serve, method, *args)
            except _LoopEnded:
                given_up = run
                continue
            if is_done:
                return run, result

    async def open_live(self, dataset: VirtualDataset, lease: str) -> list[_LocalLink]:
        client = private_client(dataset)
        client._backend = self
        run, hub = await self._serve(dataset, "join_live", client, self.live, lease)
        return [_LocalLink(run, hub)]

    async def add_late(
        self,
        dataset: VirtualDataset,
        partition: str,
        item: Any,
        name: str,
        facts: Mapping[str, str | None],
        filled: Gap | None = None,
    ) -> int:
        _, version = await self._serve(dataset, "add_late", partition, item, name, facts, filled)
        return version

    async def maintain(
        self, dataset: VirtualDataset, config: MaintenanceConfig
    ) -> dict[str, Any]:
        _, report = await self._serve(dataset, "maintain", config)
        return report

    async def status(self, dataset: VirtualDataset) -> dict[str, Any]:
        """What is going on now, and the counters since this backend exists."""
        key = (dataset.storage.location, dataset.stream_id)
        with self._guard:
            run = self._runs.get(key)
            measures = self._measures.get(key) or Measures()
        if run is not None:
            try:
                return await run.call(run.status)
            except _LoopEnded:
                pass
        return idle_status(measures)

    async def wait_published(self, dataset: VirtualDataset, seen: Any) -> Any:
        """Returns after the next publication of this process. What it returns
        is the ``seen`` of the next call. ``None`` stands for nothing seen."""
        return await NOTICES.wait((dataset.storage.location, dataset.stream_id), seen)

    def actor_stream(self, stream: Any, **options: Any) -> NoReturn:
        raise refuse_actor(stream)


class _LoopEnded(Exception):
    """The event loop of a run does not turn any more."""


class _LocalLink:
    """A subscriber's way to a hub, also from another event loop."""

    def __init__(self, run: _Run, hub: LiveHub) -> None:
        self._run = run
        self._hub = hub
        self.partitions = hub.partitions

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
        await self._call("give_back", lease)

    async def _call(self, method: str, *args: Any) -> Any:
        try:
            return await self._run.call(getattr(self._hub, method), *args)
        except _LoopEnded as error:
            raise LinkLost("the event loop of the live source has ended") from error


def _closed_early(dataset: VirtualDataset, keys: tuple[int, int]) -> PerperError:
    return PerperError(
        f"the client of the dataset '{dataset.id}' was closed before {list(keys)} was complete"
    )


class _LocalRequest:
    """One client's interest in a range. Used on the loop of the run only."""

    def __init__(
        self, run: _Run, from_key: int, to_key: int, is_wanted: Callable[[], bool]
    ) -> None:
        self.run = run
        self._is_wanted = is_wanted
        #: Set by the client, on whatever loop it is.
        self.is_given_up = False
        self.number = run.new_number()
        self.range = (from_key, to_key)
        self._changed = asyncio.Event()
        self._begin = time.monotonic()
        #: How long the first ready keys took.
        self.first_ready_seconds: float | None = None
        self._is_complete = False
        self._failure: BaseException | None = None

    @property
    def is_wanted(self) -> bool:
        return not self.is_given_up and self._is_wanted()

    @property
    def is_settled(self) -> bool:
        return self._is_complete or self._failure is not None

    def advance(self) -> None:
        if self.first_ready_seconds is None:
            self.first_ready_seconds = time.monotonic() - self._begin
            self.run.measures.first_ready_seconds = self.first_ready_seconds
        self._changed.set()

    def complete(self) -> None:
        self.advance()
        self._is_complete = True
        self._changed.set()

    def fail(self, failure: BaseException) -> None:
        if not self.is_settled:
            self._failure = failure
            self._changed.set()

    async def progress(self) -> None:
        await self._changed.wait()
        if self._failure is not None:
            raise self._failure
        if not self._is_complete:
            self._changed.clear()

    async def wait(self) -> None:
        while not self._is_complete:
            await self.progress()
        await self.run.settle_catalog()

    async def close(self) -> None:
        await self.run.withdraw(self)


class _DistantRequest:
    """The interest of a client on another event loop than that of the run."""

    def __init__(
        self, backend: LocalBackend, dataset: VirtualDataset, request: _LocalRequest
    ) -> None:
        self._backend = backend
        self._dataset = dataset
        self._request = request
        self._is_closed = False

    async def progress(self) -> None:
        # After a move the caller looks at the storage again, as after progress.
        await self._ask("progress")

    async def wait(self) -> None:
        while not await self._ask("wait"):
            pass

    async def close(self) -> None:
        self._is_closed = True
        self._request.is_given_up = True
        await self._close(self._request)

    async def _ask(self, method: str) -> bool:
        """Calls the request where it lives, or moves it when this is over."""
        request = self._request
        try:
            await request.run.call(getattr(request, method))
            return True
        except _LoopEnded:
            request.run.forget(request)
        # The closed state counts up to the moment when a new run takes the table
        # over, which would shut out the run that may go on elsewhere.
        self._request = await self._backend.submit(
            self._dataset, *request.range, self._is_wanted, request.run
        )
        if not self._is_wanted():
            await self._close(self._request)
            raise _closed_early(self._dataset, request.range)
        return False

    def _is_wanted(self) -> bool:
        return not self._is_closed and not self._dataset._is_closed

    async def _close(self, request: _LocalRequest) -> None:
        if request.is_settled:
            return  # The run has forgotten it, and its loop may have ended.
        try:
            await request.run.call(request.close)
        except _LoopEnded:
            request.run.forget(request)


def _keep_rest(key: tuple[Any, Any], rest: LiveRest) -> None:
    if rest == LiveRest():
        _RESTS.pop(key, None)
    else:
        _RESTS[key] = rest


def _take_rests(key: tuple[Any, Any], partitions: Collection[str]) -> LiveRest:
    """Gives a new hub what earlier ones have left of its partitions. It stays here until the
    hub says what is done of it: a lost one may have taken it over from others before. What
    is of other partitions stays where it is. After an error nothing has changed."""
    with _RESTS_LOCK:
        found = {k: rest.divided(partitions) for k, rest in _RESTS.items() if k[0] == key[0]}
        own = [mine for mine, _ in found.values()]
        spans = {span for rest in own for span in rest.spans}
        taken = LiveRest(tuple(sorted(spans)), joined_facts(*(rest.facts for rest in own)))
        taken = taken.shortened()
        for before, (_, others) in found.items():
            _keep_rest(before, others)
        _keep_rest(key, taken)
    return taken


class _Run:
    """The filling of one dataset while somebody needs it."""

    def __init__(
        self,
        dataset: VirtualDataset,
        max_workers: int,
        on_closed: Callable[[_Run], None],
        measures: Measures,
    ) -> None:
        self._loop = asyncio.get_running_loop()
        self._has_lost_loop = False
        self._dataset = dataset
        self._producer = dataset._producer
        self._storage = dataset.storage
        self._stream_id = dataset.stream_id
        self._scope = _core.computation_scope(self._stream_id, DEFAULT_PARTITION)
        self._max_workers = 1 if self._producer.traits.is_sequential else max_workers
        #: How often in a row a part may lose its worker.
        self._max_losses = 3
        #: The name under which the table is taken over.
        self._name = f"local-{os.getpid()}-{id(self)}"
        self._on_closed = on_closed

        self._start: asyncio.Future[None] | None = None
        self._opening: asyncio.Future[None] | None = None
        self._coordinator: _core.Coordinator | None = None
        self.has_taken_over = False
        #: Protects the files of all attempts, wherever they run.
        self._writer: _core.WriterLease | None = None
        self._publisher: _core.Publisher | None = None
        self._schema: pa.Schema | None = None

        self._numbers = itertools.count(1)
        self._requests: dict[int, _LocalRequest] = {}
        self._arriving: set[_LocalRequest] = set()
        self._workers: set[asyncio.Task[None]] = set()
        self._attempts: dict[_core.AttemptId, tuple[asyncio.Event, asyncio.Task]] = {}
        # Attempts that found no rows while the columns were not known.
        self._empty: dict[_core.AttemptId, tuple[Task, Provenance, list[Proof]]] = {}
        # With the moment of its arrival.
        self._ready: list[tuple[_core.AttemptId, _core.Submission, float]] = []
        self._publishing = asyncio.Lock()
        # Whether the plan may count on files that a failed commit has left out.
        self._is_unsettled = False
        self._commits: set[asyncio.Task[None]] = set()
        # How often in a row a part has lost its worker.
        self._losses: Counter[_core.PartId] = Counter()
        #: The attempts whose files can be removed, if they are not published.
        self.ended_attempts: set[_core.AttemptId] = set()
        self.measures = measures
        self.counts = measures.counts
        self._writers: dict[_core.AttemptId, _core.BatchWriter] = {}
        # The numbers of the coordinator and the publisher that are counted.
        self._counted: Counter[str] = Counter()

        # What needs the right to publish besides the requests.
        self._keepers: set[Any] = set()
        self._live = None
        self._shards: _core.LiveAssignmentTable | None = None
        self._id = uuid.uuid4()
        #: The partitions that are captured here, and the claims of their roles.
        self._captured: set[str] = set()
        self._claims: dict[str, _core.RoleClaim] = {}
        #: Who has taken over which partition, also from the runs before.
        self.lost: dict[str, FencedError] = {}
        self._late_attempts = itertools.count(1)
        self._upkeep: Upkeep | None = None
        self._service: ServiceFiles | None = None

        self._retiring: asyncio.Future[list[Any]] | None = None
        self._closed = asyncio.Event()
        # Set when a request arrives or a worker ends.
        self._moved = asyncio.Event()

    # Calls from any event loop

    @property
    def is_here(self) -> bool:
        """Whether this is the loop of the run."""
        return self._loop is asyncio.get_running_loop()

    @property
    def is_alive(self) -> bool:
        """Whether the loop of the run still turns."""
        return not self._has_lost_loop and self._loop.is_running()

    @property
    def may_go_on(self) -> bool:
        """Whether the run is not over, though its loop may stand still."""
        return self._retiring is None and not self._has_lost_loop and not self._loop.is_closed()

    def new_number(self) -> int:
        return next(self._numbers)

    async def call(self, method: Callable[..., Coroutine[Any, Any, Any]], *args: Any) -> Any:
        """Runs a method of the run or of its requests on the loop of the run."""
        if self.is_here:
            return await method(*args)
        answer = self._send(method, *args)
        if answer is None:
            raise _LoopEnded
        waiting = asyncio.wrap_future(answer)
        try:
            while not waiting.done():
                await asyncio.wait({waiting}, timeout=_LOOP_CHECK)
                if not waiting.done() and not self._loop.is_running():
                    break
        finally:
            if not waiting.done():
                waiting.cancel()  # Reaches the method too.
        if waiting.cancelled():
            # Not by the caller. A loop that ends cancels its tasks. One that only
            # stands still may go on, and this run with it.
            if self._loop.is_running():
                self._has_lost_loop = True
            raise _LoopEnded
        return waiting.result()

    def forget(self, request: _LocalRequest) -> None:
        """Withdraws the request of a client on another loop, without waiting. A
        loop that stands still notices it when it goes on."""

        def withdraw() -> None:
            self._drop_unwanted()
            self._end_if_idle()

        request.is_given_up = True
        if not self.is_here:
            try:
                self._loop.call_soon_threadsafe(withdraw)
            except RuntimeError:
                pass  # The loop is closed.

    def _send(self, method: Callable[..., Coroutine[Any, Any, Any]], *args: Any) -> Any:
        work = method(*args)
        try:
            return asyncio.run_coroutine_threadsafe(work, self._loop)
        except RuntimeError:  # The loop is closed.
            work.close()
            return None

    # Requests

    async def submit(self, request: _LocalRequest) -> bool:
        """Takes a request. Returns false, after the end of the run, when it came
        too late."""
        if self._retiring is not None:
            await self._closed.wait()
            return False
        self._arriving.add(request)
        self._moved.set()
        try:
            while self._coordinator is None and request.is_wanted:
                await self._begin()
            while self._is_unsettled and request.is_wanted:
                async with self._publishing:
                    if self._is_unsettled:
                        await self._observe([])
            if not request.is_wanted:
                raise _closed_early(self._dataset, request.range)
            self._requests[request.number] = request
            try:
                outcome = self._coordinator.submit_request(request.number, *request.range)
                if outcome.disposition == "covered":
                    self._settle([request.number])
                self._split(outcome.split_requests)
                self._staff()
            except Exception as error:
                self._fail([request.number], lambda _, error=error: error)
                raise
            return True
        finally:
            self._arriving.discard(request)
            await self._retire_if_idle()

    async def serve(self, method: str, *args: Any) -> tuple[bool, Any]:
        """Calls a method that needs the right to publish. Returns false, after
        the end of the run, when it came too late."""
        if self._retiring is not None:
            await self._closed.wait()
            return False, None
        token = object()
        self._keepers.add(token)
        try:
            while self._coordinator is None:
                await self._begin()
            return True, await getattr(self, method)(*args)
        finally:
            self._keepers.discard(token)
            await self._retire_if_idle()

    async def _begin(self) -> None:
        if self._start is None:
            self._start = asyncio.ensure_future(self._prepare())
        await asyncio.shield(self._start)

    async def _prepare(self) -> None:
        """Takes the table over, unless its columns are not known yet."""
        snapshot = await self._dataset._history().snapshot()
        schema = self._producer.schema
        if schema is None and snapshot is not None:
            schema = snapshot.schema
        if not self._keepers and not any(request.is_wanted for request in self._arriving):
            self._start = None  # For whoever comes next.
            return
        self._writer = await _core.WriterLease.start(self._storage, self._stream_id)
        if schema is not None:
            await self._open_table(schema)
            snapshot = await self._publisher.snapshot()
            generation = self._publisher.generation
        else:
            # The first owner of a new table has the generation 1.
            generation = 1
        confirmed, version = _core.CoverageSet(), None
        if snapshot is not None:
            confirmed, version = snapshot.coverage(DEFAULT_PARTITION), snapshot.version
        self._coordinator = _core.Coordinator.recover(
            self._scope, DEFAULT_PARTITION, generation, confirmed, version
        )

    async def _open_table(self, schema: pa.Schema) -> None:
        self.has_taken_over = True  # Also when it fails, the outcome is open.
        self._publisher = await _core.Publisher.acquire(
            self._storage,
            self._writer,
            self._dataset._spec,
            schema,
            coordinator_id=self._name,
            key_column=_frames.KEY,
            private=self._dataset._private,
            publish=self._dataset.publish_config,
            retention=self._dataset.retention,
        )
        self._schema = schema

    async def withdraw(self, request: _LocalRequest) -> None:
        """Forgets a request and stops what nobody else needs."""
        # Whoever still waits would otherwise never hear of it again.
        failure = _closed_early(self._dataset, request.range)
        request.fail(failure)
        self._fail([request.number], lambda _: failure)
        # What nobody needs has ended when this returns. New work of others may
        # go on in the same workers and is not waited for.
        while self._workers and not self._requests and not self._arriving:
            self._moved.clear()
            await self._moved.wait()
        await self._retire_if_idle()

    def _settle(self, completed: list[int]) -> None:
        for number in completed:
            request = self._requests.pop(number, None)
            if request is not None:
                request.complete()

    def _fail(self, numbers: list[int], describe: Callable[[_LocalRequest], Any]) -> None:
        """Ends requests with an error and stops the work only they needed."""
        for number in numbers:
            request = self._requests.pop(number, None)
            if request is not None:
                request.fail(describe(request))
                outcome = self._coordinator.cancel_request(number)
                self._stop_attempts(outcome.released)

    def _fail_all(self, failure: BaseException) -> None:
        self._fail(list(self._requests), lambda _: failure)

    def _drop_unwanted(self) -> None:
        """Withdraws the requests of clients that have left without a word: their
        loop could not reach this one."""
        left = [number for number, request in self._requests.items() if not request.is_wanted]
        self._fail(left, lambda request: _closed_early(self._dataset, request.range))

    def _stop_attempts(self, released: _core.Released) -> None:
        for attempt in released.stopped_attempts:
            self._empty.pop(attempt, None)
            if attempt in self._attempts:
                stop, task = self._attempts[attempt]
                stop.set()
                task.cancel()

    def _end_if_idle(self) -> None:
        needed = self._requests or self._arriving or self._workers or self._keepers
        if self._retiring is None and not needed:
            # What has begun to change the table ends before the next run begins.
            # Its errors are already reported to whoever waited for it.
            cycle = None if self._upkeep is None else self._upkeep.running
            pending = {self._start, self._opening, cycle, *self._commits} - {None}
            self._count_plans()
            self._retiring = asyncio.gather(*pending, return_exceptions=True)
            # No task, because a loop that ends might never start it.
            self._retiring.add_done_callback(self._end_writer)

    async def _retire_if_idle(self) -> None:
        self._end_if_idle()
        if self._retiring is not None:
            await self._closed.wait()

    def _end_writer(self, ended: asyncio.Future[Any]) -> None:
        # Errors and clients may refer to the run for long, and its lease would be
        # renewed until they are gone.
        if self._writer is None:
            self._retire(ended)
            return
        try:
            released = self._writer.release()
        except BaseException:
            self._retire(ended)  # Nobody may wait for a run that cannot end.
            raise
        released.add_done_callback(self._retire)

    def _retire(self, ended: asyncio.Future[Any]) -> None:
        self._on_closed(self)
        self._closed.set()
        ended.result()  # The loop reports what was not expected.

    async def settle_catalog(self) -> None:
        """Waits until the dataset can be found by its name."""
        if self._publisher is None:
            return
        problem = await self._publisher.settle_catalog()
        if problem is not None:
            # The rows are safe, and the next publication repeats the entry.
            _log().warning(
                "the dataset %r is published but not listed in the catalog yet: %s",
                self._dataset.id,
                problem,
            )

    # Planning

    def _split(self, split_requests: list[_core.SplitRequest]) -> None:
        for free in split_requests:
            held = [request.reservation for request in self._coordinator.reservations()]
            if free.reservation not in held:
                continue  # The failure for an earlier range released it.
            cause = None
            self.counts["split_calls"] += 1
            try:
                found = self._producer.split(*free.free_range)
                parts = [(int_key(start), int_key(end)) for start, end in found]
                # Refuses keys of more than 64 bits before it changes anything.
                outcome = self._coordinator.apply_split(free.reservation, parts)
            except Exception as error:
                cause = error
                outcome = self._coordinator.fail_split(
                    free.reservation, f"{type(error).__name__}: {error}"
                )
            if outcome.failure is not None:
                failure = SplitRangeError(
                    f"split_range of the dataset '{self._dataset.id}' failed for "
                    f"{list(free.free_range)}: {outcome.failure}"
                )
                failure.__cause__ = cause
                self._fail(outcome.affected_requests, lambda _, error=failure: error)
            self._stop_attempts(outcome.released)

    def _staff(self) -> None:
        """Starts as many workers as there are parts for."""
        waiting = sum(
            part.attempt is None and bool(part.unfinished) for part in self._coordinator.parts()
        )
        for _ in range(min(waiting, self._max_workers - len(self._workers))):
            self._workers.add(asyncio.ensure_future(self._work()))

    # Work

    async def _work(self) -> None:
        """Computes one part after another, until none is left."""
        worker: Any = None
        try:
            while True:
                self._drop_unwanted()
                # A name of its own for every attempt: a part that waits for its
                # commit does not keep the worker from the next one.
                name = f"local-{next(self._numbers)}"
                limit = self._max_workers + len(self._empty)
                assignment = self._coordinator.assign_next_part(name, limit)
                if assignment is not None:
                    worker = await self._attempt(worker, assignment)
                elif worker is not None:
                    # Parts that come meanwhile find no free place, so look again.
                    ending, worker = worker, None
                    await self._close_worker(ending)
                elif not await self._settle_empty():
                    break
        except Exception as error:
            self._fail_all(error)
        finally:
            self._workers.discard(asyncio.current_task())
            self._moved.set()
            await self._retire_if_idle()

    async def _attempt(self, worker: Any, assignment: _core.Assignment) -> Any:
        """Runs one attempt. Returns the instance if it can be used again."""
        stop = asyncio.Event()
        keys = assignment.range.as_closed()
        part = Task(assignment.attempt, *keys, assignment.start, self._writer.id)

        async def run() -> None:
            nonlocal worker
            missing = await self._missing_inputs(part)
            if missing and worker is not None:
                # It would hold the resources that the inputs may need.
                ending, worker = worker, None
                await self._close_worker(ending)
            for source, needed in missing:
                await source.ensure_data(*needed)
            if worker is None:
                worker = await self._create_worker()
                self.counts["workers_started"] += 1
            self.counts["retrieve_range_calls"] += 1
            await self._compute(worker, part, stop)

        task = asyncio.ensure_future(run())
        self._attempts[assignment.attempt] = (stop, task)
        try:
            await asyncio.wait({task})
        finally:
            del self._attempts[assignment.attempt]
            if not task.done():
                stop.set()
                await end_tasks(task)
            writer = self._writers.pop(assignment.attempt, None)
            if writer is not None:
                self.measures.saw_writer(assignment.attempt, writer_stats(writer))
            self.measures.forget(assignment.attempt)
            self.ended_attempts.add(assignment.attempt)
        failure = None if task.cancelled() else task.exception()
        if not task.cancelled() and failure is None:
            return worker
        # An interrupted instance may hold a half finished state.
        if worker is not None:
            await self._close_worker(worker)
        if isinstance(failure, WorkerLost):
            await self._assign_again(assignment, failure)
        elif failure is not None:
            self._report_failure(assignment, failure)
        return None

    # A worker is an instance of the source here and holds nothing that others
    # wait for. A run whose workers live elsewhere replaces these five.

    async def _missing_inputs(self, task: Task) -> list[tuple[VirtualDataset, tuple[int, int]]]:
        """The inputs to fill before a part gets a worker. The attempt itself
        fills the others."""
        return []

    async def _create_worker(self) -> Any:
        return await create_worker(self._dataset)

    async def _compute(self, worker: Any, task: Task, stop: asyncio.Event) -> None:
        await execute(self._dataset, self, worker, task, stop)

    async def _dismiss_worker(self, worker: Any) -> None:
        await worker._close()

    async def _look_at_writers(self) -> dict[_core.AttemptId, dict[str, int]]:
        """What the running attempts write."""
        return {attempt: writer_stats(writer) for attempt, writer in self._writers.items()}

    async def _close_worker(self, worker: Any) -> None:
        try:
            await self._dismiss_worker(worker)
        except Exception:
            # The results are published already and do not depend on it.
            _log().exception("a worker of the dataset %r did not close", self._dataset.id)

    async def _assign_again(self, assignment: _core.Assignment, failure: WorkerLost) -> None:
        """Gives the part of a lost worker to another one, with the same bounds."""
        self.counts["worker_failures"] += 1
        # What the worker had handed over is published or refused first.
        async with self._publishing:
            if all(part.attempt != assignment.attempt for part in self._coordinator.parts()):
                return  # Nobody needs it any more, or it was complete.
            self._losses[assignment.part] += 1
            if self._losses[assignment.part] > self._max_losses:
                self._report_failure(assignment, failure)
                return
            self._coordinator.handle_worker_failure(assignment.attempt)
        self.counts["worker_restarts"] += 1
        self._staff()

    def _report_failure(self, assignment: _core.Assignment, failure: BaseException) -> None:
        def describe(request: _LocalRequest) -> BaseException:
            if isinstance(failure, SourceFailure):
                cause = failure.__cause__
                what = "the source of the dataset"
            elif isinstance(failure, WorkerLost):
                cause, what = failure, "every worker of the dataset"
            else:
                return failure
            prefix = self._coordinator.readable_prefix(*request.range)
            safe_through = None if prefix is None else prefix.as_closed()[1]
            error = RetrievalError(
                f"{what} '{self._dataset.id}' failed in "
                f"{list(assignment.range.as_closed())} of the partition "
                f"'{DEFAULT_PARTITION}': {type(cause).__name__}: {cause}. "
                + (
                    "Nothing of the request is published"
                    if safe_through is None
                    else f"The request is published through {safe_through}"
                ),
                self._dataset.id,
                DEFAULT_PARTITION,
                safe_through,
            )
            error.__cause__ = cause
            return error

        self._fail(self._coordinator.interests_of(assignment.part), describe)

    # What an attempt asks for, see perper.dataset.execution.Desk

    @property
    def schema(self) -> pa.Schema | None:
        return self._schema

    def check(self) -> None:
        self._drop_unwanted()

    def watch(self, attempt: _core.AttemptId, writer: _core.BatchWriter) -> None:
        self._writers[attempt] = writer

    async def open_table(self, schema: pa.Schema | None) -> pa.Schema | None:
        if self._schema is None:
            if self._opening is None:
                if schema is None:
                    return None
                self._opening = asyncio.ensure_future(self._open_table(schema))
            await asyncio.shield(self._opening)
        if self._publisher.generation != self._coordinator.generation:
            raise FencedError(
                f"the dataset '{self._dataset.id}' was created by another process at "
                "the same time: ask again"
            )
        return self._schema

    async def accept(self, attempt: _core.AttemptId, submission: _core.Submission) -> None:
        await self._accept(attempt, submission)

    async def hold_empty(self, task: Task, provenance: Provenance, proofs: list[Proof]) -> None:
        self._empty[task.attempt] = (task, provenance, proofs)

    async def _settle_empty(self) -> bool:
        """Publishes the parts that had no rows, once the columns are known.
        Returns whether there were any."""
        if self._schema is None:
            if self._empty and self._workers == {asyncio.current_task()}:
                raise ConfigurationError(
                    f"the source of the dataset '{self._dataset.id}' returned no rows, "
                    "and an empty result needs columns too: declare the schema"
                )
            return False
        waiting = list(self._empty.items())
        for attempt, held in waiting:
            submissions = await write_empty(self._dataset, self._schema, *held)
            if self._empty.pop(attempt, None) is None:
                continue  # Stopped or settled meanwhile.
            for submission in submissions:
                await self._accept(attempt, submission)
        return bool(waiting)

    # Publishing

    async def _accept(self, attempt: _core.AttemptId, submission: _core.Submission) -> None:
        """Publishes what an attempt has written, if somebody still needs it."""
        self._ready.append((attempt, submission, time.monotonic()))
        # A stopped attempt must not take the commit of others down with it.
        commit = asyncio.ensure_future(self._commit())
        self._commits.add(commit)
        commit.add_done_callback(self._commits.discard)
        await asyncio.shield(commit)

    def _take_ready(
        self,
    ) -> tuple[list[_core.PublicationId], list[_core.Submission], list[float]]:
        """Reports to the coordinator what is ready and leaves out what only
        clients needed that have left. The last list has the arrivals."""
        self._drop_unwanted()
        ready, self._ready = self._ready, []
        publications, submissions, arrived = [], [], []
        for attempt, submission, moment in ready:
            if all(part.attempt != attempt for part in self._coordinator.parts()):
                continue  # The attempt was stopped.
            for _, interval, rows in submission.parts:
                outcome = (
                    self._coordinator.accept_partial_publication(
                        attempt, interval, submission.files
                    )
                    if rows
                    else self._coordinator.accept_proven_empty(attempt, interval)
                )
                publications.append(outcome.publication)
            submissions.append(submission)
            arrived.append(moment)
        return publications, submissions, arrived

    async def _commit(self) -> None:
        """Publishes everything that is ready in one transaction."""
        async with self._publishing:
            try:
                # Only now, because clients may leave while another commit runs.
                publications, submissions, arrived = self._take_ready()
                if not submissions:
                    return
                report = await self._publish(submissions, arrived)
                for result in report.submissions:
                    if isinstance(result, BaseException):
                        raise result
                await self._confirm(publications, report.version)
            except Exception as error:
                self.counts["fences"] += isinstance(error, FencedError)
                self.counts["failed_commits"] += 1
                self._fail_all(error)
                self._is_unsettled = True
                try:
                    await self._observe([])
                except Exception as problem:
                    # Nobody waits for it now, and the next request does it first.
                    _log().warning(
                        "the published keys of %r are read before the next request: %s",
                        self._dataset.id,
                        problem,
                    )

    async def _publish(
        self,
        submissions: list[_core.Submission],
        arrived: list[float],
        facts: Mapping[str, str | None] | None = None,
        **conditions: Any,
    ) -> _core.PublishReport:
        begin, report = time.monotonic(), None
        try:
            report = await self._publisher.publish(submissions, facts, **conditions)
        finally:
            self.measures.published(submissions, arrived, begin, report)
        await self._count_publisher()
        self._tell_published()
        return report

    def _tell_published(self) -> None:
        NOTICES.tell((self._storage.location, self._stream_id))

    async def _confirm(self, publications: list[_core.PublicationId], version: int) -> None:
        coordinator = self._coordinator
        known = coordinator.table_version
        if known is None or version > known:
            outcome = coordinator.confirm_commit(coordinator.generation, publications, version)
        else:
            # Everything had been published before, so there is no new version.
            await self._observe(publications)
            return
        self._announce(outcome)

    async def _observe(self, publications: list[_core.PublicationId]) -> None:
        """Compares the plan with the published coverage. ``publications`` are in
        it. Others still wait only after a commit that has failed, since there is
        one at a time, and nobody publishes their files any more."""
        coordinator, publisher = self._coordinator, self._publisher
        # A commit without an answer may be in the table all the same.
        snapshot = await (publisher.refresh() if self._is_unsettled else publisher.snapshot())
        waiting = [publication.id for publication in coordinator.pending_publications()]
        outcome = coordinator.reconcile_commit(
            coordinator.generation,
            snapshot.coverage(DEFAULT_PARTITION),
            snapshot.version,
            publications,
            [publication for publication in waiting if publication not in publications],
        )
        self._is_unsettled = False
        self._split(outcome.split_requests)
        self._staff()
        self._announce(outcome)

    def _announce(self, outcome: Any) -> None:
        for number in outcome.advanced:
            if number in self._requests:
                self._requests[number].advance()
        self._settle(outcome.completed)
        self._stop_attempts(outcome.released)

    # Live capture, see perper.live.hub.LiveDesk

    async def join_live(self, dataset: VirtualDataset, config: LiveConfig, lease: str) -> LiveHub:
        """The hub of the dataset, started if necessary, with a lease on it."""
        while self._live is not None and not self._live.is_open:
            await self._live.close()  # It publishes its rest before the next one.
        if self._live is None:
            shards = dataset._producer.live_shards()
            hub = LiveHub(dataset, self, config, shards, self._leave_live)
            self._keepers.add(hub)
            self._live = hub
            self.counts["live_sources_started"] += 1
            hub.start()
        self._live.lease(lease)
        return self._live

    async def _tell_live(self, partition: str, version: int, filled: Collection[Gap]) -> None:
        """Tells the capture of late rows. Its subscribers find out without it too,
        but only then does it know what is lost after the gaps were filled."""
        if self._live is not None:
            self._live.hint(partition, version, filled)

    async def _live_status(self) -> dict[str, Any] | None:
        if self._live is None:
            return None
        status = self._live.status()
        self.measures.saw_live(self._live, status)
        return status

    def _leave_live(self, hub: LiveHub) -> None:
        self.measures.saw_live(hub, hub.status())
        self.measures.forget(hub)
        self._live = None
        self._keepers.discard(hub)
        self._end_if_idle()

    async def begin_live(self, shards: Mapping[str, LiveShard]) -> LiveTerms:
        if self._schema is None and self._opening is not None:
            await asyncio.shield(self._opening)
        if self._shards is None:
            self._shards = _core.LiveAssignmentTable(self._coordinator.generation)
        table, worker = self._shards, f"hub-{next(self._numbers)}"
        held = {name: attempt for name, attempt, *_ in table.shards}
        for name, shard in shards.items():
            if name in held:
                table.replace_live(held[name], worker)
            else:
                table.assign_live(worker, name, list(shard.partitions))
        attempts = {
            name: (attempt, epoch)
            for name, attempt, _, epoch, _ in table.shards
            if name in shards
        }
        partitions = {partition for shard in shards.values() for partition in shard.partitions}
        self._captured |= partitions
        covered = await self.covered(sorted(partitions))
        rest = _take_rests(self._rest_key(next(iter(attempts.values()))[0]), partitions)
        earlier: list[Gap] = []
        if self._publisher is not None and not self._dataset._producer.identity:
            found = await self._earlier_fills(await self._publisher.snapshot())
            earlier = [gap for fill in found for gap in fill.gaps]
        # Without a pause after it, so that the hub hears of the next fills itself.
        known = {} if self._publisher is None else (await self._publisher.snapshot()).facts
        gaps, fills = gaps_among(known).values(), fills_among(known).values()
        found = tuple(gaps), tuple(fills), tuple(earlier)
        lost = {name: error for name, error in self.lost.items() if name in partitions}
        return LiveTerms(attempts, covered, self._writer.id, rest, *found, lost)

    async def _claims_of(self, partitions: Iterable[str]) -> list[_core.RoleClaim]:
        """The claims to publish something of these partitions. The first time the roles
        of all captured ones are claimed, and not when the capture begins, because it
        also begins while the storage does not answer."""
        for partition in partitions:
            if partition in self.lost:
                raise copy.copy(self.lost[partition])
        if not self._claims.keys() >= set(partitions):
            wanted = self._captured - self._claims.keys() - self.lost.keys()
            roles = {live_role(partition): partition for partition in wanted}
            claims = await self._publisher.claim(dict.fromkeys(roles))
            self._claims |= {roles[claim.role]: claim for claim in claims}
        return [self._claims[partition] for partition in partitions]

    def _saw_fence(self, error: FencedError) -> None:
        """Remembers whose role somebody else has now."""
        self.counts["fences"] += 1
        for partition in [p for p in self._claims if live_role(p) == error.role]:
            del self._claims[partition]
            self.lost[partition] = copy.copy(error)  # Without what the traceback holds.

    async def being_read(self, from_key: int, to_key: int) -> list[tuple[int, int]]:
        # What was read completely is only pending until its commit is confirmed.
        read = [part.range for part in self._coordinator.parts() if part.attempt]
        read += [each.sub_range for each in self._coordinator.pending_publications()]
        parts = [interval.as_closed() for interval in read]
        return [(low, high) for low, high in parts if low <= to_key and high >= from_key]

    async def leave_rest(
        self, attempt: _core.AttemptId, rest: LiveRest, is_over: bool = False
    ) -> LiveRest:
        key, rest = self._rest_key(attempt), rest.shortened()
        with _RESTS_LOCK:
            _keep_rest(key, rest)
        if is_over and rest.spans:
            left = replace(rest, spans=await self._still_owed(rest.spans))
            with _RESTS_LOCK:
                if _RESTS.get(key) == rest:  # Nobody has taken any of it meanwhile.
                    _keep_rest(key, left)
                return _RESTS.get(key, LiveRest())
        return rest

    def _rest_key(self, attempt: _core.AttemptId) -> tuple[Any, Any]:
        return (self._storage.location, self._stream_id), (self._id, attempt)

    async def _still_owed(
        self, spans: tuple[tuple[str, int, int], ...]
    ) -> tuple[tuple[str, int, int], ...]:
        """These spans without the keys at their ends that are not published and will
        not be so soon. What is published between can have many parts, so each
        span stays one."""
        # A publication that the hub did not wait for ends first.
        async with self._publishing:
            left = []
            try:
                for partition, *keys in spans:
                    # Asked first, so that what ends just now is published after it.
                    parts = await self.being_read(*keys)
                    snapshot = await self._dataset._snapshot(pins=False)
                    if snapshot is not None:
                        covered = snapshot.coverage(partition).intervals
                        parts += [interval.as_closed() for interval in covered]
                    parts = [part for part in parts if part[0] <= keys[1] and part[1] >= keys[0]]
                    if parts:
                        lows, highs = zip(*parts, strict=True)
                        first, last = max(min(lows), keys[0]), min(max(highs), keys[1])
                        left.append((partition, first, last))
            except StorageError as error:
                _log().warning("what is published of %s is not known: %s", spans, error)
                return spans
            return tuple(left)

    async def covered(self, partitions: list[str]) -> dict[str, int]:
        if self._publisher is None:
            return {}
        snapshot = await self._publisher.snapshot()
        found = {p: snapshot.coverage(p).intervals for p in partitions}
        return {p: intervals[-1].as_closed()[1] for p, intervals in found.items() if intervals}

    def _check_reports(self, reports: Mapping[str, ShardReport]) -> None:
        """Refuses a hub whose shards were given to another one."""
        for name, report in reports.items():
            epochs = {shard: epoch for shard, _, _, epoch, _ in self._shards.shards}
            for _ in range(epochs[name], report.epoch):
                self._shards.reconnect(report.attempt)
            self._shards.record_progress(report.attempt, report.epoch, report.through_key)

    async def publish_live(
        self,
        reports: Mapping[str, ShardReport],
        submissions: list[_core.Submission],
        facts: Mapping[str, str | None],
        is_earlier: bool = False,
    ) -> int:
        arrived = time.monotonic()
        async with self._publishing:
            self._check_reports(reports)
            parts = [part for submission in submissions for part in submission.parts]
            covered = await self.covered([name for name, *_ in parts]) if is_earlier else {}
            for submission in submissions:
                for partition, interval, _ in submission.parts:
                    through = self._shards.series_watermark(partition)
                    if is_earlier:
                        through = covered.get(partition)
                    if through is None or interval.as_closed()[1] > through:
                        raise CoordinatorError(
                            f"{interval} of the partition '{partition}' is not complete: "
                            f"{'it is published' if is_earlier else 'its shards have reached'} "
                            f"through {through}"
                        )
            concerned = {name for name, *_ in parts} | {*partitions_of(facts, self._captured)}
            claims = await self._claims_of(sorted(concerned))
            while True:
                snapshot = await self._publisher.snapshot()
                added = self._add_gaps(facts, snapshot.facts)
                if not submissions and not added:
                    return snapshot.version  # All of it is there.
                try:
                    report = await self._publish(
                        submissions,
                        [arrived] * len(submissions),
                        added,
                        expected={name: snapshot.facts.get(name) for name in added},
                        claims=claims,
                    )
                    break
                except FactChangedError:  # Somebody has filled or declared some.
                    continue
                except FencedError as error:
                    self._saw_fence(error)
                    raise
            await self._observe([])
            return report.version

    def _add_gaps(
        self, facts: Mapping[str, str | None], there: Mapping[str, str]
    ) -> dict[str, str | None]:
        """The facts without the parts of gaps that the table has already, or that
        were filled since the hub has declared them. What is declared stays as it
        is until somebody fills it. ``there`` are the facts of the table."""
        declared = gaps_among(facts)
        added = {name: text for name, text in facts.items() if name not in declared}
        if not declared:
            return added
        known = gaps_among(there)
        losses = Losses(known.values(), fills_among(there).values())
        for part in [part for gap in declared.values() for part in losses.declare(gap)]:
            added[add_gap(known, part)] = part.to_fact()
        return added

    async def revise(
        self,
        reports: Mapping[str, ShardReport],
        partition: str,
        rows: pa.RecordBatch,
        positions: list[str],
    ) -> int:
        async with self._publishing:
            self._check_reports(reports)
            claims = await self._claims_of([partition])
            try:
                return await self._add_rows(partition, rows, positions, {}, claims=claims)
            except FencedError as error:
                self._saw_fence(error)
                raise

    async def add_late(
        self,
        partition: str,
        item: Any,
        name: str,
        facts: Mapping[str, str | None],
        filled: Gap | None = None,
    ) -> int:
        """Adds rows to published keys. ``name`` tells these rows from others. They
        may be all records of a gap, which ends it."""
        if self._publisher is None:
            raise UncoveredError(f"the dataset '{self._dataset.id}' has nothing published yet")
        table = _table_of(_frames.to_batches(item, self._schema)).sort_by(_frames.KEY)
        [rows] = table.combine_chunks().to_batches()
        parts: list[Gap] = []
        async with self._publishing:
            while True:
                try:
                    if filled is not None:
                        parts, version = await self._fill(filled, rows, facts)
                    else:
                        there = (await self._publisher.snapshot()).facts
                        expected = {fact: there.get(fact) for fact in facts}
                        positions = [f"{name}.{index}" for index in range(rows.num_rows)]
                        version = await self._add_rows(
                            partition, rows, positions, facts, expected=expected
                        )
                    break
                except FactChangedError:  # Somebody else has changed one of them.
                    continue
        await self._tell_live(partition, version, parts)
        return version

    async def _fill(
        self, gap: Gap, rows: pa.RecordBatch, facts: Mapping[str, str | None]
    ) -> tuple[list[Gap], int]:
        """Adds the records of a gap and ends it. The table remembers this, because
        a hub or its journal can still have the gap. Doing it again changes nothing,
        also as a part of a longer gap. Returns the gap as parts of the losses."""
        keys = rows.column(_frames.KEY).to_pylist()
        if outside := [key for key in keys if not gap.from_key <= key <= gap.to_key]:
            raise InvalidInputError(
                f"{len(outside)} records are not of the gap [{gap.from_key}, {gap.to_key}] "
                f"of the partition '{gap.partition}', the first with the key {outside[0]}"
            )
        snapshot = await self._dataset._snapshot()
        gaps, fills = gaps_among(snapshot.facts), fills_among(snapshot.facts)
        losses = Losses(gaps.values(), fills.values())
        parts = losses.fill(gap)
        facts = dict(facts)
        for name, each in list(gaps.items()):
            # The table keeps what goes on beyond the filled keys.
            if (left := each.beyond(parts)) != [each]:
                del gaps[name]
                facts[name] = None
                facts |= {add_gap(gaps, part): part.to_fact() for part in left}
        filled = {each.fill_name: each.to_fill() for each in losses.filled}
        facts |= dict.fromkeys(name for name in fills if name not in filled)
        facts |= {n: text for n, text in filled.items() if snapshot.facts.get(n) != text}

        # The position says which loss had a row and what is in it. So the writer
        # knows it again in any fill of that loss, and not in one of another loss.
        identity = self._dataset._producer.identity
        numbers, positions = defaultdict(itertools.count), []
        names = [name for name, _ in row_names(rows, identity)]
        had = Counter() if identity else await self._filled_earlier(snapshot, gap, parts, keys)
        new = []
        for index, (key, name) in enumerate(zip(keys, names, strict=True)):
            loss = fact_name("fill", gap.shard, gap.reason, _part_with(parts, key).occurrence)
            row = f"{loss}/{key}/{hashlib.sha256(repr(name).encode()).hexdigest()}"
            number = next(numbers[row])
            positions.append(f"{row}.{number}")
            if number >= had[name]:
                new.append(index)
        if identity:
            new = await self._not_stored(snapshot, gap.partition, rows)
        expected = {name: snapshot.facts.get(name) for name in facts}
        if new:
            positions = [positions[index] for index in new]
            await self._add_rows(
                gap.partition, rows.take(new), positions, facts, expected=expected
            )
        elif facts:
            await self._publish([], [], facts, expected=expected)
            await self._observe([])
        return parts, (await self._publisher.snapshot()).version

    async def _not_stored(
        self, snapshot: _core.Snapshot, partition: str, rows: pa.RecordBatch
    ) -> list[int]:
        """The indices of the rows whose identity neither the table nor an earlier one
        of the rows has. With an identity two records are never the same, however they
        were lost, so nothing is added if one has two contents."""
        stored: defaultdict[Any, set[Any]] = defaultdict(set)
        identity = self._dataset._producer.identity
        keys = rows.column(_frames.KEY).to_pylist()
        for part in covered_parts(snapshot, partition, keys[0], keys[-1]):
            async with closing(snapshot.read_batches(*part, [partition])) as scan:
                async for batch in scan:
                    for name, row in row_names(batch.rows, identity):
                        stored[name].add(row)
        new = []
        for index, (name, row) in enumerate(row_names(rows, identity)):
            if not stored[name]:
                stored[name].add(row)
                new.append(index)
            elif stored[name] != {row}:  # An earlier release can have stored several.
                raise ConflictingContentError(
                    f"the record {name} of the partition '{partition}' of the dataset "
                    f"'{self._dataset.id}' has another content in the table or in the same item"
                )
        return new

    async def _filled_earlier(
        self, snapshot: _core.Snapshot, gap: Gap, parts: list[Gap], keys: list[int]
    ) -> Counter[Any]:
        """How often the table has each content because an earlier release has filled
        this gap, in whatever parts. These records had other positions."""
        fills = await self._earlier_fills(snapshot)
        declared, wanted, had = gaps_among(snapshot.facts).values(), set(keys), Counter()
        places = {
            (key, place)
            for fill in fills
            for key, place in fill.rows
            if key in wanted and fill.concerns(_part_with(parts, key), key, declared)
        }
        if not places:
            return had
        low, high = min(places)[0], max(places)[0]
        for part in covered_parts(snapshot, gap.partition, low, high):
            async with closing(snapshot.read_batches(*part, [gap.partition])) as scan:
                async for batch in scan:
                    found = zip(
                        batch.rows.column(_frames.KEY).to_pylist(), batch.positions, strict=True
                    )
                    names = row_names(batch.rows, ())
                    had.update(
                        name
                        for place, (name, _) in zip(found, names, strict=True)
                        if place in places
                    )
        return had

    async def _earlier_fills(self, snapshot: _core.Snapshot) -> list[EarlierFill]:
        if self._service is None:
            self._service = ServiceFiles(self._storage, self._stream_id)
        return await asyncio.to_thread(self._service.earlier_fills, snapshot)

    async def _add_rows(
        self,
        partition: str,
        rows: pa.RecordBatch,
        positions: list[str],
        facts: Mapping[str, str | None],
        **conditions: Any,
    ) -> int:
        number = LATE_ATTEMPTS + next(self._late_attempts)
        name = hashlib.sha256("\n".join([partition, *positions]).encode()).digest()
        attempt = _core.AttemptId(self._publisher.generation, number)
        record, was_there = await self._publisher.publish_revision(
            partition, rows, positions, attempt, name, facts=dict(facts), **conditions
        )
        self.counts["revisions"] += not was_there
        await self._count_publisher()
        self._tell_published()
        await self._observe([])
        return record.version

    # Maintenance and observation

    async def maintain(self, config: MaintenanceConfig) -> dict[str, Any]:
        """One cycle of merging and cleaning up."""
        if self._publisher is None:
            raise UncoveredError(f"the dataset '{self._dataset.id}' has nothing published yet")
        if self._upkeep is None:
            self._upkeep = Upkeep(self._publisher, self.counts)
        async with self._publishing:
            # The files of these can still be published.
            waiting = {*self._empty, *(attempt for attempt, *_ in self._ready)}
            ended = self.ended_attempts - waiting
        report = await self._upkeep.run(config, self._dataset.publish_config, ended)
        await self._count_publisher()
        return report

    async def status(self) -> dict[str, Any]:
        self._count_plans()
        writers, live = await asyncio.gather(self._look_at_writers(), self._live_status())
        for attempt, stats in writers.items():
            if attempt in self._attempts:
                self.measures.saw_writer(attempt, stats)
        live_writers = {} if live is None else live["writers"]
        found = idle_status(self.measures, [*writers.values(), *live_writers.values()])
        if (coordinator := self._coordinator) is None:
            return found
        found["generation"] = coordinator.generation
        found["table_version"] = coordinator.table_version
        for request in self._requests.values():
            gaps = coordinator.find_gaps(*request.range)
            found["requests"].append(
                {
                    "range": request.range,
                    "missing": [gap.as_closed() for gap in gaps],
                    "first_ready_seconds": request.first_ready_seconds,
                }
            )
        found["reservations"] = [tuple(free.free_range) for free in coordinator.reservations()]
        for part in coordinator.parts():
            waits_for = "source" if part.unfinished else "commit"
            attempt = part.attempt
            found["parts"].append(
                {
                    "range": part.range.as_closed(),
                    "missing": [interval.as_closed() for interval in part.unfinished],
                    "generation": attempt and attempt.generation,
                    "attempt": attempt and attempt.attempt,
                    "worker": part.worker,
                    "waits_for": waits_for if attempt else "worker",
                    "writer": writers.get(attempt),
                }
            )
        found["active_workers"] = len(self._attempts)
        found["unpublished_results"] = len(self._ready)
        found["live"] = live
        found["maintenance"] = None if self._upkeep is None else self._upkeep.last
        return found

    def _count_plans(self) -> None:
        if self._coordinator is not None:
            stats = self._coordinator.stats()
            names = ("redeliveries", "duplicate_reports", "rejected_reports", "retries", "replans")
            self._count({name: stats[name] for name in names})

    async def _count_publisher(self) -> None:
        stats = await self._publisher.stats()
        names = ("commits", "files_written", "bytes_written", "commit_seconds")
        totals = {name: getattr(stats, name) for name in names}
        self._count({**totals, "conflicts": stats.lost_races})
        self.measures.committed(stats.last)

    def _count(self, totals: Mapping[str, float]) -> None:
        """Adds what is new in the numbers of this run to those of all runs."""
        for name, total in totals.items():
            self.counts[name] += total - self._counted[name]
            self._counted[name] = total


def idle_status(
    measures: Measures, writers: Iterable[Mapping[str, int]] = ()
) -> dict[str, Any]:
    """The state of a dataset for which nobody works."""
    return {
        "generation": None,
        "table_version": None,
        "requests": [],
        "reservations": [],
        "parts": [],
        "active_workers": 0,
        "unpublished_results": 0,
        "live": None,
        "maintenance": None,
        **measures.status(writers),
    }


def _part_with(parts: list[Gap], key: int) -> Gap:
    return next((p for p in parts if p.from_key <= key <= p.to_key), parts[0])


def _table_of(batches: list[pa.RecordBatch]) -> pa.Table:
    import pyarrow as pa

    return pa.Table.from_batches(batches)
