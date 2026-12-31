//! The parts of the module that work without pyarrow, in an embedded
//! interpreter.

use std::collections::BTreeMap;
use std::ffi::CStr;

use perper_core::identity as ids;
use perper_core::identity::{ParamMap, ParamValue, Quantity};
use pyo3::prelude::*;
use pyo3::types::PyDict;

/// Runs Python code with the module as `core` and returns `result`.
fn run<T>(code: &CStr) -> T
where
    T: for<'a> FromPyObject<'a, 'a, Error: std::fmt::Debug> + 'static,
{
    Python::initialize();
    Python::attach(|py| {
        let module = pyo3::wrap_pymodule!(crate::_core)(py);
        let names = PyDict::new(py);
        names.set_item("core", module).unwrap();
        if let Err(failure) = py.run(code, Some(&names), None) {
            failure.print(py);
            panic!("the Python code failed");
        }
        let result = names.get_item("result").unwrap().unwrap();
        result.extract().unwrap()
    })
}

/// The identifier of `spec`. The tests of the Python package expect the same.
const SHARED_ID: &str = "18465abbb726e62cffd1877827d4f32bd259a5c2bfe37e49895700a0c3021358";

fn spec() -> ids::LogicalStreamSpec {
    let text = |text: &str| ParamValue::String(text.to_owned());
    ids::LogicalStreamSpec {
        namespace: "lab".into(),
        name: "measurements".into(),
        code_version: "3".into(),
        schema_version: "2".into(),
        params: ParamMap::from([
            ("device".into(), text("A")),
            ("window".into(), ParamValue::Int64(3)),
            ("big".into(), ParamValue::UInt64(u64::MAX)),
            ("scale".into(), ParamValue::Float64(-0.0)),
            ("flag".into(), ParamValue::Bool(true)),
            ("nothing".into(), ParamValue::Null),
            ("raw".into(), ParamValue::Bytes(vec![0, 255])),
            ("order".into(), ParamValue::List(vec![text("b"), text("a")])),
            (
                "nested".into(),
                ParamValue::Map(ParamMap::from([
                    ("x".into(), ParamValue::Int64(1)),
                    ("y".into(), ParamValue::Float64(0.5)),
                ])),
            ),
            (
                "step".into(),
                ParamValue::Quantity(Quantity::new(250, -3, "s")),
            ),
        ]),
        affecting_settings: ParamMap::from([("mode".into(), text("strict"))]),
        inputs: BTreeMap::from([(
            "source".into(),
            ids::LogicalStreamId(ids::Digest::from_bytes([7; 32])),
        )]),
    }
}

#[test]
fn python_and_rust_give_the_same_identifier() {
    let result: String = run(c"
result = core.LogicalStreamSpec(
    'lab', 'measurements', code_version='3', schema_version='2',
    params={
        'step': core.Quantity(25, 's', exponent=-2),
        'nested': {'y': 0.5, 'x': 1}, 'order': ['b', 'a'], 'raw': b'\\x00\\xff',
        'nothing': None, 'flag': True, 'scale': -0.0, 'big': 2**64 - 1,
        'window': 3, 'device': 'A',
    },
    affecting_settings={'mode': 'strict'},
    inputs={'source': core.LogicalStreamId('07' * 32)},
).logical_stream_id().hex
");
    assert_eq!(spec().logical_stream_id().to_string(), SHARED_ID);
    assert_eq!(result, SHARED_ID);
}

#[test]
fn defaults_are_filled_in_by_the_core() {
    let declared = BTreeMap::from([
        ("device".to_owned(), None),
        ("window".to_owned(), Some(ParamValue::Int64(3))),
    ]);
    let explicit = ParamMap::from([("device".into(), ParamValue::String("A".into()))]);
    let params = ids::normalize_params(&declared, &explicit).unwrap();
    let result: Vec<u8> = run(c"
params = core.normalize_params({'window': 3}, ['device'], {'device': 'A'})
result = core.params_digest(params)
");
    assert_eq!(result, ids::params_digest(&params).as_bytes());
}

#[test]
fn invalid_parameters_are_refused() {
    let result: Vec<String> = run(c"
def refusal(value):
    try:
        core.ParamValue(value)
    except Exception as failure:
        return type(failure).__name__
    return 'accepted'

loop = []
loop.append(loop)
result = [refusal(value) for value in (object(), 2**64, -(2**63) - 1, {1: 2}, loop, {1, 2})]
");
    assert_eq!(
        result,
        [
            "TypeError",
            "OverflowError",
            "OverflowError",
            "TypeError",
            "ValueError",
            "TypeError"
        ]
    );
}

#[test]
fn errors_belong_to_the_standard_types_too() {
    let result: bool = run(c"
try:
    core.Interval(5, 2)
except ValueError as failure:
    result = isinstance(failure, core.PerperError) and type(failure) is core.InvalidRangeError
");
    assert!(result);
}

#[test]
fn the_coordinator_reserves_every_key_once() {
    let result: (Vec<(i64, i64)>, bool, Vec<u128>) = run(c"
scope = core.computation_scope(core.LogicalStreamId('07' * 32), 'p')
coordinator = core.Coordinator(scope, 'p')
first = coordinator.submit_request(1, 0, 99)
joined = coordinator.submit_request(2, 0, 50)
assert (first.disposition, joined.disposition) == ('reserved', 'joined')
[request] = first.split_requests
refused = coordinator.apply_split(request.reservation, [(0, 40), (42, 99)])
assert refused.failure and sorted(refused.affected_requests) == [1, 2]

coordinator = core.Coordinator(scope, 'p')
[request] = coordinator.submit_request(1, 0, 99).split_requests
coordinator.submit_request(2, 0, 50)
coordinator.apply_split(request.reservation, [(0, 49), (50, 99)])
ranges, completed = [], []
version = 0
while (assignment := coordinator.assign_next_part('w', 1)) is not None:
    ranges.append(assignment.range.as_closed())
    accepted = coordinator.accept_proven_empty(assignment.attempt, assignment.range)
    version += 1
    commit = coordinator.confirm_commit(coordinator.generation, [accepted.publication], version)
    completed += commit.completed
result = (ranges, coordinator.is_idle, sorted(completed))
");
    assert_eq!(result, (vec![(0, 49), (50, 99)], true, vec![1, 2]));
}

#[test]
fn the_operator_steps_and_continues_from_a_saved_state() {
    let result: Vec<Option<i64>> = run(c"
stream = core.LogicalStreamId('07' * 32)
first = core.RollingSum3('lab', stream)
result = [first.step(key, value) for key, value in [(1, 2), (2, 5), (3, 4)]]
second = core.RollingSum3('lab', stream)
second.restore(first.snapshot())
result.append(second.step(4, 8))
first.reset()
result.append(first.step(4, 8))
assert first.descriptor == second.descriptor
");
    assert_eq!(result, [None, None, Some(11), Some(17), None]);
}
