//! Checks that uploads are what a submission says they are (spec §5.2).
//!
//! A submission is plain data that may come from another process, and an
//! object can be damaged after its upload. A submission is therefore trusted
//! only when this process wrote its files itself and the store still reports
//! the same objects. Otherwise the files are read back.

use std::collections::BTreeMap;
use std::fs::File;

use arrow::array::RecordBatch;
use futures::{StreamExt as _, TryStreamExt as _};
use object_store::ObjectStoreExt as _;
use perper_core::identity::Digest;
use perper_core::interval::Interval;
use sha2::{Digest as _, Sha256};

use crate::cache::Unrecorded;
use crate::codec::DurableKey;
use crate::error::{Error, Result};
use crate::files::{DataFile, open_data};
use crate::rows::{RowSetDigest, row_index, take_rows};
use crate::schema::{DatasetSchema, logical_column};
use crate::service::Part;
use crate::storage::Storage;
use crate::table::{FETCH_CONCURRENCY, Snapshot};
use crate::writer::Submission;

/// The value of a receipt for a whole submission, which has no entity tag.
const VERIFIED: Option<&str> = Some("verified");

impl<K: DurableKey> Submission<K> {
    fn receipt_name(&self) -> Result<String> {
        let digest = Digest::from_bytes(Sha256::digest(serde_json::to_vec(self)?).into());
        Ok(format!("submission {digest}"))
    }

    /// Remembers that this process wrote exactly these rows to these files.
    pub(crate) fn add_receipt(&self, storage: &Storage) -> Result<()> {
        storage.add_receipt(self.receipt_name()?, VERIFIED);
        Ok(())
    }
}

impl<K: DurableKey> Snapshot<K> {
    /// Checks the files and the artifacts of a submission: that they exist
    /// and that their content is the recorded one.
    pub(crate) async fn check_uploads(&self, submission: &Submission<K>) -> Result<()> {
        // Collected first: a stream over borrowed items would make the
        // caller's future impossible to spawn.
        let checks: Vec<_> = submission
            .files
            .iter()
            .map(|file| self.is_unchanged_upload(file))
            .collect();
        let unchanged = futures::stream::iter(checks)
            .buffer_unordered(FETCH_CONCURRENCY)
            .try_fold(true, |all, one| std::future::ready(Ok(all && one)))
            .await?;
        let receipt = submission.receipt_name()?;
        if !unchanged || !self.storage().has_receipt(&receipt, VERIFIED) {
            for file in &submission.files {
                self.read_back(file).await?;
            }
            self.compare_rows(submission).await?;
            submission.add_receipt(self.storage())?;
        }
        for part in &submission.parts {
            for evidence in part.evidence() {
                for artifact in evidence.artifacts {
                    self.storage()
                        .check_artifact(self.stream(), artifact)
                        .await?;
                }
            }
        }
        Ok(())
    }

    /// Whether this process has verified the object as it is now.
    async fn is_unchanged_upload(&self, file: &DataFile<K>) -> Result<bool> {
        let object = self.storage().table_object(self.stream(), &file.path);
        let stored = match self.storage().object_store().head(&object).await {
            Ok(stored) => stored,
            Err(object_store::Error::NotFound { .. }) => {
                return Err(Error::corrupt(&file.path, "the uploaded file is missing"));
            }
            Err(error) => return Err(error.into()),
        };
        if stored.size != file.size_bytes {
            let reason = format!("{} bytes instead of {}", stored.size, file.size_bytes);
            return Err(Error::corrupt(&file.path, reason));
        }
        Ok(self.storage().has_receipt(&object, stored.e_tag.as_deref()))
    }

    /// Reads an uploaded file and compares its hash and its statistics.
    async fn read_back(&self, file: &DataFile<K>) -> Result<()> {
        let Some(expected) = file.sha256 else {
            return Err(Error::InvalidInput(format!(
                "{} is submitted without its SHA-256",
                file.path
            )));
        };
        let object = self.storage().table_object(self.stream(), &file.path);
        let before = self.storage().object_store().head(&object).await?;
        let local = self
            .storage()
            .fetch_parquet(
                self.table_id(),
                &object,
                file.size_bytes,
                None,
                Unrecorded::Download,
            )
            .await?;
        let (declared, schema) = (file.clone(), self.schema().clone());
        let checked =
            tokio::task::spawn_blocking(move || check_file(local, &declared, &expected, &schema))
                .await?;
        if let Err(error) = checked {
            self.storage().forget_copy(self.table_id(), &object)?;
            return Err(error);
        }
        // An object that was replaced meanwhile gets a receipt that will not
        // match, and is read again.
        self.storage().add_receipt(&object, before.e_tag.as_deref());
        Ok(())
    }

    /// Checks that the files hold exactly the rows of the parts.
    async fn compare_rows(&self, submission: &Submission<K>) -> Result<()> {
        let files = &submission.files;
        let mut digests = PartDigests::new(&submission.parts);
        let first = files.iter().map(|file| &file.min_key).min();
        let last = files.iter().map(|file| &file.max_key).max();
        if let (Some(first), Some(last)) = (first, last) {
            let range = Interval::closed(first.clone(), last.clone())
                .map_err(|error| Error::InvalidRange(error.to_string()))?;
            // Rows of other partitions are missed here, but not in the count.
            let partitions = digests.partitions();
            let mut scan = self.scan_uploaded(files, partitions, range);
            while let Some(batch) = scan.next_positioned().await? {
                let covered = digests.add(self.schema(), &batch)?;
                if covered.len() != batch.num_rows() {
                    return Err(Error::InvalidInput(
                        "the files hold rows that no submitted part covers".into(),
                    ));
                }
            }
        }
        let in_files: u64 = files.iter().map(|file| file.rows).sum();
        let digests = digests.finish();
        let found: u64 = digests.iter().map(RowSetDigest::rows).sum();
        if found != in_files {
            return Err(Error::InvalidInput(format!(
                "the files hold {in_files} rows, only {found} of them in submitted partitions"
            )));
        }
        for (part, digest) in submission.parts.iter().zip(&digests) {
            if (part.rows, part.checksum) != (digest.rows(), digest.checksum()) {
                return Err(Error::InvalidInput(format!(
                    "{} of partition `{}` declares {} rows with checksum {}, the files hold {digest}",
                    part.interval, part.partition.0, part.rows, part.checksum
                )));
            }
        }
        Ok(())
    }
}

/// Compares a local copy with the description of the file.
fn check_file<K: DurableKey>(
    local: File,
    file: &DataFile<K>,
    expected: &Digest,
    schema: &DatasetSchema,
) -> Result<()> {
    let corrupt = |reason: String| Error::corrupt(&file.path, reason);
    let found = crate::cache::file_digest(&local).map_err(Error::local(&*file.path))?;
    if found != *expected {
        return Err(corrupt(format!(
            "the SHA-256 is {found} instead of {expected}"
        )));
    }
    let batches = open_data(local, &file.path, schema)?;
    check_statistics(
        file,
        schema,
        batches.map(|batch| batch.map_err(|error| corrupt(error.to_string()))),
    )
}

/// Compares all rows of a file with the statistics in its description.
pub(crate) fn check_statistics<K: DurableKey>(
    file: &DataFile<K>,
    schema: &DatasetSchema,
    batches: impl IntoIterator<Item = Result<RecordBatch>>,
) -> Result<()> {
    let mut actual: Option<DataFile<K>> = None;
    for batch in batches {
        let batch = batch?;
        let keys = K::from_array(batch.column(schema.key_index()))?;
        let partitions = logical_column(&batch)?;
        let Some(first) = keys.first() else { continue };
        let actual = actual.get_or_insert_with(|| DataFile {
            rows: 0,
            min_key: first.clone(),
            max_key: first.clone(),
            min_partition: partitions.value(0).to_owned(),
            max_partition: partitions.value(0).to_owned(),
            ..file.clone()
        });
        actual.rows += batch.num_rows() as u64;
        actual.widen(keys, partitions);
    }
    if actual.as_ref() != Some(file) {
        return Err(Error::corrupt(
            &file.path,
            "the statistics do not match the rows",
        ));
    }
    Ok(())
}

/// The content of many disjoint parts, collected in one pass over the rows.
pub(crate) struct PartDigests<'a, K> {
    /// The parts of every partition by key, with their index in the input.
    parts: BTreeMap<&'a str, Vec<(&'a Interval<K>, usize)>>,
    digests: Vec<RowSetDigest>,
}

impl<'a, K: DurableKey> PartDigests<'a, K> {
    pub(crate) fn new(parts: impl IntoIterator<Item = &'a Part<K>>) -> Self {
        let mut by_partition: BTreeMap<_, Vec<_>> = BTreeMap::new();
        let mut digests = Vec::new();
        for (index, part) in parts.into_iter().enumerate() {
            digests.push(RowSetDigest::default());
            let partition = by_partition.entry(part.partition.0.as_str()).or_default();
            partition.push((&part.interval, index));
        }
        for intervals in by_partition.values_mut() {
            intervals.sort_by(|(a, _), (b, _)| a.cmp_start(b));
        }
        Self {
            parts: by_partition,
            digests,
        }
    }

    /// The partitions of the parts, sorted and distinct.
    pub(crate) fn partitions(&self) -> Vec<String> {
        self.parts.keys().map(|name| (*name).to_owned()).collect()
    }

    /// The content of every part, in the order of the input.
    pub(crate) fn finish(self) -> Vec<RowSetDigest> {
        self.digests
    }

    /// Adds every row to the part that covers it. Returns the covered rows.
    pub(crate) fn add(&mut self, schema: &DatasetSchema, batch: &RecordBatch) -> Result<Vec<u32>> {
        let keys = K::from_array(batch.column(schema.key_index()))?;
        let mut covered = Vec::new();
        let mut rows: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
        for (row, partition) in logical_column(batch)?.iter().flatten().enumerate() {
            let intervals = self.parts.get(partition).map_or(&[][..], Vec::as_slice);
            let point = Interval::point(keys[row].clone());
            let next =
                intervals.partition_point(|(interval, _)| point.starts_after(interval.upper()));
            if let Some((interval, index)) = intervals.get(next)
                && interval.contains_key(&keys[row])
            {
                let row = row_index(row)?;
                rows.entry(*index).or_default().push(row);
                covered.push(row);
            }
        }
        for (index, rows) in rows {
            self.digests[index].add_batch(schema, &take_rows(batch, rows)?)?;
        }
        Ok(covered)
    }
}
