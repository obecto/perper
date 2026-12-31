//! Reading published history without a producer (spec §5.4).

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::fs::File;
use std::marker::PhantomData;
use std::sync::Arc;

use arrow::array::RecordBatch;
use arrow::compute::interleave_record_batch;
use arrow::ipc::reader::StreamReader;
use arrow::ipc::writer::StreamWriter;
use parquet::arrow::arrow_reader::ParquetRecordBatchReader;
use perper_core::identity::{LogicalPartitionId, LogicalStreamId, ReaderPosition};
use perper_core::interval::{ClosedRange, Interval};
use tempfile::TempPath;

use crate::cache::Unrecorded;
use crate::catalog::DatasetDescriptor;
use crate::codec::DurableKey;
use crate::error::{Error, Result};
use crate::files::{DataFile, concat, new_local_file};
use crate::filter::Filter;
use crate::lease::EditionLease;
use crate::rows::{row_index, take_rows};
use crate::schema::{DatasetSchema, logical_column, seq_column};
use crate::storage::Storage;
use crate::table::{Requirement, Snapshot, parse_range};

/// The published history of one stream, opened by its identity.
///
/// Opening reads nothing, and no operation here consults the catalog.
#[derive(Clone, Debug)]
pub struct History<K> {
    storage: Storage,
    stream: LogicalStreamId,
    table_id: Option<String>,
    pins: bool,
    key: PhantomData<fn() -> K>,
}

impl<K: DurableKey> History<K> {
    /// The versions that readers of any process hold now, one entry for each.
    /// Only for observation: the ages are judged by the clock of this machine.
    pub async fn active_pins(&self) -> Result<Vec<u64>> {
        self.storage.active_pins(&self.stream).await
    }

    /// Protects a version for a published edition, in every process and until
    /// it is released or its time is over. Repeating it changes nothing, other
    /// terms for the same edition are refused.
    ///
    /// Fails with [`Error::VersionUnavailable`] when the version has nothing
    /// published or a file of it is gone or about to go, and with
    /// [`Error::InvalidInput`] when its time is already over by the clock of
    /// the store. Then nothing is protected.
    /// After [`Error::LeaseLost`] or an error of the store the outcome is not
    /// known, and repeating the call settles it. An edition that is listed then
    /// does protect its version. A failed call may leave an object that keeps the
    /// files from being cleaned up for the lifetime of a lease.
    ///
    /// Of calls with different terms at the same time at most one succeeds, and
    /// all of them may be refused. A call that was interrupted keeps other terms
    /// away for about as long as a lease lives.
    ///
    /// It writes only below `leases/<stream>/editions/`.
    pub async fn protect_edition(&self, edition: &EditionLease) -> Result<()> {
        let version = Some(edition.table_version);
        // What protects for long is judged by the store alone.
        let snapshot = Snapshot::load(&self.storage, &self.stream, version, None).await?;
        let snapshot = self.check_table(snapshot)?;
        let snapshot = snapshot.ok_or(Error::Uninitialized(self.stream))?;
        if snapshot.descriptor().is_none() {
            return Err(Error::VersionUnavailable {
                stream: self.stream,
                version: edition.table_version,
                reason: "it has nothing published".into(),
            });
        }
        self.storage
            .protect_edition(&self.stream, snapshot.raw(), edition)
            .await
    }

    /// Ends the protection by an edition, and stops calls that are about to
    /// protect it. Returns whether the edition existed.
    pub async fn release_edition(&self, edition_id: &str) -> Result<bool> {
        self.storage.release_edition(&self.stream, edition_id).await
    }

    /// The editions that were protected and not released, by name, also those
    /// whose time is over.
    pub async fn editions(&self) -> Result<Vec<EditionLease>> {
        self.storage.editions(&self.stream).await
    }

    /// The history of a stream whose identity is known.
    pub fn new(storage: &Storage, stream: LogicalStreamId) -> Self {
        Self {
            storage: storage.clone(),
            stream,
            table_id: None,
            pins: true,
            key: PhantomData,
        }
    }

    /// Reads without protection against `VACUUM`, for credentials that may not
    /// write leases. A read that takes longer than the retention of the table
    /// can end with [`Error::VersionUnavailable`], never with wrong rows.
    pub fn without_pins(self) -> Self {
        Self {
            pins: false,
            ..self
        }
    }

    /// The history a catalog entry points to. An entry that is older than the
    /// table at its address does not open it.
    pub fn from_descriptor(storage: &Storage, descriptor: &DatasetDescriptor) -> Self {
        Self {
            table_id: Some(descriptor.table_id.clone()),
            ..Self::new(storage, descriptor.stream)
        }
    }

    /// The latest or the given version. `None` when nothing was published
    /// yet; an explicit version that does not exist is an error.
    ///
    /// The version stays readable while the snapshot or a scan of it exists,
    /// also when another process runs `VACUUM`. When a `VACUUM` was faster than
    /// the protection, this is an [`Error::VersionUnavailable`], and the latest
    /// version can be asked for again.
    ///
    /// A storage that remembers what was loaded, see [`crate::loaded`], reads
    /// the log of a fixed version once. Without pins it then also asks the store
    /// each time whether it still has the files of the version, and a missing
    /// one is an [`Error::VersionUnavailable`]. For the latest version the store
    /// is always asked.
    pub async fn snapshot(&self, version: Option<u64>) -> Result<Option<Snapshot<K>>> {
        self.load(version, self.pins).await
    }

    /// The latest version, for a reader that polls. `previous` is the snapshot
    /// from the last time. Of the log, only what is newer is read, and the first
    /// entry, which tells whether it still is the same table. `None` when
    /// nothing was published yet.
    ///
    /// The result is the same as that of [`History::snapshot`] for the latest
    /// version, with the same protection against `VACUUM`. While there is no
    /// newer version, `previous` itself is returned and keeps its protection,
    /// so no lease is written unless the old one is gone. The snapshots are independent: `previous` stays
    /// readable until it is dropped.
    ///
    /// The version is loaded from the last checkpoint on when `previous` is
    /// absent, comes from a storage that was opened separately, or is of a table
    /// that was recreated since.
    /// A snapshot of another stream is an [`Error::IdentityMismatch`].
    pub async fn refresh(&self, previous: Option<&Snapshot<K>>) -> Result<Option<Snapshot<K>>> {
        let Some(previous) = previous else {
            return self.snapshot(None).await;
        };
        if *previous.stream() != self.stream {
            return Err(Error::IdentityMismatch {
                stream: self.stream,
                reason: format!("the previous snapshot is of {}", previous.stream()),
            });
        }
        let latest = previous.refresh(&self.storage, self.pins).await?;
        self.check_table(latest)
    }

    async fn load(&self, version: Option<u64>, pinned: bool) -> Result<Option<Snapshot<K>>> {
        let snapshot = if pinned {
            Snapshot::load_pinned(&self.storage, &self.stream, version).await?
        } else {
            Snapshot::load_unpinned(&self.storage, &self.stream, version).await?
        };
        self.check_table(snapshot)
    }

    /// Refuses another table than the one that the descriptor names.
    fn check_table(&self, snapshot: Option<Snapshot<K>>) -> Result<Option<Snapshot<K>>> {
        if let (Some(expected), Some(snapshot)) = (&self.table_id, &snapshot)
            && expected != snapshot.table_id()
        {
            return Err(Error::IdentityMismatch {
                stream: self.stream,
                reason: format!(
                    "the descriptor names table {expected}, the address holds table {}",
                    snapshot.table_id()
                ),
            });
        }
        Ok(snapshot)
    }

    /// The missing intervals of `query` in the latest or the given version.
    /// Without a table the whole query is missing.
    pub async fn find_gaps(
        &self,
        query: &ClosedRange<K>,
        requirement: &Requirement,
        version: Option<u64>,
    ) -> Result<Vec<Interval<K>>> {
        let whole = parse_range(query)?;
        // Coverage is complete in memory once loaded, so nothing is pinned.
        match self.load(version, false).await? {
            Some(snapshot) => snapshot.find_gaps(query, requirement),
            None => Ok(vec![whole]),
        }
    }

    /// Starts reading a range that is completely published.
    pub async fn scan(&self, request: ScanRequest<K>, version: Option<u64>) -> Result<Scan<K>> {
        match self.snapshot(version).await? {
            Some(snapshot) => snapshot.scan(request),
            None => Err(Error::Uninitialized(self.stream)),
        }
    }
}

/// What to read.
#[derive(Clone, Debug)]
pub struct ScanRequest<K> {
    /// The keys, both ends included.
    pub range: ClosedRange<K>,
    /// The partitions, all of which have to be covered.
    pub requirement: Requirement,
    /// Continue after this record of an earlier scan with the same request.
    pub resume_after: Option<ReaderPosition<K>>,
    /// The maximal number of rows in one batch.
    pub batch_rows: usize,
    /// Whether files without a recorded SHA-256 may come from a local copy,
    /// if its bytes are the ones that this process downloaded for such a
    /// request before. For readers. Whoever checks what is stored, or decides
    /// from it what to write, leaves it off and gets a fresh download.
    pub reuse_downloads: bool,
}

impl<K> ScanRequest<K> {
    /// All records of the range in the given partitions.
    pub fn new(range: ClosedRange<K>, requirement: Requirement) -> Self {
        Self {
            range,
            requirement,
            resume_after: None,
            batch_rows: 8192,
            reuse_downloads: false,
        }
    }
}

/// Rows in the order of key, partition and position within the key.
#[derive(Clone, Debug)]
pub struct ScanBatch<K> {
    /// The declared columns.
    pub rows: RecordBatch,
    /// The logical partition of every row.
    pub partitions: Vec<LogicalPartitionId>,
    /// Which record of its equal-key group every row is.
    pub positions: Vec<u64>,
    /// Where to continue after this batch.
    pub last: ReaderPosition<K>,
}

impl<K: DurableKey> Snapshot<K> {
    /// Reads a range of this version. A gap in it is an error with its bounds.
    pub fn scan(&self, request: ScanRequest<K>) -> Result<Scan<K>> {
        let range = parse_range(&request.range)?;
        if let Some(gap) = self
            .find_gaps(&request.range, &request.requirement)?
            .first()
        {
            return Err(Error::Uncovered {
                first_gap: gap.to_string(),
            });
        }
        if request.batch_rows == 0 {
            return Err(Error::InvalidInput("batch_rows is zero".into()));
        }
        let mut partitions: Vec<String> = request
            .requirement
            .partitions
            .into_iter()
            .map(|partition| partition.0)
            .collect();
        partitions.sort();
        partitions.dedup();
        let mut scan =
            self.scan_published(partitions, range, request.resume_after, request.batch_rows);
        if request.reuse_downloads {
            scan.unrecorded = Unrecorded::ReuseOwn;
        }
        Ok(scan)
    }

    /// Reads the published rows of an interval, covered or not.
    pub(crate) fn scan_published(
        &self,
        partitions: Vec<String>,
        range: Interval<K>,
        resume_after: Option<ReaderPosition<K>>,
        batch_rows: usize,
    ) -> Scan<K> {
        let filter = Filter {
            schema: self.schema().clone(),
            partitions,
            range,
            resume_after: resume_after
                .map(|position| (position.key, position.partition.0, position.seq_in_key)),
        };
        let last_key = filter.range.upper().key();
        let files = self.files_between(&filter.partitions, filter.first_key(), last_key);
        self.scan_files(files, filter, batch_rows)
    }

    /// Reads the rows of an interval from files that are not published yet, in
    /// the same order and with the same checks. The partitions are sorted and
    /// distinct.
    pub(crate) fn scan_uploaded<'a>(
        &self,
        files: impl IntoIterator<Item = &'a DataFile<K>>,
        partitions: Vec<String>,
        range: Interval<K>,
    ) -> Scan<K> {
        let filter = Filter {
            schema: self.schema().clone(),
            partitions,
            range,
            resume_after: None,
        };
        self.scan_files(files, filter, 8192)
    }

    fn scan_files<'a>(
        &self,
        files: impl IntoIterator<Item = &'a DataFile<K>>,
        filter: Filter<K>,
        batch_rows: usize,
    ) -> Scan<K> {
        let mut files: Vec<DataFile<K>> = files
            .into_iter()
            .filter(|file| filter.may_match(file))
            .cloned()
            .collect();
        files.sort_by(|a, b| a.min_key.cmp(&b.min_key));
        Scan {
            snapshot: self.clone(),
            filter: Arc::new(filter),
            files: files.into(),
            merge: Some(Merge::default()),
            batch_rows,
            unrecorded: Unrecorded::Download,
        }
    }
}

/// Leave room for the output and for temporary handles during downloads.
const FAN_IN: usize = 32;

/// An ongoing read of one version.
///
/// Files are opened when their first key is reached, so disjoint files are
/// read one after another.
#[derive(Debug)]
pub struct Scan<K> {
    snapshot: Snapshot<K>,
    filter: Arc<Filter<K>>,
    /// The files that are not open yet, by their smallest key.
    files: VecDeque<DataFile<K>>,
    /// Absent while a batch is being produced and after a failure.
    merge: Option<Merge<K>>,
    batch_rows: usize,
    unrecorded: Unrecorded,
}

impl<K: DurableKey> Scan<K> {
    /// The version that is read.
    pub fn version(&self) -> u64 {
        self.snapshot.version()
    }

    /// The next rows, or `None` at the end of the range.
    pub async fn next_batch(&mut self) -> Result<Option<ScanBatch<K>>> {
        match self.next_positioned().await? {
            Some(batch) => self.to_batch(batch).map(Some),
            None => Ok(None),
        }
    }

    /// The next rows with their position columns.
    pub(crate) async fn next_positioned(&mut self) -> Result<Option<RecordBatch>> {
        let mut merge = self.merge.take().ok_or_else(|| {
            Error::InvalidInput("the scan failed or was cancelled, resume from a position".into())
        })?;
        let batch = loop {
            while let Some(file) = self
                .files
                .pop_front_if(|file| merge.next_key().is_none_or(|key| file.min_key <= *key))
            {
                if merge.heads.len() == FAN_IN {
                    merge = tokio::task::spawn_blocking(move || merge.compact()).await??;
                }
                self.open_into(&mut merge, file).await?;
            }
            if merge.next_key().is_none() {
                break None;
            }
            let limit = self.files.front().map(|file| file.min_key.clone());
            let batch_rows = self.batch_rows;
            let picked;
            (merge, picked) = tokio::task::spawn_blocking(move || -> Result<_> {
                let picked = merge.pick(limit.as_ref(), batch_rows)?;
                Ok((merge, picked))
            })
            .await??;
            if picked.is_some() {
                break picked;
            }
        };
        self.merge = Some(merge);
        Ok(batch)
    }

    async fn open_into(&mut self, merge: &mut Merge<K>, file: DataFile<K>) -> Result<()> {
        let local = self.snapshot.fetch_data(&file, self.unrecorded).await?;
        let filter = Arc::clone(&self.filter);
        let cursor =
            tokio::task::spawn_blocking(move || Cursor::open(filter, local, file)).await??;
        merge.add(cursor);
        Ok(())
    }

    /// Reads everything that is left into one batch of the declared columns.
    pub async fn collect(mut self) -> Result<RecordBatch> {
        let mut batches = Vec::new();
        while let Some(batch) = self.next_batch().await? {
            batches.push(batch.rows);
        }
        concat(self.filter.schema.arrow(), &batches)
    }

    fn to_batch(&self, batch: RecordBatch) -> Result<ScanBatch<K>> {
        let declared: Vec<usize> = (0..self.filter.schema.arrow().fields().len()).collect();
        let rows = batch.project(&declared)?;
        let last = batch.num_rows() - 1;
        let partitions: Vec<_> = logical_column(&batch)?
            .iter()
            .flatten()
            .map(|name| LogicalPartitionId(name.to_owned()))
            .collect();
        let positions = seq_column(&batch)?
            .values()
            .iter()
            .map(|seq| seq.cast_unsigned())
            .collect::<Vec<_>>();
        let keys = K::from_array(&rows.column(self.filter.schema.key_index()).slice(last, 1))?;
        Ok(ScanBatch {
            last: ReaderPosition {
                version: self.snapshot.version(),
                partition: partitions[last].clone(),
                key: keys[0].clone(),
                seq_in_key: positions[last],
            },
            rows,
            partitions,
            positions,
        })
    }
}

#[derive(Debug)]
enum Batches {
    Parquet(ParquetRecordBatchReader),
    Run(StreamReader<File>),
}

/// The sorted rows of one file.
#[derive(Debug)]
struct Cursor<K> {
    filter: Arc<Filter<K>>,
    path: String,
    /// Original files start at zero. Each merge promotes its output.
    tier: usize,
    /// The rest of the file. Absent when the file was sorted as a whole.
    reader: Option<Batches>,
    batch: RecordBatch,
    keys: Vec<K>,
    row: usize,
}

impl<K: DurableKey> Cursor<K> {
    fn open(filter: Arc<Filter<K>>, local: File, file: DataFile<K>) -> Result<Option<Opened<K>>> {
        // A file is sorted within every logical partition, but its partitions
        // follow each other in the order they became complete.
        let sorted = filter.partitions.len() == 1 || file.min_partition == file.max_partition;
        let reader = filter.open(local, &file)?;
        let schema = filter.schema.data_file_schema();
        let (reader, batch) = if sorted {
            (
                Some(Batches::Parquet(reader)),
                RecordBatch::new_empty(schema),
            )
        } else {
            let batches = reader
                .map(|batch| filter.apply(&batch?))
                .collect::<Result<Vec<_>>>()?;
            let rows = concat(&schema, &batches)?;
            (None, sort_rows::<K>(&rows, &filter.schema)?)
        };
        Self::start(filter, file.path, 0, reader, batch)
    }

    fn from_run(filter: Arc<Filter<K>>, run: TempPath, tier: usize) -> Result<Option<Opened<K>>> {
        let local = File::open(&run).map_err(Error::local(&*run))?;
        let reader = StreamReader::try_new(local, None)?;
        let batch = RecordBatch::new_empty(reader.schema());
        Self::start(
            filter,
            run.display().to_string(),
            tier,
            Some(Batches::Run(reader)),
            batch,
        )
    }

    fn start(
        filter: Arc<Filter<K>>,
        path: String,
        tier: usize,
        reader: Option<Batches>,
        batch: RecordBatch,
    ) -> Result<Option<Opened<K>>> {
        let mut cursor = Self {
            keys: K::from_array(batch.column(filter.schema.key_index()))?,
            path,
            tier,
            filter,
            reader,
            batch,
            row: 0,
        };
        Ok(if cursor.settle()? {
            Some((cursor.position()?, cursor))
        } else {
            None
        })
    }

    /// Loads batches until there is a current row. `false` at the end.
    fn settle(&mut self) -> Result<bool> {
        while self.row >= self.batch.num_rows() {
            let next = match &mut self.reader {
                Some(Batches::Parquet(reader)) => {
                    reader.next().map(|batch| self.filter.apply(&batch?))
                }
                Some(Batches::Run(reader)) => reader.next().map(|batch| Ok(batch?)),
                None => None,
            };
            let Some(next) = next else {
                // Many files can take part in one scan, free what they held.
                self.reader = None;
                self.batch = RecordBatch::new_empty(self.batch.schema());
                self.keys = Vec::new();
                self.row = 0;
                return Ok(false);
            };
            self.batch = next?;
            self.keys = K::from_array(self.batch.column(self.filter.schema.key_index()))?;
            self.row = 0;
        }
        Ok(true)
    }

    fn position(&self) -> Result<Position<K>> {
        Ok(Position {
            key: self.keys[self.row].clone(),
            partition: self
                .filter
                .partition_index(logical_column(&self.batch)?.value(self.row))
                .ok_or_else(|| Error::corrupt(&self.path, "an unexpected partition"))?,
            seq: seq_column(&self.batch)?.value(self.row),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Position<K> {
    key: K,
    /// The index of the partition in the sorted request.
    partition: usize,
    seq: i64,
}

/// An open file and the position of its first row.
type Opened<K> = (Position<K>, Cursor<K>);

/// A merge of sorted files by key, partition and position.
#[derive(Debug)]
struct Merge<K> {
    cursors: Vec<Cursor<K>>,
    /// The next row of every open file.
    heads: BinaryHeap<Reverse<(Position<K>, usize)>>,
    last: Option<Position<K>>,
}

impl<K: Ord> Default for Merge<K> {
    fn default() -> Self {
        Self {
            cursors: Vec::new(),
            heads: BinaryHeap::new(),
            last: None,
        }
    }
}

impl<K: DurableKey> Merge<K> {
    fn next_key(&self) -> Option<&K> {
        self.heads.peek().map(|Reverse((head, _))| &head.key)
    }

    fn add(&mut self, cursor: Option<Opened<K>>) {
        if let Some((position, cursor)) = cursor {
            self.heads.push(Reverse((position, self.cursors.len())));
            self.cursors.push(cursor);
        }
    }

    /// Free slots using only the live cursors at the current key. Merge the
    /// most populous tier so that new arrivals don't repeatedly rewrite older
    /// runs. Unopened files stay behind the normal min-key check.
    fn compact(self) -> Result<Self> {
        let mut live: Vec<_> = self
            .cursors
            .into_iter()
            .filter(|cursor| cursor.row < cursor.batch.num_rows())
            .collect();
        live.sort_unstable_by_key(|cursor| cursor.tier);
        let group = live
            .chunk_by(|a, b| a.tier == b.tier)
            .max_by_key(|group| group.len())
            .expect("a full merge has live cursors");
        // Even if each tier has just one cursor, two must make room.
        let (low, high) = if group.len() == 1 {
            (live[0].tier, live[1].tier)
        } else {
            (group[0].tier, group[0].tier)
        };
        let mut selected = Self::default();
        let mut remaining = Self {
            last: self.last,
            ..Self::default()
        };
        for cursor in live {
            let target = if (low..=high).contains(&cursor.tier) {
                &mut selected
            } else {
                &mut remaining
            };
            target.add(Some((cursor.position()?, cursor)));
        }
        let filter = Arc::clone(&selected.cursors[0].filter);
        remaining.add(Cursor::from_run(filter, selected.spill()?, high + 1)?);
        Ok(remaining)
    }

    /// Materialize a nonempty merge without holding the whole run in memory.
    fn spill(mut self) -> Result<TempPath> {
        let local = new_local_file()?;
        let schema = self.cursors[0].batch.schema();
        let mut writer = StreamWriter::try_new(local.as_file(), &schema)?;
        while let Some(batch) = self.pick(None, 8192)? {
            writer.write(&batch)?;
        }
        writer.finish()?;
        Ok(local.into_temp_path())
    }

    /// Takes up to `max_rows` rows with keys below `limit`.
    fn pick(&mut self, limit: Option<&K>, max_rows: usize) -> Result<Option<RecordBatch>> {
        let mut sources: Vec<RecordBatch> = Vec::new();
        let mut source_of = vec![None; self.cursors.len()];
        let mut picked: Vec<(usize, usize)> = Vec::new();
        while picked.len() < max_rows {
            if self
                .next_key()
                .is_none_or(|key| limit.is_some_and(|limit| key >= limit))
            {
                break;
            }
            let Some(Reverse((position, index))) = self.heads.pop() else {
                break;
            };
            let cursor = &mut self.cursors[index];
            if self.last.as_ref().is_some_and(|last| *last >= position) {
                return Err(Error::corrupt(
                    &cursor.path,
                    format!("the record {position:?} is repeated or out of order"),
                ));
            }
            self.last = Some(position);
            let source = *source_of[index].get_or_insert_with(|| {
                sources.push(cursor.batch.clone());
                sources.len() - 1
            });
            picked.push((source, cursor.row));
            cursor.row += 1;
            if cursor.row >= cursor.batch.num_rows() {
                source_of[index] = None;
            }
            if cursor.settle()? {
                self.heads.push(Reverse((cursor.position()?, index)));
            }
        }
        if picked.is_empty() {
            return Ok(None);
        }
        let sources: Vec<&RecordBatch> = sources.iter().collect();
        Ok(Some(interleave_record_batch(&sources, &picked)?))
    }
}

/// Orders the rows of a batch by key, partition and position.
pub(crate) fn sort_rows<K: DurableKey>(
    batch: &RecordBatch,
    schema: &DatasetSchema,
) -> Result<RecordBatch> {
    let keys = K::from_array(batch.column(schema.key_index()))?;
    let (partitions, seqs) = (logical_column(batch)?, seq_column(batch)?);
    let mut order: Vec<usize> = (0..batch.num_rows()).collect();
    let rank = |row: usize| (&keys[row], partitions.value(row), seqs.value(row));
    order.sort_by(|a, b| rank(*a).cmp(&rank(*b)));
    let order = order.into_iter().map(row_index).collect::<Result<_>>()?;
    take_rows(batch, order)
}
