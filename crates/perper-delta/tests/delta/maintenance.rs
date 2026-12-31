//! `OPTIMIZE` and `VACUUM` (spec §5.5, §7.4).

use std::collections::BTreeSet;
use std::time::Duration;

use bytes::Bytes;
use perper_core::identity::PublishConfig;
use perper_delta::Error;
use perper_delta::catalog::DatasetDefinition;
use perper_delta::maintenance::{
    FileGroup, GroupState, MaintenanceConfig, OptimizePlan, Trigger, VacuumOptions,
};
use perper_delta::publisher::{PartOutcome, Publisher, PublisherConfig};
use perper_delta::reader::{History, ScanRequest};
use perper_delta::table::Requirement;

use crate::common::*;
use crate::protecting::leases;

const DAY: u64 = 24 * 60 * 60;
const CYCLE: u64 = 1000;

fn publish_config() -> PublishConfig {
    PublishConfig::default()
}

/// Publishes one file with ten rows from `start` on.
async fn add_file(world: &World, publisher: &mut Publisher<i64>, start: i64) {
    let id = attempt(publisher, 1);
    let batch = keyed(start..=start + 9);
    let definition = definition("A");
    let submission = submit(
        &world.storage,
        &definition,
        id,
        "p",
        (start, start + 9),
        &batch,
    )
    .await;
    publish_one(publisher, submission).await;
}

fn plan(world: &World, publisher: &Publisher<i64>) -> OptimizePlan {
    use perper_delta::clock::Clock as _;
    let config = MaintenanceConfig::default();
    let now = world.clock.wall_millis();
    OptimizePlan::new(publisher.snapshot(), &publish_config(), &config, now)
}

fn data(plan: &OptimizePlan) -> &GroupState {
    &plan.groups[&FileGroup::Data(None)]
}

async fn maintain(
    publisher: &mut Publisher<i64>,
    options: &VacuumOptions,
) -> perper_delta::maintenance::MaintenanceReport {
    let config = MaintenanceConfig::default();
    publisher
        .maintain(&publish_config(), &config, CYCLE, options)
        .await
        .unwrap()
}

async fn files_in_store(world: &World) -> usize {
    let objects = world.objects().await;
    objects
        .iter()
        .filter(|path| path.contains("/data/"))
        .count()
}

#[tokio::test]
async fn thirty_two_small_files_start_one_cycle() {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    for index in 0..31 {
        add_file(&world, &mut publisher, index * 10).await;
    }
    let state = plan(&world, &publisher);
    assert_eq!((data(&state).small_files, data(&state).trigger), (31, None));
    assert!(state.is_empty());
    add_file(&world, &mut publisher, 310).await;
    let state = plan(&world, &publisher);
    assert_eq!(data(&state).trigger, Some(Trigger::Count));

    let coverage = publisher.snapshot().coverage_records().to_vec();
    let report = maintain(&mut publisher, &VacuumOptions::default()).await;
    assert_eq!(
        (report.optimize.files_before, report.optimize.files_after),
        (64, 2)
    );
    assert!(report.vacuum.deleted.is_empty(), "nothing is old enough");
    let snapshot = publisher.snapshot();
    assert_eq!(snapshot.files().len(), 1);
    assert_eq!(snapshot.coverage_records(), coverage);
    let all = read(&world.storage, &definition("A"), "p", (0, 319), None).await;
    assert_eq!(all, keyed(0..=319));

    // The merged file does not start another cycle, however old it gets.
    world.advance_secs(3 * DAY);
    let state = plan(&world, &publisher);
    assert_eq!((data(&state).small_files, data(&state).trigger), (0, None));
    let version = publisher.snapshot().version();
    let report = maintain(&mut publisher, &VacuumOptions::default()).await;
    assert_eq!(
        (report.optimize.version, publisher.snapshot().version()),
        (None, version)
    );
}

#[tokio::test]
async fn a_lone_old_file_waits_for_company_and_keeps_its_age() {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    add_file(&world, &mut publisher, 0).await;
    let published_at = publisher.snapshot().files()[0].1;
    world.advance_secs(DAY - 1);
    let state = plan(&world, &publisher);
    assert_eq!(data(&state).trigger, None);
    assert_eq!(state.next_check_at, Some(published_at + 86_400_000));
    world.advance_secs(1);
    let state = plan(&world, &publisher);
    assert_eq!(data(&state).trigger, Some(Trigger::Age));
    assert!(state.is_empty(), "one file cannot be merged");

    // After a restart the second file is enough at once.
    drop(publisher);
    let mut publisher = world.publisher(&definition("A")).await;
    add_file(&world, &mut publisher, 10).await;
    let state = plan(&world, &publisher);
    assert_eq!(data(&state).oldest_published_at, Some(published_at));
    assert_eq!(
        (data(&state).trigger, data(&state).merges.len()),
        (Some(Trigger::Age), 1)
    );
    maintain(&mut publisher, &VacuumOptions::default()).await;
    assert_eq!(publisher.snapshot().files().len(), 1);
}

/// A file that only the log knows: name, physical partition, keys and size.
type Declared<'a> = (&'a str, &'a str, (i64, i64), u64);

/// The log is all a plan looks at, so files can be declared freely.
fn declare(world: &World, definition: &DatasetDefinition, files: &[Declared<'_>]) {
    let mut lines = String::new();
    for (name, physical, (first, last), size) in files {
        let stats = format!(
            r#"{{\"numRecords\":1,\"minValues\":{{\"ts\":{first},\"__perper_logical\":\"p\"}},\"maxValues\":{{\"ts\":{last},\"__perper_logical\":\"p\"}}}}"#
        );
        lines += &format!(
            r#"{{"add":{{"path":"data/{name}","partitionValues":{{"__perper_kind":"data","__perper_physical":"{physical}"}},"size":{size},"modificationTime":0,"dataChange":true,"stats":"{stats}"}}}}"#
        );
        lines.push('\n');
    }
    let table = world.storage.layout().table(&definition.stream());
    std::fs::write(
        format!("/{table}/_delta_log/00000000000000000001.json"),
        lines,
    )
    .unwrap();
}

#[tokio::test]
async fn small_means_below_half_of_the_target() {
    let world = World::new();
    let definition = definition("A");
    let publisher = world.publisher(&definition).await;
    declare(
        &world,
        &definition,
        &[
            ("a", "x", (0, 0), 12 * MIB),
            ("b", "x", (1, 1), 16 * MIB),
            ("c", "x", (2, 2), 12 * MIB),
            ("d", "y", (3, 3), 8 * MIB),
            ("e", "y", (4, 4), 31 * MIB),
            ("f", "z", (5, 5), 7 * MIB),
        ],
    );
    let history = History::<i64>::new(&world.storage, definition.stream());
    let snapshot = history.snapshot(None).await.unwrap().unwrap();
    let config = MaintenanceConfig::default();
    let states = |target| {
        let publish = PublishConfig::new(target, 0).unwrap();
        let plan = OptimizePlan::new(&snapshot, &publish, &config, i64::MAX);
        ["x", "y", "z"].map(|name| plan.groups[&FileGroup::Data(Some(name.into()))].clone())
    };
    let [x, y, z] = states(32 * MIB);
    assert_eq!([x.small_files, y.small_files, z.small_files], [2, 1, 1]);
    assert_eq!(
        x.merges,
        [["data/a", "data/b"]],
        "28 MiB fit, 40 MiB would not"
    );
    assert!(y.merges.is_empty(), "39 MiB do not fit");
    assert!(z.merges.is_empty(), "directories are never mixed");
    let [x, y, z] = states(16 * MIB);
    assert_eq!([x.small_files, y.small_files, z.small_files], [0, 0, 1]);
    drop(publisher);
}

/// Merges of the past have made files that span days. New small files are still
/// merged with those beside them, and never across the days.
#[tokio::test]
async fn files_that_span_days_do_not_bring_others_together() {
    let world = World::new();
    let definition = definition("A");
    let publisher = world.publisher(&definition).await;
    declare(
        &world,
        &definition,
        &[
            // Not in key order, which the log does not promise.
            ("late-2", "x", (121, 122), MIB),
            ("late-1", "x", (120, 121), MIB),
            ("wide-1", "x", (0, 120), 10 * MIB),
            ("wide-2", "x", (1, 130), 10 * MIB),
            ("wide-3", "x", (2, 140), 10 * MIB),
            ("early-1", "x", (20, 21), MIB),
            ("full-1", "x", (60, 61), 16 * MIB),
            ("middle-1", "x", (100, 101), MIB),
            // Two that overlap each other are neighbours all the same.
            ("middle-2", "x", (100, 103), MIB),
            ("full-2", "x", (110, 111), 16 * MIB),
        ],
    );
    let history = History::<i64>::new(&world.storage, definition.stream());
    let snapshot = history.snapshot(None).await.unwrap().unwrap();
    let config = MaintenanceConfig::default();
    let plan = OptimizePlan::new(&snapshot, &publish_config(), &config, i64::MAX);
    assert_eq!(
        plan.groups[&FileGroup::Data(Some("x".into()))].merges,
        [
            ["data/wide-3", "data/early-1"],
            ["data/middle-1", "data/middle-2"],
            ["data/late-1", "data/late-2"],
        ]
    );
    drop(publisher);
}

/// Files that would all fit together stay apart where the configuration says.
#[tokio::test]
async fn merges_never_cross_a_separating_key() {
    let world = World::new();
    let definition = definition("A");
    let publisher = world.publisher(&definition).await;
    declare(
        &world,
        &definition,
        &[
            ("before-1", "x", (80, 90), MIB),
            ("before-2", "x", (91, 99), MIB),
            ("from-1", "x", (100, 100), MIB),
            ("from-2", "x", (101, 110), MIB),
            ("from-3", "x", (150, 160), MIB),
            // On both sides of 200, and beside each other.
            ("both-1", "x", (170, 200), MIB),
            ("both-2", "x", (175, 205), MIB),
            ("after-1", "x", (201, 202), MIB),
            ("after-2", "x", (203, 204), MIB),
            // No merge can ever come for these.
            ("across-1", "y", (99, 100), MIB),
            ("across-2", "y", (99, 200), MIB),
        ],
    );
    let history = History::<i64>::new(&world.storage, definition.stream());
    let snapshot = history.snapshot(None).await.unwrap().unwrap();
    let states = |separating_keys| {
        let config = MaintenanceConfig {
            separating_keys,
            ..MaintenanceConfig::default()
        };
        let plan = OptimizePlan::new(&snapshot, &publish_config(), &config, i64::MAX);
        let [x, y] =
            ["x", "y"].map(|name| plan.groups[&FileGroup::Data(Some(name.into()))].clone());
        (x, y)
    };
    let (x, y) = states(vec![]);
    assert_eq!([x.merges[0].len(), y.merges[0].len()], [9, 2]);

    let (x, y) = states(vec![200, 100]);
    let expected: [&[&str]; 3] = [
        &["data/before-1", "data/before-2"],
        &["data/from-1", "data/from-2", "data/from-3"],
        &["data/after-1", "data/after-2"],
    ];
    assert_eq!(x.merges, expected);
    assert!(y.merges.is_empty());
    // They are small, but neither their number nor their age asks for a cycle.
    assert_eq!(
        (y.small_files, y.oldest_published_at, y.trigger),
        (2, None, None)
    );
    drop(publisher);
}

/// Late files are not collected across the others, and all rows stay.
#[tokio::test]
async fn merged_files_stay_narrow_when_files_come_late() {
    const FILES: i64 = 48;
    const KEYS: i64 = 5000;
    // The values do not compress, so the size of a file follows its rows.
    let noise = |keys: std::ops::Range<i64>| {
        rows(keys.map(|key| {
            let mixed = (key as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mixed = (mixed ^ (mixed >> 29)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            (key, (mixed ^ (mixed >> 32)) as f64)
        }))
    };
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let mut publish = publish_config();
    let config = MaintenanceConfig {
        min_small_files: 4,
        ..MaintenanceConfig::default()
    };
    // Every fourth is missing at first and comes after all the others.
    let in_time = (0..FILES).filter(|at| at % 4 != 3);
    let late = (0..FILES).filter(|at| at % 4 == 3);
    let mut merges = 0;
    for at in in_time.chain(late) {
        let (first, end) = (at * KEYS, (at + 1) * KEYS);
        let id = attempt(&publisher, 1);
        let keys = (first, end - 1);
        let batch = noise(first..end);
        let submission = submit(&world.storage, &definition, id, "p", keys, &batch).await;
        publish_one(&mut publisher, submission).await;
        if at == 0 {
            // Four files fit together, five do not.
            let size = publisher.snapshot().files()[0].0.size_bytes;
            publish = PublishConfig::new(size * 9 / 2, 0).unwrap();
        }
        let options = VacuumOptions::default();
        let done = publisher.maintain(&publish, &config, CYCLE, &options).await;
        merges += data(&done.unwrap().plan).merges.len();
    }
    // In time come nine times four files. Of the late ones 11 and 15 have no
    // file between them, and neither have 27 and 31, which makes the four that
    // start a cycle. 43 and 47 wait for more, and the other six find no room.
    let files = publisher.snapshot().files();
    assert_eq!((merges, files.len()), (9 + 2, 9 + 2 + 2 + 6));
    let spans = files.iter().map(|(file, _)| file.max_key - file.min_key);
    let widest = spans.max().unwrap();
    assert!(widest < 6 * KEYS, "a file spans {widest} keys");
    let every = (0, FILES * KEYS - 1);
    let all = read(&world.storage, &definition, "p", every, None).await;
    assert_eq!(all, noise(0..FILES * KEYS));
}

#[tokio::test]
async fn publications_go_on_during_optimize_and_stale_merges_are_dropped() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    for index in 0..32 {
        add_file(&world, &mut publisher, index * 10).await;
    }
    let history = History::<i64>::new(&world.storage, definition.stream());
    let request = ScanRequest::new(range(0, 319), Requirement::partitions(["p"]));
    let pinned = history.snapshot(None).await.unwrap().unwrap();
    let mut reading = pinned
        .scan(ScanRequest {
            batch_rows: 15,
            ..request.clone()
        })
        .unwrap();
    let first = reading.next_batch().await.unwrap().unwrap();

    let snapshot = publisher.snapshot().clone();
    let state = plan(&world, &publisher);
    let id = attempt(&publisher, CYCLE);
    let prepared = snapshot.prepare_optimize(&state, id).await.unwrap();
    let rival = snapshot.prepare_optimize(&state, id).await.unwrap();
    // Arrives between the merge and its commit.
    add_file(&world, &mut publisher, 320).await;
    let (report, _) = publisher.commit_optimize(prepared).await.unwrap();
    assert_eq!((report.files_before, report.stale_merges), (64, 0));
    assert_eq!(publisher.snapshot().files().len(), 2);
    let version = publisher.snapshot().version();
    let (report, _) = publisher.commit_optimize(rival).await.unwrap();
    assert_eq!((report.version, report.stale_merges), (None, 2));
    assert_eq!(publisher.snapshot().version(), version);
    assert_eq!(
        read(&world.storage, &definition, "p", (0, 329), None).await,
        keyed(0..=329)
    );

    let next = first.last.key + 1;
    // The reader stays on its version, and its position is valid in the new.
    let mut rest = vec![first.rows.clone()];
    while let Some(batch) = reading.next_batch().await.unwrap() {
        rest.push(batch.rows);
    }
    let all = arrow::compute::concat_batches(&first.rows.schema(), &rest).unwrap();
    assert_eq!(all, keyed(0..=319));
    let resumed = ScanRequest {
        resume_after: Some(first.last),
        ..request
    };
    let resumed = history
        .scan(resumed, None)
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(resumed, keyed(next..=319));
}

#[tokio::test]
async fn a_lost_optimize_answer_is_settled_by_the_log() {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    for index in 0..32 {
        add_file(&world, &mut publisher, index * 10).await;
    }
    let version = publisher.snapshot().version() + 1;
    world.fault(&format!("{version:020}.json"), Fault::LoseAnswer);
    let report = maintain(&mut publisher, &VacuumOptions::default()).await;
    assert_eq!(report.optimize.version, Some(version));
    let all = read(&world.storage, &definition("A"), "p", (0, 319), None).await;
    assert_eq!(all, keyed(0..=319));
}

/// A table with 32 replaced data files, all older than the retention.
async fn with_expired_files(world: &World) -> Publisher<i64> {
    let mut publisher = world.publisher(&definition("A")).await;
    for index in 0..32 {
        add_file(world, &mut publisher, index * 10).await;
    }
    maintain(&mut publisher, &VacuumOptions::default()).await;
    world.advance_secs(7 * DAY + 1);
    publisher
}

#[tokio::test]
async fn vacuum_waits_for_the_retention_and_spares_other_areas() {
    let world = World::new();
    let definition = definition("A");
    let stream = definition.stream();
    let mut publisher = world.publisher(&definition).await;
    let artifact = world
        .storage
        .put_artifact(&stream, "raw", Bytes::from_static(b"original"))
        .await
        .unwrap();
    for index in 0..32 {
        add_file(&world, &mut publisher, index * 10).await;
    }
    let old = publisher.snapshot().version();
    maintain(&mut publisher, &VacuumOptions::default()).await;
    // Something foreign, inside the table and next to it.
    let table = format!("/{}", world.storage.layout().table(&stream));
    std::fs::write(format!("{table}/data/all/original.parquet"), "x").unwrap();
    std::fs::write(format!("{table}/../neighbour.parquet"), "x").unwrap();

    world.advance_secs(7 * DAY - 1);
    let report = maintain(&mut publisher, &VacuumOptions::default()).await;
    assert!(report.vacuum.deleted.is_empty());
    assert_eq!(files_in_store(&world).await, 34);
    world.advance_secs(2);
    let report = maintain(&mut publisher, &VacuumOptions::default()).await;
    assert_eq!(report.vacuum.deleted.len(), 64, "data and service files");
    assert!(report.vacuum.bytes > 0);
    assert_eq!(
        files_in_store(&world).await,
        2,
        "the merged and the foreign file"
    );
    assert!(std::fs::exists(format!("{table}/../neighbour.parquet")).unwrap());
    assert!(
        world
            .storage
            .read_artifact(&stream, &artifact)
            .await
            .is_ok()
    );

    let fresh = world.reopen("team", "fresh");
    assert_eq!(
        read(&fresh, &definition, "p", (0, 319), None).await,
        keyed(0..=319)
    );
    let expired = History::<i64>::new(&fresh, stream)
        .snapshot(Some(old))
        .await;
    assert!(
        matches!(expired, Err(Error::VersionUnavailable { .. })),
        "{expired:?}"
    );
    let report = maintain(&mut publisher, &VacuumOptions::default()).await;
    assert!(
        report.vacuum.deleted.is_empty(),
        "deleted files are not reported again"
    );
}

#[tokio::test]
async fn protected_versions_and_open_readers_keep_their_files() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = with_expired_files(&world).await;
    let old = publisher.snapshot().version() - 1;
    let history = History::<i64>::new(&world.storage, definition.stream());

    // By name, for readers in other processes.
    let protect = VacuumOptions {
        protected_versions: BTreeSet::from([old]),
        ..VacuumOptions::default()
    };
    assert!(
        maintain(&mut publisher, &protect)
            .await
            .vacuum
            .deleted
            .is_empty()
    );

    // By an open snapshot in this process.
    let snapshot = history.snapshot(Some(old)).await.unwrap().unwrap();
    let report = maintain(&mut publisher, &VacuumOptions::default()).await;
    assert!(report.vacuum.deleted.is_empty());
    std::fs::remove_dir_all(world.directory.path().join("cache")).unwrap();
    let request = ScanRequest::new(range(0, 319), Requirement::partitions(["p"]));
    let all = snapshot.scan(request).unwrap().collect().await.unwrap();
    assert_eq!(all, keyed(0..=319));

    // One path alone.
    drop(snapshot);
    let path = {
        let snapshot = history.snapshot(Some(old)).await.unwrap().unwrap();
        snapshot.files()[0].0.path.clone()
    };
    let protect = VacuumOptions {
        protected_paths: BTreeSet::from([path.clone()]),
        ..VacuumOptions::default()
    };
    let report = maintain(&mut publisher, &protect).await;
    assert_eq!(report.vacuum.deleted.len(), 63);
    assert!(!report.vacuum.deleted.contains(&path));
}

#[tokio::test]
async fn unpublished_files_stay_until_their_attempt_has_ended() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    add_file(&world, &mut publisher, 0).await;
    let slow = attempt(&publisher, 5);
    let submission = submit(
        &world.storage,
        &definition,
        slow,
        "p",
        (10, 19),
        &keyed(10..=19),
    )
    .await;
    let dead = attempt(&publisher, 6);
    submit(
        &world.storage,
        &definition,
        dead,
        "p",
        (20, 29),
        &keyed(20..=29),
    )
    .await;
    world.advance_secs(30 * DAY);

    let report = maintain(&mut publisher, &VacuumOptions::default()).await;
    assert!(report.vacuum.deleted.is_empty());
    assert_eq!(report.vacuum.in_flight.len(), 2);
    let ended = VacuumOptions {
        ended_attempts: BTreeSet::from([dead]),
        ..VacuumOptions::default()
    };
    let report = maintain(&mut publisher, &ended).await;
    assert_eq!(
        (report.vacuum.deleted.len(), report.vacuum.in_flight.len()),
        (1, 1)
    );
    // The slow attempt can still publish.
    let outcome = publish_one(&mut publisher, submission).await;
    assert!(matches!(outcome, PartOutcome::Published { .. }));

    // A takeover alone does not end the attempts of a writer that still lives.
    submit(
        &world.storage,
        &definition,
        slow,
        "p",
        (30, 39),
        &keyed(30..=39),
    )
    .await;
    let mut next = world.publisher(&definition).await;
    world.advance_secs(30 * DAY);
    let report = maintain(&mut next, &VacuumOptions::default()).await;
    assert_eq!(
        (report.vacuum.deleted.len(), report.vacuum.in_flight.len()),
        (0, 1)
    );
    drop(publisher);
    world.storage.settle_releases().await.unwrap();
    let report = maintain(&mut next, &VacuumOptions::default()).await;
    let abandoned = report
        .vacuum
        .deleted
        .iter()
        .filter(|path| path.contains("-g1-a5-"));
    assert_eq!((abandoned.count(), report.vacuum.in_flight.len()), (1, 0));
}

#[tokio::test]
async fn a_failed_optimize_deletes_nothing() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = with_expired_files(&world).await;
    for index in 32..64 {
        add_file(&world, &mut publisher, index * 10).await;
    }
    let stored = files_in_store(&world).await;
    let config = MaintenanceConfig::default();
    let options = VacuumOptions::default();

    // The merged file cannot be uploaded.
    world.fault("opt-", Fault::Refuse);
    let failed = publisher
        .maintain(&publish_config(), &config, CYCLE, &options)
        .await;
    assert!(failed.is_err());
    assert_eq!(files_in_store(&world).await, stored);

    // The commit stays without an answer.
    let version = publisher.snapshot().version() + 1;
    for _ in 0..4 {
        world.fault(&format!("{version:020}.json"), Fault::Refuse);
    }
    let failed = publisher
        .maintain(&publish_config(), &config, CYCLE, &options)
        .await;
    assert!(matches!(failed, Err(Error::UnknownOutcome(_))));
    assert_eq!(files_in_store(&world).await, stored + 1);

    // While its fate is open, a verified cycle keeps its files and cleans up the
    // others, however old they are.
    let [lease]: [_; 1] = leases(&world, &definition, "commits").try_into().unwrap();
    let lease = std::fs::read(lease).unwrap();
    let lease: serde_json::Value = serde_json::from_slice(&lease).unwrap();
    world.advance_secs(7 * DAY + 1);
    let quiet = MaintenanceConfig {
        min_small_files: 1000,
        max_small_file_age: Duration::MAX,
        ..config.clone()
    };
    let ended = VacuumOptions {
        ended_attempts: BTreeSet::from([attempt(&publisher, CYCLE)]),
        ..VacuumOptions::default()
    };
    let report = publisher
        .maintain(&publish_config(), &quiet, CYCLE, &ended)
        .await
        .unwrap();
    let is_input = |path: &&String| path.contains("/part-");
    assert_eq!(report.vacuum.deleted.iter().filter(is_input).count(), 64);
    let registered = lease["paths"].as_array().unwrap().iter();
    let registered: BTreeSet<_> = registered.map(|path| path.as_str().unwrap()).collect();
    let kept: BTreeSet<_> = report.vacuum.in_flight.iter().map(String::as_str).collect();
    assert_eq!(kept, registered);
    assert!(kept.iter().any(|path| path.starts_with("data/")));

    // Once settled, the same cycle succeeds.
    let report = publisher
        .maintain(&publish_config(), &config, CYCLE, &options)
        .await
        .unwrap();
    assert_eq!(report.optimize.version, Some(version));
    assert_eq!(
        read(&world.storage, &definition, "p", (0, 639), None).await,
        keyed(0..=639)
    );
}

#[tokio::test]
async fn a_fenced_coordinator_neither_merges_nor_deletes() {
    let world = World::new();
    let mut old = with_expired_files(&world).await;
    let stored = files_in_store(&world).await;
    let _new = world.publisher(&definition("A")).await;
    let config = MaintenanceConfig::default();
    let options = VacuumOptions::default();
    let result = old
        .maintain(&publish_config(), &config, CYCLE, &options)
        .await;
    assert!(matches!(result, Err(Error::Fenced { .. })));
    assert_eq!(files_in_store(&world).await, stored);
}

#[tokio::test]
async fn the_retention_is_a_setting_of_the_table() {
    let world = World::new();
    let definition: DatasetDefinition = definition("A");
    let config = PublisherConfig {
        retention: Duration::from_secs(60),
        ..PublisherConfig::new("coordinator")
    };
    let mut publisher = take_over::<i64>(&world.storage, &definition, config)
        .await
        .unwrap();
    assert_eq!(publisher.snapshot().retention(), Duration::from_secs(60));
    for index in 0..32 {
        add_file(&world, &mut publisher, index * 10).await;
    }
    maintain(&mut publisher, &VacuumOptions::default()).await;
    world.advance_secs(61);
    let report = maintain(&mut publisher, &VacuumOptions::default()).await;
    assert_eq!(report.vacuum.deleted.len(), 64);
}

/// Callers run these on their own tasks, so every future has to be `Send`.
#[tokio::test]
async fn all_operations_can_be_spawned() {
    fn spawnable(_: impl Future + Send) {}
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let snapshot = publisher.snapshot().clone();
    let state = plan(&world, &publisher);
    let mut writer = writer(
        &world.storage,
        &definition,
        attempt(&publisher, 1),
        options(MIB, 1.0),
    );
    let history = History::<i64>::new(&world.storage, definition.stream());
    let requirement = Requirement::partitions(["p"]);
    let request = ScanRequest::new(range(0, 9), requirement.clone());
    let (config, options) = (MaintenanceConfig::default(), VacuumOptions::default());
    spawnable(writer.poll());
    spawnable(writer.finish());
    spawnable(writer.stop());
    spawnable(history.find_gaps(&range(0, 9), &requirement, None));
    spawnable(async { history.scan(request, None).await?.collect().await });
    spawnable(snapshot.prepare_optimize(&state, attempt(&publisher, 1)));
    spawnable(world.storage.list_instances(None, &Default::default()));
    spawnable(world.storage.recover_catalog());
    spawnable(publisher.maintain(&publish_config(), &config, CYCLE, &options));
}
