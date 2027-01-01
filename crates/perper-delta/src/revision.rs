//! Changes of intervals that are already covered (spec §5.3).
//!
//! There are two kinds. **Late rows** join the rows that are there. A
//! **correction** replaces, or removes, every row of an interval. Both are one
//! transaction that records the exact keys it changed, so readers beyond them
//! learn what to read again. Coverage never shrinks, and earlier versions stay
//! readable as they were for as long as their files are kept.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use arrow::array::RecordBatch;
use deltalake::kernel::Action;
use perper_core::identity::{Digest, LogicalPartitionId, PartId, PhysicalPartitionId};
use perper_core::interval::{CoverageSet, Interval};

use crate::cache::Unrecorded;
use crate::clock::bound_by;
use crate::codec::DurableKey;
use crate::commit::Outcome;
use crate::error::{Error, Result};
use crate::files::{FileWriter, Origin, read_data, service_lines};
use crate::maintenance::{FileGroup, remove};
use crate::publisher::Publisher;
use crate::rows::{RowSetDigest, row_index, select_rows, take_rows};
use crate::schema::{seq_column, with_positions};
use crate::service::{
    Attempt, Change, Checkpoint, CoverageRecord, InputRef, LateRow, Part, RevisionRecord,
    ServiceRecord, input_versions,
};
use crate::table::{Requirement, Snapshot};
use crate::terms::Terms;
use crate::writer::Submission;

/// Rows that belong to keys which are already covered.
#[derive(Clone, Debug)]
pub struct Revision<K> {
    /// The logical partition.
    pub partition: LogicalPartitionId,
    /// The physical partition of the new file.
    pub physical: Option<PhysicalPartitionId>,
    /// The late rows, by key. Equal keys keep their order and follow the rows
    /// that are already published.
    pub rows: RecordBatch,
    /// The durable position of every row in the source, unique within the
    /// partition. A row is recognized by it, however a retry groups the rows.
    pub source_positions: Vec<String>,
    /// The pinned inputs by role.
    pub inputs: BTreeMap<String, InputRef<K>>,
    /// The stable identity of this set of rows.
    pub id: PartId,
    /// The execution that recovered the rows.
    pub attempt: Attempt,
}

/// A new result for an interval that is already covered.
#[derive(Clone, Debug)]
pub struct Correction<K> {
    /// The stable identity of this correction. Repeating it changes nothing.
    pub id: PartId,
    /// The version the new result was compared with or computed from. The
    /// correction is refused when the interval has changed after it.
    pub based_on: u64,
    /// The new rows of exactly one interval of one partition, from a
    /// [`crate::writer::HistoryWriter`]. Without rows it is a deletion: the
    /// interval stays covered and is empty.
    pub submission: Submission<K>,
}

/// The result of [`Publisher::publish_revision`] and
/// [`Publisher::replace_interval`].
#[derive(Clone, Debug, PartialEq)]
pub struct Revised<K> {
    /// The record that readers compare their position with. When late rows
    /// were published by several earlier revisions, the last of them.
    pub record: RevisionRecord<K>,
    /// Whether earlier transactions had already published everything.
    pub already_published: bool,
}

/// What is published for an interval, revision by revision.
#[derive(Debug)]
pub(crate) struct PublishedContent<'a, K> {
    original: RowSetDigest,
    /// Each revision with late rows, and the content that they made with all
    /// rows before them.
    late: Vec<(&'a RevisionRecord<K>, RowSetDigest)>,
}

impl<'a, K> PublishedContent<'a, K> {
    /// The rows of the ordinary publication or of the last correction.
    pub(crate) fn original(&self) -> RowSetDigest {
        self.original
    }

    /// The revisions whose late rows are among the given ones. `None` when
    /// these rows were never what is published.
    pub(crate) fn late_among(
        &self,
        rows: u64,
        checksum: Digest,
    ) -> Option<&[(&'a RevisionRecord<K>, RowSetDigest)]> {
        let is_same = |state: &RowSetDigest| (state.rows(), state.checksum()) == (rows, checksum);
        let count = if is_same(&self.original) {
            0
        } else {
            1 + self.late.iter().position(|(_, state)| is_same(state))?
        };
        Some(&self.late[..count])
    }
}

impl<K> fmt::Display for PublishedContent<'_, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.original)?;
        for (_, state) in &self.late {
            write!(f, ", then {state}")?;
        }
        Ok(())
    }
}

impl<K: DurableKey> Snapshot<K> {
    /// The late rows of a partition with the revisions that added them.
    fn late_rows(
        &self,
        partition: &LogicalPartitionId,
    ) -> impl Iterator<Item = (&RevisionRecord<K>, &LateRow<K>)> {
        self.revisions_since(0)
            .iter()
            .filter(move |record| record.partition == *partition)
            .flat_map(|record| {
                let rows = match &record.change {
                    Change::Late { rows } => rows.as_slice(),
                    Change::Correction { .. } => &[],
                };
                rows.iter().map(move |row| (record, row))
            })
    }

    /// Whether a correction has replaced the rows of a key since a revision.
    fn is_replaced(&self, since: &RevisionRecord<K>, key: &K) -> bool {
        self.revisions_since(since.version).iter().any(|record| {
            matches!(record.change, Change::Correction { .. })
                && record.affects(&since.partition, key)
        })
    }

    /// The keys with late rows that were computed from other input versions
    /// than required, or from unknown ones.
    pub(crate) fn keys_with_refused_rows(
        &self,
        partition: &LogicalPartitionId,
        requirement: &Requirement,
    ) -> CoverageSet<K> {
        self.late_rows(partition)
            .filter(|(record, _)| !requirement.accepts(&record.inputs))
            .filter(|(record, row)| !self.is_replaced(record, &row.key))
            .map(|(_, row)| Interval::point(row.key.clone()))
            .collect()
    }

    /// The rows that the service records say the keys of a published part have
    /// now: its own, and the late ones that no correction has replaced. Reads
    /// no rows.
    pub(crate) fn recorded_content(&self, part: &Part<K>) -> RowSetDigest {
        let mut content = RowSetDigest::recorded(part.rows, &part.checksum);
        self.late_rows(&part.partition)
            .filter(|(_, row)| part.interval.contains_key(&row.key))
            .filter(|(record, row)| !self.is_replaced(record, &row.key))
            .for_each(|(_, row)| content.merge(&RowSetDigest::recorded(1, &row.checksum)));
        content
    }

    /// Reads the content of an interval and tells late rows apart.
    pub(crate) async fn published_content(
        &self,
        partition: &LogicalPartitionId,
        interval: &Interval<K>,
    ) -> Result<PublishedContent<'_, K>> {
        let mut original = RowSetDigest::default();
        let mut late: BTreeMap<u64, (&RevisionRecord<K>, RowSetDigest)> = BTreeMap::new();
        let mut revision_of: BTreeMap<(&K, i64), u64> = BTreeMap::new();
        let late_rows = self
            .late_rows(partition)
            .filter(|(_, row)| interval.contains_key(&row.key))
            .filter(|(record, row)| !self.is_replaced(record, &row.key));
        for (record, row) in late_rows {
            revision_of.insert((&row.key, row.seq), record.version);
            late.entry(record.version)
                .or_insert((record, RowSetDigest::default()));
        }
        let mut scan = self.scan_published(vec![partition.0.clone()], interval.clone(), None, 8192);
        while let Some(batch) = scan.next_positioned().await? {
            let mut rows_of: BTreeMap<Option<u64>, Vec<u32>> = BTreeMap::new();
            let keys = K::from_array(batch.column(self.schema().key_index()))?;
            for (row, (key, seq)) in keys.iter().zip(seq_column(&batch)?.values()).enumerate() {
                let version = revision_of.get(&(key, *seq)).copied();
                rows_of.entry(version).or_default().push(row_index(row)?);
            }
            for (version, rows) in rows_of {
                let digest = match version.and_then(|version| late.get_mut(&version)) {
                    Some((_, digest)) => digest,
                    None => &mut original,
                };
                digest.add_batch(self.schema(), &take_rows(&batch, rows)?)?;
            }
        }
        let mut state = original;
        let late = late.into_values().map(|(record, digest)| {
            state.merge(&digest);
            (record, state)
        });
        Ok(PublishedContent {
            late: late.collect(),
            original,
        })
    }
}

/// A checked [`Revision`].
struct LateRows<'a, K> {
    revision: &'a Revision<K>,
    keys: Vec<K>,
    span: Interval<K>,
}

/// How the rows of a revision relate to a version of the table.
struct Reconciled<'a, K> {
    /// The rows that are not published yet, and their positions.
    missing: Vec<(usize, i64)>,
    /// The last revision that published some of the others.
    known: Option<&'a RevisionRecord<K>>,
}

impl<'a, K: DurableKey> LateRows<'a, K> {
    fn new(snapshot: &Snapshot<K>, revision: &'a Revision<K>) -> Result<Self> {
        let invalid = |reason: &str| Err(Error::InvalidInput(reason.into()));
        let schema = snapshot.schema();
        if revision.rows.schema().fields() != schema.arrow().fields() {
            return invalid("the columns differ from the declared");
        }
        let keys = K::from_array(revision.rows.column(schema.key_index()))?;
        let (Some(first), Some(last)) = (keys.first(), keys.last()) else {
            return invalid("a revision without rows");
        };
        if !keys.is_sorted() {
            return invalid("the rows are not ordered by key");
        }
        let positions: BTreeSet<&String> = revision.source_positions.iter().collect();
        if revision.source_positions.len() != keys.len() || positions.len() != keys.len() {
            return invalid("every late row needs a source position of its own");
        }
        let span = Interval::closed(first.clone(), last.clone())
            .map_err(|error| Error::InvalidRange(error.to_string()))?;
        Ok(Self {
            revision,
            span,
            keys,
        })
    }

    fn conflict(&self, reason: String) -> Error {
        Error::ConflictingContent {
            partition: self.revision.partition.0.clone(),
            interval: self.span.to_string(),
            reason,
        }
    }

    fn check_covered(&self, snapshot: &Snapshot<K>) -> Result<()> {
        let coverage = snapshot.coverage(&self.revision.partition);
        let is_covered = |key: &K| coverage.covers(&Interval::point(key.clone()));
        match self.keys.iter().find(|key| !is_covered(key)) {
            Some(key) => Err(Error::InvalidInput(format!(
                "key {key} of partition `{}` is not covered yet, publish it with its proof",
                self.revision.partition.0
            ))),
            None => Ok(()),
        }
    }

    /// Compares the revision with a version of the table.
    async fn compare<'s>(&self, snapshot: &'s Snapshot<K>) -> Result<Reconciled<'s, K>> {
        self.check_covered(snapshot)?;
        let reconciled = self.reconcile(snapshot).await?;
        let same_id = snapshot
            .revisions_since(0)
            .iter()
            .find(|record| record.id == self.revision.id);
        if let Some(record) = same_id
            && (record.partition != self.revision.partition || !reconciled.missing.is_empty())
        {
            return Err(self.conflict(format!(
                "version {} published this revision with other rows",
                record.version
            )));
        }
        Ok(reconciled)
    }

    /// Looks every row up by its source position. A row that was published had
    /// the same key, inputs and values, or the revision is refused. The record
    /// of its publication tells, because a correction may have replaced it.
    async fn reconcile<'s>(&self, snapshot: &'s Snapshot<K>) -> Result<Reconciled<'s, K>> {
        let revision = self.revision;
        let published: BTreeMap<&str, _> = snapshot
            .late_rows(&revision.partition)
            .map(|(record, row)| (row.source_position.as_str(), (record, row)))
            .collect();
        let mut missing = Vec::new();
        let mut known = Vec::new();
        let mut last_known: Option<&RevisionRecord<K>> = None;
        for (index, (key, position)) in self.keys.iter().zip(&revision.source_positions).enumerate()
        {
            let Some((record, row)) = published.get(position.as_str()) else {
                missing.push(index);
                continue;
            };
            if row.key != *key {
                return Err(self.conflict(format!(
                    "version {} published `{position}` with key {}, not {key}",
                    record.version, row.key
                )));
            }
            if input_versions(&record.inputs) != input_versions(&revision.inputs) {
                return Err(self.conflict(format!(
                    "version {} used other input versions for `{position}`",
                    record.version
                )));
            }
            if last_known.is_none_or(|last| last.version < record.version) {
                last_known = Some(record);
            }
            known.push((index, row));
        }

        let schema = snapshot.schema();
        let positions: Vec<_> = known.iter().map(|(index, row)| (*index, row.seq)).collect();
        let submitted = RowSetDigest::of_rows(schema, &self.positioned(snapshot, &positions)?)?;
        for ((_, row), submitted) in known.iter().zip(submitted) {
            if row.checksum != submitted.checksum() {
                return Err(self.conflict(format!(
                    "`{}` was published with other values for key {}",
                    row.source_position, row.key
                )));
            }
        }

        // One pass over the published rows finds the next free position of
        // every key.
        let mut next: BTreeMap<K, i64> = BTreeMap::new();
        if !missing.is_empty() {
            let partitions = vec![revision.partition.0.clone()];
            let mut scan = snapshot.scan_published(partitions, self.span.clone(), None, 8192);
            while let Some(batch) = scan.next_positioned().await? {
                let keys = K::from_array(batch.column(schema.key_index()))?;
                for (key, seq) in keys.iter().zip(seq_column(&batch)?.values()) {
                    if self.keys.binary_search(key).is_ok() {
                        next.insert(key.clone(), seq + 1);
                    }
                }
            }
        }
        let missing = missing
            .into_iter()
            .map(|index| {
                let next = next.entry(self.keys[index].clone()).or_insert(0);
                *next += 1;
                (index, *next - 1)
            })
            .collect();
        Ok(Reconciled {
            missing,
            known: last_known,
        })
    }

    /// The given rows with their positions, as they are stored.
    fn positioned(&self, snapshot: &Snapshot<K>, rows: &[(usize, i64)]) -> Result<RecordBatch> {
        let indices = rows.iter().map(|(index, _)| row_index(*index));
        let picked = take_rows(&self.revision.rows, indices.collect::<Result<_>>()?)?;
        with_positions(
            &snapshot.schema().data_file_schema(),
            &picked,
            &self.revision.partition.0,
            rows.iter().map(|(_, seq)| *seq).collect(),
        )
    }
}

impl<K: DurableKey> Publisher<K> {
    /// Adds late rows to keys that were already covered.
    ///
    /// Coverage does not change and no key becomes open again. The new version
    /// records exactly which keys changed.
    ///
    /// Rows are recognized by their source positions. What an earlier revision
    /// has published is compared and left out, also when that revision had
    /// grouped the rows differently.
    ///
    /// The facts of the terms change in the same transaction, for example the
    /// gap that the rows have filled. See [`Publisher::publish_with`].
    pub async fn publish_revision(
        &mut self,
        revision: &Revision<K>,
        terms: &Terms,
    ) -> Result<Revised<K>> {
        self.check_attempt(revision.attempt)?;
        let late = LateRows::new(self.snapshot(), revision)?;
        for _ in 0..self.max_commit_attempts() {
            let assembling = self.assemble_revision(&late, terms);
            let (record, actions) = bound_by(terms.deadline, assembling).await?;
            if let Some(revised) = self
                .commit_change("PERPER REVISION", record, actions, terms)
                .await?
            {
                return Ok(revised);
            }
        }
        Err(self.contention())
    }

    /// Commits a change of covered intervals. Without entries the change is
    /// there, and only the facts can be missing. `None` when another
    /// transaction was faster.
    async fn commit_change(
        &mut self,
        operation: &'static str,
        record: RevisionRecord<K>,
        actions: Option<Vec<Action>>,
        terms: &Terms,
    ) -> Result<Option<Revised<K>>> {
        let already_published = actions.is_none();
        if let Some(actions) = actions {
            let outcome = self
                .commit_before(operation, actions, terms.deadline)
                .await?;
            if outcome == Outcome::VersionTaken {
                return Ok(None);
            }
            self.refresh().await?;
        } else {
            let _ = self.publish_with(&[], terms).await?;
        }
        Ok(Some(Revised {
            record,
            already_published,
        }))
    }

    /// Compares late rows with the latest version. Returns their record, and
    /// the log entries unless the rows are there.
    async fn assemble_revision(
        &mut self,
        late: &LateRows<'_, K>,
        terms: &Terms,
    ) -> Result<(RevisionRecord<K>, Option<Vec<Action>>)> {
        let revision = late.revision;
        let snapshot = self.refresh().await?.clone();
        let compared = late.compare(&snapshot).await;
        if let Ok(Reconciled { missing, known }) = &compared
            && missing.is_empty()
            && let Some(record) = known
        {
            return Ok(((*record).clone(), None));
        }
        self.check_terms(terms)?;
        let Reconciled { missing, .. } = compared?;

        let rows = late.positioned(&snapshot, &missing)?;
        let row_digests = RowSetDigest::of_rows(snapshot.schema(), &rows)?;
        let mut digest = RowSetDigest::default();
        row_digests.iter().for_each(|row| digest.merge(row));
        let physical = revision.physical.as_ref().map(|id| id.0.as_str());
        let mut writer = FileWriter::create(snapshot.schema(), physical)?;
        writer.write(&rows)?;
        let local = writer.finish(Origin::Publish, revision.attempt)?;
        let files = self.upload_all(local.into_iter().collect()).await?;
        let keys = missing.iter().map(|(index, _)| &late.keys[*index]);
        let affected: CoverageSet<K> = keys.cloned().map(Interval::point).collect();
        let record = RevisionRecord {
            version: snapshot.version() + 1,
            partition: revision.partition.clone(),
            affected: affected.intervals().to_vec(),
            rows: digest.rows(),
            checksum: digest.checksum(),
            id: revision.id,
            inputs: revision.inputs.clone(),
            change: Change::Late {
                rows: missing
                    .iter()
                    .zip(&row_digests)
                    .map(|((index, seq), row)| LateRow {
                        key: late.keys[*index].clone(),
                        seq: *seq,
                        source_position: revision.source_positions[*index].clone(),
                        checksum: row.checksum(),
                    })
                    .collect(),
            },
        };
        let mut records = vec![ServiceRecord::Revision(record.clone())];
        let new_facts = snapshot.new_facts(&terms.facts).into_iter();
        records.extend(new_facts.map(ServiceRecord::Fact));
        let lines = service_lines(&records)?;
        let actions = self
            .with_service_file(&lines, revision.attempt, &files)
            .await?;
        Ok((record, Some(actions)))
    }

    /// Replaces every row of a covered interval in one transaction.
    ///
    /// Files that also hold other rows are rewritten without the replaced
    /// ones. Coverage records that reach beyond the interval are cut at its
    /// bounds. The old files leave the latest version only: a reader of an
    /// earlier version still gets exactly the old rows.
    ///
    /// The correction is the new truth for the interval. A late retry of the
    /// replaced result is refused as conflicting. So is a correction with the
    /// identity of an earlier one that differs from it in the rows, the input
    /// versions, the source positions, the checkpoints or the artifacts.
    ///
    /// The facts of the terms change in the same transaction. See
    /// [`Publisher::publish_with`].
    pub async fn replace_interval(
        &mut self,
        correction: &Correction<K>,
        terms: &Terms,
    ) -> Result<Revised<K>> {
        let submission = &correction.submission;
        self.verify(submission)?;
        let [part] = submission.parts.as_slice() else {
            return Err(Error::InvalidInput(format!(
                "a correction has one interval, not {}",
                submission.parts.len()
            )));
        };
        for _ in 0..self.max_commit_attempts() {
            let assembling = self.assemble_correction(correction, part, terms);
            let (record, actions) = bound_by(terms.deadline, assembling).await?;
            if let Some(revised) = self
                .commit_change("PERPER CORRECTION", record, actions, terms)
                .await?
            {
                return Ok(revised);
            }
        }
        Err(self.contention())
    }

    /// Compares a correction with the latest version. Returns its record, and
    /// the log entries unless it was published.
    async fn assemble_correction(
        &mut self,
        correction: &Correction<K>,
        part: &Part<K>,
        terms: &Terms,
    ) -> Result<(RevisionRecord<K>, Option<Vec<Action>>)> {
        let submission = &correction.submission;
        let snapshot = self.refresh().await?.clone();
        let record = RevisionRecord {
            version: snapshot.version() + 1,
            partition: part.partition.clone(),
            affected: vec![part.interval.clone()],
            rows: part.rows,
            checksum: part.checksum,
            id: correction.id,
            inputs: part.inputs.clone(),
            change: Change::Correction {
                evidence: part.evidence().map(Checkpoint::from).collect(),
            },
        };
        let revisions = snapshot.revisions_since(0);
        let earlier = revisions.iter().find(|earlier| earlier.id == correction.id);
        if let Some(earlier) = earlier {
            let same = RevisionRecord {
                version: earlier.version,
                inputs: earlier.inputs.clone(),
                ..record.clone()
            };
            if same == *earlier && input_versions(&part.inputs) == input_versions(&earlier.inputs) {
                return Ok((same, None));
            }
        }
        self.check_terms(terms)?;
        if let Some(earlier) = earlier {
            return Err(Error::ConflictingContent {
                partition: part.partition.0.clone(),
                interval: part.interval.to_string(),
                reason: format!(
                    "version {} published this correction with other content or evidence",
                    earlier.version
                ),
            });
        }
        snapshot.check_unchanged_since(correction.based_on, part)?;
        self.check_uploads(submission).await?;

        let (mut actions, kept) = self.without_rows(&snapshot, submission, part).await?;
        let (removed, mut lines) = without_coverage(&snapshot, part).await?;
        actions.extend(removed);
        let mut records = vec![
            ServiceRecord::Coverage(CoverageRecord {
                version: record.version,
                part: part.clone(),
            }),
            ServiceRecord::Revision(record.clone()),
        ];
        let new_facts = snapshot.new_facts(&terms.facts).into_iter();
        records.extend(new_facts.map(ServiceRecord::Fact));
        lines.extend(service_lines(&records)?);
        let files: Vec<_> = kept.into_iter().chain(submission.files.clone()).collect();
        let added = self
            .with_service_file(&lines, submission.attempt, &files)
            .await?;
        actions.extend(added);
        Ok((record, Some(actions)))
    }

    /// Removes the files with rows of the part. Returns the entries for that
    /// and the uploaded files with the other rows.
    async fn without_rows(
        &self,
        snapshot: &Snapshot<K>,
        submission: &Submission<K>,
        part: &Part<K>,
    ) -> Result<(Vec<Action>, Vec<crate::files::DataFile<K>>)> {
        let now = snapshot.storage().clock().wall_millis();
        let (mut actions, mut kept) = (Vec::new(), Vec::new());
        for (file, _) in snapshot.files() {
            if !file.may_hold_keys(&part.partition.0, &part.interval) {
                continue;
            }
            let local = snapshot.fetch_data(file, Unrecorded::Download).await?;
            let (path, schema) = (file.path.clone(), snapshot.schema().clone());
            let (partition, interval) = (part.partition.0.clone(), part.interval.clone());
            let (rows, others) = tokio::task::spawn_blocking(move || -> Result<_> {
                let rows = read_data(local, &path, &schema)?;
                let others = select_rows::<K>(&schema, &rows, |name, key| {
                    *name != *partition || !interval.contains_key(key)
                })?;
                Ok((rows.num_rows(), others))
            })
            .await??;
            if others.num_rows() == rows {
                continue;
            }
            let group = FileGroup::Data(file.physical.clone());
            let gone = remove(&group, &file.path, file.size_bytes, now, true)?;
            actions.push(Action::Remove(gone));
            if others.num_rows() > 0 {
                let mut writer = FileWriter::create(snapshot.schema(), file.physical.as_deref())?;
                writer.write(&others)?;
                kept.extend(writer.finish(Origin::Publish, submission.attempt)?);
            }
        }
        Ok((actions, self.upload_all(kept).await?))
    }
}

impl<K: DurableKey> Snapshot<K> {
    /// Checks that the interval of a correction is covered and that nothing in
    /// it was published after the version the correction is based on.
    fn check_unchanged_since(&self, version: u64, part: &Part<K>) -> Result<()> {
        if version > self.version() {
            return Err(Error::InvalidInput(format!(
                "the correction is based on version {version}, the latest is {}",
                self.version()
            )));
        }
        let coverage = self.coverage(&part.partition);
        if let Some(gap) = coverage.uncovered_within(&part.interval).first() {
            return Err(Error::InvalidInput(format!(
                "{gap} of partition `{}` is not covered yet, publish it instead",
                part.partition.0
            )));
        }
        let published = self
            .coverage_records()
            .iter()
            .filter(|record| record.part.partition == part.partition)
            .filter(|record| record.part.interval.intersects(&part.interval))
            .map(|record| record.version);
        let revised = self
            .revisions_since(version)
            .iter()
            .filter(|record| record.partition == part.partition)
            .filter(|record| {
                let mut affected = record.affected.iter();
                affected.any(|keys| keys.intersects(&part.interval))
            })
            .map(|record| record.version);
        match published.chain(revised).find(|changed| *changed > version) {
            Some(changed) => Err(Error::ConflictingContent {
                partition: part.partition.0.clone(),
                interval: part.interval.to_string(),
                reason: format!(
                    "version {changed} changed it after version {version}, which the correction \
                     is based on"
                ),
            }),
            None => Ok(()),
        }
    }
}

/// Removes the service files whose coverage the part replaces. Returns the
/// entries for that and the records that stay: unrelated ones as they are, and
/// the pieces of cut ones.
async fn without_coverage<K: DurableKey>(
    snapshot: &Snapshot<K>,
    part: &Part<K>,
) -> Result<(Vec<Action>, Vec<String>)> {
    let now = snapshot.storage().clock().wall_millis();
    let replaced: CoverageSet<K> = [part.interval.clone()].into_iter().collect();
    let (mut actions, mut kept) = (Vec::new(), Vec::new());
    for file in snapshot.raw().service.iter() {
        let Some(lines) = snapshot.raw().service_lines.get(&file.path) else {
            return Err(Error::corrupt(&file.path, "the service file was not read"));
        };
        let mut is_affected = false;
        let mut others = Vec::new();
        for line in lines.iter() {
            let record: ServiceRecord<K> =
                serde_json::from_str(line).map_err(|error| Error::corrupt(&file.path, error))?;
            match record {
                ServiceRecord::Coverage(record)
                    if record.part.partition == part.partition
                        && record.part.interval.intersects(&part.interval) =>
                {
                    is_affected = true;
                    for piece in replaced.uncovered_within(&record.part.interval) {
                        let content = snapshot.published_content(&part.partition, &piece).await?;
                        let cut = ServiceRecord::Coverage(CoverageRecord {
                            version: record.version,
                            part: record.part.restrict(&piece, &content.original()),
                        });
                        others.extend(service_lines(&[cut])?);
                    }
                }
                _ => others.push(line.clone()),
            }
        }
        if is_affected {
            let gone = remove(&FileGroup::Service, &file.path, file.size_bytes, now, true)?;
            actions.push(Action::Remove(gone));
            kept.extend(others);
        }
    }
    Ok((actions, kept))
}
