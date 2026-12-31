"""What releases before the ``filled/`` facts have filled.

They gave each record of a gap the position ``gap/<partition>/<shard>/<first key of
the gap>.<index>`` and said nothing else. The core knows these positions and does not
tell them, so they are read from the service files of the table.
"""

from __future__ import annotations

import json
import re
from collections.abc import Callable, Iterable, Mapping
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, replace
from typing import TYPE_CHECKING, Any

from perper.errors import StorageError
from perper.live.events import FILLS, GAPS, Gap, fills_among, gaps_among

if TYPE_CHECKING:
    from perper import _core

#: Only lines with one of these can be about gaps.
_MARKS = tuple(f'"{kind}' for kind in (*GAPS, *FILLS))
_COLUMN = "__perper_service"
#: The names that the core gives to service files, and has ever given: of a publication
#: or of a merge, and since writers have leases also with the writer. The same rule is
#: ``parse_path`` in the core.
_SERVICE_FILE = re.compile(
    r"service/(part|opt)-(w[0-9a-f]{32}-)?g(0|[1-9][0-9]*)-a(0|[1-9][0-9]*)-[0-9a-f]{32}\.parquet"
)
#: How many files are read at once.
_READERS = 8


@dataclass(frozen=True)
class EarlierFill:
    """One fill of an earlier release. It had no occurrence, so it was the first."""

    partition: str
    shard: str
    from_key: int
    #: Why the records were lost, or ``None`` if nothing in the table says so.
    reason: str | None
    #: The key and the place among the rows of that key, for each record.
    rows: tuple[tuple[int, int], ...]
    #: The declared gap that it has ended. It had none when it came before the table
    #: heard of the gap, or was only for a part of one.
    ended: Gap | None
    #: The gaps of the shard that were open after it.
    left: tuple[Gap, ...]

    @property
    def gaps(self) -> list[Gap]:
        """What was filled, once for each reason that it can have had."""
        if self.ended is not None:
            return [self.ended]
        # Only these two can be lost with keys that are published already.
        reasons = ("overflow", "source") if self.reason is None else (self.reason,)
        place = (self.partition, self.shard, self.from_key, max(self.rows)[0])
        return [Gap(*place, (), reason, 0) for reason in reasons]

    def concerns(self, gap: Gap, key: int, declared: Iterable[Gap]) -> bool:
        """Whether its records with a key are records of this gap, among the declared
        ones of the table. If not, they were lost again after it. The gap says which
        loss it is."""
        if gap.occurrence or (gap.partition, gap.shard) != (self.partition, self.shard):
            return False
        if self.reason not in (None, gap.reason):
            return False
        is_open, was_open = (
            any(e.loss == gap.loss and e.from_key <= key <= e.to_key for e in gaps)
            for gaps in (declared, self.left)
        )
        if self.reason is None:
            return not is_open
        # The table can hear of a gap after its records.
        return self.ended is None or was_open or not is_open


class ServiceFiles:
    """The lines about gaps in the service files of a table. A file never changes, so
    each is read once.

    Only the log says which files a version has. The directory can also have those that
    a failed or refused commit has left behind."""

    def __init__(self, storage: _core.Storage, stream_id: _core.LogicalStreamId) -> None:
        self._files, self._table = _place_of(storage, stream_id)
        self._lines: dict[str, list[dict[str, Any]]] = {}
        #: The service files of a version, and which table and version this is.
        self._active: set[str] = set()
        self._state: tuple[str, int] = ("", -1)

    def earlier_fills(self, snapshot: _core.Snapshot) -> list[EarlierFill]:
        """All of them, from the first to the last. This reads files."""
        if not any(revision.kind == "late" for revision in snapshot.revisions_since(0)):
            return []
        try:
            self._follow(snapshot.table_id, snapshot.version)
            unread = self._read(self._active - self._lines.keys(), self._lines_of)
        except OSError as error:
            raise StorageError(f"the service files of a table cannot be read: {error}") from error
        self._lines = {n: rows for n, rows in (self._lines | unread).items() if n in self._active}
        revisions: dict[int, dict[str, Any]] = {}
        facts: dict[int, dict[str, str | None]] = {}
        for line in (line for lines in self._lines.values() for line in lines):
            if line["type"] == "fact":
                facts.setdefault(line["version"], {})[line["name"]] = line.get("value")
            else:
                revisions[line["version"]] = line
        return _fills(revisions, facts)

    def _follow(self, table_id: str, version: int) -> None:
        """Finds the active service files of a version from those of an earlier one or
        of a checkpoint."""
        known, done = self._state
        if known != table_id or done > version:
            self._active, done = self._checkpoint(version)
        try:
            self._replay(done, version)
        except FileNotFoundError:
            # Entries that a checkpoint has replaced can be gone.
            self._active, done = self._checkpoint(version)
            self._replay(done, version)
        self._state = table_id, version

    def _checkpoint(self, version: int) -> tuple[set[str], int]:
        from pyarrow import fs, parquet

        infos = self._files.get_file_info(fs.FileSelector(f"{self._table}/_delta_log"))
        names = (re.fullmatch(r"(\d{20})\.checkpoint\.parquet", info.base_name) for info in infos)
        found = [int(name[1]) for name in names if name and int(name[1]) <= version]
        if not found:
            return set(), -1
        last = max(found)
        path = f"{self._table}/_delta_log/{last:020}.checkpoint.parquet"
        with self._files.open_input_file(path) as file:
            checkpoint = parquet.ParquetFile(file)
            added = checkpoint.read(columns=["add.path"], use_threads=False).column("add")
        paths = (add["path"] for add in added.to_pylist() if add)
        return {path for path in paths if path and _is_service(path)}, last

    def _replay(self, done: int, version: int) -> None:
        active = set(self._active)
        for actions in self._read(range(done + 1, version + 1), self._entry).values():
            for action in actions:
                if (add := action.get("add")) and _is_service(add["path"]):
                    active.add(add["path"])
                elif remove := action.get("remove"):
                    active.discard(remove["path"])
        self._active = active

    def _entry(self, version: int) -> list[dict[str, Any]]:
        with self._files.open_input_file(f"{self._table}/_delta_log/{version:020}.json") as file:
            return [json.loads(line) for line in file.read().splitlines() if line]

    @staticmethod
    def _read(names: Iterable[Any], read: Callable[[Any], Any]) -> dict[Any, Any]:
        names = list(names)
        with ThreadPoolExecutor(_READERS) as readers:
            return dict(zip(names, readers.map(read, names), strict=True))

    def _lines_of(self, name: str) -> list[dict[str, Any]]:
        from pyarrow import parquet

        with self._files.open_input_file(f"{self._table}/{name}") as file:
            table = parquet.read_table(file, columns=[_COLUMN], use_threads=False)
        texts = table.column(0).to_pylist()
        lines = (json.loads(t) for t in texts if any(mark in t for mark in _MARKS))
        return [line for line in lines if line["type"] in ("revision", "fact")]


def _is_service(path: str) -> bool:
    """Whether a file of the log is a service file. The log is data, so a path that only
    begins like one is refused before anything is opened: it can lead elsewhere."""
    if not path.startswith("service/"):
        return False
    if _SERVICE_FILE.fullmatch(path) is None:
        raise StorageError(f"the log of a table names a service file that is not one: {path!r}")
    return True


def _place_of(storage: _core.Storage, stream_id: _core.LogicalStreamId) -> tuple[Any, str]:
    from pyarrow import fs

    if (log := storage.local_log(stream_id)) is not None:
        return fs.LocalFileSystem(), str(log.parent)
    make, (bucket, region) = storage.config.__reduce__()
    options = make.keywords
    files = fs.S3FileSystem(
        access_key=options.get("access_key_id"),
        secret_key=options.get("secret_access_key"),
        session_token=options.get("session_token"),
        region=region,
        endpoint_override=options["endpoint"],
        scheme="http" if options["allow_http"] else "https",
        force_virtual_addressing=options["virtual_hosted_style"],
    )
    parts = (bucket, options["root_prefix"].strip("/"), "tables", stream_id.hex)
    return files, "/".join(part for part in parts if part)


def _fills(
    revisions: Mapping[int, Mapping[str, Any]], facts: Mapping[int, Mapping[str, str | None]]
) -> list[EarlierFill]:
    fills: list[EarlierFill] = []
    known: dict[str, str | None] = {}
    for version in sorted({*revisions, *facts}):
        before = gaps_among(known)
        changed = facts.get(version, {})
        known |= changed
        after = gaps_among(known)
        # The first that the table hears of a gap says why its records were lost.
        told = [g for n, g in {**after, **fills_among(known)}.items() if changed.get(n)]
        for index, fill in enumerate(fills):
            if fill.reason is None:
                same = [g.reason for g in told if _begins(g, fill) and not g.occurrence]
                fills[index] = replace(fill, reason=same[0] if same else None)
        if version in revisions and (fill := _fill_of(revisions[version])) is not None:
            ended = [g for n, g in before.items() if n not in after and _begins(g, fill)]
            left = [g for g in after.values() if _is_of(g, fill)]
            holds = [g for g in left if g.from_key <= fill.from_key <= g.to_key]
            reasons = [gap.reason for gap in (*ended, *holds)]
            fills.append(
                replace(
                    fill,
                    reason=reasons[0] if reasons else None,
                    ended=ended[0] if ended else None,
                    left=tuple(left),
                )
            )
    return fills


def _is_of(gap: Gap, fill: EarlierFill) -> bool:
    return (gap.partition, gap.shard) == (fill.partition, fill.shard)


def _begins(gap: Gap, fill: EarlierFill) -> bool:
    return _is_of(gap, fill) and gap.from_key == fill.from_key


def _fill_of(revision: Mapping[str, Any]) -> EarlierFill | None:
    """The records that a revision has added, if it was a fill of an earlier release."""
    partition, rows = revision["partition"], revision["change"]["rows"]
    pattern = rf"gap/{re.escape(partition)}/(.*)/(-?\d+)\.\d+"
    match = re.fullmatch(pattern, rows[0]["source_position"], re.DOTALL)
    if match is None:
        return None
    places = tuple((row["key"], row["seq"]) for row in rows)
    return EarlierFill(partition, match[1], int(match[2]), None, places, None, ())
