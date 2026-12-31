"""Which files of a table are read to find what earlier releases have filled."""

import json
from types import SimpleNamespace

import pyarrow as pa
import pyarrow.parquet as pq
import pytest

from perper import LogicalStreamId, Storage, StorageConfig
from perper.dataset.earlier import ServiceFiles
from perper.errors import StorageError

ID, WRITER = "0123456789abcdef" * 2, "fedcba9876543210" * 2
#: A fill as the releases before the facts about fills have stored it.
FILL = {
    "type": "revision",
    "version": 1,
    "partition": "default",
    "change": {"rows": [{"source_position": "gap/default/one/10.0", "key": 10, "seq": 0}]},
}


class Table:
    """The log of a table with one more file, and that file."""

    def __init__(self, tmp_path, path, *, in_checkpoint):
        (tmp_path / "data").mkdir()
        config = StorageConfig.local(str(tmp_path / "data"), cache_dir=str(tmp_path / "cache"))
        storage, stream = Storage(config), LogicalStreamId("0" * 64)
        log = storage.local_log(stream)
        log.mkdir(parents=True)
        (log.parent / "service").mkdir()
        lines = pa.table({"__perper_service": [json.dumps(FILL)]})
        file = log.parent / path
        file.parent.mkdir(parents=True, exist_ok=True)
        pq.write_table(lines, file)
        if in_checkpoint:
            actions = pa.table({"add": pa.array([None, {"path": path}])})
            pq.write_table(actions, log / f"{1:020}.checkpoint.parquet")
        else:
            (log / f"{0:020}.json").write_text('{"protocol": {}}\n')
            (log / f"{1:020}.json").write_text(json.dumps({"add": {"path": path}}) + "\n")
        self._files = ServiceFiles(storage, stream)

    def fills(self):
        late = SimpleNamespace(kind="late")
        snapshot = SimpleNamespace(table_id="t", version=1, revisions_since=lambda _: [late])
        return self._files.earlier_fills(snapshot)


@pytest.mark.parametrize("in_checkpoint", [False, True])
@pytest.mark.parametrize(
    "name",
    [
        f"part-g1-a0-{ID}.parquet",
        f"opt-g12-a345-{ID}.parquet",
        f"part-w{WRITER}-g1-a0-{ID}.parquet",
        f"opt-w{WRITER}-g12-a345-{ID}.parquet",
    ],
)
def test_the_service_files_of_every_release_are_read(tmp_path, name, in_checkpoint):
    """With the writer in the name or, before writers had leases, without it."""
    [fill] = Table(tmp_path, f"service/{name}", in_checkpoint=in_checkpoint).fills()
    assert (fill.partition, fill.shard, fill.from_key, fill.rows) == (
        "default", "one", 10, ((10, 0),),
    )


@pytest.mark.parametrize("in_checkpoint", [False, True])
@pytest.mark.parametrize(
    "path",
    [
        f"service/../part-g1-a0-{ID}.parquet",
        f"service/../../../elsewhere/part-g1-a0-{ID}.parquet",
        f"service/../service/part-g1-a0-{ID}.parquet",
        f"service//part-g1-a0-{ID}.parquet",
        f"service/old/part-g1-a0-{ID}.parquet",
        "service/notes.parquet",
        f"service/other-g1-a0-{ID}.parquet",
        f"service/part-g01-a0-{ID}.parquet",
        f"service/part-g1-a0-{ID.upper()}.parquet",
        f"service/part-g1-a0-{ID}-1.parquet",
        f"service/part-w1-g1-a0-{ID}.parquet",
        f"service/part-g1-a0-{ID}.parquet.old",
        f"service/part-g1-a0-{ID}.parquet\n",
    ],
)
def test_no_other_file_is_read_as_a_service_file(tmp_path, path, in_checkpoint):
    """It is there and could be read, so only its path is the reason. And the next call
    does not go on without it."""
    table = Table(tmp_path, path, in_checkpoint=in_checkpoint)
    for _ in range(2):
        with pytest.raises(StorageError, match="names a service file that is not one"):
            table.fills()


@pytest.mark.parametrize("path", [f"data/all/part-g1-a0-{ID}.parquet", "elsewhere.parquet"])
def test_files_with_rows_are_not_asked_for_fills(tmp_path, path):
    assert Table(tmp_path, path, in_checkpoint=False).fills() == []
