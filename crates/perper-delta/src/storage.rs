//! An opened storage root, shared by writers, readers and maintenance.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Read as _, Seek as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use deltalake::logstore::{LogStore, StorageConfig as DeltaStorageConfig, default_logstore};
use futures::TryStreamExt as _;
use futures::stream::FuturesUnordered;
use object_store::path::Path;
use object_store::prefix::PrefixStore;
use object_store::{
    MultipartUpload, ObjectStore, ObjectStoreExt as _, PutMode, PutOptions, PutResult,
};
use perper_core::identity::{Digest, LogicalStreamId};
use sha2::{Digest as _, Sha256};
use tokio::sync::OnceCell;
use tokio::task::JoinHandle;
use url::Url;
use uuid::Uuid;

use crate::cache::{CacheKey, FileCache, Unrecorded};
use crate::clock::{Clock, SystemClock};
use crate::config::{Layout, OpenedBackend, StorageConfig};
use crate::disk::Disk;
use crate::error::{Error, Result};
use crate::lease::MIN_LEASE_TTL;
use crate::loaded::LoadedVersions;

/// Files above this size are uploaded in parts of this size.
const UPLOAD_PART_BYTES: usize = 16 * 1024 * 1024;

/// How many parts of one file are under way at the same time. Together with
/// the size of a part it bounds the memory of an upload.
const UPLOAD_CONCURRENCY: usize = 4;

/// How many verified objects are remembered, and how many downloads for
/// readers. Forgetting one costs a download.
const MAX_RECEIPTS: usize = 65_536;

/// One storage root with its access scope and local cache. Cheap to clone.
#[derive(Clone, Debug)]
pub struct Storage(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    store: Arc<dyn ObjectStore>,
    /// The URL of the empty path of `store`.
    root_url: Url,
    /// The root with everything that tells two stores apart.
    store_root: String,
    access_scope: String,
    layout: Layout,
    cache: FileCache,
    clock: Arc<dyn Clock>,
    creates_atomically: OnceCell<()>,
    lease_ttl: Duration,
    /// Leases that are being given back in the background.
    releases: Mutex<Vec<JoinHandle<()>>>,
    receipts: Mutex<Receipts<String>>,
    /// Absent for stores that confirm only what is durable.
    disk: Option<Disk>,
    /// Absent unless the owner of the process shares one.
    loaded: Option<LoadedVersions>,
}

/// What this process knows about immutable objects, by name. The oldest entries
/// are dropped first.
///
/// For a verified object it is the entity tag: the content of the object is
/// right as long as the store reports the same one.
#[derive(Debug)]
pub(crate) struct Receipts<V> {
    known: HashMap<String, V>,
    order: VecDeque<String>,
}

impl<V> Default for Receipts<V> {
    fn default() -> Self {
        Self {
            known: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl<V> Receipts<V> {
    pub(crate) fn get(&self, name: &str) -> Option<&V> {
        self.known.get(name)
    }

    pub(crate) fn remove(&mut self, name: &str) {
        if self.known.remove(name).is_some() {
            self.order.retain(|known| known != name);
        }
    }

    pub(crate) fn add(&mut self, name: String, value: V) {
        if self.known.insert(name.clone(), value).is_none() {
            self.order.push_back(name);
        }
        while self.order.len() > MAX_RECEIPTS {
            if let Some(oldest) = self.order.pop_front() {
                self.known.remove(&oldest);
            }
        }
    }
}

/// The guarded values stay consistent even when a holder panicked.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Storage {
    /// Opens the configured storage. Nothing is read or written yet.
    pub fn open(config: &StorageConfig) -> Result<Self> {
        Self::open_with_clock(config, Arc::new(SystemClock::default()))
    }

    /// Like [`Storage::open`], with another time source.
    pub fn open_with_clock(config: &StorageConfig, clock: Arc<dyn Clock>) -> Result<Self> {
        if config.lease_ttl < MIN_LEASE_TTL {
            return Err(Error::InvalidConfig(format!(
                "lease_ttl is {:?}, at least {MIN_LEASE_TTL:?} are needed",
                config.lease_ttl
            )));
        }
        let backend = config.open_backend()?;
        let store_root = backend.store_root();
        let OpenedBackend {
            store,
            root_url,
            base,
            directory,
            ..
        } = backend;
        Ok(Self(Arc::new(Inner {
            store,
            store_root,
            root_url,
            access_scope: config.access_scope.clone(),
            layout: Layout::new(base),
            cache: FileCache::open(&config.cache_dir, config.cache_max_bytes)?,
            clock,
            creates_atomically: OnceCell::new(),
            lease_ttl: config.lease_ttl,
            releases: Mutex::default(),
            receipts: Mutex::default(),
            disk: directory.map(Disk::new),
            loaded: None,
        })))
    }

    /// The same storage, whose readers keep the versions they load in `loaded`
    /// and take them from there. Only a storage that nobody shares yet.
    pub fn remembering(self, loaded: LoadedVersions) -> Result<Self> {
        let inner = Arc::into_inner(self.0)
            .ok_or_else(|| Error::InvalidConfig("the storage is already shared".into()))?;
        Ok(Self(Arc::new(Inner {
            loaded: Some(loaded),
            ..inner
        })))
    }

    pub(crate) fn loaded(&self) -> Option<&LoadedVersions> {
        self.0.loaded.as_ref()
    }

    /// The root with everything that tells two stores apart.
    pub(crate) fn store_root(&self) -> &str {
        &self.0.store_root
    }

    /// Opens a storage over an existing client of the same backend, for
    /// example one with request metrics. `wrap` receives the configured store.
    pub fn open_wrapped(
        config: &StorageConfig,
        clock: Arc<dyn Clock>,
        wrap: impl FnOnce(Arc<dyn ObjectStore>) -> Arc<dyn ObjectStore>,
    ) -> Result<Self> {
        let storage = Self::open_with_clock(config, clock)?;
        let inner = Arc::into_inner(storage.0)
            .ok_or_else(|| Error::InvalidConfig("the storage is already shared".into()))?;
        Ok(Self(Arc::new(Inner {
            store: wrap(inner.store),
            ..inner
        })))
    }

    /// Whether both are handles of one opened storage.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// The object store that holds all areas.
    pub fn object_store(&self) -> &Arc<dyn ObjectStore> {
        &self.0.store
    }

    /// Where the tables, descriptors and artifacts are.
    pub fn layout(&self) -> &Layout {
        &self.0.layout
    }

    /// The access scope the storage was opened under.
    pub fn access_scope(&self) -> &str {
        &self.0.access_scope
    }

    /// The local cache.
    pub fn cache(&self) -> &FileCache {
        &self.0.cache
    }

    pub(crate) fn clock(&self) -> &Arc<dyn Clock> {
        &self.0.clock
    }

    pub(crate) fn lease_ttl(&self) -> Duration {
        self.0.lease_ttl
    }

    /// Remembers a background task that gives back a lease.
    pub(crate) fn track_release(&self, task: JoinHandle<()>) {
        let mut releases = lock(&self.0.releases);
        releases.retain(|task| !task.is_finished());
        releases.push(task);
    }

    /// Waits until the leases of all snapshots and pins that were dropped so
    /// far are given back.
    ///
    /// They are given back in the background. A process that ends right after
    /// it stopped reading should wait here, otherwise its leases keep files
    /// from being cleaned up until they expire.
    pub async fn settle_releases(&self) -> Result<()> {
        let releases = std::mem::take(&mut *lock(&self.0.releases));
        for task in releases {
            task.await?;
        }
        Ok(())
    }

    /// Whether both lead to the same objects, whoever opened them and however.
    pub(crate) fn is_same_store(&self, other: &Self) -> bool {
        self.0.store_root == other.0.store_root
    }

    /// Remembers that the content of an object was verified while the store
    /// reported this entity tag. Without a tag nothing can be remembered.
    pub(crate) fn add_receipt(&self, name: impl AsRef<str>, e_tag: Option<&str>) {
        if let Some(e_tag) = e_tag {
            lock(&self.0.receipts).add(name.as_ref().to_owned(), e_tag.to_owned());
        }
    }

    /// Whether the content was verified and did not change since.
    pub(crate) fn has_receipt(&self, name: impl AsRef<str>, e_tag: Option<&str>) -> bool {
        let receipts = lock(&self.0.receipts);
        e_tag.is_some() && receipts.get(name.as_ref()).map(String::as_str) == e_tag
    }

    /// Returns when the objects survive a loss of power. Only a local disk has
    /// to do something for that.
    pub(crate) async fn persist(&self, paths: impl IntoIterator<Item = Path>) -> Result<()> {
        let Some(disk) = &self.0.disk else {
            return Ok(());
        };
        let files = paths
            .into_iter()
            .map(|path| self.local_path(&path))
            .collect::<Result<Vec<_>>>()?;
        disk.persist(files).await
    }

    fn local_path(&self, path: &Path) -> Result<PathBuf> {
        self.url(path)
            .to_file_path()
            .map_err(|()| Error::InvalidConfig(format!("{path} is not a local file")))
    }

    /// The directory with the log of a table on a local disk, where every new
    /// version is one more file. `None` for a store of objects.
    pub fn local_log(&self, stream: &LogicalStreamId) -> Result<Option<PathBuf>> {
        self.0
            .disk
            .as_ref()
            .map(|_| self.local_path(&self.table_object(stream, "_delta_log")))
            .transpose()
    }

    /// The full address of an object.
    pub(crate) fn uri(&self, path: &Path) -> String {
        self.url(path).to_string()
    }

    fn url(&self, path: &Path) -> Url {
        let mut url = self.0.root_url.clone();
        // Both schemes in use are hierarchical, so segments always exist.
        if let Ok(mut segments) = url.path_segments_mut() {
            segments
                .pop_if_empty()
                .extend(path.parts().map(|part| part.as_ref().to_owned()));
        }
        url
    }

    /// The Delta log store of one table.
    pub(crate) fn log_store(&self, stream: &LogicalStreamId) -> Arc<dyn LogStore> {
        let table = self.0.layout.table(stream);
        let mut url = self.url(&table);
        if let Ok(mut segments) = url.path_segments_mut() {
            segments.push("");
        }
        default_logstore(
            Arc::new(PrefixStore::new(Arc::clone(&self.0.store), table)),
            Arc::clone(&self.0.store),
            &url,
            &DeltaStorageConfig::default(),
        )
    }

    /// The path of an object of a table, given relative to the table.
    pub(crate) fn table_object(&self, stream: &LogicalStreamId, relative: &str) -> Path {
        let table = self.0.layout.table(stream);
        let relative = Path::from(relative);
        table.parts().chain(relative.parts()).collect()
    }

    /// A local copy of a Parquet file. Without a recorded SHA-256 the caller
    /// decides: uploads being checked and files being rewritten require a fresh
    /// download, a reader can use what was downloaded for a reader before.
    pub(crate) async fn fetch_parquet(
        &self,
        owner: &str,
        path: &Path,
        size: u64,
        sha256: Option<Digest>,
        unrecorded: Unrecorded,
    ) -> Result<File> {
        let key = self.cache_key(owner, path.as_ref());
        self.0
            .cache
            .get_parquet(key, self.0.store.as_ref(), path, size, sha256, unrecorded)
            .await
    }

    /// Drops the local copy of an object that turned out to be wrong.
    pub(crate) fn forget_copy(&self, owner: &str, path: &Path) -> Result<()> {
        self.0.cache.forget(self.cache_key(owner, path.as_ref()))
    }

    fn cache_key<'a>(&'a self, owner: &'a str, object_id: &'a str) -> CacheKey<'a> {
        CacheKey {
            store_root: &self.0.store_root,
            access_scope: &self.0.access_scope,
            table_id: owner,
            object_id,
        }
    }

    /// An object whose content is identified by more than its path.
    pub(crate) async fn fetch_as(
        &self,
        owner: &str,
        object_id: &str,
        path: &Path,
        size: u64,
    ) -> Result<File> {
        let key = self.cache_key(owner, object_id);
        self.0
            .cache
            .get(key, self.0.store.as_ref(), path, size)
            .await
    }

    /// Uploads a finished local file under a name nobody else uses, and keeps
    /// a receipt for it.
    ///
    /// The file is read in parts, never as a whole. When its bytes are not the
    /// ones that were hashed while it was written, no object appears.
    pub(crate) async fn upload(&self, path: &Path, file: File, sha256: &Digest) -> Result<()> {
        let stored = self
            .upload_in_parts(path, file, sha256, UPLOAD_PART_BYTES)
            .await?;
        self.add_receipt(path, stored.e_tag.as_deref());
        Ok(())
    }

    async fn upload_in_parts(
        &self,
        path: &Path,
        file: File,
        sha256: &Digest,
        part_bytes: usize,
    ) -> Result<PutResult> {
        let mut parts = Parts::open(path, file, part_bytes)?;
        let first = parts.next().await?;
        if first.len() < part_bytes {
            parts.verify(sha256)?;
            return Ok(self.0.store.put(path, first.into()).await?);
        }
        let mut upload = self.0.store.put_multipart(path).await?;
        match send_parts(upload.as_mut(), first, &mut parts, sha256).await {
            Ok(stored) => Ok(stored),
            Err(error) => {
                // The first failure is the one to report. Parts that cannot
                // be aborted either are removed by the bucket lifecycle.
                let _ = upload.abort().await;
                Err(error)
            }
        }
    }

    /// Proves once that the store creates an object at most once.
    ///
    /// A store that ignores the condition would let a stale coordinator
    /// overwrite a log entry, so nothing is written to tables before this.
    pub(crate) async fn ensure_atomic_create(&self) -> Result<()> {
        self.0
            .creates_atomically
            .get_or_try_init(|| async {
                let path = self.0.layout.probe(&Uuid::new_v4().to_string());
                let store = &self.0.store;
                let create = || {
                    let options = PutOptions::from(PutMode::Create);
                    store.put_opts(&path, Bytes::from_static(b"probe").into(), options)
                };
                match create().await {
                    Ok(_) => {}
                    Err(
                        error @ (object_store::Error::NotImplemented { .. }
                        | object_store::Error::NotSupported { .. }),
                    ) => return Err(Error::NoConditionalPut(error.to_string())),
                    Err(error) => return Err(error.into()),
                }
                let second = create().await;
                store.delete(&path).await?;
                check_refused(second)
            })
            .await
            .copied()
    }

    /// Like [`Storage::ensure_atomic_create`] for credentials that may only
    /// write leases: with an object of the caller, which exists and has this
    /// content. It stays as it is, whatever the store does.
    pub(crate) async fn ensure_atomic_create_at(&self, path: &Path, content: Bytes) -> Result<()> {
        self.0
            .creates_atomically
            .get_or_try_init(|| async {
                let options = PutOptions::from(PutMode::Create);
                check_refused(self.0.store.put_opts(path, content.into(), options).await)
            })
            .await
            .copied()
    }
}

/// Judges the attempt to create an object that exists.
fn check_refused(second: object_store::Result<PutResult>) -> Result<()> {
    match second {
        Err(object_store::Error::AlreadyExists { .. }) => Ok(()),
        Err(
            error @ (object_store::Error::NotImplemented { .. }
            | object_store::Error::NotSupported { .. }),
        ) => Err(Error::NoConditionalPut(error.to_string())),
        Err(error) => Err(error.into()),
        Ok(_) => Err(Error::NoConditionalPut(
            "an existing object was overwritten by a conditional create".into(),
        )),
    }
}

/// A local file that is read in parts and hashed on the way.
struct Parts<'a> {
    path: &'a Path,
    /// Absent only while a part is being read.
    state: Option<(File, Sha256)>,
    part_bytes: usize,
}

impl<'a> Parts<'a> {
    fn open(path: &'a Path, mut file: File, part_bytes: usize) -> Result<Self> {
        file.rewind().map_err(Error::local(path.as_ref()))?;
        Ok(Self {
            path,
            state: Some((file, Sha256::new())),
            part_bytes,
        })
    }

    /// The next part. Shorter than the others, or empty, at the end.
    async fn next(&mut self) -> Result<Bytes> {
        let Some((file, mut hasher)) = self.state.take() else {
            return Err(Error::corrupt(self.path, "an earlier part was not read"));
        };
        let part_bytes = self.part_bytes;
        let (state, bytes) = tokio::task::spawn_blocking(move || {
            let mut bytes = Vec::with_capacity(part_bytes);
            (&file).take(part_bytes as u64).read_to_end(&mut bytes)?;
            hasher.update(&bytes);
            std::io::Result::Ok(((file, hasher), Bytes::from(bytes)))
        })
        .await?
        .map_err(Error::local(self.path.as_ref()))?;
        self.state = Some(state);
        Ok(bytes)
    }

    /// Compares everything read so far with the recorded content.
    fn verify(&mut self, expected: &Digest) -> Result<()> {
        let hasher = self.state.take().map(|(_, hasher)| hasher);
        let found = hasher.map(|hasher| Digest::from_bytes(hasher.finalize().into()));
        if found.as_ref() != Some(expected) {
            return Err(Error::corrupt(
                self.path,
                "the local file changed between writing and uploading",
            ));
        }
        Ok(())
    }
}

/// Sends all parts and completes the upload when the content is right.
async fn send_parts(
    upload: &mut dyn MultipartUpload,
    first: Bytes,
    parts: &mut Parts<'_>,
    sha256: &Digest,
) -> Result<PutResult> {
    let mut sending = FuturesUnordered::new();
    let mut next = first;
    while !next.is_empty() {
        if sending.len() == UPLOAD_CONCURRENCY {
            sending.try_next().await?;
        }
        sending.push(upload.put_part(next.into()));
        next = parts.next().await?;
    }
    while sending.try_next().await?.is_some() {}
    parts.verify(sha256)?;
    Ok(upload.complete().await?)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;
    use crate::config::{Backend, DEFAULT_LEASE_TTL};

    #[tokio::test]
    async fn large_files_are_uploaded_in_parts_and_only_with_the_recorded_content() {
        let directory = tempfile::tempdir().unwrap();
        let storage = Storage::open(&StorageConfig {
            backend: Backend::Local {
                directory: directory.path().to_owned(),
            },
            root_prefix: "a b".into(),
            access_scope: "test".into(),
            cache_dir: directory.path().join("cache"),
            cache_max_bytes: None,
            lease_ttl: DEFAULT_LEASE_TTL,
        })
        .unwrap();
        let object = |name: &str| -> Path {
            let tables = storage.layout().tables();
            tables.parts().chain([name.into()]).collect()
        };
        let sha256 = |bytes: &[u8]| Digest::from_bytes(Sha256::digest(bytes).into());
        for size in [0, 6, 7, 8, 98, 100] {
            let bytes: Vec<u8> = (0..size).collect();
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(&bytes).unwrap();

            let path = object(&format!("x{size}"));
            let hash = sha256(&bytes);
            let copy = file.try_clone().unwrap();
            let put = storage.upload_in_parts(&path, copy, &hash, 7).await;
            let stored = storage.object_store().get(&path).await.unwrap();
            assert_eq!(stored.meta.e_tag, put.unwrap().e_tag);
            assert_eq!(stored.bytes().await.unwrap(), bytes);

            let path = object(&format!("y{size}"));
            let other = sha256(b"other");
            let put = storage.upload_in_parts(&path, file, &other, 7).await;
            assert!(matches!(put, Err(Error::Corrupt { .. })));
            let stored = storage.object_store().head(&path).await;
            assert!(matches!(stored, Err(object_store::Error::NotFound { .. })));
        }
    }

    #[test]
    fn the_oldest_receipts_are_forgotten_first() {
        let mut receipts = Receipts::<String>::default();
        for index in 0..=MAX_RECEIPTS {
            receipts.add(index.to_string(), "tag".into());
        }
        assert_eq!(receipts.known.len(), MAX_RECEIPTS);
        assert!(!receipts.known.contains_key("0"));
        let last = MAX_RECEIPTS.to_string();
        assert!(receipts.known.contains_key(&last));
        receipts.remove(&last);
        assert!(receipts.get(&last).is_none());
        assert_eq!(receipts.order.len(), receipts.known.len());
    }
}
