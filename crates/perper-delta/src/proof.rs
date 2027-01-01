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

use std::collections::BTreeSet;

use arrow::array::RecordBatch;

use crate::cache::Unrecorded;
use crate::codec::DurableKey;
use crate::error::{Error, Result};
use crate::files::{DataFile, open_data};
use crate::receipts::{PartDigests, check_statistics};
use crate::rows::RowSetDigest;
use crate::service::Part;
use crate::table::Snapshot;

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
    pub(crate) async fn prove_rows(&self, files: &[(&DataFile<K>, RecordBatch)]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let schema = self.schema();
        let published = || self.coverage_records().iter().map(|record| &record.part);
        let mut digests = PartDigests::new(published());
        for (file, rows) in files {
            check_statistics(file, schema, [Ok(rows.clone())])?;
            if digests.add(schema, rows)?.len() != rows.num_rows() {
                return Err(Error::corrupt(
                    &file.path,
                    "it holds rows that no published part covers",
                ));
            }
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
        let (parts, found): (Vec<&Part<K>>, Vec<RowSetDigest>) = published()
            .zip(digests.finish())
            .filter(|(part, _)| files.iter().any(|(file, _)| holds(file, part)))
            .filter(|(part, found)| {
                *found != self.recorded_content(part) || others.iter().any(|file| holds(file, part))
            })
            .unzip();

        let mut elsewhere = PartDigests::new(parts.iter().copied());
        for file in others {
            if !parts.iter().any(|part| holds(file, part)) {
                continue;
            }
            // A copy of it in the cache would be as unproven as the object.
            let local = self.fetch_data(file, Unrecorded::Download).await?;
            for batch in open_data(local, &file.path, schema)? {
                let batch = batch.map_err(|error| Error::corrupt(&file.path, error))?;
                elsewhere.add(schema, &batch)?;
            }
        }
        for ((part, mut found), rest) in parts.into_iter().zip(found).zip(elsewhere.finish()) {
            found.merge(&rest);
            let expected = self.recorded_content(part);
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
}
