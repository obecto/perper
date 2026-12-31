//! Ranges of keys. Durable keys are 64-bit signed integers.

use perper_core::interval::{
    self as core, Bound as KeyBound, ClosedRange, IntervalError, SplitError,
};
use pyo3::{prelude::*, types::PyType};

use crate::errors::{Kind, error};

/// The first and the last key, both included.
pub(crate) type Pair = (i64, i64);

pub(crate) fn range_error(failure: IntervalError<i64>) -> PyErr {
    error(Kind::InvalidRange, failure).into()
}

pub(crate) fn split_error(failure: SplitError<i64>) -> PyErr {
    error(Kind::SplitRange, failure).into()
}

pub(crate) fn closed((start, end): Pair) -> ClosedRange<i64> {
    ClosedRange::new(start, end)
}

pub(crate) fn pair(range: &ClosedRange<i64>) -> Pair {
    (range.start, range.end)
}

/// A bound that includes or excludes its key.
pub(crate) fn bound(key: i64, is_included: bool) -> KeyBound<i64> {
    if is_included {
        KeyBound::Included(key)
    } else {
        KeyBound::Excluded(key)
    }
}

/// An interval of keys whose ends are included unless stated otherwise.
#[pyclass(module = "perper._core", frozen, eq, hash, from_py_object)]
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Interval(pub(crate) core::Interval<i64>);

#[pymethods]
impl Interval {
    #[new]
    #[pyo3(signature = (start, end, start_included = true, end_included = true))]
    fn new(start: i64, end: i64, start_included: bool, end_included: bool) -> PyResult<Self> {
        core::Interval::new(bound(start, start_included), bound(end, end_included))
            .map(Self)
            .map_err(range_error)
    }

    /// The key at the start.
    #[getter]
    fn start(&self) -> i64 {
        *self.0.lower().key()
    }

    /// The key at the end.
    #[getter]
    fn end(&self) -> i64 {
        *self.0.upper().key()
    }

    /// Whether the start belongs to the interval.
    #[getter]
    fn start_included(&self) -> bool {
        self.0.lower().is_included()
    }

    /// Whether the end belongs to the interval.
    #[getter]
    fn end_included(&self) -> bool {
        self.0.upper().is_included()
    }

    /// The first and the last key of the interval.
    fn as_closed(&self) -> Option<Pair> {
        self.0.as_closed().as_ref().map(pair)
    }

    fn __contains__(&self, key: i64) -> bool {
        self.0.contains_key(&key)
    }

    fn __getnewargs__(&self) -> (i64, i64, bool, bool) {
        (
            self.start(),
            self.end(),
            self.start_included(),
            self.end_included(),
        )
    }

    fn __repr__(&self) -> String {
        format!("Interval{}", self.0)
    }
}

/// An interval or a pair of included keys.
#[derive(FromPyObject)]
pub(crate) enum IntervalLike {
    Interval(Interval),
    Pair(Pair),
}

impl IntervalLike {
    pub(crate) fn into_core(self) -> PyResult<core::Interval<i64>> {
        match self {
            Self::Interval(interval) => Ok(interval.0),
            Self::Pair(range) => closed(range).to_interval().map_err(range_error),
        }
    }
}

/// Wraps a list of intervals.
pub(crate) fn intervals(found: impl IntoIterator<Item = core::Interval<i64>>) -> Vec<Interval> {
    found.into_iter().map(Interval).collect()
}

/// A set of proven keys, kept as the fewest intervals.
#[pyclass(module = "perper._core", eq, from_py_object)]
#[derive(Clone, PartialEq, Eq, Default)]
pub(crate) struct CoverageSet(pub(crate) core::CoverageSet<i64>);

#[pymethods]
impl CoverageSet {
    #[new]
    #[pyo3(signature = (intervals = Vec::new()))]
    fn new(intervals: Vec<IntervalLike>) -> PyResult<Self> {
        let intervals = intervals.into_iter().map(IntervalLike::into_core);
        intervals.collect::<PyResult<_>>().map(Self)
    }

    /// Adds proven keys.
    fn insert_covered(&mut self, interval: IntervalLike) -> PyResult<()> {
        self.0.insert_covered(interval.into_core()?);
        Ok(())
    }

    /// The intervals in the order of their keys.
    #[getter]
    fn intervals(&self) -> Vec<Interval> {
        intervals(self.0.intervals().iter().cloned())
    }

    /// The missing parts of `[from_key, to_key]`.
    fn find_gaps(&self, from_key: i64, to_key: i64) -> PyResult<Vec<Interval>> {
        let gaps = self.0.find_gaps(&closed((from_key, to_key)));
        gaps.map(intervals).map_err(range_error)
    }

    /// Whether every key of the interval is proven.
    fn covers(&self, interval: IntervalLike) -> PyResult<bool> {
        Ok(self.0.covers(&interval.into_core()?))
    }

    fn __repr__(&self) -> String {
        let intervals: Vec<_> = self.0.intervals().iter().map(ToString::to_string).collect();
        format!("CoverageSet([{}])", intervals.join(", "))
    }
}

/// A shift of both ends of a request. It is applied once, before any work is
/// split.
#[pyclass(module = "perper._core", frozen, eq, from_py_object)]
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct OffsetSpec(core::OffsetSpec);

#[pymethods]
impl OffsetSpec {
    #[new]
    fn new(start_delta: i128, end_delta: i128) -> Self {
        Self(core::OffsetSpec {
            start_delta,
            end_delta,
        })
    }

    /// What is added to the first key.
    #[getter]
    fn start_delta(&self) -> i128 {
        self.0.start_delta
    }

    /// What is added to the last key.
    #[getter]
    fn end_delta(&self) -> i128 {
        self.0.end_delta
    }

    /// The shifted range, or `None` when nothing is left of it.
    fn apply_offset_once(&self, from_key: i64, to_key: i64) -> PyResult<Option<Pair>> {
        let shifted = self.0.apply_offset_once(&closed((from_key, to_key)));
        Ok(shifted.map_err(range_error)?.as_ref().map(pair))
    }

    /// For another process.
    fn __reduce__(slf: &Bound<'_, Self>) -> (Py<PyType>, (i128, i128)) {
        let spec = slf.get().0;
        (slf.get_type().unbind(), (spec.start_delta, spec.end_delta))
    }

    fn __repr__(&self) -> String {
        format!("OffsetSpec({}, {})", self.0.start_delta, self.0.end_delta)
    }
}

/// Checks that the parts make up the range in order, without gaps and without
/// overlaps. The error names the first part that breaks a rule.
#[pyfunction]
pub(crate) fn validate_split_range(from_key: i64, to_key: i64, parts: Vec<Pair>) -> PyResult<()> {
    let parts: Vec<_> = parts.into_iter().map(closed).collect();
    core::validate_split_range(&closed((from_key, to_key)), &parts).map_err(split_error)
}

/// One part with the whole range, whatever its length.
#[pyfunction]
pub(crate) fn default_split_range(from_key: i64, to_key: i64) -> Vec<Pair> {
    let parts = core::default_split_range(&closed((from_key, to_key)));
    parts.iter().map(pair).collect()
}
