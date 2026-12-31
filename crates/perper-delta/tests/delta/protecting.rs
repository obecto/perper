//! What `VACUUM` spares, whoever needs it (spec §5.5).

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use futures::future::{Either, select};
use perper_core::identity::{Digest, PublishConfig};
use perper_delta::Error;
use perper_delta::catalog::DatasetDefinition;
use perper_delta::clock::SystemClock;
use perper_delta::config::StorageConfig;
use perper_delta::lease::EditionLease;
use perper_delta::maintenance::{MaintenanceConfig, OptimizeVerified, VacuumOptions, VacuumReport};
use perper_delta::publisher::{PartOutcome, Publisher};
use perper_delta::reader::{History, ScanRequest};
use perper_delta::storage::Storage;
use perper_delta::table::{Requirement, Snapshot};
use tokio::sync::Notify;

use crate::common::*;

pub const WEEK: u64 = 7 * 24 * 60 * 60;

/// A table whose two first files were merged longer ago than the retention.
/// Also returns the last version that needs them.
async fn with_expired_files(
    world: &World,
    definition: &DatasetDefinition,
) -> (Publisher<i64>, u64) {
    let mut publisher = world.publisher(definition).await;
    for start in [0, 10] {
        let id = attempt(&publisher, 1);
        let batch = keyed(start..=start + 9);
        let keys = (start, start + 9);
        let submission = submit(&world.storage, definition, id, "p", keys, &batch).await;
        publish_one(&mut publisher, submission).await;
    }
    let old = publisher.snapshot().version();
    let config = MaintenanceConfig {
        min_small_files: 2,
        ..MaintenanceConfig::default()
    };
    let publish = PublishConfig::default();
    let report = publisher
        .maintain(&publish, &config, 1000, &VacuumOptions::default())
        .await
        .unwrap();
    assert_eq!(report.optimize.files_before, 4, "data and service files");
    world.advance_secs(WEEK + 1);
    (publisher, old)
}

pub async fn vacuum(
    publisher: &mut Publisher<i64>,
    options: &VacuumOptions,
) -> perper_delta::error::Result<VacuumReport> {
    let config = MaintenanceConfig::default();
    let publish = PublishConfig::default();
    let report = publisher.maintain(&publish, &config, 1000, options).await?;
    assert_eq!(report.optimize.version, None);
    Ok(report.vacuum)
}

async fn all_rows(snapshot: &Snapshot<i64>) -> perper_delta::error::Result<Vec<i64>> {
    let request = ScanRequest::new(range(0, 19), Requirement::partitions(["p"]));
    Ok(keys_of(&snapshot.scan(request)?.collect().await?))
}

/// The leases of one kind.
pub fn leases(
    world: &World,
    definition: &DatasetDefinition,
    kind: &str,
) -> Vec<std::path::PathBuf> {
    let folder = world.storage.layout().leases(&definition.stream());
    match std::fs::read_dir(format!("/{folder}/{kind}")) {
        Ok(found) => found.map(|entry| entry.unwrap().path()).collect(),
        Err(_) => Vec::new(),
    }
}

#[tokio::test]
async fn a_snapshot_in_one_process_is_safe_from_a_vacuum_in_another() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;

    // Nothing in memory is shared between the two, and nothing is cached.
    let reader = world.reopen("team", "reader");
    let history = History::<i64>::new(&reader, definition.stream());
    let pinned = history.snapshot(Some(old)).await.unwrap().unwrap();
    let unprotected = history.clone().without_pins();
    let unprotected = unprotected.snapshot(Some(old)).await.unwrap().unwrap();
    let options = VacuumOptions::default();
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert!(report.deleted.is_empty(), "{report:?}");
    assert!(report.pinned_versions.contains(&old));
    assert_eq!(all_rows(&pinned).await.unwrap(), Vec::from_iter(0..=19));

    // A subscriber between two reads, which has not loaded anything.
    let stream = definition.stream();
    let subscriber = reader.pin_version(&stream, Some(old)).await.unwrap();
    let subscriber = subscriber.unwrap();
    assert_eq!((subscriber.version(), subscriber.lapsed()), (old, None));
    drop(pinned);
    reader.settle_releases().await.unwrap();
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert!(report.deleted.is_empty());

    // Given back, so the files go, and only a reader without a pin notices.
    std::fs::remove_dir_all(world.directory.path().join("reader")).unwrap();
    drop(subscriber);
    reader.settle_releases().await.unwrap();
    assert_eq!(leases(&world, &definition, "pins").len(), 0);
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);
    let gone = all_rows(&unprotected).await;
    assert!(matches!(gone, Err(Error::VersionUnavailable { .. })));
    let latest = history.snapshot(None).await.unwrap().unwrap();
    assert_eq!(all_rows(&latest).await.unwrap(), Vec::from_iter(0..=19));
    assert_eq!(leases(&world, &definition, "cleanups").len(), 0);
}

fn open_with_ttl(world: &World, cache: &str, lease_ttl: Duration) -> Storage {
    let config = StorageConfig {
        lease_ttl,
        ..world.config("team", cache)
    };
    Storage::open_with_clock(&config, Arc::new(SystemClock::default())).unwrap()
}

#[tokio::test]
async fn leases_are_renewed_while_the_holder_lives_and_end_with_it() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let options = VacuumOptions::default();

    let ttl = Duration::from_secs(4);
    let alive = open_with_ttl(&world, "alive", ttl);
    let history = History::<i64>::new(&alive, definition.stream());
    let held = history.snapshot(Some(old)).await.unwrap().unwrap();

    // Another process that stops without giving anything back.
    let storage = open_with_ttl(&world, "dead", ttl);
    let stream = definition.stream();
    let dead = std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let pin = runtime.block_on(storage.pin_version(&stream, Some(old)));
        runtime.shutdown_background();
        pin.unwrap().unwrap()
    });
    let dead = dead.join().unwrap();
    assert_eq!(leases(&world, &definition, "pins").len(), 2);

    tokio::time::sleep(ttl + GRACE + Duration::from_millis(500)).await;
    assert!(dead.lapsed().is_some());
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert!(report.deleted.is_empty(), "the live reader renewed its pin");
    assert_eq!(leases(&world, &definition, "pins").len(), 1);
    assert_eq!(all_rows(&held).await.unwrap(), Vec::from_iter(0..=19));

    drop(held);
    alive.settle_releases().await.unwrap();
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);
}

#[tokio::test]
async fn a_reader_that_comes_during_a_cleanup_gives_way() {
    let world = World::new();
    let definition = definition("A");
    let (publisher, old) = with_expired_files(&world, &definition).await;
    let history = History::<i64>::new(&world.storage, definition.stream());
    let snapshot = history.clone().without_pins();
    let snapshot = snapshot.snapshot(Some(old)).await.unwrap().unwrap();
    let paths: Vec<_> = snapshot.files().iter().map(|file| &file.0.path).collect();

    // What a cleanup in another process announces before it looks for pins.
    let folder = world.storage.layout().leases(&definition.stream());
    let folder = format!("/{folder}/cleanups");
    std::fs::create_dir_all(&folder).unwrap();
    let announced = serde_json::json!({"ttl_millis": 600_000, "paths": paths});
    std::fs::write(format!("{folder}/other.json"), announced.to_string()).unwrap();
    let refused = history.snapshot(Some(old)).await;
    assert!(
        matches!(refused, Err(Error::VersionUnavailable { .. })),
        "{refused:?}"
    );
    // Versions without these files are not affected.
    let latest = history.snapshot(None).await.unwrap().unwrap();
    assert_eq!(all_rows(&latest).await.unwrap(), Vec::from_iter(0..=19));

    // A lease that cannot be read may protect anything, so nothing goes.
    std::fs::write(format!("{folder}/../pins/broken.json"), "?").unwrap();
    let mut publisher = publisher;
    let failed = vacuum(&mut publisher, &VacuumOptions::default()).await;
    assert!(matches!(failed, Err(Error::Corrupt { .. })), "{failed:?}");
}

#[tokio::test]
async fn a_cancelled_commit_keeps_its_uploads_until_the_log_has_decided() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let id = attempt(&publisher, 1);
    let submission = submit(&world.storage, &definition, id, "p", (0, 9), &keyed(0..=9)).await;
    let path = submission.files[0].path.clone();
    let version = publisher.snapshot().version() + 1;
    // The caller has given up the attempt, and everything is old enough.
    let ended = VacuumOptions {
        ended_attempts: BTreeSet::from([id]),
        ..VacuumOptions::default()
    };
    world.advance_secs(2 * WEEK);

    let cancel = async |publisher: &mut Publisher<i64>| {
        let reached = Arc::new(Notify::new());
        world.fault(
            &format!("{version:020}.json"),
            Fault::Pause {
                reached: Arc::clone(&reached),
                go_on: Arc::new(Notify::new()),
            },
        );
        let publication = Box::pin(publisher.publish(vec![submission.clone()]));
        let reached = Box::pin(reached.notified());
        assert!(matches!(
            select(publication, reached).await,
            Either::Right(_)
        ));
    };
    cancel(&mut publisher).await;

    // The files were registered before the request for the version was sent.
    let registered = leases(&world, &definition, "commits");
    let [lease] = registered.as_slice() else {
        panic!("{registered:?}");
    };
    let lease = std::fs::read_to_string(lease).unwrap();
    assert!(lease.contains(&path), "{lease}");
    let waiting = vacuum(&mut publisher, &ended).await.unwrap();
    assert!(!waiting.deleted.contains(&path), "{waiting:?}");
    assert!(waiting.in_flight.contains(&path), "{waiting:?}");
    let object = world.storage.layout().table(&definition.stream());
    let object = format!("/{object}/{path}");
    assert!(std::fs::exists(&object).unwrap());

    // Repeating it settles the matter: the version exists.
    let outcome = publish_one(&mut publisher, submission.clone()).await;
    assert_eq!(outcome, PartOutcome::Published { version });
    let report = vacuum(&mut publisher, &ended).await.unwrap();
    assert!(!report.deleted.contains(&path), "{report:?}");
    assert_eq!(leases(&world, &definition, "commits").len(), 0);
    let found = read(&world.storage, &definition, "p", (0, 9), None).await;
    assert_eq!(found, keyed(0..=9));
}

#[tokio::test]
async fn a_commit_that_provably_failed_protects_nothing() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let id = attempt(&publisher, 1);
    let submission = submit(&world.storage, &definition, id, "p", (0, 9), &keyed(0..=9)).await;
    let path = submission.files[0].path.clone();
    let version = publisher.snapshot().version() + 1;
    for _ in 0..4 {
        world.fault(&format!("{version:020}.json"), Fault::Refuse);
    }
    let unknown = publisher.publish(vec![submission]).await;
    assert!(matches!(unknown, Err(Error::UnknownOutcome(_))));
    assert_eq!(leases(&world, &definition, "commits").len(), 1);
    drop(publisher);
    world.storage.settle_releases().await.unwrap();

    // The next coordinator takes the version, so the old request cannot.
    let elsewhere = world.reopen("team", "elsewhere");
    let mut successor = acquire(&elsewhere, &definition).await;
    assert_eq!(successor.snapshot().version(), version);
    world.advance_secs(2 * WEEK);
    let report = vacuum(&mut successor, &VacuumOptions::default())
        .await
        .unwrap();
    assert!(report.deleted.contains(&path), "{report:?}");
    assert_eq!(leases(&world, &definition, "commits").len(), 0);
}

#[tokio::test]
async fn an_unsettled_commit_of_anybody_keeps_its_own_files_only() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, _) = with_expired_files(&world, &definition).await;
    let id = attempt(&publisher, 7);
    let ended = VacuumOptions {
        ended_attempts: BTreeSet::from([id]),
        ..VacuumOptions::default()
    };
    let mut paths = Vec::new();
    for start in [20, 30, 40] {
        let keys = (start, start + 9);
        let batch = keyed(keys.0..=keys.1);
        let submission = submit(&world.storage, &definition, id, "p", keys, &batch).await;
        paths.push(submission.files[0].path.clone());
    }
    world.advance_secs(2 * WEEK);
    let next = publisher.snapshot().version() + 1;
    let folder = world.storage.layout().leases(&definition.stream());
    let folder = format!("/{folder}/commits");
    std::fs::create_dir_all(&folder).unwrap();
    let register = |name: &str, version: u64, path: &String| {
        let record = serde_json::json!({"version": version, "paths": [path]});
        std::fs::write(format!("{folder}/{name}.json"), record.to_string()).unwrap();
    };
    register("first", next, &paths[0]);

    // The second one appears after the files were announced.
    let (reached, go_on, pause) = paused();
    world.fault("/cleanups/", pause);
    let appears = async {
        reached.notified().await;
        register("second", next, &paths[1]);
        go_on.notify_one();
    };
    let (report, ()) = during(vacuum(&mut publisher, &ended), appears).await;
    let report = report.unwrap();
    assert_eq!(report.deleted.len(), 5, "{report:?}");
    assert!(report.deleted.contains(&paths[2]));
    let kept: BTreeSet<_> = report.in_flight.iter().collect();
    assert_eq!(kept, paths[..2].iter().collect());

    // The version exists, so the log has decided.
    register("first", next - 1, &paths[0]);
    let report = vacuum(&mut publisher, &ended).await.unwrap();
    assert_eq!(report.deleted, paths[..1]);
    assert_eq!(leases(&world, &definition, "commits").len(), 1);
}

#[tokio::test]
async fn an_optimize_proof_counts_for_its_own_table_and_generation_only() {
    async fn prove(publisher: &mut Publisher<i64>, world: &World) -> OptimizeVerified {
        use perper_delta::clock::Clock as _;
        use perper_delta::maintenance::OptimizePlan;
        let snapshot = publisher.snapshot().clone();
        let (publish, config) = (PublishConfig::default(), MaintenanceConfig::default());
        let now = world.clock.wall_millis();
        let plan = OptimizePlan::new(&snapshot, &publish, &config, now);
        let id = attempt(publisher, 2000);
        let prepared = snapshot.prepare_optimize(&plan, id).await.unwrap();
        publisher.commit_optimize(prepared).await.unwrap().1
    }
    let world = World::new();
    let (definition, other) = (definition("A"), definition("B"));
    let (mut publisher, _) = with_expired_files(&world, &definition).await;
    let stored = world.objects().await;
    let options = VacuumOptions::default();

    let mut neighbour = world.publisher(&other).await;
    let foreign = prove(&mut neighbour, &world).await;
    let refused = publisher.vacuum(&foreign, &options).await;
    assert!(
        matches!(refused, Err(Error::IdentityMismatch { .. })),
        "{refused:?}"
    );

    let stale = prove(&mut publisher, &world).await;
    let mut successor = world.publisher(&definition).await;
    for coordinator in [&mut publisher, &mut successor] {
        let refused = coordinator.vacuum(&stale, &options).await;
        assert!(matches!(refused, Err(Error::Fenced { .. })), "{refused:?}");
    }
    let still_there = world.objects().await;
    assert!(stored.iter().all(|path| still_there.contains(path)));

    let own = prove(&mut successor, &world).await;
    let report = successor.vacuum(&own, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);
}

pub const SHORT: Duration = Duration::from_secs(4);

/// How much longer a lease is respected by others.
pub const GRACE: Duration = Duration::from_secs(2);

/// A pause, the signal that it was reached and the one that ends it.
fn paused() -> (Arc<Notify>, Arc<Notify>, Fault) {
    let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let fault = Fault::Pause {
        reached: Arc::clone(&reached),
        go_on: Arc::clone(&go_on),
    };
    (reached, go_on, fault)
}

/// How often pins were written since the last call.
fn pin_writes(script: &Mutex<Script>) -> usize {
    let requests = std::mem::take(&mut script.lock().unwrap().requests);
    let is_write = |request: &&String| request.starts_with("PUT") && request.contains("/pins/");
    requests.iter().filter(is_write).count()
}

#[tokio::test]
async fn a_removed_pin_is_never_written_again() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let (reader, requests) = world.reopen_with_ttl("reader", SHORT);
    let pin = reader.pin_version(&definition.stream(), Some(old)).await;
    let pin = pin.unwrap().unwrap();
    assert_eq!((pin.lapsed(), pin_writes(&requests)), (None, 1));

    for path in leases(&world, &definition, "pins") {
        std::fs::remove_file(path).unwrap();
    }
    tokio::time::sleep(SHORT / 2).await;
    let reason = pin.lapsed().expect("noticed by the next renewal");
    assert!(reason.contains("removed"), "{reason}");
    let report = vacuum(&mut publisher, &VacuumOptions::default()).await;
    assert_eq!(report.unwrap().deleted.len(), 4);
    tokio::time::sleep(SHORT / 2).await;
    assert_eq!(pin_writes(&requests), 0);
    assert_eq!(leases(&world, &definition, "pins").len(), 0);
    assert_eq!(pin.lapsed(), Some(reason), "for good");
}

#[tokio::test]
async fn a_renewal_that_is_overtaken_by_a_vacuum_gives_the_pin_up() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let (reader, requests) = world.reopen_with_ttl("reader", SHORT);
    let pin = reader.pin_version(&definition.stream(), Some(old)).await;
    let pin = pin.unwrap().unwrap();

    // The renewal has seen its object and is then held up on the way.
    let (reached, go_on, pause) = paused();
    let fault = ("/pins/".to_owned(), pause);
    requests.lock().unwrap().faults.push(fault);
    reached.notified().await;
    assert_eq!(pin.lapsed(), None);
    tokio::time::sleep(SHORT + GRACE).await;
    let reason = pin.lapsed().expect("too old by now");
    let report = vacuum(&mut publisher, &VacuumOptions::default()).await;
    assert_eq!(report.unwrap().deleted.len(), 4);
    assert_eq!(leases(&world, &definition, "pins").len(), 0);

    // The request arrives after all. The holder takes the object back.
    pin_writes(&requests);
    go_on.notify_one();
    tokio::time::sleep(SHORT).await;
    assert_eq!(leases(&world, &definition, "pins").len(), 0);
    assert_eq!(pin_writes(&requests), 0, "no further renewal");
    assert_eq!(pin.lapsed(), Some(reason));
}

#[tokio::test]
async fn a_pin_that_took_longer_than_its_lifetime_is_not_given_out() {
    let world = World::new();
    let definition = definition("A");
    let (_, old) = with_expired_files(&world, &definition).await;
    let (reader, requests) = world.reopen_with_ttl("reader", SHORT);
    let (reached, go_on, pause) = paused();
    let fault = ("/pins/".to_owned(), pause);
    requests.lock().unwrap().faults.push(fault);
    let late = async {
        reached.notified().await;
        tokio::time::sleep(SHORT).await;
        go_on.notify_one();
    };
    let stream = definition.stream();
    let (pin, ()) = futures::join!(reader.pin_version(&stream, Some(old)), late);
    assert!(matches!(pin, Err(Error::LeaseLost(_))), "{pin:?}");
    reader.settle_releases().await.unwrap();
    assert_eq!(leases(&world, &definition, "pins").len(), 0);
}

#[tokio::test]
async fn a_lease_that_the_store_cannot_time_is_refused() {
    let world = World::new();
    let config = StorageConfig {
        lease_ttl: Duration::from_millis(3999),
        ..world.config("team", "short")
    };
    let refused = Storage::open(&config);
    assert!(matches!(refused, Err(Error::InvalidConfig(_))));
}

#[tokio::test]
async fn attempts_with_one_number_in_two_generations_are_different() {
    let world = World::new();
    let definition = definition("A");
    let mut first = world.publisher(&definition).await;
    let old = attempt(&first, 1);
    let batch = keyed(0..=9);
    let abandoned = submit(&world.storage, &definition, old, "p", (0, 9), &batch).await;
    let ended = VacuumOptions {
        ended_attempts: BTreeSet::from([old]),
        ..VacuumOptions::default()
    };
    world.advance_secs(2 * WEEK);

    // The first coordinator is about to delete and is held up. Meanwhile the
    // second takes over and uses the number 1 again.
    let (reached, go_on, pause) = paused();
    world.fault("/cleanups/", pause);
    world.take_requests();
    let elsewhere = world.reopen("team", "elsewhere");
    let successor = async {
        reached.notified().await;
        let mut second = acquire(&elsewhere, &definition).await;
        let new = attempt(&second, 1);
        assert_ne!(new, old);
        let published = submit(&elsewhere, &definition, new, "p", (0, 9), &batch).await;
        publish_one(&mut second, published.clone()).await;
        let batch = keyed(10..=19);
        let waiting = submit(&elsewhere, &definition, new, "p", (10, 19), &batch).await;
        world.advance_secs(2 * WEEK);
        go_on.notify_one();
        (second, published, waiting)
    };
    let (stale, (mut second, published, waiting)) =
        during(vacuum(&mut first, &ended), successor).await;
    assert!(matches!(stale, Err(Error::Fenced { .. })), "{stale:?}");
    let again = vacuum(&mut first, &ended).await;
    assert!(matches!(again, Err(Error::Fenced { .. })), "{again:?}");
    let requests = world.take_requests();
    let is_delete =
        |request: &&String| request.starts_with("DELETE") && request.contains("/tables/");
    assert_eq!(requests.iter().filter(is_delete).count(), 0, "{requests:?}");
    let stored = world.objects().await;
    for submission in [&abandoned, &published, &waiting] {
        let path = &submission.files[0].path;
        assert!(stored.iter().any(|object| object.ends_with(path)));
    }

    // The old attempt 1 says nothing about the new one, and its writer still
    // lives.
    let report = vacuum(&mut second, &ended).await.unwrap();
    assert!(report.deleted.is_empty(), "{report:?}");
    drop(first);
    world.storage.settle_releases().await.unwrap();
    let report = vacuum(&mut second, &ended).await.unwrap();
    assert_eq!(report.deleted, [abandoned.files[0].path.clone()]);
    assert_eq!(report.in_flight, [waiting.files[0].path.clone()]);
    let outcome = publish_one(&mut second, waiting).await;
    assert!(matches!(outcome, PartOutcome::Published { .. }));
    let found = read(&elsewhere, &definition, "p", (0, 19), None).await;
    assert_eq!(found, keyed(0..=19));
}

/// The deletions inside tables since the last call.
fn table_deletions(script: &Mutex<Script>) -> usize {
    let requests = std::mem::take(&mut script.lock().unwrap().requests);
    let is_deletion =
        |request: &&String| request.starts_with("DELETE") && request.contains("/tables/");
    requests.iter().filter(is_deletion).count()
}

#[tokio::test]
async fn a_vacuum_deletes_nothing_in_the_second_half_of_its_lease() {
    let world = World::new();
    let definition = definition("A");
    drop(with_expired_files(&world, &definition).await);
    let (storage, script) = world.reopen_with_ttl("vacuum", SHORT);
    let mut publisher = acquire(&storage, &definition).await;
    let stored = world.objects().await;

    // The announcement takes more than half of the lifetime, and the store
    // refuses every renewal.
    let (reached, go_on, pause) = paused();
    {
        let mut script = script.lock().unwrap();
        script.requests.clear();
        script.faults.push(("/cleanups/".into(), pause));
        for _ in 0..10 {
            let refuse = ("/cleanups/".into(), Fault::Refuse);
            script.faults.push(refuse);
        }
    }
    let slow = async {
        reached.notified().await;
        tokio::time::sleep(SHORT / 2 + Duration::from_millis(200)).await;
        go_on.notify_one();
    };
    let options = VacuumOptions::default();
    let (late, ()) = futures::join!(vacuum(&mut publisher, &options), slow);
    assert!(matches!(late, Err(Error::LeaseLost(_))), "{late:?}");
    assert_eq!(table_deletions(&script), 0);
    assert_eq!(world.objects().await, stored);

    // Nothing was sent, so the announcement is given back at once.
    storage.settle_releases().await.unwrap();
    assert_eq!(leases(&world, &definition, "cleanups").len(), 0);
    script.lock().unwrap().faults.clear();
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);
}

#[tokio::test]
async fn an_unanswered_deletion_ends_the_vacuum_and_keeps_its_announcement() {
    let world = World::new();
    let definition = definition("A");
    let (publisher, old) = with_expired_files(&world, &definition).await;
    drop(publisher);
    let (storage, script) = world.reopen_with_ttl("vacuum", SHORT);
    let mut publisher = acquire(&storage, &definition).await;
    script.lock().unwrap().unanswered_deletions = Some("/tables/".into());
    table_deletions(&script);

    let options = VacuumOptions::default();
    let bounded = tokio::time::timeout(SHORT * 5, vacuum(&mut publisher, &options)).await;
    let stopped = bounded.expect("the wait for an answer is limited");
    assert!(matches!(stopped, Err(Error::LeaseLost(_))), "{stopped:?}");
    assert_eq!(table_deletions(&script), 1);

    // The request may still arrive, so readers keep away from its files until
    // the announcement expires.
    storage.settle_releases().await.unwrap();
    let left = leases(&world, &definition, "cleanups");
    assert_eq!(left.len(), 1);
    let history = History::<i64>::new(&world.storage, definition.stream());
    let file = std::fs::File::options().write(true).open(&left[0]).unwrap();
    let age = |age: Duration| {
        file.set_modified(std::time::SystemTime::now() - age)
            .unwrap()
    };
    for (secs, is_refused) in [(0, true), (4, true), (20, false)] {
        age(Duration::from_secs(secs));
        let found = history.snapshot(Some(old)).await;
        let refused = matches!(found, Err(Error::VersionUnavailable { .. }));
        assert_eq!(refused, is_refused, "after {secs} s: {found:?}");
    }
    world.storage.settle_releases().await.unwrap();

    // The next one finishes the work and tidies up.
    script.lock().unwrap().unanswered_deletions = None;
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);
    assert_eq!(leases(&world, &definition, "cleanups").len(), 0);
}

/// Every object below the editions, also those that count for nobody.
fn edition_objects(world: &World, definition: &DatasetDefinition) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in leases(world, definition, "editions") {
        if entry.is_dir() {
            let inside = std::fs::read_dir(entry).unwrap();
            found.extend(inside.map(|entry| entry.unwrap().path()));
        } else {
            found.push(entry);
        }
    }
    found
}

/// Whether it notes the removal of a record.
fn is_removal(path: &std::path::Path) -> bool {
    let ending = path.extension().unwrap().to_str().unwrap();
    ending.starts_with("removed")
}

/// All but the notes about removed records.
fn kept_objects(world: &World, definition: &DatasetDefinition) -> Vec<std::path::PathBuf> {
    let mut found = edition_objects(world, definition);
    found.retain(|path| !is_removal(path));
    found
}

/// Those with this ending.
fn with_ending(world: &World, definition: &DatasetDefinition, ending: &str) -> usize {
    let found = edition_objects(world, definition);
    let wanted = found
        .iter()
        .filter(|path| path.extension().unwrap() == ending);
    wanted.count()
}

fn edition(name: &str, version: u64, until_utc: Option<DateTime<Utc>>) -> EditionLease {
    EditionLease {
        edition_id: name.into(),
        table_version: version,
        owner: "nightly".into(),
        manifest_sha256: Digest::from_bytes([7; 32]),
        until_utc,
    }
}

/// Fails instead of waiting forever for something that never happens.
async fn in_time<F: Future>(future: F) -> F::Output {
    let limit = Duration::from_secs(30);
    let ended = tokio::time::timeout(limit, future).await;
    ended.expect("it ends by itself")
}

/// Writes the record of an attempt by hand, and returns its path.
fn write_record(
    world: &World,
    definition: &DatasetDefinition,
    attempt: &str,
    edition: &EditionLease,
    stored_by: DateTime<Utc>,
) -> std::path::PathBuf {
    let folder = world.storage.layout().leases(&definition.stream());
    let folder = format!("/{folder}/editions/{}", edition.edition_id);
    std::fs::create_dir_all(&folder).unwrap();
    let mut record = serde_json::to_value(edition).unwrap();
    record["stored_by"] = serde_json::to_value(stored_by).unwrap();
    let path = std::path::PathBuf::from(format!("{folder}/{attempt}.json"));
    std::fs::write(&path, record.to_string()).unwrap();
    path
}

#[tokio::test]
async fn an_edition_protects_its_version_until_it_is_released() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let options = VacuumOptions::default();

    // Protected by a process that is gone when the cleaning up starts.
    let author = world.reopen("team", "author");
    let history = History::<i64>::new(&author, definition.stream());
    let forever = edition("2026-12", old, None);
    history.protect_edition(&forever).await.unwrap();
    history.protect_edition(&forever).await.unwrap();
    drop((history, author));

    for _ in 0..2 {
        let report = vacuum(&mut publisher, &options).await.unwrap();
        assert!(report.deleted.is_empty(), "{report:?}");
        assert_eq!(report.pinned_versions, BTreeSet::from([old]));
    }
    let reader = world.reopen("team", "reader");
    let history = History::<i64>::new(&reader, definition.stream());
    assert_eq!(history.editions().await.unwrap(), [forever]);
    let unpinned = history.clone().without_pins();
    let kept = unpinned.snapshot(Some(old)).await.unwrap().unwrap();
    kept.check_files().await.unwrap();
    assert_eq!(all_rows(&kept).await.unwrap(), Vec::from_iter(0..=19));
    assert_eq!(leases(&world, &definition, "pins").len(), 0);

    assert!(history.release_edition("2026-12").await.unwrap());
    assert!(!history.release_edition("2026-12").await.unwrap());
    assert_eq!(history.editions().await.unwrap(), []);
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);

    // Copies in the cache of this reader do not make the version whole.
    let gone = kept.check_files().await;
    assert!(
        matches!(gone, Err(Error::VersionUnavailable { .. })),
        "{gone:?}"
    );
    let late = history.protect_edition(&edition("late", old, None)).await;
    assert!(
        matches!(late, Err(Error::VersionUnavailable { .. })),
        "{late:?}"
    );
    assert_eq!(history.editions().await.unwrap(), []);
}

#[tokio::test]
async fn an_edition_stops_protecting_after_its_time() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let options = VacuumOptions::default();
    let history = History::<i64>::new(&world.storage, definition.stream());

    let past = edition("past", old, Some(Utc::now() - Duration::from_secs(1)));
    let refused = history.protect_edition(&past).await;
    assert!(
        matches!(refused, Err(Error::InvalidInput(_))),
        "{refused:?}"
    );
    let until = Utc::now() + Duration::from_secs(3);
    let short = edition("short", old, Some(until));
    history.protect_edition(&short).await.unwrap();
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert!(report.deleted.is_empty(), "{report:?}");

    let left = (until - Utc::now()).to_std().unwrap_or_default();
    tokio::time::sleep(left + Duration::from_millis(200)).await;
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);
    assert!(report.pinned_versions.is_empty());
    // Its owner can still see and release it.
    assert_eq!(history.editions().await.unwrap(), [short]);
    assert!(history.release_edition("short").await.unwrap());
}

#[tokio::test]
async fn an_edition_has_one_meaning_and_a_plain_name() {
    let world = World::new();
    let definition = definition("A");
    let (_, old) = with_expired_files(&world, &definition).await;
    let history = History::<i64>::new(&world.storage, definition.stream());
    let known = edition("e", old, None);
    history.protect_edition(&known).await.unwrap();

    let mut others = vec![
        edition("e", old + 1, None),
        edition("e", old, Some(Utc::now() + Duration::from_secs(600))),
        edition("e", old, None),
        edition("e", old, None),
        edition("nobody", old, None),
    ];
    others[2].owner = "somebody else".into();
    others[4].owner = " ".into();
    others[3].manifest_sha256 = Digest::from_bytes([8; 32]);
    let long = "x".repeat(201);
    let names = ["", ".hidden", "a/b", "../pins/x", "a b", "é", long.as_str()];
    others.extend(names.map(|name| edition(name, old, None)));
    for other in others {
        let refused = history.protect_edition(&other).await;
        assert!(
            matches!(refused, Err(Error::InvalidInput(_))),
            "{refused:?}"
        );
    }
    let refused = history.release_edition("../pins/x").await;
    assert!(matches!(refused, Err(Error::InvalidInput(_))));
    let missing = history.protect_edition(&edition("f", 999, None)).await;
    assert!(
        matches!(missing, Err(Error::VersionUnavailable { .. })),
        "{missing:?}"
    );
    assert_eq!(history.editions().await.unwrap(), [known]);
}

#[tokio::test]
async fn an_edition_and_a_running_vacuum_cannot_both_win() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let elsewhere = world.reopen("team", "elsewhere");
    let history = History::<i64>::new(&elsewhere, definition.stream());
    let wanted = edition("e", old, None);

    // The files are chosen, but the editions were not looked at again.
    let (reached, go_on, pause) = paused();
    world.fault("/cleanups/", pause);
    let options = VacuumOptions::default();
    let protects = async {
        reached.notified().await;
        let protected = history.protect_edition(&wanted).await;
        go_on.notify_one();
        protected
    };
    let (report, protected) = futures::join!(vacuum(&mut publisher, &options), protects);
    protected.unwrap();
    let report = report.unwrap();
    assert!(report.deleted.is_empty(), "{report:?}");
    assert_eq!(report.pinned_versions, BTreeSet::from([old]));
    assert!(history.release_edition("e").await.unwrap());

    // Announced by a cleaning up that may have looked already.
    let snapshot = history.clone().without_pins();
    let snapshot = snapshot.snapshot(Some(old)).await.unwrap().unwrap();
    let paths: Vec<_> = snapshot.files().iter().map(|file| &file.0.path).collect();
    let folder = world.storage.layout().leases(&definition.stream());
    let folder = format!("/{folder}/cleanups");
    std::fs::create_dir_all(&folder).unwrap();
    let announced = serde_json::json!({"ttl_millis": 600_000, "paths": paths});
    std::fs::write(format!("{folder}/other.json"), announced.to_string()).unwrap();
    let refused = history.protect_edition(&wanted).await;
    assert!(
        matches!(refused, Err(Error::VersionUnavailable { .. })),
        "{refused:?}"
    );
    assert_eq!(history.editions().await.unwrap(), []);
}

#[tokio::test]
async fn maintenance_never_deletes_from_the_log() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let history = History::<i64>::new(&world.storage, definition.stream());
    let wanted = edition("e", old, None);
    history.protect_edition(&wanted).await.unwrap();

    // Twice the time after which Delta may forget a version.
    let table = world.storage.layout().table(&definition.stream());
    let log = format!("/{table}/_delta_log");
    let entries = || -> BTreeSet<_> {
        let found = std::fs::read_dir(&log).unwrap();
        found.map(|entry| entry.unwrap().path()).collect()
    };
    let before = entries();
    let aged = std::time::SystemTime::now() - Duration::from_secs(60 * 24 * 60 * 60);
    for entry in before.iter().filter(|entry| entry.is_file()) {
        let file = std::fs::File::options().write(true).open(entry).unwrap();
        file.set_modified(aged).unwrap();
    }
    let config = MaintenanceConfig {
        checkpoint_interval: Some(1),
        ..MaintenanceConfig::default()
    };
    let publish = PublishConfig::default();
    let options = VacuumOptions::default();
    let report = publisher
        .maintain(&publish, &config, 1000, &options)
        .await
        .unwrap();
    assert!(report.checkpoint.is_some());
    assert!(report.vacuum.deleted.is_empty());
    let after = entries();
    assert!(after.is_superset(&before) && after.len() > before.len());

    let fresh = world.reopen("team", "fresh");
    let history = History::<i64>::new(&fresh, definition.stream()).without_pins();
    let kept = history.snapshot(Some(old)).await.unwrap().unwrap();
    assert_eq!(all_rows(&kept).await.unwrap(), Vec::from_iter(0..=19));
}

#[tokio::test]
async fn the_clock_of_the_store_decides_when_an_edition_ends() {
    let world = World::new();
    let definition = definition("A");
    let (publisher, old) = with_expired_files(&world, &definition).await;
    drop(publisher);
    let refuses = async |history: &History<i64>, until| {
        let wanted = edition("e", old, Some(until));
        let before = edition_objects(&world, &definition);
        let refused = history.protect_edition(&wanted).await;
        assert!(
            matches!(refused, Err(Error::InvalidInput(_))),
            "{refused:?}"
        );
        assert_eq!(edition_objects(&world, &definition), before);
        assert_eq!(history.editions().await.unwrap(), []);
    };
    for ahead in [TimeDelta::minutes(10), TimeDelta::minutes(-10)] {
        let (storage, script) = world.reopen_with_ttl("author", SHORT);
        script.lock().unwrap().store_ahead = ahead;
        let history = History::<i64>::new(&storage, definition.stream());
        let mut publisher = acquire(&storage, &definition).await;
        let options = VacuumOptions::default();

        // Up to half of the difference between the clocks, on either side.
        let now = Utc::now() + ahead;
        refuses(&history, now - TimeDelta::minutes(5)).await;
        refuses(&history, now).await;
        let later = edition("e", old, Some(now + TimeDelta::minutes(5)));
        history.protect_edition(&later).await.unwrap();
        let report = vacuum(&mut publisher, &options).await.unwrap();
        assert!(report.deleted.is_empty(), "{report:?}");
        assert_eq!(report.pinned_versions, BTreeSet::from([old]));
        assert!(history.release_edition("e").await.unwrap());
    }

    // The time is over for the store, and ten minutes away for this machine.
    let (storage, script) = world.reopen_with_ttl("vacuum", SHORT);
    script.lock().unwrap().store_ahead = TimeDelta::minutes(10);
    let mut publisher = acquire(&storage, &definition).await;
    let history = History::<i64>::new(&storage, definition.stream());
    let until = Utc::now() + TimeDelta::minutes(10) + TimeDelta::seconds(3);
    let short = edition("e", old, Some(until));
    history.protect_edition(&short).await.unwrap();
    tokio::time::sleep(Duration::from_millis(3_200)).await;
    let options = VacuumOptions::default();
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);
}

#[tokio::test]
async fn a_failed_attempt_never_takes_back_what_another_one_confirmed() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let first = History::<i64>::new(&world.storage, definition.stream());
    let elsewhere = world.reopen("team", "elsewhere");
    let second = History::<i64>::new(&elsewhere, definition.stream());
    let wanted = edition("e", old, None);

    // A cleaning up has chosen the files, so the first attempt has to fail.
    let snapshot = second.clone().without_pins();
    let snapshot = snapshot.snapshot(Some(old)).await.unwrap().unwrap();
    let paths: Vec<_> = snapshot.files().iter().map(|file| &file.0.path).collect();
    let folder = world.storage.layout().leases(&definition.stream());
    let folder = format!("/{folder}/cleanups");
    std::fs::create_dir_all(&folder).unwrap();
    let announced = serde_json::json!({"ttl_millis": 600_000, "paths": paths});
    std::fs::write(format!("{folder}/other.json"), announced.to_string()).unwrap();

    let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let pause = (
        "/editions/".into(),
        Arc::clone(&reached),
        Arc::clone(&go_on),
    );
    world.script.lock().unwrap().paused_deletion = Some(pause);
    let repeats = async {
        // About to take back. The cleaning up ends without a deletion.
        reached.notified().await;
        std::fs::remove_file(format!("{folder}/other.json")).unwrap();
        let confirmed = second.protect_edition(&wanted).await;
        go_on.notify_one();
        confirmed
    };
    let (failed, confirmed) = futures::join!(first.protect_edition(&wanted), repeats);
    confirmed.unwrap();
    assert!(
        matches!(failed, Err(Error::VersionUnavailable { .. })),
        "{failed:?}"
    );

    assert_eq!(second.editions().await.unwrap(), [wanted]);
    assert_eq!(edition_objects(&world, &definition).len(), 3);
    let options = VacuumOptions::default();
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert!(report.deleted.is_empty(), "{report:?}");
}

#[tokio::test]
async fn an_attempt_protects_like_a_pin_until_it_has_ended() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let history = History::<i64>::new(&world.storage, definition.stream());
    let options = VacuumOptions::default();

    let folder = world.storage.layout().leases(&definition.stream());
    let folder = format!("/{folder}/editions/e");
    std::fs::create_dir_all(&folder).unwrap();
    let pending = format!("{folder}/other.pending");
    let record = serde_json::json!({"version": old, "ttl_millis": 4_000});
    std::fs::write(&pending, record.to_string()).unwrap();
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert!(report.deleted.is_empty(), "{report:?}");
    assert_eq!(report.pinned_versions, BTreeSet::from([old]));
    assert_eq!(history.editions().await.unwrap(), []);

    // Its process is dead.
    let file = std::fs::File::options().write(true).open(&pending).unwrap();
    let aged = std::time::SystemTime::now() - Duration::from_secs(10);
    file.set_modified(aged).unwrap();
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);
    assert!(!std::fs::exists(&pending).unwrap());
}

#[tokio::test]
async fn an_edition_needs_to_write_nowhere_but_among_the_editions() {
    let world = World::new();
    let definition = definition("A");
    let (_, old) = with_expired_files(&world, &definition).await;
    let (storage, script) = world.reopen_with_ttl("author", SHORT);
    let history = History::<i64>::new(&storage, definition.stream());
    let wanted = edition("e", old, Some(Utc::now() + TimeDelta::days(1)));
    history.protect_edition(&wanted).await.unwrap();
    history.protect_edition(&wanted).await.unwrap();
    let over = edition("f", old, Some(Utc::now()));
    history.protect_edition(&over).await.unwrap_err();
    assert!(history.release_edition("e").await.unwrap());

    let area = world.storage.layout().leases(&definition.stream());
    let area = format!("{area}/editions/");
    let requests = std::mem::take(&mut script.lock().unwrap().requests);
    let mut writes = 0;
    for request in &requests {
        let (method, path) = request.split_once(' ').unwrap();
        assert!(!path.contains("/probes/"), "{request}");
        if !["GET", "HEAD", "LIST"].contains(&method) {
            assert!(path.starts_with(&area), "{request}");
            writes += 1;
        }
    }
    assert!(writes >= 4, "{requests:?}");
}

/// An upload that is stopped on its way: it was sent, may arrive, has arrived.
fn delayed() -> ([Arc<Notify>; 3], Fault) {
    let steps = [(); 3].map(|()| Arc::new(Notify::new()));
    let [reached, go_on, arrived] = steps.clone();
    let fault = Fault::Delay {
        reached,
        go_on,
        arrived,
    };
    (steps, fault)
}

#[tokio::test]
async fn an_edition_that_is_stored_after_its_time_is_refused() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let history = History::<i64>::new(&world.storage, definition.stream());
    // The clocks of both machines agree, and the lease of the attempt is long.
    for ending in ["json", "confirmed", "settled"] {
        let slow = &format!("/editions/late*.{ending}");
        let ([reached, go_on, _], fault) = delayed();
        world.fault(slow, fault);
        let until = Utc::now() + TimeDelta::milliseconds(2_500);
        let short = edition("late", old, Some(until));
        let wait = async {
            reached.notified().await;
            assert!(Utc::now() < until, "the first look was in time");
            let left = (until - Utc::now()).to_std().unwrap();
            tokio::time::sleep(left + Duration::from_millis(1_100)).await;
            go_on.notify_one();
        };
        let (refused, ()) = futures::join!(history.protect_edition(&short), wait);
        assert!(
            matches!(refused, Err(Error::InvalidInput(_))),
            "{slow}: {refused:?}"
        );
        assert_eq!(history.editions().await.unwrap(), []);
        assert_eq!(with_ending(&world, &definition, "json"), 0);
    }
    let options = VacuumOptions::default();
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);
}

/// Waits until everybody takes the pending object of a stopped attempt for
/// expired, because it was not renewed, and cleans up.
async fn outlive(
    publisher: &mut Publisher<i64>,
    script: &Mutex<Script>,
) -> perper_delta::error::Result<VacuumReport> {
    let refusals = (0..20).map(|_| ("/editions/".to_owned(), Fault::Refuse));
    script.lock().unwrap().faults.extend(refusals);
    tokio::time::sleep(SHORT + GRACE + Duration::from_millis(1_500)).await;
    let report = vacuum(publisher, &VacuumOptions::default()).await;
    script.lock().unwrap().faults.clear();
    report
}

#[tokio::test]
async fn an_attempt_whose_lease_is_over_sends_no_record() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let (storage, script) = world.reopen_with_ttl("author", SHORT);
    let history = History::<i64>::new(&storage, definition.stream());

    let (reached, go_on, pause) = paused();
    let record = "/editions/late*.json".to_owned();
    script.lock().unwrap().faults.push((record, pause));
    let wait = async {
        reached.notified().await;
        let report = outlive(&mut publisher, &script).await.unwrap();
        go_on.notify_one();
        report
    };
    let late = edition("late", old, None);
    let (lost, report) = futures::join!(history.protect_edition(&late), wait);
    assert!(matches!(lost, Err(Error::LeaseLost(_))), "{lost:?}");
    assert_eq!(report.deleted.len(), 4);
    assert_eq!(history.editions().await.unwrap(), []);
    storage.settle_releases().await.unwrap();
    assert!(edition_objects(&world, &definition).is_empty());
    let created = std::mem::take(&mut script.lock().unwrap().creations);
    assert!(
        created
            .iter()
            .all(|(path, _)| !path.contains("late") || path.ends_with(".pending")),
        "{created:?}"
    );
}

#[tokio::test]
async fn a_record_that_arrives_after_its_attempt_never_counts() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let (storage, script) = world.reopen_with_ttl("author", SHORT);
    let history = History::<i64>::new(&storage, definition.stream());

    let ([reached, go_on, arrived], fault) = delayed();
    let record = "/editions/late*.json".to_owned();
    script.lock().unwrap().faults.push((record, fault));
    let wait = async {
        reached.notified().await;
        let report = outlive(&mut publisher, &script).await.unwrap();
        go_on.notify_one();
        arrived.notified().await;
        report
    };
    let late = edition("late", old, None);
    let (lost, report) = futures::join!(history.protect_edition(&late), wait);
    assert!(matches!(lost, Err(Error::LeaseLost(_))), "{lost:?}");
    assert_eq!(report.deleted.len(), 4);

    // It is there, but nobody takes it for an edition.
    assert_eq!(history.editions().await.unwrap(), []);
    assert_eq!(edition_objects(&world, &definition).len(), 1);
    let again = history.protect_edition(&late).await;
    assert!(
        matches!(again, Err(Error::VersionUnavailable { .. })),
        "{again:?}"
    );
    // It does not keep the name either, for a version that is there.
    let latest = publisher.snapshot().version();
    let other = edition("late", latest, None);
    history.protect_edition(&other).await.unwrap();
    assert_eq!(history.editions().await.unwrap(), [other]);
    assert!(history.release_edition("late").await.unwrap());
    assert_eq!(with_ending(&world, &definition, "json"), 0);
}

/// Changes the time at which an object was stored.
fn stored_at(path: &std::path::Path, time: DateTime<Utc>) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(time.into()).unwrap();
}

#[tokio::test]
async fn a_copied_edition_stays_valid_whatever_times_it_gets() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let history = History::<i64>::new(&world.storage, definition.stream());
    let wanted = edition("e", old, None);
    history.protect_edition(&wanted).await.unwrap();
    let version = history.clone().without_pins();
    let version = version.snapshot(Some(old)).await.unwrap().unwrap();

    // Each object in turn is copied after the time of the attempt, then all.
    let objects = edition_objects(&world, &definition);
    let mut copies: Vec<_> = objects.iter().map(std::slice::from_ref).collect();
    copies.push(&objects);
    for copied in copies {
        for path in &objects {
            stored_at(path, Utc::now());
        }
        for path in copied {
            stored_at(path, Utc::now() + TimeDelta::hours(1));
        }
        assert_eq!(
            history.editions().await.unwrap(),
            std::slice::from_ref(&wanted)
        );
        let report = vacuum(&mut publisher, &VacuumOptions::default()).await;
        let report = report.unwrap();
        assert!(report.deleted.is_empty(), "{report:?}");
        assert_eq!(report.pinned_versions, BTreeSet::from([old]));
        version.check_files().await.unwrap();
    }
}

#[tokio::test]
async fn a_mark_that_was_stored_too_late_never_counts() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let history = History::<i64>::new(&world.storage, definition.stream());
    let over = Utc::now() - TimeDelta::minutes(1);
    let wanted = edition("e", old, None);
    let record = write_record(&world, &definition, "slow", &wanted, over);
    let mark = record.with_extension("confirmed");
    std::fs::write(&mark, "").unwrap();
    stored_at(&record, over - TimeDelta::seconds(5));
    stored_at(&mark, over + TimeDelta::seconds(3));
    assert_eq!(history.editions().await.unwrap(), []);

    // Not in a copy of the storage either, where both have new times.
    stored_at(&record, Utc::now());
    stored_at(&mark, Utc::now());
    assert_eq!(history.editions().await.unwrap(), []);
    let report = vacuum(&mut publisher, &VacuumOptions::default()).await;
    assert_eq!(report.unwrap().deleted.len(), 4);
    assert_eq!(with_ending(&world, &definition, "json"), 0);
}

#[tokio::test]
async fn an_attempt_has_to_be_marked_in_its_time() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let (storage, script) = world.reopen_with_ttl("author", Duration::from_secs(60));
    let history = History::<i64>::new(&storage, definition.stream());
    let wanted = edition("e", old, None);

    // Relative to its last moment, where less than a second counts as well.
    for (millis, is_late) in [(-5_000, false), (300, true)] {
        // Both times are then in the same second.
        while Utc::now().timestamp_subsec_millis() > 300 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (reached, go_on, pause) = paused();
        let mark = "/editions/e*.confirmed".to_owned();
        script.lock().unwrap().faults.push((mark, pause));
        let shift = async {
            reached.notified().await;
            let objects = edition_objects(&world, &definition);
            let mut objects = objects.iter();
            let record = objects.find(|path| path.extension().unwrap() == "json");
            let record = std::fs::read(record.unwrap()).unwrap();
            let record: serde_json::Value = serde_json::from_slice(&record).unwrap();
            let last: DateTime<Utc> = serde_json::from_value(record["stored_by"].clone()).unwrap();
            let time = last + TimeDelta::milliseconds(millis);
            script.lock().unwrap().store_ahead = time - Utc::now();
            go_on.notify_one();
        };
        let both = futures::future::join(history.protect_edition(&wanted), shift);
        let (protected, ()) = in_time(both).await;
        script.lock().unwrap().store_ahead = TimeDelta::zero();
        if is_late {
            assert!(
                matches!(protected, Err(Error::LeaseLost(_))),
                "{protected:?}"
            );
            assert_eq!(history.editions().await.unwrap(), []);
        } else {
            protected.unwrap();
            assert!(history.release_edition("e").await.unwrap());
        }
        assert_eq!(with_ending(&world, &definition, "json"), 0);
    }
    storage.settle_releases().await.unwrap();
    let report = vacuum(&mut publisher, &VacuumOptions::default()).await;
    assert_eq!(report.unwrap().deleted.len(), 4);
}

#[tokio::test]
async fn an_attempt_that_stops_before_it_is_settled_is_the_same_in_a_copy() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let (storage, script) = world.reopen_with_ttl("author", SHORT);
    let history = History::<i64>::new(&storage, definition.stream());
    let options = VacuumOptions::default();
    let unpinned = history.clone().without_pins();
    let version = unpinned.snapshot(Some(old)).await.unwrap().unwrap();

    let settled = ("/editions/e*.settled".to_owned(), Fault::Refuse);
    script.lock().unwrap().faults.push(settled);
    let stopped = history.protect_edition(&edition("e", old, None)).await;
    stopped.unwrap_err();
    assert_eq!(with_ending(&world, &definition, "confirmed"), 1);
    let listed = history.editions().await.unwrap();

    // What the original lists, the copy lists and keeps as well.
    for path in edition_objects(&world, &definition) {
        stored_at(&path, Utc::now() + TimeDelta::hours(1));
    }
    assert_eq!(history.editions().await.unwrap(), listed);
    // The pending object protects the version there, too, until it expires.
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert!(report.deleted.is_empty(), "{report:?}");
    version.check_files().await.unwrap();
    for path in edition_objects(&world, &definition) {
        stored_at(&path, Utc::now() - TimeDelta::hours(1));
    }
    tokio::time::sleep(SHORT + GRACE).await;
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);
    assert_eq!(listed, []);
}

#[tokio::test]
async fn a_decision_that_arrives_after_its_attempt_was_refused_is_void() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let (storage, script) = world.reopen_with_ttl("author", SHORT);
    let slow = History::<i64>::new(&storage, definition.stream());
    let history = History::<i64>::new(&world.storage, definition.stream());
    let latest = publisher.snapshot().version();
    let (lost, won) = (edition("e", old, None), edition("e", latest, None));
    let options = VacuumOptions::default();

    // An attempt with other terms refuses it, or a cleaning up does.
    for is_rival in [true, false] {
        let ([_, go_on, arrived], fault) = delayed();
        let settled = "/editions/e*.settled".to_owned();
        script.lock().unwrap().faults.push((settled, fault));
        let failed = in_time(slow.protect_edition(&lost)).await;
        assert!(matches!(failed, Err(Error::LeaseLost(_))), "{failed:?}");
        storage.settle_releases().await.unwrap();
        let objects = edition_objects(&world, &definition);
        let mut objects = objects.iter();
        let record = objects.find(|path| path.extension().unwrap() == "json");
        let (record, content) = (record.unwrap(), std::fs::read(record.unwrap()).unwrap());

        tokio::time::sleep(SHORT + GRACE + Duration::from_millis(1_100)).await;
        let expected = if is_rival {
            history.protect_edition(&won).await.unwrap();
            std::slice::from_ref(&won)
        } else {
            let report = vacuum(&mut publisher, &options).await.unwrap();
            assert_eq!(report.deleted.len(), 4);
            &[]
        };
        go_on.notify_one();
        arrived.notified().await;
        assert_eq!(history.editions().await.unwrap(), expected);
        // Not even when its record is repeated as well.
        std::fs::write(record, content).unwrap();
        assert_eq!(history.editions().await.unwrap(), expected);
        assert_eq!(history.release_edition("e").await.unwrap(), is_rival);
    }
}

#[tokio::test]
async fn a_decision_without_an_answer_counts_until_it_is_refused() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let history = History::<i64>::new(&world.storage, definition.stream());
    let wanted = edition("e", old, None);

    // It arrives when the cleaning up is about to refuse it.
    let over = Utc::now() - TimeDelta::minutes(1);
    let record = write_record(&world, &definition, "slow", &wanted, over);
    let (reached, go_on, pause) = paused();
    world.fault("/editions/e*.settled", pause);
    let arrives = async {
        reached.notified().await;
        std::fs::write(record.with_extension("settled"), "").unwrap();
        go_on.notify_one();
    };
    let options = VacuumOptions::default();
    let both = futures::future::join(vacuum(&mut publisher, &options), arrives);
    let report = in_time(both).await.0.unwrap();
    assert!(report.deleted.is_empty(), "{report:?}");
    assert_eq!(report.pinned_versions, BTreeSet::from([old]));
    assert_eq!(history.editions().await.unwrap(), [wanted]);
}

#[tokio::test]
async fn a_release_tells_whether_the_edition_existed() {
    let world = World::new();
    let definition = definition("A");
    let (_publisher, old) = with_expired_files(&world, &definition).await;
    let history = History::<i64>::new(&world.storage, definition.stream());
    let wanted = edition("e", old, None);
    let over = Utc::now() - TimeDelta::minutes(1);

    // The object arrives when the release is about to refuse the attempt.
    for (arriving, existed) in [("confirmed", false), ("settled", true)] {
        let record = write_record(&world, &definition, arriving, &wanted, over);
        assert_eq!(history.editions().await.unwrap(), []);
        let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let pause = Fault::Pause {
            reached: Arc::clone(&reached),
            go_on: Arc::clone(&go_on),
        };
        world.fault(&format!("/editions/e/{arriving}."), pause);
        let arrives = async {
            reached.notified().await;
            std::fs::write(record.with_extension(arriving), "").unwrap();
            go_on.notify_one();
        };
        let both = futures::future::join(history.release_edition("e"), arrives);
        assert_eq!(in_time(both).await.0.unwrap(), existed, "{arriving}");
        assert_eq!(history.editions().await.unwrap(), []);
        assert_eq!(with_ending(&world, &definition, "json"), 0);
    }
}

#[tokio::test]
async fn a_version_without_anything_published_is_not_protected() {
    let world = World::new();
    let definition = definition("A");
    let (_publisher, _) = with_expired_files(&world, &definition).await;
    let history = History::<i64>::new(&world.storage, definition.stream());
    // The empty table that was created before the first publication.
    let empty = history.snapshot(Some(0)).await.unwrap().unwrap();
    assert!(empty.descriptor().is_none());
    let refused = history.protect_edition(&edition("e", 0, None)).await;
    assert!(
        matches!(refused, Err(Error::VersionUnavailable { version: 0, .. })),
        "{refused:?}"
    );
    assert_eq!(history.editions().await.unwrap(), []);
    assert!(edition_objects(&world, &definition).is_empty());
}

#[tokio::test]
async fn a_repeated_record_does_not_undo_a_release() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let (storage, script) = world.reopen_with_ttl("author", Duration::from_secs(60));
    let history = History::<i64>::new(&storage, definition.stream());
    let owner = History::<i64>::new(&world.storage, definition.stream());
    let wanted = edition("e", old, None);
    let options = VacuumOptions::default();

    // The release comes before the mark, or before the attempt is settled.
    for next in ["confirmed", "settled"] {
        let (reached, go_on, pause) = paused();
        let path = format!("/editions/e*.{next}");
        script.lock().unwrap().faults.push((path, pause));
        let release = async {
            reached.notified().await;
            let objects = edition_objects(&world, &definition);
            let mut objects = objects.iter();
            let record = objects.find(|path| path.extension().unwrap() == "json");
            let record = record.unwrap().clone();
            let content = std::fs::read(&record).unwrap();
            let released = owner.release_edition("e").await.unwrap();
            assert!(!record.exists());
            // The requests of the attempt arrive once more, but the store
            // creates an object only where there is none.
            std::fs::write(&record, &content).unwrap();
            let _ = std::fs::File::create_new(record.with_extension("settled"));
            go_on.notify_one();
            (released, record, content)
        };
        let both = futures::future::join(history.protect_edition(&wanted), release);
        let (lost, (released, record, content)) = in_time(both).await;
        assert!(matches!(lost, Err(Error::LeaseLost(_))), "{lost:?}");
        assert!(!released, "it did not exist yet");
        assert!(!record.exists());

        // And again after the attempt has ended.
        std::fs::write(&record, &content).unwrap();
        assert_eq!(history.editions().await.unwrap(), []);
        assert!(!owner.release_edition("e").await.unwrap());
        assert!(!record.exists());
    }

    // The same after the release of an edition that existed.
    history.protect_edition(&wanted).await.unwrap();
    let objects = edition_objects(&world, &definition);
    let mut objects = objects.iter();
    let record = objects.find(|path| path.extension().unwrap() == "json");
    let content = std::fs::read(record.unwrap()).unwrap();
    assert!(owner.release_edition("e").await.unwrap());
    std::fs::write(record.unwrap(), content).unwrap();
    let settled = std::fs::File::create_new(record.unwrap().with_extension("settled"));
    assert!(settled.is_err(), "the decision is there");
    assert_eq!(history.editions().await.unwrap(), []);
    storage.settle_releases().await.unwrap();
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);
}

#[tokio::test]
async fn a_broken_record_stops_a_cleaning_up_until_it_is_released() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let history = History::<i64>::new(&world.storage, definition.stream());
    let options = VacuumOptions::default();
    let wanted = edition("e", old, None);

    // With no decision, a confirmation, a refusal and a release.
    let mut found = Vec::new();
    for (name, objects) in [
        ("open", &[][..]),
        ("confirmed", &[("settled", "")]),
        ("refused", &[("settled", "refused")]),
        ("released", &[("settled", ""), ("released", "")]),
    ] {
        let record = write_record(&world, &definition, name, &wanted, Utc::now());
        for (ending, content) in objects {
            std::fs::write(record.with_extension(ending), content).unwrap();
        }
        let content = std::fs::read(&record).unwrap();
        std::fs::write(&record, "?").unwrap();
        let stopped = vacuum(&mut publisher, &options).await;
        assert!(matches!(stopped, Err(Error::Corrupt { .. })), "{stopped:?}");
        let existed = history.release_edition("e").await.unwrap();
        assert!(!record.exists());

        // The requests of the attempt arrive once more.
        std::fs::write(&record, content).unwrap();
        let _ = std::fs::File::create_new(record.with_extension("settled"));
        let comes_back = !history.editions().await.unwrap().is_empty();
        std::fs::remove_file(&record).unwrap();
        found.push((name, existed, comes_back));
    }
    let expected = [
        ("open", false, false),
        ("confirmed", true, false),
        ("refused", false, false),
        ("released", false, false),
    ];
    assert_eq!(found, expected);
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);
}

/// Runs a cleaning up, and `other` after it has listed the objects of editions
/// for the first time and before the second.
async fn between_listings<F: Future>(
    world: &World,
    publisher: &mut Publisher<i64>,
    record: &std::path::Path,
    other: F,
) -> (VacuumReport, F::Output) {
    // In between it removes the pending object of a dead process.
    let pending = record.with_file_name("dead.pending");
    let pin = serde_json::json!({"version": 1, "ttl_millis": 4_000});
    std::fs::write(&pending, pin.to_string()).unwrap();
    stored_at(&pending, Utc::now() - TimeDelta::minutes(1));
    let (reached, go_on, _) = paused();
    let steps = (Arc::clone(&reached), Arc::clone(&go_on));
    let deletion = ("/editions/e/dead".to_owned(), steps.0, steps.1);
    world.script.lock().unwrap().paused_deletion = Some(deletion);
    let other = async {
        reached.notified().await;
        let output = other.await;
        go_on.notify_one();
        output
    };
    let options = VacuumOptions::default();
    let both = futures::future::join(vacuum(publisher, &options), other);
    let (report, output) = in_time(both).await;
    (report.unwrap(), output)
}

/// Gives the notes about removed records this age. All else is older.
fn age_removals(world: &World, definition: &DatasetDefinition, hours: i64) {
    for path in edition_objects(world, definition) {
        let hours = if is_removal(&path) { hours } else { hours + 48 };
        stored_at(&path, Utc::now() - TimeDelta::hours(hours));
    }
}

#[tokio::test]
async fn a_record_that_is_removed_again_during_a_cleaning_up_keeps_its_release() {
    let mut found = Vec::new();
    // The record comes back before the cleaning up or during it.
    for is_early in [true, false] {
        let world = World::new();
        let definition = definition("A");
        let (mut publisher, old) = with_expired_files(&world, &definition).await;
        let history = History::<i64>::new(&world.storage, definition.stream());
        let record = write_record(
            &world,
            &definition,
            "a",
            &edition("e", old, None),
            Utc::now(),
        );
        let content = std::fs::read(&record).unwrap();
        for ending in ["settled", "released", "removed"] {
            std::fs::write(record.with_extension(ending), "").unwrap();
        }
        age_removals(&world, &definition, 25);
        if !is_early {
            std::fs::remove_file(&record).unwrap();
        }

        let again = async {
            std::fs::write(&record, &content).unwrap();
            assert!(!history.release_edition("e").await.unwrap());
        };
        let (_, ()) = between_listings(&world, &mut publisher, &record, again).await;
        let endings = ["settled", "released", "json"];
        let exist = || endings.map(|ending| record.with_extension(ending).exists());
        let mut kept = vec![exist()];
        for hours in [0, 23, 25] {
            age_removals(&world, &definition, hours);
            vacuum(&mut publisher, &VacuumOptions::default())
                .await
                .unwrap();
            kept.push(exist());
        }
        found.push((is_early, kept, edition_objects(&world, &definition).len()));
    }
    let mut kept = vec![[true, true, false]; 3];
    kept.push([false; 3]);
    assert_eq!(found, [(true, kept.clone(), 0), (false, kept, 0)]);
}

#[tokio::test]
async fn a_release_during_a_cleaning_up_is_final() {
    for age in [TimeDelta::zero(), TimeDelta::hours(48)] {
        let world = World::new();
        let definition = definition("A");
        let (mut publisher, old) = with_expired_files(&world, &definition).await;
        let history = History::<i64>::new(&world.storage, definition.stream());
        let wanted = edition("e", old, None);
        let options = VacuumOptions::default();
        history.protect_edition(&wanted).await.unwrap();
        world.storage.settle_releases().await.unwrap();
        let objects = edition_objects(&world, &definition);
        for path in &objects {
            stored_at(path, Utc::now() - age);
        }
        let mut objects = objects.iter();
        let record = objects.find(|path| path.extension().unwrap() == "json");
        let record = record.unwrap();
        let content = std::fs::read(record).unwrap();

        let release = history.release_edition("e");
        let (report, released) = between_listings(&world, &mut publisher, record, release).await;
        assert!(released.unwrap());
        assert_eq!(report.deleted.len(), 4);
        for ending in ["settled", "released"] {
            assert!(record.with_extension(ending).exists(), "{ending} {age}");
        }

        // The requests of the attempt arrive once more, also after another
        // cleaning up.
        for _ in 0..2 {
            std::fs::write(record, &content).unwrap();
            let _ = std::fs::File::create_new(record.with_extension("settled"));
            assert_eq!(history.editions().await.unwrap(), [], "{age}");
            let report = vacuum(&mut publisher, &options).await.unwrap();
            assert_eq!(report.pinned_versions, BTreeSet::new());
            assert!(!record.exists());
        }
    }
}

#[tokio::test]
async fn a_release_stays_for_a_day_after_the_record_is_gone() {
    let mut found = Vec::new();
    for is_delayed in [false, true] {
        let world = World::new();
        let definition = definition("A");
        let (mut publisher, old) = with_expired_files(&world, &definition).await;
        let history = History::<i64>::new(&world.storage, definition.stream());
        history
            .protect_edition(&edition("e", old, None))
            .await
            .unwrap();
        world.storage.settle_releases().await.unwrap();
        let objects = edition_objects(&world, &definition);
        let mut objects = objects.iter();
        let record = objects.find(|path| path.extension().unwrap() == "json");
        let record = record.unwrap();
        let content = std::fs::read(record).unwrap();
        if is_delayed {
            // An earlier release has stopped before it removed the record.
            std::fs::write(record.with_extension("released"), "").unwrap();
        }
        age_removals(&world, &definition, 0);
        let existed = history.release_edition("e").await.unwrap();
        assert_eq!(existed, !is_delayed);
        assert!(!record.exists());

        let options = VacuumOptions::default();
        let mut kept = Vec::new();
        // The record comes back before the fourth cleaning up, which removes it
        // once more. The time counts anew from then on.
        for hours in [0, 0, 23, 25, 0, 23, 25] {
            age_removals(&world, &definition, hours);
            if kept.len() == 3 {
                std::fs::write(record, &content).unwrap();
            }
            vacuum(&mut publisher, &options).await.unwrap();
            let endings = ["settled", "released", "json"];
            kept.push(endings.map(|ending| record.with_extension(ending).exists()));
        }
        found.push((is_delayed, kept, edition_objects(&world, &definition).len()));
    }
    let mut kept = vec![[true, true, false]; 6];
    kept.push([false; 3]);
    assert_eq!(found, [(false, kept.clone(), 0), (true, kept, 0)]);
}

#[tokio::test]
async fn an_attempt_that_was_not_confirmed_is_no_edition() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let (storage, script) = world.reopen_with_ttl("author", SHORT);
    let history = History::<i64>::new(&storage, definition.stream());
    let wanted = edition("e", old, None);
    let options = VacuumOptions::default();
    let fails = async || {
        let mark = ("/editions/e*.settled".to_owned(), Fault::Refuse);
        script.lock().unwrap().faults.push(mark);
        history.protect_edition(&wanted).await.unwrap_err();
        assert_eq!(history.editions().await.unwrap(), []);
        assert_eq!(with_ending(&world, &definition, "json"), 1);
    };

    // Repeating the call settles it.
    fails().await;
    history.protect_edition(&wanted).await.unwrap();
    let objects = edition_objects(&world, &definition).len();
    history.protect_edition(&wanted).await.unwrap();
    assert_eq!(edition_objects(&world, &definition).len(), objects);
    assert_eq!(
        history.editions().await.unwrap(),
        std::slice::from_ref(&wanted)
    );
    assert!(history.release_edition("e").await.unwrap());

    // Without that, the files are kept only while it may be confirmed.
    fails().await;
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert!(report.deleted.is_empty(), "{report:?}");
    tokio::time::sleep(SHORT + GRACE + Duration::from_millis(1_100)).await;
    assert_eq!(history.editions().await.unwrap(), []);
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);
    assert!(report.pinned_versions.is_empty());
    assert_eq!(with_ending(&world, &definition, "json"), 0);
}

#[tokio::test]
async fn a_late_record_changes_nothing_about_a_confirmed_edition() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let (storage, script) = world.reopen_with_ttl("author", Duration::from_secs(8));
    let slow = History::<i64>::new(&storage, definition.stream());
    let history = History::<i64>::new(&world.storage, definition.stream());
    let latest = publisher.snapshot().version();
    let (lost, won) = (edition("e", old, None), edition("e", latest, None));
    let options = VacuumOptions::default();

    let ([_, go_on, arrived], fault) = delayed();
    let record = "/editions/e*.json".to_owned();
    script.lock().unwrap().faults.push((record, fault));
    let failed = slow.protect_edition(&lost).await;
    assert!(matches!(failed, Err(Error::LeaseLost(_))), "{failed:?}");
    storage.settle_releases().await.unwrap();
    history.protect_edition(&won).await.unwrap();
    go_on.notify_one();
    arrived.notified().await;
    assert_eq!(with_ending(&world, &definition, "json"), 2);

    let refused = history.protect_edition(&lost).await;
    assert!(
        matches!(refused, Err(Error::InvalidInput(_))),
        "{refused:?}"
    );
    for _ in 0..2 {
        assert_eq!(
            history.editions().await.unwrap(),
            std::slice::from_ref(&won)
        );
        history.protect_edition(&won).await.unwrap();
        // Again without the late record.
        let report = vacuum(&mut publisher, &options).await.unwrap();
        assert_eq!(report.pinned_versions, BTreeSet::from([latest]));
        assert_eq!(with_ending(&world, &definition, "json"), 1);
        // The decisions that confirm the one and refuse the other.
        assert_eq!(with_ending(&world, &definition, "settled"), 2);
    }
    let kept = history.snapshot(Some(latest)).await.unwrap().unwrap();
    kept.check_files().await.unwrap();
}

#[tokio::test]
async fn an_attempt_keeps_other_terms_away_while_it_may_be_confirmed() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let history = History::<i64>::new(&world.storage, definition.stream());
    let mut other = edition("e", old, None);
    other.owner = "somebody else".into();
    let wanted = edition("e", publisher.snapshot().version(), None);
    let options = VacuumOptions::default();

    // Its record alone protects nothing, but it may be about to confirm it.
    let soon = Utc::now() + TimeDelta::minutes(5);
    let record = write_record(&world, &definition, "other", &other, soon);
    let refused = history.protect_edition(&wanted).await;
    assert!(
        matches!(refused, Err(Error::InvalidInput(_))),
        "{refused:?}"
    );
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);
    assert!(report.pinned_versions.is_empty());
    assert_eq!(kept_objects(&world, &definition), [record]);

    // After its time it is refused.
    let over = Utc::now() - TimeDelta::seconds(5);
    let record = write_record(&world, &definition, "other", &other, over);
    history.protect_edition(&wanted).await.unwrap();
    vacuum(&mut publisher, &options).await.unwrap();
    assert!(!record.exists());
    assert_eq!(history.editions().await.unwrap(), [wanted]);
    assert_eq!(kept_objects(&world, &definition).len(), 4);
}

#[tokio::test]
async fn an_attempt_is_either_confirmed_or_cleaned_up() {
    // An edition with other terms is there, so a cleaning up does not wait for
    // the attempt. Then that edition is released, and the attempt goes on.
    for is_first in [true, false] {
        let world = World::new();
        let definition = definition("A");
        let (mut publisher, old) = with_expired_files(&world, &definition).await;
        let (storage, script) = world.reopen_with_ttl("author", Duration::from_secs(60));
        let history = History::<i64>::new(&storage, definition.stream());
        let wanted = edition("e", old, None);
        let mut other = wanted.clone();
        other.owner = "somebody else".into();
        let mark = "/editions/e*.settled".to_owned();
        let (looked, confirm, pause) = paused();
        script.lock().unwrap().faults.push((mark.clone(), pause));

        let (reached, go_on, pause) = paused();
        if is_first {
            // The cleaning up is about to refuse the attempt.
            world.fault(&mark, pause);
        } else {
            // It has refused it, and is about to remove its record.
            let steps = (Arc::clone(&reached), Arc::clone(&go_on));
            let deletion = ("/editions/e".to_owned(), steps.0, steps.1);
            world.script.lock().unwrap().paused_deletion = Some(deletion);
        }
        let options = VacuumOptions::default();
        let cleans = async {
            looked.notified().await;
            let soon = Utc::now() + TimeDelta::minutes(5);
            let record = write_record(&world, &definition, "other", &other, soon);
            std::fs::write(record.with_extension("settled"), "").unwrap();
            let releases = async {
                reached.notified().await;
                for ending in ["json", "settled"] {
                    std::fs::remove_file(record.with_extension(ending)).unwrap();
                }
                confirm.notify_one();
            };
            let (report, ()) = futures::join!(vacuum(&mut publisher, &options), releases);
            report.unwrap()
        };
        let attempt = async {
            let protected = history.protect_edition(&wanted).await;
            go_on.notify_one();
            protected
        };
        let (protected, report) = in_time(futures::future::join(attempt, cleans)).await;
        // The pending object has protected the version meanwhile.
        assert!(report.deleted.is_empty(), "{report:?}");
        if is_first {
            protected.unwrap();
            assert_eq!(
                history.editions().await.unwrap(),
                std::slice::from_ref(&wanted)
            );
            assert_eq!(edition_objects(&world, &definition).len(), 3);
        } else {
            assert!(
                matches!(protected, Err(Error::LeaseLost(_))),
                "{protected:?}"
            );
            // The refusal stays.
            assert_eq!(kept_objects(&world, &definition).len(), 1);
            assert_eq!(with_ending(&world, &definition, "settled"), 1);
        }
    }
}

#[tokio::test]
async fn attempts_with_different_terms_never_both_succeed() {
    let world = World::new();
    let definition = definition("A");
    let (_, old) = with_expired_files(&world, &definition).await;
    let elsewhere = world.reopen("team", "elsewhere");
    let first = History::<i64>::new(&world.storage, definition.stream());
    let second = History::<i64>::new(&elsewhere, definition.stream());
    let mut other = edition("e", old, None);
    other.owner = "somebody else".into();
    let wanted = edition("e", old, None);

    // The first one has looked, but has not written its record.
    let (reached, go_on, pause) = paused();
    world.fault("/editions/e*.json", pause);
    let between = async {
        reached.notified().await;
        let protected = second.protect_edition(&other).await;
        go_on.notify_one();
        protected
    };
    let (refused, protected) = futures::join!(first.protect_edition(&wanted), between);
    protected.unwrap();
    assert!(
        matches!(refused, Err(Error::InvalidInput(_))),
        "{refused:?}"
    );
    assert_eq!(first.editions().await.unwrap(), [other]);
    assert!(first.release_edition("e").await.unwrap());
    assert_eq!(with_ending(&world, &definition, "json"), 0);

    for _ in 0..20 {
        let (one, two) = futures::join!(
            first.protect_edition(&wanted),
            second.protect_edition(&wanted)
        );
        one.and(two).unwrap();
        assert_eq!(
            first.editions().await.unwrap(),
            std::slice::from_ref(&wanted)
        );
        assert!(first.release_edition("e").await.unwrap());
        assert_eq!(with_ending(&world, &definition, "json"), 0);
    }
}

#[tokio::test]
async fn a_version_is_protected_as_long_as_its_mark_may_arrive() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let (storage, script) = world.reopen_with_ttl("author", SHORT);
    let history = History::<i64>::new(&storage, definition.stream());
    let unpinned = History::<i64>::new(&world.storage, definition.stream()).without_pins();
    let version = unpinned.snapshot(Some(old)).await.unwrap().unwrap();
    let options = VacuumOptions::default();
    let late = edition("late", old, None);

    // No answer in time, or a caller that goes away, or an error although the
    // mark was stored.
    for ending in ["silence", "cancelled", "error"] {
        let ([reached, go_on, arrived], mut fault) = delayed();
        if ending == "error" {
            fault = Fault::LoseAnswer;
        }
        let mark = "/editions/late*.settled".to_owned();
        script.lock().unwrap().faults = vec![(mark, fault)];
        let attempt = history.protect_edition(&late);
        if ending == "cancelled" {
            let sent = std::pin::pin!(reached.notified());
            assert!(matches!(
                select(std::pin::pin!(attempt), sent).await,
                Either::Right(_)
            ));
        } else {
            in_time(attempt).await.unwrap_err();
        }
        storage.settle_releases().await.unwrap();

        let report = vacuum(&mut publisher, &options).await.unwrap();
        assert!(report.deleted.is_empty(), "{ending}: {report:?}");
        assert_eq!(with_ending(&world, &definition, "pending"), 1, "{ending}");
        if ending != "error" {
            assert_eq!(history.editions().await.unwrap(), [], "{ending}");
            go_on.notify_one();
            arrived.notified().await;
        }
        // In time, so it counts, and what it names is there.
        let listed = history.editions().await.unwrap();
        assert_eq!(listed, std::slice::from_ref(&late), "{ending}");

        // Later the edition alone protects the version.
        tokio::time::sleep(SHORT + GRACE + Duration::from_millis(1_100)).await;
        let report = vacuum(&mut publisher, &options).await.unwrap();
        assert!(report.deleted.is_empty(), "{ending}: {report:?}");
        assert_eq!(with_ending(&world, &definition, "pending"), 0);
        version.check_files().await.unwrap();
        assert!(history.release_edition("late").await.unwrap());
    }
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert_eq!(report.deleted.len(), 4);
    assert_eq!(with_ending(&world, &definition, "json"), 0);
}

#[tokio::test]
async fn an_edition_that_is_released_before_it_is_confirmed_is_not_protected() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let (storage, script) = world.reopen_with_ttl("author", SHORT);
    let history = History::<i64>::new(&storage, definition.stream());
    let owner = History::<i64>::new(&world.storage, definition.stream());
    let wanted = edition("e", old, None);

    let (reached, go_on, pause) = paused();
    let mark = "/editions/e*.confirmed".to_owned();
    script.lock().unwrap().faults.push((mark, pause));
    let release = async {
        reached.notified().await;
        let released = owner.release_edition("e").await;
        go_on.notify_one();
        released
    };
    let (lost, released) = futures::join!(history.protect_edition(&wanted), release);
    assert!(!released.unwrap(), "it did not exist yet");
    assert!(matches!(lost, Err(Error::LeaseLost(_))), "{lost:?}");
    assert_eq!(history.editions().await.unwrap(), []);
    // The refusal stays until no request of the attempt can count any more.
    assert_eq!(with_ending(&world, &definition, "json"), 0);
    assert_eq!(with_ending(&world, &definition, "settled"), 1);

    // The name is free again.
    history.protect_edition(&wanted).await.unwrap();
    assert_eq!(history.editions().await.unwrap(), [wanted]);
    let options = VacuumOptions::default();
    let report = vacuum(&mut publisher, &options).await.unwrap();
    assert!(report.deleted.is_empty(), "{report:?}");
    assert!(owner.release_edition("e").await.unwrap());
}

#[tokio::test]
async fn a_cleaning_up_removes_what_ended_attempts_have_left() {
    let world = World::new();
    let definition = definition("A");
    let (mut publisher, old) = with_expired_files(&world, &definition).await;
    let history = History::<i64>::new(&world.storage, definition.stream());
    let latest = publisher.snapshot().version();
    let kept = edition("kept", latest, None);
    history.protect_edition(&kept).await.unwrap();

    let folder = world.storage.layout().leases(&definition.stream());
    let folder = format!("/{folder}/editions/e");
    let options = VacuumOptions::default();
    // Also when there is no file to delete, as in the second round.
    for deleted in [4, 0] {
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(format!("{folder}/released.confirmed"), "").unwrap();
        // The others stay as long as requests of their attempt may arrive.
        let ended = [
            ("refused", "settled", "refused"),
            ("refused", "removed-1", ""),
            ("released", "settled", ""),
            ("released", "released", ""),
            ("released", "removed-1", ""),
        ];
        for (name, hours) in [("over", 25), ("recent", 23)] {
            for (attempt, ending, content) in ended {
                let path = format!("{folder}/{name}-{attempt}.{ending}");
                std::fs::write(&path, content).unwrap();
                if ending == "removed-1" {
                    stored_at(path.as_ref(), Utc::now() - TimeDelta::hours(hours));
                }
            }
        }
        let pending = format!("{folder}/dead.pending");
        let record = serde_json::json!({"version": old, "ttl_millis": 4_000});
        std::fs::write(&pending, record.to_string()).unwrap();
        let file = std::fs::File::options().write(true).open(&pending).unwrap();
        let aged = std::time::SystemTime::now() - Duration::from_secs(10);
        file.set_modified(aged).unwrap();

        let report = vacuum(&mut publisher, &options).await.unwrap();
        assert_eq!(report.deleted.len(), deleted);
        assert_eq!(report.pinned_versions, BTreeSet::from([latest]));
        for (attempt, ending, _) in ended {
            std::fs::remove_file(format!("{folder}/recent-{attempt}.{ending}")).unwrap();
        }
        // The confirmed edition has its three objects.
        assert_eq!(edition_objects(&world, &definition).len(), 3);
        assert_eq!(with_ending(&world, &definition, "confirmed"), 1);
    }
    assert_eq!(history.editions().await.unwrap(), [kept]);
}
