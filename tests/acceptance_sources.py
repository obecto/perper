"""Sources of the acceptance suite. The workers of Ray import them too."""

import asyncio
import os
import random
import time

import pandas as pd
import pyarrow as pa

from perper import (
    LogicalStreamSpec,
    RollingSum3Stream,
    Storage,
    StorageConfig,
    VirtualDatasetWorker,
)
from perper._core import Artifacts
from ray_sources import Desk, Feed, FeedWithHistory, Parts
from support import ListStream, by

NAMESPACE = "acceptance"
#: The keys and values of §1.1.
MEASUREMENTS = {1: 2, 2: 5, 3: 4, 4: 8}


class Measured(VirtualDatasetWorker):
    """The measurements of §1.1. The Rust acceptance test has the same definition."""

    version = "1"
    schema = pa.schema([("value", pa.int64())])
    params_schema = {"device": str, "scale": float, "fields": list}
    defaults = {"device": "A", "scale": 1.0, "fields": ["min", "max"]}

    async def _retrieve_range(self, from_key, to_key):
        for key, value in MEASUREMENTS.items():
            if from_key <= key <= to_key:
                yield key, value


class Squares(Measured):
    """A longer series of measurements."""

    async def _retrieve_range(self, from_key, to_key):
        for key in range(from_key, to_key + 1):
            yield key, key * key


class NotedList(ListStream):
    """Given records. Every read is noted, in whichever process it happens."""

    def __init__(self, desk, records, parts=None):
        super().__init__(records, parts)
        self.desk = desk

    async def enumerate_range(self, from_key, to_key, cancellation_token=None):
        self.desk.note("read", from_key, to_key)
        async for record in super().enumerate_range(from_key, to_key, cancellation_token):
            yield record


class SumsOfThree(Parts):
    """The Rust operator over the stored measurements, one part for each key.
    Every part reads the two measurements before it."""

    schema = pa.schema([("value", pa.int64())])

    @classmethod
    def split_range(cls, from_key, to_key):
        return by(1)(from_key, to_key)

    @classmethod
    def input_ranges(cls, from_key, to_key, params):
        return {"measurements": (max(1, from_key - 2), to_key)}

    async def _retrieve_range(self, from_key, to_key):
        self.desk.note("range", from_key, to_key)
        sums = RollingSum3Stream(
            self.context.inputs["measurements"], start_key=1, namespace=NAMESPACE
        )
        async for frame in sums.enumerate_range_batched(from_key, to_key):
            yield frame


class Tens(Parts):
    """The same definition as ``Parts``, divided in another way."""

    @classmethod
    def split_range(cls, from_key, to_key, *, params):
        Desk(params["desk"]).note("split", from_key, to_key)
        return by(10)(from_key, to_key)


class Normalized(Parts):
    """Values that depend on the period they are compared with, so the period
    is a parameter and not the requested range."""

    schema = pa.schema([("x", pa.float64())])
    params_schema = {**Parts.params_schema, "period": list}

    async def _retrieve_range(self, from_key, to_key):
        first, last = self.params["period"]
        async for key, value in super()._retrieve_range(from_key, to_key):
            yield key, {"x": (value["x"] - first) / (last - first)}


class Models(Parts):
    """Rows that point to objects outside of the table."""

    params_schema = {**Parts.params_schema, "data": str}
    schema = pa.schema(
        [
            ("uri", pa.string()),
            ("size_bytes", pa.int64()),
            ("format", pa.string()),
            ("sha256", pa.binary()),
        ]
    )

    async def _retrieve_range(self, from_key, to_key):
        self.desk.note("range", from_key, to_key)
        artifacts = artifacts_of(self.params["data"])
        for key in range(from_key, to_key + 1):
            found = await artifacts.put("weights", content_of(key))
            self.desk.note("upload", key, found.uri)
            if key == self.params["crash_at"] and self.crashes():
                os._exit(3)  # The object is there, the row is not.
            yield key, {name: getattr(found, name) for name in self.schema.names}


class Load(VirtualDatasetWorker):
    """Live records at a given rate. The ``phases`` are names with seconds and
    rows per second; a phase without seconds gives all its rows at once."""

    schema = pa.schema([("seq", pa.int64()), ("text", pa.binary())])
    params_schema = {"desk": str, "phases": list}
    tick = 0.02

    async def _retrieve_live(self, cancellation_event):
        desk, noise = Desk(self.params["desk"]), random.Random(0)
        await desk.passes("load")
        given = 0
        for name, seconds, amount in self.params["phases"]:
            began, first = time.time(), given
            desk.note("phase", name, began)
            total = int(amount * seconds) if seconds else amount
            while given < first + total:
                wanted = total
                if seconds:
                    wanted = min(total, int(amount * (time.time() - began + self.tick)))
                keys = range(given + 1, first + wanted + 1)
                for start in range(0, len(keys), 5_000):  # A source reads in packets.
                    some = list(keys[start : start + 5_000])
                    text = [noise.randbytes(100) for _ in some]
                    yield pd.DataFrame({"key": some, "seq": some, "text": text})
                given = first + wanted
                if seconds:
                    await asyncio.sleep(self.tick)
        desk.note("phase", "end", time.time())
        self.context.report_progress(given)
        await cancellation_event.wait()


class PlacedParts(Parts):
    """Notes on which node of the cluster it works."""

    async def _initialize(self):
        await super()._initialize()
        self.desk.note("node", node())


class PlacedFeed(Feed):
    schema = pa.schema([("seq", pa.int64())])

    async def _retrieve_live(self, cancellation_event):
        Desk(self.params["desk"]).note("node", node())
        async for record in super()._retrieve_live(cancellation_event):
            yield record


class PlacedFeedWithHistory(FeedWithHistory):
    schema = pa.schema([("seq", pa.int64())])

    async def _retrieve_live(self, cancellation_event):
        Desk(self.params["desk"]).note("node", node())
        async for record in super()._retrieve_live(cancellation_event):
            yield record


def node():
    """The node of Ray that this process belongs to."""
    import ray

    return ray.get_runtime_context().get_node_id()


def content_of(key):
    return f"the model of {key}".encode() * 1000


def artifacts_of(data):
    stream = LogicalStreamSpec(NAMESPACE, "models").logical_stream_id()
    return Artifacts(Storage(StorageConfig.local(data)), stream)
