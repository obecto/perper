//! Exact values and stable order through write, `OPTIMIZE` and read, and a key
//! that is not a number.

use std::fmt;
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, AsArray as _, BinaryArray, BooleanArray, Date32Array, Decimal128Array,
    FixedSizeListArray, Float32Array, Float64Array, Int64Array, ListArray, RecordBatch,
    StringArray, StructArray, TimestampMicrosecondArray,
};
use arrow::datatypes::{DataType, Field, Float32Type, Float64Type, Schema};
use perper_core::identity::PublishConfig;
use perper_core::interval::{Bound, ClosedRange, Interval, Neighbor, StreamKey};
use perper_delta::codec::DurableKey;
use perper_delta::maintenance::{MaintenanceConfig, VacuumOptions};
use perper_delta::publisher::PublisherConfig;
use perper_delta::reader::{History, ScanRequest};
use perper_delta::schema::DatasetSchema;
use perper_delta::table::Requirement;
use perper_delta::writer::{Assignment, HistoryWriter, Proof, WriterOptions};
use perper_delta::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::common::*;

/// Merges whatever fits together.
const EAGER: MaintenanceConfig = MaintenanceConfig {
    min_small_files: 1,
    max_small_file_age: std::time::Duration::ZERO,
    checkpoint_interval: Some(1),
    separating_keys: Vec::new(),
};

fn exotic() -> (DatasetSchema, RecordBatch) {
    let keys = Int64Array::from(vec![1, 1, 2, 3, 3, 3]);
    let nans = [
        0x7ff8_0000_0000_0000_u64,
        0x7ff8_0000_0000_0001,
        0xfff0_0000_0000_0123,
    ]
    .map(|bits| Some(f64::from_bits(bits)));
    let x = Float64Array::from(
        [
            nans.as_slice(),
            &[None, Some(-0.0), Some(f64::NEG_INFINITY)],
        ]
        .concat(),
    );
    let y = Float32Array::from(vec![
        Some(f32::from_bits(0x7fc0_0001)),
        Some(f32::INFINITY),
        Some(-0.0),
        Some(0.0),
        None,
        Some(f32::MIN_POSITIVE / 2.0),
    ]);
    let raw = BinaryArray::from_opt_vec(vec![
        Some(b"\x00\xff"),
        None,
        Some(b""),
        Some(b"line\n"),
        Some(b"\x80"),
        None,
    ]);
    let fixed = FixedSizeListArray::from_iter_primitive::<Float32Type, _, _>(
        vec![
            Some(vec![Some(1.0), None]),
            None,
            Some(vec![Some(f32::NAN), Some(-0.0)]),
            Some(vec![None, None]),
            Some(vec![Some(2.0), Some(3.0)]),
            None,
        ],
        2,
    );
    let list = ListArray::from_iter_primitive::<Float64Type, _, _>(vec![
        Some(vec![]),
        None,
        Some(vec![Some(1.0), None, Some(f64::NAN)]),
        Some(vec![Some(-0.0)]),
        Some(vec![]),
        None,
    ]);
    let nested = StructArray::from(vec![(
        Arc::new(Field::new("label", DataType::Utf8, true)),
        Arc::new(StringArray::from(vec![
            Some("a"),
            None,
            Some(""),
            Some("\u{436}"),
            None,
            Some("z"),
        ])) as ArrayRef,
    )]);
    let columns: Vec<(&str, ArrayRef, bool)> = vec![
        ("ts", Arc::new(keys), false),
        ("x", Arc::new(x), true),
        ("y", Arc::new(y), true),
        ("raw", Arc::new(raw), true),
        ("fixed", Arc::new(fixed), true),
        ("list", Arc::new(list), true),
        ("nested", Arc::new(nested), true),
        (
            "valid",
            Arc::new(BooleanArray::from(vec![
                true, false, true, true, false, false,
            ])),
            false,
        ),
        (
            "day",
            Arc::new(Date32Array::from(vec![
                Some(-1),
                None,
                Some(0),
                Some(1),
                None,
                None,
            ])),
            true,
        ),
        (
            "at",
            Arc::new(
                TimestampMicrosecondArray::from(vec![i64::MIN, -1, 0, 1, 2, i64::MAX])
                    .with_timezone("UTC"),
            ),
            false,
        ),
        (
            "level",
            Arc::new(
                Decimal128Array::from(vec![Some(-1), None, Some(0), Some(12345), Some(5), None])
                    .with_precision_and_scale(38, 9)
                    .unwrap(),
            ),
            true,
        ),
    ];
    let fields: Vec<Field> = columns
        .iter()
        .map(|(name, column, nullable)| Field::new(*name, column.data_type().clone(), *nullable))
        .collect();
    let schema = Arc::new(Schema::new(fields));
    let columns = columns.into_iter().map(|(_, column, _)| column).collect();
    let batch = RecordBatch::try_new(Arc::clone(&schema), columns).unwrap();
    (DatasetSchema::new::<i64>(schema, "ts").unwrap(), batch)
}

/// Arrow compares floats by total order, so equality is bit-exact, except
/// inside lists, where the bits are compared separately.
fn assert_exact(actual: &RecordBatch, expected: &RecordBatch) {
    assert_eq!(actual.schema(), expected.schema());
    assert_eq!(actual.num_rows(), expected.num_rows());
    for (index, field) in expected.schema().fields().iter().enumerate() {
        let (actual, expected) = (actual.column(index), expected.column(index));
        assert_eq!(bits(actual), bits(expected), "{}", field.name());
    }
}

fn bits(array: &ArrayRef) -> Vec<String> {
    (0..array.len())
        .map(|row| {
            if array.is_null(row) {
                return "null".to_owned();
            }
            match array.data_type() {
                DataType::Float32 => {
                    format!(
                        "{:x}",
                        array.as_primitive::<Float32Type>().value(row).to_bits()
                    )
                }
                DataType::Float64 => {
                    format!(
                        "{:x}",
                        array.as_primitive::<Float64Type>().value(row).to_bits()
                    )
                }
                DataType::List(_) => format!("{:?}", bits(&array.as_list::<i32>().value(row))),
                DataType::FixedSizeList(..) => {
                    format!("{:?}", bits(&array.as_fixed_size_list().value(row)))
                }
                _ => format!("{:?}", array.slice(row, 1)),
            }
        })
        .map(|text| text.split_whitespace().collect())
        .collect()
}

#[tokio::test]
async fn every_supported_value_survives_exactly() {
    let world = World::new();
    let (schema, batch) = exotic();
    let mut definition = definition("exotic");
    definition.schema = schema.clone();
    let mut publisher = world.publisher(&definition).await;
    // Three files, so that OPTIMIZE has to rewrite the values.
    for (index, (keys, rows)) in [((0, 1), 0..2), ((2, 2), 2..3), ((3, 9), 3..6)]
        .into_iter()
        .enumerate()
    {
        let part = batch.slice(rows.start, rows.len());
        let id = attempt(&publisher, index as u64);
        let submission = submit(&world.storage, &definition, id, "p", keys, &part).await;
        publish_one(&mut publisher, submission).await;
    }
    assert_exact(
        &read(&world.storage, &definition, "p", (0, 9), None).await,
        &batch,
    );

    let before = publisher.snapshot().version();
    let report = publisher
        .maintain(
            &PublishConfig::default(),
            &EAGER,
            100,
            &VacuumOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        (report.optimize.files_before, report.optimize.files_after),
        (6, 2)
    );
    assert_eq!(report.checkpoint, Some(before + 1));
    assert_eq!(publisher.snapshot().files().len(), 1);
    let fresh = world.reopen("team", "fresh");
    assert_exact(&read(&fresh, &definition, "p", (0, 9), None).await, &batch);
}

#[tokio::test]
async fn ten_thousand_equal_keys_keep_their_order() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let group = rows((0..10_000).map(|row| (7, f64::from(row))));
    let id = attempt(&publisher, 1);
    // Many small files for one key: a tiny target and small batches.
    let mut writer = writer(&world.storage, &definition, id, options(20_000, 60.0));
    writer.assign(assignment("p", 0, Some(9))).unwrap();
    for start in (0..10_000).step_by(1000) {
        writer
            .push(&partition("p"), None, &group.slice(start, 1000))
            .unwrap();
    }
    let submission = writer.finish().await.unwrap().submissions.remove(0);
    assert!(submission.files.len() > 2, "{}", submission.files.len());
    publish_one(&mut publisher, submission).await;
    assert_eq!(
        read(&world.storage, &definition, "p", (0, 9), None).await,
        group
    );

    let report = publisher
        .maintain(
            &PublishConfig::default(),
            &EAGER,
            2,
            &VacuumOptions::default(),
        )
        .await
        .unwrap();
    assert!(report.optimize.files_before > 2);
    assert_eq!(publisher.snapshot().files().len(), 1);
    let history = History::<i64>::new(&world.storage, definition.stream());
    let request = ScanRequest::new(range(7, 7), Requirement::partitions(["p"]));
    let mut scan = history.scan(request, None).await.unwrap();
    let mut next = 0;
    while let Some(batch) = scan.next_batch().await.unwrap() {
        let values = batch.rows.column(1).as_primitive::<Float64Type>();
        for (position, value) in batch.positions.iter().zip(values.values()) {
            assert_eq!((*position, *value), (next, next as f64));
            next += 1;
        }
    }
    assert_eq!(next, 10_000);
}

/// A text key: ordered and exact, but without a provable next key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Name(pub String);

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl StreamKey for Name {
    fn successor(&self) -> Neighbor<Self> {
        Neighbor::Unprovable
    }

    fn predecessor(&self) -> Neighbor<Self> {
        Neighbor::Unprovable
    }

    fn encode_canonical(&self, out: &mut Vec<u8>) {
        self.0.encode_canonical(out);
    }
}

impl DurableKey for Name {
    fn arrow_type() -> DataType {
        DataType::Utf8
    }

    fn from_array(array: &ArrayRef) -> Result<Vec<Self>> {
        let names = array
            .as_string_opt::<i32>()
            .ok_or_else(|| Error::InvalidInput("not text".into()))?;
        Ok(names
            .iter()
            .flatten()
            .map(|name| Self(name.into()))
            .collect())
    }
}

#[tokio::test]
async fn text_keys_keep_exact_open_bounds() {
    let world = World::new();
    let name = |text: &str| Name(text.into());
    let schema = Arc::new(Schema::new(vec![
        Field::new("name", DataType::Utf8, false),
        Field::new("n", DataType::Int64, false),
    ]));
    let mut definition = definition("names");
    definition.schema = DatasetSchema::new::<Name>(Arc::clone(&schema), "name").unwrap();
    let config = PublisherConfig::new("c");
    let mut publisher = take_over::<Name>(&world.storage, &definition, config)
        .await
        .unwrap();
    let id = publisher.attempt(1);
    let stream = definition.stream();
    let options = WriterOptions::default();
    let mut writer = HistoryWriter::<Name>::new(
        &world.storage,
        stream,
        definition.schema.clone(),
        id,
        options,
    );
    writer
        .assign(Assignment {
            partition: partition("p"),
            start: Bound::Excluded(name("b")),
            end: None,
            scope: perper_core::identity::Digest::from_bytes([0; 32]),
            inputs: Default::default(),
        })
        .unwrap();
    let batch = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(vec!["ba", "c", "c"])),
            Arc::new(Int64Array::from(vec![1, 2, 3])),
        ],
    )
    .unwrap();
    writer.push(&partition("p"), None, &batch).unwrap();
    writer
        .prove(&partition("p"), Proof::through(Bound::Excluded(name("d"))))
        .unwrap();
    let submissions = writer.stop().await.unwrap().submissions;
    let report = publisher.publish(submissions).await.unwrap();
    assert!(report.submissions[0].is_ok());

    let history = History::<Name>::new(&world.storage, definition.stream());
    let requirement = Requirement::partitions(["p"]);
    let query = ClosedRange::new(name("b"), name("d"));
    let gaps = history.find_gaps(&query, &requirement, None).await.unwrap();
    assert_eq!(
        gaps,
        [Interval::point(name("b")), Interval::point(name("d"))]
    );
    let query = ClosedRange::new(name("ba"), name("czzz"));
    let scan = history
        .scan(ScanRequest::new(query, requirement), None)
        .await
        .unwrap();
    assert_eq!(scan.collect().await.unwrap(), batch);

    // The wrong key type does not open the table.
    let wrong = History::<i64>::new(&world.storage, definition.stream());
    assert!(matches!(
        wrong.snapshot(None).await,
        Err(Error::IdentityMismatch { .. })
    ));
}
