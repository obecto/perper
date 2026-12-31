import pytest

from perper import StorageConfig, set_default_storage


@pytest.fixture
def storage(tmp_path):
    """An empty storage, also the default one."""
    directory = tmp_path / "data"
    directory.mkdir()
    config = StorageConfig.local(str(directory), cache_dir=str(tmp_path / "cache"))
    set_default_storage(config)
    yield config
    set_default_storage(None)


@pytest.fixture(scope="module")
def cluster():
    """The address of a small Ray cluster that only the tests of a module use."""
    pytest.importorskip("ray")
    from ray_cluster import small_cluster

    with small_cluster() as address:
        yield address
