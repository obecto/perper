//! Typed parameters and the identity of streams.

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use perper_core::identity::{self as core, ParamMap, ParamValue as Value};
use perper_core::interval::Interval as CoreInterval;
use pyo3::exceptions::{PyOverflowError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};

use crate::errors::{Kind, error};

/// Deep enough for any parameter a person writes, and far from the end of the
/// stack for a list that contains itself.
const MAX_DEPTH: usize = 64;

/// Reads a digest from 64 hexadecimal digits.
pub(crate) fn parse_digest(text: &str) -> PyResult<core::Digest> {
    let invalid = || {
        PyValueError::new_err(format!(
            "`{text}` is not an identifier of 64 hexadecimal digits"
        ))
    };
    if text.len() != 64 || !text.is_ascii() {
        return Err(invalid());
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        let digits = text.get(2 * index..2 * index + 2).ok_or_else(invalid)?;
        if !digits.bytes().all(|digit| digit.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        *byte = u8::from_str_radix(digits, 16).map_err(|_| invalid())?;
    }
    Ok(core::Digest::from_bytes(bytes))
}

/// An exact decimal number with a unit: `mantissa * 10^exponent unit`.
#[pyclass(module = "perper._core", frozen, eq, hash, from_py_object)]
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Quantity(core::Quantity);

#[pymethods]
impl Quantity {
    #[new]
    #[pyo3(signature = (mantissa, unit, exponent = 0))]
    fn new(mantissa: i128, unit: String, exponent: i32) -> Self {
        Self(core::Quantity::new(mantissa, exponent, unit))
    }

    /// The digits, without trailing zeros.
    #[getter]
    fn mantissa(&self) -> i128 {
        self.0.mantissa()
    }

    /// The power of ten.
    #[getter]
    fn exponent(&self) -> i32 {
        self.0.exponent()
    }

    /// The unit.
    #[getter]
    fn unit(&self) -> &str {
        self.0.unit()
    }

    fn __getnewargs__(&self) -> (i128, &str, i32) {
        (self.0.mantissa(), self.0.unit(), self.0.exponent())
    }

    fn __repr__(&self) -> String {
        format!(
            "Quantity({}, {:?}, exponent={})",
            self.0.mantissa(),
            self.0.unit(),
            self.0.exponent()
        )
    }
}

/// A typed parameter value with one canonical encoding in Rust and Python.
///
/// Functions that take parameters accept plain Python values as well.
#[pyclass(module = "perper._core", frozen, from_py_object)]
#[derive(Clone)]
pub(crate) struct ParamValue(Value);

#[pymethods]
impl ParamValue {
    #[new]
    fn new(value: &Bound<'_, PyAny>) -> PyResult<Self> {
        to_param(value).map(Self)
    }

    /// The value as a plain Python object.
    #[getter]
    fn value<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        from_param(py, &self.0)
    }

    /// The bytes that enter an identifier.
    fn canonical_bytes<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.encode())
    }

    fn __eq__(&self, other: &Self) -> bool {
        self.0.canonical_eq(&other.0)
    }

    fn __hash__(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.encode().hash(&mut hasher);
        hasher.finish()
    }

    fn __getnewargs__<'py>(&self, py: Python<'py>) -> PyResult<(Bound<'py, PyAny>,)> {
        Ok((self.value(py)?,))
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        Ok(format!("ParamValue({})", self.value(py)?.repr()?))
    }
}

impl ParamValue {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        self.0.encode_canonical(&mut bytes);
        bytes
    }
}

/// Converts a Python value. A type without an exact counterpart is refused.
pub(crate) fn to_param(value: &Bound<'_, PyAny>) -> PyResult<Value> {
    convert(value, 0)
}

fn convert(value: &Bound<'_, PyAny>, depth: usize) -> PyResult<Value> {
    if depth > MAX_DEPTH {
        return Err(PyValueError::new_err(format!(
            "a parameter is nested more than {MAX_DEPTH} levels deep"
        )));
    }
    if value.is_none() {
        return Ok(Value::Null);
    }
    if let Ok(value) = value.cast::<ParamValue>() {
        return Ok(value.get().0.clone());
    }
    if let Ok(value) = value.cast::<Quantity>() {
        return Ok(Value::Quantity(value.get().0.clone()));
    }
    // A bool is an int in Python, so it has to come first.
    if let Ok(value) = value.cast::<PyBool>() {
        return Ok(Value::Bool(value.is_true()));
    }
    if let Ok(value) = value.cast::<PyFloat>() {
        return Ok(Value::Float64(value.value()));
    }
    if let Ok(value) = value.cast::<PyString>() {
        return Ok(Value::String(value.to_str()?.to_owned()));
    }
    if let Ok(value) = value.cast::<PyBytes>() {
        return Ok(Value::Bytes(value.as_bytes().to_vec()));
    }
    if value.is_instance_of::<PyList>() || value.is_instance_of::<PyTuple>() {
        let items = value.try_iter()?;
        return Ok(Value::List(
            items
                .map(|item| convert(&item?, depth + 1))
                .collect::<PyResult<_>>()?,
        ));
    }
    if let Ok(value) = value.cast::<PyDict>() {
        return Ok(Value::Map(convert_map(value, depth + 1)?));
    }
    // Integers of other libraries, such as numpy, implement `__index__`.
    if value.is_instance_of::<PyInt>() || value.hasattr("__index__")? {
        if let Ok(value) = value.extract::<i64>() {
            return Ok(Value::Int64(value));
        }
        return value
            .extract::<u64>()
            .map(Value::UInt64)
            .map_err(|_| PyOverflowError::new_err("an integer parameter needs more than 64 bits"));
    }
    Err(PyTypeError::new_err(format!(
        "a parameter cannot be a {}: use None, bool, int, float, str, bytes, list, dict or Quantity",
        value.get_type().name()?
    )))
}

fn convert_map(value: &Bound<'_, PyDict>, depth: usize) -> PyResult<ParamMap> {
    value
        .iter()
        .map(|(name, value)| {
            let name = name
                .cast::<PyString>()
                .map_err(|_| PyTypeError::new_err("the names of parameters must be strings"))?
                .to_str()?
                .to_owned();
            Ok((name, convert(&value, depth)?))
        })
        .collect()
}

/// Converts named parameters.
pub(crate) fn to_params(value: Option<&Bound<'_, PyDict>>) -> PyResult<ParamMap> {
    value.map_or_else(|| Ok(ParamMap::new()), |value| convert_map(value, 0))
}

/// The plain Python value of a parameter.
pub(crate) fn from_param<'py>(py: Python<'py>, value: &Value) -> PyResult<Bound<'py, PyAny>> {
    Ok(match value {
        Value::Null => py.None().into_bound(py),
        Value::Bool(value) => PyBool::new(py, *value).to_owned().into_any(),
        Value::Int64(value) => value.into_pyobject(py)?.into_any(),
        Value::UInt64(value) => value.into_pyobject(py)?.into_any(),
        Value::Float64(value) => value.into_pyobject(py)?.into_any(),
        Value::String(value) => value.into_pyobject(py)?.into_any(),
        Value::Bytes(value) => PyBytes::new(py, value).into_any(),
        Value::List(values) => {
            let values = values
                .iter()
                .map(|value| from_param(py, value))
                .collect::<PyResult<Vec<_>>>()?;
            PyList::new(py, values)?.into_any()
        }
        Value::Map(values) => from_params(py, values)?.into_any(),
        Value::Quantity(value) => Quantity(value.clone()).into_pyobject(py)?.into_any(),
    })
}

/// The plain Python values of named parameters.
pub(crate) fn from_params<'py>(py: Python<'py>, values: &ParamMap) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    for (name, value) in values {
        dict.set_item(name, from_param(py, value)?)?;
    }
    Ok(dict)
}

/// The digest of named parameters. The order of the names does not matter.
#[pyfunction]
pub(crate) fn params_digest<'py>(
    py: Python<'py>,
    params: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyBytes>> {
    let params = to_params(Some(params))?;
    let digest = py.detach(|| core::params_digest(&params));
    Ok(PyBytes::new(py, digest.as_bytes()))
}

/// Fills in the defaults. An unknown name and a missing required parameter are
/// errors.
#[pyfunction]
pub(crate) fn normalize_params<'py>(
    py: Python<'py>,
    defaults: &Bound<'py, PyDict>,
    required: Vec<String>,
    explicit: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyDict>> {
    let mut declared: BTreeMap<String, Option<Value>> =
        required.into_iter().map(|name| (name, None)).collect();
    for (name, value) in to_params(Some(defaults))? {
        declared.insert(name, Some(value));
    }
    let params = core::normalize_params(&declared, &to_params(Some(explicit))?)
        .map_err(|failure| error(Kind::Configuration, failure))?;
    from_params(py, &params)
}

/// The stable identifier of a logical stream.
#[pyclass(module = "perper._core", frozen, eq, ord, hash, from_py_object)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct LogicalStreamId(pub(crate) core::LogicalStreamId);

#[pymethods]
impl LogicalStreamId {
    /// Reads the 64 hexadecimal digits of an identifier.
    #[new]
    fn new(hex: &str) -> PyResult<Self> {
        parse_digest(hex).map(core::LogicalStreamId).map(Self)
    }

    /// The identifier as 64 hexadecimal digits.
    #[getter]
    fn hex(&self) -> String {
        self.0.to_string()
    }

    fn __bytes__<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, self.0.0.as_bytes())
    }

    fn __getnewargs__(&self) -> (String,) {
        (self.hex(),)
    }

    fn __str__(&self) -> String {
        self.hex()
    }

    fn __repr__(&self) -> String {
        format!("LogicalStreamId('{}')", self.0)
    }
}

/// Everything that identifies a logical stream.
///
/// How and when results are published is not part of it.
#[pyclass(module = "perper._core", frozen, from_py_object)]
#[derive(Clone)]
pub(crate) struct LogicalStreamSpec(pub(crate) core::LogicalStreamSpec);

#[pymethods]
impl LogicalStreamSpec {
    #[new]
    #[pyo3(signature = (namespace, name, code_version = "1", schema_version = "1", params = None, affecting_settings = None, inputs = None))]
    fn new(
        namespace: &str,
        name: &str,
        code_version: &str,
        schema_version: &str,
        params: Option<&Bound<'_, PyDict>>,
        affecting_settings: Option<&Bound<'_, PyDict>>,
        inputs: Option<BTreeMap<String, LogicalStreamId>>,
    ) -> PyResult<Self> {
        Ok(Self(core::LogicalStreamSpec {
            namespace: namespace.to_owned(),
            name: name.to_owned(),
            code_version: code_version.to_owned(),
            schema_version: schema_version.to_owned(),
            params: to_params(params)?,
            affecting_settings: to_params(affecting_settings)?,
            inputs: inputs
                .unwrap_or_default()
                .into_iter()
                .map(|(role, stream)| (role, stream.0))
                .collect(),
        }))
    }

    /// The data space the name belongs to.
    #[getter]
    fn namespace(&self) -> &str {
        &self.0.namespace
    }

    /// The name of the definition.
    #[getter]
    fn name(&self) -> &str {
        &self.0.name
    }

    /// The version of the code.
    #[getter]
    fn code_version(&self) -> &str {
        &self.0.code_version
    }

    /// The version of the schema.
    #[getter]
    fn schema_version(&self) -> &str {
        &self.0.schema_version
    }

    /// The parameters.
    #[getter]
    fn params<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        from_params(py, &self.0.params)
    }

    /// The settings that change results.
    #[getter]
    fn affecting_settings<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        from_params(py, &self.0.affecting_settings)
    }

    /// The input streams by role.
    #[getter]
    fn inputs(&self) -> BTreeMap<String, LogicalStreamId> {
        let inputs = self.0.inputs.iter();
        inputs
            .map(|(role, stream)| (role.clone(), LogicalStreamId(*stream)))
            .collect()
    }

    /// The identifier of the stream.
    fn logical_stream_id(&self, py: Python<'_>) -> LogicalStreamId {
        LogicalStreamId(py.detach(|| self.0.logical_stream_id()))
    }

    #[allow(clippy::type_complexity)]
    fn __getnewargs__<'py>(
        &self,
        py: Python<'py>,
    ) -> PyResult<(
        &str,
        &str,
        &str,
        &str,
        Bound<'py, PyDict>,
        Bound<'py, PyDict>,
        BTreeMap<String, LogicalStreamId>,
    )> {
        Ok((
            self.namespace(),
            self.name(),
            self.code_version(),
            self.schema_version(),
            self.params(py)?,
            self.affecting_settings(py)?,
            self.inputs(),
        ))
    }

    fn __repr__(&self) -> String {
        format!(
            "LogicalStreamSpec({:?}, {:?}, code_version={:?}, id={})",
            self.0.namespace,
            self.0.name,
            self.0.code_version,
            self.0.logical_stream_id()
        )
    }
}

/// When a writer publishes what it has collected. Not part of an identity.
#[pyclass(module = "perper._core", frozen, eq, hash, from_py_object)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) struct PublishConfig(pub(crate) core::PublishConfig);

#[pymethods]
impl PublishConfig {
    #[new]
    #[pyo3(signature = (target_file_size_bytes = None, flush_interval = None))]
    fn new(
        target_file_size_bytes: Option<&Bound<'_, PyAny>>,
        flush_interval: Option<f64>,
    ) -> PyResult<Self> {
        let default = Self::default();
        let size = match target_file_size_bytes {
            None => default.target_file_size_bytes(),
            Some(size) => size.extract().map_err(|_| {
                error(
                    Kind::Configuration,
                    format!("target_file_size_bytes must be a positive integer, got {size}"),
                )
            })?,
        };
        core::PublishConfig::from_seconds(size, flush_interval.unwrap_or(default.flush_interval()))
            .map(Self)
            .map_err(|failure| error(Kind::Configuration, failure).into())
    }

    /// The target size of one Parquet file.
    #[getter]
    fn target_file_size_bytes(&self) -> u64 {
        self.0.target_file_size_bytes()
    }

    /// The seconds a writer may keep collecting.
    #[getter]
    fn flush_interval(&self) -> f64 {
        std::time::Duration::from_nanos(self.0.flush_interval_nanos()).as_secs_f64()
    }

    fn __getnewargs__(&self) -> (u64, f64) {
        (self.target_file_size_bytes(), self.flush_interval())
    }

    fn __repr__(&self) -> String {
        format!(
            "PublishConfig(target_file_size_bytes={}, flush_interval={})",
            self.target_file_size_bytes(),
            self.flush_interval()
        )
    }
}

/// Reads the 32 bytes of a digest.
pub(crate) fn digest_from_bytes(bytes: &[u8]) -> PyResult<core::Digest> {
    let bytes = <[u8; 32]>::try_from(bytes).map_err(|_| {
        PyValueError::new_err(format!("a digest has 32 bytes, got {}", bytes.len()))
    })?;
    Ok(core::Digest::from_bytes(bytes))
}

/// The digest shared by all compatible computations of one partition: the
/// stream, the partition, the pinned versions of the inputs by role and the
/// initial state. Coordinator and writers derive the identity of parts from it.
#[pyfunction]
#[pyo3(signature = (stream, partition, inputs = None, initial_state = None))]
pub(crate) fn computation_scope<'py>(
    py: Python<'py>,
    stream: LogicalStreamId,
    partition: String,
    inputs: Option<BTreeMap<String, (LogicalStreamId, u64)>>,
    initial_state: Option<&[u8]>,
) -> PyResult<Bound<'py, PyBytes>> {
    let spec = core::ComputationSpec {
        stream: stream.0,
        partition: core::LogicalPartitionId(partition),
        // The scope does not depend on the span.
        output_range: CoreInterval::point(0_i64),
        inputs: inputs
            .unwrap_or_default()
            .into_iter()
            .map(|(role, (stream, version))| {
                let input = core::PinnedInput {
                    stream: stream.0,
                    version,
                    ranges: Vec::new(),
                };
                (role, input)
            })
            .collect(),
        initial_state: match initial_state {
            None => core::InitialStateRef::Fresh,
            Some(digest) => core::InitialStateRef::Checkpoint(digest_from_bytes(digest)?),
        },
    };
    Ok(PyBytes::new(py, spec.scope_digest().as_bytes()))
}
