"""What §7.6 wants to be measured: a sustained load with a burst, the catalog,
and the maintenance beside readers and writers.

The tests check what has to hold on any machine and print the numbers. To see
them::

    pytest tests/test_acceptance_operations.py -rP
"""

import asyncio
import statistics
import time
from collections import Counter

import pytest

from acceptance_sources import Load
from live_support import covered, published_through, until
from perper import resolver
from perper._core import Storage
from perper.dataset import MaintenanceConfig
from ray_sources import Parts
from s3_server import S3Server
from support import rows, run
from test_acceptance_section7 import Place, keys

MIB = 1 << 20


@pytest.fixture(params=["local", "ray"])
def place(request, tmp_path):
    if request.param == "ray":
        request.getfixturevalue("cluster")
    return Place(request.param, tmp_path)


def show(title, **numbers):
    print(title)
    for name, value in numbers.items():
        text = f"{value:,.3f}" if isinstance(value, float) else value
        print(f"  {name.replace('_', ' '):<44} {text}")


# A sustained load and a burst

RATE = 10_000
BURST = 100_000
#: Seconds with the sustained rate before and after the burst.
BEFORE, AFTER = 5, 8
#: The bytes of the columns ``key``, ``seq`` and ``text``.
ROW_BYTES = 116


def test_a_burst_is_caught_up_under_a_sustained_load(place):
    phases = [["steady", BEFORE, RATE], ["burst", 0, BURST], ["after", AFTER, RATE]]
    total = RATE * (BEFORE + AFTER) + BURST

    async def main():
        load = place.dataset(Load, {"phases": phases}, id="load", flush=0.25, on=place.live())
        lease = await load.start_live()
        samples = []

        async def sample():
            status = await load.status()
            live = status["live"]
            partition = live["partitions"].get("default", {})
            samples.append(
                {
                    "at": time.time(),
                    "rows": live["rows"],
                    "bytes": live["bytes"],
                    "published": status["counters"]["published_rows"],
                    "written": status["counters"]["bytes_written"],
                    "backlog": partition.get("unpublished_rows", 0),
                    "backlog_bytes": live["unpublished_bytes"],
                    "journal": live["journal_bytes"],
                    "memory": status["writing"]["memory_bytes"],
                }
            )
            return status

        def highest(name, found):
            return max(each[name] for each in found)

        async def is_over():
            await sample()
            await asyncio.sleep(0.1)
            return await published_through(load, total)

        await sample()
        place.desk.allow("load")
        await until(is_over, 90)

        async def is_noted():
            """The rows are in the table a moment before the status says so, and
            the journal is emptied after that."""
            status = await sample()
            is_empty = samples[-1]["backlog"] == samples[-1]["backlog_bytes"] == 0
            has_shrunk = samples[-1]["journal"] < highest("journal", samples)
            return status if is_empty and has_shrunk else None

        last = await until(is_noted)
        moments = dict(tuple(what) for _, *what in place.desk.notes("phase"))

        def during(start, end):
            return [found for found in samples if start <= found["at"] <= end]

        def rate(name, found):
            return (found[-1][name] - found[0][name]) / (found[-1]["at"] - found[0]["at"])

        # The first second fills the pipeline.
        steady = during(moments["steady"] + 1, moments["burst"])
        burst_over = moments["after"]
        later = during(moments["burst"], samples[-1]["at"])
        usual = highest("backlog", steady)
        peak = max(later, key=lambda found: found["backlog"])
        caught_up = next(
            found["at"]
            for found in later
            if found["at"] > max(peak["at"], burst_over) and found["backlog"] <= usual
        )
        catching = during(moments["burst"], caught_up)
        show(
            f"{place.kind}: {RATE:,} rows/s of {ROW_BYTES} bytes, then {BURST:,} rows at once",
            sustained_input_rows_per_second=rate("rows", steady),
            sustained_input_MiB_per_second=rate("bytes", steady) / MIB,
            sustained_published_rows_per_second=rate("published", steady),
            sustained_written_MiB_per_second=rate("written", steady) / MIB,
            sustained_highest_backlog_rows=usual,
            sustained_highest_writer_memory_MiB=highest("memory", steady) / MIB,
            sustained_highest_journal_MiB=highest("journal", steady) / MIB,
            burst_seconds_to_give=moments["after"] - moments["burst"],
            burst_highest_backlog_rows=peak["backlog"],
            burst_highest_backlog_MiB=highest("backlog_bytes", later) / MIB,
            burst_highest_writer_memory_MiB=highest("memory", later) / MIB,
            burst_highest_journal_MiB=highest("journal", later) / MIB,
            catching_up_published_rows_per_second=rate("published", catching),
            catching_up_seconds_after_the_burst=caught_up - burst_over,
            journal_MiB_at_the_end=samples[-1]["journal"] / MIB,
            transactions=last["counters"]["commits"],
        )
        await load.stop_live(lease)

        # It keeps up with the sustained load, and the burst is gone before that ends.
        assert rate("published", steady) >= 0.7 * rate("rows", steady) > 0
        assert usual < 3 * RATE < peak["backlog"]
        assert caught_up < moments["end"]
        # What is published leaves the memory and the journal.
        assert samples[-1]["backlog"] == samples[-1]["backlog_bytes"] == 0
        assert samples[-1]["journal"] < highest("journal", later)
        # Every record is there once.
        assert last["live"]["rows"] == last["counters"]["published_rows"] == total
        assert last["live"]["overflows"] == last["live"]["gaps"] == 0
        assert await covered(load) == [(1, total)] and await load.declared_gaps() == []
        snapshot = await load._snapshot()
        found = [batch.rows["seq"] async for batch in snapshot.read_batches(1, total, ["default"])]
        assert [seq for column in found for seq in column.to_pylist()] == list(range(1, total + 1))

    run(main(), timeout=150)


# The catalog


def in_catalog(requests):
    return Counter(method for method, key in requests if "catalog/" in key)


def test_the_catalog_is_fast_to_show_and_not_needed_to_read(place):
    """How soon others find a new dataset, what a search asks the store for, and
    that a reader who knows the dataset does not search."""
    count = 5

    async def main(server):
        def storage(name):
            return server.storage(place.path / name)

        def dataset(size, name="writer"):
            return place.dataset(Parts, {"size": size}, storage=storage(name))

        first, seconds = dataset(1), []
        assert await resolver.list_instances("parts", storage=storage("other")) == []

        async def is_listed():
            return await resolver.list_instances("parts", storage=storage("other"))

        looking = asyncio.ensure_future(until(is_listed))
        await first.ensure_data(0, 0)
        [found] = await looking
        listed_at = time.time()
        assert found.stream_id == first.stream_id
        # The store has the moments when the rows and the entry were written.
        commits = [
            server.times[key]
            for key in server.objects
            if "/_delta_log/" in key and b"PERPER PUBLISH" in server.objects[key]
        ]
        [entry] = [server.times[key] for key in server.objects if key.startswith("catalog/")]
        seconds = {"written": entry - min(commits), "listed": listed_at - min(commits)}
        assert 0 <= seconds["written"] <= seconds["listed"] < 10

        for size in range(2, count + 1):
            await dataset(size).ensure_data(0, 9)
        server.page_size = 2
        asked = {}
        reader = storage("reader")
        opened = Storage(reader)
        for kind in ("without a cache", "with a cache"):
            begin = len(server.requests)
            assert len(await resolver.list_instances("parts", storage=opened)) == count
            asked[kind] = server.requests[begin:]
            assert in_catalog(asked[kind]).total() == len(asked[kind])
        again = len(server.requests)  # Another process with the same cache.
        assert len(await resolver.list_instances("parts", storage=Storage(reader))) == count
        asked["another process with the cache"] = server.requests[again:]
        pages = {kind: in_catalog(found)["LIST"] for kind, found in asked.items()}
        entries = {kind: in_catalog(found)["GET"] for kind, found in asked.items()}
        assert set(pages.values()) == {3}
        assert list(entries.values()) == [count, 0, 0]

        # A client that knows the definition reads without the catalog, from an
        # empty cache and from a full one.
        known = dataset(1, "direct")
        direct = {}
        for kind in ("empty", "full"):
            begin = len(server.requests)
            assert await rows(known.to_stream(), 0, 0) == [(0, {"x": 0})]
            direct[kind] = server.requests[begin:]
            assert in_catalog(direct[kind]) == {}
        assert any(key.endswith(".parquet") for _, key in direct["empty"])
        assert place.desk.of("range").count((0, 0)) == 1
        show(
            f"{place.kind}: the catalog with {count} datasets, two on a page",
            seconds_from_the_first_publication_to_the_entry=seconds["written"],
            seconds_from_the_first_publication_to_the_list=seconds["listed"],
            **{f"pages {kind}": number for kind, number in pages.items()},
            **{f"descriptions {kind}": number for kind, number in entries.items()},
            requests_of_a_direct_read_with_an_empty_cache=len(direct["empty"]),
            requests_of_a_direct_read_with_a_full_cache=len(direct["full"]),
            of_these_to_the_catalog=0,
        )

    with S3Server() as server:
        run(main(server), timeout=180)


# The maintenance


def spread(seconds):
    middle, highest = 1000 * statistics.median(seconds), 1000 * max(seconds)
    return f"median {middle:.0f}, highest {highest:.0f} of {len(seconds)}"


def test_maintenance_beside_readers_and_writers(place):
    """The same short and long reads beside the same live input, without a cycle
    and while cycles run one after another. The merges also help the reads: they
    leave fewer files."""
    pace, seconds = 2_000, 6
    config = MaintenanceConfig(min_small_files=4)

    async def main():
        options = {} if place.kind == "local" else {"idle_timeout": 60}
        backend = place.backend(place.live_config(linger=0.05), **options)
        phases = [["input", 3 * seconds, pace]]
        dataset = place.dataset(
            Load, {"phases": phases}, id="load", flush=0.05, on=backend, retention=1
        )
        lease = await dataset.start_live()
        place.desk.allow("load")

        async def is_there(key):
            return await published_through(dataset, key)

        await until(lambda: is_there(pace), 30)
        expected = list(range(1, pace + 1))

        async def work():
            """Reads for some seconds beside the live input, and checks the rows."""
            times = {"short read": [], "long read": []}
            backlog, submissions = [], {}
            begin, before = time.time(), await dataset.status()
            while time.time() < begin + seconds or len(times["long read"]) < 3:
                for name, first, last in (("short read", 500, 509), ("long read", 1, pace)):
                    start = time.perf_counter()
                    assert await keys(dataset, first, last) == expected[first - 1 : last]
                    times[name].append(time.perf_counter() - start)
                after = await dataset.status()
                backlog.append(after["live"]["partitions"]["default"]["unpublished_rows"])
                for found in after["submissions"]:
                    # A refused publication has no version.
                    if (found["version"] or 0) > before["last_transaction"]["version"]:
                        submissions[found["version"]] = found
            passed = time.time() - begin
            rows = after["counters"]["published_rows"] - before["counters"]["published_rows"]
            waits = [found["publish_wait_seconds"] for found in submissions.values()]
            commits = [found["publish_seconds"] for found in submissions.values()]
            return {
                "short read, ms": spread(times["short read"]),
                "long read, ms": spread(times["long read"]),
                "wait for the right to publish, ms": spread(waits),
                "publication, ms": spread(commits),
                "highest backlog, rows": max(backlog),
                "published rows per second": f"{rows / passed:,.0f}",
            }, rows

        alone, rows_alone = await work()

        version = (await dataset._snapshot(pins=False)).version
        reading = dataset.to_stream(version=version).enumerate_range(1, pace)
        begun = [await anext(reading)]
        reports, cycles, is_over = [], [], False

        async def maintain():
            while not is_over:
                start = time.perf_counter()
                reports.append(await dataset.maintain(config))
                cycles.append(time.perf_counter() - start)

        maintaining = asyncio.ensure_future(maintain())
        beside, rows_beside = await work()
        is_over = True
        await maintaining
        # A read that began before the first cycle gets its version to the end.
        assert [key for key, _ in begun + [row async for row in reading]] == expected

        total = 3 * seconds * pace
        await until(lambda: is_there(total), 60)
        await asyncio.sleep(1.1)  # The retention.

        async def is_cleaned():
            reports.append(await dataset.maintain(config))
            return not reports[-1]["triggers"] and not reports[-1]["pinned_versions"]

        await until(is_cleaned, 40)
        status = await dataset.status()
        counters = status["counters"]
        await dataset.stop_live(lease)
        merges = [report for report in reports if report["triggers"]]
        largest = max(merges, key=lambda report: report["files_before"])
        show(
            f"{place.kind}: {len(reports)} cycles, {len(merges)} with a merge, {pace:,} rows/s",
            the_largest_merge_was_started_by=", ".join(largest["triggers"]),
            its_version=f"{largest['optimize_version']}, the reader kept {version}",
            its_files=f"{largest['files_before']} before, {largest['files_after']} after",
            its_bytes=f"{largest['bytes_before']:,} before, {largest['bytes_after']:,} after",
            all_rewritten_bytes=f"{counters['bytes_rewritten']:,}",
            all_deleted_files=counters["files_deleted"],
            all_reclaimed_bytes=f"{counters['bytes_reclaimed']:,}",
            cycle_ms=spread(cycles),
            **{f"alone: {name}": value for name, value in alone.items()},
            **{f"beside: {name}": value for name, value in beside.items()},
        )

        assert merges and all(report["triggers"] == ["count"] for report in merges)
        assert largest["optimize_version"] > version
        assert 1 <= largest["files_after"] < largest["files_before"]
        assert 0 < largest["bytes_after"] < largest["bytes_before"]
        waiting = [report for report in reports if not report["triggers"]]
        assert waiting and all(report["optimize_version"] is None for report in waiting)
        # A cycle that merges nothing says when the age of a file will ask for one.
        assert all(r["next_check_at"] > time.time() for r in waiting if r["small_files"])
        # The counters are the sum of the cycles.
        assert counters["bytes_rewritten"] == sum(r["bytes_after"] for r in reports) > 0
        assert counters["files_merged"] == sum(r["files_before"] for r in reports)
        assert counters["files_deleted"] == sum(len(r["deleted"]) for r in reports) > 0
        assert counters["bytes_reclaimed"] == sum(r["bytes_deleted"] for r in reports) > 0
        assert counters["maintenance_runs"] == len(reports)
        assert counters["maintenance_failures"] == 0
        # The input goes on beside the cycles, without a gap and with every row once.
        assert rows_alone > 0 and rows_beside > 0
        assert status["live"]["overflows"] == status["live"]["gaps"] == 0
        assert await dataset.declared_gaps() == []
        assert await keys(dataset, 1, total) == list(range(1, total + 1))

    run(main(), timeout=150)
