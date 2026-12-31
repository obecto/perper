"""Python and Rust give one identity to one definition."""

import pickle

import pytest

from perper import (
    ConfigurationError,
    LogicalStreamId,
    LogicalStreamSpec,
    ParamValue,
    PublishConfig,
    Quantity,
    Storage,
    StorageConfig,
    VirtualDataset,
    VirtualDatasetWorker,
)
from perper._core import normalize_params, params_digest


PARAMS = {
    "device": "A",
    "window": 3,
    "big": 2**64 - 1,
    "scale": -0.0,
    "flag": True,
    "nothing": None,
    "raw": b"\x00\xff",
    "order": ["b", "a"],
    "nested": {"x": 1, "y": 0.5},
    "step": Quantity(250, "s", -3),
}

#: The Rust tests of the extension crate compute the same constant from the
#: same definition without Python.
RUST_ID = "18465abbb726e62cffd1877827d4f32bd259a5c2bfe37e49895700a0c3021358"


def identify(**changes):
    facts = {
        "namespace": "lab",
        "name": "measurements",
        "code_version": "3",
        "schema_version": "2",
        "params": PARAMS,
        "affecting_settings": {"mode": "strict"},
        "inputs": {"source": LogicalStreamId("07" * 32)},
    }
    return LogicalStreamSpec(**{**facts, **changes}).logical_stream_id()


def test_the_identifier_is_the_one_rust_computes():
    assert identify().hex == RUST_ID


def test_the_order_of_names_does_not_matter_but_the_order_of_a_list_does():
    assert identify(params=dict(reversed(PARAMS.items()))) == identify()
    assert identify(params={**PARAMS, "order": ["a", "b"]}) != identify()


@pytest.mark.parametrize(
    "change",
    [
        {"namespace": "other"},
        {"name": "other"},
        {"code_version": "4"},
        {"schema_version": "3"},
        {"params": {**PARAMS, "device": "B"}},
        {"params": {**PARAMS, "step": Quantity(250, "ms", -3)}},
        {"params": {**PARAMS, "step": 0.25}},
        {"params": {**PARAMS, "window": 3.0}},
        {"params": {**PARAMS, "scale": 5e-324}},
        {"params": {**PARAMS, "extra": None}},
        {"affecting_settings": {}},
        {"inputs": {"source": LogicalStreamId("08" * 32)}},
        {"inputs": {"other": LogicalStreamId("07" * 32)}},
    ],
)
def test_every_significant_change_gives_another_identifier(change):
    assert identify(**change) != identify()


def test_values_keep_their_type_and_unit():
    different = [None, False, 0, 0.0, "0", b"0", [], {}, Quantity(0, "s"), Quantity(0, "m")]
    encoded = {ParamValue(value).canonical_bytes() for value in different}
    assert len(encoded) == len(different)
    # Two ways to write one amount are one value.
    assert ParamValue(Quantity(5000, "s", -3)) == ParamValue(Quantity(5, "s"))
    for value in different:
        assert pickle.loads(pickle.dumps(ParamValue(value))) == ParamValue(value)


def test_defaults_are_part_of_the_parameters():
    full = normalize_params({"scale": 1.0}, ["device"], {"device": "A"})
    assert full == {"device": "A", "scale": 1.0}
    assert params_digest(full) == params_digest({"scale": 1.0, "device": "A"})
    with pytest.raises(ConfigurationError):
        normalize_params({}, ["device"], {})
    with pytest.raises(ConfigurationError):
        normalize_params({}, ["device"], {"device": "A", "devise": "A"})


class Source(VirtualDatasetWorker):
    params_schema = {"device": str, "scale": float}
    defaults = {"scale": 1.0}


def test_publish_settings_do_not_belong_to_the_identity(storage):
    def dataset(**options):
        options = {"params": {"device": "A"}, **options}
        return VirtualDataset.create(id="m", worker_type=Source, storage=storage, **options)

    base = dataset().stream_id
    settings = PublishConfig(target_file_size_bytes=1 << 25, flush_interval=0.5)
    assert dataset(publish_config=settings).stream_id == base
    # A declared float also takes a whole number.
    assert dataset(params={"device": "A", "scale": 1}).stream_id == base
    assert dataset(params={"device": "A", "scale": 2}).stream_id != base
    assert dataset(version="2").stream_id != base


@pytest.mark.parametrize(
    "params", [{}, {"device": 1}, {"device": "A", "x": 1}, {"device": "A", "scale": "1"}]
)
def test_wrong_parameters_are_refused_at_once(params):
    with pytest.raises(ConfigurationError):
        VirtualDataset.create(id="m", worker_type=Source, params=params)


@pytest.mark.parametrize(
    "endpoint",
    [
        "https://user@s3.example",
        "https://user:hidden@s3.example",
        "https://:hidden@s3.example",
        "https://s3.example?token=hidden",
        "https://s3.example#hidden",
        "http://user:hidden@s3.example",
        "user:hidden@s3.example",
        "https://user:hidden@s3.example:port",
    ],
)
def test_an_endpoint_with_a_secret_is_refused_and_not_repeated(endpoint):
    """At once, so it is in no ``repr`` and in no table."""
    with pytest.raises(ConfigurationError, match="the S3 endpoint") as caught:
        StorageConfig.s3("bucket", "here", endpoint=endpoint)
    for text in (str(caught.value), repr(caught.value)):
        assert not any(part in text for part in ("user:", "user@", "hidden", "s3.example"))


@pytest.mark.parametrize(
    "endpoint",
    [
        "https://s3.example",
        "https://s3.example/",
        "https://S3.Example:443",
        "https://s3.example:9000/below/a/path",
    ],
)
def test_a_storage_is_named_by_its_endpoint_exactly_as_it_is_written(tmp_path, endpoint):
    options = {"root_prefix": "/some/where/", "access_scope": "team", "cache_dir": str(tmp_path)}
    config = StorageConfig.s3("bucket", "here", endpoint=endpoint, **options)
    name = f"s3://bucket@{endpoint}/some/where as team"
    for each in (config, pickle.loads(pickle.dumps(config))):
        assert repr(each) == f"StorageConfig({name})"
        assert Storage(each).location == name


def test_a_value_of_the_wrong_type_is_not_repeated(storage):
    """A parameter can be a secret that was given to the wrong one."""

    class Counted(VirtualDatasetWorker):
        params_schema = {"count": int}

    with pytest.raises(ConfigurationError, match="'count' must be int, not str$") as caught:
        VirtualDataset.create("counted", Counted, {"count": "hidden"}, storage=storage)
    assert "hidden" not in str(caught.value)
