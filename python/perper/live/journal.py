"""The journal of records that are not published yet.

A directory holds segments that are only appended to. Every record has a length
and a checksum, so an unfinished end is recognized and left out. A segment
begins with the state before its first record. When everything in the segments
before it is published, they are removed.

Beside the segments there can be a note. It is what still has to be kept when
there is no room for a record any more, so its place is taken from the disk
before any record: two halves that are overwritten in turn, and the newer whole
one counts. A journal from before may be too full for that. Then it takes no
records until enough of it is removed.
"""

from __future__ import annotations

import errno
import fcntl
import json
import logging
import os
import struct
import zlib
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from perper.errors import PerperError, StorageError

_HEADER = struct.Struct("<4sII")
_MAGIC = b"PWAL"
_STATE = -1


def _log() -> logging.Logger:
    return logging.getLogger("perper.live")


class JournalFull(PerperError):
    """The records do not fit below the limit."""


class JournalBusy(PerperError):
    """Another process still has the journal."""


@dataclass
class _Segment:
    path: Path
    size: int
    #: The number of its last record, below every number while it has none.
    last: int = _STATE


@dataclass
class Recovered:
    """What a journal has kept."""

    state: dict[str, Any] | None = None
    #: The records as (number, content).
    records: list[tuple[int, bytes]] = field(default_factory=list)
    #: The last note.
    note: bytes = b""


def _framed(number: int, content: bytes) -> bytes:
    body = struct.pack("<q", number) + content
    return _HEADER.pack(_MAGIC, len(body), zlib.crc32(body)) + body


def _framed_size(length: int) -> int:
    return _HEADER.size + 8 + length


def _unframed(data: bytes) -> tuple[int, bytes] | None:
    """The number and the content at the beginning, if they are whole."""
    if len(data) < _framed_size(0):
        return None
    magic, length, checksum = _HEADER.unpack_from(data)
    body = data[_HEADER.size : _HEADER.size + length]
    if magic != _MAGIC or len(body) != length or zlib.crc32(body) != checksum:
        return None
    return struct.unpack_from("<q", body)[0], body[8:]


def _failed(path: Path, error: OSError) -> PerperError:
    """What it means that a segment cannot be written."""
    if error.errno in (errno.ENOSPC, errno.EDQUOT):
        return JournalFull(f"the disk of the journal is full: {error}")
    return StorageError(f"the journal {path} cannot be written: {error}")


def _is_at(file: Any, path: Path) -> bool:
    """Whether an open file is still the one at a path."""
    return path.exists() and os.path.samestat(os.fstat(file.fileno()), path.stat())


def first_state(directory: Path) -> dict[str, Any] | None:
    """The state at the beginning of a journal, whoever has it. ``None`` if it has none."""
    while True:
        paths = sorted(directory.glob("*.wal"))
        try:
            for path in paths:
                with open(path, "rb") as file:
                    head = file.read(_HEADER.size)
                    if len(head) == _HEADER.size:
                        head += file.read(_HEADER.unpack(head)[1])
                if (found := _unframed(head)) is not None and found[0] == _STATE:
                    return json.loads(found[1])
            return None
        except FileNotFoundError:
            continue  # Its owner has just removed this one, so there is a later one.


def last_note(directory: Path) -> bytes | None:
    """The last note of a journal, whoever has it. It is empty if there is none, and
    ``None`` if there is one that cannot be read."""
    try:
        whole, is_damaged = _notes_in((directory / "notes").read_bytes())
    except (FileNotFoundError, NotADirectoryError):
        return b""
    return None if is_damaged else max(whole, default=(0, b""))[1]


def _notes_in(content: bytes) -> tuple[list[tuple[int, bytes]], bool]:
    """The whole notes among the two halves, and whether both were written and none of
    them is whole. Otherwise the first note of all was not finished."""
    half = len(content) // 2
    halves = [content[:half], content[half:]]
    whole = [found for each in halves if (found := _unframed(each)) is not None]
    return whole, not whole and all(map(any, halves))


def last_written(directory: Path) -> int:
    """When something was written to a journal, in nanoseconds since the epoch."""
    paths = [*directory.glob("*.wal"), *directory.glob("notes")]
    return max((path.stat().st_mtime_ns for path in paths), default=0)


def move(path: Path, to: Path) -> None:
    """Gives a journal another name, also after a crash."""
    path.rename(to)
    directory = os.open(to.parent, os.O_RDONLY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)


class Journal:
    """Blocking operations, for one owner at a time. ``limit`` is a bound of
    the bytes on the disk that no operation exceeds."""

    def __init__(self, directory: Path, limit: int) -> None:
        self._directory = directory
        self._limit = limit
        self._segments: list[_Segment] = []
        self._file: Any = None
        self._lock: Any = None
        self._notes: Any = None
        # The size of one half, the one that is wanted, the last note, and how
        # often one was written.
        self._half = 0
        self._wanted = 0
        self._note = b""
        self._written = 0
        # The size of the last state at the beginning of a segment.
        self._head = 0
        self.truncations = 0

    @classmethod
    def open(
        cls, directory: str | os.PathLike[str], limit: int, note_bytes: int = 0
    ) -> tuple[Journal, Recovered]:
        """Takes the journal and reads what is left in it. A note can have up to
        ``note_bytes``, and room for it is taken as soon as there is enough."""
        directory = Path(directory)
        directory.mkdir(parents=True, exist_ok=True)
        journal = cls(directory, limit)
        journal._lock = open(directory / "lock", "ab")
        try:
            fcntl.flock(journal._lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError as error:
            journal._lock.close()
            raise JournalBusy(f"the journal {directory} is in use") from error
        try:
            if not _is_at(journal._lock, directory / "lock"):
                raise JournalBusy(f"the journal {directory} was just moved")
            found = journal._recover()
            if note_bytes:
                journal._read_notes()
                journal._wanted = max(journal._half, note_bytes + _framed_size(0))
                journal._reserve()
                found.note = journal._note
            return journal, found
        except BaseException:
            journal.close()
            raise

    @property
    def size(self) -> int:
        """The bytes on the disk."""
        return sum(segment.size for segment in self._segments) + 2 * self._half

    @property
    def note_bytes(self) -> int:
        """How long a note can be."""
        return (self._half or self._wanted) - _framed_size(0)

    def _recover(self) -> Recovered:
        found = Recovered()
        for path in sorted(self._directory.glob("*.wal")):
            content = path.read_bytes()
            records = self._parse(path, content)
            if not records or records[0][0] != _STATE:
                path.unlink()  # It was only begun, so the ones before it exist.
                continue
            if not self._segments:
                found.state = json.loads(records[0][1])
            found.records += records[1:]
            self._segments.append(_Segment(path, len(content), records[-1][0]))
            self._head = _framed_size(len(records[0][1]))
        return found

    def _parse(self, path: Path, content: bytes) -> list[tuple[int, bytes]]:
        records, at = [], 0
        while at < len(content):
            start, end = at + _HEADER.size, len(content) + 1
            if start <= len(content):
                magic, length, checksum = _HEADER.unpack_from(content, at)
                end = start + length
            is_whole = end <= len(content)
            if not is_whole or magic != _MAGIC or zlib.crc32(content[start:end]) != checksum:
                if is_whole and end < len(content):
                    raise StorageError(f"the journal {path} is damaged at the byte {at}")
                self.truncations += 1
                break
            [number] = struct.unpack_from("<q", content, start)
            records.append((number, content[start + 8 : end]))
            at = end
        return records

    def _read_notes(self) -> None:
        path, content = self._directory / "notes", b""
        path.with_suffix(".new").unlink(missing_ok=True)  # It was only begun.
        if path.exists():
            content = path.read_bytes()
        self._half = len(content) // 2
        whole, is_damaged = _notes_in(content)
        if is_damaged:
            raise StorageError(f"both notes of the journal {self._directory} are damaged")
        self._written, self._note = max(whole, default=(0, b""))
        if self._half:
            self._notes = open(path, "r+b", buffering=0)

    def _reserve(self) -> bool:
        """Takes the room for the notes. False if there is not enough of it."""
        half = self._wanted
        if self._half >= half:
            return True
        # The smaller ones stay until these are complete, and what ``append``
        # leaves for the next segments stays free too.
        if self.size + 2 * half + 2 * self._head > self._limit:
            return False
        path = self._directory / "notes"
        begun = path.with_suffix(".new")
        written = self._written + self._written % 2  # The first half has the even ones.
        try:
            with open(begun, "wb") as file:
                file.write(_framed(written, self._note).ljust(half, b"\0") + bytes(half))
                file.flush()
                os.fsync(file.fileno())
        except OSError as error:
            begun.unlink(missing_ok=True)
            if error.errno in (errno.ENOSPC, errno.EDQUOT):
                return False
            raise StorageError(f"the notes {begun} cannot be written: {error}") from error
        begun.rename(path)
        self._sync_directory()
        if self._notes is not None:
            self._notes.close()
        self._notes = open(path, "r+b", buffering=0)
        self._half, self._written = half, written
        return True

    def note(self, content: bytes) -> None:
        """Replaces the note and syncs it to the disk, whatever else is there."""
        data = _framed(self._written + 1, content)
        if len(data) > self._wanted:
            most = self._wanted - _framed_size(0)
            raise ValueError(f"a note of {len(content)} bytes is longer than {most}")
        if not self._reserve() and len(data) > self._half:
            raise StorageError(
                f"the journal {self._directory} has {self.size} of {self._limit} bytes from "
                f"before, which leaves no room to note what is missing: raise the limit by "
                f"{2 * self._wanted} bytes until they are published"
            )
        data = _framed(self._written + 1, content)
        view, at = memoryview(data), (self._written + 1) % 2 * self._half
        try:
            while view:
                done = os.pwrite(self._notes.fileno(), view, at)
                view, at = view[done:], at + done
            os.fsync(self._notes.fileno())
        except OSError as error:
            raise StorageError(
                f"the note of the journal {self._directory} cannot be written: {error}"
            ) from error
        self._written += 1
        self._note = content

    def append(self, records: list[tuple[int, bytes]], state: dict[str, Any]) -> None:
        """Adds records and syncs them to the disk. ``state`` is the one before
        them. Raises :class:`JournalFull` and writes nothing if there is no
        room for them."""
        data = b"".join(_framed(number, content) for number, content in records)
        head = _framed(_STATE, json.dumps(state).encode())
        begins = self._file is None or self._segments[-1].size >= self._limit // 8
        needed = len(data) + (len(head) if begins else 0)
        # There is always room left for the head of a next segment, without which
        # nothing could be removed any more. A state grows only by some digits.
        if not self._reserve() or self.size + needed + 2 * len(head) > self._limit:
            raise JournalFull(f"the journal {self._directory} has reached {self._limit} bytes")
        if begins:
            self._begin(head)
        self._write(data)
        if records:
            self._segments[-1].last = records[-1][0]

    def release(self, oldest_needed: int, state: dict[str, Any]) -> None:
        """Removes what lies before a record. ``state`` is the current one, and
        it replaces the last segment when nothing of that is needed. On a full
        disk that one stays, which is still right, and a later call replaces it."""
        if self._segments and self._segments[-1].last < oldest_needed:
            head = _framed(_STATE, json.dumps(state).encode())
            if self._segments[-1].size > 2 * len(head) and self.size + len(head) <= self._limit:
                try:
                    self._begin(head)
                except JournalFull as error:
                    _log().warning("the journal %s is not made smaller: %s", self._directory, error)
        while len(self._segments) > 1 and self._segments[0].last < oldest_needed:
            self._segments.pop(0).path.unlink()
        self._reserve()

    def _begin(self, head: bytes) -> None:
        """Starts the next segment. It takes records only once its state is on the
        disk, because without that nothing in it could be read back."""
        index = int(self._segments[-1].path.stem) + 1 if self._segments else 0
        path = self._directory / f"{index:012d}.wal"
        file = None
        try:
            file = open(path, "xb", buffering=0)
            view = memoryview(head)
            while view:
                view = view[file.write(view) :]
            os.fsync(file.fileno())
            self._sync_directory()
        except OSError as error:
            if file is not None:
                file.close()
                path.unlink()
            raise _failed(path, error) from error
        if self._file is not None:
            self._file.close()
        self._file = file
        self._segments.append(_Segment(path, len(head)))
        self._head = len(head)

    def _sync_directory(self) -> None:
        directory = os.open(self._directory, os.O_RDONLY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)

    def _write(self, data: bytes) -> None:
        segment, view = self._segments[-1], memoryview(data)
        try:
            while view:
                view = view[self._file.write(view) :]
            os.fsync(self._file.fileno())
        except OSError as error:
            # Whatever follows an unfinished record could not be read back.
            self._file.truncate(segment.size)
            self._file.seek(segment.size)
            raise _failed(segment.path, error) from error
        segment.size += len(data)

    def close(self) -> None:
        """Leaves the journal to its next owner."""
        if self._file is not None:
            self._file.close()
            self._file = None
        if self._notes is not None:
            self._notes.close()
        self._lock.close()
