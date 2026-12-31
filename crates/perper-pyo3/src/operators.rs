//! Operators written in Rust, for local use from Python.

use arrow::array::{Array, ArrayData, ArrayRef, AsArray, Int64Array, make_array};
use arrow::datatypes::{DataType, Int64Type};
use arrow_pyarrow::PyArrowType;
use perper_core::operator::{
    Emitted, Event, EventOperator as _, InputPort, Interruption, InterruptionReason,
    InterruptionScope, Validity,
};
use perper_core::rolling_sum;
use pyo3::prelude::*;
use pyo3::types::PyBytes;

use crate::coordinator::OperatorDescriptor;
use crate::errors::{Kind, error};
use crate::identity::LogicalStreamId;

/// The sum of the last three measurements, the operator of the specification
/// example. It is the same code that a Rust program embeds.
///
/// A result is `None` while fewer than three measurements have arrived.
#[pyclass(module = "perper._core", skip_from_py_object)]
pub(crate) struct RollingSum3(rolling_sum::RollingSum3);

fn refused(failure: impl std::fmt::Display) -> PyErr {
    error(Kind::Operator, failure).into()
}

fn int64(name: &str, column: PyArrowType<ArrayData>) -> PyResult<Int64Array> {
    let column: ArrayRef = make_array(column.0);
    if *column.data_type() != DataType::Int64 || column.null_count() > 0 {
        return Err(refused(format!(
            "`{name}` must be int64 without nulls, got {} with {} nulls",
            column.data_type(),
            column.null_count()
        )));
    }
    Ok(column.as_primitive::<Int64Type>().clone())
}

/// Runs the events and returns the state after them together with the results.
/// The given state stays as it was, so a failure in the middle of a batch
/// leaves the operator before the batch.
fn run(
    operator: &rolling_sum::RollingSum3,
    keys: &[i64],
    values: &[i64],
) -> PyResult<(rolling_sum::RollingSum3, Vec<Option<i64>>)> {
    let mut operator = operator.clone();
    let mut out: Vec<Emitted<i64, Validity<i64>>> = Vec::with_capacity(keys.len());
    let mut last: Option<(i64, u64)> = None;
    let events = keys.iter().zip(values).map(|(&key, &value)| {
        let seq = match last {
            Some((previous, seq)) if previous == key => seq + 1,
            _ => 0,
        };
        last = Some((key, seq));
        Event::new(InputPort(0), key, seq, value)
    });
    operator.process_batch(events, &mut out).map_err(refused)?;
    let results = out.into_iter().map(|emitted| emitted.value.valid());
    Ok((operator, results.collect()))
}

#[pymethods]
impl RollingSum3 {
    /// The operator over an input stream, identified within a namespace.
    #[new]
    fn new(namespace: &str, input: LogicalStreamId) -> PyResult<Self> {
        rolling_sum::RollingSum3::new(namespace, input.0)
            .map(Self)
            .map_err(refused)
    }

    /// The number of measurements before a key that its result depends on.
    #[classattr]
    const LOOKBACK: usize = 2;

    /// What a saved state is bound to.
    #[getter]
    fn descriptor(&self) -> OperatorDescriptor {
        OperatorDescriptor(self.0.descriptor().clone())
    }

    /// The number of measurements in the window.
    #[getter]
    fn filled(&self) -> usize {
        self.0.filled()
    }

    /// Takes one measurement and returns the sum, or `None` when the window is
    /// not full.
    fn step(&mut self, key: i64, value: i64) -> PyResult<Option<i64>> {
        let (operator, results) = run(&self.0, &[key], &[value])?;
        self.0 = operator;
        Ok(results.into_iter().flatten().next())
    }

    /// Takes a batch of measurements, two int64 arrays, and returns one
    /// nullable int64 result for each. Where a batch ends changes nothing.
    ///
    /// Other Python threads run meanwhile. After an error the state is the one
    /// before the batch.
    fn process_batch(
        &mut self,
        py: Python<'_>,
        keys: PyArrowType<ArrayData>,
        values: PyArrowType<ArrayData>,
    ) -> PyResult<PyArrowType<ArrayData>> {
        let (keys, values) = (int64("keys", keys)?, int64("values", values)?);
        if keys.len() != values.len() {
            return Err(refused(format!(
                "{} keys for {} values",
                keys.len(),
                values.len()
            )));
        }
        let operator = &self.0;
        let (operator, results) = py.detach(|| run(operator, keys.values(), values.values()))?;
        self.0 = operator;
        Ok(PyArrowType(Int64Array::from(results).into_data()))
    }

    /// Forgets the window after a gap in the input.
    fn reset(&mut self) {
        self.0.reset(&Interruption {
            scope: InterruptionScope::AllState,
            reason: InterruptionReason::InputGap,
        });
    }

    /// The state as bytes.
    fn snapshot<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        let mut payload = Vec::new();
        self.0.snapshot(&mut payload);
        PyBytes::new(py, &payload)
    }

    /// Continues from a saved state. A damaged one changes nothing.
    fn restore(&mut self, payload: &[u8]) -> PyResult<()> {
        self.0.restore(payload).map_err(refused)
    }
}
