//! Readers that poll for newer versions (spec §5.4).

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use perper_core::identity::{ParamMap, PublishConfig};
use perper_delta::Error;
use perper_delta::catalog::DatasetDefinition;
use perper_delta::clock::Clock as _;
use perper_delta::maintenance::{MaintenanceConfig, OptimizePlan, VacuumOptions};
use perper_delta::publisher::Publisher;
use perper_delta::reader::{History, ScanRequest};
use perper_delta::storage::Storage;
use perper_delta::table::{Requirement, Snapshot};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::common::*;

/// Publishes ten keys from `start` on.
async fn extend(
    world: &World,
    definition: &DatasetDefinition,
    publisher: &mut Publisher<i64>,
    start: i64,
) {
    let id = attempt(publisher, start.unsigned_abs() + 1);
    let keys = (start, start + 9);
    let batch = keyed(keys.0..=keys.1);
    let submission = submit(&world.storage, definition, id, "p", keys, &batch).await;
    publish_one(publisher, submission).await;
}

/// The keys of all published rows, which start at zero.
async fn all_keys(snapshot: &Snapshot<i64>, last: i64) -> Vec<i64> {
    let request = ScanRequest::new(range(0, last), Requirement::partitions(["p"]));
    let scan = snapshot.scan(request).unwrap();
    keys_of(&scan.collect().await.unwrap())
}

/// Checks that an incremental replay ends in the same state as a full one.
async fn assert_like_full(refreshed: &Snapshot<i64>, history: &History<i64>) {
    let full = history.snapshot(None).await.unwrap().unwrap();
    let state = |snapshot: &Snapshot<i64>| {
        let mut files: Vec<_> = snapshot
            .files()
            .iter()
            .map(|file| format!("{file:?}"))
            .collect();
        files.sort();
        (
            (snapshot.version(), snapshot.generation()),
            (snapshot.table_id().to_owned(), snapshot.retention()),
            files,
            format!("{:?}", snapshot.coverage_records()),
            format!("{:?}", snapshot.descriptor()),
            snapshot.facts().clone(),
        )
    };
    assert_eq!(state(refreshed), state(&full));
}

fn writes(requests: &[String]) -> Vec<&String> {
    let is_read = |request: &str| {
        ["GET ", "HEAD ", "LIST "]
            .iter()
            .any(|method| request.starts_with(method))
    };
    requests
        .iter()
        .filter(|request| !is_read(request))
        .collect()
}

#[tokio::test]
async fn a_refresh_reads_only_what_is_newer() {
    let world = World::new();
    let definition = definition("A");
    let config = world.config("team", "reader");
    let (reader, script) = open_recorded(&config, world.clock.clone());
    let take_requests = || std::mem::take(&mut script.lock().unwrap().requests);
    let history = History::<i64>::new(&reader, definition.stream()).without_pins();
    assert!(history.refresh(None).await.unwrap().is_none());

    let mut publisher = world.publisher(&definition).await;
    let empty = history.refresh(None).await.unwrap().unwrap();
    assert_eq!(empty.version(), publisher.snapshot().version());
    assert!(empty.descriptor().is_none() && empty.coverage_records().is_empty());

    extend(&world, &definition, &mut publisher, 0).await;
    extend(&world, &definition, &mut publisher, 10).await;
    let first = history.refresh(Some(&empty)).await.unwrap().unwrap();
    assert_eq!(first.version(), empty.version() + 2);
    assert_eq!(all_keys(&first, 19).await, Vec::from_iter(0..=19));
    assert_like_full(&first, &history).await;

    // Nothing is new.
    take_requests();
    let same = history.refresh(Some(&first)).await.unwrap().unwrap();
    assert_eq!(same.version(), first.version());
    let requests = take_requests();
    assert!(requests.len() <= 3, "{requests:?}");

    // Of the log, only the first and the new entry are read.
    extend(&world, &definition, &mut publisher, 20).await;
    let second = history.refresh(Some(&same)).await.unwrap().unwrap();
    assert_eq!(second.version(), first.version() + 1);
    let requests = take_requests();
    let mut entries: Vec<&str> = requests
        .iter()
        .filter(|request| request.starts_with("GET "))
        .filter_map(|request| Some(request.split_once("_delta_log/")?.1))
        .filter(|entry| *entry != "_last_checkpoint")
        .collect();
    entries.sort_unstable();
    entries.dedup();
    let entry = |version: u64| format!("{version:020}.json");
    assert_eq!(entries, [entry(0), entry(second.version())]);
    assert_eq!(all_keys(&second, 29).await, Vec::from_iter(0..=29));
    assert_eq!(all_keys(&first, 19).await, Vec::from_iter(0..=19));
    assert_like_full(&second, &history).await;

    // Merged files, a checkpoint and another owner.
    let maintenance = MaintenanceConfig {
        min_small_files: 2,
        checkpoint_interval: Some(1),
        ..MaintenanceConfig::default()
    };
    let report = publisher
        .maintain(
            &PublishConfig::default(),
            &maintenance,
            1000,
            &VacuumOptions::default(),
        )
        .await
        .unwrap();
    assert!(report.optimize.version.is_some() && report.checkpoint.is_some());
    let mut successor = world.publisher(&definition).await;
    extend(&world, &definition, &mut successor, 30).await;
    // As a task in the background of a consumer.
    let background = history.clone();
    let third = tokio::spawn(async move { background.refresh(Some(&second)).await });
    let third = third.await.unwrap().unwrap().unwrap();
    assert_eq!(third.version(), successor.snapshot().version());
    assert_eq!(third.generation(), successor.generation());
    assert_eq!(all_keys(&third, 39).await, Vec::from_iter(0..=39));
    assert_like_full(&third, &history).await;

    let requests = take_requests();
    assert!(writes(&requests).is_empty(), "{requests:?}");
}

#[tokio::test]
async fn a_refresh_moves_the_protection_to_the_new_version() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    extend(&world, &definition, &mut publisher, 0).await;

    let (reader, _) = world.reopen_with_ttl("reader", Duration::from_secs(4));
    let history = History::<i64>::new(&reader, definition.stream());
    let first = history.refresh(None).await.unwrap().unwrap();
    let old = first.version();
    assert_eq!(history.active_pins().await.unwrap(), [old]);

    // Without a newer version the protection goes on, and no lease is added.
    let same = history.refresh(Some(&first)).await.unwrap().unwrap();
    assert_eq!(same.version(), old);
    drop(first);
    reader.settle_releases().await.unwrap();
    let pin_files = || {
        let folder = reader.layout().leases(&definition.stream());
        let pins = std::fs::read_dir(format!("/{folder}/pins")).unwrap();
        Vec::from_iter(pins.map(|pin| pin.unwrap().path()))
    };
    assert_eq!(history.active_pins().await.unwrap(), [old]);
    assert_eq!(pin_files().len(), 1);

    // Each snapshot protects its own version for as long as it exists.
    extend(&world, &definition, &mut publisher, 10).await;
    let second = history.refresh(Some(&same)).await.unwrap().unwrap();
    assert_eq!(second.version(), old + 1);
    assert_eq!(all_keys(&second, 19).await, Vec::from_iter(0..=19));
    let mut pins = history.active_pins().await.unwrap();
    pins.sort_unstable();
    assert_eq!(pins, [old, old + 1]);
    drop(same);
    reader.settle_releases().await.unwrap();
    assert_eq!(history.active_pins().await.unwrap(), [old + 1]);

    // A lost protection is replaced although the version is the same.
    let lost = pin_files().remove(0);
    std::fs::remove_file(&lost).unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(pin_files().len(), 0);
    let third = history.refresh(Some(&second)).await.unwrap().unwrap();
    assert_eq!(third.version(), old + 1);
    assert_eq!(pin_files().len(), 1);
    drop(second);

    // The reader decides about the protection, not the previous snapshot.
    let unpinned = history.clone().without_pins();
    let free = unpinned.refresh(Some(&third)).await.unwrap().unwrap();
    drop(third);
    reader.settle_releases().await.unwrap();
    assert_eq!((free.version(), pin_files().len()), (old + 1, 0));
    let held = history.refresh(Some(&free)).await.unwrap().unwrap();
    assert_eq!((held.version(), pin_files().len()), (old + 1, 1));
}

#[tokio::test]
async fn a_refresh_replaces_a_lease_that_was_just_removed() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    extend(&world, &definition, &mut publisher, 0).await;
    let history = History::<i64>::new(&world.storage, definition.stream());
    let old = history.snapshot(None).await.unwrap().unwrap();
    assert_eq!(history.active_pins().await.unwrap(), [old.version()]);

    // The holder renews it much later, so it does not know yet.
    let folder = world.storage.layout().leases(&definition.stream());
    let pins = format!("/{folder}/pins");
    std::fs::remove_dir_all(&pins).unwrap();
    assert!(history.active_pins().await.unwrap().is_empty());
    let refreshed = history.refresh(Some(&old)).await.unwrap().unwrap();
    assert_eq!(refreshed.version(), old.version());
    assert_eq!(history.active_pins().await.unwrap(), [old.version()]);
    refreshed.check_files().await.unwrap();
}

/// How a reader gets a protected version.
#[derive(Clone, Copy, Debug)]
enum Reading {
    Refresh,
    Snapshot,
    Pin,
}

/// A reader that has loaded a version and is about to protect it.
struct PausedReader {
    task: JoinHandle<perper_delta::Result<()>>,
    go_on: Arc<Notify>,
}

impl PausedReader {
    async fn start(
        reading: Reading,
        reader: &Storage,
        script: &Mutex<Script>,
        previous: &Snapshot<i64>,
    ) -> Self {
        let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let pause = Fault::Pause {
            reached: Arc::clone(&reached),
            go_on: Arc::clone(&go_on),
        };
        script.lock().unwrap().faults.push(("/pins/".into(), pause));
        let (reader, previous) = (reader.clone(), previous.clone());
        let task = tokio::spawn(async move {
            let stream = *previous.stream();
            let history = History::<i64>::new(&reader, stream);
            match reading {
                Reading::Refresh => history.refresh(Some(&previous)).await.map(drop),
                Reading::Snapshot => history.snapshot(None).await.map(drop),
                Reading::Pin => reader.pin_version(&stream, None).await.map(drop),
            }
        });
        reached.notified().await;
        Self { task, go_on }
    }

    async fn finish(self) -> perper_delta::Result<()> {
        self.go_on.notify_one();
        self.task.await.unwrap()
    }
}

#[tokio::test]
async fn a_vacuum_that_is_over_before_the_protection_is_noticed() {
    for reading in [Reading::Refresh, Reading::Snapshot, Reading::Pin] {
        let world = World::new();
        let definition = definition("A");
        let stream = definition.stream();
        let mut publisher = world.publisher(&definition).await;
        extend(&world, &definition, &mut publisher, 0).await;
        let config = world.config("team", "reader");
        let (reader, script) = open_recorded(&config, world.clock.clone());
        let history = History::<i64>::new(&reader, stream);
        let previous = history.snapshot(None).await.unwrap().unwrap();
        extend(&world, &definition, &mut publisher, 10).await;
        let target = publisher.snapshot().version();

        let paused = PausedReader::start(reading, &reader, &script, &previous).await;
        let maintenance = MaintenanceConfig {
            min_small_files: 2,
            ..MaintenanceConfig::default()
        };
        let (publish, options) = (PublishConfig::default(), VacuumOptions::default());
        let report = publisher
            .maintain(&publish, &maintenance, 1000, &options)
            .await
            .unwrap();
        assert_eq!(report.optimize.version, Some(target + 1));
        world.advance_secs(7 * 24 * 60 * 60 + 1);
        let report = publisher
            .maintain(&publish, &maintenance, 1000, &options)
            .await
            .unwrap();
        assert!(!report.vacuum.deleted.is_empty());

        let result = paused.finish().await;
        assert!(
            matches!(result, Err(Error::VersionUnavailable { version, .. }) if version == target),
            "{reading:?}: {result:?}"
        );
        // It protects nothing, and the next attempt finds the latest version.
        reader.settle_releases().await.unwrap();
        let pins = history.active_pins().await.unwrap();
        assert_eq!(pins, [previous.version()]);
        let latest = history.refresh(Some(&previous)).await.unwrap().unwrap();
        assert_eq!(latest.version(), target + 1);
        latest.check_files().await.unwrap();
        previous.check_files().await.unwrap();
        assert_eq!(all_keys(&latest, 19).await, Vec::from_iter(0..=19));
    }
}

#[tokio::test]
async fn a_vacuum_is_noticed_when_a_checkpoint_has_replaced_log_entries() {
    // The entries that are gone, and whether `_last_checkpoint` is there.
    let logs: [(&[u64], bool); 4] = [
        (&[3], true),
        (&[3], false),
        (&[0, 1, 2, 3], true),
        (&[0, 1, 2, 3], false),
    ];
    for reading in [Reading::Refresh, Reading::Snapshot, Reading::Pin] {
        for (gone, has_hint) in logs {
            let case = format!("{reading:?} without {gone:?}, hint: {has_hint}");
            let world = World::new();
            let definition = definition("A");
            let stream = definition.stream();
            let mut publisher = world.publisher(&definition).await;
            extend(&world, &definition, &mut publisher, 0).await;
            let config = world.config("team", "reader");
            let (reader, script) = open_recorded(&config, world.clock.clone());
            let history = History::<i64>::new(&reader, stream);
            let previous = history.clone().without_pins();
            let previous = previous.snapshot(None).await.unwrap().unwrap();
            extend(&world, &definition, &mut publisher, 10).await;
            assert_eq!(publisher.snapshot().version(), 2);
            let paused = PausedReader::start(reading, &reader, &script, &previous).await;

            // Version 3 replaces the files of version 2, and the checkpoint of
            // version 4 replaces log entries.
            let maintenance = MaintenanceConfig {
                min_small_files: 2,
                ..MaintenanceConfig::default()
            };
            let current = publisher.snapshot().clone();
            let now = world.clock.wall_millis();
            let plan = OptimizePlan::new(&current, &PublishConfig::default(), &maintenance, now);
            let id = attempt(&publisher, 1000);
            let merged = current.prepare_optimize(&plan, id).await.unwrap();
            let (report, verified) = publisher.commit_optimize(merged).await.unwrap();
            assert_eq!(report.version, Some(3));
            extend(&world, &definition, &mut publisher, 20).await;
            assert_eq!(publisher.checkpoint(1).await.unwrap(), Some(4));
            let log = world.storage.layout().table(&stream).join("_delta_log");
            for entry in gone {
                std::fs::remove_file(format!("/{log}/{entry:020}.json")).unwrap();
            }
            if !has_hint {
                std::fs::remove_file(format!("/{log}/_last_checkpoint")).unwrap();
            }
            // Its files are still there, so it can be protected if its log is.
            let is_readable = !gone.contains(&2);
            let pin = world.storage.pin_version(&stream, Some(2)).await;
            assert_eq!(pin.is_ok(), is_readable, "{case}: {pin:?}");
            drop(pin);
            world.storage.settle_releases().await.unwrap();

            world.advance_secs(7 * 24 * 60 * 60 + 1);
            let cleaned = publisher.vacuum(&verified, &VacuumOptions::default()).await;
            assert!(!cleaned.unwrap().deleted.is_empty(), "{case}");

            let results = [
                paused.finish().await,
                history.snapshot(Some(2)).await.map(drop),
                reader.pin_version(&stream, Some(2)).await.map(drop),
            ];
            for result in results {
                assert!(
                    matches!(result, Err(Error::VersionUnavailable { version: 2, .. })),
                    "{case}: {result:?}"
                );
            }
            reader.settle_releases().await.unwrap();
            assert!(history.active_pins().await.unwrap().is_empty(), "{case}");

            // The next attempt finds the latest version.
            let latest = history.refresh(Some(&previous)).await.unwrap().unwrap();
            assert_eq!(latest.version(), 4, "{case}");
            latest.check_files().await.unwrap();
            assert_eq!(all_keys(&latest, 29).await, Vec::from_iter(0..=29));
            assert_like_full(&latest, &history).await;
        }
    }
}

#[tokio::test]
async fn a_table_that_is_replaced_before_the_protection_is_noticed() {
    for reading in [Reading::Refresh, Reading::Snapshot, Reading::Pin] {
        // The new table ends before, at or after the loaded version. Without
        // any part there is no new table. All readings share the check, so one
        // of them sees every case.
        let cases = match reading {
            Reading::Refresh => 0..=3,
            Reading::Snapshot | Reading::Pin => 1..=1,
        };
        for parts in cases {
            let world = World::new();
            let definition = definition("A");
            let mut publisher = world.publisher(&definition).await;
            extend(&world, &definition, &mut publisher, 0).await;
            let config = world.config("team", "reader");
            let (reader, script) = open_recorded(&config, world.clock.clone());
            let history = History::<i64>::new(&reader, definition.stream());
            let previous = history.snapshot(None).await.unwrap().unwrap();
            extend(&world, &definition, &mut publisher, 10).await;
            let target = publisher.snapshot().version();

            let paused = PausedReader::start(reading, &reader, &script, &previous).await;
            let table = world.storage.layout().table(&definition.stream());
            std::fs::remove_dir_all(format!("/{table}")).unwrap();
            let mut current = None;
            for part in 0..parts {
                let publisher = match &mut current {
                    Some(publisher) => publisher,
                    None => current.insert(world.publisher(&definition).await),
                };
                extend(&world, &definition, publisher, part * 10).await;
            }
            let result = paused.finish().await;
            assert!(
                matches!(result, Err(Error::VersionUnavailable { version, .. }) if version == target),
                "{reading:?} with {parts} parts: {result:?}"
            );
            reader.settle_releases().await.unwrap();
            let pins = history.active_pins().await.unwrap();
            assert_eq!(pins, [previous.version()]);

            let latest = history.refresh(Some(&previous)).await.unwrap();
            assert_eq!(latest.is_some(), current.is_some());
            if let (Some(latest), Some(current)) = (latest, current) {
                assert_eq!(latest.table_id(), current.snapshot().table_id());
                assert_eq!(latest.version(), current.snapshot().version());
                latest.check_files().await.unwrap();
            }
        }
    }
}

#[tokio::test]
async fn an_empty_table_that_disappears_before_the_protection_is_noticed() {
    for reading in [Reading::Refresh, Reading::Snapshot, Reading::Pin] {
        let world = World::new();
        let definition = definition("A");
        world.publisher(&definition).await;
        let config = world.config("team", "reader");
        let (reader, script) = open_recorded(&config, world.clock.clone());
        let history = History::<i64>::new(&reader, definition.stream());
        // Without a pin, so a refresh of the same version writes one.
        let previous = history.clone().without_pins();
        let previous = previous.snapshot(None).await.unwrap().unwrap();
        assert!(previous.files().is_empty());

        let paused = PausedReader::start(reading, &reader, &script, &previous).await;
        let table = world.storage.layout().table(&definition.stream());
        std::fs::remove_dir_all(format!("/{table}")).unwrap();
        let result = paused.finish().await;
        assert!(
            matches!(result, Err(Error::VersionUnavailable { .. })),
            "{reading:?}: {result:?}"
        );
        reader.settle_releases().await.unwrap();
        assert!(history.active_pins().await.unwrap().is_empty());
        assert!(history.refresh(Some(&previous)).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn a_table_without_its_first_log_entries_can_be_protected() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    extend(&world, &definition, &mut publisher, 0).await;
    let history = History::<i64>::new(&world.storage, definition.stream());
    let unpinned = history.clone().without_pins();
    let first = unpinned.snapshot(None).await.unwrap().unwrap();
    extend(&world, &definition, &mut publisher, 10).await;
    let version = publisher.snapshot().version();
    assert_eq!(publisher.checkpoint(1).await.unwrap(), Some(version));
    // What other Delta tools do after a checkpoint.
    let table = world.storage.layout().table(&definition.stream());
    for entry in 0..version {
        std::fs::remove_file(format!("/{table}/_delta_log/{entry:020}.json")).unwrap();
    }

    let snapshot = history.snapshot(None).await.unwrap().unwrap();
    assert_eq!(all_keys(&snapshot, 19).await, Vec::from_iter(0..=19));
    let refreshed = history.refresh(Some(&first)).await.unwrap().unwrap();
    assert_like_full(&refreshed, &history).await;
    let pin = world.storage.pin_version(&definition.stream(), None).await;
    assert_eq!(pin.unwrap().unwrap().version(), version);
}

/// Makes a file unreadable until it is dropped.
struct Unreadable(PathBuf);

impl Unreadable {
    fn new(path: PathBuf) -> Self {
        std::fs::set_permissions(&path, Permissions::from_mode(0o000)).unwrap();
        Self(path)
    }
}

impl Drop for Unreadable {
    fn drop(&mut self) {
        // The holder may have replaced or removed the file meanwhile.
        let _ = std::fs::set_permissions(&self.0, Permissions::from_mode(0o600));
    }
}

#[tokio::test]
async fn a_refresh_in_another_storage_does_not_ask_the_old_one() {
    let (old_world, new_world) = (World::new(), World::new());
    let definition = definition("A");
    for world in [&old_world, &new_world] {
        let mut publisher = world.publisher(&definition).await;
        extend(world, &definition, &mut publisher, 0).await;
    }
    let old = History::<i64>::new(&old_world.storage, definition.stream());
    let new = History::<i64>::new(&new_world.storage, definition.stream());
    let previous = old.snapshot(None).await.unwrap().unwrap();
    let folder = old_world.storage.layout().leases(&definition.stream());
    let mut pins = std::fs::read_dir(format!("/{folder}/pins")).unwrap();
    let _unreadable = Unreadable::new(pins.next().unwrap().unwrap().path());
    old_world.take_requests();

    let refreshed = new.refresh(Some(&previous)).await.unwrap().unwrap();
    assert_ne!(refreshed.table_id(), previous.table_id());
    assert_eq!(new.active_pins().await.unwrap(), [refreshed.version()]);
    let unpinned = new.clone().without_pins();
    let unpinned = unpinned.refresh(Some(&previous)).await.unwrap().unwrap();
    assert_eq!(unpinned.table_id(), refreshed.table_id());
    assert_eq!(old_world.take_requests(), Vec::<String>::new());
}

#[tokio::test]
async fn a_refresh_never_mixes_two_tables() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    for start in [0, 10, 20] {
        extend(&world, &definition, &mut publisher, start).await;
    }
    let descriptors = || async {
        let found = world.storage.list_instances(None, &ParamMap::new()).await;
        found.unwrap()
    };
    let stale = descriptors().await.remove(0);
    let history = History::<i64>::new(&world.storage, definition.stream());
    let by_stale = History::<i64>::from_descriptor(&world.storage, &stale);
    let old = history.refresh(None).await.unwrap().unwrap();
    assert!(by_stale.refresh(Some(&old)).await.unwrap().is_some());

    // A snapshot of another stream is a mistake of the caller.
    let other = History::<i64>::new(&world.storage, versioned("other", "A", "1").stream());
    assert!(matches!(
        other.refresh(Some(&old)).await,
        Err(Error::IdentityMismatch { .. })
    ));

    // The same stream in another storage.
    let elsewhere = World::new();
    let copy = History::<i64>::new(&elsewhere.storage, definition.stream());
    assert!(copy.refresh(Some(&old)).await.unwrap().is_none());
    let mut author = elsewhere.publisher(&definition).await;
    extend(&elsewhere, &definition, &mut author, 0).await;
    let found = copy.refresh(Some(&old)).await.unwrap().unwrap();
    assert_eq!(found.table_id(), author.snapshot().table_id());
    assert_eq!(all_keys(&found, 9).await, Vec::from_iter(0..=9));

    // The table is gone, and then another one is at its address.
    let table = world.storage.layout().table(&definition.stream());
    std::fs::remove_dir_all(format!("/{table}")).unwrap();
    assert!(history.refresh(Some(&old)).await.unwrap().is_none());
    let mut publisher = world.publisher(&definition).await;
    // Its log is shorter than the old one, as long, and longer.
    for start in [0, 10, 20, 30, 40] {
        extend(&world, &definition, &mut publisher, start).await;
        let new = history.refresh(Some(&old)).await.unwrap().unwrap();
        assert_eq!(new.table_id(), publisher.snapshot().table_id());
        assert_ne!(new.table_id(), old.table_id());
        assert_eq!(new.version(), publisher.snapshot().version());
        assert_eq!(
            all_keys(&new, start + 9).await,
            Vec::from_iter(0..=start + 9)
        );
        assert_like_full(&new, &history).await;
        for previous in [&old, &new] {
            assert!(matches!(
                by_stale.refresh(Some(previous)).await,
                Err(Error::IdentityMismatch { .. })
            ));
        }
    }
    assert!(publisher.snapshot().version() > old.version());
    let current = descriptors().await.remove(0);
    let by_current = History::<i64>::from_descriptor(&world.storage, &current);
    assert!(by_current.refresh(Some(&old)).await.unwrap().is_some());
}
