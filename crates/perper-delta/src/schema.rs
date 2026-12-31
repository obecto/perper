//! The schema of a dataset and the layout of its table.
//!
//! A table holds two kinds of files. Data files carry the declared columns and
//! two position columns. Service files carry only the service column. The kind
//! and the physical partition are Delta partition values, so both are known
//! from the log alone.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use arrow::array::{ArrayRef, AsArray, Int64Array, RecordBatch, StringArray};
use arrow::datatypes::{DataType, Field, Int64Type, Schema, SchemaRef, TimeUnit};
use arrow::ipc::reader::StreamReader;
use arrow::ipc::writer::StreamWriter;
use deltalake::kernel::StructType;
use deltalake::kernel::engine::arrow_conversion::TryIntoKernel;

use crate::codec::{DurableKey, base64_decode, base64_encode};
use crate::error::{Error, Result};

/// The prefix of every column the library adds. Datasets cannot use it.
pub const RESERVED_PREFIX: &str = "__perper_";
/// Partition column: [`KIND_DATA`] or [`KIND_SERVICE`].
pub const KIND_COLUMN: &str = "__perper_kind";
/// Partition column: the physical partition of a data file.
pub const PHYSICAL_COLUMN: &str = "__perper_physical";
/// Data column: the logical partition of the row.
pub const LOGICAL_COLUMN: &str = "__perper_logical";
/// Data column: the position of the row inside its equal-key group.
pub const SEQ_COLUMN: &str = "__perper_seq";
/// Service column: one JSON service record per row.
pub const SERVICE_COLUMN: &str = "__perper_service";
/// The kind of files that hold user rows. External Delta readers filter on it.
pub const KIND_DATA: &str = "data";
/// The kind of files that hold service records.
pub const KIND_SERVICE: &str = "service";

/// The columns of a dataset, one of which is the key.
#[derive(Clone, Debug, PartialEq)]
pub struct DatasetSchema {
    arrow: SchemaRef,
    key_index: usize,
}

impl DatasetSchema {
    /// Checks that every column survives the trip through Parquet and Delta.
    ///
    /// A type without an exact Delta counterpart is rejected: the application
    /// has to convert it explicitly (spec §3.1).
    pub fn new<K: DurableKey>(arrow: SchemaRef, key_column: &str) -> Result<Self> {
        let schema = Self::from_arrow(arrow, key_column)?;
        let key = schema.arrow.field(schema.key_index);
        if key.is_nullable() || *key.data_type() != K::arrow_type() {
            return Err(Error::UnsupportedSchema(format!(
                "the key column `{key_column}` must be a non-nullable {}, got {}{}",
                K::arrow_type(),
                if key.is_nullable() { "nullable " } else { "" },
                key.data_type()
            )));
        }
        Ok(schema)
    }

    fn from_arrow(arrow: SchemaRef, key_column: &str) -> Result<Self> {
        let mut names = BTreeSet::new();
        for field in arrow.fields() {
            check_name(field.name())?;
            if field.name().starts_with(RESERVED_PREFIX) {
                return Err(Error::UnsupportedSchema(format!(
                    "column `{}` uses the reserved prefix `{RESERVED_PREFIX}`",
                    field.name()
                )));
            }
            if !names.insert(field.name().to_lowercase()) {
                return Err(Error::UnsupportedSchema(format!(
                    "column `{}` repeats (names are compared without case)",
                    field.name()
                )));
            }
            check_type(field.name(), field.data_type())?;
        }
        let key_index = arrow.index_of(key_column)?;
        Ok(Self { arrow, key_index })
    }

    /// The declared columns.
    pub fn arrow(&self) -> &SchemaRef {
        &self.arrow
    }

    /// The name of the key column.
    pub fn key_column(&self) -> &str {
        self.arrow.field(self.key_index).name()
    }

    pub(crate) fn key_index(&self) -> usize {
        self.key_index
    }

    /// The columns of a data file: the declared ones and the row position.
    pub(crate) fn data_file_schema(&self) -> SchemaRef {
        let positions = [
            Arc::new(Field::new(LOGICAL_COLUMN, DataType::Utf8, false)),
            Arc::new(Field::new(SEQ_COLUMN, DataType::Int64, false)),
        ];
        let fields: Vec<_> = self
            .arrow
            .fields()
            .iter()
            .cloned()
            .chain(positions)
            .collect();
        Arc::new(Schema::new_with_metadata(
            fields,
            self.arrow.metadata().clone(),
        ))
    }

    /// The Delta schema. Service rows have no user values, so every top-level
    /// column is nullable there; the declared nullability is kept in the
    /// embedded Arrow schema.
    pub(crate) fn delta_schema(&self) -> Result<StructType> {
        let internal = [LOGICAL_COLUMN, SERVICE_COLUMN, KIND_COLUMN, PHYSICAL_COLUMN]
            .map(|name| Field::new(name, DataType::Utf8, true));
        let fields: Vec<Field> = self
            .arrow
            .fields()
            .iter()
            .map(|field| Field::new(field.name(), field.data_type().clone(), true))
            .chain([Field::new(SEQ_COLUMN, DataType::Int64, true)])
            .chain(internal)
            .collect();
        Ok((&Schema::new(fields)).try_into_kernel()?)
    }

    /// The exact Arrow schema as text for the table metadata: a base64 encoded
    /// Arrow IPC stream without batches, which every Arrow library can read.
    pub(crate) fn encode(&self) -> Result<String> {
        let stream = StreamWriter::try_new(Vec::new(), &self.arrow)?.into_inner()?;
        Ok(base64_encode(&stream))
    }

    /// Reads what [`DatasetSchema::encode`] wrote.
    pub(crate) fn decode(encoded: &str, key_column: &str) -> Result<Self> {
        let bytes = base64_decode(encoded)
            .map_err(|reason| Error::corrupt("the embedded Arrow schema", reason))?;
        let schema = StreamReader::try_new(bytes.as_slice(), None)?.schema();
        Self::from_arrow(schema, key_column)
    }
}

/// The columns of a service file.
pub(crate) fn service_file_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![Field::new(
        SERVICE_COLUMN,
        DataType::Utf8,
        false,
    )]))
}

/// The Delta partition values of a file.
pub(crate) fn partition_values(
    kind: &str,
    physical: Option<&str>,
) -> HashMap<String, Option<String>> {
    HashMap::from([
        (KIND_COLUMN.to_owned(), Some(kind.to_owned())),
        (PHYSICAL_COLUMN.to_owned(), physical.map(str::to_owned)),
    ])
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.contains([' ', ',', ';', '{', '}', '(', ')', '\n', '\t', '=']) {
        return Err(Error::UnsupportedSchema(format!(
            "column name `{name}` is empty or has a character Delta does not allow"
        )));
    }
    Ok(())
}

fn check_type(column: &str, data_type: &DataType) -> Result<()> {
    match data_type {
        DataType::Boolean
        | DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::Float32
        | DataType::Float64
        | DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::Date32 => Ok(()),
        DataType::Decimal128(_, scale) if *scale >= 0 => Ok(()),
        DataType::Timestamp(TimeUnit::Microsecond, Some(zone))
            if matches!(zone.as_ref(), "UTC" | "+00:00") =>
        {
            Ok(())
        }
        DataType::List(item) | DataType::LargeList(item) | DataType::FixedSizeList(item, _) => {
            check_type(column, item.data_type())
        }
        DataType::Struct(fields) => fields.iter().try_for_each(|field| {
            check_name(field.name())?;
            check_type(column, field.data_type())
        }),
        other => Err(Error::UnsupportedSchema(format!(
            "column `{column}`: {other} has no exact Delta type, convert it explicitly"
        ))),
    }
}

/// Appends the position columns to a batch of declared columns.
pub(crate) fn with_positions(
    file_schema: &SchemaRef,
    batch: &RecordBatch,
    logical: &str,
    seqs: Vec<i64>,
) -> Result<RecordBatch> {
    let logical = StringArray::from_iter_values(std::iter::repeat_n(logical, batch.num_rows()));
    let mut columns: Vec<ArrayRef> = batch.columns().to_vec();
    columns.push(Arc::new(logical));
    columns.push(Arc::new(Int64Array::from(seqs)));
    Ok(RecordBatch::try_new(Arc::clone(file_schema), columns)?)
}

/// The logical partition column of a data file batch.
pub(crate) fn logical_column(batch: &RecordBatch) -> Result<&StringArray> {
    batch
        .column_by_name(LOGICAL_COLUMN)
        .and_then(|column| column.as_string_opt::<i32>())
        .ok_or_else(|| Error::corrupt(LOGICAL_COLUMN, "missing or not text"))
}

/// The in-key position column of a data file batch.
pub(crate) fn seq_column(batch: &RecordBatch) -> Result<&Int64Array> {
    batch
        .column_by_name(SEQ_COLUMN)
        .and_then(|column| column.as_primitive_opt::<Int64Type>())
        .ok_or_else(|| Error::corrupt(SEQ_COLUMN, "missing or not Int64"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema(fields: Vec<Field>) -> Result<DatasetSchema> {
        DatasetSchema::new::<i64>(Arc::new(Schema::new(fields)), "ts")
    }

    #[test]
    fn lossy_types_and_reserved_names_are_rejected() {
        let key = || Field::new("ts", DataType::Int64, false);
        for rejected in [
            DataType::UInt64,
            DataType::Timestamp(TimeUnit::Nanosecond, None),
            DataType::Timestamp(TimeUnit::Microsecond, None),
            DataType::List(Arc::new(Field::new("item", DataType::UInt8, true))),
        ] {
            let result = schema(vec![key(), Field::new("x", rejected.clone(), true)]);
            assert!(
                matches!(result, Err(Error::UnsupportedSchema(_))),
                "{rejected}"
            );
        }
        for name in ["__perper_seq", "a b", "TS"] {
            assert!(schema(vec![key(), Field::new(name, DataType::Int64, true)]).is_err());
        }
        assert!(schema(vec![Field::new("ts", DataType::Int64, true)]).is_err());
        assert!(schema(vec![Field::new("ts", DataType::Utf8, false)]).is_err());
    }

    #[test]
    fn the_exact_schema_survives_the_table_metadata() {
        let item = Arc::new(Field::new("item", DataType::Float32, false));
        let original = schema(vec![
            Field::new("ts", DataType::Int64, false)
                .with_metadata(HashMap::from([("unit".into(), "ns".into())])),
            Field::new("weights", DataType::FixedSizeList(item, 3), true),
        ])
        .unwrap();
        let decoded = DatasetSchema::decode(&original.encode().unwrap(), "ts").unwrap();
        assert_eq!(original, decoded);
        original.delta_schema().unwrap();
    }
}
