//! A scan returns the same rows from every layout of a Parquet file, and
//! decodes little more than what it returns.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arrow::array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use arrow::compute::{concat_batches, sort_to_indices, take};
use arrow::datatypes::{Field, Schema};
use bytes::Bytes;
use parquet::arrow::ArrowWriter;
use parquet::arrow::arrow_reader::{ArrowReaderOptions, ParquetRecordBatchReaderBuilder};
use parquet::basic::{Compression, ZstdLevel};
use parquet::data_type::ByteArray;
use parquet::file::metadata::{
    PageIndexPolicy, ParquetMetaData, ParquetMetaDataReader, ParquetMetaDataWriter,
};
use parquet::file::properties::{EnabledStatistics, WriterProperties, WriterPropertiesBuilder};
use parquet::file::statistics::Statistics;
use perper_core::identity::{Digest, PublishConfig, ReaderPosition};
use perper_core::interval::{Bound, ClosedRange};
use perper_delta::catalog::DatasetDefinition;
use perper_delta::codec::DurableKey;
use perper_delta::maintenance::{MaintenanceConfig, VacuumOptions};
use perper_delta::publisher::{Publisher, PublisherConfig};
use perper_delta::reader::{History, ScanRequest};
use perper_delta::schema::{DatasetSchema, LOGICAL_COLUMN};
use perper_delta::table::{Requirement, Snapshot};
use perper_delta::writer::{Assignment, HistoryWriter, Submission};
use sha2::{Digest as _, Sha256};

use crate::common::*;
use crate::types::Name;

const NAMES: [&str; 3] = ["p", "q", "r"];

/// One row: key, partition, position within the key, payload.
type Row<K> = (K, &'static str, u64, String);

/// A key type with keys at both ends of what the test covers.
trait TestKey: DurableKey {
    const ENDS: fn() -> (Self, Self);
    fn array(keys: Vec<Self>) -> ArrayRef;
}

impl TestKey for i64 {
    const ENDS: fn() -> (Self, Self) = || (i64::MIN, i64::MAX);
    fn array(keys: Vec<Self>) -> ArrayRef {
        Arc::new(Int64Array::from(keys))
    }
}

impl TestKey for Name {
    const ENDS: fn() -> (Self, Self) = || (Name(String::new()), Name("\u{44f}".repeat(50)));
    fn array(keys: Vec<Self>) -> ArrayRef {
        Arc::new(StringArray::from_iter_values(keys.iter().map(|key| &key.0)))
    }
}

fn batch_of<K: TestKey>(schema: &DatasetSchema, rows: &[Row<K>]) -> RecordBatch {
    let keys = K::array(rows.iter().map(|row| row.0.clone()).collect());
    let payloads = StringArray::from_iter_values(rows.iter().map(|row| &row.3));
    let columns = vec![Arc::new(payloads) as ArrayRef, keys];
    RecordBatch::try_new(Arc::clone(schema.arrow()), columns).unwrap()
}

/// The payload comes first, so the key is not the first column of the file.
fn define<K: TestKey>() -> DatasetDefinition {
    let mut definition = definition("layouts");
    let fields = vec![
        Field::new("payload", arrow::datatypes::DataType::Utf8, false),
        Field::new("key", K::arrow_type(), false),
    ];
    definition.schema = DatasetSchema::new::<K>(Arc::new(Schema::new(fields)), "key").unwrap();
    definition
}

fn zstd() -> WriterPropertiesBuilder {
    WriterProperties::builder().set_compression(Compression::ZSTD(ZstdLevel::try_new(1).unwrap()))
}

/// What the files of all earlier versions of this library look like: a single
/// row group with a page index.
fn single_group() -> WriterProperties {
    zstd().build()
}

type Layout = (&'static str, WriterProperties);

fn layouts() -> Vec<Layout> {
    let small = || {
        zstd()
            .set_data_page_row_count_limit(100)
            .set_write_batch_size(50)
    };
    let groups = |rows| small().set_max_row_group_row_count(Some(rows));
    vec![
        ("single group", single_group()),
        ("pages", small().build()),
        ("groups and pages", groups(700).build()),
        (
            "groups without a page index",
            groups(700)
                .set_statistics_enabled(EnabledStatistics::Chunk)
                .set_offset_index_disabled(true)
                .build(),
        ),
        (
            "no statistics",
            groups(700)
                .set_statistics_enabled(EnabledStatistics::None)
                .build(),
        ),
        (
            "nothing to prune by",
            small()
                .set_statistics_enabled(EnabledStatistics::None)
                .set_offset_index_disabled(true)
                .build(),
        ),
    ]
}

struct Table<K: DurableKey> {
    world: World,
    definition: DatasetDefinition,
    publisher: Publisher<K>,
}

impl<K: TestKey> Table<K> {
    async fn new() -> Self {
        let world = World::new();
        let definition = define::<K>();
        let config = PublisherConfig::new("coordinator");
        let publisher = take_over(&world.storage, &definition, config)
            .await
            .unwrap();
        Self {
            world,
            definition,
            publisher,
        }
    }

    /// Covers `keys` in the given partitions with `rows`, in blocks of the
    /// given size, so that the partitions alternate in the file.
    async fn write(
        &self,
        attempt: u64,
        names: &[&str],
        keys: (K, K),
        rows: &[Row<K>],
        block: usize,
    ) -> Submission<K> {
        let id = self.publisher.attempt(attempt);
        let schema = &self.definition.schema;
        let mut writer = HistoryWriter::<K>::new(
            &self.world.storage,
            self.definition.stream(),
            schema.clone(),
            id,
            options(256 * MIB, 60.0),
        );
        for name in names {
            let assignment = Assignment {
                partition: partition(name),
                start: Bound::Included(keys.0.clone()),
                end: Some(Bound::Included(keys.1.clone())),
                scope: Digest::from_bytes([7; 32]),
                inputs: Default::default(),
            };
            writer.assign(assignment).unwrap();
        }
        let mut lanes: Vec<_> = names
            .iter()
            .map(|name| {
                let own: Vec<_> = rows.iter().filter(|row| row.1 == *name).cloned().collect();
                (partition(name), own)
            })
            .collect();
        while lanes.iter().any(|(_, rows)| !rows.is_empty()) {
            for (name, rows) in &mut lanes {
                let next: Vec<_> = rows.drain(..block.min(rows.len())).collect();
                if let Some(last) = next.last() {
                    let proven = Bound::Excluded(last.0.clone());
                    writer.push(name, None, &batch_of(schema, &next)).unwrap();
                    if last.0 > keys.0 {
                        let proof = perper_delta::writer::Proof::through(proven);
                        writer.prove(name, proof).unwrap();
                    }
                }
            }
        }
        writer.finish().await.unwrap().submissions.remove(0)
    }

    fn local_path(&self, path: &str) -> PathBuf {
        let table = self.world.storage.layout().table(&self.definition.stream());
        format!("/{table}/{path}").into()
    }

    /// Writes the only file of a submission again with other properties.
    fn lay_out(&self, submission: &mut Submission<K>, properties: &WriterProperties) {
        let rows = self.rows(submission);
        self.replace(submission, encode(&rows, properties));
    }

    /// The rows of the only file of a submission, as they are stored.
    fn rows(&self, submission: &Submission<K>) -> RecordBatch {
        let [file] = submission.files.as_slice() else {
            panic!("{} files", submission.files.len());
        };
        let file = std::fs::File::open(self.local_path(&file.path)).unwrap();
        let builder = ParquetRecordBatchReaderBuilder::try_new(file).unwrap();
        let schema = Arc::clone(builder.schema());
        let batches: Result<Vec<_>, _> = builder.build().unwrap().collect();
        concat_batches(&schema, &batches.unwrap()).unwrap()
    }

    /// Gives the only file of a submission another content.
    fn replace(&self, submission: &mut Submission<K>, bytes: Vec<u8>) {
        let file = &mut submission.files[0];
        file.size_bytes = bytes.len() as u64;
        file.sha256 = Some(Digest::from_bytes(Sha256::digest(&bytes).into()));
        std::fs::write(self.local_path(&file.path), bytes).unwrap();
    }

    /// Give the pruning fixture a malformed page with a matching file
    /// digest. A stale digest would reject the file before page selection.
    fn install_bad_page(&self, path: &str, bytes: &[u8]) {
        let version = self.publisher.snapshot().version();
        let log = self.local_path(&format!("_delta_log/{version:020}.json"));
        let mut lines = String::new();
        let mut found = false;
        for line in std::fs::read_to_string(&log).unwrap().lines() {
            let mut action: serde_json::Value = serde_json::from_str(line).unwrap();
            if action["add"]["path"] == path {
                let digest = Digest::from_bytes(Sha256::digest(bytes).into());
                action["add"]["tags"]["perper.sha256"] = digest.to_string().into();
                found = true;
            }
            lines.push_str(&action.to_string());
            lines.push('\n');
        }
        assert!(found);
        std::fs::write(self.local_path(path), bytes).unwrap();
        std::fs::write(log, lines).unwrap();
    }

    fn metadata(&self, path: &str) -> Arc<ParquetMetaData> {
        let file = std::fs::File::open(self.local_path(path)).unwrap();
        let options = ArrowReaderOptions::new().with_page_index_policy(PageIndexPolicy::Optional);
        let builder = ParquetRecordBatchReaderBuilder::try_new_with_options(file, options);
        Arc::clone(builder.unwrap().metadata())
    }

    async fn publish(&mut self, submissions: Vec<Submission<K>>) {
        let report = self.publisher.publish(submissions).await.unwrap();
        for outcomes in report.submissions {
            outcomes.unwrap();
        }
    }

    /// The latest version for a reader without copies of any file.
    async fn fresh(&self) -> Snapshot<K> {
        let storage = self.world.reopen("team", "fresh");
        let history = History::<K>::new(&storage, self.definition.stream());
        history.snapshot(None).await.unwrap().unwrap()
    }
}

fn encode(rows: &RecordBatch, properties: &WriterProperties) -> Vec<u8> {
    let mut writer =
        ArrowWriter::try_new(Vec::new(), rows.schema(), Some(properties.clone())).unwrap();
    writer.write(rows).unwrap();
    writer.into_inner().unwrap()
}

/// Rows with groups of equal keys of many sizes, also over the borders of
/// pages, row groups and batches.
fn sample<K: TestKey>(key: impl Fn(i64) -> K) -> Vec<Row<K>> {
    let (first, last) = K::ENDS();
    let mut rows = Vec::new();
    for (index, name) in NAMES.into_iter().enumerate() {
        let shift = i64::try_from(index).unwrap();
        let mut add = |key: &K, count: u64| {
            for seq in 0..count {
                let payload = format!("{name}-{key:.5}-{seq}");
                rows.push((key.clone(), name, seq, payload));
            }
        };
        add(&first, 2 + index as u64);
        for number in 0..300 {
            // Every fifth key is absent everywhere, others in one partition.
            let count = match number {
                150 => 450,
                _ if number % 5 == 4 || (number + shift) % 7 == 0 => 0,
                _ => (number * 13 + shift) % 8,
            };
            add(&key(number * 10), count.unsigned_abs());
        }
        add(&last, 3);
    }
    rows.sort_by(|a, b| (&a.0, a.1, a.2).cmp(&(&b.0, b.1, b.2)));
    rows
}

/// Compares a scan with the rows that were written, batch by batch.
async fn check<K: TestKey>(
    context: &str,
    snapshot: &Snapshot<K>,
    all: &[Row<K>],
    names: &[&str],
    keys: (K, K),
    resume: Option<&Row<K>>,
) {
    let (first, last) = &keys;
    let expected: Vec<Row<K>> = all
        .iter()
        .filter(|row| names.contains(&row.1) && row.0 >= *first && row.0 <= *last)
        .filter(|row| resume.is_none_or(|end| (&row.0, row.1, row.2) > (&end.0, end.1, end.2)))
        .cloned()
        .collect();
    let context = format!("{context}, {names:?}, {keys:?}, {resume:?}");
    let range = ClosedRange::new(first.clone(), last.clone());
    let mut request = ScanRequest::new(range, Requirement::partitions(names.iter().copied()));
    request.batch_rows = 257;
    let position = |row: &Row<K>| ReaderPosition {
        version: snapshot.version(),
        partition: partition(row.1),
        key: row.0.clone(),
        seq_in_key: row.2,
    };
    request.resume_after = resume.map(position);
    let mut scan = snapshot.scan(request).unwrap();
    let mut chunks = expected.chunks(257);
    while let Some(batch) = scan.next_batch().await.unwrap() {
        let rows = chunks.next().unwrap_or_default();
        assert_eq!(batch.positions.len(), rows.len(), "{context}");
        assert_eq!(batch.rows, batch_of(snapshot.schema(), rows), "{context}");
        for (index, row) in rows.iter().enumerate() {
            let place = (batch.partitions[index].0.as_str(), batch.positions[index]);
            assert_eq!(place, (row.1, row.2), "{context}");
        }
        assert_eq!(batch.last, position(rows.last().unwrap()), "{context}");
    }
    assert!(chunks.next().is_none(), "{context}");
}

/// All kinds of ranges, partitions and positions to continue from.
async fn check_all<K: TestKey>(
    context: &str,
    snapshot: &Snapshot<K>,
    all: &[Row<K>],
    names: &[&str],
    key: &impl Fn(i64) -> K,
) {
    let (first, last) = K::ENDS();
    let ranges = [
        (first.clone(), last.clone()),
        (first.clone(), first.clone()),
        (last.clone(), last.clone()),
        (first.clone(), key(20)),
        (key(20), key(100)),
        (key(1490), key(1510)),
        (key(1500), key(1500)),
        (key(2900), last.clone()),
        // No row has any of these keys.
        (key(40), key(49)),
        (key(1541), key(1545)),
    ];
    let resumes = [(first, 0), (key(1500), 0), (key(1500), 449), (last, 1)];
    for keys in ranges {
        for wanted in [&names[..1], &names[names.len() - 1..], names] {
            check(context, snapshot, all, wanted, keys.clone(), None).await;
            for (at, seq) in &resumes {
                for name in wanted {
                    let end = all
                        .iter()
                        .find(|row| (&row.0, row.1, row.2) == (at, *name, *seq));
                    if *at >= keys.0 && *at <= keys.1 {
                        assert!(end.is_some());
                        check(context, snapshot, all, wanted, keys.clone(), end).await;
                    }
                }
            }
        }
    }
}

async fn every_layout_reads_the_same<K: TestKey>(key: impl Fn(i64) -> K) {
    let all = sample(&key);
    for (layout, properties) in layouts() {
        for names in [&NAMES[..1], &NAMES[..]] {
            let own: Vec<_> = all
                .iter()
                .filter(|r| names.contains(&r.1))
                .cloned()
                .collect();
            let mut table = Table::<K>::new().await;
            // The partitions take turns in the file, each with several blocks.
            let mut written = table.write(1, names, K::ENDS(), &own, 333).await;
            table.lay_out(&mut written, &properties);
            table.publish(vec![written]).await;
            let snapshot = table.fresh().await;
            assert_eq!(snapshot.files().len(), 1);
            check_all(layout, &snapshot, &own, names, &key).await;
        }
    }
}

#[tokio::test]
async fn integer_keys_are_read_exactly_from_every_layout() {
    every_layout_reads_the_same(|number| number).await;
}

#[tokio::test]
async fn text_keys_are_read_exactly_from_every_layout() {
    every_layout_reads_the_same(|number| Name(format!("k{number:06}"))).await;
}

/// Statistics hold only the first bytes of a long text.
#[tokio::test]
async fn text_keys_that_differ_late_are_read_exactly_from_every_layout() {
    every_layout_reads_the_same(|number| Name(format!("{}{number:06}", "k".repeat(80)))).await;
}

/// What this library writes and merges now, in several files that overlap.
#[tokio::test]
async fn merged_and_overlapping_files_are_read_exactly() {
    let key = |number: i64| number;
    let all = sample(key);
    let mut table = Table::<i64>::new().await;
    let mut submissions = Vec::new();
    for (attempt, names) in [&NAMES[..2], &NAMES[2..]].into_iter().enumerate() {
        for (index, keys) in [(i64::MIN, 1499), (1500, 1500), (1501, i64::MAX)]
            .into_iter()
            .enumerate()
        {
            let own: Vec<_> = all
                .iter()
                .filter(|row| names.contains(&row.1) && row.0 >= keys.0 && row.0 <= keys.1)
                .cloned()
                .collect();
            let number = (attempt * 3 + index) as u64;
            submissions.push(table.write(number, names, keys, &own, 333).await);
        }
    }
    table.publish(submissions).await;
    let snapshot = table.fresh().await;
    assert_eq!(snapshot.files().len(), 6);
    let mut scan = snapshot
        .scan(ScanRequest::new(
            range(i64::MIN, i64::MAX),
            Requirement::partitions(NAMES),
        ))
        .unwrap();
    let mut rows = 0;
    while let Some(batch) = scan.next_batch().await.unwrap() {
        assert_eq!(
            batch.rows,
            batch_of(snapshot.schema(), &all[rows..rows + batch.positions.len()])
        );
        rows += batch.positions.len();
    }
    assert_eq!(rows, all.len());

    let eager = MaintenanceConfig {
        min_small_files: 1,
        max_small_file_age: Duration::ZERO,
        checkpoint_interval: None,
        separating_keys: Vec::new(),
    };
    table
        .publisher
        .maintain(
            &PublishConfig::default(),
            &eager,
            100,
            &VacuumOptions::default(),
        )
        .await
        .unwrap();
    let snapshot = table.fresh().await;
    assert_eq!(snapshot.files().len(), 1);
    check_all("merged", &snapshot, &all, &NAMES, &key).await;
}

/// A text of about 300 bytes that does not compress to nothing.
fn level_text(noise: &mut u64) -> String {
    let mut next = || {
        *noise ^= *noise << 13;
        *noise ^= *noise >> 7;
        *noise ^= *noise << 17;
        *noise
    };
    let mut text = String::from(r#"{"e":"levelReport","s":"hall-12","b":["#);
    for level in 0..10 {
        let (value, size) = (9_000_000 + next() % 1000, next() % 100_000);
        let comma = if level == 0 { "" } else { "," };
        write!(text, r#"{comma}["{value}","0.{size:05}"]"#).unwrap();
    }
    text + "]}"
}

/// Rows with a key of its own each, one after the other in time.
fn recorded(rows: i64, names: &[&'static str]) -> Vec<Row<i64>> {
    let mut noise = 0x9e37_79b9_7f4a_7c15;
    (0..rows)
        .map(|row| {
            let name = names[usize::try_from(row).unwrap() % names.len()];
            (row * 100_000, name, 0, level_text(&mut noise))
        })
        .collect()
}

/// Rows outside the range are not decoded: their pages may even be damaged.
#[tokio::test]
async fn a_short_range_decodes_only_the_pages_it_needs() {
    const ROWS: i64 = 30_000;
    let all = recorded(ROWS, &["p"]);
    let mut table = Table::<i64>::new().await;
    let ends = (0, ROWS * 100_000);
    let mut written = table.write(1, &["p"], ends, &all, 8192).await;
    table.lay_out(&mut written, &single_group());
    let path = written.files[0].path.clone();
    table.publish(vec![written]).await;

    // The payload is the first column. Its last pages are damaged.
    let metadata = table.metadata(&path);
    assert_eq!(metadata.num_row_groups(), 1);
    let (start, length) = metadata.row_group(0).column(0).byte_range();
    let end = usize::try_from(start + length).unwrap();
    let mut bytes = std::fs::read(table.local_path(&path)).unwrap();
    bytes[end - usize::try_from(length / 10).unwrap()..end].fill(0xa5);
    table.install_bad_page(&path, &bytes);

    let snapshot = table.fresh().await;
    for row in [0, ROWS / 2] {
        let keys = (row * 100_000, (row + 99) * 100_000);
        check("damaged", &snapshot, &all, &["p"], keys, None).await;
    }
    let late = ScanRequest::new(
        range(ends.1 - 100_000, ends.1),
        Requirement::partitions(["p"]),
    );
    assert!(snapshot.scan(late).unwrap().next_batch().await.is_err());
}

/// Gives a column of a file statistics in the deprecated format.
fn with_deprecated_statistics(bytes: Vec<u8>, column: &str, min: &str, max: &str) -> Vec<u8> {
    let bytes = Bytes::from(bytes);
    let mut reader = ParquetMetaDataReader::new();
    reader.try_parse(&bytes).unwrap();
    let metadata = reader.finish().unwrap();
    let footer = bytes.len() - footer_size(&bytes);

    let mut groups = Vec::new();
    for group in metadata.row_groups() {
        let columns = group.columns().iter().map(|chunk| {
            if chunk.column_path().string() != column {
                return chunk.clone();
            }
            let text = |text: &str| Some(ByteArray::from(text));
            let old = Statistics::byte_array(text(min), text(max), None, Some(0), true);
            let builder = chunk.clone().into_builder().set_statistics(old);
            builder.build().unwrap()
        });
        let columns = columns.collect();
        let builder = group.clone().into_builder().set_column_metadata(columns);
        groups.push(builder.build().unwrap());
    }
    let metadata = metadata.into_builder().set_row_groups(groups).build();
    let mut changed = bytes[..footer].to_vec();
    ParquetMetaDataWriter::new(&mut changed, &metadata)
        .finish()
        .unwrap();
    changed
}

/// The size of the metadata at the end of a Parquet file, with its length and
/// the magic number.
fn footer_size(bytes: &[u8]) -> usize {
    let length = bytes[bytes.len() - 8..bytes.len() - 4].try_into().unwrap();
    u32::from_le_bytes(length) as usize + 8
}

/// A single group with statistics and without a page index.
fn chunk_statistics() -> WriterProperties {
    zstd()
        .set_statistics_enabled(EnabledStatistics::Chunk)
        .set_offset_index_disabled(true)
        .build()
}

/// Old writers compared texts by signed bytes, so that `aé` came before `aa`.
#[tokio::test]
async fn deprecated_statistics_of_partitions_leave_out_nothing() {
    let names = ["aa", "aé", "b"];
    let all = names.map(|name| (1, name, 0, format!("payload of {name}")));
    let mut table = Table::<i64>::new().await;
    let mut written = table.write(1, &names, (1, 1), &all, 1).await;
    let bytes = encode(&table.rows(&written), &chunk_statistics());
    let bytes = with_deprecated_statistics(bytes, LOGICAL_COLUMN, "aé", "b");
    table.replace(&mut written, bytes);
    table.publish(vec![written]).await;
    let snapshot = table.fresh().await;
    for wanted in [&names[..], &names[..1], &names[1..2], &names[2..]] {
        check("partitions", &snapshot, &all, wanted, (1, 1), None).await;
    }
}

#[tokio::test]
async fn deprecated_statistics_of_text_keys_leave_out_nothing() {
    let names = ["aa", "aé", "b"];
    let key = |text: &str| Name(text.into());
    let all = names.map(|name| (key(name), "p", 0, format!("payload of {name}")));
    let mut table = Table::<Name>::new().await;
    let ends = (key("aa"), key("b"));
    let mut written = table.write(1, &["p"], ends.clone(), &all, 1).await;
    let bytes = encode(&table.rows(&written), &chunk_statistics());
    let bytes = with_deprecated_statistics(bytes, "key", "aé", "b");
    table.replace(&mut written, bytes);
    table.publish(vec![written]).await;
    let snapshot = table.fresh().await;
    for name in names {
        let keys = (key(name), key(name));
        check("keys", &snapshot, &all, &["p"], keys, None).await;
    }
    check("keys", &snapshot, &all, &["p"], ends, None).await;
}

/// Pages between the selected rows are not decoded either, even when most of
/// the selected rows stand alone.
#[tokio::test]
async fn an_excluded_page_between_single_rows_is_not_decoded() {
    // By key: p and q in turns, then only q, then only p.
    let all: Vec<Row<i64>> = (0..4000)
        .map(|row| {
            let name = match row {
                0..2000 => NAMES[usize::from(row % 2 == 1)],
                2000..3000 => "q",
                _ => "p",
            };
            (row, name, 0, format!("payload {row}"))
        })
        .collect();
    let mut table = Table::<i64>::new().await;
    let mut written = table.write(1, &NAMES[..2], (0, 4000), &all, 4000).await;
    let rows = table.rows(&written);
    let order = sort_to_indices(rows.column(1), None, None).unwrap();
    let columns = rows.columns().iter();
    let columns = columns.map(|column| take(column, &order, None).unwrap());
    let rows = RecordBatch::try_new(rows.schema(), columns.collect()).unwrap();
    let properties = zstd()
        .set_dictionary_enabled(false)
        .set_data_page_row_count_limit(100)
        .set_write_batch_size(50)
        .build();
    let mut bytes = encode(&rows, &properties);
    table.replace(&mut written, bytes.clone());
    let path = written.files[0].path.clone();
    table.publish(vec![written]).await;

    let metadata = table.metadata(&path);
    assert_eq!(metadata.num_row_groups(), 1);
    let pages = metadata.offset_index().unwrap()[0][0].page_locations();
    let (page, next) = (&pages[25], &pages[26]);
    assert_eq!((page.first_row_index, next.first_row_index), (2500, 2600));
    let start = usize::try_from(page.offset).unwrap();
    let length = usize::try_from(page.compressed_page_size).unwrap();
    bytes[start..start + length].fill(0xa5);
    table.install_bad_page(&path, &bytes);

    let snapshot = table.fresh().await;
    check("damaged", &snapshot, &all, &["p"], (0, 4000), None).await;
    let damaged = ScanRequest::new(range(0, 4000), Requirement::partitions(["q"]));
    assert!(snapshot.scan(damaged).unwrap().collect().await.is_err());
}

/// How long scans of files with many live messages take. `places` are the
/// first and the last wanted row, each scanned `repeat` times, for all
/// partitions or `only_first`.
async fn measure(
    layouts: &[(&str, Option<WriterProperties>)],
    places: &[(&str, i64, i64)],
    only_first: bool,
    repeat: usize,
) {
    for names in [&NAMES[..1], &NAMES[..]] {
        let all = recorded(RECORDED_ROWS, names);
        for (layout, properties) in layouts {
            let mut table = Table::<i64>::new().await;
            let ends = (0, RECORDED_ROWS * 100_000);
            let mut written = table.write(1, names, ends, &all, 64).await;
            if let Some(properties) = properties {
                table.lay_out(&mut written, properties);
            }
            let (path, size) = (written.files[0].path.clone(), written.files[0].size_bytes);
            table.publish(vec![written]).await;
            let groups = table.metadata(&path).num_row_groups();
            println!(
                "{} partitions, {layout}: {groups} groups, {size} bytes",
                names.len()
            );
            let snapshot = table.fresh().await;
            let names = if only_first { &names[..1] } else { names };
            for (place, first, last) in places {
                let wanted = all
                    .iter()
                    .filter(|row| (first * 100_000..=last * 100_000).contains(&row.0))
                    .filter(|row| names.contains(&row.1))
                    .count();
                let mut times = Vec::new();
                for _ in 0..repeat {
                    let keys = range(first * 100_000, last * 100_000);
                    let names = names.iter().copied();
                    let request = ScanRequest::new(keys, Requirement::partitions(names));
                    let began = Instant::now();
                    let rows = snapshot.scan(request).unwrap().collect().await.unwrap();
                    times.push(began.elapsed());
                    assert_eq!(rows.num_rows(), wanted);
                }
                times.sort();
                let (least, median) = (times[0], times[repeat / 2]);
                println!("    {place}: median {median:?}, least {least:?}");
            }
        }
    }
}

const RECORDED_ROWS: i64 = 250_000;

/// Run it in release mode:
/// `cargo test --release -p perper-delta scanning::measure -- --ignored --nocapture --test-threads=1`
#[tokio::test]
#[ignore = "a measurement, not a check"]
async fn measure_scans_of_100_rows() {
    let groups = |rows| zstd().set_max_row_group_row_count(Some(rows)).build();
    let bare = zstd()
        .set_statistics_enabled(EnabledStatistics::None)
        .set_offset_index_disabled(true)
        .build();
    let layouts = [
        ("one row group", Some(single_group())),
        ("one row group, no index", Some(bare)),
        ("groups of 8192", Some(groups(8192))),
        ("groups of 16384", Some(groups(16_384))),
        ("as written now", None),
    ];
    let places = [
        ("early", 1000),
        ("middle", RECORDED_ROWS / 2),
        ("late", RECORDED_ROWS - 1000),
    ];
    let places = places.map(|(place, first)| (place, first, first + 99));
    measure(&layouts, &places, false, 11).await;
}

#[tokio::test]
#[ignore = "a measurement, not a check"]
async fn measure_scans_of_everything() {
    let layouts = [
        ("one row group", Some(single_group())),
        (
            "groups of 8192",
            Some(zstd().set_max_row_group_row_count(Some(8192)).build()),
        ),
    ];
    let places = [
        ("whole", 0, RECORDED_ROWS),
        ("all but one", 1, RECORDED_ROWS),
    ];
    measure(&layouts, &places, false, 15).await;
    println!("only one of the partitions, whose rows take turns:");
    measure(&layouts, &places, true, 15).await;
}
