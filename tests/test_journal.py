"""The journal on the disk and the clock of a shard."""

import os
import resource
import shutil
from contextlib import contextmanager

import pytest

from perper.errors import StorageError
from perper.live.clock import ShardClock
from perper.live.journal import Journal, JournalBusy, JournalFull


def opened(directory, limit=10_000):
    journal, found = Journal.open(directory, limit)
    return journal, found


def on_disk(directory):
    return sum(os.path.getsize(directory / name) for name in os.listdir(directory))


def test_records_survive_and_go_when_nobody_needs_them(tmp_path):
    journal, found = opened(tmp_path)
    assert found.state is None and found.records == []
    journal.append([(0, b"a"), (1, b"b")], {"at": 0})
    journal.append([(2, b"c")], {"at": 1})
    journal.close()

    journal, found = opened(tmp_path)
    assert found.state == {"at": 0}
    assert found.records == [(0, b"a"), (1, b"b"), (2, b"c")]
    journal.append([(3, b"d" * 500)], {"at": 2})
    journal.release(3, {"at": 3})  # Only the last one is needed.
    journal.close()

    journal, found = opened(tmp_path)
    assert found.state == {"at": 2} and [number for number, _ in found.records] == [3]
    journal.release(4, {"at": 4})
    journal.close()


def test_the_limit_holds_for_the_disk_at_every_moment(tmp_path):
    limit = 4000
    journal, _ = opened(tmp_path, limit)
    kept, refused, oldest = 0, 0, 0
    for number in range(400):
        try:
            journal.append([(number, bytes(number % 90))], {"at": number})
            kept += 1
        except JournalFull:
            refused += 1
            oldest = number - 5
            journal.release(oldest, {"at": number})
        assert on_disk(tmp_path) == journal.size <= limit
    assert kept > 300 and refused > 5
    journal.close()
    _, found = opened(tmp_path, limit)
    assert [n for n, _ in found.records][-1] == 399
    with pytest.raises(JournalFull):
        opened(tmp_path / "other", limit)[0].append([(0, bytes(limit))], {})
    assert on_disk(tmp_path / "other") == 0


@contextmanager
def files_up_to(size):
    """The system refuses every write behind this place of a file."""
    before = resource.getrlimit(resource.RLIMIT_FSIZE)
    resource.setrlimit(resource.RLIMIT_FSIZE, (size, before[1]))
    try:
        yield
    finally:
        resource.setrlimit(resource.RLIMIT_FSIZE, before)


@pytest.mark.parametrize("how", ["the first segment", "a next segment", "a release"])
def test_records_after_a_state_that_could_not_be_written_survive(tmp_path, how):
    journal, _ = opened(tmp_path / "journal")
    kept = []
    if how != "the first segment":
        kept = [(0, b"a" * 2000)]
        journal.append(kept, {"at": 0})
    before = sorted(os.listdir(tmp_path / "journal"))
    # A part of the state gets to the disk.
    with files_up_to(20), pytest.raises(StorageError, match="cannot be written"):
        if how == "a release":
            journal.release(1, {"at": 1})
        else:
            journal.append([(1, b"b")], {"at": 1})
    assert sorted(os.listdir(tmp_path / "journal")) == before
    assert journal.size == on_disk(tmp_path / "journal")

    for record in ((1, b"b"), (2, b"c")):
        journal.append([record], {"at": record[0]})
        kept.append(record)
        # What a crash at this moment leaves behind.
        crashed = shutil.copytree(tmp_path / "journal", tmp_path / f"crashed-{record[0]}")
        again, found = opened(crashed)
        assert found.records == kept
        assert found.state == {"at": 1 if how == "the first segment" else 0}
        again.close()
    journal.close()


def test_an_unfinished_end_is_left_out_and_damage_is_reported(tmp_path):
    journal, _ = opened(tmp_path)
    journal.append([(0, b"first")], {})
    journal.append([(1, b"second")], {})
    journal.close()
    [segment] = tmp_path.glob("*.wal")
    content = segment.read_bytes()

    segment.write_bytes(content[:-3])
    journal, found = opened(tmp_path)
    assert found.records == [(0, b"first")] and journal.truncations == 1
    journal.append([(1, b"again")], {})
    journal.close()
    journal, found = opened(tmp_path)
    assert found.records == [(0, b"first"), (1, b"again")]
    journal.close()

    segment.write_bytes(content.replace(b"first", b"fiRst"))
    with pytest.raises(StorageError, match="damaged"):
        opened(tmp_path)


def test_a_note_has_its_room_from_the_beginning(tmp_path):
    limit = 2000
    journal, found = Journal.open(tmp_path, limit, 300)
    assert found.note == b"" and journal.note_bytes == 300
    room = on_disk(tmp_path)
    assert room == journal.size == 2 * (300 + 20)
    with pytest.raises(JournalFull):
        for number in range(100):
            journal.append([(number, bytes(100))], {})
    # No other record fits, but the note takes nothing more.
    size = on_disk(tmp_path)
    for content in (b"first", b"second", b"n" * 300):
        journal.note(content)
        assert on_disk(tmp_path) == journal.size == size <= limit
    with pytest.raises(ValueError, match="longer than 300"):
        journal.note(bytes(301))
    journal.close()

    journal, found = Journal.open(tmp_path, limit, 300)
    assert found.note == b"n" * 300 and found.records
    journal.close()
    # It can become longer where there is room for both, and never shorter.
    for wanted, room in ((400, 400), (10, 400)):
        journal, found = Journal.open(tmp_path, limit + 1000, wanted)
        assert found.note == b"n" * 300 and journal.note_bytes == room
        journal.close()


def full_journal(directory, limit, size):
    """A journal of ``size`` bytes from a version that knew no notes."""
    state = {"at": 0}
    journal, _ = Journal.open(directory, limit)
    head = 20 + len(b'{"at": 0}')  # Each of both segments begins with the state.
    journal.append([(0, bytes(size - 2 * head - 20 - 120))], state)
    journal.append([(1, bytes(100))], state)
    journal.close()
    assert on_disk(directory) == size


def test_a_full_journal_from_before_stays_below_its_limit(tmp_path):
    limit = 4000
    full_journal(tmp_path, limit, 3592)
    journal, found = Journal.open(tmp_path, limit, 500)
    assert [number for number, _ in found.records] == [0, 1] and found.note == b""
    assert on_disk(tmp_path) == journal.size == 3592
    # Without the room for a note it takes nothing, and says what would help.
    with pytest.raises(JournalFull):
        journal.append([(2, b"x")], {"at": 2})
    with pytest.raises(StorageError, match="raise the limit by 1040 bytes"):
        journal.note(b"missing")
    journal.release(0, {"at": 0})  # Both records are still needed.
    assert on_disk(tmp_path) == journal.size == 3592

    # What is published makes room, first for the notes and then for records.
    journal.release(2, {"at": 2})
    assert on_disk(tmp_path) == journal.size <= limit and journal.size > 1040
    journal.note(b"missing")
    for number in range(2, 100):
        try:
            journal.append([(number, bytes(100))], {"at": number})
        except JournalFull:
            break
        assert on_disk(tmp_path) == journal.size <= limit
    assert number > 10
    journal.close()
    journal, found = Journal.open(tmp_path, limit, 500)
    assert found.note == b"missing" and len(found.records) == number - 2
    journal.close()


def test_longer_notes_wait_for_their_room(tmp_path):
    limit = 4000
    journal, _ = Journal.open(tmp_path, limit, 100)
    journal.note(b"short")
    for number in range(100):
        try:
            journal.append([(number, bytes(100))], {})
        except JournalFull:
            break
    journal.close()
    (tmp_path / "notes.new").write_bytes(bytes(10))  # Somebody had begun it.

    journal, found = Journal.open(tmp_path, limit, 500)
    assert found.note == b"short" and journal.note_bytes == 100
    assert on_disk(tmp_path) == journal.size <= limit
    journal.note(b"still")
    with pytest.raises(StorageError, match="no room"):
        journal.note(bytes(300))
    journal.release(number, {})
    assert journal.note_bytes == 500 and on_disk(tmp_path) == journal.size <= limit
    journal.note(b"n" * 500)
    journal.close()
    journal, found = Journal.open(tmp_path, limit, 500)
    assert found.note == b"n" * 500
    journal.close()


@pytest.mark.parametrize("before", [1, 2, 3])
def test_an_unfinished_note_leaves_the_one_before_it(tmp_path, before):
    journal, _ = Journal.open(tmp_path, 10_000, 100)
    for number in range(before):
        journal.note(b"note %d" % number)
    journal.close()
    path = tmp_path / "notes"
    known = path.read_bytes()
    journal, found = Journal.open(tmp_path, 10_000, 100)
    assert found.note == b"note %d" % (before - 1)
    journal.note(b"unfinished")
    journal.close()

    # Whatever part of the next one is on the disk, one of both is whole.
    written = path.read_bytes()
    changed = [at for at in range(len(known)) if known[at] != written[at]]
    path.write_bytes(written[: changed[-1]] + known[changed[-1] :])
    journal, found = Journal.open(tmp_path, 10_000, 100)
    assert found.note == b"note %d" % (before - 1)
    journal.note(b"again")
    journal.close()
    journal, found = Journal.open(tmp_path, 10_000, 100)
    assert found.note == b"again"
    journal.close()

    path.write_bytes(bytes(b ^ 1 for b in path.read_bytes()))
    with pytest.raises(StorageError, match="damaged"):
        Journal.open(tmp_path, 10_000, 100)


def test_a_journal_has_one_owner(tmp_path):
    journal, _ = opened(tmp_path)
    with pytest.raises(JournalBusy):
        opened(tmp_path)
    journal.close()
    opened(tmp_path)[0].close()


def test_the_clock_completes_only_what_has_passed():
    clock = ShardClock(tolerance_ns=5)
    assert (clock.read(100, 0), clock.closed) == (100, 99)
    assert (clock.read(99, 1), clock.closed) == (100, 99)
    assert (clock.read(101, 2), clock.closed) == (101, 100)
    assert (clock.read(1000, 3), clock.closed) == (1000, 100)  # A step forward.
    assert (clock.read(500, 4), clock.closed) == (1000, 100)  # And back.
    assert [step.step_ns for step in clock.steps] == [898, -501]
    assert (clock.read(1001, 505), clock.closed) == (1001, 1000)
    # Another connection does not know whether its first reading can be trusted.
    later = ShardClock(tolerance_ns=5, maximum=1001)
    assert (later.read(2000, 0), later.closed) == (2000, None)
    assert (later.read(2001, 1), later.closed) == (2001, 2000)
