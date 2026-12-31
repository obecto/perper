"""Sources and helpers of the tests."""

import asyncio
import os
import random
import subprocess
import sys
import textwrap

import pandas as pd
import pytest

from perper import IntKeyVirtualStream, VirtualDatasetWorker
from perper._frames import frame_rows


async def rows(stream, from_key, to_key):
    return [row async for row in stream.enumerate_range(from_key, to_key)]


async def frames(stream, from_key, to_key):
    return [f async for f in stream.enumerate_range_batched(from_key, to_key)]


async def batched_rows(stream, from_key, to_key):
    found = await frames(stream, from_key, to_key)
    return [row for frame in found for row in frame_rows(frame)]


def run(coroutine, timeout=60):
    async def limited():
        async with asyncio.timeout(timeout):
            return await coroutine

    return asyncio.run(limited())


def python(code, *args, cwd=None):
    """Runs code in a new interpreter and returns its output."""
    result = subprocess.run(
        [sys.executable, "-c", textwrap.dedent(code), *map(str, args)],
        capture_output=True,
        text=True,
        timeout=120,
        cwd=cwd,
        env={**os.environ, "PYTHONPATH": os.path.dirname(__file__)},
    )
    assert result.returncode == 0, (result.returncode, result.stderr)
    return result.stdout


class ListStream(IntKeyVirtualStream):
    """Given records, with a count of the reads and of the divisions."""

    def __init__(self, records, parts=None):
        self.records = records
        self.reads = []
        self.splits = []
        self._parts = parts

    async def enumerate_range(self, from_key, to_key, cancellation_token=None):
        self.reads.append((from_key, to_key))
        for key, value in self.records:
            if from_key <= key <= to_key:
                await asyncio.sleep(0)
                yield key, value

    async def enumerate_live(self, cancellation_token=None):
        for record in self.records:
            yield record

    def split_range(self, from_key, to_key):
        self.splits.append((from_key, to_key))
        if self._parts is None:
            return super().split_range(from_key, to_key)
        return self._parts(from_key, to_key)


def by(size):
    """Divides at the multiples of a size."""

    def split(from_key, to_key):
        starts = [from_key, *range((from_key // size + 1) * size, to_key + 1, size)]
        return list(zip(starts, [*(start - 1 for start in starts[1:]), to_key], strict=True))

    return split


class Measurements(VirtualDatasetWorker):
    """Every even key has a value that depends on the parameters."""

    params_schema = {"device": str, "scale": float}
    defaults = {"scale": 1.0}

    calls: list = []

    async def _retrieve_range(self, from_key, to_key):
        type(self).calls.append((from_key, to_key))
        await asyncio.sleep(0.02)
        for key in range(from_key, to_key + 1):
            if key % 2 == 0:
                yield key, {"device": self.params["device"], "x": key * self.params["scale"]}


class Empty(VirtualDatasetWorker):
    """A source that proves that it has nothing."""

    async def _initialize(self):
        import pyarrow as pa

        self.empty = pa.table({"key": pa.array([], pa.int64()), "x": pa.array([], pa.float64())})

    async def _retrieve_range(self, from_key, to_key):
        self.context.report_empty_range(from_key, to_key)
        yield self.empty


def double(frame):
    return pd.DataFrame({"key": frame["key"], "value": frame["value"] * 2})


class Noise(Measurements):
    """Rows of 32 KiB that do not compress, 64 at a time."""

    @classmethod
    def split_range(cls, from_key, to_key):
        return by(128)(from_key, to_key)

    async def _retrieve_range(self, from_key, to_key):
        noise = random.Random(from_key)
        for start in range(from_key, to_key + 1, 64):
            keys = range(start, min(start + 64, to_key + 1))
            yield pd.DataFrame(
                {"key": list(keys), "raw": [noise.randbytes(32_768) for _ in keys]}
            )


def check_measurements(samples, last, rows, row_bytes):
    """What ``status`` has shown during a backfill of several parts with large
    rows, and after it (§7.6 of the architecture)."""
    # During the work.
    writing = [sample["writing"] for sample in samples]
    assert max(found["writers"] for found in writing) == 2
    assert max(found["memory_bytes"] for found in writing) > row_bytes
    assert max(found["waiting_uploads"] for found in writing) > 0
    assert max(found["waiting_upload_bytes"] for found in writing) > row_bytes
    seen = [part["writer"] for sample in samples for part in sample["parts"] if part["writer"]]
    assert any(0 < found["input_bytes"] <= last["counters"]["input_bytes"] for found in seen)
    received = [sample["counters"]["input_bytes"] for sample in samples]
    assert received == sorted(received) and any(0 < found for found in received)
    ready = [request["first_ready_seconds"] for s in samples for request in s["requests"]]
    assert ready[0] is None and any(ready)

    # After it.
    writing, counters = last["writing"], last["counters"]
    assert writing["writers"] == writing["memory_bytes"] == writing["waiting_uploads"] == 0
    assert writing["peak_memory_bytes"] >= max(s["writing"]["memory_bytes"] for s in samples) / 2
    assert counters["input_rows"] == counters["published_rows"] == rows
    assert counters["input_bytes"] >= rows * row_bytes
    assert counters["published_files"] <= counters["files_written"]
    assert counters["bytes_written"] >= rows * row_bytes
    assert last["first_ready_seconds"] > 0

    submissions = last["submissions"]
    assert sum(part["rows"] for found in submissions for part in found["parts"]) == rows
    files = [file for found in submissions for file in found["files"]]
    assert len(files) == counters["published_files"] > len(submissions)
    for file in files:
        assert file["target_bytes"] == 1024 * 1024
        # The rows do not compress, so the estimate is close.
        assert abs(file["estimated_bytes"] - file["actual_bytes"]) < file["target_bytes"] / 4
        assert file["rows"] > 0
    names = (
        "proof_wait_seconds",
        "limit_wait_seconds",
        "upload_seconds",
        "publish_wait_seconds",
        "publish_seconds",
    )
    for found in submissions:
        assert found["reasons"] and found["version"] > 0
        assert all(found[name] >= 0 for name in names) and found["upload_seconds"] > 0
    for name in names[:-1]:  # Those in one transaction share its time.
        assert counters[name] == pytest.approx(sum(found[name] for found in submissions))
    assert 0 < counters["commit_seconds"] <= counters["publish_seconds"]
    assert counters["proof_wait_seconds"] > 0
    transaction = last["last_transaction"]
    assert transaction["version"] == last_version(submissions)
    assert transaction["files"] > 1 and transaction["bytes"] > row_bytes
    assert 0 < transaction["seconds"] <= counters["commit_seconds"]


def last_version(submissions):
    return max(found["version"] for found in submissions)
