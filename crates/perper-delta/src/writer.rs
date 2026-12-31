//! From rows and proofs to uploaded files (spec §2.6, §5.1, §6.3).
//!
//! One writer serves one assignment. It keeps apart three kinds of rows:
//!
//! - **unproven** rows, whose interval is not known to be complete. They wait
//!   in memory or in a local spool file and never reach the store;
//! - **ready** rows, proven complete and already fed to open Parquet files;
//! - **sealed** rows, whose files are closed and being uploaded.
//!
//! The first of size, time and end turns everything that is ready into one
//! [`Submission`] for the publisher.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use arrow::array::RecordBatch;
use arrow::ipc::reader::FileReader;
use arrow::ipc::writer::FileWriter as IpcWriter;
use perper_core::identity::{
    Digest, LogicalPartitionId, LogicalStreamId, PartId, PhysicalPartitionId, PublishConfig,
};
use perper_core::interval::{Bound, Interval};
use serde::{Deserialize, Serialize};
use tempfile::TempPath;

use crate::artifacts::ArtifactRef;
use crate::codec::{DurableKey, stream_hex};
use crate::error::{Error, Result};
use crate::files::{DataFile, FileWriter, LocalFile, Origin, new_local_file, sort_for_upload};
use crate::rows::{RowSetDigest, row_index, take_rows};
use crate::schema::{DatasetSchema, with_positions};
use crate::service::{Attempt, Checkpoint, InputRef, Part};
use crate::storage::Storage;

/// Limits of one writer.
#[derive(Clone, Copy, Debug)]
pub struct WriterOptions {
    /// Size and time of the publications (spec §2.6).
    pub publish: PublishConfig,
    /// How much memory unproven rows and open files may hold before rows are
    /// moved to the local disk. Checked after every accepted batch and, while
    /// proven rows are encoded, after every slice of at most an eighth of it.
    pub memory_budget_bytes: usize,
}

impl Default for WriterOptions {
    fn default() -> Self {
        Self {
            publish: PublishConfig::default(),
            memory_budget_bytes: 256 * 1024 * 1024,
        }
    }
}

/// The interval of one logical partition that a writer has to deliver.
#[derive(Clone, Debug)]
pub struct Assignment<K> {
    /// The logical partition.
    pub partition: LogicalPartitionId,
    /// Where the interval starts.
    pub start: Bound<K>,
    /// Where the interval ends. Absent for live input.
    pub end: Option<Bound<K>>,
    /// The digest of the computation, from
    /// [`perper_core::identity::ComputationSpec::scope_digest`]. Together with
    /// an interval it gives the identity of a part.
    pub scope: Digest,
    /// The pinned inputs by role.
    pub inputs: BTreeMap<String, InputRef<K>>,
}

/// Why a submission was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// An open file reached `target_file_size_bytes`.
    Size,
    /// `flush_interval` passed since the first waiting row or proof.
    Time,
    /// The retrieval or the live session ended.
    End,
    /// The caller asked for it, see [`HistoryWriter::flush`].
    Request,
}

/// Complete intervals and their uploaded files, ready to be published.
///
/// It is plain data: the publisher can live in another process.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(bound(serialize = "K: DurableKey", deserialize = "K: DurableKey"))]
pub struct Submission<K> {
    /// The stream the rows belong to.
    #[serde(with = "stream_hex")]
    pub stream: LogicalStreamId,
    /// The execution that made it.
    pub attempt: Attempt,
    /// Everything that held when it was made.
    pub reasons: BTreeSet<Reason>,
    /// The intervals.
    pub parts: Vec<Part<K>>,
    /// The files with exactly the rows of the intervals.
    pub files: Vec<DataFile<K>>,
    /// What it took to make it.
    #[serde(default)]
    pub measures: Measures,
}

/// What it took to make a submission (spec §7.6). Only for observation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Measures {
    /// From the arrival of its first row to the first proof.
    pub proof_wait_nanos: u64,
    /// From the first proof until size, time or end asked for the submission.
    pub limit_wait_nanos: u64,
    /// The uploads, with those that had to be repeated.
    pub upload_nanos: u64,
    /// The size at which a file is closed.
    pub target_bytes: u64,
    /// The last estimate for every file before it was closed, in the order of
    /// [`Submission::files`].
    pub estimated_bytes: Vec<u64>,
}

/// What a writer has received and what it holds now (spec §7.6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WriterStats {
    /// The rows received.
    pub input_rows: u64,
    /// Their size in memory.
    pub input_bytes: u64,
    /// The memory held by unproven rows and open row groups.
    pub memory_bytes: u64,
    /// The highest `memory_bytes` so far, before rows were moved to the disk.
    pub peak_memory_bytes: u64,
    /// The closed files that are not uploaded yet.
    pub waiting_uploads: u64,
    /// The size of these files.
    pub waiting_upload_bytes: u64,
}

/// Shows the [`WriterStats`] of a writer while it works.
#[derive(Clone, Debug, Default)]
pub struct WriterMeter(Arc<Mutex<WriterStats>>);

impl WriterMeter {
    /// The state after the last step of the writer.
    pub fn stats(&self) -> WriterStats {
        // Plain numbers cannot be left half written.
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, stats: WriterStats) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = stats;
    }
}

/// The end of a writer.
#[derive(Debug)]
#[must_use = "the last submissions still have to be published"]
pub struct Finished<K> {
    /// The verified rest: usually one submission, none when everything was
    /// submitted before, two when an earlier upload had failed.
    pub submissions: Vec<Submission<K>>,
    /// Rows beyond the last proven bound. They are dropped and have to be
    /// retrieved again.
    pub unproven_rows: u64,
}

/// Turns rows and proofs of one assignment into submissions.
#[derive(Debug)]
pub struct HistoryWriter<K> {
    storage: Storage,
    stream: LogicalStreamId,
    schema: DatasetSchema,
    attempt: Attempt,
    options: WriterOptions,
    lanes: BTreeMap<LogicalPartitionId, Lane<K>>,
    /// The open file of every physical partition.
    open: BTreeMap<Option<String>, FileWriter<K>>,
    /// Files that reached the target and wait for the next submission.
    full: Vec<LocalFile<K>>,
    sealed: Option<Sealed<K>>,
    /// Uploaded submissions that wait for the rest of [`Self::stop`].
    done: Vec<Submission<K>>,
    /// The memory of all unproven rows, kept up to date.
    waiting_bytes: usize,
    stats: WriterStats,
    meter: WriterMeter,
    /// A local step failed half way, so rows may be missing in the files.
    broken: bool,
}

/// A submission whose files are being uploaded. It survives failed uploads.
#[derive(Debug)]
struct Sealed<K> {
    /// In the order in which the files were written.
    waiting: VecDeque<LocalFile<K>>,
    submission: Submission<K>,
}

/// The state of one logical partition.
#[derive(Debug)]
struct Lane<K> {
    assignment: Assignment<K>,
    /// Where the next submitted interval starts.
    next_start: Bound<K>,
    /// Up to where the keys are complete.
    proven: Option<Bound<K>>,
    /// The key and the position of the last row received.
    last: Option<(K, i64)>,
    unproven: VecDeque<Chunk<K>>,
    ready: Option<Ready<K>>,
}

/// Proven progress that is not sealed yet.
#[derive(Debug)]
struct Ready<K> {
    /// The arrival of its first row, or the moment of its first proof.
    since: u64,
    /// The moment of its first proof.
    proven: u64,
    digest: RowSetDigest,
    /// The evidence of the last proof.
    source_position: Option<String>,
    artifacts: Vec<ArtifactRef>,
    /// The evidence of the proofs before it, each for its own bound.
    checkpoints: Vec<Checkpoint<K>>,
}

/// Rows that arrived together and still wait for a proof.
#[derive(Debug)]
struct Chunk<K> {
    physical: Option<String>,
    arrived: u64,
    first_key: K,
    rows: Rows,
}

#[derive(Debug)]
enum Rows {
    Memory(RecordBatch),
    Spooled(TempPath, usize),
}

impl Rows {
    fn count(&self) -> usize {
        match self {
            Self::Memory(batch) => batch.num_rows(),
            Self::Spooled(_, rows) => *rows,
        }
    }

    fn memory_bytes(&self) -> usize {
        match self {
            Self::Memory(batch) => batch.get_array_memory_size(),
            Self::Spooled(..) => 0,
        }
    }

    fn spool(&mut self) -> Result<()> {
        if let Self::Memory(batch) = self {
            let local = new_local_file()?;
            let mut writer = IpcWriter::try_new(local.as_file(), &batch.schema())?;
            writer.write(batch)?;
            writer.finish()?;
            *self = Self::Spooled(local.into_temp_path(), batch.num_rows());
        }
        Ok(())
    }

    fn load(self) -> Result<RecordBatch> {
        match self {
            Self::Memory(batch) => Ok(batch),
            Self::Spooled(local, _) => {
                let file = File::open(&local).map_err(Error::local(&*local))?;
                let mut batches = FileReader::try_new(file, None)?;
                let batch = batches
                    .next()
                    .ok_or_else(|| Error::corrupt(local.display(), "no rows"))??;
                Ok(batch)
            }
        }
    }
}

/// The start of what follows everything up to `end`.
pub(crate) fn after<K: Clone>(end: &Bound<K>) -> Bound<K> {
    match end {
        Bound::Included(key) => Bound::Excluded(key.clone()),
        Bound::Excluded(key) => Bound::Included(key.clone()),
    }
}

impl<K: DurableKey> Lane<K> {
    fn check_new_key(&self, key: &K) -> Result<()> {
        let point = Interval::point(key.clone());
        let after_start =
            Interval::new(self.assignment.start.clone(), Bound::Included(key.clone()));
        if after_start.is_err() {
            return Err(self.invalid(key, "lies before the assigned interval"));
        }
        if self
            .proven
            .as_ref()
            .is_some_and(|end| !point.starts_after(end))
        {
            return Err(self.invalid(key, "was already proven complete"));
        }
        if let Some(end) = &self.assignment.end
            && point.starts_after(end)
        {
            return Err(self.invalid(key, "lies after the assigned interval"));
        }
        Ok(())
    }

    fn invalid(&self, key: &K, reason: &str) -> Error {
        Error::InvalidInput(format!(
            "key {key} of partition `{}` {reason}",
            self.assignment.partition.0
        ))
    }

    /// Numbers the rows within their keys and checks the order.
    fn number(&mut self, keys: &[K]) -> Result<Vec<i64>> {
        let mut last = self.last.clone();
        let mut seqs = Vec::with_capacity(keys.len());
        for key in keys {
            let seq = match &last {
                Some((previous, _)) if key < previous => {
                    return Err(self.invalid(key, &format!("follows the greater key {previous}")));
                }
                Some((previous, seq)) if key == previous => seq + 1,
                _ => 0,
            };
            seqs.push(seq);
            last = Some((key.clone(), seq));
        }
        self.last = last;
        Ok(seqs)
    }
}

impl<K: DurableKey> HistoryWriter<K> {
    /// A writer for one execution attempt.
    pub fn new(
        storage: &Storage,
        stream: LogicalStreamId,
        schema: DatasetSchema,
        attempt: Attempt,
        options: WriterOptions,
    ) -> Self {
        Self {
            storage: storage.clone(),
            stream,
            schema,
            attempt,
            options,
            lanes: BTreeMap::new(),
            open: BTreeMap::new(),
            full: Vec::new(),
            sealed: None,
            done: Vec::new(),
            waiting_bytes: 0,
            stats: WriterStats::default(),
            meter: WriterMeter::default(),
            broken: false,
        }
    }

    /// Runs a step that must not be continued after a failure.
    fn step<T>(&mut self, step: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.broken = true;
        let value = step(self)?;
        self.broken = false;
        Ok(value)
    }

    fn check_usable(&self) -> Result<()> {
        if self.broken {
            return Err(Error::InvalidInput(
                "the writer failed earlier, a new attempt has to repeat the work".into(),
            ));
        }
        Ok(())
    }

    /// Adds a logical partition to the work of this writer.
    pub fn assign(&mut self, assignment: Assignment<K>) -> Result<()> {
        if let Some(end) = &assignment.end {
            Interval::new(assignment.start.clone(), end.clone())
                .map_err(|error| Error::InvalidRange(error.to_string()))?;
        }
        if self.lanes.contains_key(&assignment.partition) {
            return Err(Error::InvalidInput(format!(
                "partition `{}` is already assigned",
                assignment.partition.0
            )));
        }
        let lane = Lane {
            next_start: assignment.start.clone(),
            proven: None,
            last: None,
            unproven: VecDeque::new(),
            ready: None,
            assignment,
        };
        self.lanes.insert(lane.assignment.partition.clone(), lane);
        Ok(())
    }

    fn lane(&mut self, partition: &LogicalPartitionId) -> Result<&mut Lane<K>> {
        self.lanes.get_mut(partition).ok_or_else(|| {
            Error::InvalidInput(format!("partition `{}` is not assigned", partition.0))
        })
    }

    /// Accepts rows in the order of the source.
    ///
    /// Keys never decrease within a partition, and the order of rows with
    /// equal keys is kept. The rows stay invisible until [`Self::prove`].
    pub fn push(
        &mut self,
        partition: &LogicalPartitionId,
        physical: Option<&PhysicalPartitionId>,
        rows: &RecordBatch,
    ) -> Result<()> {
        self.check_usable()?;
        let now = self.storage.clock().monotonic_nanos();
        if rows.schema().fields() != self.schema.arrow().fields() {
            return Err(Error::InvalidInput(format!(
                "the columns {} differ from the declared {}",
                rows.schema(),
                self.schema.arrow()
            )));
        }
        let keys = K::from_array(rows.column(self.schema.key_index()))?;
        let file_schema = self.schema.data_file_schema();
        let lane = self.lane(partition)?;
        let (Some(first), Some(last)) = (keys.first(), keys.last()) else {
            return Ok(());
        };
        lane.check_new_key(first)?;
        lane.check_new_key(last)?;
        let seqs = lane.number(&keys)?;
        let input = (rows.num_rows() as u64, memory_size(rows)? as u64);
        let rows = Rows::Memory(with_positions(&file_schema, rows, &partition.0, seqs)?);
        let bytes = rows.memory_bytes();
        lane.unproven.push_back(Chunk {
            physical: physical.map(|physical| physical.0.clone()),
            arrived: now,
            first_key: first.clone(),
            rows,
        });
        self.waiting_bytes += bytes;
        self.stats.input_rows += input.0;
        self.stats.input_bytes += input.1;
        self.step(Self::relieve_memory)
    }

    /// Declares every key up to `through` complete, with or without rows.
    ///
    /// Only the source can know this. A silent source, the last key seen or
    /// the end of a batch prove nothing (spec §5.1). A proof that is not ahead
    /// of the previous one is already known and changes nothing.
    pub fn prove(&mut self, partition: &LogicalPartitionId, proof: Proof<K>) -> Result<()> {
        self.check_usable()?;
        let now = self.storage.clock().monotonic_nanos();
        let lane = self.lane(partition)?;
        let through = proof.through;
        if let Some(end) = &lane.assignment.end
            && through.cmp_as_end(end).is_gt()
        {
            return Err(lane.invalid(through.key(), "is proven beyond the assigned interval"));
        }
        let known = lane
            .proven
            .as_ref()
            .map_or_else(|| lane.next_start.clone(), after);
        if Interval::new(known, through.clone()).is_err() {
            return Ok(());
        }
        let ready = lane.ready.get_or_insert_with(|| Ready {
            since: now,
            proven: now,
            digest: RowSetDigest::default(),
            source_position: None,
            artifacts: Vec::new(),
            checkpoints: Vec::new(),
        });
        // Evidence holds for its own bound only. All of it is kept, so that a
        // retry that ends at any of these bounds can be compared.
        let position = std::mem::replace(&mut ready.source_position, proof.source_position);
        let artifacts = std::mem::replace(&mut ready.artifacts, proof.artifacts);
        if let Some(earlier) = lane.proven.replace(through.clone())
            && (position.is_some() || !artifacts.is_empty())
        {
            ready.checkpoints.push(Checkpoint {
                through: earlier,
                source_position: position,
                artifacts,
            });
        }
        self.step(|writer| writer.feed_proven(partition, &through))
    }

    /// Moves the rows up to `through` from the waiting tail to open files.
    fn feed_proven(&mut self, partition: &LogicalPartitionId, through: &Bound<K>) -> Result<()> {
        loop {
            let key_index = self.schema.key_index();
            let mut waiting_bytes = self.waiting_bytes;
            let lane = self.lane(partition)?;
            let is_proven = |key: &K| !Interval::point(key.clone()).starts_after(through);
            let Some(chunk) = lane
                .unproven
                .pop_front_if(|chunk| is_proven(&chunk.first_key))
            else {
                return Ok(());
            };
            waiting_bytes -= chunk.rows.memory_bytes();
            let batch = chunk.rows.load()?;
            let keys = K::from_array(batch.column(key_index))?;
            let proven_rows = keys.partition_point(is_proven);
            if let Some(first_key) = keys.get(proven_rows) {
                let rest = batch.slice(proven_rows, batch.num_rows() - proven_rows);
                // A slice keeps the whole batch alive, so copy a small rest.
                let rest = if rest.num_rows() < proven_rows {
                    let rows = (0..rest.num_rows()).map(row_index);
                    take_rows(&rest, rows.collect::<Result<_>>()?)?
                } else {
                    rest
                };
                let rows = Rows::Memory(rest);
                waiting_bytes += rows.memory_bytes();
                lane.unproven.push_front(Chunk {
                    physical: chunk.physical.clone(),
                    arrived: chunk.arrived,
                    first_key: first_key.clone(),
                    rows,
                });
            }
            if let Some(ready) = &mut lane.ready {
                ready.since = ready.since.min(chunk.arrived);
            }
            self.waiting_bytes = waiting_bytes;
            let batch = batch.slice(0, proven_rows);
            let mut digest = RowSetDigest::default();
            digest.add_batch(&self.schema, &batch)?;
            self.feed(chunk.physical, &batch)?;
            if let Some(ready) = &mut self.lane(partition)?.ready {
                ready.digest.merge(&digest);
            }
        }
    }

    /// Writes rows to the open file of a physical partition in small slices,
    /// so that neither the size of the file nor the memory of all open files
    /// gets far beyond its limit before it is checked.
    fn feed(&mut self, physical: Option<String>, batch: &RecordBatch) -> Result<()> {
        let target = self.options.publish.target_file_size_bytes();
        let budget = u64::try_from(self.options.memory_budget_bytes).unwrap_or(u64::MAX);
        let slice_rows = slice_rows(batch, target.min(budget))?;
        let mut start = 0;
        while start < batch.num_rows() {
            let slice = batch.slice(start, slice_rows.min(batch.num_rows() - start));
            start += slice.num_rows();
            let mut file = match self.open.remove(&physical) {
                Some(file) => file,
                None => FileWriter::create(&self.schema, physical.as_deref())?,
            };
            file.write(&slice)?;
            if file.estimated_bytes() >= target {
                self.full
                    .extend(file.finish(Origin::Publish, self.attempt)?);
            } else {
                self.open.insert(physical.clone(), file);
            }
            self.relieve_memory()?;
        }
        Ok(())
    }

    /// The memory held by unproven rows and open row groups.
    pub fn memory_bytes(&self) -> usize {
        let files: usize = self.open.values().map(FileWriter::memory_bytes).sum();
        files + self.waiting_bytes
    }

    /// The highest [`Self::memory_bytes`] so far, measured before every check
    /// of the budget.
    pub fn peak_memory_bytes(&self) -> u64 {
        self.stats.peak_memory_bytes
    }

    /// Shows what this writer does, also during an upload.
    pub fn meter(&self) -> WriterMeter {
        self.meter.clone()
    }

    /// Updates the [`Self::meter`].
    fn measure(&mut self) {
        let memory_bytes = self.memory_bytes() as u64;
        let sealed = self.sealed.iter().flat_map(|sealed| &sealed.waiting);
        let (mut files, mut bytes) = (0, 0);
        for waiting in self.full.iter().chain(sealed) {
            files += 1;
            bytes += waiting.file.size_bytes;
        }
        self.stats = WriterStats {
            memory_bytes,
            peak_memory_bytes: self.stats.peak_memory_bytes.max(memory_bytes),
            waiting_uploads: files,
            waiting_upload_bytes: bytes,
            ..self.stats
        };
        self.meter.set(self.stats);
    }

    /// Moves rows to the local disk until the budget is met. Neither coverage
    /// nor the timer change (spec §6.3).
    fn relieve_memory(&mut self) -> Result<()> {
        self.measure();
        while self.memory_bytes() > self.options.memory_budget_bytes {
            let largest = self
                .open
                .values_mut()
                .filter(|file| file.has_open_rows())
                .max_by_key(|file| file.memory_bytes());
            if let Some(file) = largest {
                file.flush()?;
                continue;
            }
            let largest = self
                .lanes
                .values_mut()
                .flat_map(|lane| &mut lane.unproven)
                .max_by_key(|chunk| chunk.rows.memory_bytes());
            match largest {
                Some(chunk) if chunk.rows.memory_bytes() > 0 => {
                    self.waiting_bytes -= chunk.rows.memory_bytes();
                    chunk.rows.spool()?;
                }
                _ => break,
            }
        }
        self.measure();
        Ok(())
    }

    /// When [`Self::poll`] has something to do by itself, on the monotonic
    /// clock. `None` while nothing is ready: an idle writer needs no timer.
    pub fn next_deadline(&self) -> Option<u64> {
        if self.sealed.is_some() || !self.full.is_empty() {
            return Some(0);
        }
        let first = self.lanes.values().filter_map(|lane| lane.ready.as_ref());
        first
            .map(|ready| ready.since)
            .min()
            .map(|since| since.saturating_add(self.options.publish.flush_interval_nanos()))
    }

    /// How long to wait for [`Self::next_deadline`].
    pub fn time_to_deadline(&self) -> Option<Duration> {
        let now = self.storage.clock().monotonic_nanos();
        self.next_deadline()
            .map(|deadline| Duration::from_nanos(deadline.saturating_sub(now)))
    }

    /// Makes a submission when size or time ask for it.
    ///
    /// Call it after every proof and at [`Self::next_deadline`]. After an
    /// error it can be called again and continues with the remaining uploads.
    pub async fn poll(&mut self) -> Result<Option<Submission<K>>> {
        self.check_usable()?;
        if self.sealed.is_none() {
            let mut reasons = BTreeSet::new();
            if !self.full.is_empty() {
                reasons.insert(Reason::Size);
            }
            let now = self.storage.clock().monotonic_nanos();
            let interval = self.options.publish.flush_interval_nanos();
            let is_due = |ready: &Ready<K>| now.saturating_sub(ready.since) >= interval;
            if self
                .lanes
                .values()
                .any(|lane| lane.ready.as_ref().is_some_and(is_due))
            {
                reasons.insert(Reason::Time);
            }
            if !reasons.is_empty() {
                self.step(|writer| writer.seal(reasons))?;
            }
        }
        self.upload_sealed().await
    }

    /// Makes a submission of everything that is proven, before size or time ask
    /// for it. The writer can go on afterwards.
    pub async fn flush(&mut self) -> Result<Option<Submission<K>>> {
        self.check_usable()?;
        if self.sealed.is_none() && self.lanes.values().any(|lane| lane.ready.is_some()) {
            self.step(|writer| writer.seal(BTreeSet::from([Reason::Request])))?;
        }
        self.upload_sealed().await
    }

    /// Ends a complete retrieval: the assigned intervals are proven to their
    /// ends and the rest is submitted at once.
    ///
    /// After an error it can be called again.
    pub async fn finish(&mut self) -> Result<Finished<K>> {
        let ends: Vec<_> = self
            .lanes
            .iter()
            .filter_map(|(partition, lane)| Some((partition.clone(), lane.assignment.end.clone()?)))
            .collect();
        for (partition, end) in ends {
            self.prove(&partition, Proof::through(end))?;
        }
        self.stop().await
    }

    /// Ends an incomplete retrieval or a live session: only what was proven
    /// is submitted. After an error it can be called again.
    pub async fn stop(&mut self) -> Result<Finished<K>> {
        self.check_usable()?;
        let earlier = self.upload_sealed().await?;
        self.done.extend(earlier);
        if self.lanes.values().any(|lane| lane.ready.is_some()) {
            self.step(|writer| writer.seal(BTreeSet::from([Reason::End])))?;
            let last = self.upload_sealed().await?;
            self.done.extend(last);
        }
        Ok(Finished {
            submissions: std::mem::take(&mut self.done),
            unproven_rows: self
                .lanes
                .values()
                .flat_map(|lane| &lane.unproven)
                .map(|chunk| chunk.rows.count() as u64)
                .sum(),
        })
    }

    /// Closes all files and turns the ready progress into parts.
    fn seal(&mut self, reasons: BTreeSet<Reason>) -> Result<()> {
        while let Some((_, file)) = self.open.pop_first() {
            self.full
                .extend(file.finish(Origin::Publish, self.attempt)?);
        }
        sort_for_upload(&mut self.full);
        let now = self.storage.clock().monotonic_nanos();
        let ready = self.lanes.values().filter_map(|lane| lane.ready.as_ref());
        let since = ready.clone().map(|ready| ready.since).min().unwrap_or(now);
        let proven = ready.map(|ready| ready.proven).min().unwrap_or(now);
        let measures = Measures {
            proof_wait_nanos: proven.saturating_sub(since),
            limit_wait_nanos: now.saturating_sub(proven),
            upload_nanos: 0,
            target_bytes: self.options.publish.target_file_size_bytes(),
            estimated_bytes: self.full.iter().map(|file| file.estimated_bytes).collect(),
        };
        let mut parts = Vec::new();
        for lane in self.lanes.values_mut() {
            let (Some(ready), Some(proven)) = (lane.ready.take(), &lane.proven) else {
                continue;
            };
            let interval = Interval::new(lane.next_start.clone(), proven.clone())
                .map_err(|error| Error::InvalidRange(error.to_string()))?;
            lane.next_start = after(proven);
            parts.push(Part {
                partition: lane.assignment.partition.clone(),
                id: PartId::derive(&lane.assignment.scope, &interval),
                interval,
                rows: ready.digest.rows(),
                checksum: ready.digest.checksum(),
                attempt: self.attempt,
                inputs: lane.assignment.inputs.clone(),
                source_position: ready.source_position,
                artifacts: ready.artifacts,
                checkpoints: ready.checkpoints,
            });
        }
        self.sealed = Some(Sealed {
            waiting: std::mem::take(&mut self.full).into(),
            submission: Submission {
                stream: self.stream,
                attempt: self.attempt,
                reasons,
                parts,
                files: Vec::new(),
                measures,
            },
        });
        self.measure();
        Ok(())
    }

    async fn upload_sealed(&mut self) -> Result<Option<Submission<K>>> {
        while let Some(sealed) = &mut self.sealed
            && let Some(next) = sealed.waiting.front()
        {
            let path = self.storage.table_object(&self.stream, &next.file.path);
            let clock = self.storage.clock();
            let begin = clock.monotonic_nanos();
            let outcome = self
                .storage
                .upload(&path, next.reopen()?, &next.sha256)
                .await;
            sealed.submission.measures.upload_nanos +=
                clock.monotonic_nanos().saturating_sub(begin);
            outcome?;
            let uploaded = sealed.waiting.pop_front();
            let files = &mut sealed.submission.files;
            files.extend(uploaded.map(|uploaded| uploaded.file));
            self.measure();
        }
        if let Some(sealed) = &mut self.sealed {
            sealed.submission.add_receipt(&self.storage)?;
        }
        Ok(self.sealed.take().map(|sealed| sealed.submission))
    }
}

/// Evidence that a partition is complete up to a bound.
#[derive(Clone, Debug)]
pub struct Proof<K> {
    /// The last complete key, or the first key that may still change when the
    /// bound is excluded.
    pub through: Bound<K>,
    /// The position in the source that proves it.
    pub source_position: Option<String>,
    /// Uploaded objects that hold the state at this bound.
    pub artifacts: Vec<ArtifactRef>,
}

impl<K> Proof<K> {
    /// A bound without further evidence.
    pub fn through(through: Bound<K>) -> Self {
        Self {
            through,
            source_position: None,
            artifacts: Vec::new(),
        }
    }
}

/// The size of the rows, without the rest of the buffers they are a slice of.
fn memory_size(batch: &RecordBatch) -> Result<usize> {
    let mut bytes = 0;
    for column in batch.columns() {
        bytes += column.to_data().get_slice_memory_size()?;
    }
    Ok(bytes)
}

/// How many rows to encode between two size checks: about an eighth of the
/// target, judged by the size in memory, and at least one row.
pub(crate) fn slice_rows(batch: &RecordBatch, target: u64) -> Result<usize> {
    let row_bytes = memory_size(batch)? / batch.num_rows().max(1);
    let rows = usize::try_from(target / 8).unwrap_or(usize::MAX) / row_bytes.max(1);
    Ok(rows.clamp(1, 8192))
}
