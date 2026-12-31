//! Which rows a scan returns, and reading only what can hold them.
//!
//! Three steps leave out more and more of a file. The statistics of its row
//! groups and pages rule out most of it without reading any rows. The key and
//! the position columns of the rest are decoded next and select the rows. Only
//! for these rows the other columns are decoded.

use std::fs::File;
use std::sync::Arc;

use arrow::array::{Array as _, ArrayRef, AsArray as _, BooleanArray, RecordBatch};
use arrow::compute::filter_record_batch;
use arrow::error::ArrowError;
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::statistics::StatisticsConverter;
use parquet::arrow::arrow_reader::{
    ArrowPredicateFn, ParquetRecordBatchReader, RowFilter, RowSelection, RowSelectionPolicy,
    RowSelector,
};
use parquet::file::metadata::{PageIndexPolicy, ParquetMetaData};
use perper_core::interval::Interval;

use crate::codec::DurableKey;
use crate::error::{Error, Result};
use crate::files::{DataFile, data_reader, open_data};
use crate::schema::{DatasetSchema, LOGICAL_COLUMN, logical_column, seq_column};

/// Which rows a scan returns.
#[derive(Debug)]
pub(crate) struct Filter<K> {
    pub schema: DatasetSchema,
    /// Sorted and distinct.
    pub partitions: Vec<String>,
    pub range: Interval<K>,
    /// Only rows after this key, partition and position.
    pub resume_after: Option<(K, String, u64)>,
}

impl<K: DurableKey> Filter<K> {
    /// The smallest key that can be selected.
    pub(crate) fn first_key(&self) -> &K {
        let lower = self.range.lower().key();
        match &self.resume_after {
            Some((key, ..)) => key.max(lower),
            None => lower,
        }
    }

    pub(crate) fn may_match(&self, file: &DataFile<K>) -> bool {
        self.may_match_keys(&file.min_key, &file.max_key)
            && self.may_match_partitions(&file.min_partition, &file.max_partition)
    }

    /// Whether rows with keys between two bounds can be selected.
    fn may_match_keys(&self, min: &K, max: &K) -> bool {
        Interval::closed(min.clone(), max.clone()).is_ok_and(|keys| keys.intersects(&self.range))
            && max >= self.first_key()
    }

    /// Whether rows of partitions between two bounds can be selected.
    fn may_match_partitions(&self, min: &str, max: &str) -> bool {
        let first = self.partitions.partition_point(|name| **name < *min);
        self.partitions
            .get(first)
            .is_some_and(|name| **name <= *max)
    }

    /// Whether every row of a file is selected.
    fn matches_all(&self, file: &DataFile<K>) -> bool {
        self.resume_after.is_none()
            && self.range.contains_key(&file.min_key)
            && self.range.contains_key(&file.max_key)
            && file.min_partition == file.max_partition
            && self.partition_index(&file.min_partition).is_some()
    }

    pub(crate) fn partition_index(&self, partition: &str) -> Option<usize> {
        self.partitions
            .binary_search_by(|name| name.as_str().cmp(partition))
            .ok()
    }

    /// Which rows are selected. The batch needs only the key and the position
    /// columns.
    pub(crate) fn select(&self, batch: &RecordBatch) -> Result<BooleanArray> {
        let key_column = self.schema.key_column();
        let keys = batch
            .column_by_name(key_column)
            .ok_or_else(|| Error::corrupt(key_column, "the key column is missing"))?;
        let keys = K::from_array(keys)?;
        let partitions = logical_column(batch)?;
        let seqs = seq_column(batch)?;
        Ok((0..batch.num_rows())
            .map(|row| {
                let key = &keys[row];
                let wanted = self.range.contains_key(key) && {
                    let partition = partitions.value(row);
                    self.partition_index(partition).is_some()
                        && self.resume_after.as_ref().is_none_or(|(last, name, seq)| {
                            (key, partition, seqs.value(row).cast_unsigned())
                                > (last, name.as_str(), *seq)
                        })
                };
                Some(wanted)
            })
            .collect())
    }

    /// The selected rows of a batch.
    pub(crate) fn apply(&self, batch: &RecordBatch) -> Result<RecordBatch> {
        Ok(filter_record_batch(batch, &self.select(batch)?)?)
    }

    /// Reads the selected rows of a file, in the order of the file. Of the file
    /// as a whole only the statistics are read, and of the pages that can hold
    /// selected rows the key and the position columns.
    ///
    /// When its description says that every row is selected, the file is read
    /// as it is, so [`Filter::apply`] still has to check the rows.
    pub(crate) fn open(
        self: &Arc<Self>,
        local: File,
        file: &DataFile<K>,
    ) -> Result<ParquetRecordBatchReader> {
        if self.matches_all(file) {
            return open_data(local, &file.path, &self.schema);
        }
        let reader = data_reader(local, &file.path, &self.schema, PageIndexPolicy::Optional)?;
        let metadata = Arc::clone(reader.metadata());
        let columns = self.columns();
        let groups = self.row_groups(&columns, &metadata)?;
        let pages = self.pages(&columns, &metadata, &groups)?;

        let first_position = self.schema.arrow().fields().len();
        let roots = [self.schema.key_index(), first_position, first_position + 1];
        let projection = ProjectionMask::roots(metadata.file_metadata().schema_descr(), roots);
        let filter = Arc::clone(self);
        let select = ArrowPredicateFn::new(projection, move |batch| {
            filter
                .select(&batch)
                .map_err(|error| ArrowError::ExternalError(Box::new(error)))
        });
        let reader = match pages {
            Some(pages) => reader.with_row_selection(pages),
            None => reader,
        };
        // The default policy decodes everything between short runs of rows.
        Ok(reader
            .with_row_selection_policy(RowSelectionPolicy::Selectors)
            .with_row_groups(groups)
            .with_row_filter(RowFilter::new(vec![Box::new(select)]))
            .build()?)
    }

    /// The columns whose statistics can rule out rows, each with its test for
    /// a smallest and a greatest value.
    fn columns(&self) -> [(&str, Test<'_>); 2] {
        let keys = |min: &ArrayRef, max: &ArrayRef| {
            let key = |array| K::from_array(array).ok()?.pop();
            let (min, max) = (key(min)?, key(max)?);
            Some(min > max || self.may_match_keys(&min, &max))
        };
        let partitions = |min: &ArrayRef, max: &ArrayRef| {
            let (min, max) = (min.as_string_opt::<i32>()?, max.as_string_opt::<i32>()?);
            let (min, max) = (min.value(0), max.value(0));
            Some(min > max || self.may_match_partitions(min, max))
        };
        [
            (self.schema.key_column(), Box::new(keys)),
            (LOGICAL_COLUMN, Box::new(partitions)),
        ]
    }

    /// The row groups that can hold selected rows. Bounds in the deprecated
    /// format rule out nothing, because their order of texts is not defined.
    fn row_groups(
        &self,
        columns: &[(&str, Test<'_>)],
        metadata: &ParquetMetaData,
    ) -> Result<Vec<usize>> {
        let schema = self.schema.data_file_schema();
        let mut kept: Vec<usize> = (0..metadata.num_row_groups()).collect();
        for (name, test) in columns {
            let parquet = metadata.file_metadata().schema_descr();
            let statistics = StatisticsConverter::try_new(name, &schema, parquet)?;
            let mins = statistics.row_group_mins(metadata.row_groups())?;
            let maxes = statistics.row_group_maxes(metadata.row_groups())?;
            let is_deprecated = |group: usize| {
                let column = statistics.parquet_column_index();
                let bounds =
                    column.and_then(|column| metadata.row_group(group).column(column).statistics());
                bounds.is_some_and(|bounds| bounds.is_min_max_deprecated())
            };
            kept.retain(|group| is_deprecated(*group) || may_hold(test, &mins, &maxes, *group));
        }
        Ok(kept)
    }

    /// The rows of the given row groups in pages that can hold selected rows.
    /// `None` when the file has no complete page index.
    fn pages(
        &self,
        columns: &[(&str, Test<'_>)],
        metadata: &ParquetMetaData,
        groups: &[usize],
    ) -> Result<Option<RowSelection>> {
        let (Some(values), Some(offsets)) = (metadata.column_index(), metadata.offset_index())
        else {
            return Ok(None);
        };
        let schema = self.schema.data_file_schema();
        let mut kept: Option<RowSelection> = None;
        for (name, test) in columns {
            let parquet = metadata.file_metadata().schema_descr();
            let statistics = StatisticsConverter::try_new(name, &schema, parquet)?;
            let has_pages = |group: &usize| {
                let column = statistics.parquet_column_index();
                let pages = column.and_then(|column| offsets.get(*group)?.get(column));
                pages.is_some_and(|pages| !pages.page_locations().is_empty())
            };
            if !groups.iter().all(has_pages) {
                return Ok(None);
            }
            let mins = statistics.data_page_mins(values, offsets, groups)?;
            let maxes = statistics.data_page_maxes(values, offsets, groups)?;
            let rows = statistics.data_page_row_counts(offsets, metadata.row_groups(), groups)?;
            let Some(rows) =
                rows.filter(|rows| (mins.len(), maxes.len()) == (rows.len(), rows.len()))
            else {
                return Ok(None);
            };
            let selectors: Vec<RowSelector> = (0..rows.len())
                .map(|page| RowSelector {
                    row_count: rows.value(page) as usize,
                    skip: !may_hold(test, &mins, &maxes, page),
                })
                .collect();
            let selection = RowSelection::from(selectors);
            kept = Some(match kept {
                Some(kept) => kept.intersection(&selection),
                None => selection,
            });
        }
        Ok(kept)
    }
}

/// Whether rows with values between two bounds, each an array of one value,
/// can be selected. `None` when the bounds cannot be read.
type Test<'a> = Box<dyn Fn(&ArrayRef, &ArrayRef) -> Option<bool> + 'a>;

/// Whether the statistics at `index` allow selected rows. Absent statistics
/// allow everything.
fn may_hold(test: &Test<'_>, mins: &ArrayRef, maxes: &ArrayRef, index: usize) -> bool {
    if mins.is_null(index) || maxes.is_null(index) {
        return true;
    }
    test(&mins.slice(index, 1), &maxes.slice(index, 1)).unwrap_or(true)
}
