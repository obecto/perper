//! Acceptance of the first environment of spec §7.1: a Rust program that embeds
//! the rolling sum of three. The Python package runs the same measurements
//! locally and on Ray in `tests/test_acceptance_section7.py` and expects the
//! same identifiers.

use std::collections::BTreeMap;

use perper_core::embedded::{
    AsyncInput, AsyncVersionSlot, AsyncVersionWriter, BoundedArchiveRing, CapacityRule,
    EmbeddedPlan, FixedBuf, PreparedVersion, PublishRejection, SingleNode,
};
use perper_core::graph::{
    Capabilities, DataType, EmbeddedBlocker, FieldSpec, Graph, GraphError, NodeKind, NodeSpec,
    RemoteIo, SchemaDescriptor,
};
use perper_core::identity::{LogicalPartitionId, LogicalStreamSpec, ParamMap, ParamValue};
use perper_core::operator::{
    CheckpointBoundary, CheckpointEnvelope, Emitted, Event, EventOperator, InputCheckpoint,
    InputPort, Interruption, InterruptionReason, InterruptionScope, InvalidReason, RestoreError,
    RestoreTarget, Validity,
};
use perper_core::rolling_sum::{RollingSum, RollingSum3, MEASUREMENTS_ROLE};

/// The keys and values of spec §1.1.
const MEASUREMENTS: [(i64, i64); 4] = [(1, 2), (2, 5), (3, 4), (4, 8)];
const SHORT: Validity<i64> = Validity::Invalid(InvalidReason::InsufficientHistory);
const SUMS: [Validity<i64>; 4] = [SHORT, SHORT, Validity::Valid(11), Validity::Valid(17)];

/// The Python acceptance suite expects the same two identifiers.
const SOURCE_ID: &str = "c663ef199072f48e0378a7fc03898a797e26bae1f13d7f582465769766f42b6f";
const SUM_ID: &str = "a5b6eb2c6b9d412a9498bd8325099297ca2a410919188a0d95b04016d06e102b";

/// The definition `VirtualDataset.create("measurements", …)` makes in Python.
fn source() -> LogicalStreamSpec {
    let text = |text: &str| ParamValue::String(text.to_owned());
    LogicalStreamSpec {
        namespace: "acceptance".to_owned(),
        name: "measurements".to_owned(),
        code_version: "1".to_owned(),
        schema_version: "1".to_owned(),
        params: ParamMap::from([
            ("device".to_owned(), text("A")),
            ("scale".to_owned(), ParamValue::Float64(1.0)),
            (
                "fields".to_owned(),
                ParamValue::List(vec![text("min"), text("max")]),
            ),
        ]),
        affecting_settings: ParamMap::new(),
        inputs: BTreeMap::new(),
    }
}

fn operator() -> RollingSum3 {
    RollingSum3::new("acceptance", source().logical_stream_id()).unwrap()
}

fn event((key, value): (i64, i64)) -> Event<i64, i64> {
    Event::new(InputPort(0), key, 0, value)
}

type Plan = EmbeddedPlan<SingleNode<RollingSum3>>;

fn step(plan: &mut Plan, measurement: (i64, i64)) -> Validity<i64> {
    let mut out: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1);
    plan.step_event(&event(measurement), &mut out).unwrap();
    assert_eq!(out.as_slice()[0].key, measurement.0);
    out.as_slice()[0].value
}

#[test]
fn one_definition_has_one_identifier_in_rust_and_python() {
    assert_eq!(source().logical_stream_id().to_string(), SOURCE_ID);
    assert_eq!(operator().descriptor().operator_id.to_string(), SUM_ID);

    let changes: [fn(&mut LogicalStreamSpec); 5] = [
        |spec| {
            spec.params
                .insert("device".to_owned(), ParamValue::String("B".to_owned()));
        },
        |spec| {
            spec.params
                .insert("scale".to_owned(), ParamValue::Float64(2.0));
        },
        |spec| spec.code_version = "2".to_owned(),
        |spec| spec.schema_version = "2".to_owned(),
        |spec| match spec.params.get_mut("fields") {
            Some(ParamValue::List(fields)) => fields.reverse(),
            other => panic!("{other:?} is no list"),
        },
    ];
    let mut found = vec![source().logical_stream_id()];
    for change in changes {
        let mut changed = source();
        change(&mut changed);
        found.push(changed.logical_stream_id());
    }
    let distinct: std::collections::BTreeSet<_> = found.iter().collect();
    assert_eq!(distinct.len(), found.len());

    // Another window is another operator over the same input.
    let wider = RollingSum::<4>::new("acceptance", source().logical_stream_id()).unwrap();
    assert_ne!(
        wider.descriptor().operator_id,
        operator().descriptor().operator_id
    );
}

#[test]
fn the_sums_are_11_and_17_in_every_way_to_run_them() {
    let mut plan = EmbeddedPlan::single(operator(), CapacityRule::Halt);
    assert_eq!(MEASUREMENTS.map(|m| step(&mut plan, m)), SUMS);

    for size in 1..=4 {
        let mut batched = operator();
        let mut out: Vec<Emitted<i64, Validity<i64>>> = Vec::new();
        for batch in MEASUREMENTS.chunks(size) {
            batched
                .process_batch(batch.iter().copied().map(event), &mut out)
                .unwrap();
        }
        let sums: Vec<_> = out.iter().map(|emitted| emitted.value).collect();
        assert_eq!(sums, SUMS, "batches of {size}");
        assert_eq!(&batched, plan.operator(), "batches of {size}");
    }
}

fn checkpoint(plan: &Plan) -> CheckpointEnvelope<i64> {
    CheckpointEnvelope::capture(
        plan.operator(),
        CheckpointBoundary {
            partition: LogicalPartitionId("default".to_owned()),
            inputs: BTreeMap::from([(
                MEASUREMENTS_ROLE.to_owned(),
                InputCheckpoint {
                    stream: source().logical_stream_id(),
                    version: 1,
                    position: Some(event(MEASUREMENTS[2]).position),
                },
            )]),
            cursor: plan.cursor(),
            last_output: Some(event(MEASUREMENTS[2]).position),
            complete_through: None,
        },
    )
}

fn target(version: u64) -> RestoreTarget {
    let input = (source().logical_stream_id(), version);
    RestoreTarget {
        partition: LogicalPartitionId("default".to_owned()),
        inputs: BTreeMap::from([(MEASUREMENTS_ROLE.to_owned(), input)]),
    }
}

#[test]
fn a_restored_state_gives_17_and_an_interrupted_one_is_invalid() {
    let mut plan = EmbeddedPlan::single(operator(), CapacityRule::Halt);
    for measurement in &MEASUREMENTS[..3] {
        step(&mut plan, *measurement);
    }
    let saved = checkpoint(&plan);

    let mut resumed = EmbeddedPlan::single(operator(), CapacityRule::Halt);
    saved
        .restore_into(resumed.operator_mut(), &target(1))
        .unwrap();
    resumed.restore_position(saved.boundary.cursor);
    assert_eq!(step(&mut resumed, MEASUREMENTS[3]), Validity::Valid(17));

    // The measurements between the third and the fourth are not known.
    plan.reset(&Interruption {
        scope: InterruptionScope::AllState,
        reason: InterruptionReason::InputGap,
    });
    let lost = Validity::Invalid(InvalidReason::Interrupted);
    assert_eq!(step(&mut plan, MEASUREMENTS[3]), lost);
    // Three new measurements make a sum again, without any from before the gap.
    assert_eq!(step(&mut plan, (5, 1)), lost);
    assert_eq!(step(&mut plan, (6, 1)), Validity::Valid(10));

    // A state is used only for what it was saved from.
    let mut fresh = operator();
    assert_eq!(
        saved.restore_into(&mut fresh, &target(2)),
        Err(RestoreError::InputMismatch {
            role: MEASUREMENTS_ROLE.to_owned()
        })
    );
    let mut wider = RollingSum::<4>::new("acceptance", source().logical_stream_id()).unwrap();
    assert_eq!(
        saved.restore_into(&mut wider, &target(1)),
        Err(RestoreError::OperatorMismatch)
    );
    let mut other_format = saved.clone();
    other_format.operator.state_format_version += 1;
    assert!(other_format.restore_into(&mut fresh, &target(1)).is_err());
    assert_eq!(fresh, operator());
}

fn source_node(name: &str, is_python: bool) -> NodeSpec {
    NodeSpec {
        id: source().logical_stream_id(),
        name: name.to_owned(),
        kind: NodeKind::Source,
        capabilities: Capabilities {
            supports_history: true,
            supports_live: true,
            supports_batches: true,
            supports_embedded: false,
            requires_full_range: false,
            is_python,
            remote_io: RemoteIo::None,
        },
        inputs: Vec::new(),
        output_schema: SchemaDescriptor {
            fields: vec![FieldSpec {
                name: "value".to_owned(),
                data_type: DataType::Int64,
                unit: None,
                nullable: false,
            }],
        },
    }
}

#[test]
fn what_cannot_be_embedded_is_reported_before_the_first_step() {
    let sum = operator();
    let output = [sum.descriptor().operator_id];
    let prepare = |source_node: Option<NodeSpec>, provided: &[_]| {
        let mut graph = Graph::new();
        if let Some(node) = source_node {
            graph.add_node(node).unwrap();
        }
        graph.add_node(sum.node_spec()).unwrap();
        graph.embedded_schedule(&output, provided).map(|_| ())
    };
    let provided = [source().logical_stream_id()];

    // The program gives the measurements itself, so their origin does not matter.
    assert_eq!(prepare(Some(source_node("m", true)), &provided), Ok(()));
    assert!(matches!(
        prepare(Some(source_node("m", true)), &[]),
        Err(GraphError::NotEmbeddable { blocker, .. }) if blocker == EmbeddedBlocker::Python
    ));
    assert!(matches!(
        prepare(None, &[]),
        Err(GraphError::UnknownNode { .. })
    ));
    let mut text = source_node("m", false);
    text.output_schema.fields[0].data_type = DataType::Utf8;
    assert!(matches!(
        prepare(Some(text), &provided),
        Err(GraphError::IncompatibleSchema { .. })
    ));
}

/// A version of the slower input: its number, when it came and when it is valid.
type Version = (u64, i64, i64, i64);

/// What a step at a key sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seen {
    Value(u64),
    Missing,
    NotYet(u64),
    Expired(u64),
}

fn publish(
    writer: &mut AsyncVersionWriter<u64, i64>,
    (sequence, received_at, valid_from, valid_until): Version,
) -> Result<(), PublishRejection> {
    writer.publish(PreparedVersion {
        sequence,
        received_at,
        valid_from,
        valid_until,
        value: sequence * 10,
    })
}

/// Steps through the keys 1 to 9. `versions_at` says what the slower branch
/// delivers before the step at a key. Returns what each step has seen and the
/// deliveries that a replay needs.
fn steps_with(versions_at: &[(i64, Version)]) -> (Vec<Seen>, Vec<(i64, Version)>) {
    let (mut writer, mut reader) = AsyncVersionSlot::new(4, 4).unwrap().split();
    let (mut seen, mut archive) = (Vec::new(), Vec::new());
    for key in 1..=9 {
        for (_, version) in versions_at.iter().filter(|(at, _)| *at == key) {
            // A version that was overtaken never reaches the loop.
            match publish(&mut writer, *version) {
                Ok(()) | Err(PublishRejection::StaleSequence { .. }) => {}
                Err(refusal) => panic!("{refusal}"),
            }
        }
        while let Some(delivery) = reader.receive() {
            let (_, (_, _, from, until)) = versions_at
                .iter()
                .find(|(_, version)| version.0 == delivery.sequence)
                .unwrap();
            // The position it counts as received at, not the one it claims.
            archive.push((
                key,
                (delivery.sequence, delivery.received_at, *from, *until),
            ));
        }
        seen.push(match reader.read(key) {
            AsyncInput::Valid(version) => {
                assert_eq!(*version.value, version.sequence * 10);
                Seen::Value(version.sequence)
            }
            AsyncInput::Missing => Seen::Missing,
            AsyncInput::NotYetValid(version) => Seen::NotYet(version.sequence),
            AsyncInput::Expired(version) => Seen::Expired(version.sequence),
            AsyncInput::PositionRegressed => panic!("the keys only grow"),
        });
    }
    (seen, archive)
}

/// A name, the position and version of each delivery, and what the steps see.
type Case = (&'static str, Vec<(i64, Version)>, Vec<Seen>);

#[test]
fn a_replay_of_the_deliveries_sees_the_same_versions() {
    let first = (1, 1, 1, 4);
    let second = (2, 2, 3, 9);
    let third = (3, 5, 7, 9);
    let v = Seen::Value;
    let in_time = [v(1), v(2), v(2), v(2), v(2), v(3), v(3), v(3)];
    let cases: [Case; 5] = [
        (
            "in time",
            vec![(1, first), (2, second), (5, third)],
            [&[Seen::Missing][..], &in_time].concat(),
        ),
        (
            // The second says that it came at 2, but the loop gets it after its
            // step at 5. So it counts as received at 5 and serves from 6 on.
            "delayed",
            vec![(1, first), (6, second)],
            vec![
                Seen::Missing,
                v(1),
                v(1),
                v(1),
                Seen::Expired(1),
                v(2),
                v(2),
                v(2),
                v(2),
            ],
        ),
        (
            // The second overtakes the first, which is dropped.
            "swapped",
            vec![(2, second), (3, first)],
            [&[Seen::Missing, Seen::Missing][..], &[v(2); 7]].concat(),
        ),
        (
            "expired",
            vec![(1, first)],
            [
                &[Seen::Missing, v(1), v(1), v(1)][..],
                &[Seen::Expired(1); 5],
            ]
            .concat(),
        ),
        ("missing", vec![], vec![Seen::Missing; 9]),
    ];
    for (name, versions, expected) in cases {
        let (seen, archive) = steps_with(&versions);
        assert_eq!(seen, expected, "{name}");
        let (again, same_archive) = steps_with(&archive);
        assert_eq!((again, &same_archive), (seen, &archive), "{name}");
    }
    // A version that is only valid later says so and gives no value.
    let (seen, _) = steps_with(&[(1, (1, 1, 4, 9))]);
    assert_eq!(seen[1..4], [Seen::NotYet(1), Seen::NotYet(1), v(1)]);
}

#[test]
fn a_full_buffer_leaves_an_explicit_gap() {
    // A slower branch that is ahead of the loop is refused, not overwritten.
    let (mut writer, mut reader) = AsyncVersionSlot::new(1, 1).unwrap().split();
    assert_eq!(publish(&mut writer, (1, 0, 1, 9)), Ok(()));
    assert_eq!(
        publish(&mut writer, (2, 0, 1, 9)),
        Err(PublishRejection::ReadyQueueFull)
    );
    assert_eq!(writer.refused_full(), 1);
    assert_eq!(reader.receive().map(|delivery| delivery.sequence), Some(1));
    assert_eq!(reader.read(1).valid(), Some(&10));

    // The archive of the results says exactly which ones it has not taken.
    let mut plan = EmbeddedPlan::single(operator(), CapacityRule::Halt);
    let (mut archive, mut archiver) = BoundedArchiveRing::new(2).unwrap().split();
    let mut refused = 0;
    for measurement in MEASUREMENTS {
        let sum = step(&mut plan, measurement);
        refused += u64::from(archive.push(measurement.0, sum).is_err());
    }
    assert_eq!((refused, archiver.dropped_total()), (2, 2));
    let kept: Vec<_> = std::iter::from_fn(|| archiver.pop())
        .map(|record| (record.position, record.value, record.dropped_before))
        .collect();
    assert_eq!(kept, vec![(1, SHORT, None), (2, SHORT, None)]);
    archive.push(5, Validity::Valid(0)).unwrap();
    let gap = archiver.pop().unwrap().dropped_before.unwrap();
    assert_eq!((gap.first, gap.last, gap.count), (3, 4, 2));
}
