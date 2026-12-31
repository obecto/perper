"""The folder of the local copies: Perper deletes there only what it has written itself."""

import os
import shutil

import pytest

from perper import CACHE_COPIES_FOLDER as COPIES
from perper import StorageConfig, VirtualDataset
from perper.errors import ConfigurationError
from support import Measurements, rows, run

A = {"device": "A"}


@pytest.mark.parametrize("limit", [None, 1])
def test_an_empty_cache_dir_is_an_error_and_not_the_working_directory(tmp_path, monkeypatch, limit):
    monkeypatch.chdir(tmp_path)
    (tmp_path / "data").mkdir()
    storage = StorageConfig.local("data", cache_dir="", cache_max_bytes=limit)

    async def main():
        async with VirtualDataset.create("m", Measurements, A, storage=storage) as dataset:
            await dataset.ensure_data(0, 9)

    with pytest.raises(ConfigurationError, match="cache_dir is empty"):
        run(main())
    assert os.listdir(tmp_path) == ["data"]


def test_a_link_in_the_place_of_the_copies_is_an_error(tmp_path):
    """Perper would delete the files of somebody else through it."""
    for name in ("data", "cache", "elsewhere"):
        (tmp_path / name).mkdir()
    foreign, link = tmp_path / "elsewhere" / "foreign", tmp_path / "cache" / COPIES
    foreign.write_bytes(b"not a copy")
    link.symlink_to(foreign.parent)
    storage = StorageConfig.local(str(tmp_path / "data"), cache_dir=str(tmp_path / "cache"), cache_max_bytes=1)

    async def main():
        async with VirtualDataset.create("m", Measurements, A, storage=storage) as dataset:
            await dataset.ensure_data(0, 9)

    with pytest.raises(ConfigurationError, match=str(link)):
        run(main())
    assert os.listdir(foreign.parent) == ["foreign"] and foreign.read_bytes() == b"not a copy"


def test_the_limit_of_the_cache_leaves_what_others_keep_in_the_folder(tmp_path):
    """Also under the names of the copies, where the packages before this one had theirs."""
    cache = tmp_path / "cache"
    (tmp_path / "data").mkdir()

    def read(limit):
        storage = StorageConfig.local(str(tmp_path / "data"), cache_dir=str(cache), cache_max_bytes=limit)

        async def main():
            async with VirtualDataset.create("m", Measurements, A, storage=storage) as dataset:
                await dataset.ensure_data(0, 9)
                return await rows(dataset.to_stream(), 0, 9)

        return run(main())

    found = read(None)
    assert len(found) == 5 and os.listdir(cache) == [COPIES]
    names = os.listdir(cache / COPIES)
    assert len(names) >= 2
    shutil.rmtree(cache / COPIES)

    (cache / "folder").mkdir()
    others = [cache / name for name in (*names[1:], "rows.parquet", "folder/inside")]
    for path in others:
        path.write_bytes(b"not a copy")
        os.utime(path, (0, 0))  # Older than every copy.
    link = cache / names[0]
    link.symlink_to(others[-1])
    for _ in range(2):
        assert read(1) == found
        assert [path.read_bytes() for path in others] == [b"not a copy"] * len(others)
        assert {os.stat(path).st_mtime for path in others} == {0}
        assert link.is_symlink()
        assert os.listdir(cache / COPIES) == []
