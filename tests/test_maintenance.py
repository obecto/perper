"""Merging and cleaning up in the background, and what can be observed."""

import asyncio
import time

import pyarrow.parquet as pq
import pytest
from live_support import Listener, LiveOnly, live_dataset, listen, row, until
from support import Measurements, Noise, by, check_measurements, python, rows, run

from perper import LocalBackend, PublishConfig, StorageConfig, VirtualDataset
from perper._core import LogicalStreamId, Storage
from perper.dataset import MaintenanceConfig, MaintenanceRunner
from perper.dataset.notices import Notices, next_version
from perper.errors import FencedError, MissingProducerError


class Slow(Measurements):
    calls: list = []
    gate: asyncio.Event

    @classmethod
    def split_range(cls, from_key, to_key):
        return by(10)(from_key, to_key)


def dataset_of(storage, worker=Slow, **options):
    options.setdefault("retention", 0)
    options.setdefault("backend", LocalBackend())
    return VirtualDataset.create(
        "m", worker, {"device": "A"}, storage=storage, **options
    )


def files(tmp_path):
    return {str(p) for p in (tmp_path / "data").rglob("*.parquet") if "_delta_log" not in str(p)}


async def fill(dataset, count, start=0):
    for index in range(start, start + count):
        await dataset.ensure_data(index * 10, index * 10 + 9)


def test_small_files_are_merged_and_the_old_ones_removed(storage, tmp_path):
    async def main():
        dataset = dataset_of(storage)
        assert await dataset.maintain() is None  # Makes no table.
        await fill(dataset, 6)
        before = await rows(dataset.to_stream(), 0, 59)
        many = files(tmp_path)
        few = await dataset.maintain(MaintenanceConfig(min_small_files=100))
        assert few["triggers"] == [] and few["files_before"] == 0

        report = await dataset.maintain(MaintenanceConfig(min_small_files=4))
        assert report["triggers"] == ["count"] and report["optimize_version"]
        assert report["files_after"] < report["files_before"]
        await asyncio.sleep(1.1)  # The retention has whole seconds.
        cleaned = await dataset.maintain()
        deleted = {name.rsplit("/", 1)[-1] for name in report["deleted"] + cleaned["deleted"]}
        assert deleted and deleted <= {name.rsplit("/", 1)[-1] for name in many}
        assert not any(name.rsplit("/", 1)[-1] in deleted for name in files(tmp_path))
        assert await rows(dataset.to_stream(), 0, 59) == before
        assert len(Slow.calls) == 6

        counters = (await dataset.status())["counters"]
        assert counters["maintenance_runs"] == 3 and counters["optimize_runs"] == 1
        assert counters["files_deleted"] == len(deleted) and counters["bytes_reclaimed"] > 0
        assert counters["commits"] >= 6 and counters["bytes_written"] > 0
        assert counters["split_calls"] == counters["retrieve_range_calls"] == 6

    Slow.calls = []
    run(main())


@pytest.mark.parametrize(
    ("separating_key", "expected"),
    [
        (30, [(0, 28), (30, 58)]),  # The first row of a file.
        (29, [(0, 28), (30, 58)]),
        (35, [(0, 28), (30, 38), (40, 58)]),  # One file holds both sides, and stays as it is.
    ],
)
def test_no_merge_crosses_a_separating_key(storage, tmp_path, separating_key, expected):
    async def keys_of_files(dataset):
        found = []
        for file in (await dataset._snapshot(pins=False)).files:
            [path] = (tmp_path / "data").rglob(file.path.rsplit("/", 1)[-1])
            keys = pq.read_table(path, columns=["key"])["key"].to_pylist()
            found.append((min(keys), max(keys)))
        return sorted(found)

    async def main():
        dataset = dataset_of(storage)
        await fill(dataset, 6)
        before = await rows(dataset.to_stream(), 0, 59)
        assert len(await keys_of_files(dataset)) == 6
        # Only the age counts, and every file is old enough at once.
        config = MaintenanceConfig(
            min_small_files=100, max_small_file_age=0, separating_keys=(separating_key,)
        )
        assert await dataset.next_merge(config) is not None
        report = await dataset.maintain(config)
        assert report["triggers"] == ["age"]
        assert await keys_of_files(dataset) == expected
        # The files that prove the coverage became one, as without the key.
        untouched = len(expected) - 2
        assert (report["files_before"], report["files_after"]) == (12 - untouched, 3)
        assert await rows(dataset.to_stream(), 0, 59) == before

        # What is left asks for nothing.
        assert await dataset.next_merge(config) is None
        again = await dataset.maintain(config)
        assert again["triggers"] == [] and again["optimize_version"] is None

    run(main())


def test_a_pinned_version_stays_readable(storage):
    async def main():
        dataset = dataset_of(storage)
        await fill(dataset, 4)
        version = (await dataset._snapshot(pins=False)).version
        pinned = dataset.to_stream(version=version)
        held = await pinned._snapshot()
        assert (await dataset.status())["pinned_versions"] == [version]
        await dataset.maintain(MaintenanceConfig(min_small_files=2))
        await asyncio.sleep(1.1)
        report = await dataset.maintain()
        assert report["pinned_versions"] == [version] and report["deleted"] == []
        assert len(await rows(pinned, 0, 39)) == 20
        del held, pinned

        async def is_cleaned():
            return (await dataset.maintain())["deleted"]

        await until(is_cleaned)
        assert len(await rows(dataset.to_stream(), 0, 39)) == 20

    run(main())


def test_the_runner_works_beside_a_writer_and_a_reader(tmp_path):
    async def main():
        worker = LiveOnly.with_wire()
        dataset = live_dataset(tmp_path, worker, latency=0.0)
        dataset.retention = 0
        storage = dataset.storage
        config = MaintenanceConfig(min_small_files=3, check_interval=0.05)
        runner = MaintenanceRunner({"live": dataset}, config, catalogs=[storage])
        reader = await listen(dataset, 0)
        stop = asyncio.Event()
        running = asyncio.ensure_future(runner.run(stop))
        for key in range(0, 150):
            worker.wire.send(row(key))
            await asyncio.sleep(0.01)
        await reader.until(lambda l: len(l.rows) == 150)
        await until(lambda: runner.status()["reports"].get("live", {}).get("deleted"))
        stop.set()
        await running
        assert reader.seqs == list(range(150))
        status = await dataset.status()
        assert status["counters"]["optimize_runs"] > 0 and status["counters"]["fences"] == 0
        assert status["live"]["rows"] == 150 and status["live"]["journal_syncs"] > 0
        assert status["live"]["bytes"] >= 150 * 8
        [writer] = status["live"]["writers"].values()
        assert writer["input_rows"] <= 150 and writer["peak_memory_bytes"] > 0
        assert status["writing"]["writers"] == 1
        assert status["submissions"][-1]["parts"][0]["rows"] >= 1
        assert runner.status()["catalog_recoveries"] == 1 and not runner.status()["errors"]
        await reader.close()
        again = Listener(await dataset.subscribe(0, poll_interval=0.05))
        await again.until(lambda l: len(l.rows) >= 149)
        assert again.seqs == list(range(len(again.seqs)))
        await again.close()

    run(main())


def test_the_status_shows_the_work_and_what_it_waits_for(storage):
    async def main():
        gate = asyncio.Event()

        class Held(Slow):
            async def _retrieve_range(self, from_key, to_key):
                await gate.wait()
                yield from_key, {"x": 1}

        dataset = dataset_of(storage, Held, backend=LocalBackend(max_workers=2))
        assert (await dataset.status())["parts"] == []
        asking = asyncio.ensure_future(dataset.ensure_data(0, 39))

        async def is_busy():
            found = await dataset.status()
            return found if found["active_workers"] == 2 else None

        found = await until(is_busy)
        assert found["requests"] == [
            {"range": (0, 39), "missing": [(0, 39)], "first_ready_seconds": None}
        ]
        waits = [(part["range"], part["waits_for"]) for part in found["parts"]]
        assert waits == [
            ((0, 9), "source"),
            ((10, 19), "source"),
            ((20, 29), "worker"),
            ((30, 39), "worker"),
        ]
        gate.set()
        await asking
        found = await dataset.status()
        assert found["requests"] == found["parts"] == []
        assert found["counters"]["retrieve_range_calls"] == 4

    run(main())


def test_the_status_measures_a_split_backfill(storage):
    async def main():
        dataset = dataset_of(
            storage,
            Noise,
            backend=LocalBackend(max_workers=2),
            publish_config=PublishConfig(target_file_size_bytes=1 << 20, flush_interval=60),
        )
        asking = asyncio.ensure_future(dataset.ensure_data(0, 511))
        samples = []
        while not asking.done():
            samples.append(await dataset.status())
            await asyncio.sleep(0.001)
        await asking
        check_measurements(samples, await dataset.status(), rows=512, row_bytes=32_768)

    run(main())


def test_a_refused_publication_is_measured_too(storage):
    async def main():
        dataset = dataset_of(storage)
        await dataset.ensure_data(0, 9)
        gate = asyncio.Event()

        class Held(Slow):
            async def _retrieve_range(self, from_key, to_key):
                await gate.wait()
                yield from_key, {"device": "A", "x": 1.0}

        held = dataset_of(storage, Held)
        asking = asyncio.ensure_future(held.ensure_data(10, 19))
        await until(lambda: is_working(held))
        await dataset.ensure_data(20, 29)  # Takes the table over.
        gate.set()
        with pytest.raises(FencedError):
            await asking
        status = await held.status()
        assert [found["version"] for found in status["submissions"]] == [None]
        counters = status["counters"]
        assert counters["fences"] == counters["failed_commits"] == 1
        assert counters["published_files"] == counters["published_rows"] == 0

    run(main())


async def is_working(dataset):
    return (await dataset.status())["active_workers"]


@pytest.mark.parametrize("min_small_files", [2, 100])
def test_a_publication_starts_the_merge_that_it_makes_possible(storage, min_small_files):
    async def main():
        dataset = dataset_of(storage)
        # With 100 only the age counts. That of a lone file starts nothing. The
        # next regular look is an hour away, so only a publication can start one.
        config = MaintenanceConfig(
            min_small_files=min_small_files, max_small_file_age=0.2, check_interval=3600
        )
        runner = MaintenanceRunner({"m": dataset}, config)
        await fill(dataset, 1)
        await asyncio.sleep(0.3)
        stop = asyncio.Event()
        running = asyncio.ensure_future(runner.run(stop))
        await until(lambda: runner.status()["reports"].get("m"))
        # The rows and their coverage are in two groups of files.
        assert runner.status()["reports"]["m"]["optimize_version"] is None
        cycles = runner.counts["cycles"]

        await fill(dataset, 1, start=1)
        await until(lambda: runner.status()["reports"]["m"]["optimize_version"])
        report = runner.status()["reports"]["m"]
        assert report["files_before"] == 4 and report["files_after"] == 2
        await asyncio.sleep(0.3)
        assert runner.counts["cycles"] - cycles <= 2  # Its own version starts none.
        stop.set()
        await asyncio.wait_for(running, 20)
        assert len(await rows(dataset.to_stream(), 0, 19)) == 10

    run(main())


def test_a_publication_of_another_process_starts_the_merge(storage, tmp_path):
    async def main():
        dataset, stop = dataset_of(storage), asyncio.Event()
        await fill(dataset, 1)
        await asyncio.sleep(0.3)
        config = MaintenanceConfig(min_small_files=100, max_small_file_age=0.2, check_interval=60)
        runner = MaintenanceRunner({"m": dataset}, config)
        running = asyncio.ensure_future(runner.run(stop))
        await until(lambda: runner.status()["reports"].get("m"))
        assert runner.status()["reports"]["m"]["optimize_version"] is None

        folders = tmp_path / "data", tmp_path / "other cache"
        reports, maintain = [], dataset.maintain

        async def reported(config):
            reports.append(await maintain(config))
            return reports[-1]

        dataset.maintain = reported  # A later cycle may replace the report in the status.
        published_at = float(await asyncio.to_thread(python, PUBLISH, *folders))
        await until(lambda: any(report["optimize_version"] for report in reports))
        assert time.time() - published_at < 2
        [report] = [report for report in reports if report["optimize_version"]]
        assert report["files_before"] == 4 and report["files_after"] == 2
        stop.set()
        await asyncio.wait_for(running, 20)
        assert len(await rows(dataset.to_stream(), 0, 19)) == 10

    run(main())


PUBLISH = """
    import asyncio, sys, time
    from perper import StorageConfig
    from test_maintenance import dataset_of, fill

    async def main():
        storage = StorageConfig.local(sys.argv[1], cache_dir=sys.argv[2])
        await fill(dataset_of(storage), 1, start=1)
        print(time.time())

    asyncio.run(main())
"""


def test_a_publication_during_a_cycle_is_not_missed():
    class Table:
        def __init__(self):
            self.news, self.begun, self.go_on = Notices(), asyncio.Event(), asyncio.Event()
            self.waits, self.cycles = 0, 0

        def publish(self):
            self.waits += 1
            self.news.tell("t")

        async def wait_published(self, seen):
            return await self.news.wait("t", seen)

        async def next_merge(self, config):
            return time.time() if self.waits else None

        async def maintain(self, config):
            self.cycles += 1
            waits = self.waits  # The version that this cycle looks at.
            self.begun.set()
            await self.go_on.wait()
            self.waits -= waits
            return {"next_check_at": None}

    async def main():
        table, stop = Table(), asyncio.Event()
        runner = MaintenanceRunner({"t": table}, MaintenanceConfig(check_interval=60))
        running = asyncio.ensure_future(runner.run(stop))
        await table.begun.wait()
        table.publish()
        await asyncio.sleep(0.05)
        assert table.cycles == 1 and table.waits == 1
        table.go_on.set()
        await until(lambda: table.waits == 0)
        await asyncio.sleep(0.05)
        assert table.cycles == 2
        stop.set()
        await running

    run(main())


def test_a_failed_cycle_is_told_and_tried_again():
    class Broken:
        calls = 0

        async def maintain(self, config):
            self.calls += 1
            if self.calls == 1:
                raise MissingProducerError("no")
            return {"next_check_at": None}

    async def main():
        table = Broken()
        runner = MaintenanceRunner({"t": table}, MaintenanceConfig(check_interval=0.01))
        await runner.run_due()
        assert runner.status()["errors"] == {"t": "MissingProducerError: no"}
        await asyncio.sleep(0.02)
        await runner.run_due()
        assert runner.status()["errors"] == {} and table.calls == 2

    run(main())


def test_the_settings_are_checked():
    with pytest.raises(ValueError, match="check_interval"):
        MaintenanceConfig(check_interval=0)
    assert PublishConfig()


def test_the_backend_tells_of_publications_in_a_store_of_objects(tmp_path):
    async def main():
        config = StorageConfig.s3("bucket", "region", cache_dir=str(tmp_path / "cache"))
        stream, asked = LogicalStreamId("0" * 64), []

        async def told(seen):
            asked.append(seen)
            return "news"

        assert await next_version(Storage(config), stream, "old", told) == "news"
        assert asked == ["old"]

    run(main())


def test_older_versions_of_a_log_may_be_gone(tmp_path):
    async def main():
        (tmp_path / "data").mkdir()
        config = StorageConfig.local(str(tmp_path / "data"), cache_dir=str(tmp_path / "cache"))
        storage, stream = Storage(config), LogicalStreamId("0" * 64)
        assert await next_version(storage, stream, None, None) == -1
        log = storage.local_log(stream)
        assert log.is_relative_to(tmp_path / "data") and log.name == "_delta_log"
        waiting = asyncio.ensure_future(next_version(storage, stream, -1, None))
        await asyncio.sleep(0.3)
        assert not waiting.done()
        log.mkdir(parents=True)
        (log / f"{0:020}.json").touch()
        assert await asyncio.wait_for(waiting, 5) == 0
        for name in (f"{7:020}.json", f"{9:020}.checkpoint.parquet", "x.json"):
            (log / name).touch()
        (log / f"{0:020}.json").unlink()
        assert await next_version(storage, stream, 0, None) == 7

    run(main())
