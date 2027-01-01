//! Proof that files which the log has no SHA-256 of still hold what was
//! published.
//!
//! Earlier versions of this library did not record the SHA-256 of a file, so
//! nothing shows that such an object was damaged after its publication. The
//! service records do: every row belongs to exactly one published part, and
//! the table keeps the number and the checksum of the rows of each.
//!
//! What is proven is the content of the table. If two files in different
//! physical partitions have exchanged rows of the same part, and their
//! statistics still match, this is not noticed: the part has the same rows.

use std::collections::{BTreeSet, HashMap};

use arrow::array::RecordBatch;

use crate::cache::Unrecorded;
use crate::codec::DurableKey;
use crate::error::{Error, Result};
use crate::files::{DataFile, open_data};
use crate::receipts::{PartDigests, check_statistics};
use crate::rows::RowSetDigest;
use crate::service::Part;
use crate::table::Snapshot;

/// What files hold of the published parts, by path: the index of a part among
/// the coverage records of the version, and the sum of its rows in the file.
pub(crate) type PartContents = HashMap<String, Vec<(usize, RowSetDigest)>>;

impl<K: DurableKey> Snapshot<K> {
    /// Checks that these are the published rows of active files that have no
    /// SHA-256 in the log. Whoever gives such rows a digest has to call this
    /// first, with the rows as they were read for that purpose.
    ///
    /// A checksum covers a whole part. So the other files that can have rows of
    /// a part are read too, also when the given files seem to hold all of it: a
    /// row can be in both. A part that is in the given files alone costs no
    /// reading. If a part does not match, the error names all files without a
    /// SHA-256 that can have rows of it, since any of them can be the damaged one.
    ///
    /// `known` starts empty and belongs to one version. It spares a run with many
    /// proofs from reading the other files again for each of them. The given rows
    /// are always proven themselves, whatever was known of their files.
    pub(crate) async fn prove_rows(
        &self,
        files: &[(&DataFile<K>, RecordBatch)],
        known: &mut PartContents,
    ) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let published = || self.coverage_records().iter().map(|record| &record.part);
        let mut found = vec![RowSetDigest::default(); published().count()];
        for (file, rows) in files {
            let content = self.part_content(file, [Ok(rows.clone())])?;
            merge_parts(&mut found, &content);
            known.insert(file.path.clone(), content);
        }

        let given: BTreeSet<&str> = files.iter().map(|(file, _)| file.path.as_str()).collect();
        let active = || self.files().iter().map(|(file, _)| file);
        let others: Vec<&DataFile<K>> = active()
            .filter(|file| !given.contains(file.path.as_str()))
            .collect();
        let holds = |file: &DataFile<K>, part: &Part<K>| {
            file.may_hold_keys(&part.partition.0, &part.interval)
        };
        // The given files can have lost all rows of a part, so their statistics
        // tell which parts to look at, not their rows.
        let parts: Vec<(usize, &Part<K>)> = published()
            .enumerate()
            .filter(|(_, part)| files.iter().any(|(file, _)| holds(file, part)))
            .filter(|(index, part)| {
                found[*index] != self.recorded_content(part)
                    || others.iter().any(|file| holds(file, part))
            })
            .collect();

        for file in others {
            if !parts.iter().any(|(_, part)| holds(file, part)) {
                continue;
            }
            if let Some(content) = known.get(&file.path) {
                merge_parts(&mut found, content);
                continue;
            }
            // A copy of it in the cache would be as unproven as the object.
            let local = self.fetch_data(file, Unrecorded::Download).await?;
            let batches = open_data(local, &file.path, self.schema())?
                .map(|batch| batch.map_err(|error| Error::corrupt(&file.path, error)));
            let content = self.part_content(file, batches)?;
            merge_parts(&mut found, &content);
            known.insert(file.path.clone(), content);
        }
        for (index, part) in parts {
            let (found, expected) = (found[index], self.recorded_content(part));
            if found != expected {
                let suspects: Vec<&str> = active()
                    .filter(|file| file.sha256.is_none() && holds(file, part))
                    .map(|file| file.path.as_str())
                    .collect();
                return Err(Error::corrupt(
                    suspects.join(", "),
                    format!(
                        "{} of partition `{}` was published with {expected}, the files hold {found}",
                        part.interval, part.partition.0
                    ),
                ));
            }
        }
        Ok(())
    }

    /// What a file holds of every published part. Parts without rows are left
    /// out. The rows of a file without a SHA-256 must also match its statistics:
    /// readers trust them, and a row outside of them would not be found.
    fn part_content(
        &self,
        file: &DataFile<K>,
        batches: impl IntoIterator<Item = Result<RecordBatch>>,
    ) -> Result<Vec<(usize, RowSetDigest)>> {
        let schema = self.schema();
        let parts = self.coverage_records().iter().map(|record| &record.part);
        let mut digests = PartDigests::new(parts);
        let mut is_covered = true;
        let batches =
            batches
                .into_iter()
                .map(|batch: Result<RecordBatch>| -> Result<RecordBatch> {
                    let batch = batch?;
                    is_covered &= digests.add(schema, &batch)?.len() == batch.num_rows();
                    Ok(batch)
                });
        if file.sha256.is_none() {
            check_statistics(file, schema, batches)?;
        } else {
            for batch in batches {
                batch?;
            }
        }
        if !is_covered {
            return Err(Error::corrupt(
                &file.path,
                "it holds rows that no published part covers",
            ));
        }
        let digests = digests.finish().into_iter().enumerate();
        Ok(digests.filter(|(_, digest)| digest.rows() > 0).collect())
    }
}

fn merge_parts(found: &mut [RowSetDigest], content: &[(usize, RowSetDigest)]) {
    for (index, digest) in content {
        found[*index].merge(digest);
    }
}
