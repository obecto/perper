//! Logical content of rows, independent of files, compression and batches.

use std::fmt;

use arrow::array::{Array, ArrayRef, ArrowPrimitiveType, AsArray, RecordBatch, UInt32Array};
use arrow::datatypes::{
    DataType, Date32Type, Decimal128Type, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type,
    Int64Type, TimestampMicrosecondType,
};
use perper_core::identity::Digest;
use sha2::{Digest as _, Sha256};

use crate::codec::DurableKey;
use crate::error::{Error, Result};
use crate::schema::{DatasetSchema, logical_column, seq_column};

/// The checksum of a set of positioned rows (spec §5.2).
///
/// It is the sum, modulo 2^256, of the SHA-256 of every row together with its
/// position inside the key. A position is unique, so the sum identifies the
/// ordered content while staying independent of how the rows were split into
/// batches, files and parts. It detects differing content, it is not a defence
/// against someone who constructs collisions on purpose.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowSetDigest {
    limbs: [u64; 4],
    rows: u64,
}

impl RowSetDigest {
    /// How many rows were added.
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// The checksum as an identifier digest.
    pub fn checksum(&self) -> Digest {
        let mut bytes = [0_u8; 32];
        for (chunk, limb) in bytes.chunks_exact_mut(8).zip(self.limbs) {
            chunk.copy_from_slice(&limb.to_le_bytes());
        }
        Digest::from_bytes(bytes)
    }

    /// The set that a service record describes.
    pub(crate) fn recorded(rows: u64, checksum: &Digest) -> Self {
        Self {
            limbs: limbs(checksum.as_bytes()),
            rows,
        }
    }

    /// Adds the rows of another set.
    pub fn merge(&mut self, other: &Self) {
        self.add_limbs(other.limbs);
        self.rows += other.rows;
    }

    /// Adds every row of a data file batch. The logical partition is not part
    /// of the content, callers digest one partition at a time.
    pub(crate) fn add_batch(&mut self, schema: &DatasetSchema, batch: &RecordBatch) -> Result<()> {
        for_each_row(schema, batch, |row| self.merge(&row))
    }

    /// Every row of a data file batch as a set of its own. For small batches:
    /// the result takes 40 bytes per row.
    pub(crate) fn of_rows(schema: &DatasetSchema, batch: &RecordBatch) -> Result<Vec<Self>> {
        let mut rows = Vec::with_capacity(batch.num_rows());
        for_each_row(schema, batch, |row| rows.push(row))?;
        Ok(rows)
    }

    fn of_row(encoded: &[u8]) -> Self {
        let hash: [u8; 32] = Sha256::digest(encoded).into();
        Self {
            limbs: limbs(&hash),
            rows: 1,
        }
    }

    fn add_limbs(&mut self, other: [u64; 4]) {
        let mut carry = false;
        for (limb, added) in self.limbs.iter_mut().zip(other) {
            let (sum, first) = limb.overflowing_add(added);
            let (sum, second) = sum.overflowing_add(u64::from(carry));
            *limb = sum;
            carry = first || second;
        }
    }
}

/// The little-endian number in a digest, the lowest limb first.
fn limbs(bytes: &[u8; 32]) -> [u64; 4] {
    let mut limbs = [0_u64; 4];
    for (limb, chunk) in limbs.iter_mut().zip(bytes.chunks_exact(8)) {
        *limb = chunk
            .iter()
            .rev()
            .fold(0, |value, byte| (value << 8) | u64::from(*byte));
    }
    limbs
}

impl fmt::Display for RowSetDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} rows, {}", self.rows, self.checksum())
    }
}

/// Hands over the digest of one row after the other. Nothing is kept, so the
/// memory does not depend on the number of rows.
fn for_each_row(
    schema: &DatasetSchema,
    batch: &RecordBatch,
    mut visit: impl FnMut(RowSetDigest),
) -> Result<()> {
    let seqs = seq_column(batch)?;
    let values = &batch.columns()[..schema.arrow().fields().len()];
    let mut encoded = Vec::new();
    for row in 0..batch.num_rows() {
        encoded.clear();
        encoded.extend_from_slice(b"perper.v2.row");
        encoded.extend_from_slice(&seqs.value(row).to_le_bytes());
        for column in values {
            encode_value(column, row, &mut encoded)?;
        }
        visit(RowSetDigest::of_row(&encoded));
    }
    Ok(())
}

/// Appends a self-delimiting, bit-exact encoding of one value. List kinds and
/// text or binary offset widths do not differ, null and every NaN pattern do.
fn encode_value(array: &ArrayRef, row: usize, out: &mut Vec<u8>) -> Result<()> {
    if array.is_null(row) {
        out.push(0);
        return Ok(());
    }
    out.push(1);
    match array.data_type() {
        DataType::Boolean => out.push(u8::from(array.as_boolean().value(row))),
        DataType::Int8 => encode_native::<Int8Type>(array, row, out),
        DataType::Int16 => encode_native::<Int16Type>(array, row, out),
        DataType::Int32 => encode_native::<Int32Type>(array, row, out),
        DataType::Int64 => encode_native::<Int64Type>(array, row, out),
        DataType::Float32 => encode_native::<Float32Type>(array, row, out),
        DataType::Float64 => encode_native::<Float64Type>(array, row, out),
        DataType::Date32 => encode_native::<Date32Type>(array, row, out),
        DataType::Timestamp(..) => encode_native::<TimestampMicrosecondType>(array, row, out),
        DataType::Decimal128(..) => encode_native::<Decimal128Type>(array, row, out),
        DataType::Utf8 => encode_bytes(array.as_string::<i32>().value(row).as_bytes(), out),
        DataType::LargeUtf8 => encode_bytes(array.as_string::<i64>().value(row).as_bytes(), out),
        DataType::Binary => encode_bytes(array.as_binary::<i32>().value(row), out),
        DataType::LargeBinary => encode_bytes(array.as_binary::<i64>().value(row), out),
        DataType::List(_) => encode_items(&array.as_list::<i32>().value(row), out)?,
        DataType::LargeList(_) => encode_items(&array.as_list::<i64>().value(row), out)?,
        DataType::FixedSizeList(..) => {
            encode_items(&array.as_fixed_size_list().value(row), out)?;
        }
        DataType::Struct(_) => {
            for column in array.as_struct().columns() {
                encode_value(column, row, out)?;
            }
        }
        other => {
            return Err(Error::UnsupportedSchema(format!("{other} has no encoding")));
        }
    }
    Ok(())
}

fn encode_native<T: ArrowPrimitiveType>(array: &ArrayRef, row: usize, out: &mut Vec<u8>) {
    use arrow::datatypes::ToByteSlice as _;
    out.extend_from_slice(array.as_primitive::<T>().value(row).to_byte_slice());
}

fn encode_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn encode_items(items: &ArrayRef, out: &mut Vec<u8>) -> Result<()> {
    out.extend_from_slice(&(items.len() as u64).to_le_bytes());
    (0..items.len()).try_for_each(|item| encode_value(items, item, out))
}

/// Copies the given rows, in the given order, into a batch of its own.
pub(crate) fn take_rows(batch: &RecordBatch, rows: Vec<u32>) -> Result<RecordBatch> {
    Ok(arrow::compute::take_record_batch(
        batch,
        &UInt32Array::from(rows),
    )?)
}

/// The rows whose partition and key are selected.
pub(crate) fn select_rows<K: DurableKey>(
    schema: &DatasetSchema,
    batch: &RecordBatch,
    is_selected: impl Fn(&str, &K) -> bool,
) -> Result<RecordBatch> {
    let keys = K::from_array(batch.column(schema.key_index()))?;
    let partitions = logical_column(batch)?;
    let rows = (0..batch.num_rows())
        .filter(|row| is_selected(partitions.value(*row), &keys[*row]))
        .map(row_index)
        .collect::<Result<_>>()?;
    take_rows(batch, rows)
}

/// A row index as Arrow wants it. Batches are bounded far below `u32::MAX`.
pub(crate) fn row_index(row: usize) -> Result<u32> {
    u32::try_from(row)
        .map_err(|_| Error::InvalidInput(format!("a batch of more than {} rows", u32::MAX)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::array::{Float64Array, Int64Array};
    use arrow::datatypes::{Field, Schema};

    use super::*;
    use crate::schema::with_positions;

    fn positioned(values: &[Option<f64>], seqs: &[i64]) -> (DatasetSchema, RecordBatch) {
        let schema = DatasetSchema::new::<i64>(
            Arc::new(Schema::new(vec![
                Field::new("ts", DataType::Int64, false),
                Field::new("x", DataType::Float64, true),
            ])),
            "ts",
        )
        .unwrap();
        let batch = RecordBatch::try_new(
            Arc::clone(schema.arrow()),
            vec![
                Arc::new(Int64Array::from(vec![7; values.len()])),
                Arc::new(Float64Array::from(values.to_vec())),
            ],
        )
        .unwrap();
        let batch = with_positions(&schema.data_file_schema(), &batch, "p", seqs.to_vec()).unwrap();
        (schema, batch)
    }

    fn digest(values: &[Option<f64>], seqs: &[i64], split: usize) -> RowSetDigest {
        let (schema, batch) = positioned(values, seqs);
        let mut digest = RowSetDigest::default();
        for part in [
            batch.slice(split, batch.num_rows() - split),
            batch.slice(0, split),
        ] {
            let mut partial = RowSetDigest::default();
            partial.add_batch(&schema, &part).unwrap();
            digest.merge(&partial);
        }
        digest
    }

    #[test]
    fn a_folded_batch_equals_its_rows_one_by_one() {
        // Enough rows to carry between the limbs many times.
        let values: Vec<_> = (0..1000)
            .map(|row| (row % 7 != 0).then_some(f64::from(row)))
            .collect();
        let (schema, batch) = positioned(&values, &Vec::from_iter(0..1000));
        let mut folded = RowSetDigest::default();
        folded.add_batch(&schema, &batch).unwrap();

        let rows = RowSetDigest::of_rows(&schema, &batch).unwrap();
        assert_eq!(rows.len(), 1000);
        let mut one_by_one = RowSetDigest::default();
        for (index, row) in rows.iter().enumerate() {
            let mut alone = RowSetDigest::default();
            alone.add_batch(&schema, &batch.slice(index, 1)).unwrap();
            assert_eq!((*row, row.rows()), (alone, 1));
            one_by_one.merge(row);
        }
        assert_eq!((folded, folded.rows()), (one_by_one, 1000));
        let recorded = RowSetDigest::recorded(folded.rows(), &folded.checksum());
        assert_eq!(recorded, folded);
    }

    #[test]
    fn the_checksum_ignores_batches_and_sees_every_bit() {
        let nan = f64::from_bits(0x7ff8_0000_0000_0001);
        let values = [Some(0.0), None, Some(nan)];
        let base = digest(&values, &[0, 1, 2], 0);
        assert_eq!(base, digest(&values, &[0, 1, 2], 2));
        assert_eq!(base.rows(), 3);
        for (changed, seqs) in [
            ([Some(-0.0), None, Some(nan)], [0, 1, 2]),
            ([Some(0.0), None, Some(f64::NAN)], [0, 1, 2]),
            ([Some(0.0), Some(0.0), Some(nan)], [0, 1, 2]),
            ([None, Some(0.0), Some(nan)], [0, 1, 2]),
            (values, [0, 1, 3]),
        ] {
            assert_ne!(base.checksum(), digest(&changed, &seqs, 1).checksum());
        }
    }
}
