"""A process reads the log of a version once, through any number of clients."""

import logging

import pytest

import perper
from perper import StorageConfig, VersionUnavailableError, VirtualDataset, _core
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


def test_a_table_over_the_limit_is_told(tmp_path, monkeypatch, caplog):
    """A real one has some 16,000 files. When it is told is tested in Rust."""
    storage = StorageConfig.local(str(tmp_path), cache_dir=str(tmp_path / "cache"))
    assert _core.take_large_tables() == []
    large = [(client(storage).stream_id, 16_500, 260 << 20)]
    monkeypatch.setattr(_core, "take_large_tables", lambda: [large.pop()] if large else [])
    caplog.set_level(logging.WARNING, "perper.dataset")
    run(fill(storage, 0, 10))
    messages = [record.getMessage() for record in caplog.records]
    [told] = [message for message in messages if "its log takes" in message]
    assert told.startswith(f"table {client(storage).stream_id} has 16500 files")
    assert "about 260 MiB" in told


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
