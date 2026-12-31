"""Reading and combining streams without storage (§7.1, §7.2)."""

import asyncio

import pandas as pd
import pytest

from perper import (
    InvalidRangeError,
    PerperError,
    RollingSum3Stream,
    StreamClient,
    StreamCombiner,
    UnsupportedOperationError,
    VirtualStream,
)
from support import ListStream, batched_rows, by, double, frames, rows, run

READINGS = list(enumerate([2, 5, 4, 8]))
REPEATED = [(1, "a"), (2, "b"), (2, "c"), (3, "d")]


@pytest.mark.parametrize("batch_rows", [1, 2, 3, 100])
def test_the_rust_sum_and_a_python_batch_function(storage, batch_rows):
    source = ListStream(READINGS)
    source.batch_rows = batch_rows
    sums = RollingSum3Stream(source, start_key=0)
    doubled = sums.map_batches(double)
    cached = sums.cache("sums")
    cached_doubled = doubled.cache("doubled")
    doubled_later = sums.cache("sums").map_batches(double)

    async def main():
        expected = [(0, None), (1, None), (2, 11), (3, 17)]
        twice = [(0, None), (1, None), (2, 22), (3, 34)]
        for stream in (sums, cached, cached):
            assert await rows(stream, 0, 3) == expected
            assert await batched_rows(stream, 0, 3) == expected
        for stream in (doubled, cached_doubled, doubled_later):
            assert await rows(stream, 0, 3) == twice
            assert await batched_rows(stream, 0, 3) == twice
        # A later start needs the measurements before it.
        assert await rows(sums, 3, 3) == [(3, 17)]
        assert await rows(doubled, 2, 3) == [(2, 22), (3, 34)]

    run(main())


def test_the_sum_does_not_depend_on_where_a_part_begins(storage):
    # Gaps between the keys, and equal keys over the end of a batch.
    records = [(k * k // 3, k * 7 % 11) for k in range(40)]
    source = ListStream(records)
    source.batch_rows = 3
    values = [value for _, value in records]
    expected = [
        (key, sum(values[i - 2 : i + 1]) if i >= 2 else None) for i, (key, _) in enumerate(records)
    ]

    class Divided(RollingSum3Stream):
        def split_range(self, from_key, to_key):
            return by(37)(from_key, to_key)

    async def main():
        assert await rows(RollingSum3Stream(source, start_key=0), 0, 600) == expected
        assert await rows(Divided(source, start_key=0).cache("s"), 0, 600) == expected
        for start in range(0, 600, 41):
            found = await rows(RollingSum3Stream(source, start_key=0), start, 600)
            assert found == [row for row in expected if row[0] >= start]

    run(main())


def test_equal_keys_belong_together(storage):
    source = ListStream(REPEATED)
    source.batch_rows = 2
    cached = source.cache("repeated")

    async def main():
        for stream in (source, cached, cached):
            assert await rows(stream, 2, 2) == [(2, "b"), (2, "c")]
            assert await rows(stream, 1, 3) == REPEATED
            assert await batched_rows(stream, 1, 3) == REPEATED

    run(main())


def test_a_reversed_range_is_refused_before_any_work(storage):
    source = ListStream(REPEATED)
    cached = source.cache("repeated")
    dataset = source.to_dataset("repeated")
    derived = [
        source,
        cached,
        source.map(lambda key, value: value),
        source.map_batches(lambda frame: frame),
        source.reduce(bool),
        source.offset(-10, 10),
        RollingSum3Stream(source, start_key=0),
    ]

    def check():
        for stream in derived:
            with pytest.raises(InvalidRangeError):
                stream.enumerate_range(5, 2)
            with pytest.raises(InvalidRangeError):
                stream.enumerate_range_batched(5, 2)

    async def main():
        check()
        for operation in (dataset.ensure_data, dataset.find_gaps):
            with pytest.raises(InvalidRangeError):
                await operation(5, 2)
        assert source.reads == [] and source.splits == []
        await rows(cached, 1, 5)
        check()

    run(main())


def test_map_and_reduce_keep_keys_and_order(storage):
    source = ListStream([(key, key % 4) for key in range(20)])
    derived = VirtualStream.reduce(
        VirtualStream.map(source, lambda key, value: key * 10 + value),
        lambda value: value % 10 != 3,
    )
    expected = [(k, k * 10 + k % 4) for k in range(20) if k % 4 != 3]

    async def main():
        assert await rows(derived, 0, 19) == expected
        assert await batched_rows(derived, 0, 19) == expected
        assert await rows(derived.cache("derived"), 0, 19) == expected
        assert [row async for row in derived.enumerate_live()] == expected
        assert [row async for row in source.map_batches(double).enumerate_live()] == [
            (k, k % 4 * 2) for k in range(20)
        ]

    run(main())


def test_reduce_sees_the_same_values_by_batch(storage):
    source = ListStream([(k, None if k % 3 == 0 else float(k)) for k in range(9)])
    known = source.cache("optional").reduce(lambda value: value is not None)

    async def main():
        expected = [(k, float(k)) for k in range(9) if k % 3]
        assert await rows(known, 0, 8) == expected
        assert await batched_rows(known, 0, 8) == expected

    run(main())


@pytest.mark.parametrize(
    "function",
    [
        lambda frame: frame.iloc[:-1],
        lambda frame: frame.iloc[::-1],
        lambda frame: frame.assign(key=frame["key"] + 1),
        lambda frame: frame.assign(key=[0, True, 2, 3]),
        lambda frame: frame.assign(key=frame["key"].astype("float64")),
        lambda frame: frame.assign(key=frame["key"].astype(object).map(str)),
        lambda frame: frame.drop(columns="key"),
        lambda frame: None,
    ],
)
def test_map_batches_checks_what_the_function_returns(function):
    with pytest.raises(PerperError):
        run(rows(ListStream(READINGS).map_batches(function), 0, 3))


def test_map_batches_keeps_the_type_of_a_key():
    def with_key(convert):
        return ListStream([(1, 7)]).map_batches(lambda f: f.assign(key=f["key"].map(convert)))

    for convert in (bool, float):
        with pytest.raises(PerperError, match=f"it got 1 and returned {convert(1)}"):
            run(rows(with_key(convert), 0, 3))
        with pytest.raises(PerperError):
            run(batched_rows(with_key(convert), 0, 3))

    def replaced(frame):
        frame["key"] = pd.Series(frame["key"].tolist(), dtype="int32")
        return frame.set_index(pd.Index([5])).assign(value=1)

    async def main():
        source = ListStream([(1, 7)])
        [given] = [f async for f in source.enumerate_range_batched(0, 3)]
        [found] = [f async for f in source.map_batches(replaced).enumerate_range_batched(0, 3)]
        assert found["key"].dtype == given["key"].dtype
        assert found.to_dict("list") == {"key": [1], "value": [1]}

    run(main())


def test_the_index_means_nothing(storage):
    def shuffle_index(frame):
        return frame.assign(value=frame["value"] + 1).set_index(
            pd.Index(range(9, 9 - len(frame), -1))
        )

    stream = ListStream(READINGS).map_batches(shuffle_index)

    async def main():
        expected = [(key, value + 1) for key, value in READINGS]
        assert await rows(stream, 0, 3) == expected
        assert await rows(stream.cache("index"), 0, 3) == expected
        for frame in await frames(stream, 0, 3):
            assert list(frame.index) == list(range(len(frame)))

    run(main())


def test_an_offset_applies_once(storage):
    records = [(key, key * 1.5) for key in range(-5, 15)]
    expected = [(key, key * 1.5) for key in range(1, 9)]

    async def main():
        for name, parts in (("whole", None), ("divided", by(5))):
            source = ListStream(records, parts)
            shifted = source.offset(1, -1)
            assert await rows(shifted, 0, 9) == expected
            assert await batched_rows(shifted, 0, 9) == expected
            assert source.splits == []
            cached = shifted.cache(name)
            assert await rows(cached, 0, 9) == expected
            assert source.splits == [(1, 8)]
            reads = len(source.reads)
            assert await rows(cached, 0, 9) == expected
            assert len(source.reads) == reads
            dataset = shifted.to_dataset(name)
            # The coverage counts the keys of the input.
            assert await dataset.find_gaps(0, 9) == []
            assert await dataset.find_gaps(-1, 10) == [(0, 0), (9, 9)]

    run(main())


def test_a_cache_over_the_cache_of_an_offset(storage):
    """Each cache applies the shift once and stores the keys of the source."""

    async def main():
        records = [(key, key * 10) for key in range(-5, 15)]
        source = ListStream(records, by(4))
        shifted = source.offset(1, -1)
        inner = shifted.cache("inner")
        outer = inner.cache("outer")
        mapped = inner.map(lambda key, value: value).offset(1, 0).cache("mapped")
        for stream in (outer, inner, shifted):
            assert await rows(stream, 0, 9) == [(key, key * 10) for key in range(1, 9)]
            assert await rows(stream, 3, 3) == []
            assert await batched_rows(stream, 3, 5) == [(4, 40)]
        assert await rows(mapped, 0, 9) == [(key, key * 10) for key in range(2, 9)]
        assert await rows(mapped, 3, 5) == []
        assert source.splits == [(1, 8)]
        dataset = inner.to_dataset("outer")
        assert await dataset.find_gaps(-1, 10) == [(0, 0), (9, 9)]
        # Also over one fixed version.
        fixed = shifted.to_dataset("inner").to_stream(version=2).cache("fixed")
        assert await rows(fixed, 0, 9) == [(key, key * 10) for key in range(1, 9)]
        assert await rows(fixed, 3, 3) == []

    run(main())


def test_the_start_of_live_records_shifts_once(storage):
    starts = []

    class Following(ListStream):
        async def enumerate_from(self, key, cancellation_token=None):
            starts.append(key)
            yield key, key

    async def main():
        inner = Following([]).offset(1, -1).cache("inner")
        for stream in (inner, inner.cache("outer"), RollingSum3Stream(inner, start_key=3)):
            assert [key async for key, _ in stream.enumerate_from(2)] == [3]
        assert starts == [3, 3, 3]

    run(main())


def test_nothing_is_left_of_a_shifted_range(storage):
    source = ListStream(READINGS)
    shifted = source.offset(3, -3)

    async def main():
        dataset = shifted.to_dataset("nothing")
        for stream in (shifted, dataset.to_stream()):
            assert await rows(stream, 0, 5) == []
            assert await batched_rows(stream, 0, 5) == []
        await dataset.ensure_data(0, 5)
        assert await dataset.find_gaps(0, 5) == []
        assert source.splits == [] and source.reads == []

    run(main())


def test_an_offset_below_other_operations(storage):
    records = [(key, key) for key in range(20)]
    source = ListStream(records, by(4))
    # The inner range is empty for short requests, although the shifts cancel out.
    there_and_back = source.offset(3, 0).offset(-3, 0)
    mapped = source.offset(1, -1).map(lambda key, value: -value)
    summed = RollingSum3Stream(source.offset(1, -1), start_key=0)

    async def main():
        assert await rows(there_and_back, 5, 9) == [(k, k) for k in range(5, 10)]
        assert await rows(there_and_back.cache("back"), 5, 9) == [(k, k) for k in range(5, 10)]
        for stream in (mapped, mapped.cache("mapped")):
            assert await rows(stream, 0, 9) == [(k, -k) for k in range(1, 9)]
        for stream in (summed, summed.cache("summed")):
            assert await rows(stream, 4, 9) == [(k, 3 * k - 3) for k in range(5, 9)]

    run(main())


def test_only_numbers_shift_and_order_keys(storage):
    source = ListStream(READINGS)
    for wrong in (1.0, "1", True, None):
        with pytest.raises(TypeError):
            source.enumerate_range(wrong, 5)
        with pytest.raises(TypeError):
            source.offset(wrong, 0)


def test_a_stream_needs_no_methods_it_cannot_offer():
    class Nothing(VirtualStream):
        pass

    for call in (
        lambda s: s.enumerate_range(0, 1),
        lambda s: s.enumerate_range_batched(0, 1),
        lambda s: s.enumerate_from(0),
        lambda s: s.enumerate_live(),
    ):
        with pytest.raises(UnsupportedOperationError):
            call(Nothing())


def test_in_actor_names_what_is_missing():
    with pytest.raises(RuntimeError, match="Ray"):
        VirtualStream.in_actor(ListStream(READINGS))


def test_a_backend_can_provide_actors():
    from perper.backend import use_backend

    class Actors:
        def actor_stream(self, stream, **options):
            return ("actor", stream, options)

    source = ListStream(READINGS)
    use_backend(Actors())
    try:
        assert source.in_actor(num_cpus=1) == ("actor", source, {"num_cpus": 1})
    finally:
        use_backend(None)


class Silent(ListStream):
    """Gives two records and then nothing. Remembers that it was closed."""

    is_closed = False

    async def enumerate_range(self, from_key, to_key, cancellation_token=None):
        try:
            yield 0, 0
            yield 1, 1
            await asyncio.Event().wait()
        finally:
            self.is_closed = True


@pytest.mark.parametrize(
    "derive", [lambda s: s, lambda s: s.map(lambda k, v: v).reduce(lambda v: True)]
)
def test_a_token_ends_a_silent_source(derive):
    async def main():
        source, token = Silent([]), asyncio.Event()
        asyncio.get_running_loop().call_later(0.05, token.set)
        stream = derive(source)
        found = [row async for row in stream.enumerate_range(0, 9, token)]
        assert found == [(0, 0), (1, 1)]
        assert source.is_closed

    run(main())


def test_leaving_early_closes_the_source():
    async def main():
        source = Silent([])
        records = source.map(lambda key, value: value).offset(0, 1).enumerate_range(0, 9)
        async for _ in records:
            break
        await records.aclose()
        assert source.is_closed

    run(main())


def test_a_client_keeps_the_next_record():
    async def main():
        async with StreamClient(ListStream(REPEATED).enumerate_range(0, 9)) as client:

            async def take(to_key):
                return [value async for _, value in client.consume_to(to_key)]

            assert await take(0) == []
            assert await take(2) == ["a", "b", "c"]
            assert await take(2) == []
            assert await take(9) == ["d"]
            assert await take(20) == []

    run(main())


def test_an_interrupted_client_does_not_pretend_to_be_at_the_end():
    async def main():
        client = StreamClient(Silent([]).enumerate_range(0, 9))
        with pytest.raises(TimeoutError):
            async with asyncio.timeout(0.05):
                async for _ in client.consume_to(5):
                    pass
        with pytest.raises(PerperError):
            async for _ in client.consume_to(5):
                pass

    run(main())


@pytest.mark.parametrize("names", [("broken", "silent"), ("silent", "broken")])
def test_a_combiner_reports_a_failure_while_another_input_is_silent(names):
    class Broken(ListStream):
        async def enumerate_range(self, from_key, to_key, cancellation_token=None):
            yield 1, "last"
            raise OSError("no connection")

    async def main():
        silent = Silent([])
        streams = {"broken": Broken([]), "silent": silent}
        combiner = StreamCombiner.from_streams(0, 9, {name: streams[name] for name in names})
        async with asyncio.timeout(5):
            with pytest.raises(OSError, match="no connection"):
                await combiner.consume_to_and_get_last(5)
        assert silent.is_closed
        assert combiner.combined_item == {"broken": "last", "silent": 1}
        # Nothing goes on in the background.
        assert asyncio.all_tasks() == {asyncio.current_task()}
        with pytest.raises((OSError, PerperError)):
            await combiner.consume_to_and_get_last(5)
        await combiner.close()

    run(main())


@pytest.mark.parametrize("names", [("cancelled", "silent"), ("silent", "cancelled")])
def test_a_cancelled_input_ends_the_combiner_while_another_is_silent(names):
    class Cancelled(ListStream):
        async def enumerate_range(self, from_key, to_key, cancellation_token=None):
            yield 1, "last"
            asyncio.current_task().cancel()
            await asyncio.sleep(10)

    async def main():
        silent = Silent([])
        streams = {"cancelled": Cancelled([]), "silent": silent}
        combiner = StreamCombiner.from_streams(0, 9, {name: streams[name] for name in names})
        step = asyncio.ensure_future(combiner.consume_to_and_get_last(5))
        async with asyncio.timeout(0.25):
            await asyncio.wait({step})
        assert step.cancelled() and step.cancelling() == 0
        assert silent.is_closed
        assert combiner.combined_item == {"cancelled": "last", "silent": 1}
        assert asyncio.all_tasks() == {asyncio.current_task()}
        await combiner.close()

    run(main())


def test_a_combiner_keeps_the_values_of_inputs_that_did_not_move():
    async def main():
        streams = {
            "fast": ListStream([(1, "f1"), (2, "f2"), (4, None)]),
            "slow": ListStream([(3, "s3")]),
        }
        async with StreamCombiner.from_streams(0, 9, streams) as combiner:
            assert await combiner.consume_to_and_get_last(2) == {"fast": "f2"}
            assert combiner.combined_item == {"fast": "f2"}
            assert not combiner.is_ready()
            assert await combiner.consume_to_and_get_last(3) == {"slow": "s3"}
            assert combiner.combined_item == {"fast": "f2", "slow": "s3"}
            assert combiner.is_ready()
            # A value may be None, which is not the same as no value.
            assert await combiner.consume_to_and_get_last(9) == {"fast": None}
            assert combiner.combined_item == {"fast": None, "slow": "s3"}
            assert await combiner.consume_to_and_get_last(9) == {}

    run(main())
