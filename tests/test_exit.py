"""The end of event loops and programs: nothing stays, crashes or gets lost."""

import asyncio
import gc
import json
import os
import time
import weakref
from concurrent.futures import ThreadPoolExecutor

import pytest

from perper import Storage, VirtualDataset
from perper._core import History
from perper.backend import current_backend
from support import Measurements, python, run

PROLOGUE = """
import asyncio, atexit, json, sys

COUNT = 32

def streams():
    from perper._core import LogicalStreamSpec
    return [LogicalStreamSpec("default", f"stream-{index}") for index in range(COUNT)]

def opened():
    from perper import Storage, StorageConfig
    return Storage(StorageConfig.local(sys.argv[1], cache_dir=sys.argv[1] + "/cache"))

def leased(spec):
    from perper._core import WriterLease
    return WriterLease.start(opened(), spec.logical_stream_id())

def acquiring(spec, lease, name):
    import pyarrow as pa
    from perper._core import Publisher
    schema = pa.schema([pa.field("key", pa.int64(), nullable=False), ("x", pa.float64())])
    return Publisher.acquire(opened(), lease, spec, schema, coordinator_id=name)

async def acquire(spec, name):
    return await acquiring(spec, await leased(spec), name)

async def covered(spec, stage):
    from perper._core import History
    snapshot = await History(opened(), spec.logical_stream_id()).snapshot()
    if snapshot is None:
        return False
    return stage == "acquire" or snapshot.coverage("default").covers((0, 999))

async def submission(spec, writer, waits=True):
    import numpy as np, pyarrow as pa
    from perper._core import AttemptId, BatchWriter, computation_scope
    stream = spec.logical_stream_id()
    schema = pa.schema([pa.field("key", pa.int64(), nullable=False), ("x", pa.float64())])
    files = BatchWriter(opened(), stream, schema, AttemptId(1, 1), writer=writer)
    await files.assign("default", computation_scope(stream, "default"), 0, 999)
    # NumPy owns the memory, and giving it back needs the interpreter.
    columns = [pa.array(np.arange(1000)), pa.array(np.random.rand(1000))]
    pushed = files.push("default", pa.record_batch(columns, schema=schema))
    if not waits:
        return pushed
    await pushed
    [found], _ = await files.finish()
    return found
"""


def programs(count, code, tmp_path, *args):
    """Runs a program several times at once, each time with a new storage."""

    def one(index):
        directory = tmp_path / str(index)
        directory.mkdir()
        return python(PROLOGUE + code, directory, *args), directory

    with ThreadPoolExecutor(4) as pool:
        return list(pool.map(one, range(count)))


@pytest.mark.parametrize("stage", ["acquire", "publish"])
def test_changes_under_way_are_completed(tmp_path, stage):
    code = """
async def main():
    from perper._core import Publisher
    if sys.argv[2] == "acquire":
        leases = await asyncio.gather(*map(leased, streams()))
        # All of them are under way when the first one is done.
        work = [acquiring(spec, lease, "a") for spec, lease in zip(streams(), leases)]
        await asyncio.wait(work, return_when=asyncio.FIRST_COMPLETED)
    else:
        owners = await asyncio.gather(*(acquire(spec, "a") for spec in streams()))
        writers = [owner.writer for owner in owners]
        ready = await asyncio.gather(*map(submission, streams(), writers))
        for owner, item in zip(owners, ready):
            owner.publish([item])

asyncio.run(main())
"""
    count = """
async def main():
    from perper._core import Catalog
    found = await asyncio.gather(*(covered(spec, sys.argv[2]) for spec in streams()))
    print(sum(found), len(await Catalog(opened()).list_instances()))

asyncio.run(main())
"""
    ended = programs(6, code, tmp_path, stage)
    with ThreadPoolExecutor(4) as pool:
        counts = list(pool.map(lambda e: python(PROLOGUE + count, e[1], stage), ended))
    # A table is listed once it has rows, also when nobody waited for the entry.
    assert counts == [f"32 {32 if stage == 'publish' else 0}\n"] * 6


def test_exit_handlers_can_use_the_storage(tmp_path):
    """Handlers run in the reverse order, so the first one runs last."""
    code = """
async def use(name, spec):
    owner = await acquire(spec, name)
    await owner.publish([await submission(spec, owner.writer)])
    print(json.dumps([name, await covered(spec, "publish")]))

atexit.register(lambda: asyncio.run(use("before the import", streams()[0])))
import perper
atexit.register(lambda: asyncio.run(use("before the first use", streams()[1])))
asyncio.run(use("main", streams()[2]))
atexit.register(lambda: asyncio.run(use("after the first use", streams()[3])))

async def leave():
    for spec in streams()[4:]:
        asyncio.ensure_future(acquire(spec, "left"))
    await asyncio.sleep(0)

asyncio.run(leave())
"""
    names = ["main", "after the first use", "before the first use", "before the import"]
    for out, _ in programs(4, code, tmp_path):
        assert [json.loads(line) for line in out.splitlines()] == [[name, True] for name in names]


def test_no_thread_enters_the_interpreter_during_its_end(tmp_path):
    """It would crash the process."""
    code = """
async def main():
    from perper._core import History
    reads = [asyncio.ensure_future(History(opened(), s.logical_stream_id()).snapshot())
             for s in streams() * 6]
    writes = [asyncio.ensure_future(submission(spec, "ab" * 16, waits=False))
              for spec in streams()]
    await asyncio.wait(reads, return_when=asyncio.FIRST_COMPLETED)
    await asyncio.wait(writes, return_when=asyncio.FIRST_COMPLETED)

asyncio.run(main())
print("done")
"""
    assert [out for out, _ in programs(24, code, tmp_path)] == ["done\n"] * 24


def test_many_event_loops_leave_nothing_open(tmp_path):
    code = """
import gc, os

async def main():
    from perper._core import History
    history = History(opened(), streams()[0].logical_stream_id())
    await history.snapshot()
    asyncio.ensure_future(history.snapshot())  # Its result comes too late.
    await asyncio.sleep(0)

def files():
    gc.collect()
    return len(os.listdir("/proc/self/fd"))

for _ in range(5):
    asyncio.run(main())
before = files()
for _ in range(50):
    asyncio.run(main())
print(files() - before <= 2)
"""
    assert [out for out, _ in programs(1, code, tmp_path)] == ["True\n"]


def sockets():
    found = 0
    for name in os.listdir("/proc/self/fd"):
        try:
            found += os.readlink(f"/proc/self/fd/{name}").startswith("socket:")
        except FileNotFoundError:
            pass
    return found


def settles(count, expected):
    deadline = time.monotonic() + 10
    while (found := count()) != expected and time.monotonic() < deadline:
        time.sleep(0.01)
    return found == expected


@pytest.mark.filterwarnings("ignore:unclosed event loop:ResourceWarning")
@pytest.mark.parametrize("is_closed", [True, False], ids=["closed", "dropped"])
@pytest.mark.parametrize("has_arrived", [True, False], ids=["arrived", "under_way"])
def test_an_event_loop_that_ends_keeps_nothing(storage, tmp_path, has_arrived, is_closed):
    """Without any later operation, also when results never reached the loop."""
    dataset = VirtualDataset.create(
        id="measurements", worker_type=Measurements, params={"device": "A"}
    )
    run(dataset.ensure_data(0, 9))

    def pins():
        return len(list(tmp_path.glob("data/**/pins/*.json")))

    async def begin():
        History(Storage(storage), dataset.stream_id).snapshot()

    gc.collect()
    assert settles(pins, 0)
    before = sockets()
    loops = [asyncio.new_event_loop() for _ in range(32)]
    for loop in loops:
        loop.run_until_complete(begin())
    assert sockets() >= before + 2 * 32  # Those of the inboxes, and of asyncio.
    if has_arrived:
        assert settles(pins, 32)
    if is_closed:
        for loop in loops:
            loop.close()
    left = [weakref.ref(loop) for loop in loops]
    del loop, loops
    gc.collect()
    assert [ref for ref in left if ref() is not None] == []
    assert settles(sockets, before)
    assert settles(pins, 0)


# Python reports the tasks that were dropped in the middle.
@pytest.mark.filterwarnings("ignore::pytest.PytestUnraisableExceptionWarning")
def test_a_dropped_event_loop_takes_its_unfinished_work_along(storage):
    started = []

    class Endless(Measurements):
        async def _retrieve_range(self, from_key, to_key):
            started.append(from_key)
            await asyncio.sleep(3600)
            yield from_key, {"x": 1}

    async def begin():
        dataset = VirtualDataset.create(id="endless", worker_type=Endless, params={"device": "A"})
        asyncio.ensure_future(dataset.ensure_data(0, 9))
        while not started:
            await asyncio.sleep(0.01)

    gc.collect()
    before = sockets()
    loop = asyncio.new_event_loop()
    loop.run_until_complete(begin())
    left = weakref.ref(loop)
    del loop
    gc.collect()
    assert left() is None and current_backend()._runs == {}
    assert settles(sockets, before)
