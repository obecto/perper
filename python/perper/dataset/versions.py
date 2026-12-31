"""Published versions, what they were made of, and what keeps them readable."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from datetime import UTC, datetime
from typing import Self

from perper import _core
from perper.errors import ConfigurationError


@dataclass(frozen=True)
class DatasetVersion:
    """One published version of a dataset, by everything that identifies it."""

    stream_id: str
    #: A table that is made anew at the same address has another one.
    table_id: str
    generation: int
    #: Counts the versions of this table alone.
    table_version: int
    code_version: str
    schema_version: str


@dataclass(frozen=True)
class PartInfo:
    """A published part: its keys, the proof of its rows and its inputs."""

    partition: str
    interval: tuple[int, int]
    #: Zero is a proof that the interval is empty.
    rows: int
    #: The digest of the rows, as hexadecimal digits.
    checksum: str
    published_version: int
    #: By role: the stream, the version of its table and the keys that were read.
    inputs: Mapping[str, tuple[str, int, tuple[tuple[int, int], ...]]]

    @classmethod
    def _of(cls, part: _core.PartRecord) -> Self:
        inputs = {
            role: (str(stream), version, tuple(each.as_closed() for each in ranges))
            for role, (stream, version, ranges) in part.inputs.items()
        }
        return cls(
            partition=part.partition,
            interval=part.interval.as_closed(),
            rows=part.rows,
            checksum=part.checksum,
            published_version=part.version,
            inputs=inputs,
        )


@dataclass(frozen=True)
class EditionLease:
    """Keeps one version readable for an edition that was published from it."""

    edition_id: str
    table_version: int
    owner: str
    #: The digest of the manifest of the edition, as hexadecimal digits.
    manifest_sha256: str
    #: When the protection ends by itself. ``None`` means only by a release.
    until_utc: datetime | None = None

    @classmethod
    def _of(cls, lease: _core.EditionRecord) -> Self:
        until = lease.until_utc
        return cls(
            edition_id=lease.edition_id,
            table_version=lease.table_version,
            owner=lease.owner,
            manifest_sha256=lease.manifest_sha256,
            until_utc=None if until is None else datetime.fromisoformat(until),
        )


def utc_text(name: str, time: datetime | None) -> str | None:
    """A moment for the storage. One without a time zone could mean any."""
    if time is None:
        return None
    if time.tzinfo is None:
        raise ConfigurationError(f"{name} needs a time zone, got {time!r}")
    return time.astimezone(UTC).isoformat()
