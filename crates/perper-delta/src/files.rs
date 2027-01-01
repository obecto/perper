//! Parquet files of a table: names, statistics, writing and reading.

use std::fs::File;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arrow::array::{Array as _, AsArray as _, RecordBatch, StringArray};
use arrow::datatypes::SchemaRef;
use deltalake::kernel::Add;
use parquet::arrow::ArrowWriter;
use parquet::arrow::arrow_reader::{
    ArrowReaderOptions, ParquetRecordBatchReader, ParquetRecordBatchReaderBuilder,
};
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::metadata::PageIndexPolicy;
use parquet::file::properties::{EnabledStatistics, WriterProperties, WriterPropertiesBuilder};
use perper_core::identity::Digest;
use perper_core::interval::Interval;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::codec::{DurableKey, optional_digest_hex};
use crate::error::{Error, Result};
use crate::schema::{
    DatasetSchema, KIND_DATA, KIND_SERVICE, LOGICAL_COLUMN, logical_column, partition_values,
    service_file_schema,
};
use crate::service::{Attempt, ServiceRecord};

/// An uploaded data file and what its log entry says about it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(bound(serialize = "K: DurableKey", deserialize = "K: DurableKey"))]
pub struct DataFile<K> {
    /// The path inside the table directory.
    pub path: String,
    /// The physical partition.
    pub physical: Option<String>,
    /// The exact size.
    pub size_bytes: u64,
    /// The SHA-256 of the file. Absent only for legacy log entries.
    #[serde(
        default,
        with = "optional_digest_hex",
        skip_serializing_if = "Option::is_none"
    )]
    pub sha256: Option<Digest>,
    /// The number of rows.
    pub rows: u64,
    /// The smallest key.
    pub min_key: K,
    /// The greatest key.
    pub max_key: K,
    /// The smallest logical partition.
    pub min_partition: String,
    /// The greatest logical partition.
    pub max_partition: String,
}

/// Who wrote a file, which is the first part of its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    /// A writer or the coordinator during publication.
    Publish,
    /// `OPTIMIZE`. Such files do not trigger another cycle by themselves.
    Optimize,
}

pub(crate) const SHA256_TAG: &str = "perper.sha256";

const PUBLISHED: &str = "part";
const OPTIMIZED: &str = "opt";
const SERVICE: &str = "service";
const DATA: &str = "data";
/// The rows without a physical partition.
const ALL: &str = "all";

fn file_path(directory: &str, origin: Origin, attempt: Attempt, unique: Uuid) -> String {
    let origin = match origin {
        Origin::Publish => PUBLISHED,
        Origin::Optimize => OPTIMIZED,
    };
    format!("{directory}/{origin}-{attempt}-{}.parquet", unique.simple())
}

/// A new unique name. The attempt in it lets `VACUUM` decide whether an
/// unpublished file can still be published by somebody.
fn new_path(directory: &str, origin: Origin, attempt: Attempt) -> String {
    file_path(directory, origin, attempt, Uuid::new_v4())
}

pub(crate) fn new_service_path(origin: Origin, attempt: Attempt) -> String {
    new_path(SERVICE, origin, attempt)
}

/// How much of the hash of a physical partition names its directory.
const PHYSICAL_BYTES: usize = 8;

/// Physical partitions are named freely, so their directory is a hash.
fn new_data_path(physical: Option<&str>, origin: Origin, attempt: Attempt) -> String {
    let directory = physical.map_or_else(
        || ALL.to_owned(),
        |name| {
            Sha256::digest(name)
                .iter()
                .take(PHYSICAL_BYTES)
                .map(|byte| format!("{byte:02x}"))
                .collect()
        },
    );
    new_path(&format!("{DATA}/{directory}"), origin, attempt)
}

/// Whether [`new_service_path`] or [`new_data_path`] can choose this directory.
fn is_own_directory(directory: &str) -> bool {
    match directory.split_once('/') {
        None => directory == SERVICE,
        Some((DATA, ALL)) => true,
        Some((DATA, hash)) => {
            hash.len() == 2 * PHYSICAL_BYTES
                && hash
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        }
        Some(_) => false,
    }
}

/// The origin and the attempt in the path of a file of this library, inside its
/// table. Any other path is somebody else's, also one that only looks similar.
///
/// Earlier releases chose the same directories and named no writer. They do not
/// know the names with one, so they delete no such file that is not published.
pub(crate) fn parse_path(path: &str) -> Option<(Origin, Attempt)> {
    let (directory, name) = path.rsplit_once('/')?;
    if !is_own_directory(directory) {
        return None;
    }
    let mut parts = name.strip_suffix(".parquet")?.split('-');
    let origin = match parts.next()? {
        PUBLISHED => Origin::Publish,
        OPTIMIZED => Origin::Optimize,
        _ => return None,
    };
    let mut next = parts.next()?;
    let mut writer = None;
    if let Some(id) = next.strip_prefix('w') {
        writer = Some(id.parse().ok()?);
        next = parts.next()?;
    }
    let generation = next.strip_prefix('g')?.parse().ok()?;
    let attempt = parts.next()?.strip_prefix('a')?.parse().ok()?;
    let unique = Uuid::try_parse(parts.next()?).ok()?;
    let attempt = Attempt {
        generation,
        attempt,
        writer,
    };
    // Numbers and identifiers can be read from more spellings than are written.
    (file_path(directory, origin, attempt, unique) == path).then_some((origin, attempt))
}

impl<K: DurableKey> DataFile<K> {
    /// The log entry. The statistics let every Delta reader skip files.
    pub(crate) fn to_add(
        &self,
        schema: &DatasetSchema,
        now: i64,
        data_change: bool,
    ) -> Result<Add> {
        let stats = json!({
            "numRecords": self.rows,
            "minValues": { schema.key_column(): self.min_key, LOGICAL_COLUMN: self.min_partition },
            "maxValues": { schema.key_column(): self.max_key, LOGICAL_COLUMN: self.max_partition },
            "nullCount": { schema.key_column(): 0, LOGICAL_COLUMN: 0 },
        });
        let values = partition_values(KIND_DATA, self.physical.as_deref());
        let digest = self
            .sha256
            .ok_or_else(|| Error::InvalidInput(format!("{} has no SHA-256", self.path)))?;
        new_add(
            &self.path,
            self.size_bytes,
            digest,
            values,
            stats,
            now,
            data_change,
        )
    }

    /// Reads back what [`DataFile::to_add`] recorded.
    pub(crate) fn from_log(
        path: String,
        physical: Option<String>,
        size_bytes: u64,
        sha256: Option<Digest>,
        stats: Option<&str>,
        schema: &DatasetSchema,
    ) -> Result<Self> {
        let stats: Value = match stats {
            Some(stats) => serde_json::from_str(stats)?,
            None => return Err(Error::corrupt(path, "a data file without statistics")),
        };
        let absent = |what| Error::corrupt(&path, format!("the statistics have no {what}"));
        let key = |side: &str| {
            K::deserialize(&stats[side][schema.key_column()]).map_err(|_| absent("key range"))
        };
        let partition = |side: &str| {
            stats[side][LOGICAL_COLUMN]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| absent("partition range"))
        };
        Ok(Self {
            rows: stats["numRecords"]
                .as_u64()
                .ok_or_else(|| absent("row count"))?,
            min_key: key("minValues")?,
            max_key: key("maxValues")?,
            min_partition: partition("minValues")?,
            max_partition: partition("maxValues")?,
            physical,
            size_bytes,
            sha256,
            path,
        })
    }

    /// Extends the statistics to further rows.
    pub(crate) fn widen(&mut self, keys: Vec<K>, partitions: &StringArray) {
        for key in keys {
            if key < self.min_key {
                self.min_key = key;
            } else if key > self.max_key {
                self.max_key = key;
            }
        }
        for partition in partitions.iter().flatten() {
            if *partition < *self.min_partition {
                partition.clone_into(&mut self.min_partition);
            } else if *partition > *self.max_partition {
                partition.clone_into(&mut self.max_partition);
            }
        }
    }

    /// Whether the statistics allow rows of `partition`.
    pub(crate) fn may_hold(&self, partition: &str) -> bool {
        *self.min_partition <= *partition && *partition <= *self.max_partition
    }

    /// Whether the statistics allow rows of `partition` with keys in `interval`.
    pub(crate) fn may_hold_keys(&self, partition: &str, interval: &Interval<K>) -> bool {
        let keys = Interval::closed(self.min_key.clone(), self.max_key.clone());
        keys.is_ok_and(|keys| keys.intersects(interval)) && self.may_hold(partition)
    }
}

fn new_add(
    path: &str,
    size: u64,
    digest: Digest,
    partition_values: std::collections::HashMap<String, Option<String>>,
    stats: Value,
    now: i64,
    data_change: bool,
) -> Result<Add> {
    Ok(Add {
        path: path.to_owned(),
        partition_values,
        size: i64::try_from(size)
            .map_err(|_| Error::InvalidInput(format!("{path} has {size} bytes")))?,
        modification_time: now,
        data_change,
        stats: Some(stats.to_string()),
        tags: Some([(SHA256_TAG.to_owned(), Some(digest.to_string()))].into()),
        deletion_vector: None,
        base_row_id: None,
        default_row_commit_version: None,
        clustering_provider: None,
    })
}

/// The most rows of one row group in a data file. A reader of a few rows skips
/// the other groups by their statistics alone.
const ROW_GROUP_ROWS: usize = 8_192;

fn properties() -> Result<WriterPropertiesBuilder> {
    let compression = Compression::ZSTD(ZstdLevel::try_new(1)?);
    Ok(WriterProperties::builder().set_compression(compression))
}

fn data_properties() -> Result<WriterProperties> {
    Ok(properties()?
        .set_max_row_group_row_count(Some(ROW_GROUP_ROWS))
        .set_statistics_enabled(EnabledStatistics::Page)
        .build())
}

/// A finished data file that is still on the local disk.
#[derive(Debug)]
pub(crate) struct LocalFile<K> {
    pub local: NamedTempFile,
    pub sha256: Digest,
    pub file: DataFile<K>,
    /// The last [`FileWriter::estimated_bytes`].
    pub estimated_bytes: u64,
    /// Grows with every file that this process opens for writing.
    pub creation_seq: u64,
}

impl<K> LocalFile<K> {
    pub(crate) fn reopen(&self) -> Result<File> {
        self.local.reopen().map_err(Error::local(self.local.path()))
    }
}

/// Orders files by key and then by logical partition, whichever of them was
/// full first. Files that agree in both follow in the order of their creation.
pub(crate) fn sort_for_upload<K: Ord>(files: &mut [LocalFile<K>]) {
    fn order<K>(local: &LocalFile<K>) -> (&K, &str, u64) {
        let file = &local.file;
        (&file.min_key, &file.min_partition, local.creation_seq)
    }
    files.sort_by(|a, b| order(a).cmp(&order(b)));
}

/// A local file that is hashed while it is written.
#[derive(Debug)]
struct HashedFile {
    file: File,
    hasher: Sha256,
}

impl Write for HashedFile {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.file.write(bytes)?;
        self.hasher.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// One open data file on the local disk.
#[derive(Debug)]
pub(crate) struct FileWriter<K> {
    schema: DatasetSchema,
    local: NamedTempFile,
    writer: ArrowWriter<HashedFile>,
    file: Option<DataFile<K>>,
    physical: Option<String>,
    creation_seq: u64,
}

impl<K: DurableKey> FileWriter<K> {
    pub(crate) fn create(schema: &DatasetSchema, physical: Option<&str>) -> Result<Self> {
        static CREATED: AtomicU64 = AtomicU64::new(0);
        let local = new_local_file()?;
        let output = HashedFile {
            file: local.reopen().map_err(Error::local(local.path()))?,
            hasher: Sha256::new(),
        };
        let writer =
            ArrowWriter::try_new(output, schema.data_file_schema(), Some(data_properties()?))?;
        Ok(Self {
            schema: schema.clone(),
            local,
            writer,
            file: None,
            physical: physical.map(str::to_owned),
            creation_seq: CREATED.fetch_add(1, Ordering::Relaxed),
        })
    }

    /// Appends rows of the data file schema.
    ///
    /// The rows of one logical partition must arrive in the order of keys and
    /// positions, over the whole life of the file. Reading relies on it.
    pub(crate) fn write(&mut self, batch: &RecordBatch) -> Result<()> {
        if batch.num_rows() == 0 {
            return Ok(());
        }
        self.writer.write(batch)?;
        let keys = K::from_array(batch.column(self.schema.key_index()))?;
        let partitions = logical_column(batch)?;
        let file = self.file.get_or_insert_with(|| DataFile {
            path: String::new(),
            physical: self.physical.clone(),
            size_bytes: 0,
            sha256: None,
            rows: 0,
            min_key: keys[0].clone(),
            max_key: keys[0].clone(),
            min_partition: partitions.value(0).to_owned(),
            max_partition: partitions.value(0).to_owned(),
        });
        file.rows += batch.num_rows() as u64;
        file.widen(keys, partitions);
        Ok(())
    }

    /// The current size estimate: written bytes and the expected encoded size
    /// of the row group in progress (spec §5.1). Always computed afresh.
    pub(crate) fn estimated_bytes(&self) -> u64 {
        (self.writer.bytes_written() + self.writer.in_progress_size()) as u64
    }

    /// The memory the open row group holds.
    pub(crate) fn memory_bytes(&self) -> usize {
        self.writer.memory_size()
    }

    /// Whether [`FileWriter::flush`] would free memory.
    pub(crate) fn has_open_rows(&self) -> bool {
        self.writer.in_progress_rows() > 0
    }

    /// Writes the open row group to the local file. The file stays open.
    pub(crate) fn flush(&mut self) -> Result<()> {
        Ok(self.writer.flush()?)
    }

    /// Closes the file. `None` when it never got a row.
    pub(crate) fn finish(self, origin: Origin, attempt: Attempt) -> Result<Option<LocalFile<K>>> {
        let estimated_bytes = self.estimated_bytes();
        let Some(mut file) = self.file else {
            return Ok(None);
        };
        let sha256 = Digest::from_bytes(self.writer.into_inner()?.hasher.finalize().into());
        let metadata = self.local.as_file().metadata();
        file.size_bytes = metadata.map_err(Error::local(self.local.path()))?.len();
        file.sha256 = Some(sha256);
        file.path = new_data_path(file.physical.as_deref(), origin, attempt);
        Ok(Some(LocalFile {
            local: self.local,
            sha256,
            file,
            estimated_bytes,
            creation_seq: self.creation_seq,
        }))
    }
}

pub(crate) fn new_local_file() -> Result<NamedTempFile> {
    tempfile::Builder::new()
        .prefix("perper-")
        .tempfile()
        .map_err(Error::local(std::env::temp_dir()))
}

/// Opens a data file to read all of it.
pub(crate) fn open_data(
    file: File,
    path: &str,
    schema: &DatasetSchema,
) -> Result<ParquetRecordBatchReader> {
    let builder = data_reader(file, path, schema, PageIndexPolicy::Skip)?;
    builder.build().map_err(|error| Error::corrupt(path, error))
}

/// Opens a data file and checks that it has the columns of the dataset.
pub(crate) fn data_reader(
    file: File,
    path: &str,
    schema: &DatasetSchema,
    page_index: PageIndexPolicy,
) -> Result<ParquetRecordBatchReaderBuilder<File>> {
    let options = ArrowReaderOptions::new().with_page_index_policy(page_index);
    let builder = ParquetRecordBatchReaderBuilder::try_new_with_options(file, options)
        .map_err(|error| Error::corrupt(path, error))?;
    if builder.schema().fields() != schema.data_file_schema().fields() {
        return Err(Error::corrupt(path, "the columns differ from the dataset"));
    }
    Ok(builder.with_batch_size(8192))
}

/// Reads all rows of a data file.
pub(crate) fn read_data(file: File, path: &str, schema: &DatasetSchema) -> Result<RecordBatch> {
    let batches = open_data(file, path, schema)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| Error::corrupt(path, error))?;
    concat(&schema.data_file_schema(), &batches)
}

pub(crate) fn concat(schema: &SchemaRef, batches: &[RecordBatch]) -> Result<RecordBatch> {
    Ok(arrow::compute::concat_batches(schema, batches)?)
}

/// Service records as JSON lines.
pub(crate) fn service_lines<K: DurableKey>(records: &[ServiceRecord<K>]) -> Result<Vec<String>> {
    let lines = records.iter().map(serde_json::to_string);
    Ok(lines.collect::<Result<_, _>>()?)
}

/// Encodes JSON lines as a small Parquet file.
pub(crate) fn encode_service_lines<'a>(lines: impl Iterator<Item = &'a str>) -> Result<Vec<u8>> {
    let schema = service_file_schema();
    let lines = StringArray::from_iter_values(lines);
    let batch = RecordBatch::try_new(Arc::clone(&schema), vec![Arc::new(lines)])?;
    let mut writer = ArrowWriter::try_new(Vec::new(), schema, Some(properties()?.build()))?;
    writer.write(&batch)?;
    Ok(writer.into_inner()?)
}

/// The log entry and content digest of a service file.
pub(crate) fn service_add(
    path: &str,
    bytes: &[u8],
    records: usize,
    now: i64,
    data_change: bool,
) -> Result<(Add, Digest)> {
    let values = partition_values(KIND_SERVICE, None);
    let stats = json!({ "numRecords": records });
    let digest = Digest::from_bytes(Sha256::digest(bytes).into());
    let add = new_add(
        path,
        bytes.len() as u64,
        digest,
        values,
        stats,
        now,
        data_change,
    )?;
    Ok((add, digest))
}

/// The JSON lines of a service file.
pub(crate) fn read_service(file: File, path: &str) -> Result<Vec<String>> {
    let reader = ParquetRecordBatchReaderBuilder::try_new(file)?.build()?;
    let mut lines = Vec::new();
    for batch in reader {
        let batch = batch?;
        let column = batch
            .columns()
            .first()
            .and_then(|column| column.as_string_opt::<i32>())
            .filter(|column| column.null_count() == 0)
            .ok_or_else(|| Error::corrupt(path, "not a service file"))?;
        lines.extend(column.iter().flatten().map(str::to_owned));
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_carry_origin_and_attempt() {
        let id = "0123456789abcdef0123456789abcdef";
        for (writer, start) in [
            (None, "part-g7-a12-".to_owned()),
            (Some(id.parse().unwrap()), format!("part-w{id}-g7-a12-")),
        ] {
            let attempt = Attempt {
                generation: 7,
                attempt: 12,
                writer,
            };
            let path = new_data_path(Some("2026-12-22"), Origin::Publish, attempt);
            assert!(path.rsplit('/').next().unwrap().starts_with(&start));
            assert_eq!(parse_path(&path), Some((Origin::Publish, attempt)));
            let path = new_service_path(Origin::Optimize, attempt);
            assert_eq!(parse_path(&path), Some((Origin::Optimize, attempt)));
        }
        let name = "part-g1-a1-0123456789abcdef0123456789abcdef.parquet";
        for directory in ["service", "data/all", "data/0123456789abcdef"] {
            assert!(parse_path(&format!("{directory}/{name}")).is_some());
        }
        for foreign in [
            "raw.parquet".to_owned(),
            "data/all/part-1.parquet".to_owned(),
            "data/all/part-g1-a1-x.parquet".to_owned(),
            format!("data/all/part-w1-g1-a1-{id}.parquet"),
            format!("data/all/part-w{id}-g+1-a01-{id}.parquet"),
            format!("data/all/part-g1-a1-{}.parquet", id.to_uppercase()),
            format!("data/all/part-g1-a1-{id}-1.parquet"),
            name.to_owned(),
            format!("archive/{name}"),
            format!("data/{name}"),
            format!("data/x/{name}"),
            format!("data/0123456789ABCDEF/{name}"),
            format!("old/data/all/{name}"),
            format!("service/old/{name}"),
        ] {
            assert_eq!(parse_path(&foreign), None, "{foreign}");
        }
    }
}
