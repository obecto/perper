"""A process reads the log of a version once, through any number of clients."""

import json
import logging

import pytest

import perper
from perper import LocalBackend, StorageConfig, VersionUnavailableError, VirtualDataset
from s3_server import S3Server
from support import Measurements, python, rows, run

A = {"device": "A"}


def client(storage):
    return VirtualDataset.create("m", Measurements, A, storage=storage)


async def fill(storage, *starts):
    async with client(storage) as dataset:
        for start in starts:
            await dataset.ensure_data(start, start + 9)
        return (await dataset.latest_version()).table_version


def asked(server):
    """The requests since the last call, without those for rows."""
    found, server.requests[:] = list(server.requests), []
    return [one for one in found if not (one[0] == "GET" and "/data/" in one[1])]


def test_new_clients_of_a_fixed_version_ask_the_store_once(tmp_path):
    with S3Server() as server:
        version = run(fill(server.storage(tmp_path / "author"), 0, 10, 20))
        storage = server.storage(tmp_path / "reader")

        async def read(**options):
            async with client(storage) as dataset:
                return len(await rows(dataset.to_stream(**options), 0, 29))

        async def main():
            perper.forget_loaded_versions()
            asked(server)
            assert await read(version=version, pin=False) == 15
            assert len(asked(server)) > version
            for _ in range(3):
                assert await read(version=version, pin=False) == 15
                [(method, prefix)] = asked(server)
                assert method == "LIST" and "_delta_log" not in prefix
            for _ in range(2):  # It is the latest one, so nothing else has to be read.
                assert await read(pin=False) == 15
                [(method, prefix)] = asked(server)
                assert method == "LIST" and "_delta_log" in prefix

            # What another client publishes is seen at once.
            assert await fill(server.storage(tmp_path / "author"), 100) > version
            async with client(storage) as dataset:
                assert len(await rows(dataset.to_stream(pin=False), 100, 109)) == 5
                assert await dataset.find_gaps(100, 109) == []
                assert await dataset.find_gaps(100, 109, version=version) == [(100, 109)]

            perper.forget_loaded_versions()
            asked(server)
            assert await read(version=version, pin=False) == 15
            assert len(asked(server)) > version

            # The store has the last word, whatever the cache and the memory have.
            [gone, *_] = [key for key in server.objects if "/data/" in key]
            del server.objects[gone]
            for _ in range(2):
                with pytest.raises(VersionUnavailableError):
                    await read(version=version, pin=False)

        run(main())


@pytest.mark.parametrize("is_reader", [True, False])
def test_a_table_over_the_limit_is_told(storage, tmp_path, caplog, is_reader):
    """Also when it is loaded only to write to it. Its log names 25,000 files that do
    not exist, which nobody looks for as long as no rows are read."""
    version = run(fill(storage, 0))
    [log] = (tmp_path / "data").rglob("_delta_log")
    actions = map(json.loads, (log / f"{version:020}.json").read_text().splitlines())
    added = [action["add"] for action in actions if "add" in action]
    [file] = [add for add in added if add["path"].startswith("data/")]
    files = [{"add": {**file, "path": f"data/all/{number}.parquet"}} for number in range(25_000)]
    (log / f"{version + 1:020}.json").write_text("\n".join(map(json.dumps, files)))

    async def main():
        async with client(storage) as dataset:
            for _ in range(2):  # It is told once.
                if is_reader:
                    assert (await dataset.latest_version()).table_version > version
                else:
                    request = await LocalBackend().open_request(dataset, 0, 9)
                    await request.wait()
                    await request.close()
                perper.forget_loaded_versions()

    caplog.set_level(logging.WARNING, "perper.dataset")
    run(main())
    [told] = [record.getMessage() for record in caplog.records]
    # Beside these files there are one with rows and one of Perper.
    assert told.startswith(f"table {client(storage).stream_id} has 25002 files")


CHILD = """
    import os, sys
    import perper
    from perper import VirtualDataset
    from support import Measurements, rows, run

    storage = perper.StorageConfig.local(sys.argv[1], cache_dir=sys.argv[2])
    dataset = VirtualDataset.create("m", Measurements, {"device": "A"}, storage=storage)
    stream = dataset.to_stream(version=int(sys.argv[3]), pin=False)
    dataset.storage  # Opened before the fork, like by whoever starts workers.

    async def read():
        return len(await rows(stream, 0, 29))

    child = os.fork()
    if child == 0:
        found = run(read()), run(read())
        os._exit(0 if found == (15, 15) else 1)
    assert os.waitpid(child, 0)[1] == 0
    print(run(read()))
"""


def test_a_forked_process_loads_for_itself(tmp_path):
    data, cache = tmp_path / "data", tmp_path / "cache"
    data.mkdir()
    version = run(fill(StorageConfig.local(str(data), cache_dir=str(cache)), 0, 10, 20))
    assert python(CHILD, data, cache, version).strip() == "15"
