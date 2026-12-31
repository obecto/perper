"""Sources that run in other processes. The test sees what they do in files."""

import asyncio
import json
import os
from pathlib import Path

import pandas as pd
import pyarrow as pa

from perper import VirtualDatasetWorker
from perper.live import LiveRows, LiveShard
from support import by


class Desk:
    """A directory that a test and its sources share."""

    def __init__(self, directory):
        self.directory = Path(directory)

    def note(self, kind, *what):
        with open(self.directory / f"{kind}.log", "a") as file:
            file.write(json.dumps([os.getpid(), *what]) + "\n")

    def notes(self, kind):
        path = self.directory / f"{kind}.log"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def of(self, kind):
        """What was noted, without the processes."""
        return sorted(tuple(what) for _, *what in self.notes(kind))

    def allow(self, name):
        (self.directory / f"{name}.gate").touch()

    async def passes(self, name):
        while not (self.directory / f"{name}.gate").exists():
            await asyncio.sleep(0.01)

    def is_first(self, name):
        """True once, for whoever asks first."""
        try:
            (self.directory / f"{name}.once").touch(exist_ok=False)
            return True
        except FileExistsError:
            return False

    def send(self, shard, *records):
        with open(self.directory / f"{shard}.feed", "a") as file:
            file.write("".join(json.dumps(record) + "\n" for record in records))


class Parts(VirtualDatasetWorker):
    """One record per key. The parts are those between the multiples of ``size``."""

    schema = pa.schema([("x", pa.int64())])
    params_schema = {"desk": str, "size": int, "gated": bool, "crash_at": int, "fail_at": int}
    defaults = {"size": 100, "gated": False, "crash_at": None, "fail_at": None}

    @classmethod
    def split_range(cls, from_key, to_key, *, params):
        Desk(params["desk"]).note("split", from_key, to_key)
        return by(params["size"])(from_key, to_key)

    async def _initialize(self):
        self.desk = Desk(self.params["desk"])
        self.desk.note("start")

    async def _retrieve_range(self, from_key, to_key):
        self.desk.note("range", from_key, to_key)
        try:
            for key in range(from_key, to_key + 1):
                if key == self.params["crash_at"] and self.crashes():
                    os._exit(3)
                if key == self.params["fail_at"]:
                    raise LookupError(f"nothing at {key}")
                yield key, {"x": key}
                if self.params["gated"]:
                    await self.desk.passes(str(key))
        except asyncio.CancelledError:
            self.desk.note("cancelled", from_key, to_key)
            raise

    def crashes(self):
        return self.desk.is_first("crash")

    async def _close(self):
        self.desk.note("close")


class AlwaysCrashes(Parts):
    def crashes(self):
        return True


class LateColumns(VirtualDatasetWorker):
    """Its first part has an artifact and no rows. The columns come from the second one."""

    params_schema = {"is_lost": bool}

    @classmethod
    def split_range(cls, from_key, to_key):
        return by(10)(from_key, to_key)

    async def _retrieve_range(self, from_key, to_key):
        if from_key == 0:
            found = await self.context.artifacts.put("t", b"1")
            if self.params["is_lost"]:
                os.unlink(found.uri.removeprefix("file://"))
            self.context.report_progress(to_key, artifacts=[found])
            return
        await asyncio.sleep(1)  # So that the first part is held meanwhile.
        yield from_key, {"x": from_key}


class Sums(VirtualDatasetWorker):
    """Adds one to its input."""

    schema = pa.schema([("x", pa.int64())])

    async def _retrieve_range(self, from_key, to_key):
        async for key, value in self.context.inputs["parts"].enumerate_range(from_key, to_key):
            yield key, {"x": value["x"] + 1}


class Feed(VirtualDatasetWorker):
    """Live records that a test writes to files, one per shard. Shards have the
    names of their partitions, with spaces between. A record is a key and a number, or a
    partition with both."""

    schema = pa.schema([("seq", pa.int64())])
    params_schema = {"desk": str, "shards": dict}

    @classmethod
    def live_shards(cls, params):
        return {name: LiveShard(tuple(names.split())) for name, names in params["shards"].items()}

    async def _retrieve_live(self, cancellation_event):
        desk, shard = Desk(self.params["desk"]), self.context.shard
        path = desk.directory / f"{shard}.feed"
        path.touch()
        with open(path) as file:
            file.seek(0, os.SEEK_END)
            desk.note("live", shard)
            while True:
                line = file.readline()
                if not line:
                    await asyncio.sleep(0.005)
                    continue
                record = json.loads(line)
                if record == "crash":
                    os._exit(3)
                if record == "end":
                    return
                if record == "refuse":
                    raise TypeError("this source is broken")
                if isinstance(record, int):
                    self.context.report_progress(record)
                    continue
                *partition, key, seq = record
                found = key, {"seq": seq}
                yield LiveRows(*partition, found) if partition else found


class Shuffled(Feed):
    """It lists its shards the other way round once the test says so."""

    @classmethod
    def live_shards(cls, params):
        found = super().live_shards(params)
        is_reversed = (Path(params["desk"]) / "reversed.gate").exists()
        return dict(reversed(found.items())) if is_reversed else found


class Listed(Feed):
    """It lists its shards in the order that the test says."""

    @classmethod
    def live_shards(cls, params):
        found = super().live_shards(params)
        return {name: found[name] for name in (Path(params["desk"]) / "order").read_text()}


class WideFeed(Feed):
    """The same records with a text of ``seq`` letters."""

    schema = pa.schema([("seq", pa.int64()), ("text", pa.string())])

    async def _retrieve_live(self, cancellation_event):
        async for key, value in super()._retrieve_live(cancellation_event):
            yield key, {**value, "text": "x" * value["seq"]}


class BatchFeed(WideFeed):
    """Each record is a batch of so many rows of one key with a text of 1000 letters."""

    async def _retrieve_live(self, cancellation_event):
        async for key, value in super()._retrieve_live(cancellation_event):
            count = value["seq"]
            yield pd.DataFrame({"key": key, "seq": range(count), "text": "x" * 1000})


class FeedWithHistory(Feed):
    """The same records, which can also be read again later."""

    schema = pa.schema([("seq", pa.int64())])

    @classmethod
    def live_shards(cls, params):
        return {"default": LiveShard()}

    async def _retrieve_range(self, from_key, to_key):
        desk = Desk(self.params["desk"])
        desk.note("range", from_key, to_key)
        for line in (desk.directory / "default.feed").read_text().splitlines():
            record = json.loads(line)
            if isinstance(record, list) and from_key <= record[0] <= to_key:
                yield record[0], {"seq": record[1]}


class SlowRereads(FeedWithHistory):
    """The key 25 alone is read only when the test allows it."""

    async def _retrieve_range(self, from_key, to_key):
        async for each in super()._retrieve_range(from_key, to_key):
            if from_key == to_key == 25:
                await Desk(self.params["desk"]).passes("reread")
            yield each
