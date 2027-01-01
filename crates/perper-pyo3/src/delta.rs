//! Durable history of `perper-delta`.
//!
//! Every operation that reaches the store returns an awaitable and runs on
//! the Tokio runtime, where no Python thread is held up. Encoding of rows runs
//! on threads for blocking work.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

use arrow::array::RecordBatch;
use arrow::datatypes::Schema;
use arrow_pyarrow::PyArrowType;
use bytes::Bytes;
use perper_core::identity::{self as ids, LogicalPartitionId, PhysicalPartitionId};
use perper_core::interval::Interval as CoreInterval;
use perper_delta::clock::Deadline;
use perper_delta::codec::parse_digest;
use perper_delta::config::{
    Backend, ChecksumMode, ConditionalPut, Credentials, DEFAULT_LEASE_TTL, S3Config,
};
use perper_delta::lease::{self, EditionLease, WriterId};
use perper_delta::loaded::LoadedVersions;
use perper_delta::maintenance::{MaintenanceConfig, OptimizePlan, Trigger, VacuumOptions};
use perper_delta::publisher::{PartOutcome as CoreOutcome, PublisherConfig};
use perper_delta::reader::{self, ScanRequest};
use perper_delta::schema::DatasetSchema;
use perper_delta::service::{
    Attempt, Change, CoverageRecord, Facts, InputRef, RevisionRecord as CoreRevision,
};
use perper_delta::table::{self, Requirement};
use perper_delta::terms::{self, Terms};
use perper_delta::writer::{Assignment, HistoryWriter, Proof, WriterOptions};
use perper_delta::{artifacts, catalog, config, publisher, revision, storage, writer};
use pyo3::IntoPyObjectExt;
use pyo3::exceptions::{PyRuntimeError, PyStopAsyncIteration, PyStopIteration, PyValueError};
use pyo3::gc::{PyTraverseError, PyVisit};
use pyo3::prelude::*;
use pyo3::sync::MutexExt as _;
use pyo3::types::{PyBytes, PyDict};
use tokio::sync::{Mutex, OwnedMutexGuard, oneshot, watch};

use crate::arrow_bridge::borrow;
use crate::coordinator::{AttemptId, FileMeta};
use crate::errors::{Failure, Kind, error, storage_error};
use crate::identity::{
    LogicalStreamId, LogicalStreamSpec, PublishConfig, digest_from_bytes, from_params, to_params,
};
use crate::interval::{CoverageSet, Interval, bound, closed, intervals};
use crate::runtime::{change, read, to_its_end};

type Awaitable<'py> = PyResult<Bound<'py, PyAny>>;
/// A pinned input: the stream, its version and the used ranges.
type PinnedRanges = (LogicalStreamId, u64, Vec<Interval>);

fn seconds(name: &str, value: f64) -> Result<Duration, Failure> {
    Duration::try_from_secs_f64(value)
        .map_err(|failure| error(Kind::Configuration, format!("{name} is {value}: {failure}")))
}

/// A time in seconds since the epoch.
fn deadline(name: &str, time: Option<f64>) -> Result<Option<Deadline>, Failure> {
    time.map(|time| Ok(Deadline::at(UNIX_EPOCH + seconds(name, time)?)))
        .transpose()
}

/// An attempt of the coordinator with the writer that makes its files.
fn written_by(writer: WriterId, attempt: AttemptId) -> Attempt {
    Attempt {
        generation: attempt.0.generation,
        attempt: attempt.0.attempt,
        writer: Some(writer),
    }
}

fn json_error(failure: serde_json::Error) -> PyErr {
    PyValueError::new_err(failure.to_string())
}

/// Where durable history lives.
#[pyclass(module = "perper._core", frozen, from_py_object)]
#[derive(Clone)]
pub(crate) struct StorageConfig {
    config: config::StorageConfig,
}

/// The directory of the user for cached files.
fn default_cache_dir() -> Result<PathBuf, Failure> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::home_dir().map(|home| home.join(".cache")));
    base.map(|base| base.join("perper")).ok_or_else(|| {
        error(
            Kind::Configuration,
            "there is no home directory for the cache, set cache_dir",
        )
    })
}

fn storage_config(
    backend: Backend,
    root_prefix: String,
    access_scope: String,
    cache_dir: Option<PathBuf>,
    cache_max_bytes: Option<u64>,
    lease_ttl: Option<f64>,
) -> PyResult<StorageConfig> {
    Ok(StorageConfig {
        config: config::StorageConfig {
            backend,
            root_prefix,
            access_scope,
            cache_dir: cache_dir.map_or_else(default_cache_dir, Ok)?,
            cache_max_bytes,
            lease_ttl: lease_ttl.map_or(Ok(DEFAULT_LEASE_TTL), |ttl| seconds("lease_ttl", ttl))?,
        },
    })
}

#[pymethods]
impl StorageConfig {
    /// An existing directory of the local file system.
    ///
    /// Files are cached in `cache_dir`, by default in the cache directory of
    /// the user.
    #[staticmethod]
    #[pyo3(signature = (directory, *, root_prefix = String::new(), access_scope = String::from("default"), cache_dir = None, cache_max_bytes = None, lease_ttl = None))]
    fn local(
        directory: PathBuf,
        root_prefix: String,
        access_scope: String,
        cache_dir: Option<PathBuf>,
        cache_max_bytes: Option<u64>,
        lease_ttl: Option<f64>,
    ) -> PyResult<Self> {
        storage_config(
            Backend::Local { directory },
            root_prefix,
            access_scope,
            cache_dir,
            cache_max_bytes,
            lease_ttl,
        )
    }

    /// An S3-compatible service.
    ///
    /// Without keys the credentials come from the standard `AWS_*` environment
    /// variables, web identity or instance metadata. The endpoint is stored and
    /// shown, so one with a user, a password, a query or a fragment is refused.
    #[staticmethod]
    #[pyo3(signature = (bucket, region, *, endpoint = None, allow_http = false, virtual_hosted_style = false, checksum_sha256 = false, conditional_put = true, access_key_id = None, secret_access_key = None, session_token = None, root_prefix = String::new(), access_scope = String::from("default"), cache_dir = None, cache_max_bytes = None, lease_ttl = None))]
    #[allow(clippy::too_many_arguments)]
    fn s3(
        bucket: String,
        region: String,
        endpoint: Option<String>,
        allow_http: bool,
        virtual_hosted_style: bool,
        checksum_sha256: bool,
        conditional_put: bool,
        access_key_id: Option<String>,
        secret_access_key: Option<String>,
        session_token: Option<String>,
        root_prefix: String,
        access_scope: String,
        cache_dir: Option<PathBuf>,
        cache_max_bytes: Option<u64>,
        lease_ttl: Option<f64>,
    ) -> PyResult<Self> {
        let credentials = match (access_key_id, secret_access_key, session_token) {
            (None, None, None) => Credentials::Environment,
            (Some(access_key_id), Some(secret_access_key), session_token) => Credentials::Static {
                access_key_id,
                secret_access_key,
                session_token,
            },
            _ => {
                return Err(error(
                    Kind::Configuration,
                    "access_key_id and secret_access_key belong together",
                )
                .into());
            }
        };
        if let Some(endpoint) = &endpoint {
            S3Config::check_endpoint(endpoint, allow_http).map_err(storage_error)?;
        }
        let s3 = S3Config {
            endpoint,
            allow_http,
            virtual_hosted_style,
            checksum_mode: if checksum_sha256 {
                ChecksumMode::Sha256
            } else {
                ChecksumMode::WhenRequired
            },
            conditional_put: if conditional_put {
                ConditionalPut::IfNoneMatch
            } else {
                ConditionalPut::Unsupported
            },
            credentials,
            ..S3Config::new(bucket, region)
        };
        storage_config(
            Backend::S3(s3),
            root_prefix,
            access_scope,
            cache_dir,
            cache_max_bytes,
            lease_ttl,
        )
    }

    /// For another process. Explicit keys go with it, those of the environment
    /// do not.
    fn __reduce__(slf: &Bound<'_, Self>) -> PyResult<(Py<PyAny>, Py<PyAny>)> {
        let (py, config) = (slf.py(), &slf.get().config);
        let common = PyDict::new(py);
        common.set_item("root_prefix", &config.root_prefix)?;
        common.set_item("access_scope", &config.access_scope)?;
        common.set_item("cache_dir", &config.cache_dir)?;
        common.set_item("cache_max_bytes", config.cache_max_bytes)?;
        common.set_item("lease_ttl", config.lease_ttl.as_secs_f64())?;
        let (name, args) = match &config.backend {
            Backend::Local { directory } => ("local", (directory,).into_py_any(py)?),
            Backend::S3(s3) => {
                common.set_item("endpoint", &s3.endpoint)?;
                common.set_item("allow_http", s3.allow_http)?;
                common.set_item("virtual_hosted_style", s3.virtual_hosted_style)?;
                let is_sha256 = matches!(s3.checksum_mode, ChecksumMode::Sha256);
                common.set_item("checksum_sha256", is_sha256)?;
                let is_conditional = matches!(s3.conditional_put, ConditionalPut::IfNoneMatch);
                common.set_item("conditional_put", is_conditional)?;
                if let Credentials::Static {
                    access_key_id,
                    secret_access_key,
                    session_token,
                } = &s3.credentials
                {
                    common.set_item("access_key_id", access_key_id)?;
                    common.set_item("secret_access_key", secret_access_key)?;
                    common.set_item("session_token", session_token)?;
                }
                ("s3", (&s3.bucket, &s3.region).into_py_any(py)?)
            }
        };
        let make = slf.get_type().getattr(name)?;
        let partial = py.import("functools")?.getattr("partial")?;
        let make = partial.call((make,), Some(&common))?;
        Ok((make.unbind(), args))
    }

    fn __repr__(&self) -> String {
        format!("StorageConfig({})", self.location())
    }
}

impl StorageConfig {
    /// Two storages with the same location hold the same tables.
    fn location(&self) -> String {
        let config = &self.config;
        let root = match &config.backend {
            Backend::Local { directory } => {
                let directory = directory
                    .canonicalize()
                    .unwrap_or_else(|_| directory.clone());
                format!("file://{}", directory.display())
            }
            Backend::S3(s3) => {
                let endpoint = s3.endpoint.as_deref().unwrap_or(&s3.region);
                format!("s3://{}@{endpoint}", s3.bucket)
            }
        };
        format!(
            "{root}/{} as {}",
            config.root_prefix.trim_matches('/'),
            config.access_scope
        )
    }
}

/// About how much memory the loaded versions of a process may take, beside one
/// that is bigger than this alone.
const MAX_LOADED_BYTES: u64 = 256 * 1024 * 1024;

/// The versions that this process has loaded, through any storage. Only used
/// while attached to the interpreter, so a fork never finds it locked.
static LOADED: StdMutex<Option<LoadedVersions>> = StdMutex::new(None);

fn loaded_versions(py: Python<'_>) -> LoadedVersions {
    let mut loaded = LOADED
        .lock_py_attached(py)
        .unwrap_or_else(PoisonError::into_inner);
    // A forked process begins with nothing.
    let own = loaded.take().filter(LoadedVersions::is_of_this_process);
    let own = own.unwrap_or_else(|| LoadedVersions::new(MAX_LOADED_BYTES));
    loaded.insert(own).clone()
}

/// Forgets the logs of tables that this process has read, so that the next
/// readers read them again. The local copies of files are not touched.
///
/// Nothing needs it to be right: the store is asked at every read. It is for
/// measurements and for checks that must not rely on what was read before.
#[pyfunction]
pub(crate) fn forget_loaded_versions(py: Python<'_>) {
    loaded_versions(py).clear();
}

/// The tables whose loaded version was found to be over the limit alone since the
/// last call, each once: the stream, the number of files and the bytes in memory.
#[pyfunction]
pub(crate) fn take_large_tables(py: Python<'_>) -> Vec<(LogicalStreamId, usize, u64)> {
    let found = loaded_versions(py).take_large_tables().into_iter();
    found
        .map(|table| (LogicalStreamId(table.stream), table.files, table.bytes))
        .collect()
}

/// An open storage. Opening it reaches no store; the first operation does.
#[pyclass(module = "perper._core", frozen, from_py_object)]
#[derive(Clone)]
pub(crate) struct Storage {
    storage: storage::Storage,
    config: StorageConfig,
    location: String,
}

#[pymethods]
impl Storage {
    /// Opens the storage.
    #[new]
    fn new(py: Python<'_>, config: StorageConfig) -> PyResult<Self> {
        let loaded = loaded_versions(py);
        let storage = py
            .detach(|| storage::Storage::open(&config.config)?.remembering(loaded))
            .map_err(storage_error)?;
        Ok(Self {
            storage,
            location: config.location(),
            config,
        })
    }

    /// What the storage was opened with.
    #[getter]
    fn config(&self) -> StorageConfig {
        self.config.clone()
    }

    fn __getnewargs__(&self) -> (StorageConfig,) {
        (self.config.clone(),)
    }

    /// Names the place and the access scope. Equal for storages that hold the
    /// same tables. Contains no credentials.
    #[getter]
    fn location(&self) -> &str {
        &self.location
    }

    /// The access scope the storage was opened under.
    #[getter]
    fn access_scope(&self) -> &str {
        self.storage.access_scope()
    }

    /// The directory with the log of a table on a local disk, or `None` for a
    /// store of objects.
    fn local_log(&self, stream_id: &LogicalStreamId) -> PyResult<Option<PathBuf>> {
        let log = self.storage.local_log(&stream_id.0);
        Ok(log.map_err(storage_error)?)
    }

    /// Waits until everything that was read so far is released. A process that
    /// ends without it leaves files protected until their lease expires.
    fn settle<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let storage = self.storage.clone();
        change(py, async move {
            storage.settle_releases().await.map_err(storage_error)
        })
    }

    fn __repr__(&self) -> String {
        format!("Storage({})", self.location)
    }
}

/// The catalog of published datasets.
#[pyclass(module = "perper._core", frozen, skip_from_py_object)]
pub(crate) struct Catalog(storage::Storage);

#[pymethods]
impl Catalog {
    #[new]
    fn new(storage: Storage) -> Self {
        Self(storage.storage)
    }

    /// The published datasets of one name, or of the whole storage, whose
    /// parameters have the given types and values. All versions are returned.
    #[pyo3(signature = (name = None, params = None))]
    fn list_instances<'py>(
        &self,
        py: Python<'py>,
        name: Option<String>,
        params: Option<&Bound<'py, PyDict>>,
    ) -> Awaitable<'py> {
        let (storage, params) = (self.0.clone(), to_params(params)?);
        read(py, async move {
            let found = storage.list_instances(name.as_deref(), &params).await;
            let found = found.map_err(storage_error)?.into_iter();
            Ok(found.map(DatasetDescriptor).collect::<Vec<_>>())
        })
    }

    /// Rebuilds the catalog from the tables. Safe to repeat.
    fn recover_catalog<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let storage = self.0.clone();
        change(py, async move {
            let found = storage.recover_catalog().await.map_err(storage_error)?;
            let wrap = |streams: Vec<_>| streams.into_iter().map(LogicalStreamId).collect();
            Ok(CatalogRecovery {
                restored: wrap(found.restored),
                intact: wrap(found.intact),
                without_coverage: wrap(found.without_coverage),
                failed: found
                    .failed
                    .into_iter()
                    .map(|(path, failure)| (path.to_string(), failure.to_string()))
                    .collect(),
            })
        })
    }
}

/// What a recovery of the catalog did.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct CatalogRecovery {
    /// Datasets whose entry was missing or different.
    restored: Vec<LogicalStreamId>,
    /// Datasets whose entry was right.
    intact: Vec<LogicalStreamId>,
    /// Tables that have no published coverage yet.
    without_coverage: Vec<LogicalStreamId>,
    /// Tables that could not be read, with the reason.
    failed: Vec<(String, String)>,
}

/// The description of a published dataset.
#[pyclass(module = "perper._core", frozen, from_py_object)]
#[derive(Clone)]
pub(crate) struct DatasetDescriptor(catalog::DatasetDescriptor);

#[pymethods]
impl DatasetDescriptor {
    /// Reads what `to_json` wrote.
    #[staticmethod]
    fn from_json(text: &str) -> PyResult<Self> {
        serde_json::from_str(text).map(Self).map_err(json_error)
    }

    /// The description as JSON.
    fn to_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.0).map_err(json_error)
    }

    /// The identifier of the dataset.
    #[getter]
    fn stream(&self) -> LogicalStreamId {
        LogicalStreamId(self.0.stream)
    }

    /// The identifier of its table.
    #[getter]
    fn table_id(&self) -> &str {
        &self.0.table_id
    }

    /// The data space.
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

    /// The parameters that are not private.
    #[getter]
    fn params<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        from_params(py, &self.0.params)
    }

    /// The settings that change results.
    #[getter]
    fn settings<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        from_params(py, &self.0.settings)
    }

    /// Whether some parameters are private and not listed.
    #[getter]
    fn has_private_params(&self) -> bool {
        self.0.has_private_params
    }

    /// The name of the key column.
    #[getter]
    fn key_column(&self) -> &str {
        &self.0.key_column
    }

    /// The input streams by role.
    #[getter]
    fn inputs(&self) -> BTreeMap<String, LogicalStreamId> {
        let inputs = self.0.inputs.iter();
        inputs
            .map(|(role, input)| (role.clone(), LogicalStreamId(input.stream)))
            .collect()
    }

    /// The columns as a pyarrow schema.
    #[getter]
    fn schema(&self) -> PyResult<PyArrowType<Schema>> {
        let schema = self.0.schema().map_err(storage_error)?;
        Ok(PyArrowType(schema.arrow().as_ref().clone()))
    }

    fn __reduce__(slf: &Bound<'_, Self>) -> PyResult<(Py<PyAny>, (String,))> {
        let from_json = slf.get_type().getattr("from_json")?.unbind();
        Ok((from_json, (slf.get().to_json()?,)))
    }

    fn __repr__(&self) -> String {
        format!(
            "DatasetDescriptor({:?}, code_version={:?}, stream={})",
            self.0.name, self.0.code_version, self.0.stream
        )
    }
}

/// Where a reader stands: the version it reads and the last record it took.
#[pyclass(module = "perper._core", frozen, eq, from_py_object)]
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ReaderPosition(ids::ReaderPosition<i64>);

#[pymethods]
impl ReaderPosition {
    #[new]
    fn new(version: u64, partition: String, key: i64, seq_in_key: u64) -> Self {
        Self(ids::ReaderPosition {
            version,
            partition: LogicalPartitionId(partition),
            key,
            seq_in_key,
        })
    }

    /// The version of the table.
    #[getter]
    fn version(&self) -> u64 {
        self.0.version
    }

    /// The logical partition.
    #[getter]
    fn partition(&self) -> &str {
        &self.0.partition.0
    }

    /// The key.
    #[getter]
    fn key(&self) -> i64 {
        self.0.key
    }

    /// The place among the records with the same key.
    #[getter]
    fn seq_in_key(&self) -> u64 {
        self.0.seq_in_key
    }

    fn __getnewargs__(&self) -> (u64, &str, i64, u64) {
        (
            self.version(),
            self.partition(),
            self.key(),
            self.seq_in_key(),
        )
    }

    fn __repr__(&self) -> String {
        format!(
            "ReaderPosition(version={}, partition={:?}, key={}, seq_in_key={})",
            self.version(),
            self.partition(),
            self.key(),
            self.seq_in_key()
        )
    }
}

fn requirement(
    partitions: Vec<String>,
    input_versions: Option<BTreeMap<String, u64>>,
) -> Requirement {
    Requirement {
        input_versions: input_versions.unwrap_or_default(),
        ..Requirement::partitions(partitions)
    }
}

/// What a reader asks for.
struct Query {
    from_key: i64,
    to_key: i64,
    partitions: Vec<String>,
    input_versions: Option<BTreeMap<String, u64>>,
    batch_rows: usize,
    resume_after: Option<ReaderPosition>,
    reuse_downloads: bool,
}

impl Query {
    fn into_request(self) -> PyResult<ScanRequest<i64>> {
        let range = closed((self.from_key, self.to_key));
        range.validate().map_err(crate::interval::range_error)?;
        if self.batch_rows == 0 {
            return Err(error(Kind::Configuration, "batch_rows must be positive").into());
        }
        let mut request =
            ScanRequest::new(range, requirement(self.partitions, self.input_versions));
        request.batch_rows = self.batch_rows;
        request.resume_after = self.resume_after.map(|position| position.0);
        request.reuse_downloads = self.reuse_downloads;
        Ok(request)
    }
}

/// Reads the published history of one stream, without the process that
/// produced it.
#[pyclass(module = "perper._core", frozen, skip_from_py_object)]
pub(crate) struct History(reader::History<i64>);

impl History {
    fn pinning(history: reader::History<i64>, pins: bool) -> Self {
        Self(if pins {
            history
        } else {
            history.without_pins()
        })
    }
}

#[pymethods]
impl History {
    /// With `pins=False` nothing is written while reading, for credentials
    /// that may only read. Files may then disappear under a very long read,
    /// which ends with an error.
    #[new]
    #[pyo3(signature = (storage, stream, *, pins = true))]
    fn new(storage: &Storage, stream: LogicalStreamId, pins: bool) -> Self {
        Self::pinning(reader::History::new(&storage.storage, stream.0), pins)
    }

    /// The history a catalog entry points to. Another table at the same
    /// address is refused.
    #[staticmethod]
    #[pyo3(signature = (storage, descriptor, *, pins = true))]
    fn from_descriptor(storage: &Storage, descriptor: &DatasetDescriptor, pins: bool) -> Self {
        let history = reader::History::from_descriptor(&storage.storage, &descriptor.0);
        Self::pinning(history, pins)
    }

    /// The versions that readers of any process hold now, one entry for each.
    /// Only looks, and judges their ages by the clock of this machine.
    fn active_pins<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let history = self.0.clone();
        read(py, async move {
            history.active_pins().await.map_err(storage_error)
        })
    }

    /// Keeps a version from every `VACUUM` for a published edition. It is
    /// stored and needs no renewal. `manifest_sha256` has 64 hexadecimal
    /// digits, and `until_utc` is a time after RFC 3339.
    #[pyo3(signature = (edition_id, table_version, owner, manifest_sha256, until_utc = None))]
    fn protect_edition<'py>(
        &self,
        py: Python<'py>,
        edition_id: String,
        table_version: u64,
        owner: String,
        manifest_sha256: &str,
        until_utc: Option<&str>,
    ) -> Awaitable<'py> {
        let manifest_sha256 = parse_digest(manifest_sha256).ok_or_else(|| {
            let message = "manifest_sha256 needs 64 lower-case hexadecimal digits";
            error(Kind::InvalidInput, message)
        })?;
        let until_utc = until_utc.map(str::parse).transpose().map_err(|failure| {
            let message = format!("until_utc is not a time: {failure}");
            error(Kind::InvalidInput, message)
        })?;
        let lease = EditionLease {
            edition_id,
            table_version,
            owner,
            manifest_sha256,
            until_utc,
        };
        let history = self.0.clone();
        change(py, async move {
            let protected = history.protect_edition(&lease).await;
            protected.map_err(storage_error)?;
            Ok(edition_record(lease))
        })
    }

    /// Ends the protection by an edition. Returns whether there was one.
    fn release_edition<'py>(&self, py: Python<'py>, edition_id: String) -> Awaitable<'py> {
        let history = self.0.clone();
        change(py, async move {
            let released = history.release_edition(&edition_id).await;
            released.map_err(storage_error)
        })
    }

    /// The editions that were not released, by name, also those whose time is
    /// over.
    fn editions<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let history = self.0.clone();
        read(py, async move {
            let editions = history.editions().await.map_err(storage_error)?;
            Ok(editions.into_iter().map(edition_record).collect::<Vec<_>>())
        })
    }

    /// The latest or the given version, or `None` when there is no table yet.
    /// The version stays readable while the snapshot exists.
    ///
    /// The process reads the log of a fixed version once. With `pins=False`
    /// the store is asked at every call whether it has the files of the
    /// version, and a missing one is an error.
    #[pyo3(signature = (version = None))]
    fn snapshot<'py>(&self, py: Python<'py>, version: Option<u64>) -> Awaitable<'py> {
        let history = self.0.clone();
        read(py, async move {
            let snapshot = history.snapshot(version).await.map_err(storage_error)?;
            Ok(snapshot.map(Snapshot))
        })
    }

    /// The missing intervals of `[from_key, to_key]`. Without a table
    /// everything is missing.
    #[pyo3(signature = (from_key, to_key, partitions, *, input_versions = None, version = None))]
    fn find_gaps<'py>(
        &self,
        py: Python<'py>,
        from_key: i64,
        to_key: i64,
        partitions: Vec<String>,
        input_versions: Option<BTreeMap<String, u64>>,
        version: Option<u64>,
    ) -> Awaitable<'py> {
        let history = self.0.clone();
        let requirement = requirement(partitions, input_versions);
        read(py, async move {
            let gaps = history
                .find_gaps(&closed((from_key, to_key)), &requirement, version)
                .await;
            gaps.map(intervals).map_err(storage_error)
        })
    }

    /// Reads a fully published range of the latest or the given version, as
    /// an asynchronous iterator of batches.
    #[pyo3(signature = (from_key, to_key, partitions, *, input_versions = None, version = None, batch_rows = 8192, resume_after = None, reuse_downloads = false))]
    #[allow(clippy::too_many_arguments)]
    fn read_batches(
        &self,
        from_key: i64,
        to_key: i64,
        partitions: Vec<String>,
        input_versions: Option<BTreeMap<String, u64>>,
        version: Option<u64>,
        batch_rows: usize,
        resume_after: Option<ReaderPosition>,
        reuse_downloads: bool,
    ) -> PyResult<Scan> {
        let query = Query {
            from_key,
            to_key,
            partitions,
            input_versions,
            batch_rows,
            resume_after,
            reuse_downloads,
        };
        Ok(Scan::new(ScanState::Waiting {
            history: self.0.clone(),
            request: query.into_request()?,
            version,
        }))
    }
}

/// What protects a version for a published edition.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct EditionRecord {
    /// The name of the edition.
    edition_id: String,
    /// The protected version.
    table_version: u64,
    /// Who answers for the release.
    owner: String,
    /// The digest of the manifest as hexadecimal digits.
    manifest_sha256: String,
    /// When the protection ends by itself, after RFC 3339.
    until_utc: Option<String>,
}

fn edition_record(lease: EditionLease) -> EditionRecord {
    EditionRecord {
        edition_id: lease.edition_id,
        table_version: lease.table_version,
        owner: lease.owner,
        manifest_sha256: lease.manifest_sha256.to_string(),
        until_utc: lease.until_utc.map(|until| until.to_rfc3339()),
    }
}

/// A published part of a version.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct PartRecord {
    /// The logical partition.
    partition: String,
    /// The proven keys.
    interval: Interval,
    /// The number of rows. Zero is a proof of emptiness.
    rows: u64,
    /// The digest of the rows as hexadecimal digits.
    checksum: String,
    /// The version that published it.
    version: u64,
    /// The inputs it was computed from, by role.
    inputs: BTreeMap<String, PinnedRanges>,
}

/// One version of a table.
#[pyclass(module = "perper._core", frozen, skip_from_py_object)]
pub(crate) struct Snapshot(table::Snapshot<i64>);

#[pymethods]
impl Snapshot {
    /// The version.
    #[getter]
    fn version(&self) -> u64 {
        self.0.version()
    }

    /// The stream the table belongs to.
    #[getter]
    fn stream(&self) -> LogicalStreamId {
        LogicalStreamId(*self.0.stream())
    }

    /// The identifier of the table.
    #[getter]
    fn table_id(&self) -> &str {
        self.0.table_id()
    }

    /// The generation of the publisher that owns the table.
    #[getter]
    fn generation(&self) -> u64 {
        self.0.generation()
    }

    /// The columns as a pyarrow schema.
    #[getter]
    fn schema(&self) -> PyArrowType<Schema> {
        PyArrowType(self.0.schema().arrow().as_ref().clone())
    }

    /// The name of the key column.
    #[getter]
    fn key_column(&self) -> &str {
        self.0.schema().key_column()
    }

    /// The seconds unused files are kept.
    #[getter]
    fn retention(&self) -> f64 {
        self.0.retention().as_secs_f64()
    }

    /// The description of the dataset. `None` before the first coverage.
    #[getter]
    fn descriptor(&self) -> Option<DatasetDescriptor> {
        self.0.descriptor().cloned().map(DatasetDescriptor)
    }

    /// The logical partitions with published coverage.
    #[getter]
    fn partitions(&self) -> Vec<String> {
        let partitions = self.0.partitions().into_iter();
        partitions.map(|partition| partition.0).collect()
    }

    /// The data files.
    #[getter]
    fn files(&self) -> Vec<FileMeta> {
        self.0.files().iter().map(|(file, _)| meta(file)).collect()
    }

    /// The named values that hold in this version.
    #[getter]
    fn facts(&self) -> BTreeMap<String, String> {
        self.0.facts().clone()
    }

    /// The number of merges that a cycle of maintenance would start now, and
    /// when the age of a file asks for one, in seconds since the epoch. Reads
    /// no file. The limits are those of `Maintenance`.
    #[pyo3(signature = (publish, *, min_small_files = None, max_small_file_age = None, separating_keys = Vec::new()))]
    fn plan_merges(
        &self,
        publish: &PublishConfig,
        min_small_files: Option<usize>,
        max_small_file_age: Option<f64>,
        separating_keys: Vec<i64>,
    ) -> PyResult<(usize, Option<f64>)> {
        let config =
            maintenance_config(min_small_files, max_small_file_age, None, separating_keys)?;
        let plan = OptimizePlan::new(&self.0, &publish.0, &config, now_millis()?);
        let merges = plan.groups.values().map(|group| group.merges.len()).sum();
        let next_check_at = plan.next_check_at.map(|at| at as f64 / 1000.0);
        Ok((merges, next_check_at))
    }

    /// The changes of published keys after `version`, oldest first.
    #[pyo3(signature = (version = 0))]
    fn revisions_since(&self, version: u64) -> Vec<RevisionRecord> {
        let records = self.0.revisions_since(version).iter();
        records.map(revision_record).collect()
    }

    /// The published keys of a partition.
    fn coverage(&self, partition: String) -> CoverageSet {
        CoverageSet(self.0.coverage(&LogicalPartitionId(partition)))
    }

    /// Checks that the store still has every file of this version.
    fn check_files<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let snapshot = self.0.clone();
        read(py, async move {
            snapshot.check_files().await.map_err(storage_error)
        })
    }

    /// The published parts with a key in `[from_key, to_key]`, each as a whole.
    fn parts(&self, from_key: i64, to_key: i64) -> PyResult<Vec<PartRecord>> {
        let wanted = closed((from_key, to_key))
            .to_interval()
            .map_err(crate::interval::range_error)?;
        let records = self.0.coverage_records().iter();
        let found = records.filter(|record| record.part.interval.intersects(&wanted));
        Ok(found
            .map(|CoverageRecord { version, part }| PartRecord {
                partition: part.partition.0.clone(),
                interval: Interval(part.interval.clone()),
                rows: part.rows,
                checksum: part.checksum.to_string(),
                version: *version,
                inputs: part
                    .inputs
                    .iter()
                    .map(|(role, input)| {
                        let stream = LogicalStreamId(input.stream);
                        let ranges = intervals(input.ranges.iter().cloned());
                        (role.clone(), (stream, input.version, ranges))
                    })
                    .collect(),
            })
            .collect())
    }

    /// The missing intervals of `[from_key, to_key]` in this version.
    #[pyo3(signature = (from_key, to_key, partitions, *, input_versions = None))]
    fn find_gaps(
        &self,
        from_key: i64,
        to_key: i64,
        partitions: Vec<String>,
        input_versions: Option<BTreeMap<String, u64>>,
    ) -> PyResult<Vec<Interval>> {
        let gaps = self.0.find_gaps(
            &closed((from_key, to_key)),
            &requirement(partitions, input_versions),
        );
        Ok(gaps.map(intervals).map_err(storage_error)?)
    }

    /// Reads a fully published range of this version, as an asynchronous
    /// iterator of batches.
    ///
    /// With `reuse_downloads` a file without a recorded SHA-256 is downloaded
    /// once by this process and then read from its verified local copy. It is
    /// for readers: code that checks stored rows or writes leaves it off.
    #[pyo3(signature = (from_key, to_key, partitions, *, input_versions = None, batch_rows = 8192, resume_after = None, reuse_downloads = false))]
    #[allow(clippy::too_many_arguments)]
    fn read_batches(
        &self,
        from_key: i64,
        to_key: i64,
        partitions: Vec<String>,
        input_versions: Option<BTreeMap<String, u64>>,
        batch_rows: usize,
        resume_after: Option<ReaderPosition>,
        reuse_downloads: bool,
    ) -> PyResult<Scan> {
        let query = Query {
            from_key,
            to_key,
            partitions,
            input_versions,
            batch_rows,
            resume_after,
            reuse_downloads,
        };
        let scan = self.0.scan(query.into_request()?).map_err(storage_error)?;
        Ok(Scan::new(ScanState::Running(scan)))
    }
}

/// A scan before, during and after its work.
enum ScanState {
    Waiting {
        history: reader::History<i64>,
        request: ScanRequest<i64>,
        version: Option<u64>,
    },
    Running(reader::Scan<i64>),
    Done,
}

/// An asynchronous iterator over the batches of a range. Cancelling an
/// in-flight read ends the scan. Resume from the last delivered position.
#[pyclass(module = "perper._core", frozen, skip_from_py_object)]
pub(crate) struct Scan {
    state: Arc<Mutex<ScanState>>,
    closed: watch::Sender<bool>,
}

impl Scan {
    fn new(state: ScanState) -> Self {
        Self {
            state: Arc::new(Mutex::new(state)),
            closed: watch::Sender::new(false),
        }
    }
}

#[pymethods]
impl Scan {
    fn __aiter__(slf: Bound<'_, Self>) -> Bound<'_, Self> {
        slf
    }

    fn __anext__(&self, py: Python<'_>) -> PyResult<ScanRead> {
        let state = Arc::clone(&self.state);
        let mut closed = self.closed.subscribe();
        let (accept, accepted) = oneshot::channel();
        let future = read(py, async move {
            let mut state = state.lock_owned().await;
            if *closed.borrow() {
                return Ok(Next(None));
            }
            let mut scan = match std::mem::replace(&mut *state, ScanState::Done) {
                ScanState::Waiting {
                    history,
                    request,
                    version,
                } => history
                    .scan(request, version)
                    .await
                    .map_err(storage_error)?,
                ScanState::Running(scan) => scan,
                ScanState::Done => return Ok(Next(None)),
            };
            let batch = scan.next_batch().await.map_err(storage_error)?;
            if batch.is_some() {
                // Serialize reads through consumer resumption, but let aclose
                // release the scan even if nobody awaits the queued result.
                tokio::spawn(async move {
                    tokio::select! {
                        result = accepted => {
                            if result.is_ok() {
                                *state = ScanState::Running(scan);
                            }
                        }
                        _ = closed.changed() => {}
                    }
                });
            }
            Ok(Next(batch.map(ScanBatch)))
        })?;
        Ok(ScanRead {
            iterator: future.call_method0("__await__")?.unbind(),
            future: future.unbind(),
            accept: Some(accept),
        })
    }

    /// Ends the scan early and releases the version it reads.
    fn aclose<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let state = Arc::clone(&self.state);
        let closed = self.closed.clone();
        read(py, async move {
            closed.send_replace(true);
            *state.lock().await = ScanState::Done;
            Ok(())
        })
    }
}

/// The event loop can cancel the task between completing its future and
/// resuming its await iterator. Only a normal resumption accepts the batch.
#[pyclass(skip_from_py_object)]
struct ScanRead {
    future: Py<PyAny>,
    iterator: Py<PyAny>,
    accept: Option<oneshot::Sender<()>>,
}

#[pymethods]
impl ScanRead {
    fn __await__(slf: Py<Self>) -> Py<Self> {
        slf
    }

    fn __iter__(slf: Py<Self>) -> Py<Self> {
        slf
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        // Forward the future's suspension and its exact return value. Only
        // StopIteration(batch) delivers rows. StopAsyncIteration ends the scan.
        let result = self.iterator.bind(py).call_method0("__next__");
        if let Err(error) = &result {
            let accept = self.accept.take();
            if error.is_instance_of::<PyStopIteration>(py) {
                let accept =
                    accept.ok_or_else(|| PyRuntimeError::new_err("scan read already consumed"))?;
                // Explicit close may have already released the scan.
                let _ = accept.send(());
            }
        }
        result
    }

    fn throw(&mut self, exception: Bound<'_, PyAny>) -> PyResult<()> {
        self.accept = None;
        Err(PyErr::from_value(exception))
    }

    fn cancel(&mut self, py: Python<'_>) -> PyResult<bool> {
        let cancelled = self.future.bind(py).call_method0("cancel")?.is_truthy()?;
        if cancelled {
            self.accept = None;
        }
        Ok(cancelled)
    }

    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.future)?;
        visit.call(&self.iterator)
    }
}

/// The next batch, or the end of the iteration.
struct Next(Option<ScanBatch>);

impl<'py> IntoPyObject<'py> for Next {
    type Target = ScanBatch;
    type Output = Bound<'py, ScanBatch>;
    type Error = PyErr;

    fn into_pyobject(self, py: Python<'py>) -> PyResult<Self::Output> {
        match self.0 {
            Some(batch) => Bound::new(py, batch),
            None => Err(PyStopAsyncIteration::new_err(())),
        }
    }
}

/// Rows in the order of key, partition and position within the key.
#[pyclass(module = "perper._core", frozen, skip_from_py_object)]
pub(crate) struct ScanBatch(reader::ScanBatch<i64>);

#[pymethods]
impl ScanBatch {
    /// The declared columns as a pyarrow record batch.
    #[getter]
    fn rows(&self) -> PyArrowType<RecordBatch> {
        PyArrowType(self.0.rows.clone())
    }

    /// The logical partition of every row.
    #[getter]
    fn partitions(&self) -> Vec<&str> {
        let partitions = self.0.partitions.iter();
        partitions.map(|partition| partition.0.as_str()).collect()
    }

    /// The place of every row among those with the same key.
    #[getter]
    fn positions(&self) -> Vec<u64> {
        self.0.positions.clone()
    }

    /// The position after the last row, to continue from later.
    #[getter]
    fn last(&self) -> ReaderPosition {
        ReaderPosition(self.0.last.clone())
    }

    fn __len__(&self) -> usize {
        self.0.rows.num_rows()
    }
}

fn meta(file: &perper_delta::files::DataFile<i64>) -> FileMeta {
    FileMeta::new(
        file.path.clone(),
        file.physical.clone().unwrap_or_default(),
        file.size_bytes,
        file.rows,
    )
}

/// Proven intervals and their uploaded files, ready to be published.
///
/// It is plain data: the publisher can live in another process.
#[pyclass(module = "perper._core", frozen, from_py_object)]
#[derive(Clone)]
pub(crate) struct Submission(writer::Submission<i64>);

#[pymethods]
impl Submission {
    /// Reads what `to_json` wrote.
    #[staticmethod]
    fn from_json(text: &str) -> PyResult<Self> {
        serde_json::from_str(text).map(Self).map_err(json_error)
    }

    /// The submission as JSON.
    fn to_json(&self) -> PyResult<String> {
        serde_json::to_string(&self.0).map_err(json_error)
    }

    /// The stream the rows belong to.
    #[getter]
    fn stream(&self) -> LogicalStreamId {
        LogicalStreamId(self.0.stream)
    }

    /// The execution that made it.
    #[getter]
    fn attempt(&self) -> AttemptId {
        AttemptId(ids::AttemptId {
            generation: self.0.attempt.generation,
            attempt: self.0.attempt.attempt,
        })
    }

    /// Why it was made: `size`, `time`, `end` or `request`.
    #[getter]
    fn reasons(&self) -> Vec<&'static str> {
        let reasons = self.0.reasons.iter();
        reasons
            .map(|reason| match reason {
                writer::Reason::Size => "size",
                writer::Reason::Time => "time",
                writer::Reason::End => "end",
                writer::Reason::Request => "request",
            })
            .collect()
    }

    /// The logical partition, the keys and the number of rows of every proven
    /// interval. An interval without rows is proven to be empty.
    #[getter]
    fn parts(&self) -> Vec<(&str, Interval, u64)> {
        let parts = self.0.parts.iter();
        parts
            .map(|part| {
                let interval = Interval(part.interval.clone());
                (part.partition.0.as_str(), interval, part.rows)
            })
            .collect()
    }

    /// The files with exactly these rows.
    #[getter]
    fn files(&self) -> Vec<FileMeta> {
        self.0.files.iter().map(meta).collect()
    }

    /// What it took to make it.
    #[getter]
    fn measures(&self) -> Measures {
        let measures = &self.0.measures;
        Measures {
            proof_wait_seconds: in_seconds(measures.proof_wait_nanos),
            limit_wait_seconds: in_seconds(measures.limit_wait_nanos),
            upload_seconds: in_seconds(measures.upload_nanos),
            target_bytes: measures.target_bytes,
            estimated_bytes: measures.estimated_bytes.clone(),
        }
    }

    fn __reduce__(slf: &Bound<'_, Self>) -> PyResult<(Py<PyAny>, (String,))> {
        let from_json = slf.get_type().getattr("from_json")?.unbind();
        Ok((from_json, (slf.get().to_json()?,)))
    }
}

fn in_seconds(nanos: u64) -> f64 {
    Duration::from_nanos(nanos).as_secs_f64()
}

/// What it took to make a submission.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct Measures {
    /// From the arrival of its first row to the first proof.
    proof_wait_seconds: f64,
    /// From the first proof until size, time or end asked for the submission.
    limit_wait_seconds: f64,
    /// The uploads, with those that had to be repeated.
    upload_seconds: f64,
    /// The size at which a file is closed.
    target_bytes: u64,
    /// The last estimate for every file before it was closed, in the order of
    /// `Submission.files`.
    estimated_bytes: Vec<u64>,
}

/// What a writer has received and what it holds now.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct WriterStats {
    /// The rows received.
    input_rows: u64,
    /// Their size in memory.
    input_bytes: u64,
    /// The memory held by unproven rows and open row groups.
    memory_bytes: u64,
    /// The highest `memory_bytes` so far, before rows were moved to the disk.
    peak_memory_bytes: u64,
    /// The closed files that are not uploaded yet.
    waiting_uploads: u64,
    /// The size of these files.
    waiting_upload_bytes: u64,
}

/// Protects the unpublished files of one writer from every cleaning up, until
/// it is released or the last object that uses it is gone.
///
/// The files carry its name, wherever they are written.
#[pyclass(module = "perper._core", frozen, from_py_object)]
#[derive(Clone)]
pub(crate) struct WriterLease(lease::WriterLease);

#[pymethods]
impl WriterLease {
    /// Announces a new writer of a stream, which may have no table yet.
    #[staticmethod]
    fn start<'py>(py: Python<'py>, storage: Storage, stream_id: LogicalStreamId) -> Awaitable<'py> {
        change(py, async move {
            let started = lease::WriterLease::start(&storage.storage, &stream_id.0).await;
            Ok(Self(started.map_err(storage_error)?))
        })
    }

    /// The name of the writer.
    #[getter]
    fn id(&self) -> String {
        self.0.id().to_string()
    }

    /// Ends the writer at once, whoever still refers to it, and returns when the
    /// lease is given back. Its publisher publishes nothing more. A lease that
    /// cannot be deleted is no error: it expires by itself.
    fn release<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let writer = self.0.clone();
        change(
            py,
            async move { writer.release().await.map_err(storage_error) },
        )
    }
}

/// Turns the rows and proofs of one attempt into submissions.
///
/// Rows stay invisible until their keys are proven complete.
#[pyclass(module = "perper._core", frozen, skip_from_py_object)]
pub(crate) struct BatchWriter {
    writer: Arc<Mutex<HistoryWriter<i64>>>,
    meter: writer::WriterMeter,
}

impl BatchWriter {
    /// Runs a step that encodes rows away from the threads that do I/O.
    fn encode<'py>(
        &self,
        py: Python<'py>,
        step: impl FnOnce(&mut HistoryWriter<i64>) -> perper_delta::Result<()> + Send + 'static,
    ) -> Awaitable<'py> {
        let writer = Arc::clone(&self.writer);
        change(py, async move {
            let mut writer: OwnedMutexGuard<_> = writer.lock_owned().await;
            tokio::task::spawn_blocking(move || step(&mut writer))
                .await
                .map_err(|failure| error(Kind::Storage, failure))?
                .map_err(storage_error)
        })
    }
}

fn finished(
    result: perper_delta::Result<writer::Finished<i64>>,
) -> Result<(Vec<Submission>, u64), Failure> {
    let finished = result.map_err(storage_error)?;
    let submissions = finished.submissions.into_iter().map(Submission).collect();
    Ok((submissions, finished.unproven_rows))
}

#[pymethods]
impl BatchWriter {
    /// The files of one attempt. The columns must be those of the table, and
    /// `writer` is the name of the [`WriterLease`] that protects the files.
    #[new]
    #[pyo3(signature = (storage, stream, schema, attempt, *, writer, key_column = "key", publish = None, memory_budget_bytes = None))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        storage: &Storage,
        stream: LogicalStreamId,
        schema: PyArrowType<Schema>,
        attempt: AttemptId,
        writer: &str,
        key_column: &str,
        publish: Option<PublishConfig>,
        memory_budget_bytes: Option<usize>,
    ) -> PyResult<Self> {
        let default = WriterOptions::default();
        let options = WriterOptions {
            publish: publish.unwrap_or_default().0,
            memory_budget_bytes: memory_budget_bytes.unwrap_or(default.memory_budget_bytes),
        };
        let schema =
            DatasetSchema::new::<i64>(Arc::new(schema.0), key_column).map_err(storage_error)?;
        let attempt = written_by(writer.parse().map_err(storage_error)?, attempt);
        let writer = HistoryWriter::new(&storage.storage, stream.0, schema, attempt, options);
        Ok(Self {
            meter: writer.meter(),
            writer: Arc::new(Mutex::new(writer)),
        })
    }

    /// What the writer has received and holds now, also during an upload.
    fn stats(&self) -> WriterStats {
        let stats = self.meter.stats();
        WriterStats {
            input_rows: stats.input_rows,
            input_bytes: stats.input_bytes,
            memory_bytes: stats.memory_bytes,
            peak_memory_bytes: stats.peak_memory_bytes,
            waiting_uploads: stats.waiting_uploads,
            waiting_upload_bytes: stats.waiting_upload_bytes,
        }
    }

    /// Adds a logical partition with the keys it may write. A live partition
    /// has no `to_key`. `scope` comes from `computation_scope`, `inputs` name
    /// the pinned streams by role with their version and the used ranges.
    #[pyo3(signature = (partition, scope, from_key, to_key = None, *, from_included = true, to_included = true, inputs = None))]
    #[allow(clippy::too_many_arguments)]
    fn assign<'py>(
        &self,
        py: Python<'py>,
        partition: String,
        scope: &[u8],
        from_key: i64,
        to_key: Option<i64>,
        from_included: bool,
        to_included: bool,
        inputs: Option<BTreeMap<String, PinnedRanges>>,
    ) -> Awaitable<'py> {
        let assignment = Assignment {
            partition: LogicalPartitionId(partition),
            start: bound(from_key, from_included),
            end: to_key.map(|key| bound(key, to_included)),
            scope: digest_from_bytes(scope)?,
            inputs: inputs
                .unwrap_or_default()
                .into_iter()
                .map(|(role, (stream, version, ranges))| {
                    let ranges: Vec<CoreInterval<i64>> =
                        ranges.into_iter().map(|range| range.0).collect();
                    let input = InputRef {
                        stream: stream.0,
                        version,
                        ranges,
                    };
                    (role, input)
                })
                .collect(),
        };
        self.encode(py, move |writer| writer.assign(assignment))
    }

    /// Takes rows in the order of the source.
    #[pyo3(signature = (partition, rows, *, physical_partition = None))]
    fn push<'py>(
        &self,
        py: Python<'py>,
        partition: String,
        rows: PyArrowType<RecordBatch>,
        physical_partition: Option<String>,
    ) -> Awaitable<'py> {
        let partition = LogicalPartitionId(partition);
        let physical = physical_partition.map(PhysicalPartitionId);
        let rows = borrow(&rows.0).map_err(|failure| error(Kind::InvalidInput, failure))?;
        self.encode(py, move |writer| {
            writer.push(&partition, physical.as_ref(), &rows)
        })
    }

    /// Declares every key up to `through_key` complete, with or without rows.
    /// Only the source can know this.
    #[pyo3(signature = (partition, through_key, *, through_included = true, source_position = None, artifacts = Vec::new()))]
    fn prove<'py>(
        &self,
        py: Python<'py>,
        partition: String,
        through_key: i64,
        through_included: bool,
        source_position: Option<String>,
        artifacts: Vec<ArtifactRef>,
    ) -> Awaitable<'py> {
        let partition = LogicalPartitionId(partition);
        let proof = Proof {
            through: bound(through_key, through_included),
            source_position,
            artifacts: artifacts.into_iter().map(|artifact| artifact.0).collect(),
        };
        self.encode(py, move |writer| writer.prove(&partition, proof))
    }

    /// Returns a submission when the size or the time has been reached and
    /// something is proven, otherwise `None`.
    fn poll<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let writer = Arc::clone(&self.writer);
        change(py, async move {
            let submission = writer.lock().await.poll().await;
            Ok(submission.map_err(storage_error)?.map(Submission))
        })
    }

    /// Returns a submission of everything that is proven, before the size or
    /// the time is reached, or `None`.
    ///
    /// `upload_before` are seconds since the epoch. Uploads that take longer
    /// are given up then, and so is the wait for an earlier call. A request
    /// without an answer is dropped, and what a store has of a file in parts is
    /// removed by the bucket lifecycle. Another call continues with the rest.
    #[pyo3(signature = (*, upload_before = None))]
    fn flush<'py>(&self, py: Python<'py>, upload_before: Option<f64>) -> Awaitable<'py> {
        let deadline = deadline("upload_before", upload_before)?;
        let writer = Arc::clone(&self.writer);
        change(py, async move {
            let flushing = async { writer.lock().await.flush().await };
            let submission = match deadline {
                Some(deadline) => deadline.bound(flushing).await,
                None => flushing.await,
            };
            Ok(submission.map_err(storage_error)?.map(Submission))
        })
    }

    /// The seconds until `poll` should be called although nothing arrives.
    fn time_to_deadline<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let writer = Arc::clone(&self.writer);
        read(py, async move {
            let left = writer.lock().await.time_to_deadline();
            Ok(left.map(|left| left.as_secs_f64()))
        })
    }

    /// Ends a complete retrieval: every assigned range counts as proven to its
    /// end. Returns the last submissions and the number of rows beyond the
    /// proof, which are dropped.
    fn finish<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let writer = Arc::clone(&self.writer);
        change(
            py,
            async move { finished(writer.lock().await.finish().await) },
        )
    }

    /// Ends an incomplete retrieval or a live session: only what was proven is
    /// returned.
    fn stop<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let writer = Arc::clone(&self.writer);
        change(
            py,
            async move { finished(writer.lock().await.stop().await) },
        )
    }
}

/// What became of one proven interval.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct PartOutcome {
    /// `published`, `already_published` or `completed`, when only a part of
    /// the interval was new.
    status: &'static str,
    /// The version that made it visible.
    version: Option<u64>,
    /// The new keys of a `completed` interval.
    added: Vec<Interval>,
}

/// The result of a publication.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct PublishReport {
    /// The version of the table afterwards.
    version: u64,
    /// For every submission the outcomes of its intervals, or the exception
    /// that explains why it was refused.
    submissions: Vec<Py<PyAny>>,
}

/// A report before it has reached Python.
struct RawReport(publisher::PublishReport<i64>);

impl<'py> IntoPyObject<'py> for RawReport {
    type Target = PublishReport;
    type Output = Bound<'py, PublishReport>;
    type Error = PyErr;

    fn into_pyobject(self, py: Python<'py>) -> PyResult<Self::Output> {
        let submissions = self.0.submissions.into_iter().map(|result| match result {
            Ok(outcomes) => {
                let outcomes: Vec<_> = outcomes.into_iter().map(part_outcome).collect();
                outcomes.into_py_any(py)
            }
            Err(failure) => PyErr::from(storage_error(failure)).into_py_any(py),
        });
        let report = PublishReport {
            version: self.0.version,
            submissions: submissions.collect::<PyResult<_>>()?,
        };
        Bound::new(py, report)
    }
}

fn part_outcome(outcome: CoreOutcome<i64>) -> PartOutcome {
    match outcome {
        CoreOutcome::Published { version } => PartOutcome {
            status: "published",
            version: Some(version),
            added: Vec::new(),
        },
        CoreOutcome::AlreadyPublished => PartOutcome {
            status: "already_published",
            version: None,
            added: Vec::new(),
        },
        CoreOutcome::Completed { version, added } => PartOutcome {
            status: "completed",
            version: Some(version),
            added: intervals(added),
        },
    }
}

/// A change of keys that were already published.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct RevisionRecord {
    /// The version that made the change.
    version: u64,
    /// The logical partition.
    partition: String,
    /// Exactly the keys that changed.
    affected: Vec<Interval>,
    /// The number of new rows.
    rows: u64,
    /// `late`, when rows were added, or `correction`, when all were replaced.
    kind: &'static str,
}

fn revision_record(record: &CoreRevision<i64>) -> RevisionRecord {
    RevisionRecord {
        version: record.version,
        partition: record.partition.0.clone(),
        affected: intervals(record.affected.clone()),
        rows: record.rows,
        kind: match record.change {
            Change::Late { .. } => "late",
            Change::Correction { .. } => "correction",
        },
    }
}

/// What a publisher has done since it took the table over.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct PublisherStats {
    /// Committed transactions.
    commits: u64,
    /// Commits that were repeated, because another one was faster.
    lost_races: u64,
    /// The added files.
    files_written: u64,
    /// The size of the added files.
    bytes_written: u64,
    /// How long all the commits took, also those that were repeated.
    commit_seconds: f64,
    /// The last committed transaction: what it did, its version, the number and
    /// the size of its files, and the seconds that the commit took.
    last: Option<(&'static str, u64, u64, u64, f64)>,
}

/// A role as one writer has claimed it.
#[pyclass(module = "perper._core", frozen, eq, from_py_object)]
#[derive(Clone, PartialEq)]
pub(crate) struct RoleClaim(terms::RoleClaim);

#[pymethods]
impl RoleClaim {
    /// The role.
    #[getter]
    fn role(&self) -> &str {
        &self.0.role
    }

    /// How many times it had changed hands by then, this time included.
    #[getter]
    fn epoch(&self) -> u64 {
        self.0.epoch
    }

    /// The name of the writer that claimed it.
    #[getter]
    fn holder(&self) -> String {
        self.0.holder.to_string()
    }

    fn __repr__(&self) -> String {
        format!(
            "RoleClaim(role={:?}, epoch={}, holder={:?})",
            self.0.role,
            self.0.epoch,
            self.holder()
        )
    }
}

fn terms(
    facts: Option<Facts>,
    expected: Option<Facts>,
    claims: Vec<RoleClaim>,
    deadline: Option<Deadline>,
) -> Terms {
    Terms {
        facts: facts.unwrap_or_default(),
        expected: expected.unwrap_or_default(),
        claims: claims.into_iter().map(|claim| claim.0).collect(),
        deadline,
    }
}

/// The only writer of a table while it holds the current generation.
#[pyclass(module = "perper._core", frozen, skip_from_py_object)]
pub(crate) struct Publisher {
    publisher: Arc<Mutex<publisher::Publisher<i64>>>,
    catalog: catalog::CatalogCopy,
    generation: u64,
    writer: WriterId,
    publish: StdMutex<PublishConfig>,
}

fn lock(publish: &StdMutex<PublishConfig>) -> MutexGuard<'_, PublishConfig> {
    // A plain value cannot be left half written.
    publish.lock().unwrap_or_else(PoisonError::into_inner)
}

#[pymethods]
impl Publisher {
    /// Takes over the table of a dataset, or creates it. Every earlier
    /// publisher is refused from then on. It publishes the files of `writer`
    /// and keeps its lease.
    ///
    /// Parameters named in `private` are part of the identity but are not
    /// written to the catalog.
    #[staticmethod]
    #[pyo3(signature = (storage, writer, spec, schema, *, coordinator_id, key_column = "key", private = BTreeSet::new(), publish = None, retention = None))]
    #[allow(clippy::too_many_arguments)]
    fn acquire<'py>(
        py: Python<'py>,
        storage: Storage,
        writer: WriterLease,
        spec: LogicalStreamSpec,
        schema: PyArrowType<Schema>,
        coordinator_id: String,
        key_column: &str,
        private: BTreeSet<String>,
        publish: Option<PublishConfig>,
        retention: Option<f64>,
    ) -> Awaitable<'py> {
        let schema =
            DatasetSchema::new::<i64>(Arc::new(schema.0), key_column).map_err(storage_error)?;
        let mut definition = catalog::DatasetDefinition::new(spec.0, schema);
        definition.private = private;
        let publish = publish.unwrap_or_default();
        let mut config = PublisherConfig::new(coordinator_id);
        config.publish = publish.0;
        if let Some(retention) = retention {
            config.retention = seconds("retention", retention)?;
        }
        change(py, async move {
            let acquired =
                publisher::Publisher::acquire(&storage.storage, writer.0, definition, config);
            let publisher = acquired.await.map_err(storage_error)?;
            Ok(Self {
                catalog: publisher.catalog().clone(),
                generation: publisher.generation(),
                writer: publisher.writer(),
                publisher: Arc::new(Mutex::new(publisher)),
                publish: StdMutex::new(publish),
            })
        })
    }

    /// The generation that was acquired.
    #[getter]
    fn generation(&self) -> u64 {
        self.generation
    }

    /// The name of the writer whose files it publishes.
    #[getter]
    fn writer(&self) -> String {
        self.writer.to_string()
    }

    /// The version this publisher knows, without asking the store.
    fn snapshot<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let publisher = Arc::clone(&self.publisher);
        read(py, async move {
            Ok(Snapshot(publisher.lock().await.snapshot().clone()))
        })
    }

    /// Reads the latest version and checks that the table is still owned.
    fn refresh<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let publisher = Arc::clone(&self.publisher);
        change(py, async move {
            let mut publisher = publisher.lock().await;
            let snapshot = publisher.refresh().await.map_err(storage_error)?;
            Ok(Snapshot(snapshot.clone()))
        })
    }

    /// What this publisher has done so far.
    fn stats<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let publisher = Arc::clone(&self.publisher);
        read(py, async move {
            let stats = publisher.lock().await.stats();
            Ok(PublisherStats {
                commits: stats.commits,
                lost_races: stats.lost_races,
                files_written: stats.files_written,
                bytes_written: stats.bytes_written,
                commit_seconds: in_seconds(stats.commit_nanos),
                last: stats.last.map(|last| {
                    let seconds = in_seconds(last.nanos);
                    (
                        last.operation,
                        last.version,
                        last.files,
                        last.bytes,
                        seconds,
                    )
                }),
            })
        })
    }

    /// Claims roles in one transaction, all or none. Each comes with the epoch
    /// after which it is claimed: 0 when nobody has had it, `None` whatever the
    /// last one is. With another last epoch this raises `FencedError` for the
    /// first such role.
    ///
    /// Claiming a role that this writer still holds changes nothing. After a lost
    /// answer, a repeated claim with `None` also takes the role back from whoever
    /// has claimed it since. With a number it raises `FencedError` then.
    fn claim<'py>(&self, py: Python<'py>, roles: BTreeMap<String, Option<u64>>) -> Awaitable<'py> {
        let publisher = Arc::clone(&self.publisher);
        change(py, async move {
            let mut publisher = publisher.lock().await;
            let claims = publisher.claim(&roles).await.map_err(storage_error)?;
            Ok(claims.into_iter().map(RoleClaim).collect::<Vec<_>>())
        })
    }

    /// Publishes submissions, as many as possible in one transaction. An error
    /// leaves the outcome open: publishing the same submissions again
    /// recognizes what did land.
    ///
    /// With any of the other arguments, everything lands in one transaction or
    /// nothing does, and a refused submission is raised:
    ///
    /// - `facts` are new values by name, `None` ends one. A fact that has another
    ///   value now raises `FactChangedError`, unless that value is `expected`;
    /// - `expected` are values by name that must still hold, `None` for a fact
    ///   that must be absent;
    /// - `claims` are roles that this writer must still have, or `FencedError`;
    /// - `commit_before` are seconds since the epoch. The transaction is not sent
    ///   any more from that time on.
    #[pyo3(signature = (submissions, facts = None, *, expected = None, claims = Vec::new(), commit_before = None))]
    #[allow(clippy::too_many_arguments)]
    fn publish<'py>(
        &self,
        py: Python<'py>,
        submissions: Vec<Submission>,
        facts: Option<Facts>,
        expected: Option<Facts>,
        claims: Vec<RoleClaim>,
        commit_before: Option<f64>,
    ) -> Awaitable<'py> {
        let deadline = deadline("commit_before", commit_before)?;
        let is_free =
            facts.is_none() && expected.is_none() && claims.is_empty() && deadline.is_none();
        let terms = (!is_free).then(|| terms(facts, expected, claims, deadline));
        let publisher = Arc::clone(&self.publisher);
        let submissions = submissions.into_iter().map(|submission| submission.0);
        let submissions: Vec<_> = submissions.collect();
        let catalog = self.catalog.clone();
        change(py, async move {
            let mut publisher = match &deadline {
                Some(deadline) => deadline
                    .bound(async { Ok(publisher.lock().await) })
                    .await
                    .map_err(storage_error)?,
                None => publisher.lock().await,
            };
            let report = match terms {
                Some(terms) => publisher.publish_with(&submissions, &terms).await,
                None => publisher.publish(submissions).await,
            };
            drop(publisher);
            // Nobody has to wait for the entry in the catalog, except the end of
            // the process.
            tokio::spawn(to_its_end(async move { catalog.settled().await }));
            report.map(RawReport).map_err(storage_error)
        })
    }

    /// Adds late rows to keys that are already published, in one transaction
    /// with `facts`. Returns the record of the change and whether it had been
    /// published before. The other arguments are those of `publish`.
    ///
    /// The rows are ordered by key. A row is recognized by its position in the
    /// source, `id` are the 32 bytes that name this set of rows.
    #[pyo3(signature = (partition, rows, source_positions, attempt, id, *, facts = None, expected = None, claims = Vec::new()))]
    #[allow(clippy::too_many_arguments)]
    fn publish_revision<'py>(
        &self,
        py: Python<'py>,
        partition: String,
        rows: PyArrowType<RecordBatch>,
        source_positions: Vec<String>,
        attempt: AttemptId,
        id: &[u8],
        facts: Option<Facts>,
        expected: Option<Facts>,
        claims: Vec<RoleClaim>,
    ) -> Awaitable<'py> {
        let publisher = Arc::clone(&self.publisher);
        let revision = revision::Revision {
            partition: LogicalPartitionId(partition),
            physical: None,
            rows: borrow(&rows.0).map_err(|failure| error(Kind::InvalidInput, failure))?,
            source_positions,
            inputs: BTreeMap::new(),
            id: ids::PartId(digest_from_bytes(id)?),
            attempt: written_by(self.writer, attempt),
        };
        let terms = terms(facts, expected, claims, None);
        change(py, async move {
            let mut publisher = publisher.lock().await;
            let revised = publisher
                .publish_revision(&revision, &terms)
                .await
                .map_err(storage_error)?;
            Ok((revision_record(&revised.record), revised.already_published))
        })
    }

    /// Replaces every row of a covered interval in one transaction, see
    /// [`publisher::Publisher::replace_interval`]. Returns the record of the
    /// change and whether it had been published before.
    ///
    /// The submission has exactly one interval; without rows this becomes
    /// empty. `based_on` is the version the new rows were computed from: a later
    /// change of the interval refuses them. `id` are the 32 bytes that name this
    /// correction. `claims` are those of `publish`.
    #[pyo3(signature = (submission, based_on, id, *, claims = Vec::new()))]
    fn replace_interval<'py>(
        &self,
        py: Python<'py>,
        submission: Submission,
        based_on: u64,
        id: &[u8],
        claims: Vec<RoleClaim>,
    ) -> Awaitable<'py> {
        let publisher = Arc::clone(&self.publisher);
        let correction = revision::Correction {
            id: ids::PartId(digest_from_bytes(id)?),
            based_on,
            submission: submission.0,
        };
        let terms = terms(None, None, claims, None);
        change(py, async move {
            let mut publisher = publisher.lock().await;
            let revised = publisher
                .replace_interval(&correction, &terms)
                .await
                .map_err(storage_error)?;
            Ok((revision_record(&revised.record), revised.already_published))
        })
    }

    /// Waits until the dataset can be found in the catalog. Returns why that
    /// failed, or `None`. A failed copy does not affect the published rows and
    /// is repeated by the next publication.
    fn settle_catalog<'py>(&self, py: Python<'py>) -> Awaitable<'py> {
        let catalog = self.catalog.clone();
        read(py, async move {
            Ok(match catalog.settled().await {
                catalog::CatalogStatus::Failed { error } => Some(error),
                _ => None,
            })
        })
    }
}

fn maintenance_config(
    min_small_files: Option<usize>,
    max_small_file_age: Option<f64>,
    checkpoint_interval: Option<u64>,
    separating_keys: Vec<i64>,
) -> PyResult<MaintenanceConfig> {
    let mut config = MaintenanceConfig {
        separating_keys,
        ..MaintenanceConfig::default()
    };
    if let Some(files) = min_small_files {
        config.min_small_files = files;
    }
    if let Some(age) = max_small_file_age {
        config.max_small_file_age = seconds("max_small_file_age", age)?;
    }
    if let Some(interval) = checkpoint_interval {
        config.checkpoint_interval = (interval > 0).then_some(interval);
    }
    Ok(config)
}

fn now_millis() -> Result<i64, Failure> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|failure| error(Kind::Storage, failure))?;
    Ok(i64::try_from(now.as_millis()).unwrap_or(i64::MAX))
}

/// Merges small files and removes files nobody needs.
#[pyclass(module = "perper._core", frozen, skip_from_py_object)]
pub(crate) struct Maintenance {
    publisher: Py<Publisher>,
    config: MaintenanceConfig,
}

#[pymethods]
impl Maintenance {
    /// Maintenance under the generation of a publisher. A merge starts when
    /// `min_small_files` small files exist or when one is older than
    /// `max_small_file_age` seconds. `checkpoint_interval` is in versions;
    /// zero writes no checkpoints. No merged data file crosses one of the
    /// `separating_keys`.
    #[new]
    #[pyo3(signature = (publisher, *, min_small_files = None, max_small_file_age = None, checkpoint_interval = None, separating_keys = Vec::new()))]
    fn new(
        publisher: Py<Publisher>,
        min_small_files: Option<usize>,
        max_small_file_age: Option<f64>,
        checkpoint_interval: Option<u64>,
        separating_keys: Vec<i64>,
    ) -> PyResult<Self> {
        let config = maintenance_config(
            min_small_files,
            max_small_file_age,
            checkpoint_interval,
            separating_keys,
        )?;
        Ok(Self { publisher, config })
    }

    /// Runs one cycle: merge, publish, clean up. `attempt` names it and must
    /// not be used by any writer of this generation. While the files are
    /// merged, the publisher goes on publishing.
    #[pyo3(signature = (attempt, *, publish = None, protected_versions = BTreeSet::new(), ended_attempts = Vec::new()))]
    fn run<'py>(
        &self,
        py: Python<'py>,
        attempt: u64,
        publish: Option<PublishConfig>,
        protected_versions: BTreeSet<u64>,
        ended_attempts: Vec<AttemptId>,
    ) -> Awaitable<'py> {
        let owner = self.publisher.get();
        if let Some(publish) = publish {
            *lock(&owner.publish) = publish;
        }
        let (publisher, config) = (Arc::clone(&owner.publisher), self.config.clone());
        let (publish, writer) = (lock(&owner.publish).0, owner.writer);
        let options = VacuumOptions {
            protected_versions,
            ended_attempts: ended_attempts
                .into_iter()
                .map(|attempt| written_by(owner.writer, attempt))
                .collect(),
            ..VacuumOptions::default()
        };
        change(py, async move {
            let snapshot = {
                let mut publisher = publisher.lock().await;
                publisher.refresh().await.map_err(storage_error)?.clone()
            };
            let plan = OptimizePlan::new(&snapshot, &publish, &config, now_millis()?);
            let attempt = Attempt {
                generation: snapshot.generation(),
                attempt,
                writer: Some(writer),
            };
            let prepared = snapshot.prepare_optimize(&plan, attempt).await;
            let prepared = prepared.map_err(storage_error)?;
            // The cleaning up reads other versions, not this pinned one.
            drop(snapshot);

            let mut publisher = publisher.lock().await;
            let optimized = publisher.commit_optimize(prepared).await;
            let (optimize, verified) = optimized.map_err(storage_error)?;
            let vacuum = publisher.vacuum(&verified, &options).await;
            let vacuum = vacuum.map_err(storage_error)?;
            let checkpoint = match config.checkpoint_interval {
                Some(interval) => publisher.checkpoint(interval).await,
                None => Ok(None),
            };
            let triggers: BTreeSet<_> = plan
                .groups
                .values()
                .filter_map(|group| group.trigger)
                .map(|trigger| match trigger {
                    Trigger::Count => "count",
                    Trigger::Age => "age",
                })
                .collect();
            Ok(MaintenanceReport {
                triggers: triggers.into_iter().collect(),
                small_files: plan.groups.values().map(|group| group.small_files).sum(),
                next_check_at: plan.next_check_at.map(|at| at as f64 / 1000.0),
                files_before: optimize.files_before,
                files_after: optimize.files_after,
                bytes_before: optimize.bytes_before,
                bytes_after: optimize.bytes_after,
                stale_merges: optimize.stale_merges,
                optimize_version: optimize.version,
                deleted: vacuum.deleted,
                bytes_deleted: vacuum.bytes,
                in_flight: vacuum.in_flight,
                pinned_versions: vacuum.pinned_versions.into_iter().collect(),
                checkpoint: checkpoint.map_err(storage_error)?,
            })
        })
    }
}

/// What a maintenance cycle did.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct MaintenanceReport {
    /// Why files were merged: `count`, `age`, both or nothing.
    triggers: Vec<&'static str>,
    /// The new small files, also those that find nothing to be merged with.
    small_files: usize,
    /// When the age of a waiting file asks for the next cycle, in seconds
    /// since the Unix epoch.
    next_check_at: Option<f64>,
    /// The merged files.
    files_before: usize,
    /// The files they became.
    files_after: usize,
    /// The size of the merged files.
    bytes_before: u64,
    /// The size of the files they became.
    bytes_after: u64,
    /// Merges that were dropped, because their files had changed meanwhile.
    stale_merges: usize,
    /// The version of the merge, when there was one.
    optimize_version: Option<u64>,
    /// The removed files.
    deleted: Vec<String>,
    /// Their size.
    bytes_deleted: u64,
    /// Unpublished files that a running attempt can still submit.
    in_flight: Vec<String>,
    /// The versions that readers held during the clean up.
    pinned_versions: Vec<u64>,
    /// The version of the Delta checkpoint, when one was written.
    checkpoint: Option<u64>,
}

/// A verified external object, for example a model.
#[pyclass(module = "perper._core", frozen, eq, from_py_object)]
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ArtifactRef(artifacts::ArtifactRef);

#[pymethods]
impl ArtifactRef {
    #[new]
    fn new(uri: String, size_bytes: u64, format: String, sha256: &[u8]) -> PyResult<Self> {
        Ok(Self(artifacts::ArtifactRef {
            uri,
            size_bytes,
            format,
            sha256: digest_from_bytes(sha256)?,
        }))
    }

    /// The full address.
    #[getter]
    fn uri(&self) -> &str {
        &self.0.uri
    }

    /// The exact length.
    #[getter]
    fn size_bytes(&self) -> u64 {
        self.0.size_bytes
    }

    /// The format, as the author names it.
    #[getter]
    fn format(&self) -> &str {
        &self.0.format
    }

    /// The digest of the content.
    #[getter]
    fn sha256<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, self.0.sha256.as_bytes())
    }

    fn __getnewargs__<'py>(&self, py: Python<'py>) -> (&str, u64, &str, Bound<'py, PyBytes>) {
        (
            self.uri(),
            self.size_bytes(),
            self.format(),
            self.sha256(py),
        )
    }

    fn __repr__(&self) -> String {
        format!("ArtifactRef({:?})", self.0.uri)
    }
}

/// Immutable external objects of one stream.
#[pyclass(module = "perper._core", frozen, skip_from_py_object)]
pub(crate) struct Artifacts {
    storage: storage::Storage,
    stream: ids::LogicalStreamId,
}

/// The content of an object, `bytes` in Python.
struct Content(Bytes);

impl<'py> IntoPyObject<'py> for Content {
    type Target = PyBytes;
    type Output = Bound<'py, PyBytes>;
    type Error = Infallible;

    fn into_pyobject(self, py: Python<'py>) -> Result<Self::Output, Infallible> {
        Ok(PyBytes::new(py, &self.0))
    }
}

#[pymethods]
impl Artifacts {
    #[new]
    fn new(storage: Storage, stream: LogicalStreamId) -> Self {
        Self {
            storage: storage.storage,
            stream: stream.0,
        }
    }

    /// Uploads an object, reads it back and returns the reference to publish.
    fn put<'py>(&self, py: Python<'py>, format: String, content: Vec<u8>) -> Awaitable<'py> {
        let (storage, stream) = (self.storage.clone(), self.stream);
        change(py, async move {
            let artifact = storage.put_artifact(&stream, format, content.into()).await;
            artifact.map(ArtifactRef).map_err(storage_error)
        })
    }

    /// Reads an object and checks its length and content.
    fn read<'py>(&self, py: Python<'py>, artifact: ArtifactRef) -> Awaitable<'py> {
        let (storage, stream) = (self.storage.clone(), self.stream);
        read(py, async move {
            let content = storage.read_artifact(&stream, &artifact.0).await;
            content.map(Content).map_err(storage_error)
        })
    }
}
