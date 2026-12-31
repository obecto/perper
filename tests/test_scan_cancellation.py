"""Cancellation between Tokio completion and resumption of the Python task."""

import asyncio
import random
import select
import selectors

import pytest
from support import Measurements, run

from perper import LocalBackend, VirtualDataset

KEYS = [2, 4, 6, 8]


@pytest.fixture
def snapshot(storage):
    async def publish():
        dataset = VirtualDataset.create(
            "scan", Measurements, {"device": "A"}, backend=LocalBackend(), storage=storage
        )
        await dataset.ensure_data(2, 8)
        return await dataset._snapshot(pins=False)

    return run(publish())


def batches(snapshot):
    return snapshot.read_batches(2, 8, ["default"], batch_rows=1)


def key(batch):
    return batch.rows["key"][0].as_py()


def queued_read(selector, scan):
    before = set(selector.get_map())
    first = anext(scan)
    # This is the only Tokio operation on this fresh loop. The inbox
    # socket becomes readable only after the finished result is queued.
    [inbox] = set(selector.get_map()) - before
    assert select.select([inbox], [], [], 10)[0]
    return first


def test_cancel_completed_scan_batch(snapshot):
    selector = selectors.DefaultSelector()

    async def cancel_before_delivery():
        scan = batches(snapshot)
        first = queued_read(selector, scan)
        assert first.cancel()
        with pytest.raises(asyncio.CancelledError):
            await first
        with pytest.raises(StopAsyncIteration):
            await anext(scan)
        assert [key(batch) async for batch in batches(snapshot)] == KEYS

    with asyncio.Runner(loop_factory=lambda: asyncio.SelectorEventLoop(selector)) as runner:
        runner.run(cancel_before_delivery())


def test_cancel_task_after_set_result_before_resumption(snapshot):
    selector = selectors.DefaultSelector()

    async def consume(scan):
        first = queued_read(selector, scan)
        # In the next iteration the readable socket runs before due timers.
        # set_result schedules our wakeup for the iteration after that.
        asyncio.get_running_loop().call_later(0, asyncio.current_task().cancel)
        return await first

    async def main():
        scan = batches(snapshot)
        with pytest.raises(asyncio.CancelledError):
            await asyncio.create_task(consume(scan))
        with pytest.raises(StopAsyncIteration):
            await anext(scan)

    with asyncio.Runner(loop_factory=lambda: asyncio.SelectorEventLoop(selector)) as runner:
        runner.run(main())


def test_timeouts_never_leave_gaps(snapshot):
    async def main():
        rng = random.Random(37)
        timeouts = 0
        for index in range(500):
            scan = batches(snapshot)
            # Exercise cold file opens and later reads from a hot cursor.
            seen = [key(await anext(scan)) for _ in range(index % len(KEYS))]
            try:
                async with asyncio.timeout(rng.uniform(0, 0.001)):
                    batch = await anext(scan)
            except TimeoutError:
                timeouts += 1
                seen.extend([key(batch) async for batch in scan])
                assert seen == KEYS[: len(seen)]
            else:
                seen.append(key(batch))
                seen.extend([key(batch) async for batch in scan])
                assert seen == KEYS
        assert timeouts > 0
        print(f"{timeouts} timeouts in 500 scans")

    run(main())


def test_close_with_unawaited_batch(snapshot):
    selector = selectors.DefaultSelector()

    async def close_before_delivery():
        scan = batches(snapshot)
        first = queued_read(selector, scan)
        await asyncio.wait_for(scan.aclose(), 5)
        assert key(await first) == KEYS[0]
        with pytest.raises(StopAsyncIteration):
            await anext(scan)

    with asyncio.Runner(loop_factory=lambda: asyncio.SelectorEventLoop(selector)) as runner:
        runner.run(close_before_delivery())
