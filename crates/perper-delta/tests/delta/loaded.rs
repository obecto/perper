//! What a process remembers of the logs it has read (spec §5.3).

use std::sync::{Arc, Mutex};

use perper_core::identity::PublishConfig;
use perper_delta::Error;
use perper_delta::catalog::DatasetDefinition;
use perper_delta::loaded::{LargeTable, LoadedVersions};
use perper_delta::maintenance::{MaintenanceConfig, VacuumOptions};
use perper_delta::publisher::Publisher;
use perper_delta::reader::{History, ScanRequest};
use perper_delta::storage::Storage;
use perper_delta::table::{Requirement, Snapshot};
use tokio::sync::Notify;

use crate::common::*;

const ENOUGH: u64 = 1 << 30;

/// A client of its own over the storage of the world, with the requests it
/// makes. All clients of one process share what is loaded.
struct Client {
    pinning: History<i64>,
    loose: History<i64>,
    script: Arc<Mutex<Script>>,
}

impl Client {
    fn new(world: &World, scope: &str, loaded: &LoadedVersions) -> Self {
        let config = world.config(scope, "reader");
        let (storage, script) = open_recorded(&config, world.clock.clone());
        let storage = storage.remembering(loaded.clone()).unwrap();
        let pinning = History::new(&storage, definition("A").stream());
        Self {
            loose: pinning.clone().without_pins(),
            pinning,
            script,
        }
    }

    /// The next one that reads an entry tells the test, then waits for permission.
    fn pause_at(&self, entry: u64) -> [Arc<Notify>; 2] {
        let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let fault = Fault::Pause {
            reached: Arc::clone(&reached),
            go_on: Arc::clone(&go_on),
        };
        let path = format!("_delta_log/{entry:020}.json");
        self.script.lock().unwrap().read_faults.push((path, fault));
        [reached, go_on]
    }

    /// Waits until readers have read `count` more listings to their end, each of
    /// which is counted once.
    async fn finished_listings(&self, count: usize) {
        let waiting = async {
            while self.script.lock().unwrap().finished_listings < count {
                tokio::task::yield_now().await;
            }
        };
        in_time(waiting).await;
        self.script.lock().unwrap().finished_listings -= count;
    }

    fn requests(&self) -> Vec<String> {
        std::mem::take(&mut self.script.lock().unwrap().requests)
    }

    /// Asks for the latest or the given version, and tells whether any entry of the
    /// log was read for it.
    async fn reads(&self, version: Option<u64>) -> bool {
        self.requests();
        self.loose.snapshot(version).await.unwrap().unwrap();
        !self.entries().is_empty()
    }

    /// The entries of the log that were read, by version.
    fn entries(&self) -> Vec<u64> {
        let requests = self.requests();
        let read = requests.iter().filter(|one| one.starts_with("GET "));
        let names = read.filter_map(|one| one.split_once("_delta_log/")?.1.strip_suffix(".json"));
        let mut entries: Vec<u64> = names.filter_map(|name| name.parse().ok()).collect();
        entries.sort_unstable();
        entries
    }
}

/// Fails instead of waiting forever for what does not come.
async fn in_time<T>(waiting: impl Future<Output = T>) -> T {
    let limit = std::time::Duration::from_secs(60);
    let waited = tokio::time::timeout(limit, waiting).await;
    waited.expect("what the test waits for does not come")
}

/// Publishes ten keys from `start` on and returns the version.
async fn extend(world: &World, publisher: &mut Publisher<i64>, start: i64) -> u64 {
    extend_through(&world.storage, publisher, start).await
}

async fn extend_through(storage: &Storage, publisher: &mut Publisher<i64>, start: i64) -> u64 {
    let id = attempt(publisher, start.unsigned_abs() + 1);
    let keys = (start, start + 9);
    let batch = keyed(keys.0..=keys.1);
    let definition: DatasetDefinition = definition("A");
    let submission = submit(storage, &definition, id, "p", keys, &batch).await;
    publish_one(publisher, submission).await;
    publisher.snapshot().version()
}

async fn filled(files: i64) -> (World, Publisher<i64>, u64) {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    for file in 0..files {
        extend(&world, &mut publisher, file * 10).await;
    }
    let version = publisher.snapshot().version();
    (world, publisher, version)
}

async fn all_keys(snapshot: &Snapshot<i64>, last: i64) -> Vec<i64> {
    let request = ScanRequest::new(range(0, last), Requirement::partitions(["p"]));
    keys_of(&snapshot.scan(request).unwrap().collect().await.unwrap())
}

/// Checks that a snapshot is what a process that knows nothing finds.
async fn assert_like_fresh(world: &World, snapshot: &Snapshot<i64>, version: Option<u64>) {
    let fresh = World::reopen(world, "team", "fresh");
    let fresh = History::<i64>::new(&fresh, *snapshot.stream()).without_pins();
    let fresh = fresh.snapshot(version).await.unwrap().unwrap();
    let state = |snapshot: &Snapshot<i64>| {
        let files = snapshot.files().iter().map(|file| format!("{file:?}"));
        let mut files: Vec<_> = files.collect();
        files.sort();
        (
            (snapshot.version(), snapshot.table_id().to_owned(), files),
            format!("{:?}", snapshot.coverage_records()),
            format!("{:?}", snapshot.descriptor()),
        )
    };
    assert_eq!(state(snapshot), state(&fresh));
}

async fn maintain(publisher: &mut Publisher<i64>) -> usize {
    let config = MaintenanceConfig {
        min_small_files: 2,
        ..MaintenanceConfig::default()
    };
    let publish = PublishConfig::default();
    let options = VacuumOptions::default();
    let report = publisher.maintain(&publish, &config, 1000, &options).await;
    report.unwrap().vacuum.deleted.len()
}

fn is_unavailable<T>(result: &perper_delta::Result<T>) -> bool {
    matches!(result, Err(Error::VersionUnavailable { .. }))
}

#[tokio::test]
async fn the_log_of_a_fixed_version_is_read_once() {
    let (world, _publisher, version) = filled(5).await;
    let loaded = LoadedVersions::new(ENOUGH);
    let first = Client::new(&world, "team", &loaded);
    first.loose.snapshot(Some(version)).await.unwrap().unwrap();
    let entries = first.entries();
    assert!((0..=version).all(|entry| entries.contains(&entry)));

    // The next reads list the files of the table and do nothing else, also
    // through a storage that was opened anew.
    let second = Client::new(&world, "team", &loaded);
    for client in [&first, &second, &second] {
        let found = client.loose.snapshot(Some(version)).await.unwrap().unwrap();
        let requests = client.requests();
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert!(requests[0].starts_with("LIST "), "{requests:?}");
        assert_like_fresh(&world, &found, Some(version)).await;
        assert_eq!(all_keys(&found, 49).await, Vec::from_iter(0..=49));
        client.requests();
    }
    let active = second.loose.active_pins().await.unwrap();
    assert_eq!(active, Vec::<u64>::new());
    // Entry 0 tells the pin which table it is.
    let pinned = second.pinning.snapshot(Some(version)).await;
    assert_like_fresh(&world, &pinned.unwrap().unwrap(), Some(version)).await;
    assert_eq!(second.entries(), [0]);
}

#[tokio::test]
async fn other_places_and_scopes_are_not_mixed() {
    let (world, _one, version) = filled(3).await;
    let (elsewhere, _two, same_version) = filled(3).await;
    assert_eq!(version, same_version);
    let loaded = LoadedVersions::new(ENOUGH);
    let here = Client::new(&world, "team", &loaded);
    let here = here.loose.snapshot(Some(version)).await.unwrap().unwrap();
    for (world, scope) in [(&world, "others"), (&elsewhere, "team")] {
        let client = Client::new(world, scope, &loaded);
        let found = client.loose.snapshot(Some(version)).await.unwrap().unwrap();
        assert!(client.entries().contains(&version), "{scope}");
        assert_eq!(found.table_id() == here.table_id(), scope == "others");
        assert_like_fresh(world, &found, Some(version)).await;
    }
}

fn link_all(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            link_all(&entry.path(), &target);
        } else {
            std::fs::hard_link(entry.path(), target).unwrap();
        }
    }
}

/// A copy has the same table with the same entity tags, until each goes on.
#[tokio::test]
async fn a_copied_store_is_not_taken_for_the_original() {
    let (world, mut publisher, version) = filled(3).await;
    let copy = World::new();
    let stream = definition("A").stream();
    let table = |world: &World| format!("/{}", world.storage.layout().table(&stream));
    link_all(table(&world).as_ref(), table(&copy).as_ref());
    let version = version + 1;
    assert_eq!(extend(&world, &mut publisher, 30).await, version);
    let other = copy.publisher(&definition("A")).await;
    assert_eq!(other.snapshot().version(), version);

    let loaded = LoadedVersions::new(ENOUGH);
    for (world, last) in [(&world, 39), (&copy, 29), (&world, 39)] {
        let client = Client::new(world, "team", &loaded);
        for version in [Some(version), None] {
            let found = client.loose.snapshot(version).await.unwrap().unwrap();
            assert_like_fresh(world, &found, version).await;
            assert_eq!(all_keys(&found, last).await, Vec::from_iter(0..=last));
        }
    }
}

#[tokio::test]
async fn the_latest_version_is_always_asked_for_and_only_newer_entries_are_read() {
    let (world, mut publisher, old) = filled(3).await;
    let loaded = LoadedVersions::new(ENOUGH);
    let client = Client::new(&world, "team", &loaded);
    // delta-rs reads every newer entry twice.
    let latest = async || client.loose.snapshot(None).await.unwrap().unwrap();
    assert_eq!(latest().await.version(), old);
    client.requests();
    assert_eq!(latest().await.version(), old);
    let requests = client.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].starts_with("LIST "), "{requests:?}");

    // Somebody else publishes, and then merges the files.
    let new = extend(&world, &mut publisher, 30).await;
    let found = latest().await;
    assert_eq!((found.version(), client.entries()), (new, vec![new, new]));
    assert_like_fresh(&world, &found, None).await;
    client.loose.snapshot(Some(new)).await.unwrap().unwrap();
    assert!(client.entries().is_empty());
    maintain(&mut publisher).await;
    let merged = latest().await;
    assert!(merged.version() > new && merged.files().len() < found.files().len());
    assert_like_fresh(&world, &merged, None).await;
    assert_eq!(all_keys(&merged, 39).await, Vec::from_iter(0..=39));
    let pinned = client.pinning.snapshot(None).await.unwrap().unwrap();
    assert_like_fresh(&world, &pinned, None).await;

    // The version before it is still the same one.
    let before = client.loose.snapshot(Some(new)).await.unwrap().unwrap();
    assert_like_fresh(&world, &before, Some(new)).await;
    assert_eq!(all_keys(&before, 39).await, Vec::from_iter(0..=39));

    // Versions that nobody has asked for by number do not pile up.
    let polled = LoadedVersions::new(ENOUGH);
    let poller = Client::new(&world, "team", &polled);
    for start in [40, 50, 60] {
        extend(&world, &mut publisher, start).await;
        poller.loose.snapshot(None).await.unwrap().unwrap();
    }
    let once = LoadedVersions::new(ENOUGH);
    let once_only = Client::new(&world, "team", &once);
    once_only.loose.snapshot(None).await.unwrap().unwrap();
    assert_eq!(polled.bytes(), once.bytes());
}

#[tokio::test]
async fn a_version_whose_files_were_cleaned_up_is_an_error() {
    let (world, mut publisher, old) = filled(3).await;
    let loaded = LoadedVersions::new(ENOUGH);
    let client = Client::new(&world, "team", &loaded);
    let known = client.loose.snapshot(Some(old)).await.unwrap().unwrap();
    // The cache has copies of all its files from now on.
    assert_eq!(all_keys(&known, 29).await, Vec::from_iter(0..=29));
    maintain(&mut publisher).await;
    world.advance_secs(8 * 24 * 60 * 60);
    assert!(maintain(&mut publisher).await > 0);

    client.requests();
    for _ in 0..2 {
        assert!(is_unavailable(&client.loose.snapshot(Some(old)).await));
        assert_eq!(client.requests().len(), 1);
    }
    assert!(is_unavailable(&client.pinning.snapshot(Some(old)).await));
    assert!(is_unavailable(&client.loose.snapshot(Some(old)).await));
    let latest = client.loose.snapshot(None).await.unwrap().unwrap();
    assert_eq!(all_keys(&latest, 29).await, Vec::from_iter(0..=29));
}

#[tokio::test]
async fn a_table_that_was_created_anew_is_loaded_from_its_start() {
    // The new log is shorter than the old one, as long, and longer.
    for files in [0, 1, 3, 5] {
        for pins in [false, true] {
            let (world, publisher, old) = filled(3).await;
            let loaded = LoadedVersions::new(ENOUGH);
            let client = Client::new(&world, "team", &loaded);
            let history = if pins { &client.pinning } else { &client.loose };
            // Version 0 has no files whose absence could tell anything.
            for version in 0..=old {
                history.snapshot(Some(version)).await.unwrap().unwrap();
            }
            let old_table = history.snapshot(None).await.unwrap().unwrap();
            let old_table = old_table.table_id().to_owned();
            drop(publisher);

            let table = world.storage.layout().table(&definition("A").stream());
            std::fs::remove_dir_all(format!("/{table}")).unwrap();
            let remembering = Client::new(&world, "team", &loaded);
            let remembering = if pins {
                remembering.pinning
            } else {
                remembering.loose
            };
            if files == 1 {
                // While there is no table at all.
                assert!(remembering.snapshot(None).await.unwrap().is_none());
                assert!(is_unavailable(&remembering.snapshot(Some(old)).await));
            }
            let mut publisher = world.publisher(&definition("A")).await;
            for file in 0..files {
                extend(&world, &mut publisher, file * 10).await;
            }
            let last = publisher.snapshot().version();
            // The first question after the change can be any of them.
            for version in (0..=last).chain([0]) {
                let found = history.snapshot(Some(version)).await.unwrap().unwrap();
                assert_ne!(found.table_id(), old_table);
                assert_like_fresh(&world, &found, Some(version)).await;
            }
            for version in last + 1..=old {
                let gone = history.snapshot(Some(version)).await;
                assert!(is_unavailable(&gone), "{files} {pins} {version}");
            }
            let found = remembering.snapshot(None).await.unwrap().unwrap();
            assert_like_fresh(&world, &found, None).await;
        }
    }
}

#[tokio::test]
async fn only_the_latest_version_keeps_what_a_newer_one_needs() {
    let (world, mut publisher, version) = filled(3).await;
    let loaded = LoadedVersions::new(ENOUGH);
    let client = Client::new(&world, "team", &loaded);
    let read = async |version| client.loose.snapshot(version).await.unwrap().unwrap();
    read(Some(version)).await;
    let alone = loaded.bytes();

    // While it is the latest one, it answers that question too.
    client.requests();
    assert_like_fresh(&world, &read(None).await, None).await;
    assert!(client.entries().is_empty());
    assert_eq!(loaded.bytes(), alone);

    // The first newer one needs the whole log, the next one does not.
    extend(&world, &mut publisher, 30).await;
    assert_like_fresh(&world, &read(None).await, None).await;
    assert!(client.entries().contains(&1));
    assert!(loaded.bytes() > 2 * alone);
    let new = extend(&world, &mut publisher, 40).await;
    assert_eq!(read(None).await.version(), new);
    assert_eq!(client.entries(), [new, new]);

    // Both that were asked for stay known.
    let both = loaded.bytes();
    for known in [version, new] {
        assert_like_fresh(&world, &read(Some(known)).await, Some(known)).await;
    }
    assert!(client.entries().is_empty());
    let only_new = LoadedVersions::new(ENOUGH);
    let other = Client::new(&world, "team", &only_new);
    other.loose.snapshot(None).await.unwrap().unwrap();
    assert_eq!(both, alone + only_new.bytes());
}

/// Publishing, merging and deleting never go by what the process remembers.
#[tokio::test]
async fn whoever_writes_asks_the_store_for_the_latest_version() {
    let definition: DatasetDefinition = definition("A");
    for (is_new_table, cleans) in [(false, true), (false, false), (true, true), (true, false)] {
        let (world, mut other, known) = filled(3).await;
        let loaded = LoadedVersions::new(ENOUGH);
        let config = world.config("team", "own");
        let (own, _) = open_recorded(&config, world.clock.clone());
        let own = own.remembering(loaded.clone()).unwrap();
        let history = History::<i64>::new(&own, definition.stream()).without_pins();
        for version in [None, Some(known)] {
            history.snapshot(version).await.unwrap().unwrap();
        }
        assert!(loaded.bytes() > 0);

        // Another process publishes. In a new table it had the known version too.
        if is_new_table {
            let table = world.storage.layout().table(&definition.stream());
            std::fs::remove_dir_all(format!("/{table}")).unwrap();
            other = world.publisher(&definition).await;
            for file in 0..3 {
                extend(&world, &mut other, file * 10).await;
            }
            assert_eq!(other.snapshot().version(), known);
        }
        let last = extend(&world, &mut other, 30).await;

        // By now every file that the latest version does not name can be deleted.
        let long = 90 * 24 * 60 * 60;
        world.advance_secs(long);
        let mut publisher = acquire(&own, &definition).await;
        assert!(publisher.snapshot().version() > last);
        let mut end = 39;
        if cleans {
            maintain(&mut publisher).await;
            world.advance_secs(long);
            assert!(maintain(&mut publisher).await > 0);
        } else {
            extend_through(&own, &mut publisher, 40).await;
            end = 49;
        }
        let fresh = World::reopen(&world, "team", "fresh");
        let fresh = History::<i64>::new(&fresh, definition.stream()).without_pins();
        let fresh = fresh.snapshot(None).await.unwrap().unwrap();
        assert_eq!(fresh.table_id(), other.snapshot().table_id());
        assert_eq!(all_keys(&fresh, end).await, Vec::from_iter(0..=end));
        let found = history.snapshot(None).await.unwrap().unwrap();
        assert_like_fresh(&world, &found, None).await;
    }
}

#[tokio::test]
async fn the_latest_version_of_a_table_that_was_created_anew_is_its_own() {
    for files in [0, 1, 3, 5] {
        let (world, publisher, _) = filled(3).await;
        let loaded = LoadedVersions::new(ENOUGH);
        let client = Client::new(&world, "team", &loaded);
        client.loose.snapshot(None).await.unwrap().unwrap();
        drop(publisher);
        let table = world.storage.layout().table(&definition("A").stream());
        std::fs::remove_dir_all(format!("/{table}")).unwrap();
        let mut publisher = world.publisher(&definition("A")).await;
        for file in 0..files {
            extend(&world, &mut publisher, file * 10).await;
        }
        for _ in 0..2 {
            let found = client.loose.snapshot(None).await.unwrap().unwrap();
            assert_like_fresh(&world, &found, None).await;
        }
        // The new one is remembered in place of the old one.
        client.requests();
        client.loose.snapshot(None).await.unwrap().unwrap();
        assert!(client.requests().len() <= 3);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn readers_at_the_same_time_read_the_log_once() {
    let (world, _publisher, version) = filled(4).await;
    for version in [Some(version), None] {
        let alone = Client::new(&world, "team", &LoadedVersions::new(ENOUGH));
        alone.loose.snapshot(version).await.unwrap().unwrap();
        let loaded = LoadedVersions::new(ENOUGH);
        let client = Client::new(&world, "team", &loaded);
        let readers: Vec<_> = (0..8)
            .map(|_| {
                let history = client.loose.clone();
                tokio::spawn(async move { history.snapshot(version).await })
            })
            .collect();
        for reader in readers {
            let found = reader.await.unwrap().unwrap().unwrap();
            assert_like_fresh(&world, &found, version).await;
        }
        assert_eq!(client.entries(), alone.entries(), "{version:?}");
    }
}

/// Each would make a state of its own from the newer entries.
#[tokio::test(flavor = "multi_thread")]
async fn readers_at_the_same_time_read_newer_entries_once() {
    let (world, mut publisher, _) = filled(4).await;
    let client = Client::new(&world, "team", &LoadedVersions::new(ENOUGH));
    client.loose.snapshot(None).await.unwrap().unwrap();
    let new = extend(&world, &mut publisher, 40).await;
    client.requests();
    client.script.lock().unwrap().finished_listings = 0;

    // All have found the newer entry before one of them may read it.
    let [_, go_on] = client.pause_at(new);
    let readers: Vec<_> = (0..8)
        .map(|_| {
            let history = client.loose.clone();
            tokio::spawn(async move { history.snapshot(None).await })
        })
        .collect();
    client.finished_listings(8).await;
    go_on.notify_one();
    for reader in readers {
        let found = reader.await.unwrap().unwrap().unwrap();
        assert_like_fresh(&world, &found, None).await;
    }
    assert_eq!(client.entries(), [new, new]);
}

/// It may not go back to its own listing, which is older than what is known then.
#[tokio::test(flavor = "multi_thread")]
async fn a_reader_finds_a_version_that_was_published_while_it_waited() {
    let (world, mut publisher, _) = filled(4).await;
    let loaded = LoadedVersions::new(ENOUGH);
    let [first, second, third] = [(); 3].map(|()| Client::new(&world, "team", &loaded));
    first.loose.snapshot(None).await.unwrap().unwrap();
    let new = extend(&world, &mut publisher, 40).await;

    let [reached, go_on] = first.pause_at(new);
    let read = |client: &Client| {
        let history = client.loose.clone();
        tokio::spawn(async move { history.snapshot(None).await })
    };
    let one = read(&first);
    in_time(reached.notified()).await;
    let other = read(&second);
    second.finished_listings(1).await;
    let newest = extend(&world, &mut publisher, 50).await;
    let found = third.loose.snapshot(Some(newest)).await.unwrap().unwrap();
    assert_eq!(found.version(), newest);
    go_on.notify_one();

    assert!(one.await.unwrap().unwrap().unwrap().version() >= new);
    let found = other.await.unwrap().unwrap().unwrap();
    assert_eq!(found.version(), newest);
    assert_like_fresh(&world, &found, None).await;
    // It has listed the log once more, and read nothing of it again.
    let requests = second.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(requests.iter().all(|one| one.starts_with("LIST ")));
}

/// A fixed version does not keep what leads to a newer one, so those who ask
/// for the latest one after it wait for one another too.
#[tokio::test(flavor = "multi_thread")]
async fn after_a_fixed_version_the_log_is_read_once_for_all_who_ask_for_the_latest() {
    let (world, mut publisher, version) = filled(3).await;
    let client = Client::new(&world, "team", &LoadedVersions::new(ENOUGH));
    client.loose.snapshot(Some(version)).await.unwrap().unwrap();
    let new = extend(&world, &mut publisher, 30).await;
    let alone = Client::new(&world, "team", &LoadedVersions::new(ENOUGH));
    alone.loose.snapshot(None).await.unwrap().unwrap();
    client.requests();
    let readers: Vec<_> = (0..8)
        .map(|_| {
            let history = client.loose.clone();
            tokio::spawn(async move { history.snapshot(None).await })
        })
        .collect();
    for reader in readers {
        let found = reader.await.unwrap().unwrap().unwrap();
        assert_eq!(found.version(), new);
        assert_like_fresh(&world, &found, None).await;
    }
    assert_eq!(client.entries(), alone.entries());
}

#[tokio::test]
async fn a_reader_that_gives_up_or_fails_leaves_nothing_behind() {
    let (world, mut publisher, version) = filled(4).await;
    for version in [Some(version), None] {
        let loaded = LoadedVersions::new(ENOUGH);
        let client = Client::new(&world, "team", &loaded);
        let read = || {
            let history = client.loose.clone();
            tokio::spawn(async move { history.snapshot(version).await })
        };
        // The one that loads is cancelled in the middle, another one waits.
        let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let pause = Fault::Pause {
            reached: Arc::clone(&reached),
            go_on: Arc::clone(&go_on),
        };
        let entry = format!("_delta_log/{:020}.json", 0);
        let mut faults = vec![(entry, pause)];
        client
            .script
            .lock()
            .unwrap()
            .read_faults
            .append(&mut faults);
        let first = read();
        reached.notified().await;
        let second = read();
        tokio::task::yield_now().await;
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        go_on.notify_one();
        let found = second.await.unwrap().unwrap().unwrap();
        assert_like_fresh(&world, &found, version).await;

        // An error of the store is told to its reader and to nobody else.
        for text in ["_delta_log/*3.json", ".parquet"] {
            loaded.clear();
            // Copies of the service files would make a download needless.
            let _ = std::fs::remove_dir_all(world.directory.path().join("reader"));
            let fault = (text.to_owned(), Fault::Refuse);
            client.script.lock().unwrap().read_faults.push(fault);
            assert!(read().await.unwrap().is_err(), "{text}");
            assert_eq!(loaded.bytes(), 0, "{text}");
            let found = read().await.unwrap().unwrap().unwrap();
            assert_like_fresh(&world, &found, version).await;
        }
        // Also when something is known already.
        if version.is_none() {
            let new = extend(&world, &mut publisher, 40).await;
            let fault = (format!("_delta_log/{new:020}.json"), Fault::Refuse);
            client.script.lock().unwrap().read_faults.push(fault);
            assert!(read().await.unwrap().is_err());
            let found = read().await.unwrap().unwrap().unwrap();
            assert_like_fresh(&world, &found, version).await;
        }
    }
}

fn table_of(world: &World) -> std::path::PathBuf {
    let table = world.storage.layout().table(&definition("A").stream());
    format!("/{table}").into()
}

fn entry_of(world: &World, version: u64) -> std::path::PathBuf {
    table_of(world).join(format!("_delta_log/{version:020}.json"))
}

/// Makes everything that is in one folder the same in the other one.
fn replace_all(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let (source, name) = (entry.as_ref().unwrap().path(), entry.unwrap().file_name());
        let target = to.join(name);
        if source.is_dir() {
            replace_all(&source, &target);
        } else if std::fs::read(&target).ok() != Some(std::fs::read(&source).unwrap()) {
            let _ = std::fs::remove_file(&target);
            std::fs::copy(&source, &target).unwrap();
        }
    }
}

/// The table keeps its id and its first entries. Only the later ones are others.
#[tokio::test]
async fn a_version_whose_own_entry_was_replaced_is_loaded_anew() {
    for pins in [false, true] {
        for is_latest in [false, true] {
            let (world, publisher, _) = filled(1).await;
            drop(publisher);
            let copy = World::new();
            replace_all(&table_of(&world), &table_of(&copy));
            let mut versions = Vec::new();
            for (world, start) in [(&world, 10), (&copy, 20)] {
                let mut publisher = world.publisher(&definition("A")).await;
                versions.push(extend(world, &mut publisher, start).await);
            }
            let version = versions[0];
            assert_eq!(versions, [version; 2]);

            let loaded = LoadedVersions::new(ENOUGH);
            let client = Client::new(&world, "team", &loaded);
            let history = if pins { &client.pinning } else { &client.loose };
            let asked = (!is_latest).then_some(version);
            let old = history.snapshot(asked).await.unwrap().unwrap();
            assert_eq!(all_keys(&old, 19).await, Vec::from_iter(0..=19));
            replace_all(&table_of(&copy), &table_of(&world));
            let found = history.snapshot(asked).await.unwrap().unwrap();
            assert_eq!(found.table_id(), old.table_id());
            assert_ne!(format!("{:?}", found.files()), format!("{:?}", old.files()));
            assert_like_fresh(&world, &found, asked).await;
        }
    }
}

/// A copy that was put back only in part: the entry of the version is the same,
/// and one before it is not.
#[tokio::test]
async fn a_version_with_another_entry_before_its_own_is_loaded_anew() {
    for pins in [false, true] {
        for is_latest in [false, true] {
            let (world, publisher, _) = filled(1).await;
            drop(publisher);
            let copy = World::new();
            replace_all(&table_of(&world), &table_of(&copy));
            let mut publisher = world.publisher(&definition("A")).await;
            let replaced = extend(&world, &mut publisher, 10).await;
            let version = extend(&world, &mut publisher, 30).await;
            drop(publisher);
            let mut other = copy.publisher(&definition("A")).await;
            assert_eq!(extend(&copy, &mut other, 20).await, replaced);

            let client = Client::new(&world, "team", &LoadedVersions::new(ENOUGH));
            let history = if pins { &client.pinning } else { &client.loose };
            let asked = (!is_latest).then_some(version);
            let old = history.snapshot(asked).await.unwrap().unwrap();
            assert_eq!(old.version(), version);
            let own = std::fs::read(entry_of(&world, version)).unwrap();
            replace_all(&table_of(&copy), &table_of(&world));
            assert_eq!(std::fs::read(entry_of(&world, version)).unwrap(), own);
            let found = history.snapshot(asked).await.unwrap().unwrap();
            assert_ne!(format!("{:?}", found.files()), format!("{:?}", old.files()));
            assert_like_fresh(&world, &found, asked).await;
        }
    }
}

/// A cleaning of the log that broke off. A new process cannot load the version.
#[tokio::test]
async fn a_version_without_the_first_entries_is_an_error_until_a_checkpoint_has_them() {
    for pins in [false, true] {
        let (world, mut publisher, version) = filled(3).await;
        let loaded = LoadedVersions::new(ENOUGH);
        let client = Client::new(&world, "team", &loaded);
        let history = if pins { &client.pinning } else { &client.loose };
        history.snapshot(Some(version)).await.unwrap().unwrap();
        let last = extend(&world, &mut publisher, 30).await;
        history.snapshot(Some(last)).await.unwrap().unwrap();
        assert_eq!(publisher.checkpoint(1).await.unwrap(), Some(last));
        for gone in 0..version {
            std::fs::remove_file(entry_of(&world, gone)).unwrap();
        }
        assert!(is_unavailable(&history.snapshot(Some(version)).await));
        for asked in [Some(last), None] {
            let found = history.snapshot(asked).await.unwrap().unwrap();
            assert_like_fresh(&world, &found, asked).await;
        }
        // What the checkpoint leads to is remembered again.
        client.requests();
        history.snapshot(Some(last)).await.unwrap().unwrap();
        let requests = client.requests();
        assert!(pins || requests.len() == 1, "{requests:?}");
    }
}

/// Only what the checkpoint is a part of, and only once.
#[tokio::test]
async fn a_new_checkpoint_loads_its_version_once_anew() {
    for pins in [false, true] {
        for is_latest_first in [false, true] {
            let (world, mut publisher, version) = filled(3).await;
            let client = Client::new(&world, "team", &LoadedVersions::new(ENOUGH));
            let history = if pins { &client.pinning } else { &client.loose };
            let last = extend(&world, &mut publisher, 30).await;
            let mut questions = [Some(last), None];
            if is_latest_first {
                questions.reverse();
            }
            let questions = [questions[0], Some(version), questions[1], questions[0]];
            for asked in questions {
                history.snapshot(asked).await.unwrap().unwrap();
            }
            assert_eq!(publisher.checkpoint(1).await.unwrap(), Some(last));
            client.requests();
            let mut loads = Vec::new();
            for asked in questions {
                let found = history.snapshot(asked).await.unwrap().unwrap();
                let mut requests = client.requests();
                // A pin looks into the first entry for the id of the table.
                requests.retain(|one| one.starts_with("GET ") && one.contains("_delta_log/"));
                requests.retain(|one| !one.ends_with(&format!("{:020}.json", 0)));
                loads.push(!requests.is_empty());
                assert_like_fresh(&world, &found, asked).await;
            }
            assert_eq!(
                loads,
                [true, false, false, false],
                "{pins} {is_latest_first}"
            );
        }
    }
}

/// How the checkpoint that a version is read from becomes another one.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    /// The entries before it are gone.
    Replaced,
    /// The same, and folders of the log have copies of the old one.
    ReplacedBesideCopies,
    /// The entries before it are gone, and now it is as well.
    Deleted,
    /// The entries before it are gone, and it has a name now that is not read.
    Renamed,
    /// All entries are there, and it was a wrong one while it was read.
    Repaired,
    /// The same, and the log has a copy of the wrong one under a short number.
    RepairedBesideCopy,
    /// All entries are there, and two objects of its name swap their contents.
    Swapped,
}

#[tokio::test]
async fn a_version_that_starts_from_another_checkpoint_is_loaded_anew() {
    use Change::{
        Deleted, Renamed, Repaired, RepairedBesideCopy, Replaced, ReplacedBesideCopies, Swapped,
    };
    let mut mistaken = Vec::new();
    for change in [
        Replaced,
        ReplacedBesideCopies,
        Deleted,
        Renamed,
        Repaired,
        RepairedBesideCopy,
        Swapped,
    ] {
        for pins in [false, true] {
            for (is_latest, goes_on) in [(false, false), (true, false), (true, true)] {
                let (world, publisher, _) = filled(1).await;
                drop(publisher);
                let copy = World::new();
                replace_all(&table_of(&world), &table_of(&copy));
                // Two histories. The other one has nothing but its checkpoint.
                let mut publishers = Vec::new();
                let mut first = 0;
                for (world, start) in [(&world, 10), (&copy, 20)] {
                    let mut publisher = world.publisher(&definition("A")).await;
                    first = extend(world, &mut publisher, start).await;
                    assert_eq!(publisher.checkpoint(1).await.unwrap(), Some(first));
                    publishers.push(publisher);
                }
                for gone in 0..=first {
                    std::fs::remove_file(entry_of(&copy, gone)).unwrap();
                    if !matches!(change, Repaired | RepairedBesideCopy | Swapped) {
                        std::fs::remove_file(entry_of(&world, gone)).unwrap();
                    }
                }
                let version = extend(&world, &mut publishers[0], 30).await;
                let newer = extend(&world, &mut publishers[0], 40).await;
                let (entry, aside) = (entry_of(&world, newer), table_of(&world).join("aside"));
                std::fs::rename(&entry, &aside).unwrap();
                let log = table_of(&world).join("_delta_log");
                let checkpoint = log.join(format!("{first:020}.checkpoint.parquet"));
                let short = log.join(format!("{first}.checkpoint.parquet"));
                let twin = log.join(format!("{first:020}.checkpoint.parquet.twin"));
                let own = std::fs::read(&checkpoint).unwrap();
                match change {
                    ReplacedBesideCopies => {
                        // A link has the same entity tag, like a copy in S3. They are
                        // many because a listing of the whole table has no order.
                        for number in 0..32 {
                            let folder = log.join(format!("backup{number}"));
                            std::fs::create_dir(&folder).unwrap();
                            let name = checkpoint.file_name().unwrap();
                            std::fs::hard_link(&checkpoint, folder.join(name)).unwrap();
                        }
                    }
                    Repaired => replace_all(&table_of(&copy), &table_of(&world)),
                    RepairedBesideCopy => {
                        replace_all(&table_of(&copy), &table_of(&world));
                        std::fs::copy(&checkpoint, &short).unwrap();
                    }
                    Swapped => {
                        replace_all(&table_of(&copy), &table_of(&world));
                        std::fs::write(&twin, &own).unwrap();
                    }
                    Replaced | Deleted | Renamed => {}
                }

                let client = Client::new(&world, "team", &LoadedVersions::new(ENOUGH));
                client.script.lock().unwrap().lists_like_s3 = true;
                let history = if pins { &client.pinning } else { &client.loose };
                let asked = (!is_latest).then_some(version);
                let old = history.snapshot(asked).await.unwrap().unwrap();
                assert_eq!(old.version(), version);

                match change {
                    Deleted => std::fs::remove_file(&checkpoint).unwrap(),
                    Renamed => std::fs::rename(&checkpoint, &short).unwrap(),
                    Repaired | RepairedBesideCopy => {
                        std::fs::remove_file(&checkpoint).unwrap();
                        std::fs::write(&checkpoint, &own).unwrap();
                    }
                    Swapped => {
                        // Each content keeps its entity tag.
                        let between = table_of(&world).join("between");
                        std::fs::rename(&checkpoint, &between).unwrap();
                        std::fs::rename(&twin, &checkpoint).unwrap();
                        std::fs::rename(&between, &twin).unwrap();
                    }
                    Replaced | ReplacedBesideCopies => {
                        replace_all(&table_of(&copy), &table_of(&world));
                    }
                }
                if goes_on {
                    std::fs::rename(&aside, &entry).unwrap();
                }
                let fresh = World::reopen(&world, "team", "fresh");
                let fresh = History::<i64>::new(&fresh, definition("A").stream()).without_pins();
                let files = |found: perper_delta::Result<Option<Snapshot<i64>>>| {
                    let found = found.ok()?.unwrap();
                    let mut files =
                        Vec::from_iter(found.files().iter().map(|one| format!("{one:?}")));
                    files.sort();
                    Some((found.version(), files))
                };
                let expected = files(fresh.snapshot(asked).await);
                assert_eq!(expected.is_none(), matches!(change, Deleted | Renamed));
                assert_ne!(expected, files(Ok(Some(old))));
                if files(history.snapshot(asked).await) != expected {
                    mistaken.push((change, pins, is_latest, goes_on));
                }
            }
        }
    }
    assert_eq!(mistaken, []);
}

/// Nothing tells which of two objects of one name a reader gets.
#[tokio::test]
async fn a_version_with_a_name_that_is_listed_twice_is_forgotten() {
    for pins in [false, true] {
        for (is_latest, goes_on) in [(false, false), (true, false), (true, true)] {
            let (world, mut publisher, version) = filled(2).await;
            let loaded = LoadedVersions::new(ENOUGH);
            let client = Client::new(&world, "team", &loaded);
            client.script.lock().unwrap().lists_like_s3 = true;
            let history = if pins { &client.pinning } else { &client.loose };
            let asked = (!is_latest).then_some(version);
            history.snapshot(asked).await.unwrap().unwrap();
            assert!(loaded.bytes() > 0);

            // A link has the same entity tag.
            let entry = entry_of(&world, version);
            let twin = entry.with_extension("json.twin");
            std::fs::hard_link(&entry, &twin).unwrap();
            if goes_on {
                extend(&world, &mut publisher, 30).await;
            }
            for _ in 0..2 {
                let found = history.snapshot(asked).await.unwrap().unwrap();
                assert_like_fresh(&world, &found, asked).await;
                assert_eq!(loaded.bytes(), 0, "{pins} {is_latest} {goes_on}");
            }
            std::fs::remove_file(&twin).unwrap();
            history.snapshot(asked).await.unwrap().unwrap();
            assert!(loaded.bytes() > 0);
        }
    }
}

/// What was read before the change is not taken for what the store has after it.
#[tokio::test]
async fn a_table_that_is_replaced_while_it_is_read_is_not_mistaken_for_the_new_one() {
    for is_known in [false, true] {
        for is_latest in [false, true] {
            let (world, publisher, first) = filled(1).await;
            drop(publisher);
            let copy = World::new();
            replace_all(&table_of(&world), &table_of(&copy));
            let client = Client::new(&world, "team", &LoadedVersions::new(ENOUGH));
            if is_known {
                client.loose.snapshot(None).await.unwrap().unwrap();
            }
            let mut version = first;
            for (world, start) in [(&world, 10), (&copy, 20)] {
                let mut publisher = world.publisher(&definition("A")).await;
                version = extend(world, &mut publisher, start).await;
            }
            if is_known {
                // Also the entry that the reader knows is another one then.
                let entry = entry_of(&copy, first);
                let mut text = std::fs::read_to_string(&entry).unwrap();
                text.push('\n');
                std::fs::write(&entry, text).unwrap();
            }

            // The log was read by the time its new service file is.
            let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
            let pause = Fault::Pause {
                reached: Arc::clone(&reached),
                go_on: Arc::clone(&go_on),
            };
            let faults = &client.script;
            let fault = (".parquet".to_owned(), pause);
            faults.lock().unwrap().read_faults.push(fault);
            let asked = (!is_latest).then_some(version);
            let history = client.loose.clone();
            let reader = tokio::spawn(async move { history.snapshot(asked).await });
            reached.notified().await;
            replace_all(&table_of(&copy), &table_of(&world));
            go_on.notify_one();
            let during = reader.await.unwrap().unwrap().unwrap();
            if is_known && is_latest {
                assert_like_fresh(&world, &during, asked).await;
            }
            let after = client.loose.snapshot(asked).await.unwrap().unwrap();
            assert_like_fresh(&world, &after, asked).await;
        }
    }
}

/// The files of rows stay, so only the log can tell that a version is gone.
#[tokio::test]
async fn a_version_whose_log_is_gone_is_an_error() {
    for has_checkpoint in [true, false] {
        for pins in [false, true] {
            let (world, mut publisher, version) = filled(3).await;
            let loaded = LoadedVersions::new(ENOUGH);
            let client = Client::new(&world, "team", &loaded);
            let history = if pins { &client.pinning } else { &client.loose };
            history.snapshot(Some(version)).await.unwrap().unwrap();
            if has_checkpoint {
                let last = extend(&world, &mut publisher, 30).await;
                assert_eq!(publisher.checkpoint(1).await.unwrap(), Some(last));
                for gone in 0..=version {
                    std::fs::remove_file(entry_of(&world, gone)).unwrap();
                }
            } else {
                std::fs::remove_file(entry_of(&world, version)).unwrap();
            }
            let fresh = World::reopen(&world, "team", "fresh");
            let fresh = History::<i64>::new(&fresh, definition("A").stream()).without_pins();
            assert!(is_unavailable(&fresh.snapshot(Some(version)).await));
            for _ in 0..2 {
                assert!(is_unavailable(&history.snapshot(Some(version)).await));
            }
            assert_eq!(loaded.bytes(), 0);
            if has_checkpoint {
                let latest = history.snapshot(None).await.unwrap().unwrap();
                assert_like_fresh(&world, &latest, None).await;
            }
        }
    }
}

/// Seven hundred versions must not keep the connections of as many clients.
#[tokio::test]
async fn what_is_remembered_holds_no_client() {
    let (world, _publisher, version) = filled(2).await;
    let loaded = LoadedVersions::new(ENOUGH);
    for asked in [None, Some(version), Some(version - 1)] {
        let client = Client::new(&world, "team", &loaded);
        client.loose.snapshot(asked).await.unwrap().unwrap();
        let script = Arc::clone(&client.script);
        drop(client);
        // The store of the client had the other handle.
        assert_eq!(Arc::strong_count(&script), 1, "{asked:?}");
    }
    assert!(loaded.bytes() > 0);
}

#[tokio::test]
async fn a_version_is_remembered_only_after_its_files_were_found() {
    let (world, mut publisher, version) = filled(3).await;
    // It is not the latest one, so a pin looks for its files as well.
    extend(&world, &mut publisher, 30).await;
    let fresh = World::reopen(&world, "team", "fresh");
    let fresh = History::<i64>::new(&fresh, definition("A").stream()).without_pins();
    let known = fresh.snapshot(Some(version)).await.unwrap().unwrap();
    std::fs::remove_file(table_of(&world).join(&known.files()[0].0.path)).unwrap();
    let loaded = LoadedVersions::new(ENOUGH);
    let client = Client::new(&world, "team", &loaded);
    for history in [&client.loose, &client.pinning] {
        assert!(is_unavailable(&history.snapshot(Some(version)).await));
        assert_eq!(loaded.bytes(), 0);
    }
}

#[tokio::test]
async fn what_is_remembered_has_a_limit_and_can_be_forgotten() {
    let (world, _publisher, version) = filled(6).await;
    let loaded = LoadedVersions::new(ENOUGH);
    let client = Client::new(&world, "team", &loaded);
    let read = async |client: &Client, version| {
        client.requests();
        let found = client.loose.snapshot(Some(version)).await.unwrap().unwrap();
        assert_like_fresh(&world, &found, Some(version)).await;
        !client.entries().is_empty()
    };
    assert!(read(&client, version).await);
    assert!(!read(&client, version).await);
    loaded.clear();
    assert_eq!(loaded.bytes(), 0);
    assert!(read(&client, version).await);
    let one = loaded.bytes();
    assert!(one > 0);

    // There is room for two. The one that was used last stays.
    let limit = 2 * one;
    let small = LoadedVersions::new(limit);
    let client = Client::new(&world, "team", &small);
    assert!(read(&client, version).await);
    assert!(read(&client, version - 1).await);
    assert!(!read(&client, version).await);
    assert!(read(&client, version - 2).await);
    assert!(small.bytes() <= limit);
    assert!(!read(&client, version).await);
    assert!(read(&client, version - 1).await);

    // Without room everything works as if nothing was remembered.
    let none = LoadedVersions::new(0);
    let client = Client::new(&world, "team", &none);
    assert!(read(&client, version).await && read(&client, version).await);
    assert_eq!(none.bytes(), 0);
}

/// The bytes of the latest version, and of a fixed one, which has no state.
async fn sizes(world: &World, version: u64) -> (u64, u64) {
    let size = async |asked| {
        let loaded = LoadedVersions::new(ENOUGH);
        let client = Client::new(world, "team", &loaded);
        client.loose.snapshot(asked).await.unwrap().unwrap();
        loaded.bytes()
    };
    (size(None).await, size(Some(version)).await)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_version_over_the_limit_is_read_once() {
    let (world, mut publisher, version) = filled(6).await;
    let (large, _) = sizes(&world, version).await;
    let loaded = LoadedVersions::new(large / 2);
    let client = Client::new(&world, "team", &loaded);
    let alone = Client::new(&world, "team", &LoadedVersions::new(ENOUGH));
    alone.loose.snapshot(None).await.unwrap().unwrap();

    // Also by readers that come at the same time.
    let readers: Vec<_> = (0..8)
        .map(|_| {
            let history = client.loose.clone();
            tokio::spawn(async move { history.snapshot(None).await })
        })
        .collect();
    for reader in readers {
        reader.await.unwrap().unwrap().unwrap();
    }
    assert_eq!(client.entries(), alone.entries());
    client.loose.snapshot(None).await.unwrap().unwrap();
    let requests = client.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].starts_with("LIST "), "{requests:?}");

    let new = extend(&world, &mut publisher, 60).await;
    let found = client.loose.snapshot(None).await.unwrap().unwrap();
    assert_like_fresh(&world, &found, None).await;
    assert_eq!(client.entries(), [new, new]);
    // It has taken the place of the one before it.
    assert_eq!(loaded.bytes(), sizes(&world, new).await.0);

    // Each table is told once, with the files for its rows and its service files.
    let [told] = loaded.take_large_tables()[..] else {
        panic!("not one table");
    };
    let fresh = World::reopen(&world, "team", "fresh");
    let fresh = History::<i64>::new(&fresh, definition("A").stream()).without_pins();
    let fresh = fresh.snapshot(Some(version)).await.unwrap().unwrap();
    assert_eq!((told.stream, told.bytes), (*found.stream(), large));
    assert!(told.files > fresh.files().len(), "{told:?}");
    extend(&world, &mut publisher, 70).await;
    client.loose.snapshot(None).await.unwrap().unwrap();
    loaded.clear();
    client.loose.snapshot(None).await.unwrap().unwrap();
    assert_eq!(loaded.take_large_tables(), Vec::<LargeTable>::new());
}

/// A table under another access scope is another one here.
#[tokio::test]
async fn a_version_over_the_limit_leaves_the_others_and_is_the_only_one_of_its_kind() {
    let (world, _publisher, version) = filled(12).await;
    let (large, small) = sizes(&world, version).await;
    let limit = 2 * small;
    assert!(large > limit);
    let loaded = LoadedVersions::new(limit);
    let clients =
        ["one", "two", "three", "four", "five"].map(|scope| Client::new(&world, scope, &loaded));
    let [one, two, three, four, five] = &clients;
    assert!(one.reads(Some(version)).await && two.reads(Some(version)).await);
    assert_eq!(loaded.take_large_tables().len(), 0);
    // The small ones are older, and they stay.
    assert!(three.reads(None).await);
    assert_eq!(loaded.bytes(), 2 * small + large);
    assert!(!one.reads(Some(version)).await && !two.reads(Some(version)).await);
    assert!(!three.reads(None).await);

    // Another large one takes the place of the first one and of no other.
    assert!(four.reads(None).await);
    assert_eq!(loaded.bytes(), 2 * small + large);
    assert!(!one.reads(Some(version)).await && !two.reads(Some(version)).await);
    assert!(!four.reads(None).await);
    assert!(three.reads(None).await);
    assert_eq!(loaded.take_large_tables().len(), 2);

    // The small ones still share the limit, also when the large one is older.
    assert!(!one.reads(Some(version)).await && !two.reads(Some(version)).await);
    assert!(five.reads(Some(version)).await);
    assert_eq!(loaded.bytes(), 2 * small + large);
    assert!(!three.reads(None).await);
    assert!(!two.reads(Some(version)).await && one.reads(Some(version)).await);
}

/// Without what leads to a newer one it would be within the limit.
#[tokio::test]
async fn a_version_over_the_limit_that_gives_way_takes_no_room_of_the_others() {
    let (world, mut publisher, version) = filled(12).await;
    let (large, small) = sizes(&world, version).await;
    let limit = 2 * small + small / 2;
    assert!(large > limit);
    let loaded = LoadedVersions::new(limit);
    let clients = ["one", "two", "large"].map(|scope| Client::new(&world, scope, &loaded));
    let [one, two, client] = &clients;
    assert!(one.reads(Some(version)).await && two.reads(Some(version)).await);
    // Somebody has asked for the large one by its number too.
    assert!(client.reads(None).await && !client.reads(Some(version)).await);
    extend(&world, &mut publisher, 120).await;
    assert!(client.reads(None).await);
    assert!(!one.reads(Some(version)).await && !two.reads(Some(version)).await);
    assert!(!client.reads(None).await);
}

/// Each of two tables has had such a version. Their names decide nothing.
#[tokio::test]
async fn a_version_over_the_limit_that_gave_way_is_read_once_more_when_it_is_asked_for() {
    for names in [["aaa", "zzz"], ["zzz", "aaa"]] {
        let (world, mut publisher, mut version) = filled(12).await;
        let (large, small) = sizes(&world, version).await;
        let limit = small + small / 2;
        assert!(large > limit);
        let loaded = LoadedVersions::new(limit);
        let clients = names.map(|scope| Client::new(&world, scope, &loaded));
        let mut older = Vec::new();
        for (client, start) in clients.iter().zip([120, 130]) {
            assert!(client.reads(None).await && !client.reads(Some(version)).await);
            older.push(version);
            version = extend(&world, &mut publisher, start).await;
            assert!(client.reads(None).await);
        }
        let ([one, two], [first, second]) = (&clients, [older[0], older[1]].map(Some));
        assert!(two.reads(second).await && !two.reads(second).await);
        // There is room for one of them, and the last one that was used stays, also
        // when its table goes on.
        assert!(one.reads(first).await && !one.reads(first).await);
        extend(&world, &mut publisher, 140).await;
        assert!(one.reads(None).await);
        assert!(!one.reads(first).await && two.reads(second).await);
    }
}

/// Such a version has no state, so it would be read again after each newer one.
#[tokio::test]
async fn a_fixed_version_that_is_over_the_limit_without_a_state_stays() {
    let (world, mut publisher, version) = filled(60).await;
    // That joins all files, so the latest version is a small one.
    maintain(&mut publisher).await;
    let (latest, fixed) = sizes(&world, version).await;
    let loaded = LoadedVersions::new(fixed - 1);
    assert!(latest < fixed, "{latest} and {fixed} bytes");
    let client = Client::new(&world, "team", &loaded);
    assert!(client.reads(Some(version)).await);
    client.reads(None).await;
    assert_eq!(loaded.bytes(), latest + fixed);
    assert!(!client.reads(Some(version)).await && !client.reads(None).await);
}
