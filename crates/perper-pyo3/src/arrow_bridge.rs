//! Batches cross the language boundary through the Arrow C data interface, as
//! PyCapsules, without copying their buffers.

use std::sync::{Mutex, PoisonError};

use arrow::array::{Array, ArrayData, RecordBatch, RecordBatchOptions, make_array};
use arrow::buffer::{BooleanBuffer, Buffer, NullBuffer};
use arrow::error::ArrowError;
use arrow_pyarrow::PyArrowType;
use bytes::Bytes;
use pyo3::prelude::*;

/// Imports a record batch into Rust and exports it again.
///
/// Types, values, validity and NaN bit patterns stay as they are, and the
/// buffers are shared, not copied. Applications can check with it whether a
/// type of theirs crosses the boundary.
#[pyfunction]
pub(crate) fn arrow_round_trip(batch: PyArrowType<RecordBatch>) -> PyArrowType<RecordBatch> {
    batch
}

/// Memory of Python that Rust does not use any more.
static UNUSED: Mutex<Vec<Buffer>> = Mutex::new(Vec::new());

/// A buffer that Python owns. Releasing it can need the interpreter, for
/// example when it belongs to a NumPy array, so any thread may drop it here but
/// [`release`] gives it back.
struct Borrowed(Buffer);

impl AsRef<[u8]> for Borrowed {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

impl Drop for Borrowed {
    fn drop(&mut self) {
        let buffer = std::mem::take(&mut self.0);
        UNUSED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(buffer);
    }
}

/// Gives the unused memory back to Python.
pub(crate) fn release(_: Python<'_>) {
    let unused = std::mem::take(&mut *UNUSED.lock().unwrap_or_else(PoisonError::into_inner));
    drop(unused);
}

/// The same batch over the same memory, for threads that never enter Python.
pub(crate) fn borrow(batch: &RecordBatch) -> Result<RecordBatch, ArrowError> {
    let columns = batch.columns().iter();
    let columns = columns.map(|column| Ok(make_array(borrow_data(&column.to_data())?)));
    let columns = columns.collect::<Result<_, ArrowError>>()?;
    let options = RecordBatchOptions::new().with_row_count(Some(batch.num_rows()));
    RecordBatch::try_new_with_options(batch.schema(), columns, &options)
}

fn borrow_data(data: &ArrayData) -> Result<ArrayData, ArrowError> {
    let nulls = data.nulls().map(|nulls| {
        let bits = borrow_buffer(nulls.buffer());
        NullBuffer::new(BooleanBuffer::new(bits, nulls.offset(), nulls.len()))
    });
    let children = data.child_data().iter().map(borrow_data);
    data.clone()
        .into_builder()
        .nulls(nulls)
        .buffers(data.buffers().iter().map(borrow_buffer).collect())
        .child_data(children.collect::<Result<_, _>>()?)
        .build()
}

fn borrow_buffer(buffer: &Buffer) -> Buffer {
    Bytes::from_owner(Borrowed(buffer.clone())).into()
}
