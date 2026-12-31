//! Many processes that want to write one table at the same time (spec §5.2,
//! §7.2): the store lets exactly one of them create each version.
//!
//! The same race runs against a small server in this process and, when asked
//! for, against a real service:
//!
//! ```text
//! PERPER_TEST_S3_BUCKET=… PERPER_TEST_S3_REGION=… PERPER_TEST_S3_ENDPOINT=… \
//! PERPER_TEST_S3_PREFIX=… AWS_ACCESS_KEY_ID=… AWS_SECRET_ACCESS_KEY=… \
//! cargo test -p perper-delta --test delta real_service -- --ignored --nocapture
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::path::Path as Directory;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::{FutureExt as _, StreamExt as _, TryStreamExt as _};
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt as _};
use perper_delta::clock::SystemClock;
use perper_delta::config::{Backend, DEFAULT_LEASE_TTL, S3Config, StorageConfig};
use perper_delta::error::Error;
use perper_delta::publisher::PublisherConfig;
use perper_delta::reader::History;
use perper_delta::storage::Storage;
use perper_delta::table::Requirement;
use perper_delta::terms::Terms;
use serde_json::Value;
use tokio::sync::{Barrier, Notify, watch};
use tokio::task::{JoinError, JoinHandle, JoinSet};
use uuid::Uuid;

use crate::common::*;
use crate::s3::S3Server;

const WRITERS: i64 = 12;
const KEYS: i64 = 10;
const ROLE: &str = "live/p";
/// How long the work in the background may go on after the writers.
const LIMIT: Duration = Duration::from_secs(120);

fn config(s3: &S3Config, prefix: &str, cache: &Directory) -> StorageConfig {
    StorageConfig {
        backend: Backend::S3(s3.clone()),
        root_prefix: prefix.to_owned(),
        access_scope: "team".into(),
        cache_dir: cache.to_owned(),
        cache_max_bytes: None,
        lease_ttl: DEFAULT_LEASE_TTL,
    }
}

/// What one writer has seen.
#[derive(Debug, Default)]
struct Seen {
    losses: usize,
    /// Every request to create a version, and whether it has created it.
    versions: Vec<(u64, bool)>,
}

/// The version that an object of the log holds.
fn version_of(path: &str) -> Option<u64> {
    let (_, name) = path.split_once("/_delta_log/")?;
    name.strip_suffix(".json")?.parse().ok()
}

/// Every other writer claims a role after its takeover, and publishes under it
/// together with a fact.
async fn write_part(
    storage: &Storage,
    writer: i64,
    number: u64,
    keys: (i64, i64),
) -> Result<(), Error> {
    let definition = definition("race");
    let owner = PublisherConfig::new(format!("writer-{writer}"));
    let mut publisher = take_over::<i64>(storage, &definition, owner).await?;
    let has_role = writer % 2 == 0;
    let mut terms = Terms::default();
    if has_role {
        terms.claims = publisher.claim(&[(ROLE.into(), None)].into()).await?;
        terms.facts = [(format!("part/{}", keys.0), Some("done".into()))].into();
    }
    let id = attempt(&publisher, number);
    let batch = keyed(keys.0..=keys.1);
    let submission = submit(storage, &definition, id, "p", keys, &batch).await;
    let mut report = if has_role {
        publisher.publish_with(&[submission], &terms).await?
    } else {
        publisher.publish(vec![submission]).await?
    };
    report.submissions.remove(0).map(|_| ())
}

/// What all writers of a race have in common.
#[derive(Clone)]
struct Start {
    together: Arc<Barrier>,
    /// Whether another writer has failed.
    is_over: watch::Receiver<bool>,
}

impl Start {
    /// Waits for all others. False when one of them never comes.
    async fn wait(&mut self) -> bool {
        tokio::select! {
            _ = self.together.wait() => true,
            _ = self.is_over.wait_for(|is_over| *is_over) => false,
        }
    }
}

/// Takes the table over and publishes some parts, each until it holds.
/// Everybody begins each part at the same time, so most first attempts end at a
/// fence.
async fn publish_parts(storage: &Storage, writer: i64, parts: i64, mut start: Start) -> usize {
    let mut tries = 0;
    let mut all_losses = 0;
    for part in 0..parts {
        let first = (part * WRITERS + writer) * KEYS;
        let keys = (first, first + KEYS - 1);
        let mut losses = 0;
        if !start.wait().await {
            break;
        }
        while !*start.is_over.borrow() {
            let began = Instant::now();
            tries += 1;
            assert!(tries < 500, "writer {writer} never gets its turn");
            match write_part(storage, writer, tries, keys).await {
                Ok(()) => break,
                // A publication that landed right before the next takeover also
                // ends here. The next try finds it.
                Err(Error::Fenced { .. } | Error::CommitContention { .. }) => losses += 1,
                Err(error) => panic!("writer {writer}: {error}"),
            }
            // Whoever takes over ends the attempts of all others. So the losers
            // come back at random, over a time that grows with each loss.
            let turns = Uuid::new_v4().as_u128() as u32 % (1 << losses.min(4));
            tokio::time::sleep(began.elapsed() * turns).await;
        }
        all_losses += losses;
    }
    all_losses
}

/// What the storages that were opened to write below a prefix were asked for.
///
/// Everything that works in the background holds the store of its storage, such
/// as the copy into the catalog that a takeover or a publication starts. This
/// does not depend on whether its publisher has returned, failed or panicked.
#[derive(Clone, Default)]
struct Opened(Arc<Mutex<Vec<Arc<Mutex<Script>>>>>);

impl Opened {
    fn open(&self, config: &StorageConfig) -> (Storage, Arc<Mutex<Script>>) {
        let (storage, script) = open_recorded(config, Arc::new(SystemClock::default()));
        self.0.lock().unwrap().push(Arc::clone(&script));
        (storage, script)
    }

    fn in_use(&self) -> usize {
        let opened = self.0.lock().unwrap();
        let in_use = opened.iter().filter(|one| Arc::strong_count(one) > 1);
        in_use.count()
    }

    /// Without any, none can be left unfinished.
    fn multipart_uploads(&self) -> usize {
        let opened = self.0.lock().unwrap();
        let count = |one: &Arc<Mutex<Script>>| {
            let script = one.lock().unwrap();
            let requests = script.requests.iter();
            requests.filter(|one| one.starts_with("MULTIPART")).count()
        };
        opened.iter().map(count).sum()
    }

    /// Waits until nothing holds any of them. False when that takes too long.
    async fn are_free(&self, limit: Duration) -> bool {
        let waiting = async {
            while self.in_use() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(limit, waiting).await.is_ok()
    }
}

/// One writer from its first request to its last one. Panics after a failure.
async fn write_parts(
    opened: Opened,
    config: StorageConfig,
    writer: i64,
    parts: i64,
    start: Start,
    faults: Vec<(String, Fault)>,
) -> Seen {
    let (storage, script) = opened.open(&config);
    script.lock().unwrap().faults = faults;
    let publishing = AssertUnwindSafe(publish_parts(&storage, writer, parts, start));
    let result = publishing.catch_unwind().await;
    storage.settle_releases().await.unwrap();
    let losses = result.unwrap_or_else(|reason| resume_unwind(reason));
    let script = script.lock().unwrap();
    let creations = script.creations.iter();
    Seen {
        losses,
        versions: creations
            .filter_map(|(path, created)| Some((version_of(path)?, *created)))
            .collect(),
    }
}

/// Waits for every writer. After the first failure the others finish the
/// request they are at and stop. When this returns or panics, only what they
/// have started in the background can still work, see [`Opened`].
async fn join_writers<T: 'static>(mut writers: JoinSet<T>, is_over: watch::Sender<bool>) -> Vec<T> {
    let mut found = Vec::new();
    let mut failure = None;
    while let Some(ended) = writers.join_next().await {
        match ended {
            Ok(one) => found.push(one),
            Err(error) => {
                is_over.send_replace(true);
                failure.get_or_insert(error);
            }
        }
    }
    if let Some(error) = failure {
        resume_unwind(error.into_panic());
    }
    found
}

/// The commits of the log by version: the transaction, its generation and what
/// it did.
async fn commits(storage: &Storage) -> BTreeMap<u64, (String, u64, String)> {
    let store = storage.object_store();
    let table = storage.layout().table(&definition("race").stream());
    let objects: Vec<_> = store.list(Some(&table)).try_collect().await.unwrap();
    let mut found = BTreeMap::new();
    for object in objects {
        let Some(version) = version_of(object.location.as_ref()) else {
            continue;
        };
        let bytes = store.get(&object.location).await.unwrap().bytes().await;
        let bytes = bytes.unwrap();
        let line = bytes.split(|byte| *byte == b'\n').next().unwrap();
        let info = &serde_json::from_slice::<Value>(line).unwrap()["commitInfo"];
        let text = |name: &str| info[name].as_str().unwrap().to_owned();
        let generation = info["perperGeneration"].as_u64().unwrap();
        let commit = (text("txnId"), generation, text("operation"));
        assert_eq!(found.insert(version, commit), None);
    }
    found
}

async fn race(
    opened: Opened,
    s3: &S3Config,
    prefix: &str,
    parts: i64,
    mut fault: Option<(String, Fault)>,
) {
    let began = Instant::now();
    let caches = tempfile::tempdir().unwrap();
    let (stop, is_over) = watch::channel(false);
    let start = Start {
        together: Arc::new(Barrier::new(WRITERS as usize)),
        is_over,
    };
    let mut writers = JoinSet::new();
    for writer in 0..WRITERS {
        let cache = caches.path().join(writer.to_string());
        let config = config(s3, prefix, &cache);
        // The fault is for the first one.
        writers.spawn(write_parts(
            opened.clone(),
            config,
            writer,
            parts,
            start.clone(),
            fault.take().into_iter().collect(),
        ));
    }
    let seen: Vec<Seen> = join_writers(writers, stop).await;

    let reader = config(s3, prefix, &caches.path().join("reader"));
    let (reader, _) = opened.open(&reader);
    check(&reader, &seen, parts, began).await;
    reader.settle_releases().await.unwrap();
}

/// Compares what the writers have seen with what is in the table.
async fn check(reader: &Storage, seen: &[Seen], parts: i64, began: Instant) {
    // One request has created each version, and every other one was refused.
    let mut requests: BTreeMap<u64, (usize, usize)> = BTreeMap::new();
    for (version, created) in seen.iter().flat_map(|seen| &seen.versions) {
        let (won, lost) = requests.entry(*version).or_default();
        *if *created { won } else { lost } += 1;
    }
    let commits = commits(reader).await;
    let versions: Vec<u64> = (0..commits.len() as u64).collect();
    assert_eq!(commits.keys().copied().collect::<Vec<_>>(), versions);
    assert_eq!(requests.keys().copied().collect::<Vec<_>>(), versions);
    assert!(requests.values().all(|(won, _)| *won == 1), "{requests:?}");
    let lost: usize = requests.values().map(|(_, lost)| lost).sum();
    let contested = requests.values().filter(|(_, lost)| *lost > 0).count();
    let widest = requests.values().map(|(won, lost)| won + lost).max();
    assert!(lost > 0, "nobody has raced");

    // Each generation begins with its takeover, and none writes after the next.
    let transactions: BTreeSet<&String> = commits.values().map(|(id, _, _)| id).collect();
    assert_eq!(transactions.len(), commits.len());
    let mut generation = 0;
    let mut published = 0;
    let mut claimed = 0;
    for (version, (_, by, operation)) in &commits {
        match operation.as_str() {
            "PERPER TAKEOVER" => generation += 1,
            "PERPER CLAIM" => claimed += 1,
            other => {
                assert_eq!(other, "PERPER PUBLISH");
                published += 1;
            }
        }
        assert_eq!(*by, generation, "version {version}");
    }
    assert_eq!(published, WRITERS * parts);

    // Every key is there once, and the whole range is covered.
    let definition = definition("race");
    let last = WRITERS * parts * KEYS - 1;
    let rows = read(reader, &definition, "p", (0, last), None).await;
    assert_eq!(rows, keyed(0..=last));
    let history = History::<i64>::new(reader, definition.stream());
    let gaps = history
        .find_gaps(&range(0, last), &Requirement::partitions(["p"]), None)
        .await
        .unwrap();
    assert_eq!(gaps, []);

    // Each claim has made an epoch of its own, and each publication under one
    // has brought its fact.
    let mut old = acquire(reader, &definition).await;
    let done = |name: &&String| name.starts_with("part/");
    let done = old.snapshot().facts().keys().filter(done).count();
    assert_eq!(done as i64, WRITERS / 2 * parts);
    let claims = old.claim(&[(ROLE.into(), None)].into()).await.unwrap();
    assert_eq!(claims[0].epoch, claimed + 1);

    // An owner that was replaced can write nothing more.
    let late = (last + 1, last + KEYS);
    let id = attempt(&old, 1);
    let batch = keyed(late.0..=late.1);
    let submission = submit(reader, &definition, id, "p", late, &batch).await;
    let new = acquire(reader, &definition).await;
    assert_eq!(new.generation(), old.generation() + 1);
    let refused = old.publish(vec![submission]).await;
    assert!(matches!(refused, Err(Error::Fenced { .. })), "{refused:?}");
    assert_eq!(
        read(reader, &definition, "p", (0, last), None).await,
        keyed(0..=last)
    );
    println!(
        "{WRITERS} writers in {:.1} s: {} versions with one winner each, {published} publications, \
         {generation} generations, {claimed} claims, {} requests to create a version, {lost} refused as \
         already existing at {contested} versions, up to {} at one version, {} takeovers or publications fenced",
        began.elapsed().as_secs_f64(),
        commits.len(),
        lost + commits.len(),
        widest.unwrap(),
        seen.iter().map(|seen| seen.losses).sum::<usize>(),
    );
}

/// Races below a prefix and removes everything there, also after a failure.
/// Returns what is left and how the race has ended.
async fn race_and_clear(
    s3: &S3Config,
    prefix: &str,
    parts: i64,
    fault: Option<(String, Fault)>,
) -> (Vec<Path>, Result<(), JoinError>) {
    let opened = Opened::default();
    let racing = {
        let (opened, s3, prefix) = (opened.clone(), s3.clone(), prefix.to_owned());
        tokio::spawn(async move { race(opened, &s3, &prefix, parts, fault).await })
    };
    clear_after(racing, &opened, LIMIT, s3, prefix).await
}

/// Waits for the work below a prefix, also in the background, and removes
/// everything there. Returns what is left and how the work has ended.
///
/// Panics and deletes nothing when something still works after the limit: its
/// next request could bring an object back.
async fn clear_after<T>(
    work: JoinHandle<T>,
    opened: &Opened,
    limit: Duration,
    s3: &S3Config,
    prefix: &str,
) -> (Vec<Path>, Result<T, JoinError>) {
    let result = work.await;
    assert!(
        opened.are_free(limit).await,
        "'{prefix}' was not cleared: {} of its storages still in use",
        opened.in_use(),
    );
    let cache = tempfile::tempdir().unwrap();
    let storage = Storage::open(&config(s3, prefix, cache.path())).unwrap();
    let left = clear(storage.object_store().as_ref(), &Path::from(prefix)).await;
    assert_eq!(opened.multipart_uploads(), 0);
    (left, result)
}

/// Deletes everything below a prefix and returns what is left.
async fn clear(store: &dyn ObjectStore, prefix: &Path) -> Vec<Path> {
    let locations = store.list(Some(prefix)).map_ok(|object| object.location);
    let deleted = store.delete_stream(locations.boxed());
    deleted.try_collect::<Vec<_>>().await.unwrap();
    let left = store.list(Some(prefix)).map_ok(|object| object.location);
    left.try_collect().await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_of_twelve_writers_wins_each_version() {
    let (server, s3) = S3Server::default().start().await;
    let (left, result) = race_and_clear(&s3, "race", 1, None).await;
    result.unwrap();
    assert_eq!((left, server.keys()), (vec![], vec![]));
}

/// The failure of one writer ends the others before anything is deleted, so
/// nothing appears after that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nobody_writes_after_a_failed_race_was_cleared() {
    let (server, s3) = S3Server::default().start().await;
    let fault = Some((".parquet".to_owned(), Fault::Refuse));
    let (left, result) = race_and_clear(&s3, "race", 3, fault).await;
    let reason = result.unwrap_err().into_panic();
    let reason = reason.downcast_ref::<String>().unwrap();
    assert!(reason.contains("the request was refused"), "{reason}");
    assert_eq!(left, []);
    let requests = server.requests.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(server.requests.load(Ordering::SeqCst), requests);
    assert_eq!(server.keys(), Vec::<String>::new());
    assert!(server.uploads.lock().unwrap().is_empty());
}

/// A takeover repairs the catalog in the background. When its owner panics in
/// the meantime, nothing is deleted before the copy is written, and nothing at
/// all when that takes too long.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_is_cleared_while_the_catalog_is_written() {
    let (server, s3) = S3Server::default().start().await;
    let caches = tempfile::tempdir().unwrap();
    let opened = Opened::default();
    let work = |faults| {
        let (stop, is_over) = watch::channel(false);
        let together = Arc::new(Barrier::new(1));
        let start = Start { together, is_over };
        let config = config(&s3, "race", caches.path());
        let mut writers = JoinSet::new();
        writers.spawn(write_parts(opened.clone(), config, 0, 1, start, faults));
        tokio::spawn(join_writers(writers, stop))
    };
    work(vec![]).await.unwrap();
    assert!(opened.are_free(LIMIT).await);
    // The table has rows, and its copy in the catalog is lost.
    let is_entry = |key: &String| key.contains("/catalog/");
    let storage = Storage::open(&config(&s3, "race", caches.path())).unwrap();
    let entries: Vec<_> = server.keys().into_iter().filter(is_entry).collect();
    assert_eq!(entries.len(), 1);
    let entry = Path::from(entries[0].as_str());
    storage.object_store().delete(&entry).await.unwrap();

    let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let pause = Fault::Pause {
        reached: Arc::clone(&reached),
        go_on: Arc::clone(&go_on),
    };
    let failing = work(vec![
        ("/catalog/".to_owned(), pause),
        (".parquet".to_owned(), Fault::Refuse),
    ]);
    reached.notified().await;
    let reason = failing.await.unwrap_err().into_panic();
    let reason = reason.downcast_ref::<String>().unwrap();
    assert!(reason.contains("the request was refused"), "{reason}");
    // The writer has failed, and its copy into the catalog is on the way.
    let ended = || tokio::spawn(async {});
    let short = Duration::from_millis(300);
    let refused = AssertUnwindSafe(clear_after(ended(), &opened, short, &s3, "race"));
    let reason = refused.catch_unwind().await.unwrap_err();
    let reason = reason.downcast_ref::<String>().unwrap();
    assert_eq!(
        reason,
        "'race' was not cleared: 1 of its storages still in use"
    );
    let kept = server.keys();
    assert!(kept.iter().any(|key| key.ends_with(".parquet")), "{kept:?}");
    assert!(!kept.iter().any(is_entry));

    let clearing = clear_after(ended(), &opened, LIMIT, &s3, "race");
    tokio::pin!(clearing);
    let early = tokio::time::timeout(short, &mut clearing).await;
    assert!(early.is_err(), "cleared before the catalog was written");
    assert_eq!(server.keys(), kept);
    go_on.notify_one();
    let (left, result) = clearing.await;
    result.unwrap();
    assert_eq!(left, []);
    let requests = server.requests.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(server.requests.load(Ordering::SeqCst), requests);
    assert_eq!(server.keys(), Vec::<String>::new());
    assert!(server.uploads.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs a bucket: PERPER_TEST_S3_* and AWS_* credentials"]
async fn one_of_twelve_writers_wins_each_version_of_a_real_service() {
    let variable = |name: &str| {
        let name = format!("PERPER_TEST_S3_{name}");
        std::env::var(&name).unwrap_or_else(|_| panic!("{name} is not set"))
    };
    let s3 = S3Config {
        endpoint: Some(variable("ENDPOINT")),
        ..S3Config::new(variable("BUCKET"), variable("REGION"))
    };
    let parent = variable("PREFIX");
    let parent = parent.trim_matches('/');
    assert!(!parent.is_empty(), "the test never writes to the root");
    let prefix = format!("{parent}/race-{}", Uuid::new_v4());
    let (left, result) = race_and_clear(&s3, &prefix, 3, None).await;
    assert_eq!(left, []);
    result.unwrap();
}
