//! Shared setup: a dataset, a storage in a temporary directory and a store
//! that counts requests and fails on demand.

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arrow::array::{Array as _, AsArray as _, Float64Array, Int64Array, RecordBatch};
use arrow::datatypes::{DataType, Field, Int64Type, Schema};
use async_trait::async_trait;
use chrono::TimeDelta;
use futures::future::{Either, select};
use futures::stream::{self, BoxStream};
use futures::{StreamExt as _, TryFutureExt as _, TryStreamExt as _};
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, GetResultPayload, ListResult, MultipartUpload, ObjectMeta,
    ObjectStore, PutMode, PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use perper_core::identity::{
    Digest, LogicalPartitionId, LogicalStreamSpec, ParamMap, ParamValue, PhysicalPartitionId,
    PublishConfig,
};
use perper_core::interval::{Bound, ClosedRange, Interval};
use perper_delta::catalog::{CatalogStatus, DatasetDefinition};
use perper_delta::clock::{Clock, ManualClock, SystemClock};
use perper_delta::codec::DurableKey;
use perper_delta::config::{Backend, StorageConfig};
use perper_delta::error::Result;
use perper_delta::lease::WriterLease;
use perper_delta::publisher::{PartOutcome, Publisher, PublisherConfig};
use perper_delta::reader::{History, ScanRequest};
use perper_delta::schema::DatasetSchema;
use perper_delta::service::Attempt;
use perper_delta::storage::Storage;
use perper_delta::table::Requirement;
use perper_delta::writer::{Assignment, HistoryWriter, Proof, Submission, WriterOptions};
use tokio::sync::Notify;

pub const MIB: u64 = 1024 * 1024;

/// What a [`TestStore`] does with the next matching upload.
pub enum Fault {
    /// Fails without storing anything.
    Refuse,
    /// Stores the object and loses the answer.
    LoseAnswer,
    /// Tells the test, then waits for permission to go on.
    Pause {
        reached: Arc<Notify>,
        go_on: Arc<Notify>,
    },
    /// Like a pause, but the request is on its way already. It arrives even if
    /// the sender has given up.
    Delay {
        reached: Arc<Notify>,
        go_on: Arc<Notify>,
        arrived: Arc<Notify>,
    },
    /// The answer waits for permission. Without `is_stored` it is an error and
    /// nothing was stored.
    HoldAnswer {
        reached: Arc<Notify>,
        go_on: Arc<Notify>,
        is_stored: bool,
    },
}

#[derive(Default)]
pub struct Script {
    /// Uploads whose path contains the text, one entry per occurrence. A `*`
    /// in the text stands for anything.
    pub faults: Vec<(String, Fault)>,
    /// The same for downloads, which can only be refused or paused.
    pub read_faults: Vec<(String, Fault)>,
    /// Every request as `METHOD path`.
    pub requests: Vec<String>,
    /// Every object that was to be created only if it is missing, and whether
    /// this request has created it. Requests with another error are left out.
    pub creations: Vec<(String, bool)>,
    /// Deletions whose path contains the text get no answer and do nothing.
    pub unanswered_deletions: Option<String>,
    /// The next deletion whose path contains the text tells the test, then
    /// waits for permission to go on.
    pub paused_deletion: Option<(String, Arc<Notify>, Arc<Notify>)>,
    /// Listings whose prefix contains the text, one entry per occurrence. They
    /// tell the test, then wait for permission before they look.
    pub paused_listings: Vec<(String, Arc<Notify>, Arc<Notify>)>,
    /// How many listings were read to their end.
    pub finished_listings: usize,
    /// How far the clock of the store is ahead of the one of this machine.
    pub store_ahead: TimeDelta,
    /// Lists the objects like S3, in the order of their names. A disk has no
    /// order. The name `X.twin` stands for the key `X/`, which no disk can have
    /// beside `X`: it is listed as `X`.
    pub lists_like_s3: bool,
    /// What the store claims to be the length of every object it returns.
    pub claimed_size: Option<u64>,
    /// How many bytes of content were taken from the store. Only counted when
    /// the test has set it.
    pub served_bytes: Option<u64>,
    /// The next local object that is returned is cut to this length as soon as
    /// it is open.
    pub cut_after_open: Option<u64>,
    /// The next local object whose content is asked for is first extended to
    /// this length.
    pub extend_before_open: Option<u64>,
}

pub struct TestStore {
    inner: Arc<dyn ObjectStore>,
    pub script: Arc<Mutex<Script>>,
}

impl TestStore {
    fn record(&self, method: &str, path: impl fmt::Display) {
        let mut script = self.script.lock().unwrap();
        script.requests.push(format!("{method} {path}"));
    }

    /// Dates objects by the clock of the store.
    fn dated(
        &self,
        listed: BoxStream<'static, object_store::Result<ObjectMeta>>,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        let ahead = self.script.lock().unwrap().store_ahead;
        listed
            .map_ok(move |mut object| {
                object.last_modified += ahead;
                object
            })
            .boxed()
    }
}

impl fmt::Debug for TestStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TestStore({})", self.inner)
    }
}

impl fmt::Display for TestStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

fn matches(path: &str, text: &str) -> bool {
    let mut parts = text.split('*');
    let rest = parts.try_fold(path, |rest, part| Some(rest.split_once(part)?.1));
    rest.is_some()
}

fn broken(what: &str) -> object_store::Error {
    object_store::Error::Generic {
        store: "TestStore",
        source: what.to_owned().into(),
    }
}

fn set_length(path: &std::path::Path, length: u64) {
    let file = std::fs::OpenOptions::new().write(true).open(path);
    file.unwrap().set_len(length).unwrap();
}

#[async_trait]
impl ObjectStore for TestStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        self.record("PUT", location);
        let fault = {
            let faults = &mut self.script.lock().unwrap().faults;
            let index = faults
                .iter()
                .position(|(text, _)| matches(location.as_ref(), text));
            index.map(|index| faults.remove(index).1)
        };
        match fault {
            Some(Fault::Refuse) => return Err(broken("the request was refused")),
            Some(Fault::LoseAnswer) => {
                self.inner.put_opts(location, payload, opts).await?;
                return Err(broken("the answer was lost"));
            }
            Some(Fault::Pause { reached, go_on }) => {
                reached.notify_one();
                go_on.notified().await;
            }
            Some(Fault::Delay {
                reached,
                go_on,
                arrived,
            }) => {
                let (inner, location) = (Arc::clone(&self.inner), location.clone());
                let sent = tokio::spawn(async move {
                    reached.notify_one();
                    go_on.notified().await;
                    let result = inner.put_opts(&location, payload, opts).await;
                    arrived.notify_one();
                    result
                });
                return sent.await.unwrap();
            }
            Some(Fault::HoldAnswer {
                reached,
                go_on,
                is_stored,
            }) => {
                let answer = if is_stored {
                    self.inner.put_opts(location, payload, opts).await
                } else {
                    Err(broken("the request was refused"))
                };
                reached.notify_one();
                go_on.notified().await;
                return answer;
            }
            None => {}
        }
        let is_creation = opts.mode == PutMode::Create;
        let result = self.inner.put_opts(location, payload, opts).await;
        let created = match &result {
            Ok(_) => Some(true),
            Err(object_store::Error::AlreadyExists { .. }) => Some(false),
            Err(_) => None,
        };
        if let Some(created) = created.filter(|_| is_creation) {
            let mut script = self.script.lock().unwrap();
            script.creations.push((location.to_string(), created));
        }
        result
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        self.record("MULTIPART", location);
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        self.record(if options.head { "HEAD" } else { "GET" }, location);
        let is_head = options.head;
        let fault = {
            let faults = &mut self.script.lock().unwrap().read_faults;
            let mut texts = faults.iter().map(|(text, _)| text);
            let index = texts.position(|text| !is_head && matches(location.as_ref(), text));
            index.map(|index| faults.remove(index).1)
        };
        match fault {
            Some(Fault::Pause { reached, go_on }) => {
                reached.notify_one();
                go_on.notified().await;
            }
            Some(_) => return Err(broken("the download was refused")),
            None => {}
        }
        if !is_head && let Some(length) = self.script.lock().unwrap().extend_before_open.take() {
            set_length(std::path::Path::new(&format!("/{location}")), length);
        }
        let mut found = self.inner.get_opts(location, options).await?;
        if !is_head
            && let GetResultPayload::File(_, path) = &found.payload
            && let Some(length) = self.script.lock().unwrap().cut_after_open.take()
        {
            set_length(path, length);
        }
        let is_counted = {
            let script = self.script.lock().unwrap();
            found.meta.last_modified += script.store_ahead;
            found.meta.size = script.claimed_size.unwrap_or(found.meta.size);
            script.served_bytes.is_some()
        };
        if !is_counted {
            return Ok(found);
        }
        let (meta, range) = (found.meta.clone(), found.range.clone());
        let attributes = found.attributes.clone();
        let script = Arc::clone(&self.script);
        let content = found.into_stream().inspect_ok(move |bytes| {
            if let Some(served) = &mut script.lock().unwrap().served_bytes {
                *served += bytes.len() as u64;
            }
        });
        Ok(GetResult {
            payload: GetResultPayload::Stream(content.boxed()),
            meta,
            range,
            attributes,
        })
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        let script = Arc::clone(&self.script);
        let recorded = locations.and_then(move |path| {
            let (is_unanswered, pause) = {
                let mut script = script.lock().unwrap();
                script.requests.push(format!("DELETE {path}"));
                let concerns = |text: &String| path.as_ref().contains(text);
                let is_unanswered = script.unanswered_deletions.as_ref().is_some_and(concerns);
                let paused = &mut script.paused_deletion;
                (is_unanswered, paused.take_if(|(text, ..)| concerns(text)))
            };
            async move {
                if let Some((_, reached, go_on)) = pause {
                    reached.notify_one();
                    go_on.notified().await;
                }
                if is_unanswered {
                    std::future::pending::<()>().await;
                }
                Ok(path)
            }
        });
        self.inner.delete_stream(recorded.boxed())
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        let folder = prefix.map_or("", AsRef::as_ref);
        self.record("LIST", folder);
        let (pause, lists_like_s3) = {
            let script = &mut self.script.lock().unwrap();
            let pauses = &mut script.paused_listings;
            let index = pauses.iter().position(|(text, ..)| folder.contains(text));
            (
                index.map(|index| pauses.remove(index)),
                script.lists_like_s3,
            )
        };
        let listed = if let Some((_, reached, go_on)) = pause {
            let (inner, prefix) = (Arc::clone(&self.inner), prefix.cloned());
            let listed = stream::once(async move {
                reached.notify_one();
                go_on.notified().await;
                inner.list(prefix.as_ref())
            });
            self.dated(listed.flatten().boxed())
        } else {
            self.dated(self.inner.list(prefix))
        };
        let script = Arc::clone(&self.script);
        let end = stream::once(async move { script.lock().unwrap().finished_listings += 1 });
        let listed = listed
            .chain(end.filter_map(|()| std::future::ready(None)))
            .boxed();
        if !lists_like_s3 {
            return listed;
        }
        let sorted = async move {
            let mut objects: Vec<ObjectMeta> = listed.try_collect().await?;
            objects.sort_by(|one, other| one.location.cmp(&other.location));
            for object in &mut objects {
                if let Some(name) = object.location.as_ref().strip_suffix(".twin") {
                    object.location = Path::from(name);
                }
            }
            Ok(stream::iter(objects.into_iter().map(Ok)))
        };
        sorted.try_flatten_stream().boxed()
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.record("LIST", prefix.map_or("", AsRef::as_ref));
        self.dated(self.inner.list_with_offset(prefix, offset))
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.record("LIST", prefix.map_or("", AsRef::as_ref));
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// A storage root in a temporary directory with a clock that the test moves.
pub struct World {
    pub directory: tempfile::TempDir,
    pub clock: Arc<ManualClock>,
    pub storage: Storage,
    pub script: Arc<Mutex<Script>>,
}

impl World {
    pub fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let clock = Arc::new(ManualClock::new(SystemClock::default().wall_millis()));
        std::fs::create_dir(directory.path().join("store")).unwrap();
        let (storage, script) = open(&config(directory.path(), "team", "cache"), &clock);
        Self {
            directory,
            clock,
            storage,
            script,
        }
    }

    pub fn config(&self, scope: &str, cache: &str) -> StorageConfig {
        config(self.directory.path(), scope, cache)
    }

    /// The same root as another process sees it: nothing in memory is shared.
    pub fn reopen(&self, scope: &str, cache: &str) -> Storage {
        open(&self.config(scope, cache), &self.clock).0
    }

    /// Another process with leases of a short life, and its requests.
    pub fn reopen_with_ttl(&self, cache: &str, ttl: Duration) -> (Storage, Arc<Mutex<Script>>) {
        let config = StorageConfig {
            lease_ttl: ttl,
            ..self.config("team", cache)
        };
        open(&config, &self.clock)
    }

    pub fn fault(&self, path: &str, fault: Fault) {
        self.script
            .lock()
            .unwrap()
            .faults
            .push((path.to_owned(), fault));
    }

    pub fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut self.script.lock().unwrap().requests)
    }

    pub fn advance_secs(&self, secs: u64) {
        for _ in 0..secs / 1_000_000 {
            self.clock.advance_millis(1_000_000_000);
        }
        self.clock
            .advance_millis(u32::try_from(secs % 1_000_000).unwrap() * 1000);
    }

    pub async fn publisher(&self, definition: &DatasetDefinition) -> Publisher<i64> {
        acquire(&self.storage, definition).await
    }

    /// All files below the storage root, relative to it. Leases come and go
    /// in the background and are left out.
    pub async fn objects(&self) -> Vec<String> {
        let base = self.storage.layout().tables();
        let root: Path = base.parts().take(base.parts().count() - 1).collect();
        let mut paths: Vec<String> = self
            .storage
            .object_store()
            .list(Some(&root))
            .map_ok(|object| {
                let inside: Path = object.location.prefix_match(&root).unwrap().collect();
                inside.to_string()
            })
            .try_collect()
            .await
            .unwrap();
        paths.retain(|path| !path.starts_with("leases/"));
        paths.sort();
        paths
    }
}

pub fn config(directory: &std::path::Path, scope: &str, cache: &str) -> StorageConfig {
    StorageConfig {
        backend: Backend::Local {
            directory: directory.join("store"),
        },
        root_prefix: "history".into(),
        access_scope: scope.into(),
        cache_dir: directory.join(cache),
        cache_max_bytes: None,
        lease_ttl: perper_delta::config::DEFAULT_LEASE_TTL,
    }
}

fn open(config: &StorageConfig, clock: &Arc<ManualClock>) -> (Storage, Arc<Mutex<Script>>) {
    open_recorded(config, Arc::clone(clock) as _)
}

/// Opens a storage and notes its requests.
pub fn open_recorded(
    config: &StorageConfig,
    clock: Arc<dyn Clock>,
) -> (Storage, Arc<Mutex<Script>>) {
    let script = Arc::new(Mutex::new(Script::default()));
    let shared = Arc::clone(&script);
    let storage = Storage::open_wrapped(config, clock, |inner| {
        Arc::new(TestStore {
            inner,
            script: shared,
        })
    })
    .unwrap();
    (storage, script)
}

/// Columns `ts` (key) and `x`.
pub fn simple_schema() -> DatasetSchema {
    DatasetSchema::new::<i64>(
        Arc::new(Schema::new(vec![
            Field::new("ts", DataType::Int64, false),
            Field::new("x", DataType::Float64, true),
        ])),
        "ts",
    )
    .unwrap()
}

pub fn definition(device: &str) -> DatasetDefinition {
    versioned("measurements", device, "1")
}

pub fn versioned(name: &str, device: &str, code_version: &str) -> DatasetDefinition {
    let spec = LogicalStreamSpec {
        namespace: "lab".into(),
        name: name.into(),
        code_version: code_version.into(),
        schema_version: "1".into(),
        params: ParamMap::from([("device".into(), ParamValue::String(device.into()))]),
        affecting_settings: ParamMap::new(),
        inputs: Default::default(),
    };
    DatasetDefinition::new(spec, simple_schema())
}

/// Drives an operation together with what the test does in the middle of it. An
/// operation that is over before that fails the test, which would otherwise wait
/// for it forever.
pub async fn during<T: std::fmt::Debug, U>(
    operation: impl Future<Output = T>,
    meanwhile: impl Future<Output = U>,
) -> (T, U) {
    let (operation, meanwhile) = (std::pin::pin!(operation), std::pin::pin!(meanwhile));
    match select(meanwhile, operation).await {
        Either::Left((done, operation)) => (operation.await, done),
        Either::Right((ended, _)) => panic!("the operation ended too early: {ended:?}"),
    }
}

pub async fn acquire(storage: &Storage, definition: &DatasetDefinition) -> Publisher<i64> {
    let config = PublisherConfig::new("coordinator");
    take_over(storage, definition, config).await.unwrap()
}

/// Takes a table over as a new writer.
pub async fn take_over<K: DurableKey>(
    storage: &Storage,
    definition: &DatasetDefinition,
    config: PublisherConfig,
) -> Result<Publisher<K>> {
    let writer = WriterLease::start(storage, &definition.stream()).await?;
    Publisher::acquire(storage, writer, definition.clone(), config).await
}

pub fn rows(values: impl IntoIterator<Item = (i64, f64)>) -> RecordBatch {
    let (keys, values): (Vec<_>, Vec<_>) = values.into_iter().unzip();
    RecordBatch::try_new(
        Arc::clone(simple_schema().arrow()),
        vec![
            Arc::new(Int64Array::from(keys)),
            Arc::new(Float64Array::from(values)),
        ],
    )
    .unwrap()
}

/// One row per key, with a value that follows from the key.
pub fn keyed(keys: std::ops::RangeInclusive<i64>) -> RecordBatch {
    rows(keys.map(|key| (key, key as f64 / 2.0)))
}

pub fn partition(name: &str) -> LogicalPartitionId {
    LogicalPartitionId(name.into())
}

pub fn physical(name: &str) -> PhysicalPartitionId {
    PhysicalPartitionId(name.into())
}

pub fn attempt(publisher: &Publisher<i64>, attempt: u64) -> Attempt {
    publisher.attempt(attempt)
}

pub fn assignment(name: &str, start: i64, end: Option<i64>) -> Assignment<i64> {
    Assignment {
        partition: partition(name),
        start: Bound::Included(start),
        end: end.map(Bound::Included),
        scope: Digest::from_bytes([7; 32]),
        inputs: Default::default(),
    }
}

pub fn through(key: i64) -> Proof<i64> {
    Proof::through(Bound::Included(key))
}

pub fn options(target: u64, flush_seconds: f64) -> WriterOptions {
    WriterOptions {
        publish: PublishConfig::from_seconds(target, flush_seconds).unwrap(),
        ..WriterOptions::default()
    }
}

pub fn writer(
    storage: &Storage,
    definition: &DatasetDefinition,
    attempt: Attempt,
    options: WriterOptions,
) -> HistoryWriter<i64> {
    let schema = definition.schema.clone();
    HistoryWriter::new(storage, definition.stream(), schema, attempt, options)
}

/// A complete submission for one interval of one partition.
pub async fn submit(
    storage: &Storage,
    definition: &DatasetDefinition,
    attempt: Attempt,
    name: &str,
    interval: (i64, i64),
    batch: &RecordBatch,
) -> Submission<i64> {
    let mut writer = writer(storage, definition, attempt, WriterOptions::default());
    writer
        .assign(assignment(name, interval.0, Some(interval.1)))
        .unwrap();
    writer.push(&partition(name), None, batch).unwrap();
    let mut finished = writer.finish().await.unwrap();
    assert_eq!((finished.submissions.len(), finished.unproven_rows), (1, 0));
    finished.submissions.remove(0)
}

/// Publishes one submission and returns the outcome of its only part.
pub async fn publish_one(
    publisher: &mut Publisher<i64>,
    submission: Submission<i64>,
) -> PartOutcome<i64> {
    let mut report = publisher.publish(vec![submission]).await.unwrap();
    assert_eq!(publisher.catalog().settled().await, CatalogStatus::InPlace);
    let mut outcomes = report.submissions.remove(0).unwrap();
    assert_eq!((report.submissions.len(), outcomes.len()), (0, 1));
    outcomes.remove(0)
}

pub fn range(start: i64, end: i64) -> ClosedRange<i64> {
    ClosedRange::new(start, end)
}

pub fn interval(start: i64, end: i64) -> Interval<i64> {
    Interval::closed(start, end).unwrap()
}

/// The rows of one partition as the declared columns.
pub async fn read(
    storage: &Storage,
    definition: &DatasetDefinition,
    name: &str,
    keys: (i64, i64),
    version: Option<u64>,
) -> RecordBatch {
    let request = ScanRequest::new(range(keys.0, keys.1), Requirement::partitions([name]));
    let history = History::<i64>::new(storage, definition.stream());
    let scan = history.scan(request, version).await.unwrap();
    scan.collect().await.unwrap()
}

pub fn keys_of(batch: &RecordBatch) -> Vec<i64> {
    let keys = batch.column(0).as_primitive::<Int64Type>();
    assert_eq!(keys.null_count(), 0);
    keys.values().to_vec()
}
