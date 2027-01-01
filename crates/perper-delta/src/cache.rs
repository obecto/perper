//! The local cache of immutable objects (spec §5.3).

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Seek as _, Write as _};
use std::path::{Path as LocalPath, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use bytes::Bytes;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt as _};
use perper_core::identity::Digest;
use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;

use crate::error::{Error, Result};
use crate::storage::{Receipts, lock};

/// How often the directory is made again because somebody deleted it before it
/// was used.
const CREATE_ATTEMPTS: usize = 1000;

/// The folder inside `cache_dir` that belongs to the cache. No name tells who
/// wrote a file, so the place does. Packages of Perper from before it delete
/// what is in `cache_dir` and fail at a folder, unless the name begins with a dot.
pub const COPIES_FOLDER: &str = ".perper-copies";

/// What identifies a cached object. All four parts take part, so copies are
/// never shared between stores, access scopes or tables.
#[derive(Clone, Copy, Debug)]
pub struct CacheKey<'a> {
    /// The address of the store root.
    pub store_root: &'a str,
    /// The access scope the object was read under.
    pub access_scope: &'a str,
    /// The Delta table id, or the area for objects outside tables.
    pub table_id: &'a str,
    /// The identity of the object. Its content must never change.
    pub object_id: &'a str,
}

impl CacheKey<'_> {
    fn file_name(&self) -> String {
        let mut hasher = Sha256::new();
        for part in [
            self.store_root,
            self.access_scope,
            self.table_id,
            self.object_id,
        ] {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

/// The SHA-256 of what this process downloaded for [`Unrecorded::ReuseOwn`], by
/// the name of the copy. All storages of the process share it, because every
/// dataset opens its own. It is never written down: a new process starts anew.
static DOWNLOADED: LazyLock<Mutex<Receipts<Digest>>> = LazyLock::new(Mutex::default);

/// A process looks at all copies again after it has added this part of the limit
/// of a folder. So every further process can take a folder over its limit by one
/// such part, and a look costs the same for each new copy, however many there are.
const PARTS_OF_LIMIT: u64 = 50;

/// What may still be added to a folder before the next look at all copies there.
#[derive(Debug, Default)]
struct Room {
    /// The limit of the last look. What is left says nothing about another one.
    limit: u64,
    left: u64,
}

/// The rooms of all folders, by their real paths. All storages of a process
/// share them, because every dataset opens its own.
#[derive(Debug)]
struct Rooms {
    /// The process that counts here, or 0 while none does.
    owner: AtomicU32,
    folders: Mutex<BTreeMap<PathBuf, Arc<Mutex<Room>>>>,
}

static ROOMS: Rooms = Rooms::new();

impl Rooms {
    const fn new() -> Self {
        Self {
            owner: AtomicU32::new(0),
            folders: Mutex::new(BTreeMap::new()),
        }
    }

    /// `None` in a process that was forked from the one that counts here. It
    /// must not wait for a lock: a thread that it does not have may hold it.
    fn of(&self, directory: &LocalPath) -> Option<Arc<Mutex<Room>>> {
        let process = std::process::id();
        let owner = &self.owner;
        let found = owner.compare_exchange(0, process, Ordering::Relaxed, Ordering::Relaxed);
        if found.is_err_and(|owner| owner != process) {
            return None;
        }
        let mut folders = lock(&self.folders);
        Some(Arc::clone(
            folders.entry(directory.to_path_buf()).or_default(),
        ))
    }
}

/// What to do with a Parquet file whose SHA-256 the table log does not record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unrecorded {
    /// Download it, whatever is in the cache. For everything that checks or
    /// rewrites files.
    Download,
    /// Accept a copy with the bytes that this process downloaded before for a
    /// reader. For reading published rows only.
    ReuseOwn,
}

/// A directory of complete copies of immutable objects.
///
/// A copy is written to a temporary file, synced and renamed, so a file under
/// its final name is always whole. The directory may be deleted at any time.
/// It is a folder of its own inside the configured one, where whatever else is
/// there is neither read, deleted nor counted towards the limit.
#[derive(Clone, Debug)]
pub struct FileCache {
    directory: PathBuf,
    max_bytes: Option<u64>,
}

impl FileCache {
    /// Opens or creates the cache inside `cache_dir`. An empty path is an error:
    /// it would be the working directory, not a cache that is turned off.
    pub fn open(cache_dir: impl Into<PathBuf>, max_bytes: Option<u64>) -> Result<Self> {
        let cache_dir = cache_dir.into();
        if cache_dir.as_os_str().is_empty() {
            return Err(Error::InvalidConfig(
                "cache_dir is empty: the cache needs a directory".into(),
            ));
        }
        let directory = cache_dir.join(COPIES_FOLDER);
        // Through a link the copies would be with the files of somebody else.
        if fs::symlink_metadata(&directory).is_ok_and(|found| !found.is_dir()) {
            return Err(Error::InvalidConfig(format!(
                "{} is a link or a file, and the cache needs a directory of its own there",
                directory.display()
            )));
        }
        // The real path, so that the process counts once for a folder, however it
        // is named, and stays there when its working directory changes.
        let directory = while_deleted(&directory, || {
            fs::create_dir_all(&directory)?;
            fs::canonicalize(&directory)
        })?;
        Ok(Self {
            directory,
            max_bytes,
        })
    }

    /// The cached copy of `path`, downloaded when absent.
    ///
    /// The returned handle stays readable when the copy is evicted later.
    pub(crate) async fn get(
        &self,
        key: CacheKey<'_>,
        store: &dyn ObjectStore,
        path: &Path,
        size: u64,
    ) -> Result<File> {
        let target = self.directory.join(key.file_name());
        if let Some(file) = open_complete(&target, size)? {
            return Ok(file);
        }
        self.download(target, store, path, size, None, None).await
    }

    /// Never reuse a Parquet copy without a digest: the one in the table log or,
    /// when that has none, the one of our own download if the caller allows it.
    /// Hash the handle we return so concurrent eviction cannot swap in a
    /// different file.
    pub(crate) async fn get_parquet(
        &self,
        key: CacheKey<'_>,
        store: &dyn ObjectStore,
        path: &Path,
        size: u64,
        sha256: Option<Digest>,
        unrecorded: Unrecorded,
    ) -> Result<File> {
        let name = key.file_name();
        let target = self.directory.join(&name);
        let reuse_own = sha256.is_none() && unrecorded == Unrecorded::ReuseOwn;
        let expected = if reuse_own {
            lock(&DOWNLOADED).get(&name).copied()
        } else {
            sha256
        };
        if let Some(expected) = expected {
            let copy = target.clone();
            let hit = tokio::task::spawn_blocking(move || -> Result<_> {
                let Some(mut file) = open_complete(&copy, size)? else {
                    return Ok(None);
                };
                if file_digest(&file).map_err(Error::local(&copy))? != expected {
                    remove_if_present(&copy)?;
                    return Ok(None);
                }
                file.rewind().map_err(Error::local(&copy))?;
                Ok(Some(file))
            })
            .await??;
            if let Some(file) = hit {
                return Ok(file);
            }
        }
        let remember_as = reuse_own.then_some(name);
        self.download(target, store, path, size, sha256, remember_as)
            .await
    }

    async fn download(
        &self,
        target: PathBuf,
        store: &dyn ObjectStore,
        path: &Path,
        size: u64,
        sha256: Option<Digest>,
        remember_as: Option<String>,
    ) -> Result<File> {
        let bytes = store.get(path).await?.bytes().await?;
        if bytes.len() as u64 != size {
            return Err(Error::corrupt(
                path,
                format!("{} bytes instead of the recorded {size}", bytes.len()),
            ));
        }
        let cache = self.clone();
        let path = path.clone();
        tokio::task::spawn_blocking(move || {
            let digest = || Digest::from_bytes(Sha256::digest(&bytes).into());
            if let Some(expected) = sha256 {
                let actual = digest();
                if actual != expected {
                    return Err(Error::corrupt(
                        path,
                        format!("the SHA-256 is {actual} instead of {expected}"),
                    ));
                }
            }
            let file = cache.store(&target, &bytes)?;
            if let Some(name) = remember_as {
                // Hashed before the lock, which all storages of the process share.
                let own = digest();
                lock(&DOWNLOADED).add(name, own);
            }
            Ok(file)
        })
        .await?
    }

    /// Drops a copy. The next read downloads the object again.
    pub(crate) fn forget(&self, key: CacheKey<'_>) -> Result<()> {
        let name = key.file_name();
        lock(&DOWNLOADED).remove(&name);
        remove_if_present(&self.directory.join(name))
    }

    fn store(&self, target: &LocalPath, bytes: &Bytes) -> Result<File> {
        let (mut temporary, file) = self.create_temporary()?;
        temporary.write_all(bytes).map_err(Error::local(target))?;
        temporary
            .as_file()
            .sync_all()
            .map_err(Error::local(target))?;
        match temporary.persist(target) {
            Ok(_) => {}
            // Somebody deleted the directory. That costs the copy, but the
            // open file is complete.
            Err(error) if error.error.kind() == ErrorKind::NotFound => return Ok(file),
            Err(error) => return Err(Error::local(target)(error.error)),
        }
        self.make_room(&ROOMS, bytes.len() as u64)?;
        Ok(file)
    }

    /// A new file under a temporary name, which no eviction touches, and a
    /// second handle to read it from the start. The handles stay usable
    /// whatever happens to the name.
    fn create_temporary(&self) -> Result<(NamedTempFile, File)> {
        while_deleted(&self.directory, || {
            fs::create_dir_all(&self.directory)?;
            let temporary = tempfile::Builder::new()
                .prefix(".partial-")
                .tempfile_in(&self.directory)?;
            let file = File::open(temporary.path())?;
            Ok((temporary, file))
        })
    }

    /// Keeps the folder within its limit after a copy of `added` bytes. Copies
    /// that are replaced or deleted count as if they were still there, until the
    /// next look.
    fn make_room(&self, rooms: &Rooms, added: u64) -> Result<()> {
        let Some(room) = rooms.of(&self.directory) else {
            // A forked process does not count, and looks after every copy.
            return self.max_bytes.map_or(Ok(()), |limit| self.evict_to(limit));
        };
        // Held during the look: who waits finds the room that it has made.
        let mut room = lock(&room);
        let Some(limit) = self.max_bytes else {
            // Nobody counts what is added without a limit.
            room.left = 0;
            return Ok(());
        };
        if room.limit == limit && added <= room.left {
            room.left -= added;
            return Ok(());
        }
        // Until the look has succeeded, so that after an error the next copy
        // leads to another one.
        *room = Room { limit, left: 0 };
        let part = limit / PARTS_OF_LIMIT;
        let bytes = self.evict(limit, part)?;
        room.left = part.min(limit - bytes);
        Ok(())
    }

    /// Deletes the least recently used copies until at most `max_bytes` stay.
    pub fn evict_to(&self, max_bytes: u64) -> Result<()> {
        self.evict(max_bytes, 0).map(drop)
    }

    /// The same, and then goes on to free `spare` bytes below the limit, but not
    /// more: a big copy that fits into the limit stays. Returns what is left.
    fn evict(&self, max_bytes: u64, spare: u64) -> Result<u64> {
        let listed = match fs::read_dir(&self.directory) {
            Ok(listed) => listed,
            // Somebody deleted the whole cache, so nothing is left to evict.
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(Error::local(&self.directory)(error)),
        };
        let mut entries: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        for entry in listed {
            let entry = entry.map_err(Error::local(&self.directory))?;
            let path = entry.path();
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            match entry.metadata() {
                Ok(metadata) => {
                    let used = metadata.modified().map_err(Error::local(&path))?;
                    entries.push((used, metadata.len(), path));
                }
                // Another process evicted it first.
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(Error::local(path)(error)),
            }
        }
        entries.sort();
        let mut total: u64 = entries.iter().map(|(_, size, _)| size).sum();
        let wanted = max_bytes - spare;
        for (_, size, path) in entries {
            if total <= wanted || (total <= max_bytes && total - size < wanted) {
                break;
            }
            remove_if_present(&path)?;
            total -= size;
        }
        Ok(total)
    }
}

/// Repeats the steps that begin with making `directory` when somebody deletes it
/// between two of them. When that happens inside `create_dir_all`, it reports
/// `AlreadyExists`.
fn while_deleted<T>(directory: &LocalPath, steps: impl Fn() -> std::io::Result<T>) -> Result<T> {
    let mut attempt = 1;
    loop {
        match steps() {
            Err(error)
                if attempt < CREATE_ATTEMPTS
                    && matches!(error.kind(), ErrorKind::NotFound | ErrorKind::AlreadyExists) =>
            {
                attempt += 1;
            }
            done => return done.map_err(Error::local(directory)),
        }
    }
}

pub(crate) fn file_digest(mut file: &File) -> std::io::Result<Digest> {
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut HashWriter(&mut hasher))?;
    Ok(Digest::from_bytes(hasher.finalize().into()))
}

struct HashWriter<'a>(&'a mut Sha256);

impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Opens a copy when it is there and has the recorded size. A copy of another
/// size was damaged from outside and is dropped.
fn open_complete(target: &LocalPath, size: u64) -> Result<Option<File>> {
    let file = match File::open(target) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::local(target)(error)),
    };
    if file.metadata().map_err(Error::local(target))?.len() != size {
        remove_if_present(target)?;
        return Ok(None);
    }
    file.set_modified(SystemTime::now())
        .map_err(Error::local(target))?;
    Ok(Some(file))
}

fn remove_if_present(path: &LocalPath) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(Error::local(path)(error)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;
    use std::time::Duration;

    use object_store::memory::InMemory;

    use super::*;

    fn key<'a>(scope: &'a str, object_id: &'a str) -> CacheKey<'a> {
        CacheKey {
            store_root: "memory:///",
            access_scope: scope,
            table_id: "t",
            object_id,
        }
    }

    fn content(mut file: File) -> Vec<u8> {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        bytes
    }

    #[tokio::test]
    async fn copies_are_complete_scoped_and_replaceable() {
        let directory = tempfile::tempdir().unwrap();
        let cache = FileCache::open(directory.path().join("cache"), None).unwrap();
        let store = InMemory::new();
        let path = Path::from("x");
        store.put(&path, "12345".into()).await.unwrap();

        let get = |scope, size| cache.get(key(scope, "x"), &store, &path, size);
        assert_eq!(content(get("a", 5).await.unwrap()), b"12345");

        // A download of the wrong length is never visible.
        assert!(matches!(get("b", 9).await, Err(Error::Corrupt { .. })));
        assert_eq!(fs::read_dir(&cache.directory).unwrap().count(), 1);

        // A leftover of an interrupted download is not a copy, and a copy that
        // was truncated from outside is fetched again.
        fs::write(cache.directory.join(".partial-crash"), "12").unwrap();
        fs::write(cache.directory.join(key("a", "x").file_name()), "12").unwrap();
        assert_eq!(content(get("a", 5).await.unwrap()), b"12345");

        // Scopes do not see each other's copies.
        store.delete(&path).await.unwrap();
        assert!(get("a", 5).await.is_ok());
        assert!(get("other", 5).await.is_err());

        // Deleting the whole directory only costs a download.
        store.put(&path, "12345".into()).await.unwrap();
        fs::remove_dir_all(&cache.directory).unwrap();
        assert_eq!(content(get("a", 5).await.unwrap()), b"12345");
    }

    #[tokio::test]
    async fn an_own_download_is_reused_until_it_is_forgotten_or_changed() {
        let directory = tempfile::tempdir().unwrap();
        let cache = FileCache::open(directory.path(), None).unwrap();
        let store = InMemory::new();
        let path = Path::from("x");
        let get =
            |unrecorded| cache.get_parquet(key("a", "own"), &store, &path, 5, None, unrecorded);
        let put = |text: &'static str| store.put(&path, text.into());

        // The store changes only to show where the bytes come from.
        put("first").await.unwrap();
        let own = Unrecorded::ReuseOwn;
        assert_eq!(content(get(own).await.unwrap()), b"first");
        put("other").await.unwrap();
        assert_eq!(content(get(own).await.unwrap()), b"first");

        // A download for a check is not a download for a reader.
        assert_eq!(content(get(Unrecorded::Download).await.unwrap()), b"other");
        put("third").await.unwrap();
        assert_eq!(content(get(own).await.unwrap()), b"third");

        cache.forget(key("a", "own")).unwrap();
        let name = key("a", "own").file_name();
        assert!(lock(&DOWNLOADED).get(&name).is_none());
        put("fifth").await.unwrap();
        assert_eq!(content(get(own).await.unwrap()), b"fifth");
    }

    #[tokio::test]
    async fn eviction_drops_the_least_recently_used_copy() {
        let directory = tempfile::tempdir().unwrap();
        let cache = FileCache::open(directory.path(), None).unwrap();
        let store = InMemory::new();
        for name in ["old", "new"] {
            store.put(&Path::from(name), "1234".into()).await.unwrap();
            cache
                .get(key("a", name), &store, &Path::from(name), 4)
                .await
                .unwrap();
        }
        let old = cache.directory.join(key("a", "old").file_name());
        let held = File::open(&old).unwrap();
        held.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        cache.evict_to(4).unwrap();
        assert!(!old.exists());
        assert!(cache.directory.join(key("a", "new").file_name()).exists());
        assert_eq!(content(held), b"1234");

        // Somebody may delete the whole directory at any time.
        fs::remove_dir_all(directory.path()).unwrap();
        cache.evict_to(0).unwrap();
    }

    /// How many bytes the copies have, and whether somebody has looked at all of
    /// them since the last call. A look always deletes the mark first: it is the
    /// oldest file there, and bigger than any limit.
    fn bytes_and_look(cache: &FileCache) -> (u64, bool) {
        let mark = cache.directory.join("mark");
        let was_looked = !mark.exists();
        let file = File::create(&mark).unwrap();
        file.set_len(1 << 30).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        let copies = fs::read_dir(&cache.directory).unwrap();
        let sizes = copies.map(|copy| copy.unwrap().metadata().unwrap().len());
        (sizes.sum::<u64>() - (1 << 30), was_looked)
    }

    fn add(cache: &FileCache, id: &str, size: u64) {
        let target = cache.directory.join(key("a", id).file_name());
        let bytes = Bytes::from(vec![0; usize::try_from(size).unwrap()]);
        cache.store(&target, &bytes).unwrap();
    }

    #[test]
    fn the_folder_is_looked_at_once_for_a_part_of_the_limit() {
        const SIZE: u64 = 10;
        const PART: u64 = 5 * SIZE;
        const MAX: u64 = PARTS_OF_LIMIT * PART;
        let directory = tempfile::tempdir().unwrap();
        let mut looks = 0;
        for copy in 0..3 * MAX / SIZE {
            // Every dataset opens its own.
            let cache = FileCache::open(directory.path(), Some(MAX)).unwrap();
            if copy == 0 {
                bytes_and_look(&cache);
            }
            add(&cache, &format!("{copy}"), SIZE);
            let (bytes, was_looked) = bytes_and_look(&cache);
            looks += u64::from(was_looked);
            assert!(bytes <= MAX, "{bytes} bytes after {copy}");
            assert!(bytes >= (MAX - PART).min((copy + 1) * SIZE), "{bytes}");
        }
        // The copy that leads to the look is the sixth one.
        assert_eq!(looks, (3 * MAX / SIZE).div_ceil(PART / SIZE + 1));
    }

    /// Another process only leaves its copies in the folder.
    #[test]
    fn what_another_process_adds_is_noticed_after_a_part_of_the_limit() {
        const PART: u64 = 100;
        const MAX: u64 = PARTS_OF_LIMIT * PART;
        let directory = tempfile::tempdir().unwrap();
        let cache = FileCache::open(directory.path(), Some(MAX)).unwrap();
        add(&cache, "first", 1);
        // It has filled the folder, which was empty a moment ago.
        fs::write(cache.directory.join("other"), vec![0_u8; MAX as usize - 1]).unwrap();
        for copy in 0..PART / 10 {
            add(&cache, &format!("{copy}"), 10);
            assert!(bytes_and_look(&cache).0 <= MAX + PART);
        }
        add(&cache, "last", 10);
        assert!(bytes_and_look(&cache).0 <= MAX);
    }

    #[test]
    fn a_big_copy_stays_as_long_as_it_fits() {
        const MAX: u64 = 1000;
        let sizes = |limit, added: &[u64]| {
            let directory = tempfile::tempdir().unwrap();
            let cache = FileCache::open(directory.path(), Some(limit)).unwrap();
            for (size, id) in added.iter().zip(["a", "b", "c"]) {
                add(&cache, id, *size);
                // So that the next one is newer on every file system.
                let copy = cache.directory.join(key("a", id).file_name());
                if let Ok(copy) = File::options().write(true).open(copy) {
                    let age = Duration::from_secs(1000 - id.as_bytes()[0] as u64);
                    copy.set_modified(SystemTime::now() - age).unwrap();
                }
            }
            let copies = fs::read_dir(&cache.directory).unwrap();
            let sizes = copies.map(|copy| copy.unwrap().metadata().unwrap().len());
            let mut sizes: Vec<_> = sizes.collect();
            sizes.sort_unstable();
            sizes
        };
        assert_eq!(sizes(MAX, &[999]), [999]);
        assert_eq!(sizes(MAX, &[300, 499, 500]), [499, 500]);
        assert_eq!(sizes(MAX, &[10, 20, 985]), [985]);
        // It leaves less than a part, and no more than that is added without a look.
        assert_eq!(sizes(MAX, &[985, 10, 10]), [10, 10]);
        // Without room for them, no copy stays.
        assert_eq!(sizes(MAX, &[1001]), [0; 0]);
        assert_eq!(sizes(0, &[1, 2, 3]), [0; 0]);
    }

    #[test]
    fn a_folder_is_counted_once_whatever_its_path_is() {
        const MAX: u64 = PARTS_OF_LIMIT * 50;
        let parent = tempfile::tempdir().unwrap();
        let real = parent.path().join("cache");
        fs::create_dir(&real).unwrap();
        let link = parent.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // From the working directory up to the root, and down again.
        let here = std::env::current_dir().unwrap();
        let mut relative: PathBuf = here.components().skip(1).map(|_| "..").collect();
        relative.push(real.strip_prefix("/").unwrap());
        assert!(relative.is_relative() && relative.is_dir());

        let caches = [&real, &link, &relative].map(|path| {
            let cache = FileCache::open(path, Some(MAX)).unwrap();
            // So another working directory makes no difference.
            assert!(cache.directory.is_absolute());
            cache
        });
        bytes_and_look(&caches[0]);
        let mut looks = 0;
        for (copy, cache) in (0..2 * MAX / 10).zip(caches.iter().cycle()) {
            add(cache, &format!("{copy}"), 10);
            let (bytes, was_looked) = bytes_and_look(cache);
            looks += u64::from(was_looked);
            assert!(bytes <= MAX, "{bytes} bytes after {copy}");
        }
        assert_eq!(looks, (2 * MAX / 10).div_ceil(50 / 10 + 1));
    }

    #[test]
    fn what_was_added_under_another_limit_or_none_leads_to_a_look() {
        const MAX: u64 = PARTS_OF_LIMIT * 20;
        for other in [Some(2 * MAX), None] {
            let directory = tempfile::tempdir().unwrap();
            let cache = FileCache::open(directory.path(), Some(MAX)).unwrap();
            let other = FileCache::open(directory.path(), other).unwrap();
            add(&cache, "first", 10);
            for copy in 0..2 * MAX / 10 {
                add(&other, &format!("{copy}"), 10);
            }
            assert!(bytes_and_look(&cache).0 > MAX);
            add(&cache, "second", 10);
            let (bytes, was_looked) = bytes_and_look(&cache);
            assert!(bytes <= MAX && was_looked, "{bytes}");
            // And then it counts again.
            add(&cache, "third", 10);
            assert!(!bytes_and_look(&cache).1);
        }
    }

    #[test]
    fn after_a_look_that_failed_the_next_copy_leads_to_another_one() {
        const MAX: u64 = PARTS_OF_LIMIT * 20;
        let directory = tempfile::tempdir().unwrap();
        let cache = FileCache::open(directory.path(), Some(MAX)).unwrap();
        add(&cache, "first", 10);
        fs::write(cache.directory.join("other"), vec![0_u8; MAX as usize]).unwrap();
        // It is the first one to delete, and a folder is not deleted as a copy.
        let obstacle = cache.directory.join("obstacle");
        fs::create_dir(&obstacle).unwrap();
        let opened = File::open(&obstacle).unwrap();
        opened.set_modified(SystemTime::UNIX_EPOCH).unwrap();

        let target = cache.directory.join("more than there is room for");
        let failed = cache.store(&target, &vec![0; 21].into());
        assert!(matches!(failed, Err(Error::LocalFile { .. })), "{failed:?}");
        fs::remove_dir(&obstacle).unwrap();
        // The room from before the error was enough for this one.
        add(&cache, "second", 10);
        assert!(bytes_and_look(&cache).0 <= MAX);
    }

    #[test]
    fn a_forked_process_looks_after_every_copy_and_waits_for_no_lock() {
        let directory = tempfile::tempdir().unwrap();
        let cache = FileCache::open(directory.path(), Some(1000)).unwrap();
        let inherited = Rooms::new();
        inherited
            .owner
            .store(std::process::id() + 1, Ordering::Relaxed);
        std::thread::scope(|scope| {
            // A thread that does not exist here held it at the time of the fork.
            let _held = lock(&inherited.folders);
            let (done, wait) = mpsc::channel();
            let (cache, inherited) = (&cache, &inherited);
            scope.spawn(move || {
                for _ in 0..3 {
                    bytes_and_look(cache);
                    cache.make_room(inherited, 1).unwrap();
                    done.send(bytes_and_look(cache).1).unwrap();
                }
            });
            for _ in 0..3 {
                let was_looked = wait.recv_timeout(Duration::from_secs(60));
                assert!(was_looked.expect("it waits for the lock"));
            }
        });
    }

    #[test]
    fn an_empty_path_is_no_directory_for_the_cache() {
        for max_bytes in [None, Some(1)] {
            let refused = FileCache::open("", max_bytes);
            assert!(
                matches!(&refused, Err(Error::InvalidConfig(reason)) if reason.contains("cache_dir is empty")),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn a_link_in_the_place_of_the_folder_is_refused() {
        let parent = tempfile::tempdir().unwrap();
        let (cache_dir, elsewhere) = (parent.path().join("cache"), parent.path().join("elsewhere"));
        fs::create_dir(&cache_dir).unwrap();
        let folder = cache_dir.join(COPIES_FOLDER);
        for has_target in [false, true] {
            if has_target {
                fs::create_dir(&elsewhere).unwrap();
                fs::write(elsewhere.join("foreign"), "12345").unwrap();
            }
            std::os::unix::fs::symlink(&elsewhere, &folder).unwrap();
            let refused = FileCache::open(&cache_dir, Some(1));
            assert!(
                matches!(&refused, Err(Error::InvalidConfig(reason)) if reason.contains(folder.to_str().unwrap())),
                "{refused:?}"
            );
            fs::remove_file(&folder).unwrap();
        }
        fs::write(&folder, "a file").unwrap();
        assert!(FileCache::open(&cache_dir, None).is_err());
        assert_eq!(fs::read(elsewhere.join("foreign")).unwrap(), b"12345");

        // The configured folder itself can be a link: that is what was asked for.
        let link = parent.path().join("link");
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        let cache = FileCache::open(&link, Some(1)).unwrap();
        cache.evict_to(0).unwrap();
        assert!(elsewhere.join("foreign").exists());
    }

    /// Whatever others keep in the configured folder, also under the very names
    /// of our copies, where the packages before this one had theirs.
    #[tokio::test]
    async fn what_others_keep_beside_the_copies_is_never_touched() {
        const SIZE: usize = 100;
        let foreign = [7; 10 * SIZE];
        let parent = tempfile::tempdir().unwrap();
        let shared = parent.path().join("shared");
        let cache = FileCache::open(&shared, Some(2 * SIZE as u64)).unwrap();
        let store = InMemory::new();
        let ids = ["file", "same size", "link", "dangling", "folder", "last"];
        let [file, same_size, link, dangling, folder, _] =
            ids.map(|id| shared.join(key("a", id).file_name()));

        let elsewhere = parent.path().join("elsewhere");
        fs::write(&elsewhere, foreign).unwrap();
        fs::write(&file, foreign).unwrap();
        fs::write(&same_size, [7; SIZE]).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
        std::os::unix::fs::symlink(parent.path().join("nowhere"), &dangling).unwrap();
        fs::create_dir(&folder).unwrap();
        fs::write(shared.join("rows.parquet"), foreign).unwrap();
        // All of it is older than every copy.
        let others = [&file, &same_size, &elsewhere];
        for path in others {
            let file = File::options().write(true).open(path).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH).unwrap();
        }

        for _ in 0..2 {
            for (id, byte) in ids.into_iter().zip(1_u8..) {
                let path = Path::from(id);
                store.put(&path, vec![byte; SIZE].into()).await.unwrap();
                let size = SIZE as u64;
                let copy = cache.get(key("a", id), &store, &path, size).await.unwrap();
                assert_eq!(content(copy), [byte; SIZE], "{id}");
                let left = fs::read_dir(&cache.directory).unwrap().count();
                assert!((1..=2).contains(&left), "{id}");
            }
        }
        cache.forget(key("a", "file")).unwrap();
        cache.evict_to(0).unwrap();
        assert_eq!(fs::read_dir(&cache.directory).unwrap().count(), 0);

        assert_eq!(fs::read(&same_size).unwrap(), [7; SIZE]);
        for path in [&file, &elsewhere, &shared.join("rows.parquet")] {
            assert_eq!(fs::read(path).unwrap(), foreign, "{path:?}");
        }
        for path in others {
            let modified = fs::metadata(path).unwrap().modified().unwrap();
            assert_eq!(modified, SystemTime::UNIX_EPOCH, "{path:?}");
        }
        assert_eq!(fs::read_link(&link).unwrap(), elsewhere);
        assert!(dangling.is_symlink() && folder.is_dir());
        assert_eq!(fs::read_dir(&shared).unwrap().count(), 7);
    }

    /// The directory for the children of [`run_in_two_processes`].
    const SHARED: &str = "PERPER_TEST_SHARED_CACHE";

    /// In one of two processes: their directory, when both are there.
    fn shared_directory() -> Option<PathBuf> {
        let parent = std::env::var_os(SHARED).map(PathBuf::from)?;
        fs::write(parent.join(format!("{}", std::process::id())), "").unwrap();
        let begin = std::time::Instant::now();
        while fs::read_dir(&parent).unwrap().count() < 3 {
            assert!(begin.elapsed().as_secs() < 60, "the other never came");
            std::thread::yield_now();
        }
        Some(parent)
    }

    /// Runs a test of this module in two processes at once. `parent` has one
    /// entry, the folder `cache`. Returns how many bytes the copies have after it.
    fn run_in_two_processes(test: &str, parent: &LocalPath) -> u64 {
        let children = [(); 2].map(|()| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &format!("cache::tests::{test}"), "--nocapture"])
                .env(SHARED, parent)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        });
        for child in children {
            let done = child.wait_with_output().unwrap();
            let said = [done.stdout, done.stderr].concat();
            let said = String::from_utf8_lossy(&said);
            assert!(done.status.success(), "{said}");
            assert!(said.contains("1 passed"), "{said}");
        }
        let copies = fs::read_dir(parent.join("cache").join(COPIES_FOLDER)).unwrap();
        let sizes = copies.map(|copy| {
            let copy = copy.unwrap();
            let name = copy.file_name();
            assert!(!name.to_string_lossy().starts_with('.'), "{name:?} is left");
            copy.metadata().unwrap().len()
        });
        sizes.sum()
    }

    #[test]
    fn two_processes_exceed_the_limit_by_one_part_at_most() {
        const SIZE: u64 = 10;
        const PART: u64 = 5 * SIZE;
        const MAX: u64 = PARTS_OF_LIMIT * PART;
        if let Some(parent) = shared_directory() {
            let cache = FileCache::open(parent.join("cache"), Some(MAX)).unwrap();
            for copy in 0..2 * MAX / SIZE {
                add(&cache, &format!("{} {copy}", std::process::id()), SIZE);
            }
            return;
        }
        let parent = tempfile::tempdir().unwrap();
        fs::create_dir(parent.path().join("cache")).unwrap();
        let test = "two_processes_exceed_the_limit_by_one_part_at_most";
        let bytes = run_in_two_processes(test, parent.path());
        assert!((MAX - PART..=MAX + PART).contains(&bytes), "{bytes}");
    }

    #[test]
    fn two_processes_share_a_directory() {
        const OBJECTS: usize = 8;
        const READS: usize = 200;
        const SIZE: usize = 1024;
        const MAX_BYTES: u64 = 3 * SIZE as u64;

        if let Some(parent) = shared_directory() {
            let cache = FileCache::open(parent.join("cache"), Some(MAX_BYTES)).unwrap();
            let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
            runtime.block_on(async {
                let store = InMemory::new();
                for read in 0..READS {
                    let object = read * 5 % OBJECTS;
                    let name = format!("{object}");
                    let path = Path::from(name.as_str());
                    let bytes = vec![u8::try_from(object).unwrap(); SIZE];
                    let digest = Digest::from_bytes(Sha256::digest(&bytes).into());
                    store.put(&path, bytes.clone().into()).await.unwrap();
                    let (key, size) = (key("a", &name), SIZE as u64);
                    let unrecorded = Unrecorded::Download;
                    let file = cache
                        .get_parquet(key, &store, &path, size, Some(digest), unrecorded)
                        .await
                        .unwrap();
                    assert_eq!(content(file), bytes);
                }
            });
            return;
        }

        let parent = tempfile::tempdir().unwrap();
        let directory = parent.path().join("cache");
        fs::create_dir_all(directory.join("folder")).unwrap();
        fs::write(directory.join("rows.parquet"), [7; 10 * SIZE]).unwrap();
        let copies = run_in_two_processes("two_processes_share_a_directory", parent.path());

        assert!(directory.join("folder").is_dir());
        let foreign = fs::read(directory.join("rows.parquet")).unwrap();
        assert_eq!(foreign, [7; 10 * SIZE]);
        assert!((1..=MAX_BYTES).contains(&copies), "{copies}");
    }

    #[test]
    fn a_copy_that_is_evicted_while_it_is_opened_stays_usable() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("copy");
        fs::write(&target, "1234").unwrap();
        // What `open_complete` does after another process deleted the name.
        let file = File::open(&target).unwrap();
        fs::remove_file(&target).unwrap();
        assert_eq!(file.metadata().unwrap().len(), 4);
        file.set_modified(SystemTime::now()).unwrap();
        assert_eq!(content(file), b"1234");
        assert!(open_complete(&target, 4).unwrap().is_none());
    }

    #[test]
    fn copies_can_be_stored_while_somebody_deletes_the_directory() {
        const WRITERS: usize = 4;
        const COPIES: usize = 250;
        let parent = tempfile::tempdir().unwrap();
        let directory = parent.path().join("cache");
        for max_bytes in [None, Some(1)] {
            let cache = FileCache::open(&directory, max_bytes).unwrap();
            let is_done = AtomicBool::new(false);
            let (failures, deletions) = std::thread::scope(|scope| {
                let deleter = scope.spawn(|| {
                    let mut deletions = 0;
                    while !is_done.load(Ordering::Relaxed) {
                        // Fails when a writer is adding a file.
                        deletions += usize::from(fs::remove_dir_all(&directory).is_ok());
                    }
                    deletions
                });
                let writers: Vec<_> = (0..WRITERS)
                    .map(|writer| {
                        let cache = &cache;
                        scope.spawn(move || {
                            let mut failures = Vec::new();
                            for copy in 0..COPIES {
                                let id = format!("{writer} {copy}");
                                let target = cache.directory.join(key("a", &id).file_name());
                                let bytes = Bytes::from(id);
                                match cache.store(&target, &bytes) {
                                    Ok(file) => assert_eq!(content(file), bytes),
                                    Err(error) => failures.push(error.to_string()),
                                }
                            }
                            failures
                        })
                    })
                    .collect();
                let results: Vec<_> = writers.into_iter().map(|writer| writer.join()).collect();
                is_done.store(true, Ordering::Relaxed);
                let failures: Vec<_> = results.into_iter().flat_map(Result::unwrap).collect();
                (failures, deleter.join().unwrap())
            });
            assert!(deletions > 0);
            assert!(
                failures.is_empty(),
                "{} of {} copies failed: {}",
                failures.len(),
                WRITERS * COPIES,
                failures[0]
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_reads_survive_the_eviction_of_their_copies() {
        const READS: usize = 256;
        const ROUNDS: usize = 4;
        const SIZE: usize = 1024;
        let expected = |object: usize| vec![u8::try_from(object).unwrap(); SIZE];

        let store = Arc::new(InMemory::new());
        for object in 0..READS {
            let path = Path::from(format!("{object}"));
            store.put(&path, expected(object).into()).await.unwrap();
        }
        // Distinct keys, and keys that many reads share.
        for objects in [READS, 8] {
            for max_bytes in [1, 3 * SIZE as u64] {
                let directory = tempfile::tempdir().unwrap();
                let cache = FileCache::open(directory.path(), Some(max_bytes)).unwrap();
                for _ in 0..ROUNDS {
                    let start = Arc::new(tokio::sync::Barrier::new(READS));
                    let reads: Vec<_> = (0..READS)
                        .map(|read| {
                            let (cache, store) = (cache.clone(), Arc::clone(&store));
                            let start = Arc::clone(&start);
                            tokio::spawn(async move {
                                let object = read % objects;
                                let name = format!("{object}");
                                let path = Path::from(name.as_str());
                                start.wait().await;
                                let file = cache
                                    .get(key("a", &name), store.as_ref(), &path, SIZE as u64)
                                    .await;
                                (object, file)
                            })
                        })
                        .collect();
                    let mut failures = Vec::new();
                    for read in reads {
                        match read.await.unwrap() {
                            (object, Ok(file)) => assert_eq!(content(file), expected(object)),
                            (_, Err(error)) => failures.push(error.to_string()),
                        }
                    }
                    assert!(
                        failures.is_empty(),
                        "{} of {READS} reads failed with max_bytes {max_bytes}: {}",
                        failures.len(),
                        failures[0]
                    );
                    let left: Vec<u64> = fs::read_dir(&cache.directory)
                        .unwrap()
                        .map(|entry| entry.unwrap().metadata().unwrap().len())
                        .collect();
                    assert!(left.iter().sum::<u64>() <= max_bytes, "{left:?}");
                }
            }
        }
    }
}
