"""Names, stored datasets and gaps across processes (§7.5)."""

import json
import os
import textwrap

import pyarrow as pa
import pytest

from perper import (
    ConfigurationError,
    MissingProducerError,
    PublishConfig,
    VirtualDataset,
    VirtualDatasetWorker,
)
from perper._core import Catalog, Storage
from perper.catalog import DatasetResolver
from perper.errors import DefinitionConflictError, StorageError, UnknownDatasetError
from support import ListStream, Measurements, python, rows, run

PRODUCER = """
import asyncio, sys
from perper import StorageConfig, VirtualDataset
from support import Empty, Measurements

async def main():
    storage = StorageConfig.local(sys.argv[1], cache_dir=sys.argv[2])
    dataset = VirtualDataset.create(
        id="measurements", worker_type=Measurements, params={"device": "A"}, storage=storage
    )
    await dataset.ensure_data(0, 99)
    await dataset.ensure_data(200, 299)
    empty = VirtualDataset.create(id="quiet", worker_type=Quiet, storage=storage)
    await empty.ensure_data(0, 9)

import pyarrow as pa
class Quiet(Empty):
    schema = pa.schema([("x", pa.float64())])

asyncio.run(main())
"""

READER = """
import asyncio, json, sys
from perper import MissingProducerError, StorageConfig, resolver

async def main():
    storage = StorageConfig.local(sys.argv[1], cache_dir=sys.argv[2])
    everything = await resolver.list_instances(storage=storage)
    [found] = await resolver.list_instances("measurements", storage=storage, device="A")
    nothing = await resolver.list_instances("measurements", storage=storage, device="B")
    [quiet] = await resolver.list_instances("quiet", storage=storage)
    try:
        await found.ensure_data(0, 299)
    except MissingProducerError as error:
        refusal = str(error)
    partial = []
    try:
        async for key, _ in found.to_stream().enumerate_range(90, 210):
            partial.append(key)
    except MissingProducerError:
        partial.append("missing")
    await found.ensure_data(0, 99)
    print(json.dumps({
        "names": sorted(dataset.name for dataset in everything),
        "facts": [found.version, dict(found.params), found.schema.names, found.can_produce],
        "nothing": nothing,
        "gaps": await found.find_gaps(0, 299),
        "rows": [row async for row in found.to_stream().enumerate_range(4, 7)],
        "refusal": refusal,
        "partial": partial,
        "quiet": [
            await quiet.find_gaps(0, 19),
            [row async for row in quiet.to_stream().enumerate_range(0, 9)],
        ],
        "ray": "ray" in sys.modules,
    }))

asyncio.run(main())
"""


def test_another_process_finds_and_reads_what_is_stored(tmp_path):
    (tmp_path / "data").mkdir()
    python(PRODUCER, tmp_path / "data", tmp_path / "cache_of_the_producer")
    found = json.loads(python(READER, tmp_path / "data", tmp_path / "cache_of_the_reader"))
    assert found.pop("refusal").count("[100, 199]") == 1
    assert found == {
        "names": ["measurements", "quiet"],
        "facts": ["1", {"device": "A", "scale": 1.0}, ["key", "device", "x"], False],
        "nothing": [],
        "gaps": [[100, 199]],
        "rows": [[4, {"device": "A", "x": 4.0}], [6, {"device": "A", "x": 6.0}]],
        "partial": [90, 92, 94, 96, 98, "missing"],
        "quiet": [[[10, 19]], []],
        "ray": False,
    }


@pytest.fixture
def resolver():
    Measurements.calls = []
    resolver = DatasetResolver()
    resolver.register("measurements", Measurements, metadata={"team": "lab"})
    return resolver


class Second(Measurements):
    version = "2"


def test_the_definition_alone_stores_nothing(storage, resolver, tmp_path):
    async def main():
        assert resolver.list_datasets() == ["measurements"]
        about = resolver.get_metadata("measurements")
        assert about["params"] == {
            "device": {"type": "str"},
            "scale": {"type": "float", "default": 1.0},
        }
        assert (about["version"], about["key"], about["schema"]) == ("1", "key", None)
        assert (about["supports_history"], about["supports_live"]) == (True, False)
        assert resolver.find_datasets(team="lab") == [about]
        assert resolver.find_datasets(team="other") == []
        dataset = resolver.get_dataset("measurements", device="B")
        assert await dataset.find_gaps(0, 299) == [(0, 299)]
        assert await resolver.list_instances() == []
        files = [name for _, _, names in os.walk(tmp_path / "data") for name in names]
        assert files == [] and Measurements.calls == []

    run(main())


def test_aliases_and_defaults_lead_to_one_dataset(storage, resolver):
    resolver.register("lab_a", alias_of="measurements", defaults={"device": "A"})
    resolver.register("scaled", alias_of="lab_a", defaults={"scale": 2.0})

    async def main():
        direct = VirtualDataset.create(
            id="measurements", worker_type=Measurements, params={"device": "A"}
        )
        same = [
            resolver.get_dataset("measurements", device="A"),
            resolver.get_dataset("measurements", device="A", scale=1),
            resolver.get_dataset("lab_a"),
            resolver.get_dataset("scaled", scale=1.0),
        ]
        assert {dataset.stream_id for dataset in same} == {direct.stream_id}
        scaled = resolver.get_dataset("scaled")
        assert scaled.stream_id != direct.stream_id
        for dataset in (same[2], scaled, resolver.get_dataset("lab_a", device="B")):
            await dataset.ensure_data(0, 9)

        async def params(name, **filters):
            found = await resolver.list_instances(name, **filters)
            return sorted((dataset.params["device"], dataset.params["scale"]) for dataset in found)

        assert await params("measurements") == [("A", 1.0), ("A", 2.0), ("B", 1.0)]
        # What an alias fixes is a filter.
        assert await params("lab_a") == [("A", 1.0), ("A", 2.0)]
        assert await params("scaled") == [("A", 2.0)]
        assert await params("lab_a", device="B") == [("B", 1.0)]
        assert await params("measurements", scale=2) == [("A", 2.0)]
        # The code is registered here, so a found dataset can also be filled.
        [found] = await resolver.list_instances("scaled")
        assert found.can_produce and found.stream_id == scaled.stream_id
        assert (await rows(found.to_stream(), 10, 13))[0] == (10, {"device": "A", "x": 20.0})

    run(main())


def test_versions_are_separate(storage):
    resolver = DatasetResolver()
    resolver.register("measurements", Measurements)
    resolver.register("measurements", Second)

    async def main():
        with pytest.raises(ConfigurationError, match="several versions"):
            resolver.get_dataset("measurements", device="A")
        one, two = (resolver.get_dataset("measurements", version=v, device="A") for v in "12")
        assert one.stream_id != two.stream_id
        await one.ensure_data(0, 9)
        await two.ensure_data(0, 9)
        found = await resolver.list_instances("measurements", device="A")
        assert sorted(dataset.version for dataset in found) == ["1", "2"]
        [only] = await resolver.list_instances("measurements", version="2")
        assert only.stream_id == two.stream_id
        # Stored versions are found without any registration, but not filled.
        found = await DatasetResolver().list_instances("measurements")
        assert [dataset.can_produce for dataset in found] == [False, False]
        with pytest.raises(MissingProducerError):
            await found[0].ensure_data(0, 10)

    run(main())
    resolver = DatasetResolver()
    resolver.register("measurements", Second, is_default=True)
    resolver.register("measurements", Measurements)
    assert resolver.get_dataset("measurements", device="A").version == "2"
    with pytest.raises(UnknownDatasetError):
        resolver.get_dataset("measurements", version="3", device="A")


@pytest.mark.parametrize("order", [(0, 1), (1, 0)])
def test_filters_do_not_depend_on_the_order_of_registration(storage, order):
    def version(number, kind):
        class Counted(VirtualDatasetWorker):
            version = number
            schema = pa.schema([("x", pa.int64())])
            params_schema = {"n": kind}

            async def _retrieve_range(self, from_key, to_key):
                yield from_key, {"x": 1}

        return Counted

    async def main():
        types = [version("1", int), version("2", float)]
        resolver = DatasetResolver()
        for index in order:
            resolver.register("counted", types[index])
        for chosen in "12":
            for n in (1, 2):
                await resolver.get_dataset("counted", version=chosen, n=n).ensure_data(0, 0)
        await resolver.get_dataset("counted", version="2", n=1.5).ensure_data(0, 0)

        async def found(**filters):
            instances = await resolver.list_instances("counted", **filters)
            return sorted((instance.version, instance.params["n"]) for instance in instances)

        assert await found(n=1) == [("1", 1), ("2", 1.0)]
        assert await found(n=1.5) == [("2", 1.5)]
        assert await found(n=1, version="1") == [("1", 1)]
        assert await found(n=True) == await found(n="1") == await found(n=None) == []
        assert await found(m=1) == []
        assert len(await found()) == 5
        # The stored values decide, not the code registered here.
        resolver = DatasetResolver()
        assert await found(n=1) == [("1", 1), ("2", 1.0)]

    run(main())


def test_a_repeated_registration_changes_nothing(resolver):
    resolver.register("measurements", Measurements, version="1", metadata={"team": "lab"})
    resolver.register("a", alias_of="measurements", defaults={"device": "A"})
    resolver.register("a", alias_of="measurements", defaults={"device": "A"})
    assert resolver.list_datasets() == ["a", "measurements"]
    assert resolver.is_registered("a") and not resolver.is_registered("b")


@pytest.mark.parametrize(
    ("name", "arguments"),
    [
        ("measurements", {"target": type("Other", (Measurements,), {})}),
        ("measurements", {"target": Measurements, "defaults": {"scale": 3.0}}),
        ("measurements", {"target": Measurements}),
        ("measurements", {"alias_of": "measurements"}),
        ("a", {"alias_of": "measurements", "defaults": {"device": "B"}}),
        ("a", {"target": Measurements}),
        ("b", {"alias_of": "missing"}),
        ("b", {"alias_of": "b"}),
        ("b", {"alias_of": "measurements", "version": "9"}),
        ("b", {"alias_of": "measurements", "defaults": {"devise": "A"}}),
        ("b", {"target": Second, "version": "3"}),
        ("b", {"target": Measurements, "params_schema": {"more": int}}),
        ("b", {"target": Measurements, "defaults": {"scale": "high"}}),
        ("b", {"target": Measurements, "alias_of": "measurements"}),
        ("b", {}),
        ("", {"target": Measurements}),
        (
            "b",
            {
                "target": type(
                    "R", (Measurements,), {"params_schema": {"version": int}, "defaults": {}}
                )
            },
        ),
    ],
)
def test_a_wrong_registration_is_refused_and_changes_nothing(resolver, name, arguments):
    resolver.register("a", alias_of="measurements", defaults={"device": "A"})
    before = resolver.get_registered_datasets()
    with pytest.raises(ConfigurationError):
        resolver.register(name, **arguments)
    assert resolver.get_registered_datasets() == before


ENTRIES = [
    {"name": "measurements", "target": "support:Measurements", "metadata": {"team": "lab"}},
    {"name": "lab_a", "alias_of": "measurements", "defaults": {"device": "A"}},
    {"name": "scaled", "alias_of": "lab_a", "defaults": {"scale": 2.0}},
]


def catalog_file(path, entries):
    path.write_text(json.dumps({"datasets": entries}))  # JSON is YAML.
    return path


def test_the_order_in_a_file_does_not_matter(tmp_path):
    descriptions = []
    for entries in (ENTRIES, ENTRIES[::-1]):
        resolver = DatasetResolver()
        names = resolver.load_catalog(catalog_file(tmp_path / "catalog.yaml", entries))
        assert sorted(names) == ["lab_a", "measurements", "scaled"]
        resolver.load_catalog(tmp_path / "catalog.yaml")
        assert resolver.get_dataset("scaled").params == {"device": "A", "scale": 2.0}
        descriptions.append(resolver.get_registered_datasets())
    assert descriptions[0] == descriptions[1]


@pytest.mark.parametrize(
    ("extra", "error"),
    [
        ([{**ENTRIES[1], "defaults": {"device": "B"}}], DefinitionConflictError),
        ([{"name": "lab_a", "target": "support:Measurements"}], DefinitionConflictError),
        ([{"name": "x", "alias_of": "y"}, {"name": "y", "alias_of": "x"}], DefinitionConflictError),
        ([{"name": "x", "alias_of": "missing"}], UnknownDatasetError),
        ([{"name": "x", "target": "support:Missing"}], ConfigurationError),
        ([{"name": "x", "target": "support"}], ConfigurationError),
        ([{"name": "x", "tagret": "support:Measurements"}], ConfigurationError),
        ([{"target": "support:Measurements"}], ConfigurationError),
        ([{**ENTRIES[0], "version": 1}], ConfigurationError),
    ],
)
def test_a_wrong_file_registers_nothing_in_any_order(tmp_path, extra, error):
    messages = []
    for entries in ([*ENTRIES, *extra], [*extra[::-1], *ENTRIES[::-1]]):
        resolver = DatasetResolver()
        with pytest.raises(error) as caught:
            resolver.load_catalog(catalog_file(tmp_path / "catalog.yaml", entries))
        messages.append(type(caught.value))
        assert resolver.list_datasets() == []
    assert messages[0] is messages[1]


def test_yaml_with_the_usual_notation(tmp_path):
    path = tmp_path / "catalog.yaml"
    path.write_text(
        textwrap.dedent(
            """
            datasets:
              - name: short
                alias_of: measurements
                defaults: {device: A}
              - name: measurements
                target: support:Measurements
                version: "1"
                params_schema: {device: str, scale: float}
                defaults: {scale: 1.0}
            """
        )
    )
    resolver = DatasetResolver()
    resolver.load_catalog(path)
    assert resolver.get_metadata("short")["params"]["device"] == {"type": "str", "default": "A"}
    path.write_text("[]")
    with pytest.raises(ConfigurationError):
        resolver.load_catalog(path)


def catalog_directory(tmp_path):
    [found] = [
        os.path.join(place, name)
        for place, names, _ in os.walk(tmp_path / "data")
        for name in names
        if "catalog" in name
    ]
    return found


@pytest.mark.skipif(os.geteuid() == 0, reason="root ignores the permissions")
def test_a_known_dataset_needs_no_listing(storage, resolver, tmp_path):
    async def main():
        await resolver.get_dataset("measurements", device="A").ensure_data(0, 9)
        directory = catalog_directory(tmp_path)
        mode = os.stat(directory).st_mode
        os.chmod(directory, 0)
        try:
            # A listing cannot succeed now, and does not pass for an empty one.
            with pytest.raises(StorageError):
                await resolver.list_instances("measurements")
            dataset = resolver.get_dataset("measurements", device="A")
            assert await dataset.find_gaps(0, 19) == [(10, 19)]
            assert len(await rows(dataset.to_stream(), 0, 9)) == 5
        finally:
            os.chmod(directory, mode)
        assert len(await resolver.list_instances("measurements")) == 1

    run(main())


def test_a_lost_catalog_is_rebuilt_from_the_tables(storage, resolver, tmp_path):
    async def main():
        await resolver.get_dataset("measurements", device="A").ensure_data(0, 9)
        directory = catalog_directory(tmp_path)
        entries = [os.path.join(p, n) for p, _, names in os.walk(directory) for n in names]
        assert len(entries) == 1
        os.remove(entries[0])
        assert await resolver.list_instances() == []
        recovery = await Catalog(Storage(storage)).recover_catalog()
        assert len(recovery.restored) == 1 and recovery.failed == []
        assert len(await resolver.list_instances("measurements", device="A")) == 1

    run(main())


def test_private_parameters_are_not_shown(storage, tmp_path):
    class Protected(VirtualDatasetWorker):
        schema = pa.schema([("x", pa.int64())])
        params_schema = {"account": str, "token": str}
        private_params = ("token",)

        async def _retrieve_range(self, from_key, to_key):
            yield from_key, {"x": len(self.params["token"])}

    async def main():
        resolver = DatasetResolver()
        resolver.register("protected", Protected)
        dataset = resolver.get_dataset("protected", account="a", token="s3cret-value")
        await dataset.ensure_data(0, 9)
        other = resolver.get_dataset("protected", account="a", token="another")
        assert other.stream_id != dataset.stream_id
        [found] = await resolver.list_instances("protected")
        assert found.params == dataset.params == {"account": "a"}
        assert "s3cret" not in repr(dataset)
        assert await rows(found.to_stream(), 0, 9) == [(0, {"x": 12})]
        for place, _, names in os.walk(tmp_path / "data"):
            for name in names:
                with open(os.path.join(place, name), "rb") as file:
                    assert b"s3cret" not in file.read()

    run(main())


def test_publish_settings_change_only_the_files(storage):
    async def main():
        source = ListStream([(key, "x" * 1000) for key in range(200)])
        small = source.to_dataset("size", publish_config=PublishConfig(flush_interval=0))
        await small.ensure_data(0, 99)
        large = source.to_dataset(
            "size", publish_config=PublishConfig(target_file_size_bytes=1 << 25)
        )
        assert small.stream_id == large.stream_id
        assert await large.find_gaps(0, 199) == [(100, 199)]
        assert await rows(large.to_stream(), 0, 199) == source.records
        assert source.reads == [(0, 99), (100, 199)]

    run(main())
