"""Fixed versions for others to build on: finding them, reading them without a
trace, proving what they were computed from, and keeping them."""

import asyncio
import hashlib
import json
from datetime import UTC, datetime, timedelta

import pandas as pd
import pyarrow as pa
import pytest

from perper import (
    DatasetVersion,
    EditionLease,
    LocalBackend,
    StorageConfig,
    UncoveredError,
    VersionUnavailableError,
    VirtualDataset,
    VirtualDatasetWorker,
    _core,
)
from perper.dataset import MaintenanceConfig
from perper.errors import ConfigurationError, PerperError, UnsupportedOperationError
from s3_server import S3Server
from support import ListStream, by, python, rows, run
from test_acceptance_correction import compute, name_of
from test_acceptance_section7 import owner_of

MANIFEST = {"parts": ["measurements"], "name": "2026-12"}
DIGEST = hashlib.sha256(json.dumps(MANIFEST, sort_keys=True).encode()).hexdigest()
MERGE = MaintenanceConfig(min_small_files=2, checkpoint_interval=1)


class Numbers(VirtualDatasetWorker):
    schema = pa.schema([("x", pa.int64())])

    @classmethod
    def split_range(cls, from_key, to_key):
        return by(10)(from_key, to_key)

    async def _retrieve_range(self, from_key, to_key):
        for key in range(from_key, to_key + 1):
            yield key, {"x": key}


class Doubled(VirtualDatasetWorker):
    """Twice the values of its only input."""

    schema = Numbers.schema

    @classmethod
    def split_range(cls, from_key, to_key):
        return by(10)(from_key, to_key)

    @classmethod
    def input_ranges(cls, from_key, to_key, params):
        return {role: (from_key, to_key) for role in ("sensor", "panel")}

    async def _retrieve_range(self, from_key, to_key):
        [source] = self.context.inputs.values()
        async for key, value in source.enumerate_range(from_key, to_key):
            yield key, {"x": 2 * value["x"]}


class FromSensor(Doubled):
    @classmethod
    def input_ranges(cls, from_key, to_key, params):
        return {"sensor": (from_key, to_key)}


class FromPanel(Doubled):
    @classmethod
    def input_ranges(cls, from_key, to_key, params):
        return {"panel": (from_key, to_key)}


def dataset_of(storage, **options):
    return VirtualDataset.create("numbers", Numbers, storage=storage, retention=0, **options)


def reader_of(tmp_path, name="reader"):
    """The same dataset for somebody with an empty cache."""
    config = StorageConfig.local(str(tmp_path / "data"), cache_dir=str(tmp_path / name))
    return dataset_of(config)


def values(from_key, to_key):
    return [(key, {"x": key}) for key in range(from_key, to_key + 1)]


def stored(tmp_path, part=""):
    """The files of the storage whose path contains the text."""
    root = tmp_path / "data"
    found = (path for path in root.rglob("*") if path.is_file())
    return {name for name in map(str, found) if part in name}


async def fill(dataset, *starts):
    for start in starts:
        await dataset.ensure_data(start, start + 9)


async def replaced(dataset):
    """Merges the files and cleans up, so that only a protection keeps the old
    ones. Returns what was deleted."""
    merged = await dataset.maintain(MERGE)
    assert merged["optimize_version"]
    await asyncio.sleep(1.1)  # The retention has whole seconds.
    cleaned = await dataset.maintain(MERGE)
    return merged["deleted"] + cleaned["deleted"]


# Finding and reading


def test_a_fixed_version_is_found_and_read_with_public_methods(storage, tmp_path):
    async def main():
        backend = LocalBackend()
        dataset = dataset_of(storage, backend=backend)
        before = stored(tmp_path)
        assert await dataset.latest_version() is None
        with pytest.raises(VersionUnavailableError):
            await dataset.describe_version(0)
        assert stored(tmp_path) == before

        await fill(dataset, 0, 10)
        found = await dataset.latest_version()
        assert isinstance(found, DatasetVersion)
        assert (found.stream_id, found.code_version, found.schema_version) == (
            str(dataset.stream_id),
            dataset.version,
            dataset.schema_version,
        )
        version = found.table_version
        fixed = dataset.to_stream(version=version)
        assert await rows(fixed, 0, 19) == values(0, 19)

        await fill(dataset, 20)
        late = pd.DataFrame({"key": [5], "x": [-5]})
        await backend.add_late(dataset, "default", late, "by-hand", {})
        latest = await dataset.latest_version()
        assert latest.table_version > version and latest.table_id == found.table_id
        assert len(await rows(dataset.to_stream(), 0, 29)) == 31

        reader = reader_of(tmp_path)
        assert await reader.describe_version(version) == found
        for stream in (fixed, reader.to_stream(version=version)):
            assert await rows(stream, 0, 19) == values(0, 19)
        with pytest.raises(UncoveredError):
            await rows(reader.to_stream(version=version), 0, 29)
        with pytest.raises(VersionUnavailableError):
            await dataset.describe_version(latest.table_version + 1)

    run(main())


def test_reading_without_a_pin_writes_nothing(storage, tmp_path):
    async def main():
        await fill(dataset_of(storage), 0, 10, 20)
        reader = reader_of(tmp_path)
        before, leases = stored(tmp_path), stored(tmp_path, "/leases/")
        version = (await reader.latest_version()).table_version
        await reader.describe_version(version)
        assert await reader.find_gaps(0, 39, version=version) == [(30, 39)]
        assert len(await reader.parts(0, 29, version=version)) == 3
        assert await reader.list_editions() == []

        async def seen_while_reading(stream):
            seen, count = set(), 0
            async for _ in stream.enumerate_range(0, 29):
                seen |= stored(tmp_path, "/leases/")
                count += 1
            assert count == 30
            return seen

        for fixed in (version, None):
            stream = reader.to_stream(version=fixed, pin=False)
            assert await seen_while_reading(stream) == leases
        assert stored(tmp_path) == before

        # The usual read is the one that writes, so the look above can see it.
        pinned = reader.to_stream(version=version)
        assert await seen_while_reading(pinned) > leases

    run(main())


def test_reading_without_a_pin_never_starts_work(storage, tmp_path):
    async def main():
        dataset = dataset_of(storage)
        wrapped = ListStream(values(0, 29)).to_dataset("wrapped")

        async def refuses(stream, count):
            before, found = stored(tmp_path), []
            with pytest.raises(UncoveredError):
                async for row in stream.enumerate_range(0, 29):
                    found.append(row)
            assert found == values(0, count - 1)
            assert stored(tmp_path) == before

        for each in (dataset, wrapped):
            await refuses(each.to_stream(pin=False), 0)
            assert await each.latest_version() is None
        assert stored(tmp_path) == set()
        for each in (dataset, wrapped):
            await fill(each, 0)
            await refuses(each.to_stream(pin=False), 10)
            await fill(each, 20)
            await refuses(each.to_stream(pin=False), 10)
            assert await each.find_gaps(0, 29) == [(10, 19)]

        # A source that runs is work as well.
        before = stored(tmp_path)
        for stream in (dataset.to_stream(pin=False), wrapped.to_stream(pin=False)):
            with pytest.raises(UnsupportedOperationError, match="pin=False"):
                await anext(stream.enumerate_live())
        with pytest.raises(UnsupportedOperationError, match="pin=False"):
            wrapped.to_stream(pin=False).enumerate_from(0)
        assert stored(tmp_path) == before

    run(main())


def test_a_warm_cache_does_not_hide_that_a_version_is_gone(storage, tmp_path):
    async def main():
        dataset = dataset_of(storage)
        await fill(dataset, 0, 10, 20)
        version = (await dataset.latest_version()).table_version
        reader = reader_of(tmp_path)
        stream = reader.to_stream(version=version, pin=False)
        assert await rows(stream, 0, 29) == values(0, 29)
        assert len(await reader.parts(0, 29, version=version)) == 3
        assert await replaced(dataset)

        def looks(each):
            return {
                "describe": each.describe_version(version),
                "parts": each.parts(0, 29, version=version),
                "gaps": each.find_gaps(0, 29, version=version),
                "read": rows(each.to_stream(version=version, pin=False), 0, 29),
            }

        # The same objects, and new ones with the same cache or an empty one.
        answers = {"again": rows(stream, 0, 29)}
        for name in ("reader", "empty"):
            found = looks(reader_of(tmp_path, name))
            answers |= {f"{name}: {what}": look for what, look in found.items()}
        answers |= looks(reader)
        for what, answer in answers.items():
            with pytest.raises(VersionUnavailableError):
                pytest.fail(f"{what} gave {await answer}")
        assert await rows(reader.to_stream(pin=False), 0, 29) == values(0, 29)

    run(main())


# What the rows were computed from


async def advance(dataset, version):
    """Brings the table to this version. Taking it over is one version."""
    while (await dataset.latest_version()).table_version < version:
        await owner_of(dataset)
    assert (await dataset.latest_version()).table_version == version


def test_rows_from_another_input_version_are_refused(storage):
    async def main():
        backend = LocalBackend()

        def derived(name, worker, **inputs):
            return VirtualDataset.create(
                name, worker, storage=storage, inputs=inputs, backend=backend
            )

        sensor = VirtualDataset.create("sensor", Numbers, storage=storage, backend=backend)
        panel = derived("panel", FromSensor, sensor=sensor)
        feature = derived("feature", FromPanel, panel=panel)
        await fill(sensor, 0, 10)
        await advance(sensor, 41)
        await panel.ensure_data(0, 19)
        await advance(panel, 8)
        await fill(feature, 0)
        await advance(panel, 9)
        await fill(feature, 10)
        await advance(feature, 17)
        assert (await sensor.latest_version()).table_version == 41
        assert (await panel.latest_version()).table_version == 9

        # The newest feature has a part from before the newest panel.
        wanted = {"panel": 9}
        assert await feature.find_gaps(0, 19, version=17) == []
        assert await feature.find_gaps(0, 19, version=17, input_versions=wanted) == [(0, 9)]
        first, second = await feature.parts(5, 10, version=17)
        assert (first.interval, second.interval) == ((0, 9), (10, 19))
        assert first.inputs == {"panel": (str(panel.stream_id), 8, ((0, 9),))}
        assert second.inputs["panel"][1] == 9
        assert (first.partition, first.rows) == ("default", 10)
        assert len(first.checksum) == 64 and first.published_version < 17
        for part in await panel.parts(0, 19, version=9):
            assert part.inputs["sensor"][:2] == (str(sensor.stream_id), 41)

        stream = feature.to_stream(version=17, input_versions=wanted)
        with pytest.raises(UncoveredError, match="panel"):
            await rows(stream, 0, 19)
        assert await rows(stream, 10, 19) == [(k, {"x": 4 * k}) for k in range(10, 20)]
        # Without a version it does not compute instead either.
        with pytest.raises(UncoveredError):
            await rows(feature.to_stream(input_versions=wanted), 0, 9)
        assert (await feature.latest_version()).table_version == 17

        with pytest.raises(ConfigurationError, match="pannel"):
            await feature.find_gaps(0, 19, input_versions={"pannel": 9})
        with pytest.raises(UnsupportedOperationError):
            await anext(feature.to_stream(input_versions=wanted).enumerate_live())

    run(main())


def test_late_rows_do_not_answer_for_the_inputs_of_the_others(storage):
    async def main():
        sensor = VirtualDataset.create("sensor", Numbers, storage=storage)
        panel = VirtualDataset.create(
            "panel", FromSensor, storage=storage, inputs={"sensor": sensor}
        )
        await fill(sensor, 0)
        wanted = {"sensor": (await sensor.latest_version()).table_version}
        await fill(panel, 0)
        expected = [(key, {"x": 2 * key}) for key in range(10)]
        assert await panel.find_gaps(0, 9, input_versions=wanted) == []
        assert await rows(panel.to_stream(input_versions=wanted), 0, 9) == expected

        owner = await owner_of(panel)
        schema = (await owner.snapshot()).schema
        row = pa.RecordBatch.from_pydict({"key": [5], "x": [-1]}, schema)
        attempt = _core.AttemptId(owner.generation, 1)
        record, _ = await owner.publish_revision("default", row, ["late"], attempt, bytes(32))
        for version in (None, record.version):
            gaps = await panel.find_gaps(0, 9, version=version, input_versions=wanted)
            assert gaps == [(5, 5)]
            for pin in (True, False):
                stream = panel.to_stream(version=version, pin=pin, input_versions=wanted)
                with pytest.raises(UncoveredError, match="sensor"):
                    await rows(stream, 0, 9)
        # Without a requirement the row is there.
        assert await panel.find_gaps(0, 9) == []
        assert (5, {"x": -1}) in await rows(panel.to_stream(), 0, 9)

        attempt = _core.AttemptId(owner.generation, 2)
        [again] = await asyncio.to_thread(compute, panel, owner.writer, attempt, 4, 6, schema)
        await owner.replace_interval(again, record.version, name_of("again"))
        assert await panel.find_gaps(0, 9, input_versions=wanted) == []
        assert await rows(panel.to_stream(input_versions=wanted), 0, 9) == expected
        gaps = await panel.find_gaps(0, 9, version=record.version, input_versions=wanted)
        assert gaps == [(5, 5)]

    run(main())


def test_newer_rows_do_not_answer_for_older_inputs(storage):
    async def main():
        sensor = VirtualDataset.create("sensor", Numbers, storage=storage)
        panel = VirtualDataset.create(
            "panel", FromSensor, storage=storage, inputs={"sensor": sensor}
        )
        await fill(sensor, 0)
        old = (await sensor.latest_version()).table_version
        await fill(sensor, 10)
        new = (await sensor.latest_version()).table_version
        await fill(panel, 0)
        assert new > old and await panel.find_gaps(0, 9) == []

        assert await panel.find_gaps(0, 9, input_versions={"sensor": old}) == [(0, 9)]
        with pytest.raises(UncoveredError):
            await rows(panel.to_stream(input_versions={"sensor": old}), 0, 9)
        assert await panel.find_gaps(0, 9, input_versions={"sensor": new}) == []
        found = await rows(panel.to_stream(input_versions={"sensor": new}), 0, 9)
        assert found == [(key, {"x": 2 * key}) for key in range(10)]

    run(main())


# Editions


async def protect(dataset, version, name="2026-12", **changes):
    terms = {"owner": "nightly", "manifest_sha256": DIGEST, **changes}
    return await dataset.protect_edition(name, version, **terms)


@pytest.mark.parametrize("is_protected", [False, True])
def test_a_long_read_without_a_pin_ends_whole_or_with_an_error(storage, tmp_path, is_protected):
    async def main():
        dataset = dataset_of(storage)
        await fill(dataset, *range(0, 100, 10))
        version = (await dataset.latest_version()).table_version
        reader = reader_of(tmp_path)
        if is_protected:
            await protect(dataset, version)
        log = stored(tmp_path, "/_delta_log/")

        reading = reader.to_stream(version=version, pin=False).enumerate_range(0, 99)
        found = [await anext(reading)]
        assert bool(await replaced(dataset)) != is_protected
        assert log <= stored(tmp_path, "/_delta_log/")

        late = reader_of(tmp_path, "late")
        fixed = late.to_stream(version=version, pin=False)
        if is_protected:
            found += [row async for row in reading]
            assert found == values(0, 99) == await rows(fixed, 0, 99)
            assert (await late.describe_version(version)).table_version == version
            return
        with pytest.raises(VersionUnavailableError):
            async for row in reading:
                found.append(row)
        assert found == values(0, len(found) - 1)
        with pytest.raises(VersionUnavailableError):
            await rows(fixed, 0, 99)
        with pytest.raises(VersionUnavailableError):
            await late.describe_version(version)
        with pytest.raises(VersionUnavailableError):
            await protect(late, version)
        assert await late.list_editions() == []

    run(main())


PUBLISHER = """
    import asyncio, sys
    from perper import StorageConfig
    from test_versions import dataset_of, fill, protect

    async def main():
        dataset = dataset_of(StorageConfig.local(sys.argv[1], cache_dir=sys.argv[2], lease_ttl=4))
        await fill(dataset, 0, 10, 20)
        version = (await dataset.latest_version()).table_version
        await protect(dataset, version)
        print(version)

    asyncio.run(main())
"""


def test_an_edition_outlives_its_publisher(storage, tmp_path):
    async def main():
        output = await asyncio.to_thread(
            python, PUBLISHER, tmp_path / "data", tmp_path / "publisher"
        )
        version = int(output)
        await asyncio.sleep(6.5)  # The lifetime of its leases, and the grace.

        config = StorageConfig.local(
            str(tmp_path / "data"), cache_dir=str(tmp_path / "cleaner"), lease_ttl=4
        )
        dataset = dataset_of(config)
        lease = EditionLease("2026-12", version, "nightly", DIGEST, None)
        assert await dataset.list_editions() == [lease]
        assert await replaced(dataset) == []
        assert (await dataset.maintain(MERGE))["pinned_versions"] == [version]
        reader = reader_of(tmp_path)
        assert await rows(reader.to_stream(version=version, pin=False), 0, 29) == values(0, 29)

        assert await reader.release_edition("2026-12")
        assert not await reader.release_edition("2026-12")
        assert (await dataset.maintain(MERGE))["deleted"]
        with pytest.raises(VersionUnavailableError):
            await reader.describe_version(version)
        assert await rows(reader.to_stream(), 0, 29) == values(0, 29)

    run(main())


def test_an_edition_ends_at_its_time(storage):
    async def main():
        dataset = dataset_of(storage)
        await fill(dataset, 0, 10)
        version = (await dataset.latest_version()).table_version
        until = datetime.now(UTC) + timedelta(seconds=4)
        # The same moment, told by another clock on the wall.
        local = until.astimezone(datetime.now().astimezone().tzinfo)
        lease = await protect(dataset, version, until_utc=local)
        assert lease.until_utc == until
        assert await protect(dataset, version, until_utc=until) == lease
        assert await replaced(dataset) == []

        await asyncio.sleep(max(0, (until - datetime.now(UTC)).total_seconds()) + 0.2)
        assert (await dataset.maintain(MERGE))["deleted"]
        assert await dataset.list_editions() == [lease]

    run(main())


def test_an_edition_needs_a_published_version(storage):
    async def main():
        dataset = dataset_of(storage)
        await fill(dataset, 0)
        latest = (await dataset.latest_version()).table_version
        # The first one is the table before anything was published.
        for version in (0, latest + 1):
            with pytest.raises(VersionUnavailableError):
                await dataset.describe_version(version)
            with pytest.raises(VersionUnavailableError):
                await protect(dataset, version)
        assert await dataset.list_editions() == []

    run(main())


def test_an_edition_is_refused_on_wrong_terms(storage):
    async def main():
        dataset = dataset_of(storage)
        await fill(dataset, 0)
        version = (await dataset.latest_version()).table_version
        lease = await protect(dataset, version)
        for changes in (
            {"owner": "somebody else"},
            {"owner": ""},
            {"manifest_sha256": "0" * 64},
            {"manifest_sha256": DIGEST.upper()},
            {"until_utc": datetime.now(UTC) - timedelta(seconds=1), "name": "past"},
            {"until_utc": datetime(2100, 1, 1), "name": "somewhere"},
            {"name": "../pins/x"},
        ):
            with pytest.raises((PerperError, ValueError)):
                await protect(dataset, version, **changes)
        assert await dataset.list_editions() == [lease]

    run(main())


READER = """
    import asyncio
    from perper import StorageConfig, VirtualDataset
    from support import rows
    from test_versions import Numbers
    import sys

    storage = StorageConfig.s3(
        "bucket", "here", endpoint=sys.argv[1], allow_http=True,
        access_key_id="test", secret_access_key="test", cache_dir=sys.argv[2],
    )
    stream = VirtualDataset.create("numbers", Numbers, {}, storage).to_stream()
    print(len(asyncio.run(rows(stream, 0, 9))))
"""


def test_a_process_downloads_a_file_without_a_digest_once_for_its_readers(tmp_path):
    """Releases before the digest left files whose SHA-256 the log does not have."""

    async def main(server):
        storage = server.storage(tmp_path / "cache")
        async with VirtualDataset.create("numbers", Numbers, {}, storage) as writer:
            await writer.ensure_data(0, 9)
        for key, body in list(server.objects.items()):
            if "/_delta_log/" in key and key.endswith(".json"):
                actions = [json.loads(line) for line in body.splitlines()]
                for action in actions:
                    action.get("add", {}).pop("tags", None)
                server.objects[key] = "\n".join(map(json.dumps, actions)).encode()

        dataset = VirtualDataset.create("numbers", Numbers, {}, storage)
        snapshot = await dataset._snapshot()
        [file] = snapshot.files

        def downloads():
            found = [key for method, key in server.requests if method == "GET"]
            server.requests.clear()
            return sum(key.endswith(file.path) for key in found)

        downloads()
        for key in range(10):
            # Every dataset opens a storage of its own.
            again = VirtualDataset.create("numbers", Numbers, {}, storage)
            assert await rows(again.to_stream(), key, key) == [(key, {"x": key})]
        assert downloads() == 1

        # Whoever reads the version to check it gets what is stored now.
        for _ in range(2):
            found = [b.rows.num_rows async for b in snapshot.read_batches(0, 9, ["default"])]
            assert (sum(found), downloads()) == (10, 1)

        # Another process has downloaded nothing, whatever is in the directory.
        endpoint = f"http://127.0.0.1:{server.server_port}"
        found = await asyncio.to_thread(python, READER, endpoint, tmp_path / "cache")
        assert (found.strip(), downloads()) == ("10", 1)

    with S3Server() as server:
        run(main(server))
