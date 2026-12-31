//! One published version of a table: its files, coverage and descriptor.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use deltalake::kernel::Metadata;
use deltalake::table::state::DeltaTableState;
use deltalake::{DeltaTable, DeltaTableError};
use futures::{StreamExt as _, TryStreamExt as _};
use perper_core::identity::{Digest, LogicalPartitionId, LogicalStreamId};
use perper_core::interval::{ClosedRange, CoverageSet, Interval};

use crate::cache::Unrecorded;
use crate::catalog::DatasetDescriptor;
use crate::codec::{DurableKey, parse_digest};
use crate::error::{Error, Result};
use crate::file_index::FileIndex;
use crate::files::{DataFile, SHA256_TAG, read_service};
use crate::lease::VersionPin;
use crate::schema::{DatasetSchema, KIND_COLUMN, KIND_DATA, KIND_SERVICE, PHYSICAL_COLUMN};
use crate::service::{CoverageRecord, FactRecord, Facts, InputRef, RevisionRecord, ServiceRecord};
use crate::storage::Storage;

pub(crate) const STREAM_KEY: &str = "perper.logicalStreamId";
pub(crate) const GENERATION_KEY: &str = "perper.generation";
pub(crate) const COORDINATOR_KEY: &str = "perper.coordinatorId";
pub(crate) const SCHEMA_KEY: &str = "perper.arrowSchema";
pub(crate) const KEY_COLUMN_KEY: &str = "perper.keyColumn";
pub(crate) const RETENTION_KEY: &str = "delta.deletedFileRetentionDuration";

/// The retention Delta assumes for a table without the setting.
pub(crate) const DEFAULT_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How many files are fetched at the same time.
pub(crate) const FETCH_CONCURRENCY: usize = 16;

/// What the table metadata says about its owner and content.
#[derive(Clone, Debug)]
pub(crate) struct TableMeta {
    pub table_id: String,
    pub generation: u64,
    pub coordinator_id: String,
    pub schema: DatasetSchema,
    pub retention: Duration,
}

impl TableMeta {
    fn parse(metadata: &Metadata, retention: Duration, stream: &LogicalStreamId) -> Result<Self> {
        let values = metadata.configuration();
        let value = |key: &str| {
            values.get(key).ok_or_else(|| Error::IdentityMismatch {
                stream: *stream,
                reason: format!("the table metadata has no `{key}`"),
            })
        };
        let stored = value(STREAM_KEY)?;
        if parse_digest(stored) != Some(stream.0) {
            return Err(Error::IdentityMismatch {
                stream: *stream,
                reason: format!("the table belongs to stream `{stored}`"),
            });
        }
        Ok(Self {
            table_id: metadata.id().to_owned(),
            generation: value(GENERATION_KEY)?
                .parse()
                .map_err(|_| Error::corrupt(GENERATION_KEY, "not a number"))?,
            coordinator_id: value(COORDINATOR_KEY)?.clone(),
            schema: DatasetSchema::decode(value(SCHEMA_KEY)?, value(KEY_COLUMN_KEY)?)?,
            retention,
        })
    }
}

/// An active file as the log describes it.
#[derive(Clone, Debug)]
pub(crate) struct LoggedFile {
    pub path: String,
    pub size_bytes: u64,
    sha256: Option<Digest>,
    /// When the file was published, in milliseconds since the Unix epoch.
    pub published_at: i64,
    physical: Option<String>,
    stats: Option<String>,
}

/// A version without knowledge of the key type. Cheap to clone. It holds what
/// the log says and no client, so any storage can go on from it.
#[derive(Clone, Debug)]
pub(crate) struct RawTable {
    state: Option<DeltaTableState>,
    pub version: u64,
    pub meta: TableMeta,
    data: Arc<[LoggedFile]>,
    pub service: Arc<[LoggedFile]>,
    /// The JSON lines of every active service file.
    pub service_lines: Arc<HashMap<String, Arc<Vec<String>>>>,
}

impl RawTable {
    /// Loads the latest or the given version. `None` when no table exists.
    ///
    /// An older state of the same table makes the replay incremental.
    pub(crate) async fn load(
        storage: &Storage,
        stream: &LogicalStreamId,
        version: Option<u64>,
        previous: Option<&Self>,
    ) -> Result<Option<Self>> {
        let unavailable = |version, reason: String| Error::VersionUnavailable {
            stream: *stream,
            version,
            reason,
        };
        let log = storage.log_store(stream);
        // Opening an address without a log fails differently on every store,
        // so it is asked first.
        if previous.is_none() && !log.is_delta_table_location().await? {
            return match version {
                None => Ok(None),
                Some(version) => Err(unavailable(version, "no table exists".into())),
            };
        }
        let mut delta = DeltaTable::new(log);
        delta.state = previous.and_then(|previous| previous.state.clone());
        match version {
            None => delta.load().await?,
            Some(version) => match delta.load_version(version).await {
                Ok(()) => {}
                Err(DeltaTableError::ObjectStore { source }) => return Err(source.into()),
                Err(error) => return Err(unavailable(version, error.to_string())),
            },
        }
        let state = delta.snapshot()?;
        let loaded = state.version();
        if let Some(version) = version
            && version != loaded
        {
            return Err(unavailable(version, format!("the log ends at {loaded}")));
        }
        // A version never changes, but its log can have a new checkpoint.
        if let Some(previous) = previous
            && previous.version == loaded
        {
            return Ok(Some(Self {
                state: delta.state,
                ..previous.clone()
            }));
        }
        let retention = state
            .table_config()
            .deleted_file_retention_duration
            .unwrap_or(DEFAULT_RETENTION);
        let meta = TableMeta::parse(state.metadata(), retention, stream)?;

        let (mut data, mut service) = (Vec::new(), Vec::new());
        for view in state.log_data().iter() {
            // LogicalFileView has no public tag accessor in delta-rs 1.1.
            #[expect(deprecated, reason = "read Add.tags from the materialized snapshot")]
            let add = view.add_action();
            let path = add.path;
            let mut values = add.partition_values;
            let sha256 = add
                .tags
                .as_ref()
                .and_then(|tags| tags.get(SHA256_TAG))
                .map(|tag| {
                    tag.as_deref()
                        .and_then(parse_digest)
                        .ok_or_else(|| Error::corrupt(&path, "invalid SHA-256 tag"))
                })
                .transpose()?;
            let file = LoggedFile {
                size_bytes: u64::try_from(add.size)
                    .map_err(|_| Error::corrupt(&path, "a negative size"))?,
                published_at: add.modification_time,
                sha256,
                physical: values.remove(PHYSICAL_COLUMN).flatten(),
                stats: add.stats,
                path,
            };
            match values.remove(KIND_COLUMN).flatten().as_deref() {
                Some(KIND_DATA) => data.push(file),
                Some(KIND_SERVICE) => service.push(file),
                kind => {
                    return Err(Error::corrupt(file.path, format!("unknown kind {kind:?}")));
                }
            }
        }
        let known = previous.map(|previous| &previous.service_lines);
        let table_id = &meta.table_id;
        // Collected first: a stream over borrowed items would make the caller's
        // future impossible to spawn.
        let reads: Vec<_> = service
            .iter()
            .map(|file| async move {
                let lines = match known.and_then(|known| known.get(&file.path)) {
                    Some(lines) => Arc::clone(lines),
                    None => {
                        let local = fetch(
                            storage,
                            stream,
                            table_id,
                            loaded,
                            &file.path,
                            file.size_bytes,
                            file.sha256,
                            Unrecorded::Download,
                        )
                        .await?;
                        Arc::new(read_service(local, &file.path)?)
                    }
                };
                Ok::<_, Error>((file.path.clone(), lines))
            })
            .collect();
        let service_lines: HashMap<_, _> = futures::stream::iter(reads)
            .buffer_unordered(FETCH_CONCURRENCY)
            .try_collect()
            .await?;
        Ok(Some(Self {
            version: loaded,
            meta,
            data: data.into(),
            service: service.into(),
            service_lines: Arc::new(service_lines),
            state: delta.state,
        }))
    }

    /// Loads the latest version and replays only what is newer than this one.
    /// `None` when the table is gone.
    ///
    /// The replay trusts that the log goes on. Applied to the log of a table
    /// that was recreated at the address, it would mix the content of both, so
    /// such a table is loaded on its own.
    async fn load_newer(
        &self,
        storage: &Storage,
        stream: &LogicalStreamId,
    ) -> Result<Option<Self>> {
        let newer = Self::load(storage, stream, None, Some(self)).await;
        // Asked afterwards, so the replay is over before a later recreation.
        let found = Self::table_id_at_address(storage, stream).await?;
        if found.as_ref() == Some(&self.meta.table_id) {
            return newer;
        }
        Self::load(storage, stream, None, None).await
    }

    /// The id of the table whose creation begins the log at the address. `None`
    /// when the first entry is gone.
    pub(crate) async fn table_id_at_address(
        storage: &Storage,
        stream: &LogicalStreamId,
    ) -> Result<Option<String>> {
        let Some(entry) = storage.log_store(stream).read_commit_entry(0).await? else {
            return Ok(None);
        };
        for line in entry.split(|byte| *byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let action: serde_json::Value = serde_json::from_slice(line)?;
            if let Some(id) = action["metaData"]["id"].as_str() {
                return Ok(Some(id.to_owned()));
            }
        }
        Ok(None)
    }

    /// Drops the state of delta-rs, which takes far more memory than the rest.
    /// A reader needs it only to go on to a newer version without the whole log.
    pub(crate) fn drop_state(&mut self) {
        self.state = None;
    }

    pub(crate) fn has_state(&self) -> bool {
        self.state.is_some()
    }

    /// About how much memory it takes.
    pub(crate) fn estimated_bytes(&self) -> u64 {
        let text = |text: &Option<String>| text.as_ref().map_or(0, String::len);
        let files = self.data.iter().chain(self.service.iter());
        let texts = files.map(|file| file.path.len() + text(&file.physical) + text(&file.stats));
        let (texts, files) = (texts.sum::<usize>(), self.data.len() + self.service.len());
        let lines: usize = self.lines().map(|(_, line)| line.len() + 48).sum();
        // The sizes were measured with tables of 2 and of 61 columns.
        let columns = self.meta.schema.arrow().fields().len();
        let own = texts + files * 256 + lines + 32_768 + columns * 512;
        let state = match self.state {
            Some(_) => files * (12_288 + columns * 192),
            None => 0,
        };
        (own + state) as u64
    }

    /// The paths of all active files.
    pub(crate) fn paths(&self) -> impl Iterator<Item = &str> {
        let files = self.data.iter().chain(self.service.iter());
        files.map(|file| file.path.as_str())
    }

    pub(crate) fn lines(&self) -> impl Iterator<Item = (&str, &str)> {
        self.service_lines
            .iter()
            .flat_map(|(path, lines)| lines.iter().map(move |line| (path.as_str(), line.as_str())))
    }

    /// The descriptor, which exists since the first publication of coverage.
    /// It needs no knowledge of the key type.
    pub(crate) fn descriptor(&self) -> Result<Option<DatasetDescriptor>> {
        #[derive(serde::Deserialize)]
        struct Tag {
            r#type: String,
        }
        for (path, line) in self.lines() {
            let tag: Tag =
                serde_json::from_str(line).map_err(|error| Error::corrupt(path, error))?;
            if tag.r#type == "dataset" {
                return Ok(Some(serde_json::from_str(line)?));
            }
        }
        Ok(None)
    }
}

/// A local copy of an active file of the given version.
#[expect(clippy::too_many_arguments, reason = "both kinds of files share it")]
async fn fetch(
    storage: &Storage,
    stream: &LogicalStreamId,
    table_id: &str,
    version: u64,
    path: &str,
    size_bytes: u64,
    sha256: Option<Digest>,
    unrecorded: Unrecorded,
) -> Result<File> {
    let object = storage.table_object(stream, path);
    match storage
        .fetch_parquet(table_id, &object, size_bytes, sha256, unrecorded)
        .await
    {
        Err(Error::ObjectStore(object_store::Error::NotFound { .. })) => {
            Err(Error::VersionUnavailable {
                stream: *stream,
                version,
                reason: format!("{path} was removed from the store"),
            })
        }
        result => result,
    }
}

/// Which coverage answers a question.
#[derive(Clone, Debug, Default)]
pub struct Requirement {
    /// The logical partitions that all have to be covered.
    pub partitions: Vec<LogicalPartitionId>,
    /// The input versions the results must have been computed from, by role.
    /// Roles that are not mentioned are not checked.
    pub input_versions: BTreeMap<String, u64>,
}

impl Requirement {
    /// All of the given partitions, computed from any input version.
    pub fn partitions<P: Into<String>>(names: impl IntoIterator<Item = P>) -> Self {
        Self {
            partitions: names
                .into_iter()
                .map(|name| LogicalPartitionId(name.into()))
                .collect(),
            input_versions: BTreeMap::new(),
        }
    }

    pub(crate) fn accepts<K>(&self, inputs: &BTreeMap<String, InputRef<K>>) -> bool {
        self.input_versions.iter().all(|(role, version)| {
            let input = inputs.get(role);
            input.is_some_and(|input| input.version == *version)
        })
    }
}

/// One immutable version of a dataset.
///
/// While a snapshot from [`crate::reader::History`] is alive, no process
/// removes files it needs (see [`crate::lease`]).
#[derive(Clone, Debug)]
pub struct Snapshot<K>(Arc<SnapshotInner<K>>);

#[derive(Debug)]
struct SnapshotInner<K> {
    storage: Storage,
    stream: LogicalStreamId,
    raw: RawTable,
    files: Vec<(DataFile<K>, i64)>,
    /// Finds `files` by key, made when it is first needed.
    file_index: OnceLock<FileIndex>,
    descriptor: Option<DatasetDescriptor>,
    coverage: Vec<CoverageRecord<K>>,
    /// The merged intervals of `coverage`, made when they are first needed.
    merged: OnceLock<BTreeMap<LogicalPartitionId, CoverageSet<K>>>,
    revisions: Vec<RevisionRecord<K>>,
    facts: BTreeMap<String, String>,
    pin: Option<VersionPin>,
}

impl<K: DurableKey> Snapshot<K> {
    pub(crate) async fn load(
        storage: &Storage,
        stream: &LogicalStreamId,
        version: Option<u64>,
        previous: Option<&Self>,
    ) -> Result<Option<Self>> {
        let previous = previous.map(|snapshot| &snapshot.0.raw);
        match RawTable::load(storage, stream, version, previous).await? {
            Some(raw) => Self::from_raw(storage, stream, raw, None).map(Some),
            None => Ok(None),
        }
    }

    /// Like [`Snapshot::load`], and keeps the files from being vacuumed.
    pub(crate) async fn load_pinned(
        storage: &Storage,
        stream: &LogicalStreamId,
        version: Option<u64>,
    ) -> Result<Option<Self>> {
        let Some((raw, pin)) = storage.load_pinned(stream, version).await? else {
            return Ok(None);
        };
        Self::from_raw(storage, stream, raw, Some(pin)).map(Some)
    }

    /// A version for a reader without a pin, see [`Storage::load_unpinned`].
    pub(crate) async fn load_unpinned(
        storage: &Storage,
        stream: &LogicalStreamId,
        version: Option<u64>,
    ) -> Result<Option<Self>> {
        match storage.load_unpinned(stream, version).await? {
            Some(raw) => Self::from_raw(storage, stream, raw, None).map(Some),
            None => Ok(None),
        }
    }

    /// The latest version, replayed from this one, for a reader that uses
    /// `storage`. `None` when the table is gone.
    ///
    /// Without a newer version it is this snapshot, unless it lacks the
    /// protection that is asked for.
    pub(crate) async fn refresh(&self, storage: &Storage, pinned: bool) -> Result<Option<Self>> {
        let stream = self.stream();
        // This state and its lease belong to the store they were read from.
        if !storage.is_same(self.storage()) {
            return if pinned {
                Self::load_pinned(storage, stream, None).await
            } else {
                Self::load(storage, stream, None, None).await
            };
        }
        let Some(raw) = self.raw().load_newer(storage, stream).await? else {
            return Ok(None);
        };
        if (raw.version, &raw.meta.table_id) == (self.version(), &self.raw().meta.table_id) {
            let is_protected = match &self.0.pin {
                Some(pin) => pinned && pin.is_held().await?,
                None => !pinned,
            };
            if is_protected {
                return Ok(Some(self.clone()));
            }
        }
        let pin = if pinned {
            Some(storage.pin(stream, &raw).await?)
        } else {
            None
        };
        Self::from_raw(storage, stream, raw, pin).map(Some)
    }

    fn from_raw(
        storage: &Storage,
        stream: &LogicalStreamId,
        raw: RawTable,
        pin: Option<VersionPin>,
    ) -> Result<Self> {
        let schema = &raw.meta.schema;
        // Checks that the caller reads the key as the type it was written in.
        DatasetSchema::new::<K>(Arc::clone(schema.arrow()), schema.key_column()).map_err(
            |error| Error::IdentityMismatch {
                stream: *stream,
                reason: error.to_string(),
            },
        )?;
        let files = raw
            .data
            .iter()
            .map(|file| {
                let data = DataFile::from_log(
                    file.path.clone(),
                    file.physical.clone(),
                    file.size_bytes,
                    file.sha256,
                    file.stats.as_deref(),
                    schema,
                )?;
                Ok((data, file.published_at))
            })
            .collect::<Result<_>>()?;
        let (mut descriptor, mut coverage, mut revisions) = (None, Vec::new(), Vec::new());
        let mut facts = Vec::new();
        for (path, line) in raw.lines() {
            match serde_json::from_str(line).map_err(|error| Error::corrupt(path, error))? {
                ServiceRecord::Dataset(record) => descriptor = Some(record),
                ServiceRecord::Coverage(record) => coverage.push(record),
                ServiceRecord::Revision(record) => revisions.push(record),
                ServiceRecord::Fact(record) => facts.push(record),
            }
        }
        coverage.sort_by(|a: &CoverageRecord<K>, b| {
            (&a.part.partition, a.version)
                .cmp(&(&b.part.partition, b.version))
                .then_with(|| a.part.interval.cmp_start(&b.part.interval))
        });
        revisions.sort_by_key(|record: &RevisionRecord<K>| record.version);
        // One version has at most one record of a name.
        facts.sort_by_key(|record: &FactRecord| record.version);
        let mut last: BTreeMap<String, Option<String>> = BTreeMap::new();
        for record in facts {
            last.insert(record.name, record.value);
        }
        let facts = last
            .into_iter()
            .filter_map(|(name, value)| Some((name, value?)))
            .collect();
        Ok(Self(Arc::new(SnapshotInner {
            storage: storage.clone(),
            stream: *stream,
            raw,
            files,
            file_index: OnceLock::new(),
            descriptor,
            coverage,
            merged: OnceLock::new(),
            revisions,
            facts,
            pin,
        })))
    }

    pub(crate) fn raw(&self) -> &RawTable {
        &self.0.raw
    }

    pub(crate) fn storage(&self) -> &Storage {
        &self.0.storage
    }

    /// The table of delta-rs in this version.
    pub(crate) fn delta(&self) -> DeltaTable {
        let mut delta = DeltaTable::new(self.storage().log_store(self.stream()));
        delta.state = self.raw().state.clone();
        delta
    }

    /// The stream the table belongs to.
    pub fn stream(&self) -> &LogicalStreamId {
        &self.0.stream
    }

    /// The version of the table.
    pub fn version(&self) -> u64 {
        self.0.raw.version
    }

    /// The Delta table id. A table recreated at the same address has another.
    pub fn table_id(&self) -> &str {
        &self.0.raw.meta.table_id
    }

    /// The coordinator generation that owns the table in this version.
    pub fn generation(&self) -> u64 {
        self.0.raw.meta.generation
    }

    /// The declared columns.
    pub fn schema(&self) -> &DatasetSchema {
        &self.0.raw.meta.schema
    }

    /// How long replaced files are kept.
    pub fn retention(&self) -> Duration {
        self.0.raw.meta.retention
    }

    /// The descriptor. Absent before the first publication of coverage.
    pub fn descriptor(&self) -> Option<&DatasetDescriptor> {
        self.0.descriptor.as_ref()
    }

    /// Checks that the store still has every file of this version. Loading it
    /// needs only the log and the service files, or copies of them.
    pub async fn check_files(&self) -> Result<()> {
        let inner = &self.0;
        inner.storage.check_files(&inner.stream, &inner.raw).await
    }

    /// The published parts, by partition and version.
    pub fn coverage_records(&self) -> &[CoverageRecord<K>] {
        &self.0.coverage
    }

    /// The active data files and when they were published, in milliseconds
    /// since the Unix epoch.
    pub fn files(&self) -> &[(DataFile<K>, i64)] {
        &self.0.files
    }

    /// The active data files that can hold rows of the given partitions with
    /// keys between two keys, both included, in the order of the version.
    pub(crate) fn files_between(
        &self,
        partitions: &[String],
        first: &K,
        last: &K,
    ) -> Vec<&DataFile<K>> {
        let files = self.files();
        let index = self.0.file_index.get_or_init(|| FileIndex::new(files));
        index.between(files, partitions, first, last)
    }

    /// The logical partitions with any coverage.
    pub fn partitions(&self) -> BTreeSet<LogicalPartitionId> {
        self.0
            .coverage
            .iter()
            .map(|record| record.part.partition.clone())
            .collect()
    }

    /// What is covered in one partition, from any input version.
    pub fn coverage(&self, partition: &LogicalPartitionId) -> CoverageSet<K> {
        self.accepted_coverage(partition, &Requirement::default())
            .into_owned()
    }

    /// The coverage of every partition, from any input version.
    fn merged_coverage(&self) -> &BTreeMap<LogicalPartitionId, CoverageSet<K>> {
        self.0.merged.get_or_init(|| {
            // The records are sorted by partition.
            self.0
                .coverage
                .chunk_by(|one, next| one.part.partition == next.part.partition)
                .map(|records| {
                    let intervals = records.iter().map(|record| record.part.interval.clone());
                    (records[0].part.partition.clone(), intervals.collect())
                })
                .collect()
        })
    }

    /// What is covered in one partition by parts that meet the requirement.
    pub(crate) fn accepted_coverage(
        &self,
        partition: &LogicalPartitionId,
        requirement: &Requirement,
    ) -> Cow<'_, CoverageSet<K>> {
        if requirement.input_versions.is_empty() {
            return match self.merged_coverage().get(partition) {
                Some(coverage) => Cow::Borrowed(coverage),
                None => Cow::Owned(CoverageSet::new()),
            };
        }
        let records = self.0.coverage.iter();
        let accepted = records
            .filter(|record| record.part.partition == *partition)
            .filter(|record| requirement.accepts(&record.part.inputs))
            .map(|record| record.part.interval.clone());
        // Late rows leave the records of coverage as they are.
        let refused = self.keys_with_refused_rows(partition, requirement);
        let coverage = accepted.flat_map(|interval| refused.uncovered_within(&interval));
        Cow::Owned(coverage.collect())
    }

    /// The maximal intervals of `query` that are missing in at least one of
    /// the required partitions. Reads service records only, never rows.
    pub fn find_gaps(
        &self,
        query: &ClosedRange<K>,
        requirement: &Requirement,
    ) -> Result<Vec<Interval<K>>> {
        let target = parse_range(query)?;
        if requirement.partitions.is_empty() {
            return Err(Error::InvalidInput("no partition is required".into()));
        }
        let gaps: CoverageSet<K> = requirement
            .partitions
            .iter()
            .flat_map(|partition| {
                self.accepted_coverage(partition, requirement)
                    .uncovered_within(&target)
            })
            .collect();
        Ok(gaps.intervals().to_vec())
    }

    /// The revisions published after `version`, oldest first.
    pub fn revisions_since(&self, version: u64) -> &[RevisionRecord<K>] {
        let first = self
            .0
            .revisions
            .partition_point(|record| record.version <= version);
        &self.0.revisions[first..]
    }

    /// The facts that hold in this version, by name.
    pub fn facts(&self) -> &BTreeMap<String, String> {
        &self.0.facts
    }

    /// Those of the given facts that do not hold yet.
    pub(crate) fn new_facts(&self, facts: &Facts) -> Vec<FactRecord> {
        facts
            .iter()
            .filter(|(name, value)| self.0.facts.get(*name) != value.as_ref())
            .map(|(name, value)| FactRecord {
                version: self.version() + 1,
                name: name.clone(),
                value: value.clone(),
            })
            .collect()
    }

    /// A local copy of an active data file.
    pub(crate) async fn fetch_data(
        &self,
        file: &DataFile<K>,
        unrecorded: Unrecorded,
    ) -> Result<File> {
        let fetched = fetch(
            &self.0.storage,
            &self.0.stream,
            self.table_id(),
            self.version(),
            &file.path,
            file.size_bytes,
            file.sha256,
            unrecorded,
        )
        .await;
        match (fetched, self.0.pin.as_ref().and_then(VersionPin::lapsed)) {
            (
                Err(Error::VersionUnavailable {
                    stream,
                    version,
                    reason,
                }),
                Some(lapsed),
            ) => Err(Error::VersionUnavailable {
                stream,
                version,
                reason: format!("{reason}; {lapsed}"),
            }),
            (fetched, _) => fetched,
        }
    }
}

pub(crate) fn parse_range<K: DurableKey>(range: &ClosedRange<K>) -> Result<Interval<K>> {
    range
        .to_interval()
        .map_err(|error| Error::InvalidRange(error.to_string()))
}
