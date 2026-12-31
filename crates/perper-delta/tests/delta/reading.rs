//! Independent reads of any version (spec §5.3, §5.4).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use perper_core::identity::{Digest, PartId};
use perper_core::interval::{ClosedRange, Interval};
use perper_delta::Error;
use perper_delta::reader::{History, ScanRequest};
use perper_delta::revision::Revision;
use perper_delta::service::{InputRef, Part};
use perper_delta::table::{Requirement, Snapshot};
use perper_delta::terms::Terms;
use perper_delta::writer::WriterOptions;

use crate::common::*;

#[tokio::test]
async fn gaps_are_exact_on_empty_partial_full_and_pinned_versions() {
    let world = World::new();
    let definition = definition("A");
    let history = History::<i64>::new(&world.storage, definition.stream());
    let p = Requirement::partitions(["p"]);
    let query = range(0, 299);
    assert_eq!(
        history.find_gaps(&query, &p, None).await.unwrap(),
        [interval(0, 299)]
    );
    assert!(matches!(
        history.find_gaps(&range(5, 4), &p, None).await,
        Err(Error::InvalidRange(_))
    ));
    let nothing = history
        .scan(ScanRequest::new(query.clone(), p.clone()), None)
        .await;
    assert!(matches!(nothing, Err(Error::Uninitialized(_))));
    assert!(history.find_gaps(&query, &p, Some(0)).await.is_err());

    let mut publisher = world.publisher(&definition).await;
    assert_eq!(
        history.find_gaps(&query, &p, None).await.unwrap(),
        [interval(0, 299)]
    );
    let mut versions = Vec::new();
    for (start, end) in [(0_i64, 99), (200, 299), (100, 199)] {
        let id = attempt(&publisher, start.unsigned_abs());
        // The last interval is proven empty.
        let batch = if start == 100 {
            keyed(0..=99).slice(0, 0)
        } else {
            keyed(start..=end)
        };
        let submission = submit(&world.storage, &definition, id, "p", (start, end), &batch).await;
        publish_one(&mut publisher, submission).await;
        versions.push(publisher.snapshot().version());
    }
    world.take_requests();
    let reader = world.reopen("team", "fresh");
    let fresh = History::<i64>::new(&reader, definition.stream());
    let gaps = [vec![interval(100, 299)], vec![interval(100, 199)], vec![]];
    for (version, expected) in versions.iter().zip(&gaps) {
        assert_eq!(
            &fresh.find_gaps(&query, &p, Some(*version)).await.unwrap(),
            expected
        );
    }
    assert!(fresh.find_gaps(&query, &p, None).await.unwrap().is_empty());
    assert!(matches!(
        fresh.find_gaps(&query, &p, Some(99)).await,
        Err(Error::VersionUnavailable { version: 99, .. })
    ));
    assert!(
        fresh
            .find_gaps(&query, &Requirement::default(), None)
            .await
            .is_err()
    );

    // A gap in one of several required partitions is a gap.
    let both = Requirement::partitions(["p", "q"]);
    assert_eq!(
        fresh.find_gaps(&query, &both, None).await.unwrap(),
        [interval(0, 299)]
    );

    let request = ScanRequest::new(query.clone(), p.clone());
    let partial = fresh.scan(request.clone(), Some(versions[1])).await;
    match partial {
        Err(Error::Uncovered { first_gap }) => assert_eq!(first_gap, "[100, 199]"),
        other => panic!("{other:?}"),
    }
    let all = fresh
        .scan(request, None)
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(all.num_rows(), 200);
}

#[tokio::test]
async fn checking_coverage_reads_no_rows() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let id = attempt(&publisher, 1);
    let submission = submit(&world.storage, &definition, id, "p", (0, 9), &keyed(0..=9)).await;
    publish_one(&mut publisher, submission).await;
    world.take_requests();
    let history = History::<i64>::new(&world.storage, definition.stream());
    history
        .find_gaps(&range(0, 9), &Requirement::partitions(["p"]), None)
        .await
        .unwrap();
    let requests = world.take_requests();
    assert!(!requests.is_empty());
    assert!(
        !requests.iter().any(|request| request.contains("/data/")),
        "{requests:?}"
    );
}

/// Eight logical partitions over three writers and date-only directories.
#[tokio::test]
async fn logical_and_physical_partitions_are_independent() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let names: Vec<String> = (0..8).map(|index| format!("s{index}")).collect();
    let mut submissions = Vec::new();
    for (shard, members) in names.chunks(3).enumerate() {
        let id = attempt(&publisher, shard as u64);
        let mut writer = writer(&world.storage, &definition, id, WriterOptions::default());
        for name in members {
            writer.assign(assignment(name, 0, Some(29))).unwrap();
        }
        for day in 0..3 {
            for name in members {
                let index: i64 = name[1..].parse().unwrap();
                // Two rows with equal keys per partition and key.
                let batch = rows((day * 10..day * 10 + 10).flat_map(|key| {
                    [0.0, 0.5].map(|half| (key, (index * 1000 + key) as f64 + half))
                }));
                let date = physical(&format!("2026-12-0{}", day + 1));
                writer.push(&partition(name), Some(&date), &batch).unwrap();
                writer
                    .prove(&partition(name), through(day * 10 + 9))
                    .unwrap();
            }
        }
        submissions.push(writer.finish().await.unwrap().submissions.remove(0));
    }
    let report = publisher.publish(submissions).await.unwrap();
    assert!(report.submissions.iter().all(Result::is_ok));
    let snapshot = publisher.snapshot();
    assert_eq!(snapshot.partitions().len(), 8);
    assert_eq!(snapshot.files().len(), 9, "three writers, three dates");

    let one = read(&world.storage, &definition, "s5", (5, 24), None).await;
    assert_eq!(
        one,
        rows((5..25).flat_map(|key| [0.0, 0.5].map(|half| (key, (5000 + key) as f64 + half))))
    );

    // All together: by key, then partition, then position.
    let history = History::<i64>::new(&world.storage, definition.stream());
    let mut request = ScanRequest::new(range(0, 29), Requirement::partitions(&names));
    request.batch_rows = 7;
    let mut scan = history.scan(request.clone(), None).await.unwrap();
    let mut order = Vec::new();
    let mut positions = Vec::new();
    while let Some(batch) = scan.next_batch().await.unwrap() {
        let keys = keys_of(&batch.rows);
        order.extend((0..keys.len()).map(|row| {
            (
                keys[row],
                batch.partitions[row].0.clone(),
                batch.positions[row],
            )
        }));
        positions.push((order.len(), batch.last));
    }
    let expected: Vec<_> = (0..30)
        .flat_map(|key| {
            names
                .iter()
                .flat_map(move |name| [0, 1].map(|seq| (key, name.clone(), seq)))
        })
        .collect();
    assert_eq!(order, expected);

    // A scan continues exactly after the record of any position.
    for (read, position) in positions.into_iter().step_by(11) {
        let resumed = ScanRequest {
            resume_after: Some(position),
            ..request.clone()
        };
        let rest = history
            .scan(resumed, None)
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        let keys: Vec<i64> = expected[read..].iter().map(|(key, ..)| *key).collect();
        assert_eq!(keys_of(&rest), keys);
    }
}

#[tokio::test]
async fn deleting_or_isolating_the_cache_changes_no_result() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    for start in [0, 10] {
        let id = attempt(&publisher, 1);
        let batch = keyed(start..=start + 9);
        let submission = submit(
            &world.storage,
            &definition,
            id,
            "p",
            (start, start + 9),
            &batch,
        )
        .await;
        publish_one(&mut publisher, submission).await;
    }
    let first = read(&world.storage, &definition, "p", (0, 19), None).await;
    world.take_requests();
    let cached = read(&world.storage, &definition, "p", (0, 19), None).await;
    assert!(
        !world
            .take_requests()
            .iter()
            .any(|request| request.ends_with(".parquet"))
    );
    std::fs::remove_dir_all(world.directory.path().join("cache")).unwrap();
    let fetched = read(&world.storage, &definition, "p", (0, 19), None).await;
    assert!(
        world
            .take_requests()
            .iter()
            .any(|request| request.contains("/data/"))
    );
    assert_eq!((&first, &first), (&cached, &fetched));

    // Two scopes over one cache directory do not see each other's copies.
    let count = || {
        std::fs::read_dir(world.directory.path().join("cache/.perper-copies"))
            .unwrap()
            .count()
    };
    let own = count();
    let other = world.reopen("guests", "cache");
    assert_eq!(read(&other, &definition, "p", (0, 19), None).await, first);
    assert_eq!(count(), 2 * own);
}

#[tokio::test]
async fn a_removed_file_is_an_unavailable_version() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let id = attempt(&publisher, 1);
    let submission = submit(&world.storage, &definition, id, "p", (0, 9), &keyed(0..=9)).await;
    let path = submission.files[0].path.clone();
    publish_one(&mut publisher, submission).await;
    let table = world.storage.layout().table(&definition.stream());
    std::fs::remove_file(format!("/{table}/{path}")).unwrap();
    let history = History::<i64>::new(&world.storage, definition.stream());
    let request = ScanRequest::new(range(0, 9), Requirement::partitions(["p"]));
    let mut scan = history.scan(request, None).await.unwrap();
    assert!(matches!(
        scan.next_batch().await,
        Err(Error::VersionUnavailable { .. })
    ));
    assert!(
        scan.next_batch().await.is_err(),
        "a failed scan does not look finished"
    );
}

#[tokio::test]
async fn keys_at_the_edges_of_the_domain_are_exact() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let batch = rows([(i64::MIN, 0.0), (i64::MAX - 1, 1.0), (i64::MAX, 2.0)]);
    let id = attempt(&publisher, 1);
    let whole = (i64::MIN, i64::MAX);
    let submission = submit(&world.storage, &definition, id, "p", whole, &batch).await;
    publish_one(&mut publisher, submission).await;
    let gaps = publisher.snapshot().find_gaps(
        &ClosedRange::new(i64::MIN, i64::MAX),
        &Requirement::partitions(["p"]),
    );
    assert!(gaps.unwrap().is_empty());
    let last = read(&world.storage, &definition, "p", (i64::MAX, i64::MAX), None).await;
    assert_eq!(keys_of(&last), [i64::MAX]);
}

/// Which of the keys from zero on are covered, one by one.
struct Keys(Vec<bool>);

impl Keys {
    fn new(count: i64) -> Self {
        Self(vec![false; usize::try_from(count).unwrap()])
    }

    fn set(&mut self, (start, end): (i64, i64), is_covered: bool) {
        let keys = usize::try_from(start).unwrap()..=usize::try_from(end).unwrap();
        self.0[keys].fill(is_covered);
    }

    fn has(&self, key: i64) -> bool {
        let covered = usize::try_from(key).ok().and_then(|key| self.0.get(key));
        covered.is_some_and(|is_covered| *is_covered)
    }

    /// The longest runs of keys that are covered, or that are not.
    fn runs(&self, (start, end): (i64, i64), covered: bool) -> Vec<Interval<i64>> {
        let mut runs = Vec::new();
        let mut first = None;
        for key in start..=end {
            if self.has(key) == covered {
                first.get_or_insert(key);
            } else if let Some(first) = first.take() {
                runs.push(interval(first, key - 1));
            }
        }
        runs.extend(first.map(|first| interval(first, end)));
        runs
    }

    fn and(&self, other: &Self) -> Self {
        let both = self.0.iter().zip(&other.0);
        Self(both.map(|(one, other)| *one && *other).collect())
    }
}

/// A table with many ranges of partition `p`, one in ten keys. Some touch the
/// next one, a third was computed from input version 2 and the others from 1,
/// and a few were published later. `q` covers the first half of the keys.
struct ManyRanges {
    /// Keeps the files.
    _world: World,
    snapshot: Snapshot<i64>,
    /// What is covered in `p`, from any input version and from 1 and 2.
    covered: [Keys; 3],
    other: Keys,
}

async fn many_ranges(count: i64) -> ManyRanges {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let from = |version| {
        let input = InputRef {
            stream: versioned("source", "A", "1").stream(),
            version,
            ranges: vec![interval(0, count * 10)],
        };
        BTreeMap::from([("src".to_owned(), input)])
    };
    let mut covered = [(); 3].map(|()| Keys::new(count * 10));
    let mut other = Keys::new(count * 10);

    let id = attempt(&publisher, 1);
    let half = (0, count * 5);
    let nothing = keyed(0..=0).slice(0, 0);
    let mut first = submit(&world.storage, &definition, id, "q", half, &nothing).await;
    other.set(half, true);
    let mut second = first.clone();
    second.parts.clear();
    for index in 0..count {
        let start = index * 10;
        let keys = (start, start + if index % 7 == 3 { 9 } else { 4 });
        let version = if index % 3 == 0 { 2 } else { 1 };
        covered[0].set(keys, true);
        covered[usize::try_from(version).unwrap()].set(keys, true);
        let mut number = [1; 32];
        number[..8].copy_from_slice(&index.to_be_bytes());
        let part = Part {
            partition: partition("p"),
            interval: interval(keys.0, keys.1),
            inputs: from(version),
            id: PartId(Digest::from_bytes(number)),
            ..first.parts[0].clone()
        };
        let is_later = index % 1000 == 500;
        if is_later { &mut second } else { &mut first }
            .parts
            .push(part);
    }
    for submission in [first, second] {
        let report = publisher.publish(vec![submission]).await.unwrap();
        report.submissions.into_iter().for_each(|outcomes| {
            outcomes.unwrap();
        });
    }

    // Late rows from version 2 leave holes in what was computed from 1.
    let late: Vec<i64> = (1..count).step_by(97).map(|index| index * 10 + 2).collect();
    let revision = Revision {
        partition: partition("p"),
        physical: None,
        rows: rows(late.iter().map(|key| (*key, -1.0))),
        source_positions: late.iter().map(i64::to_string).collect(),
        inputs: from(2),
        id: PartId(Digest::from_bytes([2; 32])),
        attempt: attempt(&publisher, 2),
    };
    publisher
        .publish_revision(&revision, &Terms::default())
        .await
        .unwrap();
    for key in late {
        covered[1].set((key, key), false);
    }
    ManyRanges {
        snapshot: publisher.snapshot().clone(),
        _world: world,
        covered,
        other,
    }
}

fn from_version(names: &[&str], version: u64) -> Requirement {
    let mut requirement = Requirement::partitions(names.iter().copied());
    if version > 0 {
        requirement.input_versions.insert("src".into(), version);
    }
    requirement
}

#[tokio::test]
async fn gaps_between_thousands_of_ranges_are_exact_and_found_quickly() {
    const COUNT: i64 = 4_000;
    let table = many_ranges(COUNT).await;
    let snapshot = &table.snapshot;
    let whole = (0, COUNT * 10 - 1);

    let coverage = snapshot.coverage(&partition("p"));
    assert_eq!(coverage.intervals(), table.covered[0].runs(whole, true));
    assert!(coverage.intervals().len() > 3_000);
    let other = snapshot.coverage(&partition("q"));
    assert_eq!(other.intervals(), table.other.runs(whole, true));
    assert!(snapshot.coverage(&partition("r")).is_empty());

    let check = |covered: &Keys, requirement: &Requirement, keys: (i64, i64)| {
        let gaps = snapshot
            .find_gaps(&range(keys.0, keys.1), requirement)
            .unwrap();
        assert_eq!(gaps, covered.runs(keys, false), "{keys:?}, {requirement:?}");
        let scan = snapshot.scan(ScanRequest::new(range(keys.0, keys.1), requirement.clone()));
        match scan {
            Ok(_) => assert_eq!(gaps, []),
            Err(Error::Uncovered { first_gap }) => assert_eq!(first_gap, gaps[0].to_string()),
            Err(error) => panic!("{error}"),
        }
    };
    let short = |index: i64| {
        let start = index * 7919 % (COUNT * 10 + 40) - 20;
        (start, start + index % 60)
    };
    let edges = [whole, (-50, COUNT * 10 + 50), (-9, -1), (0, 0), (-1, 0)];
    let both = table.covered[0].and(&table.other);
    let absent = Keys::new(0);
    for keys in edges.into_iter().chain((0..1_000).map(short)) {
        check(&table.covered[0], &from_version(&["p"], 0), keys);
        check(&both, &from_version(&["p", "q"], 0), keys);
        check(&absent, &from_version(&["p", "r"], 0), keys);
    }
    for keys in edges.into_iter().chain((0..40).map(short)) {
        for version in [1, 2, 3] {
            let covered = table.covered.get(version).unwrap_or(&absent);
            check(covered, &from_version(&["p"], version as u64), keys);
        }
    }

    let requirement = from_version(&["p"], 0);
    let began = Instant::now();
    for index in 0..1_000 {
        let (start, end) = short(index);
        snapshot
            .find_gaps(&range(start, end), &requirement)
            .unwrap();
    }
    let elapsed = began.elapsed();
    println!("{elapsed:?} for 1000 calls of find_gaps");
    // It takes minutes when every call merges the ranges again.
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
}
