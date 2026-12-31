//! What a cleaning up spares of a writer in another process, wherever that one
//! stands or stops (spec §5.5).
//!
//! A table still has one owner. Here two writers hold the same generation, so
//! that only their leases and registered transactions keep them apart.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use futures::future::{Either, join_all, select};
use perper_core::identity::LogicalStreamId;
use perper_delta::Error;
use perper_delta::catalog::DatasetDefinition;
use perper_delta::config::DEFAULT_LEASE_TTL;
use perper_delta::lease::WriterLease;
use perper_delta::loaded::LoadedVersions;
use perper_delta::maintenance::VacuumOptions;
use perper_delta::publisher::{PartOutcome, Publisher, PublisherConfig};
use perper_delta::reader::History;
use perper_delta::service::Attempt;
use perper_delta::storage::Storage;
use perper_delta::writer::Submission;
use tokio::sync::Notify;

use crate::common::*;
use crate::protecting::{GRACE, SHORT, WEEK, leases, vacuum};

const KEYS: (i64, i64) = (0, 9);

fn entry(version: u64) -> String {
    format!("_delta_log/{version:020}.json")
}

/// A lease that nobody renews, like the one of a process that was suspended.
fn suspended(storage: &Storage, stream: LogicalStreamId) -> WriterLease {
    let storage = storage.clone();
    let holder = std::thread::spawn(move || {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let lease = runtime.block_on(WriterLease::start(&storage, &stream));
        runtime.shutdown_background();
        lease.unwrap()
    });
    holder.join().unwrap()
}

/// The owner of a table that has only been created and taken over.
async fn owner(world: &World, definition: &DatasetDefinition) -> Publisher<i64> {
    drop(world.publisher(definition).await);
    world.storage.settle_releases().await.unwrap();
    world.publisher(definition).await
}

/// The generation and the version of a publisher.
fn standing(publisher: &Publisher<i64>) -> (u64, u64) {
    (publisher.generation(), publisher.snapshot().version())
}

/// Another writer with the generation of the owner, which has written nothing
/// since its takeover.
async fn beside(
    owner: (u64, u64),
    storage: &Storage,
    definition: &DatasetDefinition,
    lease: WriterLease,
) -> Publisher<i64> {
    let table = storage.layout().table(&definition.stream());
    std::fs::remove_file(format!("/{table}/{}", entry(owner.1))).unwrap();
    let config = PublisherConfig::new("coordinator");
    let publisher = Publisher::acquire(storage, lease, definition.clone(), config)
        .await
        .unwrap();
    assert_eq!(standing(&publisher), owner);
    publisher
}

/// The path of a file whose writer has gone without publishing it.
async fn abandoned(world: &World, definition: &DatasetDefinition) -> String {
    let stream = definition.stream();
    let lease = WriterLease::start(&world.storage, &stream).await.unwrap();
    let attempt = Attempt {
        generation: 2,
        attempt: 1,
        writer: Some(lease.id()),
    };
    let submission = upload(&world.storage, definition, attempt).await;
    drop(lease);
    world.storage.settle_releases().await.unwrap();
    submission.files[0].path.clone()
}

async fn upload(
    storage: &Storage,
    definition: &DatasetDefinition,
    attempt: Attempt,
) -> Submission<i64> {
    submit(
        storage,
        definition,
        attempt,
        "p",
        KEYS,
        &keyed(KEYS.0..=KEYS.1),
    )
    .await
}

/// Every file of the latest version is there, as a process without a cache
/// finds it.
async fn check_complete(world: &World, definition: &DatasetDefinition, is_published: bool) {
    let fresh = world.reopen("team", "fresh");
    if is_published {
        let found = read(&fresh, definition, "p", KEYS, None).await;
        assert_eq!(found, keyed(KEYS.0..=KEYS.1));
    }
    let mut next = acquire(&fresh, definition).await;
    let id = attempt(&next, 1);
    let submission = upload(&fresh, definition, id).await;
    let outcome = publish_one(&mut next, submission).await;
    assert_eq!(
        matches!(outcome, PartOutcome::AlreadyPublished),
        is_published,
        "{outcome:?}"
    );
    let found = read(&fresh, definition, "p", KEYS, None).await;
    assert_eq!(found, keyed(KEYS.0..=KEYS.1));
}

/// Where the writer stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    AfterUpload,
    /// The request for the record of the transaction has not arrived.
    BeforeRecord,
    AfterRecord,
    /// The lease was checked, and only the request for the version is left.
    BeforeRequest,
}

/// The writer stops, somebody cleans up, and the writer goes on.
async fn stop_and_clean_up(stop: Stop, expires: bool) {
    let context = format!("{stop:?}, expires: {expires}");
    let world = World::new();
    let definition = definition("A");
    let ttl = if expires { SHORT } else { DEFAULT_LEASE_TTL };
    let (storage, script) = world.reopen_with_ttl("writer", ttl);
    let stream = definition.stream();
    let mut cleaner = owner(&world, &definition).await;
    let lease = if expires {
        suspended(&storage, stream)
    } else {
        WriterLease::start(&storage, &stream).await.unwrap()
    };
    let mut writer = beside(standing(&cleaner), &storage, &definition, lease).await;
    let id = attempt(&writer, 1);
    let submission = upload(&storage, &definition, id).await;
    let own = submission.files[0].path.clone();
    let garbage = abandoned(&world, &definition).await;
    world.advance_secs(2 * WEEK);

    let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let version = entry(writer.snapshot().version() + 1);
    let pause = || Fault::Pause {
        reached: Arc::clone(&reached),
        go_on: Arc::clone(&go_on),
    };
    let fault = match stop {
        Stop::AfterUpload => None,
        Stop::BeforeRecord => Some(("/commits/".to_owned(), pause())),
        Stop::AfterRecord => {
            let held = Fault::HoldAnswer {
                reached: Arc::clone(&reached),
                go_on: Arc::clone(&go_on),
                is_stored: true,
            };
            Some(("/commits/".to_owned(), held))
        }
        Stop::BeforeRequest => Some((version, pause())),
    };
    script.lock().unwrap().faults.extend(fault);
    let options = VacuumOptions::default();
    let publication = async {
        if stop == Stop::AfterUpload {
            go_on.notified().await;
        }
        writer.publish(vec![submission]).await
    };
    let cleaning = async {
        if stop != Stop::AfterUpload {
            reached.notified().await;
        }
        if expires {
            tokio::time::sleep(SHORT + GRACE + Duration::from_millis(500)).await;
        }
        let report = vacuum(&mut cleaner, &options).await.unwrap();
        go_on.notify_one();
        report
    };
    let (published, report) = during(publication, cleaning).await;

    let is_registered = matches!(stop, Stop::AfterRecord | Stop::BeforeRequest);
    let is_kept = !expires || is_registered;
    // It has uploaded its rows, and for the transaction also the lines about them.
    let is_own = |path: &&String| path.contains(&format!("/part-w{}-", id.writer.unwrap()));
    let uploads = if stop == Stop::AfterUpload { 1 } else { 2 };
    let (deleted, others): (Vec<_>, Vec<_>) = report.deleted.iter().partition(is_own);
    assert_eq!(others, [&garbage], "{context}");
    let kept = report.in_flight.iter().filter(is_own).count();
    let expected = if is_kept { (0, uploads) } else { (uploads, 0) };
    assert_eq!((deleted.len(), kept), expected, "{context}: {report:?}");
    assert_eq!(report.in_flight.contains(&own), is_kept, "{context}");
    assert_eq!(
        leases(&world, &definition, "writers").len(),
        if expires { 1 } else { 2 },
        "{context}: only a lease that has expired is removed"
    );

    let is_published = !expires || stop == Stop::BeforeRequest;
    if is_published {
        let mut published = published.unwrap();
        let outcomes = published.submissions.remove(0).unwrap();
        assert!(matches!(
            outcomes.as_slice(),
            [PartOutcome::Published { .. }]
        ));
    } else {
        assert!(
            matches!(published, Err(Error::LeaseLost(_))),
            "{context}: {published:?}"
        );
    }
    if stop == Stop::AfterRecord && expires {
        // Nothing was sent, so the record is gone and the file is garbage.
        storage.settle_releases().await.unwrap();
        let report = vacuum(&mut cleaner, &options).await.unwrap();
        assert_eq!(report.deleted.iter().filter(is_own).count(), uploads);
        assert_eq!(report.deleted.len(), uploads, "{context}: {report:?}");
    }
    check_complete(&world, &definition, is_published).await;
}

const STOPS: [Stop; 4] = [
    Stop::AfterUpload,
    Stop::BeforeRecord,
    Stop::AfterRecord,
    Stop::BeforeRequest,
];

#[tokio::test]
async fn a_writer_with_a_lease_loses_nothing_wherever_it_waits() {
    join_all(STOPS.map(|stop| stop_and_clean_up(stop, false))).await;
}

#[tokio::test]
async fn a_writer_that_was_stopped_for_too_long_publishes_nothing_that_is_gone() {
    join_all(STOPS.map(|stop| stop_and_clean_up(stop, true))).await;
}

/// What a writer does that comes during a cleaning up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Newcomer {
    /// It uploads before the files are announced and publishes afterwards.
    Waits,
    /// It uploads before the files are announced, and publishes and ends before
    /// the last look at the writers.
    Publishes,
    /// The same, but its request arrives only after the cleaning up.
    LeavesRequest,
    /// It uploads after the files were announced and ends.
    UploadsLate,
}

async fn come_during_a_cleaning_up(newcomer: Newcomer) {
    let context = format!("{newcomer:?}");
    let world = World::new();
    let definition = definition("A");
    let mut cleaner = owner(&world, &definition).await;
    let owned = standing(&cleaner);
    let garbage = abandoned(&world, &definition).await;
    world.advance_secs(2 * WEEK);
    let (storage, script) = world.reopen_with_ttl("writer", DEFAULT_LEASE_TTL);
    let signals = || (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let pause = |folder: &str| {
        let (reached, go_on) = signals();
        let paused = (folder.to_owned(), Arc::clone(&reached), Arc::clone(&go_on));
        world.script.lock().unwrap().paused_listings.push(paused);
        (reached, go_on)
    };

    // It has looked at the writers for the first time.
    let (looked, go_on) = pause("/commits");
    let (sent, arrives) = signals();
    let arrived = Arc::new(Notify::new());
    let coming = async {
        looked.notified().await;
        let stream = definition.stream();
        let lease = WriterLease::start(&storage, &stream).await.unwrap();
        let mut writer = Some(beside(owned, &storage, &definition, lease).await);
        let id = attempt(writer.as_ref().unwrap(), 1);
        let mut submission = None;
        if newcomer != Newcomer::UploadsLate {
            submission = Some(upload(&storage, &definition, id).await);
            world.advance_secs(2 * WEEK);
        }
        // The files are announced before the next look.
        let (announced, finish) = pause("/writers");
        go_on.notify_one();
        announced.notified().await;
        let submission = match submission {
            Some(submission) => submission,
            None => upload(&storage, &definition, id).await,
        };
        let path = submission.files[0].path.clone();
        match newcomer {
            Newcomer::Waits => {}
            Newcomer::Publishes => {
                publish_one(writer.as_mut().unwrap(), submission.clone()).await;
                writer = None;
            }
            Newcomer::LeavesRequest => {
                let delay = Fault::Delay {
                    reached: Arc::clone(&sent),
                    go_on: Arc::clone(&arrives),
                    arrived: Arc::clone(&arrived),
                };
                let mut stopping = writer.take().unwrap();
                let version = entry(stopping.snapshot().version() + 1);
                script.lock().unwrap().faults.push((version, delay));
                let publication = Box::pin(stopping.publish(vec![submission.clone()]));
                let ended = select(publication, Box::pin(sent.notified())).await;
                assert!(matches!(ended, Either::Right(_)));
            }
            Newcomer::UploadsLate => writer = None,
        }
        storage.settle_releases().await.unwrap();
        assert_eq!(
            leases(&world, &definition, "writers").len(),
            if writer.is_some() { 2 } else { 1 },
            "{context}"
        );
        finish.notify_one();
        (writer, submission, path)
    };
    let options = VacuumOptions::default();
    let (report, (writer, submission, path)) = during(vacuum(&mut cleaner, &options), coming).await;
    let report = report.unwrap();
    assert_eq!(report.deleted, [garbage], "{context}");
    let is_waiting = matches!(newcomer, Newcomer::Waits | Newcomer::LeavesRequest);
    assert_eq!(report.in_flight.contains(&path), is_waiting, "{context}");

    match newcomer {
        Newcomer::Waits => {
            publish_one(&mut writer.unwrap(), submission).await;
        }
        Newcomer::LeavesRequest => {
            arrives.notify_one();
            arrived.notified().await;
        }
        Newcomer::Publishes => {}
        Newcomer::UploadsLate => {
            let report = vacuum(&mut cleaner, &options).await.unwrap();
            assert_eq!(report.deleted, [path], "{context}");
        }
    }
    check_complete(&world, &definition, newcomer != Newcomer::UploadsLate).await;
}

#[tokio::test]
async fn a_writer_that_comes_during_a_cleaning_up_loses_nothing() {
    use Newcomer::*;
    let newcomers = [Waits, Publishes, LeavesRequest, UploadsLate];
    join_all(newcomers.map(come_during_a_cleaning_up)).await;
}

/// Whether the store took the first request or not, the writer has to find out,
/// and the files are registered.
#[tokio::test]
async fn a_request_that_was_sent_is_repeated_after_the_lease_has_expired() {
    let world = World::new();
    let definition = definition("A");
    let (storage, script) = world.reopen_with_ttl("writer", SHORT);
    let lease = suspended(&storage, definition.stream());
    let config = PublisherConfig::new("coordinator");
    let writer = Publisher::acquire(&storage, lease.clone(), definition.clone(), config);
    let mut writer = writer.await.unwrap();
    let id = attempt(&writer, 1);
    let submission = upload(&storage, &definition, id).await;
    let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let refused = Fault::HoldAnswer {
        reached: Arc::clone(&reached),
        go_on: Arc::clone(&go_on),
        is_stored: false,
    };
    let version = writer.snapshot().version() + 1;
    script
        .lock()
        .unwrap()
        .faults
        .push((entry(version), refused));
    let expiry = async {
        reached.notified().await;
        tokio::time::sleep(SHORT).await;
        assert!(lease.lapsed().is_some());
        go_on.notify_one();
    };
    let (outcome, ()) = during(publish_one(&mut writer, submission.clone()), expiry).await;
    assert_eq!(outcome, PartOutcome::Published { version });

    // What is published is still recognized, and nothing new is.
    let outcome = publish_one(&mut writer, submission).await;
    assert_eq!(outcome, PartOutcome::AlreadyPublished);
    let batch = keyed(10..=19);
    let more = submit(&storage, &definition, id, "p", (10, 19), &batch).await;
    let refused = writer.publish(vec![more]).await;
    assert!(matches!(refused, Err(Error::LeaseLost(_))), "{refused:?}");

    // Nor does it take a table over again.
    let config = PublisherConfig::new("coordinator");
    let refused = Publisher::<i64>::acquire(&storage, lease, definition.clone(), config).await;
    assert!(matches!(refused, Err(Error::LeaseLost(_))), "{refused:?}");
    let mut log = world.objects().await;
    log.retain(|path| path.ends_with(&entry(version)) || path.ends_with(&entry(version + 1)));
    assert_eq!(log.len(), 1, "{log:?}");
}

#[tokio::test]
async fn files_without_a_writer_end_with_their_generation() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = owner(&world, &definition).await;
    let mut paths = Vec::new();
    for (generation, number) in [(1, 1), (2, 1), (2, 2), (3, 1)] {
        // As earlier releases named them.
        let id = Attempt {
            generation,
            attempt: number,
            writer: None,
        };
        let submission = upload(&world.storage, &definition, id).await;
        paths.push(submission.files[0].path.clone());
        let start = format!("/part-g{generation}-a{number}-");
        assert!(submission.files[0].path.contains(&start));
        if generation == publisher.generation() {
            let mut report = publisher.publish(vec![submission]).await.unwrap();
            let refused = report.submissions.remove(0);
            assert!(
                matches!(refused, Err(Error::InvalidInput(_))),
                "{refused:?}"
            );
        }
    }
    world.advance_secs(2 * WEEK);
    let ended = VacuumOptions {
        ended_attempts: BTreeSet::from([Attempt {
            generation: 2,
            attempt: 2,
            writer: None,
        }]),
        ..VacuumOptions::default()
    };
    let report = vacuum(&mut publisher, &ended).await.unwrap();
    let deleted: BTreeSet<_> = report.deleted.iter().collect();
    assert_eq!(deleted, BTreeSet::from([&paths[0], &paths[2]]));
    let kept: BTreeSet<_> = report.in_flight.iter().collect();
    assert_eq!(kept, BTreeSet::from([&paths[1], &paths[3]]));
}

#[tokio::test]
async fn an_attempt_belongs_to_its_writer() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = owner(&world, &definition).await;
    let stream = definition.stream();
    let other = WriterLease::start(&world.storage, &stream).await.unwrap();
    let foreign = Attempt {
        writer: Some(other.id()),
        ..attempt(&publisher, 1)
    };
    let submission = upload(&world.storage, &definition, foreign).await;
    let path = submission.files[0].path.clone();
    let mut report = publisher.publish(vec![submission]).await.unwrap();
    let refused = report.submissions.remove(0);
    assert!(
        matches!(refused, Err(Error::InvalidInput(_))),
        "{refused:?}"
    );

    // Nobody can declare the attempts of another writer ended.
    let own = upload(&world.storage, &definition, attempt(&publisher, 1)).await;
    world.advance_secs(2 * WEEK);
    let ended = VacuumOptions {
        ended_attempts: BTreeSet::from([foreign]),
        ..VacuumOptions::default()
    };
    let report = vacuum(&mut publisher, &ended).await.unwrap();
    assert!(report.deleted.is_empty(), "{report:?}");
    let kept: BTreeSet<_> = report.in_flight.iter().collect();
    assert_eq!(kept, BTreeSet::from([&path, &own.files[0].path]));

    // The log names the writer, and a record without one can be read.
    publish_one(&mut publisher, own).await;
    let version = entry(publisher.snapshot().version());
    let table = world.storage.layout().table(&definition.stream());
    let log = std::fs::read_to_string(format!("/{table}/{version}")).unwrap();
    let info: serde_json::Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    let writer = publisher.writer();
    assert_eq!(info["commitInfo"]["perperWriterId"], writer.to_string());
    let old = r#"{"generation":1,"attempt":2}"#;
    let read: Attempt = serde_json::from_str(old).unwrap();
    assert_eq!((read.attempt, read.writer), (2, None));
    assert_eq!(serde_json::to_string(&read).unwrap(), old);
    let new = serde_json::to_string(&attempt(&publisher, 1)).unwrap();
    assert!(new.contains(&format!(r#""writer":"{writer}""#)), "{new}");
}

/// A similar name is not enough, neither in another folder nor in a spelling that
/// this library never writes.
#[tokio::test]
async fn a_cleaning_up_deletes_only_what_this_library_has_named() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = owner(&world, &definition).await;
    let table = world.storage.layout().table(&definition.stream());
    let write = |path: &str| {
        let path = std::path::PathBuf::from(format!("/{table}/{path}"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    };
    let (writer, unique) = ("a".repeat(32), "c".repeat(32));
    // What this release and the earlier ones have left behind.
    let mut own = BTreeSet::new();
    for directory in ["service", "data/all", "data/0123456789abcdef"] {
        for origin in ["part", "opt"] {
            for start in [String::new(), format!("w{writer}-")] {
                own.insert(format!(
                    "{directory}/{origin}-{start}g1-a1-{unique}.parquet"
                ));
            }
        }
    }
    let mut foreign = Vec::new();
    for directory in [
        "archive",
        "data",
        "data/2026",
        "data/0123456789ABCDEF",
        "old/data/all",
        "service/old",
    ] {
        for origin in ["part", "opt"] {
            for start in [String::new(), format!("w{writer}-")] {
                foreign.push(format!(
                    "{directory}/{origin}-{start}g1-a1-{unique}.parquet"
                ));
            }
        }
    }
    foreign.extend([
        format!("part-g1-a1-{unique}.parquet"),
        format!("data/all/part-w{writer}-g+1-a01-{unique}.parquet"),
        format!("data/all/part-g1-a+1-{unique}.parquet"),
        format!("data/all/opt-g01-a1-{unique}.parquet"),
        format!(
            "service/part-w{}-g1-a1-{unique}.parquet",
            writer.to_uppercase()
        ),
        "service/part-g1-a1-cccccccc-cccc-cccc-cccc-cccccccccccc.parquet".to_owned(),
        format!("service/part-g1-a1-{unique}-2.parquet"),
        format!("service/part-g1-a1-{unique}.parquet.old"),
    ]);
    own.iter().chain(&foreign).for_each(|path| write(path));
    world.advance_secs(2 * WEEK);
    let report = vacuum(&mut publisher, &VacuumOptions::default()).await;
    let report = report.unwrap();
    assert_eq!(report.deleted.iter().cloned().collect::<BTreeSet<_>>(), own);
    assert!(report.in_flight.is_empty(), "{report:?}");
    for path in &foreign {
        let is_there = std::fs::exists(format!("/{table}/{path}")).unwrap();
        assert!(is_there, "{path}");
    }
}

/// A lease is of use only where the cleaning up of the table looks for it.
#[tokio::test]
async fn a_writer_takes_over_only_the_table_it_was_announced_for() {
    let world = World::new();
    let elsewhere = World::new();
    let other = definition("B").stream();
    let definition = definition("A");
    let stream = definition.stream();
    assert_ne!(stream, other);
    let config = || PublisherConfig::new("coordinator");
    for has_table in [false, true] {
        if has_table {
            drop(world.publisher(&definition).await);
        }
        let before = world.objects().await;
        for (storage, stream) in [(&world.storage, other), (&elsewhere.storage, stream)] {
            let lease = WriterLease::start(storage, &stream).await.unwrap();
            let (client, script) = world.reopen_with_ttl("client", DEFAULT_LEASE_TTL);
            let refused = Publisher::<i64>::acquire(&client, lease, definition.clone(), config());
            let refused = refused.await;
            assert!(
                matches!(refused, Err(Error::IdentityMismatch { .. })),
                "{refused:?}"
            );
            let requests = std::mem::take(&mut script.lock().unwrap().requests);
            assert!(requests.is_empty(), "{requests:?}");
            assert_eq!(world.objects().await, before);
        }
    }

    // Another client of the same root is as good, whatever else differs.
    let lease = WriterLease::start(&world.storage, &stream).await.unwrap();
    let client = world.reopen("others", "client");
    let taken = Publisher::<i64>::acquire(&client, lease, definition.clone(), config()).await;
    let mut taken = taken.unwrap();
    assert_eq!(taken.generation(), 2);
    let submission = upload(&client, &definition, attempt(&taken, 1)).await;
    publish_one(&mut taken, submission).await;
}

/// The service file is named after a part, and protected by the writer in its
/// name.
#[tokio::test]
async fn the_parts_of_a_submission_belong_to_its_attempt() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = owner(&world, &definition).await;
    let own = attempt(&publisher, 1);
    let other = WriterLease::start(&world.storage, &definition.stream()).await;
    let submission = upload(&world.storage, &definition, own).await;
    let before = world.objects().await;
    for foreign in [
        Attempt {
            writer: Some(other.unwrap().id()),
            ..own
        },
        Attempt {
            writer: None,
            ..own
        },
        attempt(&publisher, 2),
    ] {
        let mut mixed = submission.clone();
        mixed.parts[0].attempt = foreign;
        let mut report = publisher.publish(vec![mixed]).await.unwrap();
        let refused = report.submissions.remove(0);
        assert!(
            matches!(refused, Err(Error::InvalidInput(_))),
            "{refused:?}"
        );
        assert_eq!(world.objects().await, before, "nothing was uploaded");
    }
    publish_one(&mut publisher, submission).await;
}

#[tokio::test]
async fn a_cleaning_up_ends_with_its_writer() {
    let world = World::new();
    let definition = definition("A");
    let (storage, _) = world.reopen_with_ttl("cleaner", SHORT);
    let lease = suspended(&storage, definition.stream());
    let config = PublisherConfig::new("coordinator");
    let cleaner = Publisher::acquire(&storage, lease, definition.clone(), config);
    let mut cleaner = cleaner.await.unwrap();
    let garbage = abandoned(&world, &definition).await;
    world.advance_secs(2 * WEEK);
    tokio::time::sleep(SHORT).await;
    let refused = vacuum(&mut cleaner, &VacuumOptions::default()).await;
    assert!(matches!(refused, Err(Error::LeaseLost(_))), "{refused:?}");

    let mut next = world.publisher(&definition).await;
    let report = vacuum(&mut next, &VacuumOptions::default()).await.unwrap();
    assert_eq!(report.deleted, [garbage]);
}

/// A process that has remembered a version, for readers, cleans up after others
/// have published the next one.
#[tokio::test]
async fn a_cleaning_up_does_not_rely_on_a_remembered_version() {
    let world = World::new();
    let definition = definition("A");
    let stream = definition.stream();
    let (storage, _) = world.reopen_with_ttl("cleaner", DEFAULT_LEASE_TTL);
    let loaded = LoadedVersions::new(1024 * 1024);
    let storage = storage.remembering(loaded.clone()).unwrap();
    drop(acquire(&storage, &definition).await);
    storage.settle_releases().await.unwrap();
    let mut cleaner = acquire(&storage, &definition).await;
    let garbage = abandoned(&world, &definition).await;

    let start = || WriterLease::start(&world.storage, &stream);
    let lease = start().await.unwrap();
    let mut other = beside(standing(&cleaner), &world.storage, &definition, lease).await;
    let known = cleaner.snapshot().version();
    let history = History::<i64>::new(&storage, stream).without_pins();
    for version in [None, Some(known)] {
        let snapshot = history.snapshot(version).await.unwrap().unwrap();
        assert_eq!(snapshot.version(), known);
    }
    assert!(loaded.bytes() > 0);

    // The other writer ends, so only the new version still names its files.
    let submission = upload(&world.storage, &definition, attempt(&other, 1)).await;
    publish_one(&mut other, submission).await;
    let next = other.snapshot().version();
    assert_eq!(next, known + 1);
    drop(other);
    world.storage.settle_releases().await.unwrap();
    // A third one lives and has not published its file yet.
    let lease = start().await.unwrap();
    let id = Attempt {
        generation: cleaner.generation(),
        attempt: 1,
        writer: Some(lease.id()),
    };
    let waiting = upload(&world.storage, &definition, id).await;
    world.advance_secs(2 * WEEK);

    let report = vacuum(&mut cleaner, &VacuumOptions::default()).await;
    let report = report.unwrap();
    assert_eq!(report.deleted, [garbage]);
    assert_eq!(report.in_flight, [waiting.files[0].path.clone()]);
    let latest = history.snapshot(None).await.unwrap().unwrap();
    assert_eq!(latest.version(), next);
    check_complete(&world, &definition, true).await;
}

/// Whoever still holds a clone, like an error or a publisher that somebody has
/// kept, does not keep the lease.
#[tokio::test]
async fn a_released_writer_has_ended_for_all_its_clones() {
    let world = World::new();
    let definition = definition("A");
    let lease = WriterLease::start(&world.storage, &definition.stream()).await;
    let lease = lease.unwrap();
    let config = PublisherConfig::new("coordinator");
    let kept = Publisher::acquire(&world.storage, lease.clone(), definition.clone(), config);
    let mut kept: Publisher<i64> = kept.await.unwrap();
    let submission = upload(&world.storage, &definition, attempt(&kept, 1)).await;
    let path = submission.files[0].path.clone();
    assert_eq!(leases(&world, &definition, "writers").len(), 1);
    lease.release().await.unwrap();
    assert!(leases(&world, &definition, "writers").is_empty());
    assert!(lease.lapsed().is_some());
    let refused = kept.publish(vec![submission]).await;
    assert!(matches!(refused, Err(Error::LeaseLost(_))), "{refused:?}");
    lease.release().await.unwrap();

    world.advance_secs(2 * WEEK);
    let mut next = world.publisher(&definition).await;
    let report = vacuum(&mut next, &VacuumOptions::default()).await.unwrap();
    assert!(report.deleted.contains(&path), "{report:?}");
}
