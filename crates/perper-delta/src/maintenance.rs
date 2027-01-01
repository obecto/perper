//! `OPTIMIZE` and safe `VACUUM` (spec §5.5).
//!
//! Compaction is done here and not by `OptimizeBuilder` of delta-rs, for two
//! reasons. The builder moves its commit to later versions by itself, which
//! breaks the ownership check of §5.2, and it rewrites rows through the Delta
//! schema, which loses Arrow types such as fixed-size lists.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use arrow::array::RecordBatch;
use deltalake::kernel::{Action, Add, Remove};
use deltalake::operations::vacuum::{Clock as VacuumClock, VacuumMode};
use futures::TryStreamExt as _;
use object_store::ObjectStoreExt as _;
use perper_core::identity::PublishConfig;

use crate::cache::Unrecorded;
use crate::clock::Clock;
use crate::codec::DurableKey;
use crate::commit::Outcome;
use crate::error::{Error, Result};
use crate::files::{
    FileWriter, Origin, concat, encode_service_lines, new_service_path, parse_path, read_data,
    service_add,
};
use crate::lease::{Cleanup, Protected};
use crate::proof::PartContents;
use crate::publisher::Publisher;
use crate::reader::sort_rows;
use crate::rows::{RowSetDigest, select_rows};
use crate::schema::{KIND_DATA, KIND_SERVICE, logical_column, partition_values};
use crate::service::Attempt;
use crate::table::Snapshot;
use crate::writer::slice_rows;

/// When maintenance has something to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaintenanceConfig<K = i64> {
    /// How many new small files in one physical partition start a cycle.
    pub min_small_files: usize,
    /// How long the oldest new small file waits at most.
    pub max_small_file_age: Duration,
    /// After how many versions a Delta checkpoint is written. Never when
    /// absent. A checkpoint shortens opening and removes nothing.
    pub checkpoint_interval: Option<u64>,
    /// Keys that no merged data file may cross, in any order: one with rows
    /// before such a key gets none from it on. A file that lies on both sides
    /// already is not merged.
    pub separating_keys: Vec<K>,
}

impl<K> Default for MaintenanceConfig<K> {
    fn default() -> Self {
        Self {
            min_small_files: 32,
            max_small_file_age: Duration::from_secs(24 * 60 * 60),
            checkpoint_interval: Some(100),
            separating_keys: Vec::new(),
        }
    }
}

/// The files of one kind and physical partition. Only they can be merged.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileGroup {
    /// Data files of a physical partition.
    Data(Option<String>),
    /// Service files of the table.
    Service,
}

/// What asked for a cycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// Enough new small files that can be merged.
    Count,
    /// The oldest of them waited long enough.
    Age,
}

/// The small files of one group, from the log alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupState {
    /// New files below half of the target. Results of `OPTIMIZE` do not count.
    pub small_files: usize,
    /// When the oldest small file that can be merged was published, or the
    /// oldest of all while nothing can be merged. In milliseconds since the Unix
    /// epoch and taken from the log, so a restart does not change it.
    pub oldest_published_at: Option<i64>,
    /// The condition that is met.
    pub trigger: Option<Trigger>,
    /// Files that are worth merging, each list into one new file. Empty while
    /// nothing is triggered or no two files fit together.
    pub merges: Vec<Vec<String>>,
}

/// What a plan needs to know of a file.
struct Candidate {
    path: String,
    size: u64,
    published_at: i64,
    /// Whether it asks for a merge. Results of `OPTIMIZE` do not.
    is_new_small: bool,
    /// How many separating keys lie before its rows. `None` when one lies
    /// between them, and then the file is merged with nothing.
    side: Option<usize>,
}

impl Candidate {
    fn new(
        path: &str,
        size: u64,
        published_at: i64,
        side: Option<usize>,
        publish: &PublishConfig,
    ) -> Self {
        let optimized = parse_path(path).is_some_and(|(origin, _)| origin == Origin::Optimize);
        Self {
            path: path.to_owned(),
            size,
            published_at,
            is_new_small: publish.is_small_file(size) && !optimized,
            side,
        }
    }

    /// Whether one file may hold the rows of both.
    fn may_join(&self, other: &Self) -> bool {
        self.side.is_some() && self.side == other.side
    }
}

/// What to do for one version of a table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptimizePlan {
    /// The version the plan was made for.
    pub version: u64,
    /// The state of every group.
    pub groups: BTreeMap<FileGroup, GroupState>,
    /// When the age of a waiting file will ask for the next check, in
    /// milliseconds since the Unix epoch.
    pub next_check_at: Option<i64>,
}

impl OptimizePlan {
    /// Inspects the active files of a version. Reads no Parquet file.
    pub fn new<K: DurableKey>(
        snapshot: &Snapshot<K>,
        publish: &PublishConfig,
        config: &MaintenanceConfig<K>,
        now_millis: i64,
    ) -> Self {
        let mut files: BTreeMap<FileGroup, Vec<Candidate>> = BTreeMap::new();
        // Only neighbours in key order are merged, so that a merged file does
        // not span the keys of files between its parts.
        let mut data: Vec<_> = snapshot.files().iter().collect();
        data.sort_by(|(a, _), (b, _)| (&a.min_key, &a.path).cmp(&(&b.min_key, &b.path)));
        for (file, published_at) in data {
            let group = FileGroup::Data(file.physical.clone());
            let side = side(&config.separating_keys, &file.min_key, &file.max_key);
            let candidate =
                Candidate::new(&file.path, file.size_bytes, *published_at, side, publish);
            files.entry(group).or_default().push(candidate);
        }
        for file in snapshot.raw().service.iter() {
            let (size, published_at) = (file.size_bytes, file.published_at);
            let candidate = Candidate::new(&file.path, size, published_at, Some(0), publish);
            files.entry(FileGroup::Service).or_default().push(candidate);
        }

        let max_age = i64::try_from(config.max_small_file_age.as_millis()).unwrap_or(i64::MAX);
        let mut next_check_at = None;
        let groups = files
            .into_iter()
            .map(|(group, files)| {
                let target = publish.target_file_size_bytes();
                let merges = match group {
                    FileGroup::Data(_) => neighbours_together(&files, target),
                    // Whoever opens the table reads all of them, so only their
                    // number matters.
                    FileGroup::Service => fit_together(&files, target),
                };
                let state = group_state(&files, merges, config, max_age, now_millis);
                if state.trigger.is_none()
                    && let Some(oldest) = state.oldest_published_at
                {
                    let due = oldest.saturating_add(max_age);
                    next_check_at = Some(next_check_at.map_or(due, |next: i64| next.min(due)));
                }
                (group, state)
            })
            .collect();
        Self {
            version: snapshot.version(),
            groups,
            next_check_at,
        }
    }

    /// Whether there is anything to merge.
    pub fn is_empty(&self) -> bool {
        self.groups.values().all(|group| group.merges.is_empty())
    }
}

/// How many of the keys lie before all rows of a file, or `None` when one lies
/// between them. Files with the same number are on the same side of every key.
fn side<K: Ord>(separating_keys: &[K], min_key: &K, max_key: &K) -> Option<usize> {
    let before = |key: &K| separating_keys.iter().filter(|at| *at <= key).count();
    let side = before(min_key);
    (side == before(max_key)).then_some(side)
}

fn group_state<K>(
    files: &[Candidate],
    merges: Vec<Vec<String>>,
    config: &MaintenanceConfig<K>,
    max_age: i64,
    now_millis: i64,
) -> GroupState {
    let small: Vec<_> = files.iter().filter(|file| file.is_new_small).collect();
    // A small file between two that leave it no room can stay for good. It must
    // not count for the others, or every publication would start a merge. While
    // nothing can be merged, all of them wait for company, except those on both
    // sides of a separating key, for which none can come.
    let merged: HashSet<&str> = merges.iter().flatten().map(String::as_str).collect();
    let waiting: Vec<i64> = small
        .iter()
        .filter(|file| file.side.is_some())
        .filter(|file| merges.is_empty() || merged.contains(file.path.as_str()))
        .map(|file| file.published_at)
        .collect();
    let oldest = waiting.iter().min().copied();
    let trigger = if waiting.len() >= config.min_small_files.max(1) {
        Some(Trigger::Count)
    } else if oldest.is_some_and(|oldest| now_millis.saturating_sub(oldest) >= max_age) {
        Some(Trigger::Age)
    } else {
        None
    };
    GroupState {
        small_files: small.len(),
        oldest_published_at: oldest,
        trigger,
        merges: if trigger.is_some() {
            merges
        } else {
            Vec::new()
        },
    }
}

/// Distributes files into bins of at most the target size, first fit. Bins of
/// one file are dropped, so every merge reduces the number of files.
fn fit_together(files: &[Candidate], target: u64) -> Vec<Vec<String>> {
    let mut bins: Vec<(u64, Vec<&Candidate>)> = Vec::new();
    for file in files.iter().filter(|file| file.size < target) {
        match bins
            .iter_mut()
            .find(|(used, _)| used.saturating_add(file.size) <= target)
        {
            Some((used, bin)) => {
                *used += file.size;
                bin.push(file);
            }
            None => bins.push((file.size, vec![file])),
        }
    }
    several(bins)
}

/// Like [`fit_together`], but a bin holds only files that follow each other. A
/// file that does not fit begins the next bin, and nothing fits to a full one.
/// All files of a bin lie on the same side of every separating key.
fn neighbours_together(files: &[Candidate], target: u64) -> Vec<Vec<String>> {
    let mut bins: Vec<(u64, Vec<&Candidate>)> = Vec::new();
    for file in files {
        match bins.last_mut() {
            Some((used, bin))
                if bin.last().is_some_and(|last| last.may_join(file))
                    && used.saturating_add(file.size) <= target =>
            {
                *used += file.size;
                bin.push(file);
            }
            _ => bins.push((file.size, vec![file])),
        }
    }
    // Only new small files start a cycle. One that is left alone after a bin
    // without any would never do so, although it fits to the last file there. It
    // gets that file: the two bins together stay as large as they were.
    for at in 1..bins.len() {
        if let [(_, before), (_, bin)] = &mut bins[at - 1..=at]
            && let ([.., last], [alone]) = (before.as_slice(), bin.as_slice())
            && alone.is_new_small
            && !before.iter().any(|file| file.is_new_small)
            && last.may_join(alone)
            && last.size.saturating_add(alone.size) <= target
        {
            bin.insert(0, *last);
            before.pop();
        }
    }
    several(bins)
}

fn several(bins: Vec<(u64, Vec<&Candidate>)>) -> Vec<Vec<String>> {
    bins.into_iter()
        .filter(|(_, bin)| bin.len() > 1)
        .map(|(_, bin)| bin.into_iter().map(|file| file.path.clone()).collect())
        .collect()
}

/// Merged files that are uploaded and verified, but not published.
#[derive(Clone, Debug)]
#[must_use = "merged files are useless until they are committed"]
pub struct PreparedOptimize {
    attempt: Attempt,
    merges: Vec<PreparedMerge>,
}

#[derive(Clone, Debug)]
struct PreparedMerge {
    group: FileGroup,
    replaced: Vec<(String, u64)>,
    added: Add,
}

/// Proof that the `OPTIMIZE` step ended well, which `VACUUM` requires.
///
/// It is valid for the table and the coordinator generation that made it.
#[derive(Debug)]
pub struct OptimizeVerified {
    table_id: String,
    generation: u64,
    version: u64,
}

/// What an `OPTIMIZE` step did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OptimizeReport {
    /// The version with the merged files. `None` when nothing was replaced.
    pub version: Option<u64>,
    /// How many files were replaced.
    pub files_before: usize,
    /// How many files replaced them.
    pub files_after: usize,
    /// The size of the replaced files.
    pub bytes_before: u64,
    /// The size of the new files.
    pub bytes_after: u64,
    /// Merges that were dropped, because another transaction had replaced one
    /// of their files. The next cycle plans them again.
    pub stale_merges: usize,
}

impl<K: DurableKey> Snapshot<K> {
    /// Writes, verifies and uploads the merged files of a plan.
    ///
    /// Needs no right to write and does not disturb the publisher, so it can
    /// run beside new publications, in this or in another process. `attempt`
    /// protects the files from `VACUUM` until the attempt is declared ended.
    pub async fn prepare_optimize(
        &self,
        plan: &OptimizePlan,
        attempt: Attempt,
    ) -> Result<PreparedOptimize> {
        if plan.version != self.version() {
            return Err(Error::InvalidInput(format!(
                "the plan is for version {}, not {}",
                plan.version,
                self.version()
            )));
        }
        let mut merges = Vec::new();
        let mut known = PartContents::new();
        for (group, state) in &plan.groups {
            for paths in &state.merges {
                merges.push(match group {
                    FileGroup::Data(physical) => {
                        self.merge_data(physical.as_deref(), paths, attempt, &mut known)
                            .await?
                    }
                    FileGroup::Service => self.merge_service(paths, attempt).await?,
                });
            }
        }
        Ok(PreparedOptimize { attempt, merges })
    }

    async fn merge_data(
        &self,
        physical: Option<&str>,
        paths: &[String],
        attempt: Attempt,
        known: &mut PartContents,
    ) -> Result<PreparedMerge> {
        let schema = self.schema();
        let by_path: HashMap<&str, _> = self
            .files()
            .iter()
            .map(|(file, _)| (file.path.as_str(), file))
            .collect();
        let mut batches = Vec::new();
        let mut unproven = Vec::new();
        let mut replaced = Vec::new();
        for path in paths {
            let file = by_path.get(path.as_str()).ok_or_else(|| {
                Error::InvalidInput(format!("{path} is not active in {}", self.version()))
            })?;
            let local = self.fetch_data(file, Unrecorded::Download).await?;
            let rows = read_data(local, path, schema)?;
            if file.sha256.is_none() {
                unproven.push((*file, rows.clone()));
            }
            batches.push(rows);
            replaced.push((path.clone(), file.size_bytes));
        }
        // The merged file gets a digest, which vouches for these rows for good.
        self.prove_rows(&unproven, known).await?;
        drop(unproven);
        let rows = sort_rows::<K>(&concat(&schema.data_file_schema(), &batches)?, schema)?;
        drop(batches);
        let before = self.digest(&rows)?;

        let mut writer = FileWriter::<K>::create(schema, physical)?;
        let step = slice_rows(&rows, u64::MAX)?;
        for start in (0..rows.num_rows()).step_by(step) {
            writer.write(&rows.slice(start, step.min(rows.num_rows() - start)))?;
        }
        drop(rows);
        let merged = writer
            .finish(Origin::Optimize, attempt)?
            .ok_or_else(|| Error::OptimizeVerification("the merged files are empty".into()))?;
        let written = read_data(merged.reopen()?, &merged.file.path, schema)?;
        let after = self.digest(&written)?;
        if before != after {
            return Err(Error::OptimizeVerification(format!(
                "{paths:?} hold {before:?}, the merged file holds {after:?}"
            )));
        }
        let object = self
            .storage()
            .table_object(self.stream(), &merged.file.path);
        self.storage()
            .upload(&object, merged.reopen()?, &merged.sha256)
            .await?;
        let now = self.storage().clock().wall_millis();
        Ok(PreparedMerge {
            group: FileGroup::Data(physical.map(str::to_owned)),
            replaced,
            added: merged.file.to_add(schema, now, false)?,
        })
    }

    /// The content of every logical partition.
    fn digest(&self, rows: &RecordBatch) -> Result<BTreeMap<String, RowSetDigest>> {
        let names: BTreeSet<&str> = logical_column(rows)?.iter().flatten().collect();
        names
            .into_iter()
            .map(|name| {
                let own = select_rows::<K>(self.schema(), rows, |partition, _| partition == name)?;
                let mut digest = RowSetDigest::default();
                digest.add_batch(self.schema(), &own)?;
                Ok((name.to_owned(), digest))
            })
            .collect()
    }

    async fn merge_service(&self, paths: &[String], attempt: Attempt) -> Result<PreparedMerge> {
        let raw = self.raw();
        let sizes: HashMap<&str, u64> = raw
            .service
            .iter()
            .map(|file| (file.path.as_str(), file.size_bytes))
            .collect();
        let mut lines = Vec::new();
        let mut replaced = Vec::new();
        for path in paths {
            let (Some(own), Some(size)) = (raw.service_lines.get(path), sizes.get(path.as_str()))
            else {
                return Err(Error::InvalidInput(format!("{path} is not active")));
            };
            lines.extend(own.iter().map(String::as_str));
            replaced.push((path.clone(), *size));
        }
        let bytes = encode_service_lines(lines.iter().copied())?;
        let path = new_service_path(Origin::Optimize, attempt);
        let object = self.storage().table_object(self.stream(), &path);
        let size = bytes.len() as u64;
        let now = self.storage().clock().wall_millis();
        let (added, digest) = service_add(&path, &bytes, lines.len(), now, false)?;
        self.storage()
            .object_store()
            .put(&object, bytes.into())
            .await?;
        let local = self
            .storage()
            .fetch_parquet(
                self.table_id(),
                &object,
                size,
                Some(digest),
                Unrecorded::Download,
            )
            .await?;
        if crate::files::read_service(local, &path)? != lines {
            return Err(Error::OptimizeVerification(format!(
                "{path} does not hold the records of {paths:?}"
            )));
        }
        Ok(PreparedMerge {
            group: FileGroup::Service,
            replaced,
            added,
        })
    }
}

/// What `VACUUM` must keep besides everything that is protected by a lease.
#[derive(Clone, Debug, Default)]
pub struct VacuumOptions {
    /// Versions that computations must be able to repeat, or that subscribers
    /// need who hold no [`crate::lease::VersionPin`] now.
    pub protected_versions: BTreeSet<u64>,
    /// Paths inside the table that must stay.
    pub protected_paths: BTreeSet<String>,
    /// Attempts of the own writer, and those of the current generation that
    /// name no writer, that will never submit again. Their unpublished files are
    /// garbage. The attempts of any other writer end with its lease and not
    /// before, whatever is said here. Those that name no writer were made by an
    /// earlier release and also end when their generation is fenced.
    pub ended_attempts: BTreeSet<Attempt>,
}

/// What a `VACUUM` step did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VacuumReport {
    /// The deleted paths inside the table.
    pub deleted: Vec<String>,
    /// Their size.
    pub bytes: u64,
    /// Unpublished files that a running attempt can still submit, or that a
    /// transaction may still publish.
    pub in_flight: Vec<String>,
    /// The versions that editions protected and that readers of any process
    /// held during the step. Readers are only looked for when there is
    /// something to delete.
    pub pinned_versions: BTreeSet<u64>,
}

/// One maintenance cycle.
#[derive(Clone, Debug)]
pub struct MaintenanceReport {
    /// Why files were or were not merged.
    pub plan: OptimizePlan,
    /// The first step.
    pub optimize: OptimizeReport,
    /// The second step.
    pub vacuum: VacuumReport,
    /// The version of the Delta checkpoint, when one was written.
    pub checkpoint: Option<u64>,
}

impl<K: DurableKey> Publisher<K> {
    /// Runs one whole cycle: plan, merge, publish, clean up.
    ///
    /// `attempt` names the cycle and must not be used by any writer. To go on
    /// publishing during the merge, call the steps separately.
    pub async fn maintain(
        &mut self,
        publish: &PublishConfig,
        config: &MaintenanceConfig<K>,
        attempt: u64,
        options: &VacuumOptions,
    ) -> Result<MaintenanceReport> {
        let now = self.storage().clock().wall_millis();
        let snapshot = self.refresh().await?.clone();
        let plan = OptimizePlan::new(&snapshot, publish, config, now);
        let attempt = self.attempt(attempt);
        let prepared = snapshot.prepare_optimize(&plan, attempt).await?;
        let (optimize, verified) = self.commit_optimize(prepared).await?;
        let vacuum = self.vacuum(&verified, options).await?;
        let checkpoint = match config.checkpoint_interval {
            Some(interval) => self.checkpoint(interval).await?,
            None => None,
        };
        Ok(MaintenanceReport {
            plan,
            optimize,
            vacuum,
            checkpoint,
        })
    }

    /// Replaces files by their merged versions. Rows, coverage and positions
    /// stay the same, and earlier versions stay readable.
    ///
    /// A merge is published only while all its inputs are still active.
    pub async fn commit_optimize(
        &mut self,
        prepared: PreparedOptimize,
    ) -> Result<(OptimizeReport, OptimizeVerified)> {
        self.check_attempt(prepared.attempt)?;
        for _ in 0..self.max_commit_attempts() {
            let snapshot = self.refresh().await?;
            let active: BTreeSet<&str> = snapshot
                .files()
                .iter()
                .map(|(file, _)| file.path.as_str())
                .chain(snapshot.raw().service.iter().map(|file| file.path.as_str()))
                .collect();
            let (current, stale): (Vec<_>, Vec<_>) = prepared.merges.iter().partition(|merge| {
                let mut inputs = merge.replaced.iter();
                inputs.all(|(path, _)| active.contains(path.as_str()))
            });
            let mut report = OptimizeReport {
                stale_merges: stale.len(),
                ..OptimizeReport::default()
            };
            if !current.is_empty() {
                let now = self.storage().clock().wall_millis();
                let mut actions = Vec::new();
                for merge in current {
                    for (path, size) in &merge.replaced {
                        let gone = remove(&merge.group, path, *size, now, false)?;
                        actions.push(Action::Remove(gone));
                        report.files_before += 1;
                        report.bytes_before += size;
                    }
                    report.files_after += 1;
                    report.bytes_after += merge.added.size.unsigned_abs();
                    actions.push(Action::Add(merge.added.clone()));
                }
                if self.commit("OPTIMIZE", actions).await? == Outcome::VersionTaken {
                    continue;
                }
                report.version = Some(self.refresh().await?.version());
            }
            let verified = OptimizeVerified {
                table_id: self.snapshot().table_id().to_owned(),
                generation: self.generation(),
                version: self.snapshot().version(),
            };
            return Ok((report, verified));
        }
        Err(self.contention())
    }

    /// Deletes files that nobody can need any more.
    ///
    /// delta-rs selects the candidates: files that were replaced longer ago
    /// than the retention of the table, and files that are not in the log.
    /// Its own deletion is not used, because it commits to the log without
    /// the ownership check. From the candidates stay
    ///
    /// - files of versions that are protected here, by the lease of a reader
    ///   or subscriber in any process, or by an edition (see [`crate::lease`]);
    /// - explicitly protected paths;
    /// - unpublished files of attempts that can still submit them;
    /// - the files of transactions that may still take effect, because the
    ///   outcome of their commit is not known, whoever sent it;
    /// - every object whose path was not made by this library.
    ///
    /// All of this and the ownership are checked once more after the files were
    /// announced, and only announced files are deleted. A writer that comes even
    /// later loses nothing: its lease exists before its first file.
    pub async fn vacuum(
        &mut self,
        optimized: &OptimizeVerified,
        options: &VacuumOptions,
    ) -> Result<VacuumReport> {
        self.check_generation(optimized.generation)?;
        let storage = self.storage().clone();
        let stream = *self.snapshot().stream();
        // Files of an edition are not even announced, otherwise its readers
        // would be turned away during every cleaning up. What attempts have left
        // behind is removed here, also when there is no file to delete.
        let protected = storage.protected(&stream, self.writer()).await?;
        let (_, sizes, report) = self.deletable(protected, optimized, options).await?;
        if sizes.is_empty() {
            return Ok(report);
        }
        // Readers that come after this announcement avoid its files, and the
        // pins of all others can be seen (see the module `lease`).
        storage.settle_releases().await?;
        let announced = sizes.keys().cloned().collect();
        let cleanup = storage.announce_cleanup(&stream, announced).await?;
        let protected = cleanup.protected().await?;
        let report = self
            .delete_unprotected(&cleanup, protected, optimized, &sizes, options)
            .await?;
        cleanup.finish().await?;
        Ok(report)
    }

    async fn delete_unprotected(
        &mut self,
        cleanup: &Cleanup,
        protected: Protected,
        optimized: &OptimizeVerified,
        announced: &BTreeMap<String, u64>,
        options: &VacuumOptions,
    ) -> Result<VacuumReport> {
        let (snapshot, sizes, mut report) = self.deletable(protected, optimized, options).await?;
        for (path, size) in sizes {
            // A file that became old enough or lost its writer meanwhile was not
            // announced.
            if !announced.contains_key(&path) {
                continue;
            }
            let object = snapshot.storage().table_object(snapshot.stream(), &path);
            cleanup.delete(&object).await?;
            report.bytes += size;
            report.deleted.push(path);
        }
        Ok(report)
    }

    /// Reads the latest version, which has to be later than what is protected
    /// otherwise. Returns it with the files that may be deleted, their sizes, and
    /// a report about those that may not.
    async fn deletable(
        &mut self,
        protected: Protected,
        optimized: &OptimizeVerified,
        options: &VacuumOptions,
    ) -> Result<(Snapshot<K>, BTreeMap<String, u64>, VacuumReport)> {
        // Maintenance ends with its writer, as publications do. Its own files
        // would stay in flight for good, and nobody would hear of it.
        self.check_writer()?;
        // Another coordinator may have taken over since the last look.
        let snapshot = self.refresh().await?.clone();
        if snapshot.table_id() != optimized.table_id {
            return Err(Error::IdentityMismatch {
                stream: *snapshot.stream(),
                reason: format!(
                    "the OPTIMIZE step was done for table {}, not {}",
                    optimized.table_id,
                    snapshot.table_id()
                ),
            });
        }
        if snapshot.version() < optimized.version {
            return Err(Error::UnknownOutcome(format!(
                "version {} of the OPTIMIZE step is not found, cleaning up has to wait",
                optimized.version
            )));
        }
        let unsettled = protected
            .unsettled(snapshot.storage(), snapshot.version())
            .await?;
        // The latest version keeps its own files, and no later one is known.
        let keep: Vec<u64> = options
            .protected_versions
            .union(&protected.versions)
            .copied()
            .filter(|version| *version < snapshot.version())
            .collect();
        let removed = candidates(&snapshot, &keep, VacuumMode::Lite).await?;
        let unpublished = candidates(&snapshot, &keep, VacuumMode::Full).await?;
        let sizes = list_table(&snapshot).await?;
        let mut report = VacuumReport {
            pinned_versions: protected.versions,
            ..VacuumReport::default()
        };
        let mut deletable = BTreeMap::new();
        for path in removed.union(&unpublished) {
            let (Some(size), Some((_, attempt))) = (sizes.get(path), parse_path(path)) else {
                continue;
            };
            if options.protected_paths.contains(path) {
                continue;
            }
            let has_ended = match attempt.writer {
                None => {
                    attempt.generation < self.generation()
                        || attempt.generation == self.generation()
                            && options.ended_attempts.contains(&attempt)
                }
                Some(writer) if writer == self.writer() => {
                    options.ended_attempts.contains(&attempt)
                }
                Some(writer) => !protected.writers.contains(&writer),
            };
            if unsettled.contains(path) || !removed.contains(path) && !has_ended {
                report.in_flight.push(path.clone());
                continue;
            }
            deletable.insert(path.clone(), *size);
        }
        Ok((snapshot, deletable, report))
    }

    /// Writes a Delta checkpoint when the last one is `interval` versions old.
    pub async fn checkpoint(&mut self, interval: u64) -> Result<Option<u64>> {
        let snapshot = self.refresh().await?.clone();
        let hint = self
            .storage()
            .table_object(snapshot.stream(), "_delta_log/_last_checkpoint");
        let last = match self.storage().object_store().get(&hint).await {
            Ok(object) => {
                let hint: serde_json::Value = serde_json::from_slice(&object.bytes().await?)?;
                hint["version"].as_u64().unwrap_or(0)
            }
            Err(object_store::Error::NotFound { .. }) => 0,
            Err(error) => return Err(error.into()),
        };
        if snapshot.version() < last.saturating_add(interval.max(1)) {
            return Ok(None);
        }
        deltalake::checkpoints::create_checkpoint(&snapshot.delta(), None).await?;
        let name = format!("_delta_log/{:020}.checkpoint.parquet", snapshot.version());
        let checkpoint = self.storage().table_object(snapshot.stream(), &name);
        self.storage().persist([checkpoint, hint]).await?;
        Ok(Some(snapshot.version()))
    }
}

/// The entry that takes a file out of the latest version. `data_change` tells
/// Delta readers whether rows change with it.
pub(crate) fn remove(
    group: &FileGroup,
    path: &str,
    size: u64,
    now: i64,
    data_change: bool,
) -> Result<Remove> {
    let values = match group {
        FileGroup::Data(physical) => partition_values(KIND_DATA, physical.as_deref()),
        FileGroup::Service => partition_values(KIND_SERVICE, None),
    };
    Ok(Remove {
        path: path.to_owned(),
        data_change,
        deletion_timestamp: Some(now),
        extended_file_metadata: Some(true),
        partition_values: Some(values),
        size: Some(i64::try_from(size).map_err(|_| Error::corrupt(path, "too large"))?),
        tags: None,
        deletion_vector: None,
        base_row_id: None,
        default_row_commit_version: None,
    })
}

#[derive(Debug)]
struct WallClock(Arc<dyn Clock>);

impl VacuumClock for WallClock {
    fn current_timestamp_millis(&self) -> i64 {
        self.0.wall_millis()
    }
}

/// What delta-rs would delete, as paths inside the table.
async fn candidates<K: DurableKey>(
    snapshot: &Snapshot<K>,
    keep_versions: &[u64],
    mode: VacuumMode,
) -> Result<BTreeSet<String>> {
    let clock = Arc::new(WallClock(Arc::clone(snapshot.storage().clock())));
    let (_, metrics) = snapshot
        .delta()
        .vacuum()
        .with_mode(mode)
        .with_dry_run(true)
        .with_keep_versions(keep_versions)
        .with_clock(clock)
        .await?;
    Ok(metrics.files_deleted.into_iter().collect())
}

/// The objects of the table directory and their sizes.
async fn list_table<K: DurableKey>(snapshot: &Snapshot<K>) -> Result<HashMap<String, u64>> {
    let storage = snapshot.storage();
    let root = storage.layout().table(snapshot.stream());
    let objects: Vec<_> = storage
        .object_store()
        .list(Some(&root))
        .try_collect()
        .await?;
    Ok(objects
        .into_iter()
        .filter_map(|object| {
            let inside: object_store::path::Path = object.location.prefix_match(&root)?.collect();
            Some((inside.to_string(), object.size))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: u64 = 160;

    fn candidate(path: &str, size: u64) -> Candidate {
        let publish = PublishConfig::new(TARGET, 0).unwrap();
        Candidate::new(path, size, 0, Some(0), &publish)
    }

    fn new_name(origin: Origin) -> String {
        new_service_path(
            origin,
            Attempt {
                generation: 1,
                attempt: 1,
                writer: None,
            },
        )
    }

    /// Files in key order, named by their position.
    fn sized(sizes: &[u64]) -> Vec<Candidate> {
        let files = sizes.iter().enumerate();
        files
            .map(|(i, size)| candidate(&i.to_string(), *size))
            .collect()
    }

    #[test]
    fn only_files_that_follow_each_other_are_merged() {
        let merges = |sizes: &[u64]| neighbours_together(&sized(sizes), TARGET);
        // The first has room for the last two, but full files lie between.
        assert_eq!(merges(&[100, 160, 170, 10, 20]), [["3", "4"]]);
        // So does a file that is not full and only leaves no room.
        assert_eq!(merges(&[10, 20, 155, 10, 20]), [["0", "1"], ["3", "4"]]);
        assert!(merges(&[10, 160, 10]).is_empty());
        assert_eq!(merges(&[80, 80, 80, 81]), [["0", "1"]]);

        // Service files have no order that matters, and few is best.
        let service = fit_together(&sized(&[100, 160, 170, 10, 20]), TARGET);
        assert_eq!(service, [["0", "3", "4"]]);
    }

    #[test]
    fn a_key_separates_the_rows_before_it_from_the_others() {
        let keys = [20, 10];
        let sides = [(0, 9), (10, 10), (11, 19), (20, 25)].map(|(a, b)| side(&keys, &a, &b));
        assert_eq!(sides, [Some(0), Some(1), Some(1), Some(2)]);
        for (first, last) in [(9, 10), (19, 20), (0, 30)] {
            assert_eq!(side(&keys, &first, &last), None);
        }
        assert_eq!(side(&[], &0, &30), Some(0));

        // A repeated key changes nothing, and the ends of the range are keys too.
        let keys = [10, 20, 10];
        assert_eq!(side(&keys, &10, &19), side(&keys, &11, &12));
        assert_ne!(side(&keys, &0, &9), side(&keys, &10, &19));
        assert_eq!(side(&keys, &9, &10), None);
        let ends = [i64::MIN, i64::MAX];
        assert_eq!(side(&ends, &i64::MIN, &(i64::MAX - 1)), Some(1));
        assert_eq!(side(&ends, &i64::MAX, &i64::MAX), Some(2));
        assert_eq!(side(&ends, &0, &i64::MAX), None);
    }

    /// The first two fit together and hold no new small file. The third is one,
    /// and fits to the second alone.
    #[test]
    fn a_new_small_file_beside_a_bin_without_one_starts_a_cycle() {
        const DAY: i64 = 24 * 60 * 60 * 1000;
        use Origin::{Optimize, Publish};
        let config = MaintenanceConfig::<i64>::default();
        for pattern in [
            [(80, Publish), (80, Publish), (10, Publish), (160, Publish)],
            [(90, Publish), (60, Optimize), (20, Publish), (160, Publish)],
        ] {
            let state = |times: usize, now| {
                let files: Vec<_> = std::iter::repeat_n(pattern, times)
                    .flatten()
                    .map(|(size, origin)| candidate(&new_name(origin), size))
                    .collect();
                let merges = neighbours_together(&files, TARGET);
                let expected: Vec<_> = files
                    .chunks(4)
                    .map(|chunk| vec![chunk[1].path.clone(), chunk[2].path.clone()])
                    .collect();
                assert_eq!(merges, expected);
                group_state(&files, merges, &config, DAY, now)
            };
            let many = state(32, 0);
            assert_eq!(
                (many.trigger, many.merges.len()),
                (Some(Trigger::Count), 32)
            );
            assert_eq!(state(31, DAY - 1).trigger, None);
            let one = state(1, DAY);
            assert_eq!((one.trigger, one.merges.len()), (Some(Trigger::Age), 1));
        }

        // A bin that starts a cycle by itself keeps its files.
        let merges = neighbours_together(&sized(&[70, 80, 20, 160]), TARGET);
        assert_eq!(merges, [["0", "1"]]);
        // So does one on the other side of a separating key.
        let mut files = sized(&[80, 80, 10, 160]);
        files[2].side = Some(1);
        files[3].side = Some(1);
        assert_eq!(neighbours_together(&files, TARGET), [["0", "1"]]);
    }

    struct Stored {
        keys: (i64, i64),
        path: String,
        size: u64,
    }

    fn covering(files: &[Stored], key: i64) -> usize {
        let covers = |file: &&Stored| file.keys.0 <= key && key <= file.keys.1;
        files.iter().filter(covers).count()
    }

    #[test]
    fn repeated_merges_end_and_need_thirty_two_files_each() {
        const FILES: i64 = 4000;
        // More than there are files, so every file has another smallest key.
        const SPAN: i64 = 5000;
        let publish = PublishConfig::new(TARGET, 0).unwrap();
        let config = MaintenanceConfig::<i64>::default();
        let plan = |files: &mut Vec<Stored>| {
            files.sort_by(|a, b| (a.keys.0, &a.path).cmp(&(b.keys.0, &b.path)));
            let listed = files.iter().map(|file| candidate(&file.path, file.size));
            let listed: Vec<_> = listed.collect();
            let merges = neighbours_together(&listed, TARGET);
            group_state(&listed, merges, &config, i64::MAX, 0)
        };
        let is_new_small = |file: &Stored| {
            let (origin, _) = parse_path(&file.path).unwrap();
            origin == Origin::Publish && publish.is_small_file(file.size)
        };

        let mut files: Vec<Stored> = Vec::new();
        let mut random = 1_u64;
        let mut next = |below: u64| {
            random = random
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (random >> 33) % below
        };
        let (mut cycles, mut small, mut left_alone) = (0, 0, 0);
        for arrival in 0..FILES {
            // Every fifth comes late, up to all the time that has passed.
            let late = if next(5) == 0 {
                next(arrival as u64 + 1)
            } else {
                0
            };
            let start = SPAN * (arrival - late as i64) + arrival;
            files.push(Stored {
                keys: (start, start + SPAN - 1),
                path: new_name(Origin::Publish),
                size: if next(4) == 0 { TARGET } else { 1 + next(100) },
            });
            small += usize::from(is_new_small(files.last().unwrap()));
            let state = plan(&mut files);
            if state.merges.is_empty() {
                continue;
            }
            cycles += 1;
            let before: Vec<_> = (0..FILES).map(|at| covering(&files, SPAN * at)).collect();
            let mut consumed = 0;
            for paths in &state.merges {
                let (parts, others): (Vec<_>, Vec<_>) = files
                    .into_iter()
                    .partition(|file| paths.contains(&file.path));
                files = others;
                consumed += parts.iter().filter(|part| is_new_small(part)).count();
                files.push(Stored {
                    keys: (
                        parts.iter().map(|part| part.keys.0).min().unwrap(),
                        parts.iter().map(|part| part.keys.1).max().unwrap(),
                    ),
                    path: new_name(Origin::Optimize),
                    size: parts.iter().map(|part| part.size).sum(),
                });
            }
            assert!(consumed >= config.min_small_files, "{consumed} files");
            // No key lies in the range of more than one additional file.
            for (at, before) in (0..FILES).zip(before) {
                assert!(covering(&files, SPAN * at) <= before + 1);
            }
            // Without new files there is nothing more to do.
            assert!(plan(&mut files).merges.is_empty());
            let sizes: Vec<_> = files.iter().map(|file| file.size).collect();
            assert!(sizes.windows(2).all(|pair| pair[0] + pair[1] > TARGET));
            left_alone = files.iter().filter(|file| is_new_small(file)).count();
        }
        assert!(cycles > 10 && cycles * config.min_small_files <= small);
        // More of them than start a cycle, and still they started none.
        assert!(left_alone > config.min_small_files, "{left_alone} files");
    }
}
