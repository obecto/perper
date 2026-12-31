"""The storage over the S3 protocol: publication, readers, catalog, maintenance.

Everything runs against a small server in this process and, when one is
configured, against a real service as well (§7.2)::

    PERPER_TEST_S3_BUCKET=… PERPER_TEST_S3_REGION=… PERPER_TEST_S3_ENDPOINT=…
    PERPER_TEST_S3_PREFIX=… AWS_ACCESS_KEY_ID=… AWS_SECRET_ACCESS_KEY=…

Without any ``PERPER_TEST_S3_*`` the real service is left out. An incomplete
configuration, also an empty value, is an error and never a reason to leave it out.

Each test writes below a new prefix of its own, removes all of it and checks
that nothing is left. The credentials stay in the environment.
"""

import asyncio
import base64
import json
import os
import pickle
import threading
import time
import uuid
from collections import Counter
from concurrent.futures import ThreadPoolExecutor

import pandas as pd
import pytest

from live_support import (
    LiveOnly,
    covered,
    listen,
    live_dataset,
    progress,
    published_through,
    stored,
    until,
)
from perper import (
    LocalBackend,
    PublishConfig,
    StorageConfig,
    VirtualDataset,
    _frames,
    resolver,
)
from perper._core import Catalog, Storage
from perper.catalog import DatasetResolver
from perper.dataset import MaintenanceConfig
from perper.errors import (
    ConfigurationError,
    FencedError,
    UncoveredError,
    VersionUnavailableError,
)
from ray_sources import Desk, Parts
from s3_client import S3Client
from s3_server import S3Server
from support import python, rows, run
from test_acceptance_section7 import owner_of

WRITERS = 12
PLACE = ("BUCKET", "REGION", "ENDPOINT", "PREFIX")
KEYS = ("ACCESS_KEY_ID", "SECRET_ACCESS_KEY")


def required_service(environment):
    """The place and the keys of the real service. Skips when nobody asks for
    one, and a variable without a value asks too. Other programs use the
    ``AWS_*`` keys as well, so these alone do not."""
    place = {name: environment.get(f"PERPER_TEST_S3_{name}", "").strip() for name in PLACE}
    if not any(name.startswith("PERPER_TEST_S3_") for name in environment):
        pytest.skip("no S3 service is configured: PERPER_TEST_S3_* is not set")
    keys = {name: environment.get(f"AWS_{name}", "").strip() for name in KEYS}
    missing = [f"PERPER_TEST_S3_{name}" for name, value in place.items() if not value]
    missing += [f"AWS_{name}" for name, value in keys.items() if not value]
    if missing:
        raise ConfigurationError(f"the S3 service is only partly configured: set {missing}")
    return tuple({name.lower(): value for name, value in part.items()} for part in (place, keys))


class Service:
    """An S3 service and the prefix that belongs to one test."""

    def __init__(self, client, prefix, make_config, tmp_path):
        self.client, self.prefix = client, prefix
        self._make_config, self._path = make_config, tmp_path
        (tmp_path / "desk").mkdir()
        self.desk = Desk(tmp_path / "desk")

    def storage(self, cache="cache", folder="ours", **options):
        return self._make_config(
            root_prefix=f"{self.prefix}/{folder}", cache_dir=str(self._path / cache), **options
        )

    def handed_over(self, cache, **options):
        """The settings for another process. The keys of a real service are not
        among them; it finds them in its environment."""
        return base64.b64encode(pickle.dumps(self.storage(cache, **options))).decode()

    def dataset(self, backend=None, params=None, **options):
        return VirtualDataset.create(
            "parts",
            Parts,
            {"desk": str(self.desk.directory), **(params or {})},
            self.storage(),
            PublishConfig(target_file_size_bytes=1 << 20, flush_interval=0.05),
            backend=backend or LocalBackend(),
            **options,
        )

    def files(self):
        """The files of the tables of our folder."""
        keys = self.client.keys(f"{self.prefix}/ours/tables/")
        return {key for key in keys if key.endswith(".parquet") and "/_delta_log/" not in key}


@pytest.fixture
def server():
    """The small server. It accepts any keys."""
    with S3Server() as server:
        yield {
            "bucket": "bucket",
            "region": "here",
            "endpoint": f"http://127.0.0.1:{server.server_port}",
            "prefix": "tests",
        }


@pytest.fixture(params=["server", "service"])
def s3(request, tmp_path):
    if request.param == "server":
        found = request.getfixturevalue("server")
        keys = {"access_key_id": "test", "secret_access_key": "test"}
        config_keys = keys
    else:
        found, keys = required_service(os.environ)
        config_keys = {}  # Perper finds them in the environment by itself.
    parent = found["prefix"].strip("/")
    assert parent, "the tests never write to the root of a bucket"
    prefix = f"{parent}/python-{uuid.uuid4()}"
    client = S3Client(
        found["endpoint"],
        found["region"],
        found["bucket"],
        keys["access_key_id"],
        keys["secret_access_key"],
    )

    def make_config(**options):
        return StorageConfig.s3(
            found["bucket"],
            found["region"],
            endpoint=found["endpoint"],
            allow_http=found["endpoint"].startswith("http://"),
            **config_keys,
            **options,
        )

    try:
        assert client.keys(f"{prefix}/") == []
        yield Service(client, prefix, make_config, tmp_path)
    finally:
        assert client.clear(f"{prefix}/") == []


COMPLETE = {
    **{f"PERPER_TEST_S3_{name}": name.lower() for name in PLACE},
    **{f"AWS_{name}": name.lower() for name in KEYS},
}


def test_only_a_missing_configuration_leaves_the_service_out():
    # Keys for other programs do not ask for the tests.
    others = {name: value for name, value in COMPLETE.items() if name.startswith("AWS_")}
    for environment in ({}, others):
        with pytest.raises(pytest.skip.Exception, match="no S3 service is configured"):
            required_service(environment)
    place, keys = required_service(COMPLETE)
    assert place == {name.lower(): name.lower() for name in PLACE}
    assert keys == {name.lower(): name.lower() for name in KEYS}


@pytest.mark.parametrize("missing", COMPLETE)
@pytest.mark.parametrize("empty", [False, True])
def test_a_partial_configuration_is_an_error(missing, empty):
    partial = {name: value for name, value in COMPLETE.items() if name != missing}
    if empty:
        partial[missing] = ""
    with pytest.raises(ConfigurationError, match=rf"partly configured: set \['{missing}'\]"):
        required_service(partial)


@pytest.mark.parametrize("bucket", ["", " "])
def test_an_empty_bucket_alone_is_an_error(bucket):
    with pytest.raises(ConfigurationError) as caught:
        required_service({"PERPER_TEST_S3_BUCKET": bucket})
    assert all(name in str(caught.value) for name in COMPLETE)


def test_a_bucket_alone_is_an_error():
    with pytest.raises(ConfigurationError) as caught:
        required_service({"PERPER_TEST_S3_BUCKET": "bucket"})
    others = [name for name in COMPLETE if name != "PERPER_TEST_S3_BUCKET"]
    assert all(name in str(caught.value) for name in others)


def test_one_of_twelve_requests_creates_an_object(s3):
    """What the commits rely on, asked for without Perper."""
    rounds = 5
    start = threading.Barrier(WRITERS)

    def create(writer):
        found = []
        for number in range(rounds):
            start.wait()
            status, _ = s3.client.request(
                "PUT",
                f"{s3.prefix}/race/{number}",
                str(writer).encode(),
                headers={"If-None-Match": "*"},
            )
            found.append(status)
        return found

    with ThreadPoolExecutor(WRITERS) as pool:
        answers = list(pool.map(create, range(WRITERS)))
    for number, statuses in enumerate(zip(*answers, strict=True)):
        assert Counter(statuses) == {200: 1, 412: WRITERS - 1}
        content = s3.client.request("GET", f"{s3.prefix}/race/{number}")
        assert content == (200, str(statuses.index(200)).encode())


def test_a_new_dataset_is_soon_listed(s3):
    """§7.6: the time from the first publication until a search shows it. The
    time includes the request that finds it. To see the numbers: ``-rP``."""

    async def main():
        await s3.dataset(params={"size": 1}).ensure_data(0, 0)
        dataset, reader = s3.dataset(), s3.storage("reader")
        filling = asyncio.ensure_future(dataset.ensure_data(0, 99))

        async def is_listed():
            found = await resolver.list_instances("parts", storage=reader, size=100)
            return [each.stream_id for each in found] == [dataset.stream_id]

        await until(is_listed, 60)
        listed = time.time()
        await filling
        # The first commit with rows, by the clock of this machine.
        logs = [
            s3.client.request("GET", key)[1]
            for key in s3.client.keys(f"{s3.prefix}/ours/tables/")
            if str(dataset.stream_id) in key and key.endswith(".json") and "/_delta_log/" in key
        ]
        commits = [json.loads(line) for log in logs for line in log.splitlines()]
        published = min(
            commit["commitInfo"]["timestamp"] / 1000
            for commit in commits
            if commit.get("commitInfo", {}).get("operation") == "PERPER PUBLISH"
        )
        assert 0 <= listed - published < 30
        times = {}
        for kind in ("without a cache", "with a cache"):
            begin = time.perf_counter()
            assert len(await resolver.list_instances("parts", storage=s3.storage("new"))) == 2
            times[kind] = time.perf_counter() - begin
        print(f"seconds from the first publication to the list: {listed - published:.3f}")
        for kind, seconds in times.items():
            print(f"seconds of a search {kind}: {seconds:.3f}")

    run(main(), timeout=120)


FINDER = """
    import asyncio, base64, json, pickle, sys
    from perper import MissingProducerError, resolver
    from perper._core import Catalog, Storage
    from support import rows

    async def main():
        storage = pickle.loads(base64.b64decode(sys.argv[1]))
        listed = len(await resolver.list_instances(storage=storage))
        recovery = await Catalog(Storage(storage)).recover_catalog()
        [found] = await resolver.list_instances("parts", storage=storage, size=100)
        try:
            await found.ensure_data(0, 299)
        except MissingProducerError as error:
            refusal = str(error)
        print(json.dumps({
            "listed": listed,
            "restored": len(recovery.restored),
            "failed": recovery.failed,
            "gaps": await found.find_gaps(0, 299),
            "rows": len(await rows(found.to_stream(), 0, 99)),
            "refusal": "[100, 199]" in refusal,
            "ray": "ray" in sys.modules,
        }))

    asyncio.run(main())
"""


def test_publication_revision_and_discovery_by_another_process(s3):
    async def main():
        backend = LocalBackend()
        dataset = s3.dataset(backend)
        await dataset.ensure_data(0, 99)
        first = (await dataset._snapshot(pins=False)).version
        await dataset.ensure_data(200, 299)
        assert await covered(dataset) == [(0, 99), (200, 299)]
        expected = [(key, {"x": key}) for key in range(100)]
        assert await rows(dataset.to_stream(), 0, 99) == expected

        # A pinned version has neither the later part nor the late row.
        pinned = dataset.to_stream(version=first)
        late = pd.DataFrame({"key": [5], "x": [-5]})
        version = await backend.add_late(dataset, "default", late, "by-hand", {})
        snapshot = await dataset._snapshot()
        [record] = snapshot.revisions_since(version - 1)
        assert (record.kind, record.rows) == ("late", 1)
        assert [interval.as_closed() for interval in record.affected] == [(5, 5)]
        assert await rows(pinned, 0, 99) == expected
        with pytest.raises(UncoveredError):
            await rows(pinned, 200, 299)
        assert await rows(dataset.to_stream(), 4, 6) == [
            (4, {"x": 4}),
            (5, {"x": 5}),
            (5, {"x": -5}),
            (6, {"x": 6}),
        ]

        # Another process has only the address of the storage.
        expected = {
            "listed": 1,
            "restored": 0,
            "failed": [],
            "gaps": [[100, 199]],
            "rows": 101,
            "refusal": True,
            "ray": False,
        }
        found = await asyncio.to_thread(python, FINDER, s3.handed_over("first"))
        assert json.loads(found) == expected
        [entry] = s3.client.keys(f"{s3.prefix}/ours/catalog/")
        assert s3.client.request("DELETE", entry)[0] == 204
        found = await asyncio.to_thread(python, FINDER, s3.handed_over("second"))
        assert json.loads(found) == {**expected, "listed": 0, "restored": 1}
        recovery = await Catalog(Storage(s3.storage("third"))).recover_catalog()
        assert (len(recovery.restored), len(recovery.intact)) == (0, 1)

        # Whoever takes the table over ends the right of everybody before.
        stale = await owner_of(dataset)
        assert (await owner_of(dataset, "a third one")).generation == stale.generation + 1
        with pytest.raises(FencedError):
            await stale.refresh()

    run(main(), timeout=120)


HOLDER = """
    import asyncio, base64, pickle, sys
    from perper import resolver
    from ray_sources import Desk
    from support import rows

    async def main():
        storage, desk = pickle.loads(base64.b64decode(sys.argv[1])), Desk(sys.argv[2])
        [found] = await resolver.list_instances("parts", storage=storage)
        version = (await found._snapshot(pins=False)).version
        pinned = found.to_stream(version=version)
        held = await pinned._snapshot()
        desk.note("holds", version)
        await desk.passes("leave")
        assert len(await rows(pinned, 0, 59)) == 60
        print("read")

    asyncio.run(main())
"""


def test_merging_and_cleaning_spare_readers_and_foreign_objects(s3):
    foreign = [
        f"{s3.prefix}/{name}"
        for name in ("theirs/tables/x/part-0.parquet", "ours-too/part-0.parquet", "ours/notes/a")
    ]

    async def main():
        for key in foreign:
            assert s3.client.request("PUT", key, b"not ours")[0] == 200
        dataset = s3.dataset(retention=0)
        for start in range(0, 60, 10):
            await dataset.ensure_data(start, start + 9)
        before, many = await rows(dataset.to_stream(), 0, 59), s3.files()
        assert [key for key, _ in before] == list(range(60))
        holder = asyncio.ensure_future(
            asyncio.to_thread(python, HOLDER, s3.handed_over("holder"), s3.desk.directory)
        )
        await until(lambda: s3.desk.of("holds") or holder.done(), 60)
        [(version,)] = s3.desk.of("holds")

        report = await dataset.maintain(MaintenanceConfig(min_small_files=4))
        assert report["triggers"] == ["count"] and report["optimize_version"] > version
        assert report["files_after"] < report["files_before"]
        await asyncio.sleep(2.1)  # The service gives its times in whole seconds.
        report = await dataset.maintain()
        assert report["pinned_versions"] == [version] and report["deleted"] == []
        assert many <= s3.files()
        s3.desk.allow("leave")
        assert (await holder).strip() == "read"

        async def is_cleaned():
            return (await dataset.maintain())["deleted"]

        await until(is_cleaned, 60)
        assert many.isdisjoint(s3.files())
        assert await rows(dataset.to_stream(), 0, 59) == before
        assert [s3.client.request("GET", key) for key in foreign] == [(200, b"not ours")] * 3
        assert len(s3.desk.of("range")) == 6

    run(main(), timeout=150)


AUTHOR = """
    import asyncio, base64, pickle, sys
    from perper import resolver

    async def main():
        storage = pickle.loads(base64.b64decode(sys.argv[1]))
        [found] = await resolver.list_instances("parts", storage=storage)
        version = (await found.latest_version()).table_version
        await found.protect_edition(
            "2026-12", version, owner="nightly", manifest_sha256="7" * 64
        )
        print(version)

    asyncio.run(main())
"""


def test_an_edition_keeps_a_version_that_is_read_without_a_trace(s3):
    async def main():
        dataset = s3.dataset(retention=0)
        for start in range(0, 60, 10):
            await dataset.ensure_data(start, start + 9)
        expected = [(key, {"x": key}) for key in range(60)]
        tables, leases = (f"{s3.prefix}/ours/{name}/" for name in ("tables", "leases"))

        def reader(cache):
            config = s3.storage(cache)
            return VirtualDataset.create(
                "parts", Parts, {"desk": str(s3.desk.directory)}, config
            )

        # The author of the edition is gone, and the lifetime of its leases is over.
        author = s3.handed_over("author", lease_ttl=4)
        version = int(await asyncio.to_thread(python, AUTHOR, author))
        await asyncio.sleep(6.5)

        def objects():
            return {key for folder in (tables, leases) for key in s3.client.keys(folder)}

        before = objects()
        assert [key for key in before if "/editions/" in key]
        fresh = reader("fresh")
        assert (await fresh.latest_version()).table_version == version
        stream = fresh.to_stream(version=version, pin=False)
        async for _ in stream.enumerate_range(0, 59):
            assert set(s3.client.keys(leases)) == {key for key in before if key.startswith(leases)}
        assert objects() == before

        # Merged and cleaned up twice. Neither its files nor the log are gone.
        many = s3.files()
        log = {key for key in before if "/_delta_log/" in key}
        config = MaintenanceConfig(min_small_files=4, checkpoint_interval=1)
        assert (await dataset.maintain(config))["optimize_version"] > version
        await asyncio.sleep(2.1)  # The service gives its times in whole seconds.
        for _ in range(2):
            report = await dataset.maintain(config)
            assert (report["deleted"], report["pinned_versions"]) == ([], [version])
        assert many <= s3.files() and log < set(s3.client.keys(tables))
        assert await rows(reader("kept").to_stream(version=version, pin=False), 0, 59) == expected

        # Released during a read without a pin, which must not go on wrongly.
        reading = reader("late").to_stream(version=version, pin=False).enumerate_range(0, 59)
        seen = [await anext(reading)]
        assert await fresh.release_edition("2026-12")
        assert (await dataset.maintain(config))["deleted"]
        assert many.isdisjoint(s3.files())
        with pytest.raises(VersionUnavailableError):
            async for row in reading:
                seen.append(row)
        assert seen == expected[: len(seen)]
        for operation in (
            rows(reader("gone").to_stream(version=version, pin=False), 0, 59),
            fresh.describe_version(version),
        ):
            with pytest.raises(VersionUnavailableError):
                await operation
        assert await rows(reader("newest").to_stream(), 0, 59) == expected

    run(main(), timeout=150)


def test_the_rows_of_an_earlier_fill_are_known(s3):
    """They are looked up in the service files of the table."""
    worker = LiveOnly.with_wire()
    records = [(key, {"seq": key, "x": ""}) for key in (10, 13)]

    async def main():
        dataset = live_dataset(s3.desk.directory, worker, storage=s3.storage())
        listener = await listen(dataset)
        lost = [lambda context: context.report_gap(10, 13)]
        worker.wire.send((5, {"seq": 5, "x": ""}), *lost, progress(21))
        await until(lambda: published_through(dataset, 21))
        [gap] = await dataset.declared_gaps()
        name, frame = "gap/default/default/10", _frames.rows_to_frame(records)
        await dataset._backend.add_late(dataset, "default", frame, name, {name: None})
        for some in (records[:1], records):
            await dataset.fill_gap(gap, some)
            assert [seq for _, seq, _ in await stored(dataset, 5, 21)] == [5, 10, 13]
        await listener.close()

    run(main())


def test_workers_of_ray_fill_one_table(s3, request):
    request.getfixturevalue("cluster")
    from ray_cluster import backend

    async def main():
        clients = [s3.dataset(backend()) for _ in range(2)]
        await asyncio.gather(clients[0].ensure_data(0, 199), clients[1].ensure_data(100, 299))
        assert s3.desk.of("range") == [(0, 99), (100, 199), (200, 299)]
        assert await published_through(clients[0], 299)
        [found] = await DatasetResolver().list_instances("parts", storage=s3.storage("reader"))
        assert await rows(found.to_stream(), 0, 299) == [(k, {"x": k}) for k in range(300)]

    run(main(), timeout=150)
