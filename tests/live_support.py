"""A live source that a test moves step by step."""

import asyncio
import contextlib
import gc
import json
import os
import types
from collections import defaultdict

import pyarrow as pa

from perper import LocalBackend, PublishConfig, StorageConfig, VirtualDataset, VirtualDatasetWorker
from perper.errors import StorageError
from perper.live import LiveConfig, LiveRows, LiveShard, Rows
from perper.live.hub import LiveHub
from perper.live.journal import JournalFull

END = object()


class Wire:
    """What the shards receive."""

    def __init__(self):
        self.queues = defaultdict(asyncio.Queue)
        self.opened = []
        self.closed = []
        self.ranges = []

    def send(self, *steps, shard="default"):
        """Records, functions of the context, errors or the end."""
        for step in steps:
            self.queues[shard].put_nowait(step)


class LiveOnly(VirtualDatasetWorker):
    schema = pa.schema([("seq", pa.int64()), ("x", pa.string())])
    wire: Wire

    @classmethod
    def with_wire(cls, wire=None, **members):
        return type(cls.__name__, (cls,), {"wire": wire or Wire(), **members})

    async def _retrieve_live(self, cancellation_event):
        name = self.context.shard
        self.wire.opened.append(name)
        while True:
            step = await self.wire.queues[name].get()
            if step is END:
                return
            if isinstance(step, Exception):
                raise step
            if callable(step):
                step = step(self.context)
            if step is not None:
                yield step

    async def _close(self):
        if name := getattr(self.context, "shard", None):
            self.wire.closed.append(name)


class WithHistory(LiveOnly):
    """The history has what the test has put there."""

    history: dict

    async def _retrieve_range(self, from_key, to_key):
        self.wire.ranges.append((from_key, to_key))
        for key in sorted(self.history):
            if from_key <= key <= to_key:
                for value in self.history[key]:
                    yield key, value


def row(key, seq=None, x=""):
    return key, {"seq": key if seq is None else seq, "x": x}


def at(receive_ns, seq=0, x="", monotonic_ns=None, partition=None):
    """A record that arrives at a time."""

    def step(context):
        clock = receive_ns if monotonic_ns is None else monotonic_ns
        found = row(context.receive_key(receive_ns, clock), seq, x)
        return found if partition is None else LiveRows(partition, found)

    return step


def tick(receive_ns, monotonic_ns=None):
    def step(context):
        context.tick(receive_ns, receive_ns if monotonic_ns is None else monotonic_ns)

    return step


def progress(key):
    return lambda context: context.report_progress(key)


def reconnect(lossless=False):
    return lambda context: context.report_reconnect(lossless=lossless)


def shards(**partitions):
    """One shard per name, each with the symbol of its name."""
    found = {name: LiveShard(tuple(p), (name.upper(),)) for name, p in partitions.items()}
    return classmethod(lambda cls, params: found)


def live_dataset(
    tmp_path,
    worker_type,
    *,
    journal=True,
    latency=0.05,
    backend=None,
    storage=None,
    id="live",
    inputs=None,
    **config,
):
    settings = {"linger": 0.05, "retry_delay": 0.05, "restart_delay": 0.01, **config}
    (tmp_path / "data").mkdir(exist_ok=True)
    journal_dir = str(tmp_path / "journal") if journal else None
    return VirtualDataset.create(
        id,
        worker_type,
        storage=storage or StorageConfig.local(str(tmp_path / "data")),
        inputs=inputs,
        publish_config=PublishConfig(target_file_size_bytes=1 << 20, flush_interval=latency),
        backend=backend or LocalBackend(live=LiveConfig(journal_dir, **settings)),
    )


def kept_bytes(subscription):
    """The bytes of all records that the subscription itself keeps in memory,
    also those that it does not count. What the source holds is not followed."""
    others = (LiveHub, LocalBackend, VirtualDataset, asyncio.Future, asyncio.AbstractEventLoop)
    waiting, seen, found = [subscription], {id(subscription)}, 0
    while waiting:
        each = waiting.pop()
        if isinstance(each, pa.RecordBatch):
            found += each.nbytes
        for other in gc.get_referents(each):
            is_code = isinstance(other, (type, types.ModuleType, types.FunctionType))
            is_code = is_code or (isinstance(other, dict) and "__builtins__" in other)
            if id(other) not in seen and not is_code and not isinstance(other, others):
                seen.add(id(other))
                waiting.append(other)
    return found


async def until(condition, timeout=20):
    async with asyncio.timeout(timeout):
        while True:
            found = condition()
            if asyncio.iscoroutine(found):
                found = await found
            if found:
                return found
            await asyncio.sleep(0.005)


class Listener:
    """Collects the events of a subscription in the background."""

    def __init__(self, subscription):
        self.subscription = subscription
        self.events = []
        self.rows = []
        self.task = asyncio.ensure_future(self._listen())

    async def _listen(self):
        async for event in self.subscription:
            self.events.append(event)
            if isinstance(event, Rows):
                self.rows += event.rows

    @property
    def seqs(self):
        return [value["seq"] for _, value in self.rows]

    def of(self, kind):
        return [event for event in self.events if isinstance(event, kind)]

    async def until(self, condition, timeout=20):
        def check():
            if self.task.done() and self.task.exception():
                raise self.task.exception()
            return condition(self)

        try:
            return await until(check, timeout)
        except TimeoutError:
            raise AssertionError(f"waited in vain, got {self.events}") from None

    async def close(self):
        await self.subscription.close()
        await self.task


async def listen(dataset, from_key=None, **options):
    return Listener(await dataset.subscribe(from_key, **options))


async def stored(dataset, from_key, to_key, partitions=("default",)):
    """The published records of some partitions."""
    snapshot = await dataset._snapshot()
    found = []
    async for batch in snapshot.read_batches(from_key, to_key, list(partitions)):
        found += [(r["key"], r["seq"], r["x"]) for r in batch.rows.to_pylist()]
    return found


async def covered(dataset, partition="default"):
    snapshot = await dataset._snapshot(pins=False)
    if snapshot is None:
        return []
    return [interval.as_closed() for interval in snapshot.coverage(partition).intervals]


async def published_through(dataset, key, partition="default"):
    found = await covered(dataset, partition)
    return bool(found) and found[-1][1] >= key


async def leave(listener):
    """Closes a listener that may just have found that the storage is gone."""
    await listener.subscription.close()
    with contextlib.suppress(StorageError):
        await listener.task


async def fill_journal(hub, wire, key, shard="default", seq=None):
    """Sends rows with an open key until one finds no room any more. Returns those that
    did. The last ones are small, so nothing else fits either."""
    kept, overflows = [], hub.counts["overflows"]
    while True:
        size = 1000 if hub._journal.size < hub._config.unpublished_bytes - 3000 else 1
        count = hub.counts["journal_syncs"] + hub.counts["overflows"]
        record = row(key, None if seq is None else seq + len(kept), "x" * size)
        wire.send(record, shard=shard)
        await until(
            lambda count=count: hub.counts["journal_syncs"] + hub.counts["overflows"] > count
        )
        if hub.counts["overflows"] > overflows:
            return kept
        kept.append((key, record[1]["seq"], record[1]["x"]))


def leave_no_room(hub):
    """Lets the journal have no more records, and its note no more than it has now. Only for
    partitions that others take over there is always room. Returns what was refused."""
    refused = []

    def append(records, _):
        refused.append(records)
        raise JournalFull("there is no room")

    hub._journal.append = append
    fill_note(hub)
    return refused


def fill_note(hub):
    """Lets the note of the journal have no more than it has now."""
    journal, stops = hub._journal, len(json.dumps(hub._stops()))
    hub._stops_room = journal.note_bytes - len(journal._note) + stops


def watch(hub):
    """Returns whether the hub waits for its sources. Until then it is not done with what it
    has taken, of which it can have applied a part. If one step is several batches, the answer
    can be yes for a moment between two of them."""
    inbox, take, waiting = hub._inbox, hub._inbox.take, []

    async def taken():
        waiting.append(True)
        found = await take()
        waiting.clear()
        return found

    inbox.take = taken
    return lambda: bool(waiting) and not inbox._entries


@contextlib.contextmanager
def outage(data):
    """Nothing can be stored below a directory, or read from it."""
    if os.geteuid() == 0:
        raise RuntimeError("root can use a directory without permissions: run as another user")
    mode = data.stat().st_mode
    data.chmod(0)  # At once, so that nobody makes the directory anew meanwhile.
    try:
        yield
    finally:
        data.chmod(mode)
