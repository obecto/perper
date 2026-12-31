//! The rolling sum of the last three measurements, embedded in a Rust program.
//!
//! The program feeds measurements itself, so the stored source is never
//! opened. Before the first step the graph is checked for anything that
//! could block a step. The loop then runs with buffers prepared up front:
//! it steps the operator, takes in whole versions of a slower input between
//! steps and hands every result to a bounded archive ring.
//!
//! ```text
//! cargo run --example rolling_sum_embedded
//! ```

use std::error::Error;

use perper_core::embedded::{
    AsyncInput, AsyncVersionSlot, BoundedArchiveRing, CapacityRule, EmbeddedPlan, FixedBuf,
    PreparedVersion, SingleNode,
};
use perper_core::graph::{
    Capabilities, DataType, FieldSpec, Graph, NodeKind, NodeSpec, RemoteIo, SchemaDescriptor,
};
use perper_core::identity::{LogicalStreamId, LogicalStreamSpec, ParamMap, ParamValue};
use perper_core::operator::{Emitted, Event, EventOperator, InputPort, Validity};
use perper_core::rolling_sum::RollingSum3;

/// A limit prepared by a slower branch; the loop only reads whole versions.
#[derive(Debug)]
struct Limit {
    alert_above: i64,
}

fn measurements_source() -> NodeSpec {
    let spec = LogicalStreamSpec {
        namespace: "example".to_owned(),
        name: "measurements".to_owned(),
        code_version: "1".to_owned(),
        schema_version: "1".to_owned(),
        params: ParamMap::from([("sensor".to_owned(), ParamValue::String("s1".to_owned()))]),
        affecting_settings: ParamMap::new(),
        inputs: Default::default(),
    };
    NodeSpec {
        id: spec.logical_stream_id(),
        name: spec.name,
        kind: NodeKind::Source,
        // The stored history lives in a table; an embedded program cannot read it.
        capabilities: Capabilities {
            supports_history: true,
            supports_live: true,
            supports_batches: true,
            supports_embedded: false,
            requires_full_range: false,
            is_python: false,
            remote_io: RemoteIo::Delta,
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

fn main() -> Result<(), Box<dyn Error>> {
    // 1. Declare the graph: a stored source and the rolling sum over it.
    let source = measurements_source();
    let source_id: LogicalStreamId = source.id;
    let rolling_sum = RollingSum3::new("example", source_id)?;
    let output_id = rolling_sum.descriptor().operator_id;
    let mut graph = Graph::new();
    graph.add_node(source)?;
    graph.add_node(rolling_sum.node_spec())?;
    println!("stream  {output_id}");

    // 2. Without the measurements the program would need the table: refused.
    match graph.embedded_schedule(&[output_id], &[]) {
        Err(error) => println!("refused {error}"),
        Ok(_) => return Err("a storage dependency was accepted for embedding".into()),
    }

    // 3. The program provides the measurements itself: everything left is local Rust.
    let schedule = graph.embedded_schedule(&[output_id], &[source_id])?;
    let mut plan =
        EmbeddedPlan::prepare(SingleNode(rolling_sum), schedule.routes, CapacityRule::Halt)?;

    // 4. Prepare every buffer before the first step.
    let mut out: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1);
    let (mut limit_writer, mut limit_reader) = AsyncVersionSlot::<Limit, i64>::new(2, 2)?.split();
    let (mut archive, mut archiver) = BoundedArchiveRing::<Validity<i64>, i64>::new(4)?.split();

    // The slower branch publishes its first version before the loop starts.
    limit_writer.publish(PreparedVersion {
        sequence: 1,
        received_at: 0,
        valid_from: 1,
        valid_until: 5,
        value: Limit { alert_above: 12 },
    })?;

    let measurements = [(1, 2), (2, 5), (3, 4), (4, 8), (5, 1), (6, 9), (7, 3)];
    for (key, value) in measurements {
        // Between two steps: take in the versions that arrived. A version
        // is used from the first key after the one it was received at.
        while let Some(delivery) = limit_reader.receive() {
            println!(
                "key {key}: received limit version {} (received at key {})",
                delivery.sequence, delivery.received_at
            );
        }

        out.clear();
        plan.step_event(&Event::new(InputPort(0), key, 0, value), &mut out)?;

        // Printing is for the reader of this example; the step above touches no heap
        // (see tests/zero_alloc_embedded.rs).
        for emitted in out.as_slice() {
            let (limit, alert_above) = match limit_reader.read(key) {
                AsyncInput::Valid(version) => (
                    format!("limit {}", version.value.alert_above),
                    Some(version.value.alert_above),
                ),
                AsyncInput::Expired(version) => {
                    (format!("limit version {} expired", version.sequence), None)
                }
                AsyncInput::NotYetValid(version) => (
                    format!("limit version {} not valid yet", version.sequence),
                    None,
                ),
                AsyncInput::Missing => ("no limit yet".to_owned(), None),
                AsyncInput::PositionRegressed => {
                    return Err("the limit was read at an earlier key".into())
                }
            };
            let alert = match (emitted.value, alert_above) {
                (Validity::Valid(sum), Some(alert_above)) if sum > alert_above => " ALERT",
                _ => "",
            };
            println!(
                "key {key}: value {value} -> {:?} ({limit}){alert}",
                emitted.value
            );
            // Hand the result to the archiver without waiting for it.
            if archive.push(emitted.key, emitted.value).is_err() {
                println!("key {key}: archive ring full, position recorded as dropped");
            }
        }

        // The slower branch delivers a new version while the loop is at key 5.
        if key == 5 {
            limit_writer.publish(PreparedVersion {
                sequence: 2,
                received_at: 5,
                valid_from: 6,
                valid_until: 7,
                value: Limit { alert_above: 20 },
            })?;
        }
    }

    // 5. The archiver drains the ring; every dropped position is accounted for.
    while let Some(record) = archiver.pop() {
        if let Some(gap) = record.dropped_before {
            println!(
                "archived gap: positions {}..={} dropped ({})",
                gap.first, gap.last, gap.count
            );
        }
        println!("archived key {}: {:?}", record.position, record.value);
    }
    if let Some(gap) = archive.take_pending_drop() {
        println!(
            "archived gap: positions {}..={} dropped ({})",
            gap.first, gap.last, gap.count
        );
    }
    let freed = limit_writer.reclaim();
    let stats = plan.stats();
    println!(
        "done: {} steps, {} dropped from the archive, {freed} expired version freed off the loop",
        stats.events,
        archiver.dropped_total()
    );
    Ok(())
}
