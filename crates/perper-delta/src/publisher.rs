//! The single owner of a table and everything it commits (spec §5.1, §5.2).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use deltalake::kernel::{Action, Metadata, MetadataExt as _, Protocol, new_metadata};
use object_store::ObjectStoreExt as _;
use perper_core::identity::{LogicalPartitionId, LogicalStreamId, PublishConfig};
use perper_core::interval::{CoverageSet, Interval, StreamKey};
use serde_json::json;
use uuid::Uuid;

use crate::catalog::{CatalogCopy, DatasetDefinition};
use crate::clock::{Deadline, bound_by};
use crate::codec::DurableKey;
use crate::commit::{Outcome, Transaction, persist_version};
use crate::error::{Error, Result};
use crate::files::{
    DataFile, FileWriter, LocalFile, Origin, encode_service_lines, new_service_path, parse_path,
    service_add, service_lines, sort_for_upload,
};
use crate::lease::{WriterId, WriterLease};
use crate::receipts::PartDigests;
use crate::rows::{RowSetDigest, take_rows};
use crate::schema::{KIND_COLUMN, PHYSICAL_COLUMN};
use crate::service::{Attempt, CoverageRecord, Facts, Part, ServiceRecord, input_versions};
use crate::storage::Storage;
use crate::table::{
    COORDINATOR_KEY, DEFAULT_RETENTION, GENERATION_KEY, KEY_COLUMN_KEY, RETENTION_KEY, Requirement,
    SCHEMA_KEY, STREAM_KEY, Snapshot,
};
use crate::terms::Terms;
use crate::writer::{Submission, slice_rows};

/// How a coordinator publishes.
#[derive(Clone, Debug)]
pub struct PublisherConfig {
    /// The name of the coordinator, recorded in the table.
    pub coordinator_id: String,
    /// The target size for files that have to be rebuilt.
    pub publish: PublishConfig,
    /// How long replaced files stay readable. Stored in the table.
    pub retention: Duration,
    /// How many versions to try when other transactions keep winning.
    pub max_commit_attempts: usize,
}

impl PublisherConfig {
    /// The defaults: retention of seven days and ten attempts.
    pub fn new(coordinator_id: impl Into<String>) -> Self {
        Self {
            coordinator_id: coordinator_id.into(),
            publish: PublishConfig::default(),
            retention: DEFAULT_RETENTION,
            max_commit_attempts: 10,
        }
    }
}

/// What became of one submitted interval.
#[derive(Clone, Debug, PartialEq)]
pub enum PartOutcome<K> {
    /// Published by this call.
    Published {
        /// The version that made it visible.
        version: u64,
    },
    /// An earlier transaction had published the same content. This is how a
    /// commit with a lost answer is recognized.
    AlreadyPublished,
    /// A part of it was already there with the same content, and only these
    /// remaining intervals were added.
    Completed {
        /// The version that made the rest visible.
        version: u64,
        /// What was added.
        added: Vec<Interval<K>>,
    },
}

/// The result of a publication.
#[derive(Debug)]
#[must_use = "a rejected submission is only reported here"]
pub struct PublishReport<K> {
    /// The latest known version of the table.
    pub version: u64,
    /// One entry per submission, with one outcome per part. A rejected
    /// submission changed nothing.
    pub submissions: Vec<Result<Vec<PartOutcome<K>>>>,
}

/// What a publisher has done since it took the table over.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PublisherStats {
    /// Committed transactions, the takeover not counted.
    pub commits: u64,
    /// Commits that were repeated, because another transaction was faster.
    pub lost_races: u64,
    /// The files the transactions added.
    pub files_written: u64,
    /// The size of these files.
    pub bytes_written: u64,
    /// How long all the commits took, also those that were repeated.
    pub commit_nanos: u64,
    /// The last committed transaction.
    pub last: Option<TransactionStats>,
}

/// One committed transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransactionStats {
    /// What it did, as recorded in the table.
    pub operation: &'static str,
    /// The version it made.
    pub version: u64,
    /// The files it added.
    pub files: u64,
    /// The size of these files.
    pub bytes: u64,
    /// How long its commit took.
    pub nanos: u64,
}

/// The right to write one table, held by one coordinator generation.
#[derive(Debug)]
pub struct Publisher<K> {
    storage: Storage,
    writer: WriterLease,
    stream: LogicalStreamId,
    config: PublisherConfig,
    definition: DatasetDefinition,
    generation: u64,
    snapshot: Snapshot<K>,
    /// The version of a commit whose fate is not known yet.
    in_doubt: Option<u64>,
    catalog: CatalogCopy,
    stats: PublisherStats,
}

impl<K: DurableKey> Publisher<K> {
    /// Takes over the table, or creates it, under the next generation.
    ///
    /// From the moment the takeover is committed, every earlier generation is
    /// refused. A missing or stale catalog entry is repaired in the
    /// background, see [`Publisher::catalog`].
    ///
    /// Only submissions of this writer are published. It has to be announced for
    /// this table. Once its lease has lapsed, every publication ends with
    /// [`Error::LeaseLost`].
    pub async fn acquire(
        storage: &Storage,
        writer: WriterLease,
        definition: DatasetDefinition,
        config: PublisherConfig,
    ) -> Result<Self> {
        if config.max_commit_attempts == 0 {
            return Err(Error::InvalidConfig("max_commit_attempts is zero".into()));
        }
        // The key type is checked before the table exists.
        crate::schema::DatasetSchema::new::<K>(
            std::sync::Arc::clone(definition.schema.arrow()),
            definition.schema.key_column(),
        )?;
        let stream = definition.stream();
        writer.check_protects(storage, &stream)?;
        storage.ensure_atomic_create().await?;
        let mut previous = None;
        let mut version = 0;
        for _ in 0..config.max_commit_attempts {
            let current = Snapshot::<K>::load(storage, &stream, None, previous.as_ref()).await?;
            let generation = current.as_ref().map_or(1, |table| table.generation() + 1);
            version = current.as_ref().map_or(0, |table| table.version() + 1);
            let actions = match &current {
                Some(table) => {
                    if *table.schema() != definition.schema {
                        return Err(Error::IdentityMismatch {
                            stream,
                            reason: "the table has other columns than the definition".into(),
                        });
                    }
                    let metadata = table.delta().snapshot()?.metadata().clone();
                    vec![Action::Metadata(own(metadata, generation, &config)?)]
                }
                None => {
                    let protocol: Protocol = serde_json::from_value(
                        json!({"minReaderVersion": 1, "minWriterVersion": 2}),
                    )?;
                    let metadata = new_metadata(
                        &definition.schema.delta_schema()?,
                        [KIND_COLUMN, PHYSICAL_COLUMN],
                        [
                            (STREAM_KEY, stream.to_string()),
                            (SCHEMA_KEY, definition.schema.encode()?),
                            (KEY_COLUMN_KEY, definition.schema.key_column().to_owned()),
                        ],
                    )?;
                    let metadata = own(metadata, generation, &config)?;
                    vec![Action::Protocol(protocol), Action::Metadata(metadata)]
                }
            };
            let transaction = Transaction {
                id: Uuid::new_v4(),
                operation: "PERPER TAKEOVER",
                generation,
                coordinator_id: config.coordinator_id.clone(),
                writer: writer.clone(),
                timestamp: storage.clock().wall_millis(),
                actions,
                deadline: None,
            };
            if transaction.commit(storage, &stream, version).await? == Outcome::VersionTaken {
                previous = current;
                continue;
            }
            let snapshot = Snapshot::load(storage, &stream, None, current.as_ref())
                .await?
                .ok_or(Error::Uninitialized(stream))?;
            let publisher = Self {
                storage: storage.clone(),
                writer,
                stream,
                definition,
                generation,
                snapshot,
                config,
                in_doubt: None,
                catalog: CatalogCopy::default(),
                stats: PublisherStats::default(),
            };
            publisher.check_owner()?;
            publisher.copy_descriptor();
            return Ok(publisher);
        }
        Err(Error::CommitContention {
            attempts: config.max_commit_attempts,
            version,
        })
    }

    /// The generation that was acquired.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The writer whose submissions it publishes.
    pub fn writer(&self) -> WriterId {
        self.writer.id()
    }

    /// The attempt with this number of the own writer and generation.
    pub fn attempt(&self, attempt: u64) -> Attempt {
        Attempt {
            generation: self.generation,
            attempt,
            writer: Some(self.writer()),
        }
    }

    /// The last version this coordinator has seen.
    pub fn snapshot(&self) -> &Snapshot<K> {
        &self.snapshot
    }

    /// What this publisher has done so far.
    pub fn stats(&self) -> PublisherStats {
        self.stats
    }

    /// The search copy of the descriptor. It is written in the background
    /// after a takeover and after the first coverage. A failure is only
    /// visible here, and every later publication tries again.
    pub fn catalog(&self) -> &CatalogCopy {
        &self.catalog
    }

    fn copy_descriptor(&self) {
        if let Some(descriptor) = self.snapshot.descriptor() {
            self.catalog.start(&self.storage, descriptor);
        }
    }

    pub(crate) fn storage(&self) -> &Storage {
        &self.storage
    }

    /// Reads the latest version and checks that the table is still owned.
    pub async fn refresh(&mut self) -> Result<&Snapshot<K>> {
        self.snapshot = Snapshot::load(&self.storage, &self.stream, None, Some(&self.snapshot))
            .await?
            .ok_or(Error::Uninitialized(self.stream))?;
        self.check_owner()?;
        if let Some(version) = self.in_doubt
            && version <= self.snapshot.version()
        {
            // The disputed version exists, so the log has settled its fate.
            persist_version(&self.storage, &self.stream, version).await?;
            self.in_doubt = None;
        }
        Ok(&self.snapshot)
    }

    fn check_owner(&self) -> Result<()> {
        let owner = &self.snapshot.raw().meta;
        if owner.generation != self.generation || owner.coordinator_id != self.config.coordinator_id
        {
            return Err(self.fenced(self.generation));
        }
        Ok(())
    }

    fn fenced(&self, generation: u64) -> Error {
        let owner = &self.snapshot.raw().meta;
        Error::Fenced {
            role: None,
            epoch: generation,
            current: owner.generation,
            holder: Some(owner.coordinator_id.clone()),
        }
    }

    pub(crate) fn check_generation(&self, generation: u64) -> Result<()> {
        if generation != self.generation {
            return Err(self.fenced(generation));
        }
        Ok(())
    }

    /// Refuses the files of others: the own lease does not protect them.
    pub(crate) fn check_attempt(&self, attempt: Attempt) -> Result<()> {
        self.check_generation(attempt.generation)?;
        if attempt.writer != Some(self.writer()) {
            return Err(Error::InvalidInput(format!(
                "attempt {attempt} does not belong to the writer {}",
                self.writer()
            )));
        }
        Ok(())
    }

    /// Commits on top of the current snapshot. The caller has checked the
    /// actions against exactly this snapshot.
    pub(crate) async fn commit(
        &mut self,
        operation: &'static str,
        actions: Vec<Action>,
    ) -> Result<Outcome> {
        self.commit_before(operation, actions, None).await
    }

    /// The same, unless the deadline passes before the request is sent.
    pub(crate) async fn commit_before(
        &mut self,
        operation: &'static str,
        actions: Vec<Action>,
        deadline: Option<Deadline>,
    ) -> Result<Outcome> {
        let version = self.snapshot.version() + 1;
        let (mut files, mut bytes) = (0, 0);
        for action in &actions {
            if let Action::Add(add) = action {
                files += 1;
                bytes += add.size.unsigned_abs();
            }
        }
        let transaction = Transaction {
            id: Uuid::new_v4(),
            operation,
            generation: self.generation,
            coordinator_id: self.config.coordinator_id.clone(),
            writer: self.writer.clone(),
            timestamp: self.storage.clock().wall_millis(),
            actions,
            deadline,
        };
        // Set first, because the caller can be cancelled at any moment.
        let earlier = self.in_doubt.replace(version);
        let begin = self.storage.clock().monotonic_nanos();
        let outcome = transaction
            .commit(&self.storage, &self.stream, version)
            .await;
        let end = self.storage.clock().monotonic_nanos();
        let nanos = end.saturating_sub(begin);
        self.stats.commit_nanos += nanos;
        match &outcome {
            Ok(outcome) => {
                self.in_doubt = None;
                if *outcome == Outcome::Committed {
                    self.stats.commits += 1;
                    self.stats.files_written += files;
                    self.stats.bytes_written += bytes;
                    self.stats.last = Some(TransactionStats {
                        operation,
                        version,
                        files,
                        bytes,
                        nanos,
                    });
                } else {
                    self.stats.lost_races += 1;
                }
            }
            Err(Error::UnknownOutcome(_)) => {}
            // Nothing was sent, or it was refused for good.
            Err(_) => self.in_doubt = earlier,
        }
        outcome
    }

    pub(crate) fn max_commit_attempts(&self) -> usize {
        self.config.max_commit_attempts
    }

    pub(crate) fn contention(&self) -> Error {
        Error::CommitContention {
            attempts: self.config.max_commit_attempts,
            version: self.snapshot.version(),
        }
    }

    /// Publishes submissions, as many as possible in one transaction.
    ///
    /// Every submission ends up published once, recognized as already
    /// published, or rejected with a reason in the report. An `Err` means that the state of
    /// the remaining submissions is open: publish the same submissions again, and
    /// what did land is recognized by its content.
    pub async fn publish(&mut self, submissions: Vec<Submission<K>>) -> Result<PublishReport<K>> {
        let mut results: Vec<Option<Result<Vec<PartOutcome<K>>>>> =
            submissions.iter().map(|_| None).collect();
        let mut waiting: Vec<(usize, Submission<K>)> =
            submissions.into_iter().enumerate().collect();
        let mut lost_races = 0;
        while !waiting.is_empty() {
            self.refresh().await?;
            let mut batch = Batch::default();
            let mut included = Vec::new();
            let mut later = Vec::new();
            for (index, submission) in waiting {
                // Two results for the same keys cannot be compared before one
                // of them is published.
                if submission.parts.iter().any(|part| batch.overlaps(part)) {
                    later.push((index, submission));
                    continue;
                }
                match self.prepare(&submission).await {
                    Ok(prepared) => {
                        batch.add(&prepared);
                        included.push((index, submission, prepared.outcomes));
                    }
                    Err(error) if is_rejection(&error) => results[index] = Some(Err(error)),
                    Err(error) => return Err(error),
                }
            }
            if !batch.parts.is_empty() {
                let actions = self.publication(batch, &Facts::new()).await?;
                if self.commit("PERPER PUBLISH", actions).await? == Outcome::VersionTaken {
                    lost_races += 1;
                    if lost_races >= self.config.max_commit_attempts {
                        return Err(self.contention());
                    }
                    // Everything is checked again against the new version.
                    waiting = included
                        .into_iter()
                        .map(|(index, submission, _)| (index, submission))
                        .chain(later)
                        .collect();
                    continue;
                }
            }
            for (index, _, outcomes) in included {
                results[index] = Some(Ok(outcomes));
            }
            waiting = later;
        }
        self.refresh().await?;
        self.copy_descriptor();
        Ok(PublishReport {
            version: self.snapshot.version(),
            submissions: results.into_iter().flatten().collect(),
        })
    }

    /// Publishes submissions and facts together in one transaction, or nothing.
    ///
    /// What an earlier call has published is left out, so a call can be
    /// repeated when its outcome is not known. When everything is there, it
    /// succeeds without looking at the roles and the expected facts: they may
    /// have changed since. Otherwise a role that was taken over ends the call
    /// with [`Error::Fenced`], and another value of a fact with
    /// [`Error::FactChanged`]. A rejected submission is returned as the error.
    ///
    /// After the deadline the call ends with [`Error::DeadlinePassed`], also
    /// when it is still reading, comparing or uploading.
    pub async fn publish_with(
        &mut self,
        submissions: &[Submission<K>],
        terms: &Terms,
    ) -> Result<PublishReport<K>> {
        for _ in 0..self.config.max_commit_attempts {
            let assembling = self.assemble(submissions, terms);
            let (outcomes, actions) = bound_by(terms.deadline, assembling).await?;
            if let Some(actions) = actions {
                let outcome = self
                    .commit_before("PERPER PUBLISH", actions, terms.deadline)
                    .await?;
                if outcome == Outcome::VersionTaken {
                    continue;
                }
                self.refresh().await?;
            }
            self.copy_descriptor();
            return Ok(PublishReport {
                version: self.snapshot.version(),
                submissions: outcomes,
            });
        }
        Err(self.contention())
    }

    /// Checks submissions and terms against the latest version. Returns the
    /// outcomes and the log entries, if there is anything new.
    async fn assemble(
        &mut self,
        submissions: &[Submission<K>],
        terms: &Terms,
    ) -> Result<(Vec<Result<Vec<PartOutcome<K>>>>, Option<Vec<Action>>)> {
        self.refresh().await?;
        let any_input = Requirement::default();
        let mut parts = submissions.iter().flat_map(|submission| &submission.parts);
        let is_there = self.snapshot.new_facts(&terms.facts).is_empty()
            && parts.all(|part| {
                let covered = self.snapshot.accepted_coverage(&part.partition, &any_input);
                covered.uncovered_within(&part.interval).is_empty()
            });
        if !is_there {
            self.check_terms(terms)?;
        }
        let mut batch = Batch::default();
        let mut outcomes = Vec::new();
        for submission in submissions {
            if submission.parts.iter().any(|part| batch.overlaps(part)) {
                return Err(Error::InvalidInput(
                    "two submissions of one transaction have the same keys".into(),
                ));
            }
            let prepared = match self.prepare(submission).await {
                Ok(prepared) => prepared,
                Err(error) => {
                    // Something else is there. Who has lost a role learns that first.
                    self.check_terms(terms)?;
                    return Err(error);
                }
            };
            batch.add(&prepared);
            outcomes.push(Ok(prepared.outcomes));
        }
        if is_there {
            return Ok((outcomes, None));
        }
        let actions = self.publication(batch, &terms.facts).await?;
        Ok((outcomes, Some(actions)))
    }

    /// The log entries of a publication: files, service records and, with the
    /// first coverage, the descriptor of the dataset.
    pub(crate) async fn publication(&self, batch: Batch<K>, facts: &Facts) -> Result<Vec<Action>> {
        let version = self.snapshot.version() + 1;
        let mut records: Vec<ServiceRecord<K>> = Vec::new();
        if !batch.parts.is_empty() && self.snapshot.descriptor().is_none() {
            let descriptor = self.definition.describe(self.snapshot.table_id())?;
            records.push(ServiceRecord::Dataset(descriptor));
        }
        let attempt = batch.parts.first().map(|part| part.attempt);
        records.extend(
            batch
                .parts
                .into_iter()
                .map(|part| ServiceRecord::Coverage(CoverageRecord { version, part })),
        );
        let facts = self.snapshot.new_facts(facts).into_iter();
        records.extend(facts.map(ServiceRecord::Fact));
        let attempt = attempt.unwrap_or(self.attempt(0));
        self.with_service_file(&service_lines(&records)?, attempt, &batch.files)
            .await
    }

    /// Uploads a service file. Returns the entries for it and for `files`.
    pub(crate) async fn with_service_file(
        &self,
        lines: &[String],
        attempt: Attempt,
        files: &[DataFile<K>],
    ) -> Result<Vec<Action>> {
        let now = self.storage.clock().wall_millis();
        let path = new_service_path(Origin::Publish, attempt);
        let bytes = encode_service_lines(lines.iter().map(String::as_str))?;
        let (service, _) = service_add(&path, &bytes, lines.len(), now, true)?;
        let object = self.storage.table_object(&self.stream, &path);
        self.storage
            .object_store()
            .put(&object, bytes.into())
            .await?;
        files
            .iter()
            .map(|file| file.to_add(self.snapshot.schema(), now, true))
            .chain([Ok(service)])
            .map(|add| add.map(Action::Add))
            .collect()
    }

    /// Checks a submission against the current snapshot and keeps what is not
    /// published yet.
    async fn prepare(&self, submission: &Submission<K>) -> Result<Prepared<K>> {
        self.verify(submission)?;
        let mut outcomes = Vec::new();
        let version = self.snapshot.version() + 1;
        let any_input = Requirement::default();
        let missing: Vec<(&Part<K>, Vec<Interval<K>>)> = submission
            .parts
            .iter()
            .map(|part| {
                let covered = self.snapshot.accepted_coverage(&part.partition, &any_input);
                (part, covered.uncovered_within(&part.interval))
            })
            .collect();
        // A repeated submission can be older than its files.
        let is_complete = missing.iter().all(|(_, gaps)| gaps.is_empty());
        if !is_complete {
            self.check_uploads(submission).await?;
        }
        for (part, gaps) in &missing {
            if *gaps == [part.interval.clone()] {
                outcomes.push(PartOutcome::Published { version });
            } else {
                self.compare_published(submission, part, gaps).await?;
                outcomes.push(if gaps.is_empty() {
                    PartOutcome::AlreadyPublished
                } else {
                    PartOutcome::Completed {
                        version,
                        added: gaps.clone(),
                    }
                });
            }
        }
        if is_complete {
            return Ok(Prepared {
                outcomes,
                parts: Vec::new(),
                files: Vec::new(),
            });
        }
        let is_new = |outcome| matches!(outcome, &PartOutcome::Published { .. });
        let (parts, files) = if outcomes.iter().all(is_new) {
            (submission.parts.clone(), submission.files.clone())
        } else {
            self.rebuild(submission, &missing).await?
        };
        Ok(Prepared {
            outcomes,
            parts,
            files,
        })
    }

    /// Checks that the files of a submission are there and hold its rows.
    pub(crate) async fn check_uploads(&self, submission: &Submission<K>) -> Result<()> {
        let checked = self.snapshot.check_uploads(submission).await;
        if checked.is_err() {
            // Without the lease a cleaning up may have deleted them. Then this
            // writer has ended, and the submission is not at fault.
            self.check_writer()?;
        }
        checked
    }

    /// Fails with [`Error::LeaseLost`] when the writer has ended.
    pub(crate) fn check_writer(&self) -> Result<()> {
        self.writer.check()
    }

    /// Checks everything about a submission that does not depend on coverage.
    pub(crate) fn verify(&self, submission: &Submission<K>) -> Result<()> {
        if submission.stream != self.stream {
            return Err(Error::IdentityMismatch {
                stream: self.stream,
                reason: format!("the submission belongs to {}", submission.stream),
            });
        }
        self.check_attempt(submission.attempt)?;
        // They name the service file, which is then protected by its writer.
        let mut attempts = submission.parts.iter().map(|part| part.attempt);
        if let Some(other) = attempts.find(|attempt| *attempt != submission.attempt) {
            return Err(Error::InvalidInput(format!(
                "a submission of attempt {} has a part of attempt {other}",
                submission.attempt
            )));
        }
        if let Some(part) = first_repeated(&submission.parts) {
            return Err(Error::InvalidInput(format!(
                "{} of partition `{}` is submitted twice",
                part.interval, part.partition.0
            )));
        }
        let in_parts: u64 = submission.parts.iter().map(|part| part.rows).sum();
        let in_files: u64 = submission.files.iter().map(|file| file.rows).sum();
        if in_parts != in_files {
            return Err(Error::InvalidInput(format!(
                "the parts declare {in_parts} rows and the files hold {in_files}"
            )));
        }
        let own_name = Some((Origin::Publish, submission.attempt));
        match submission
            .files
            .iter()
            .find(|file| parse_path(&file.path) != own_name)
        {
            Some(file) => Err(Error::InvalidInput(format!(
                "{} is not a file of attempt {}",
                file.path, submission.attempt
            ))),
            None => Ok(()),
        }
    }

    /// Checks that the already covered keys of a part were published with the
    /// same inputs, evidence and rows (spec §5.2, items 1 and 3).
    ///
    /// Rows match when they are what an ordinary publication made visible, or
    /// that together with the late rows of the first revisions after it. These
    /// revisions must then have the same inputs too, or readers that require
    /// them would still miss the late rows. This does not depend on how either
    /// side divided the keys.
    async fn compare_published(
        &self,
        submission: &Submission<K>,
        part: &Part<K>,
        gaps: &[Interval<K>],
    ) -> Result<()> {
        let conflict = |interval: &Interval<K>, reason: String| Error::ConflictingContent {
            partition: part.partition.0.clone(),
            interval: interval.to_string(),
            reason,
        };
        for record in self.snapshot.coverage_records() {
            let earlier = &record.part;
            if earlier.partition != part.partition || !earlier.interval.intersects(&part.interval) {
                continue;
            }
            if input_versions(&earlier.inputs) != input_versions(&part.inputs) {
                let reason = format!("version {} used other input versions", record.version);
                return Err(conflict(&earlier.interval, reason));
            }
            if let Some(reason) = earlier.contradicting_artifacts(part) {
                let reason = format!("in version {} {reason}", record.version);
                return Err(conflict(&earlier.interval, reason));
            }
            if earlier.interval == part.interval
                && (earlier.rows, earlier.checksum) == (part.rows, part.checksum)
            {
                return Ok(());
            }
        }
        let missing: CoverageSet<K> = gaps.iter().cloned().collect();
        for shared in missing.uncovered_within(&part.interval) {
            let (rows, checksum) = if shared == part.interval {
                (part.rows, part.checksum)
            } else {
                let partitions = vec![part.partition.0.clone()];
                let files = &submission.files;
                let mut submitted = RowSetDigest::default();
                let mut scan = self
                    .snapshot
                    .scan_uploaded(files, partitions, shared.clone());
                while let Some(batch) = scan.next_positioned().await? {
                    submitted.add_batch(self.snapshot.schema(), &batch)?;
                }
                (submitted.rows(), submitted.checksum())
            };
            let published = self
                .snapshot
                .published_content(&part.partition, &shared)
                .await?;
            let Some(late) = published.late_among(rows, checksum) else {
                let reason =
                    format!("published are {published}, submitted are {rows} rows, {checksum}");
                return Err(conflict(&shared, reason));
            };
            let inputs = input_versions(&part.inputs);
            let mut late = late.iter().map(|(record, _)| record);
            if let Some(record) = late.find(|record| input_versions(&record.inputs) != inputs) {
                let version = record.version;
                let reason =
                    format!("the late rows of version {version} have other input versions");
                return Err(conflict(&shared, reason));
            }
        }
        Ok(())
    }

    /// Writes new files with only the rows of the missing intervals.
    ///
    /// The rows are merged from all files of a physical partition, so they are
    /// ordered however the submission had divided them.
    async fn rebuild(
        &self,
        submission: &Submission<K>,
        missing: &[(&Part<K>, Vec<Interval<K>>)],
    ) -> Result<(Vec<Part<K>>, Vec<DataFile<K>>)> {
        let schema = self.snapshot.schema();
        let mut parts: Vec<Part<K>> = missing
            .iter()
            .flat_map(|(part, gaps)| {
                let empty = RowSetDigest::default();
                gaps.iter().map(move |gap| part.restrict(gap, &empty))
            })
            .collect();
        let mut digests = PartDigests::new(&parts);
        let mut by_physical: BTreeMap<Option<&str>, Vec<&DataFile<K>>> = BTreeMap::new();
        for file in &submission.files {
            let files = by_physical.entry(file.physical.as_deref()).or_default();
            files.push(file);
        }
        let target = self.config.publish.target_file_size_bytes();
        let mut finished: Vec<LocalFile<K>> = Vec::new();
        for (physical, files) in by_physical {
            let first = files.iter().map(|file| &file.min_key).min();
            let last = files.iter().map(|file| &file.max_key).max();
            let (Some(first), Some(last)) = (first, last) else {
                continue;
            };
            let range = Interval::closed(first.clone(), last.clone())
                .map_err(|error| Error::InvalidRange(error.to_string()))?;
            let mut open = None;
            let mut scan = self
                .snapshot
                .scan_uploaded(files, digests.partitions(), range);
            while let Some(batch) = scan.next_positioned().await? {
                let rows = take_rows(&batch, digests.add(schema, &batch)?)?;
                if rows.num_rows() == 0 {
                    continue;
                }
                let step = slice_rows(&rows, target)?;
                for start in (0..rows.num_rows()).step_by(step) {
                    let slice = rows.slice(start, step.min(rows.num_rows() - start));
                    let mut writer = match open.take() {
                        Some(writer) => writer,
                        None => FileWriter::create(schema, physical)?,
                    };
                    writer.write(&slice)?;
                    if writer.estimated_bytes() >= target {
                        finished.extend(writer.finish(Origin::Publish, submission.attempt)?);
                    } else {
                        open = Some(writer);
                    }
                }
            }
            if let Some(writer) = open {
                finished.extend(writer.finish(Origin::Publish, submission.attempt)?);
            }
        }
        let digests = digests.finish();
        for (part, digest) in parts.iter_mut().zip(digests) {
            part.rows = digest.rows();
            part.checksum = digest.checksum();
        }
        Ok((parts, self.upload_all(finished).await?))
    }

    pub(crate) async fn upload_all(
        &self,
        mut files: Vec<LocalFile<K>>,
    ) -> Result<Vec<DataFile<K>>> {
        sort_for_upload(&mut files);
        let mut uploaded = Vec::new();
        for local in files {
            let object = self.storage.table_object(&self.stream, &local.file.path);
            self.storage
                .upload(&object, local.reopen()?, &local.sha256)
                .await?;
            uploaded.push(local.file);
        }
        Ok(uploaded)
    }
}

/// The first part that has keys of an earlier one.
fn first_repeated<K: StreamKey>(parts: &[Part<K>]) -> Option<&Part<K>> {
    // The earlier parts are all apart, so only the two beside a part can have
    // keys of it.
    let mut earlier: BTreeMap<&LogicalPartitionId, BTreeSet<ByStart<'_, K>>> = BTreeMap::new();
    parts.iter().find(|part| {
        let earlier = earlier.entry(&part.partition).or_default();
        let own = ByStart(&part.interval);
        let before = earlier.range(..=&own).next_back();
        let after = earlier.range(&own..).next();
        let mut beside = before.into_iter().chain(after);
        let is_repeated = beside.any(|other| other.0.intersects(&part.interval));
        earlier.insert(own);
        is_repeated
    })
}

/// An interval that is ordered by its start, whether that is included or not.
struct ByStart<'a, K>(&'a Interval<K>);

impl<K: StreamKey> Ord for ByStart<'_, K> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp_start(other.0)
    }
}

impl<K: StreamKey> PartialOrd for ByStart<'_, K> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<K: StreamKey> PartialEq for ByStart<'_, K> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl<K: StreamKey> Eq for ByStart<'_, K> {}

/// Records the new owner in the table metadata.
fn own(metadata: Metadata, generation: u64, config: &PublisherConfig) -> Result<Metadata> {
    let retention = format!("interval {} seconds", config.retention.as_secs());
    Ok(metadata
        .add_config_key(GENERATION_KEY.into(), generation.to_string())?
        .add_config_key(COORDINATOR_KEY.into(), config.coordinator_id.clone())?
        .add_config_key(RETENTION_KEY.into(), retention)?)
}

/// What remains of one submission.
struct Prepared<K> {
    outcomes: Vec<PartOutcome<K>>,
    parts: Vec<Part<K>>,
    files: Vec<DataFile<K>>,
}

/// What goes into the next transaction.
pub(crate) struct Batch<K> {
    parts: Vec<Part<K>>,
    files: Vec<DataFile<K>>,
}

impl<K> Default for Batch<K> {
    fn default() -> Self {
        Self {
            parts: Vec::new(),
            files: Vec::new(),
        }
    }
}

impl<K: DurableKey> Batch<K> {
    fn overlaps(&self, part: &Part<K>) -> bool {
        self.parts.iter().any(|other| {
            other.partition == part.partition && other.interval.intersects(&part.interval)
        })
    }

    fn add(&mut self, prepared: &Prepared<K>) {
        self.parts.extend(prepared.parts.iter().cloned());
        self.files.extend(prepared.files.iter().cloned());
    }
}

/// Whether the submission itself is at fault, so that the others can go on.
fn is_rejection(error: &Error) -> bool {
    matches!(
        error,
        Error::ConflictingContent { .. }
            | Error::Fenced { .. }
            | Error::IdentityMismatch { .. }
            | Error::InvalidInput(_)
            | Error::CorruptArtifact { .. }
            | Error::Corrupt { .. }
    )
}

#[cfg(test)]
mod tests {
    use perper_core::identity::{Digest, PartId};
    use perper_core::interval::Bound;

    use super::*;

    fn part<K: StreamKey>(partition: &str, interval: Interval<K>) -> Part<K> {
        Part {
            partition: LogicalPartitionId(partition.into()),
            interval,
            rows: 0,
            checksum: Digest::from_bytes([0; 32]),
            id: PartId(Digest::from_bytes([0; 32])),
            attempt: Attempt {
                generation: 1,
                attempt: 1,
                writer: None,
            },
            inputs: BTreeMap::new(),
            source_position: None,
            artifacts: Vec::new(),
            checkpoints: Vec::new(),
        }
    }

    /// The first repeated part, found by comparing each one with all before.
    fn by_walking<K: StreamKey>(parts: &[Part<K>]) -> Option<usize> {
        (0..parts.len()).find(|index| {
            let part = &parts[*index];
            parts[..*index].iter().any(|other| {
                other.partition == part.partition && other.interval.intersects(&part.interval)
            })
        })
    }

    fn position<K: StreamKey>(parts: &[Part<K>]) -> Option<usize> {
        first_repeated(parts).map(|found| {
            let mut all = parts.iter();
            all.position(|part| std::ptr::eq(part, found)).unwrap()
        })
    }

    #[test]
    fn text_intervals_may_share_a_bound_that_only_one_includes() {
        let text = |key: &str| key.to_owned();
        let open = |a, b| Interval::open(text(a), text(b)).unwrap();
        let closed = |a, b| Interval::closed(text(a), text(b)).unwrap();
        let point = |a| Interval::point(text(a));
        for (intervals, repeated) in [
            (vec![open("b", "d"), point("b"), point("d")], None),
            (vec![point("b"), open("b", "d"), open("a", "b")], None),
            (vec![open("b", "d"), closed("d", "e"), open("a", "b")], None),
            (vec![closed("b", "d"), point("d")], Some(1)),
            (vec![closed("b", "d"), point("b")], Some(1)),
            (vec![point("b"), closed("b", "d")], Some(1)),
            (vec![open("b", "d"), open("b", "c")], Some(1)),
            (vec![point("c"), open("b", "d"), point("c")], Some(1)),
            (vec![open("b", "d"), point("b"), closed("b", "c")], Some(2)),
        ] {
            let parts: Vec<_> = intervals.into_iter().map(|own| part("p", own)).collect();
            assert_eq!(position(&parts), repeated, "{parts:?}");
        }
    }

    #[test]
    fn the_first_repeated_part_is_the_one_a_walk_finds() {
        let mut state = 7_u64;
        let mut below = |limit: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % limit
        };
        let mut found = [0; 2];
        for _ in 0..3000 {
            let mut parts = Vec::new();
            for _ in 0..below(9) {
                let start = below(40);
                let end = start + below(5);
                let mut bound = |key: u64| {
                    let kind = [Bound::Included, Bound::Excluded][usize::from(below(2) == 0)];
                    kind(format!("k{key:02}"))
                };
                let interval = Interval::new(bound(start), bound(end));
                let name = ["p", "q"][usize::from(below(2) == 0)];
                parts.extend(interval.ok().map(|own| part(name, own)));
            }
            let expected = by_walking(&parts);
            found[usize::from(expected.is_some())] += 1;
            assert_eq!(position(&parts), expected, "{parts:?}");
        }
        assert!(found.iter().all(|count| *count > 500), "{found:?}");
    }
}
