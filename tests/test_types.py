"""Values survive Arrow, Parquet and pandas exactly."""

import math
import struct

import pandas as pd
import pyarrow as pa
import pytest

from perper import IntKeyVirtualStream, PerperError, VirtualDataset, VirtualDatasetWorker
from perper._core import arrow_round_trip
from support import ListStream, batched_rows, rows, run


def double(bits):
    return struct.unpack("<d", struct.pack("<Q", bits))[0]


FLOATS = [
    None,
    math.nan,
    double(0x7FF8000000000ABC),
    double(0xFFF8000000000001),
    math.inf,
    -math.inf,
    -0.0,
    0.0,
    0.1,
    5e-324,
]
COUNT = len(FLOATS)
VECTOR = pa.list_(pa.field("item", pa.float32()), 3)


def table():
    singles = pa.array(FLOATS, pa.float64()).cast(pa.float32())
    return pa.table(
        {
            "key": pa.array(
                [-(2**63), -5, 0, 1, 1, 2, 3, 2**53 + 1, 2**63 - 2, 2**63 - 1], pa.int64()
            ),
            "raw": pa.array([b"", None, b"\x00\xff", b"a\nb"] + [b"x"] * 6, pa.binary()),
            "text": pa.array(["", None, "мярка", "a"] + ["x"] * 6, pa.string()),
            "valid": pa.array([True, False, None] + [True] * 7, pa.bool_()),
            "count": pa.array([2**63 - 1, -(2**63), None, 2**53 + 1] + [0] * 6, pa.int64()),
            "single": singles,
            "wide": pa.array(FLOATS, pa.float64()),
            "weights": pa.array(
                [[1.0, None, math.nan], None, [-0.0, math.inf, 0.1]] + [[0.0] * 3] * 7, VECTOR
            ),
            "levels": pa.array(
                [[], None, [1.5, None, math.nan], [-0.0]] + [[0.0]] * 6, pa.list_(pa.float64())
            ),
        }
    )


def fingerprint(array):
    """The values with the exact bits of the floats."""
    kind = array.type
    if pa.types.is_floating(kind):
        integers = pa.uint32() if kind == pa.float32() else pa.uint64()
        # A new array drops the offset, and what lies below a null has no meaning.
        array = pa.concat_arrays([array])
        bits = array.view(integers) if array.offset == 0 else pytest.fail("offset")
        return bits.to_pylist()
    if pa.types.is_list(kind) or pa.types.is_fixed_size_list(kind):
        return [None if not item.is_valid else fingerprint(item.values) for item in array]
    return array.to_pylist()


def assert_same(found, expected):
    assert found.schema.names == expected.schema.names
    for name in expected.schema.names:
        one, other = (data.column(name).combine_chunks() for data in (found, expected))
        assert one.type.equals(other.type), name
        assert fingerprint(one) == fingerprint(other), name


def to_table(frames):
    frame = pd.concat(frames, ignore_index=True)
    return pa.table({name: pa.array(frame[name].array) for name in frame.columns})


def test_the_bridge_changes_nothing():
    data = table().append_column("big", pa.array([None, 2**64 - 1] + [0] * 8, pa.uint64()))
    batch = data.combine_chunks().to_batches()[0]
    for part in (batch, batch.slice(3, 4), batch.slice(0, 0)):
        found = arrow_round_trip(part)
        assert found.schema.equals(part.schema)
        assert_same(pa.Table.from_batches([found]), pa.Table.from_batches([part]))
    # The memory is handed over, not copied.
    column = batch.schema.get_field_index("wide")
    addresses = [b.column(column).buffers()[1].address for b in (batch, arrow_round_trip(batch))]
    assert addresses[0] == addresses[1]


class Typed(VirtualDatasetWorker):
    schema = table().schema
    params_schema = {"form": str}

    async def _retrieve_range(self, from_key, to_key):
        data = table()
        match self.params["form"]:
            case "table":
                yield data
            case "batches":
                for start in range(0, COUNT, 3):
                    for batch in data.slice(start, 3).to_batches():
                        yield batch
            case "arrow_frame":
                yield data.to_pandas(types_mapper=pd.ArrowDtype)
            case "object_frame":
                yield pd.DataFrame(
                    {
                        name: pd.Series(data[name].to_pylist(), dtype=object)
                        for name in data.schema.names
                    }
                )
            case "rows":
                for row in data.to_pylist():
                    yield row.pop("key"), row


@pytest.mark.parametrize("form", ["table", "batches", "arrow_frame", "object_frame", "rows"])
def test_a_stored_dataset_gives_back_the_same_values(storage, form):
    dataset = VirtualDataset.create(id="typed", worker_type=Typed, params={"form": form})
    low, high = -(2**63), 2**63 - 1

    async def main():
        found = [f async for f in dataset.to_stream().enumerate_range_batched(low, high)]
        assert_same(to_table(found), table())
        by_row = await rows(dataset.to_stream(), low, high)
        expected = [(row.pop("key"), row) for row in table().to_pylist()]
        assert repr(by_row) == repr(expected)

    run(main())


def test_nan_of_numpy_and_none_stay_apart(storage):
    source = ListStream([(0, 1.0), (1, math.nan), (2, None), (3, -0.0)])

    class Numpy(IntKeyVirtualStream):
        async def enumerate_range_batched(self, from_key, to_key, cancellation_token=None):
            yield pd.DataFrame({"key": range(4), "value": [1.0, math.nan, math.inf, -0.0]})

    async def main():
        for stream in (source, source.cache("rows")):
            for read in (rows, batched_rows):
                assert (
                    repr(await read(stream, 0, 3)) == "[(0, 1.0), (1, nan), (2, None), (3, -0.0)]"
                )
        for stream in (Numpy(), Numpy().cache("numpy")):
            assert repr(await rows(stream, 0, 3)) == "[(0, 1.0), (1, nan), (2, inf), (3, -0.0)]"

    run(main())


@pytest.mark.parametrize(
    "records",
    [
        [(0, {"x": 1.0}), (1, {"y": 1.0})],
        [(0, {"x": "text"})],
        [(0, {"x": 1.0, "more": 1})],
        [(5, {"x": 1.0}), (4, {"x": 1.0})],
        [(99, {"x": 1.0})],
        [(0.5, {"x": 1.0})],
        [(0, 1, 2)],
        [7],
    ],
)
def test_rows_that_do_not_fit_are_refused(storage, records):
    class Wrong(VirtualDatasetWorker):
        schema = pa.schema([("x", pa.float64())])

        async def _retrieve_range(self, from_key, to_key):
            for record in records:
                yield record

    dataset = VirtualDataset.create(id="wrong", worker_type=Wrong)

    async def main():
        with pytest.raises(PerperError):
            await dataset.ensure_data(0, 9)
        assert await dataset.find_gaps(9, 9) == [(9, 9)]

    run(main())


def test_columns_need_a_type(storage):
    unknown = ListStream([(0, None), (1, None)])

    async def main():
        with pytest.raises(PerperError, match="schema"):
            await unknown.to_dataset("unknown").ensure_data(0, 1)
        with pytest.raises(PerperError, match="schema"):
            await ListStream([]).to_dataset("none").ensure_data(0, 1)
        schema = pa.schema([("value", pa.float32())])
        for source in (unknown, ListStream([])):
            dataset = source.to_dataset(f"declared{len(source.records)}", schema=schema)
            assert await rows(dataset.to_stream(), 0, 1) == source.records
            assert await dataset.find_gaps(0, 1) == []

    run(main())


def test_perper_never_filters_by_a_time_column(storage):
    """`available_time` is ordinary data. Strict and inclusive rules are written
    by the user, over one dataset."""
    features = ListStream(
        [
            (t, {"available_time": t + delay, "x": float(t)})
            for t, delay in enumerate([0, 5, 1, 0, 2])
        ]
    )
    dataset = features.to_dataset("features")

    def visible(rule, now):
        return dataset.to_stream().reduce(lambda value: rule(value["available_time"], now))

    async def main():
        assert [k for k, _ in await rows(dataset.to_stream(), 0, 4)] == [0, 1, 2, 3, 4]
        strict = await rows(visible(lambda time, now: time < now, 3), 0, 4)
        inclusive = await rows(visible(lambda time, now: time <= now, 3), 0, 4)
        assert [k for k, _ in strict] == [0]
        assert [k for k, _ in inclusive] == [0, 2, 3]
        assert len(features.reads) == 1

    run(main())
