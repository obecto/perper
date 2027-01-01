//! Replacing published intervals (spec §5.3, §7.2).

use std::collections::BTreeMap;

use perper_core::identity::{Digest, PartId, PublishConfig};
use perper_core::interval::{Bound, Interval};
use perper_delta::Error;
use perper_delta::catalog::DatasetDefinition;
use perper_delta::maintenance::{MaintenanceConfig, VacuumOptions};
use perper_delta::publisher::{PartOutcome, Publisher};
use perper_delta::reader::{History, ScanRequest};
use perper_delta::revision::{Correction, Revision};
use perper_delta::service::{Change, Checkpoint, InputRef, Part};
use perper_delta::table::{Requirement, Snapshot};
use perper_delta::terms::Terms;
use perper_delta::writer::{Proof, WriterOptions};

use crate::common::*;

/// Three submissions of ten keys each. The first two also have rows of the
/// partition `q` in the same files.
async fn published(world: &World, definition: &DatasetDefinition) -> Publisher<i64> {
    let mut publisher = world.publisher(definition).await;
    for start in [0, 10, 20] {
        let id = attempt(&publisher, 1);
        let mut writer = writer(&world.storage, definition, id, WriterOptions::default());
        let batch = keyed(start..=start + 9);
        for name in if start < 20 { &["p", "q"][..] } else { &["p"] } {
            writer
                .assign(assignment(name, start, Some(start + 9)))
                .unwrap();
            writer.push(&partition(name), None, &batch).unwrap();
            let proof = Proof {
                source_position: Some(format!("offset-{}", start + 9)),
                ..through(start + 9)
            };
            writer.prove(&partition(name), proof).unwrap();
        }
        let submission = writer.finish().await.unwrap().submissions.remove(0);
        assert_eq!(submission.files.len(), 1);
        let report = publisher.publish(vec![submission]).await.unwrap();
        assert!(report.submissions[0].is_ok());
    }
    publisher
}

/// New rows for a closed range of the partition `p`.
async fn correction(
    world: &World,
    publisher: &Publisher<i64>,
    id: u8,
    keys: (i64, i64),
    values: &[(i64, f64)],
) -> Correction<i64> {
    let attempt = attempt(publisher, 100 + u64::from(id));
    let batch = rows(values.iter().copied());
    let definition = definition("A");
    Correction {
        id: PartId(Digest::from_bytes([id; 32])),
        based_on: publisher.snapshot().version(),
        submission: submit(&world.storage, &definition, attempt, "p", keys, &batch).await,
    }
}

async fn all_of(snapshot: &Snapshot<i64>, name: &str, end: i64) -> arrow::array::RecordBatch {
    let request = ScanRequest::new(range(0, end), Requirement::partitions([name]));
    snapshot.scan(request).unwrap().collect().await.unwrap()
}

#[tokio::test]
async fn a_corrected_value_replaces_the_old_one_and_pinned_readers_keep_theirs() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = published(&world, &definition).await;
    let old = publisher.snapshot().version();
    let history = History::<i64>::new(&world.storage, definition.stream());
    let pinned = history.snapshot(None).await.unwrap().unwrap();

    // One key inside a file, with the answer lost on the way.
    let fixed = correction(&world, &publisher, 1, (5, 5), &[(5, 99.0)]).await;
    world.fault(&format!("{:020}.json", old + 1), Fault::LoseAnswer);
    let revised = publisher
        .replace_interval(&fixed, &Terms::default())
        .await
        .unwrap();
    assert!(!revised.already_published);
    assert_eq!(revised.record.version, old + 1);
    assert_eq!(revised.record.affected, [interval(5, 5)]);
    let evidence = Checkpoint {
        through: Bound::Included(5),
        source_position: None,
        artifacts: Vec::new(),
    };
    let evidence = vec![evidence];
    assert_eq!(revised.record.change, Change::Correction { evidence });

    let expected = |changed: &[i64]| {
        rows((0..30).map(|key| {
            let is_changed = changed.contains(&key);
            (key, if is_changed { 99.0 } else { key as f64 / 2.0 })
        }))
    };
    let latest = history.snapshot(None).await.unwrap().unwrap();
    assert_eq!(latest.version(), old + 1);
    assert_eq!(all_of(&latest, "p", 29).await, expected(&[5]));
    assert_eq!(all_of(&latest, "q", 19).await, keyed(0..=19));
    assert_eq!(
        latest.revisions_since(old),
        std::slice::from_ref(&revised.record)
    );
    assert_eq!(
        latest.coverage(&partition("p")).intervals(),
        [interval(0, 29)]
    );

    // The earlier version, open since before, and opened by its number.
    assert_eq!(all_of(&pinned, "p", 29).await, keyed(0..=29));
    let fresh = world.reopen("team", "fresh");
    let earlier = read(&fresh, &definition, "p", (0, 29), Some(old)).await;
    assert_eq!(earlier, keyed(0..=29));
    assert!(pinned.revisions_since(0).is_empty());

    // Across two files, and after a restart.
    let mut publisher = world.publisher(&definition).await;
    let values: Vec<_> = (8..=12).map(|key| (key, 99.0)).collect();
    let wide = correction(&world, &publisher, 2, (8, 12), &values).await;
    publisher
        .replace_interval(&wide, &Terms::default())
        .await
        .unwrap();
    let everything = expected(&[5, 8, 9, 10, 11, 12]);
    let latest = history.snapshot(None).await.unwrap().unwrap();
    assert_eq!(all_of(&latest, "p", 29).await, everything);
    assert_eq!(all_of(&latest, "q", 19).await, keyed(0..=19));

    // Merging the files changes nothing.
    let config = MaintenanceConfig {
        min_small_files: 1,
        ..MaintenanceConfig::default()
    };
    let publish = PublishConfig::default();
    let report = publisher
        .maintain(&publish, &config, 1000, &VacuumOptions::default())
        .await
        .unwrap();
    assert!(report.optimize.files_before > 0);
    let latest = history.snapshot(None).await.unwrap().unwrap();
    assert_eq!(latest.files().len(), 1);
    assert_eq!(all_of(&latest, "p", 29).await, everything);
    assert_eq!(all_of(&pinned, "p", 29).await, keyed(0..=29));
}

#[tokio::test]
async fn the_records_of_a_corrected_interval_are_exact() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = published(&world, &definition).await;
    let untouched: Vec<_> = publisher
        .snapshot()
        .coverage_records()
        .iter()
        .filter(|record| record.part.partition == partition("q"))
        .cloned()
        .collect();
    let mut fixed = correction(&world, &publisher, 1, (8, 12), &[(8, 1.0), (12, 2.0)]).await;
    let input = InputRef {
        stream: versioned("source", "A", "1").stream(),
        version: 4,
        ranges: vec![interval(8, 12)],
    };
    let part = &mut fixed.submission.parts[0];
    part.inputs.insert("source".into(), input);
    part.source_position = Some("offset-12b".into());
    publisher
        .replace_interval(&fixed, &Terms::default())
        .await
        .unwrap();

    let snapshot = publisher.snapshot();
    let mut parts: Vec<_> = snapshot
        .coverage_records()
        .iter()
        .filter(|record| record.part.partition == partition("p"))
        .map(|record| &record.part)
        .collect();
    parts.sort_by_key(|part| *part.interval.lower().key());
    let found: Vec<_> = parts
        .iter()
        .map(|part| {
            let position = part.source_position.as_deref();
            (part.interval.to_string(), part.rows, position)
        })
        .collect();
    let below = Interval::new(Bound::Included(0_i64), Bound::Excluded(8));
    let above = Interval::new(Bound::Excluded(12_i64), Bound::Included(19));
    assert_eq!(
        found,
        [
            (below.unwrap().to_string(), 8, None),
            (interval(8, 12).to_string(), 2, Some("offset-12b")),
            (above.unwrap().to_string(), 7, Some("offset-19")),
            (interval(20, 29).to_string(), 10, Some("offset-29")),
        ]
    );
    let of_q: Vec<_> = snapshot
        .coverage_records()
        .iter()
        .filter(|record| record.part.partition == partition("q"))
        .cloned()
        .collect();
    assert_eq!(of_q, untouched);

    // Computed from the corrected input only where it was corrected.
    let mut requirement = Requirement::partitions(["p"]);
    requirement.input_versions.insert("source".into(), 4);
    let gaps = snapshot.find_gaps(&range(8, 12), &requirement).unwrap();
    assert!(gaps.is_empty(), "{gaps:?}");

    // What was cut can still be compared with a retry.
    let id = attempt(&publisher, 7);
    let same = submit(&world.storage, &definition, id, "p", (0, 7), &keyed(0..=7)).await;
    let outcome = publish_one(&mut publisher, same).await;
    assert_eq!(outcome, PartOutcome::AlreadyPublished);
    // The replaced result does not come back.
    let old = submit(&world.storage, &definition, id, "p", (0, 9), &keyed(0..=9)).await;
    let report = publisher.publish(vec![old]).await.unwrap();
    assert!(matches!(
        report.submissions[0],
        Err(Error::ConflictingContent { .. })
    ));
}

/// The version of the only input.
fn from(version: u64) -> BTreeMap<String, InputRef<i64>> {
    let input = InputRef {
        stream: versioned("source", "A", "1").stream(),
        version,
        ranges: vec![interval(0, 10)],
    };
    BTreeMap::from([("src".to_owned(), input)])
}

/// A late row of the value -1 for each key of the partition `p`.
fn late(
    publisher: &Publisher<i64>,
    id: u8,
    keys: &[i64],
    inputs: BTreeMap<String, InputRef<i64>>,
) -> Revision<i64> {
    Revision {
        partition: partition("p"),
        physical: None,
        rows: rows(keys.iter().map(|key| (*key, -1.0))),
        source_positions: keys.iter().map(|key| format!("{id}/{key}")).collect(),
        inputs,
        id: PartId(Digest::from_bytes([id; 32])),
        attempt: attempt(publisher, u64::from(id)),
    }
}

#[tokio::test]
async fn late_rows_from_other_inputs_do_not_count_until_they_are_replaced() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let computed = async |publisher: &Publisher<i64>, number, keys: (i64, i64), version| {
        let id = attempt(publisher, number);
        let mut writer = writer(&world.storage, &definition, id, WriterOptions::default());
        let mut assignment = assignment("p", keys.0, Some(keys.1));
        assignment.inputs = from(version);
        writer.assign(assignment).unwrap();
        let batch = keyed(keys.0..=keys.1);
        writer.push(&partition("p"), None, &batch).unwrap();
        writer.finish().await.unwrap().submissions.remove(0)
    };
    // Reading fails exactly when keys are missing.
    let gaps = |publisher: &Publisher<i64>, version| {
        let snapshot = publisher.snapshot();
        let mut requirement = Requirement::partitions(["p"]);
        requirement.input_versions.insert("src".into(), version);
        let gaps = snapshot.find_gaps(&range(0, 10), &requirement).unwrap();
        match snapshot.scan(ScanRequest::new(range(0, 10), requirement)) {
            Ok(_) => assert_eq!(gaps, []),
            Err(Error::Uncovered { first_gap }) => assert_eq!(first_gap, gaps[0].to_string()),
            Err(error) => panic!("{error}"),
        }
        // Whoever does not ask for versions gets everything.
        let all = snapshot.coverage(&partition("p"));
        assert_eq!(all.intervals(), [interval(0, 10)]);
        gaps
    };

    let submission = computed(&publisher, 1, (0, 10), 1).await;
    publish_one(&mut publisher, submission).await;
    let same = late(&publisher, 50, &[5], from(1));
    publisher
        .publish_revision(&same, &Terms::default())
        .await
        .unwrap();
    assert_eq!(gaps(&publisher, 1), []);
    assert_eq!(gaps(&publisher, 2), [interval(0, 10)]);

    for (number, inputs) in [(60, BTreeMap::new()), (70, from(2))] {
        let other = late(&publisher, number, &[5], inputs.clone());
        publisher
            .publish_revision(&other, &Terms::default())
            .await
            .unwrap();
        assert_eq!(gaps(&publisher, 1), [interval(5, 5)]);
        // The keys around it come from the first version in any case.
        assert_eq!(gaps(&publisher, 2), [interval(0, 10)]);
        let next = late(&publisher, number + 1, &[6, 9], inputs);
        publisher
            .publish_revision(&next, &Terms::default())
            .await
            .unwrap();
        assert_eq!(gaps(&publisher, 1), [interval(5, 6), interval(9, 9)]);

        // Only what is replaced afterwards counts again.
        for (id, keys, left) in [(2, (4, 6), vec![interval(9, 9)]), (3, (9, 9), vec![])] {
            let id = number + id;
            let fixed = Correction {
                id: PartId(Digest::from_bytes([id; 32])),
                based_on: publisher.snapshot().version(),
                submission: computed(&publisher, u64::from(id), keys, 1).await,
            };
            publisher
                .replace_interval(&fixed, &Terms::default())
                .await
                .unwrap();
            assert_eq!(gaps(&publisher, 1), left);
        }
    }
}

#[tokio::test]
async fn a_publication_with_late_rows_from_other_inputs_is_not_the_same() {
    let definition = definition("A");
    let first = [(12, 1.0)];
    let both = [(12, 1.0), (15, -1.0)];
    let all = [(12, 1.0), (15, -1.0), (18, -1.0)];
    for (inputs, is_same) in [(from(1), true), (from(2), false), (BTreeMap::new(), false)] {
        let world = World::new();
        let mut publisher = world.publisher(&definition).await;
        // From another place of the source each time.
        let computed = async |number, keys: (i64, i64), values: &[(i64, f64)]| {
            let id = attempt(&publisher, number);
            let mut writer = writer(&world.storage, &definition, id, WriterOptions::default());
            let mut assignment = assignment("p", keys.0, Some(keys.1));
            assignment.inputs = from(1);
            writer.assign(assignment).unwrap();
            let batch = rows(values.iter().copied());
            writer.push(&partition("p"), None, &batch).unwrap();
            let proof = Proof {
                source_position: Some(format!("offset-{number}")),
                ..through(keys.1)
            };
            writer.prove(&partition("p"), proof).unwrap();
            writer.finish().await.unwrap().submissions.remove(0)
        };
        let published = computed(1, (11, 20), &first).await;
        let originals = [
            computed(2, (11, 20), &first).await,
            computed(3, (11, 14), &first).await,
        ];
        let with_one = [
            computed(4, (11, 20), &both).await,
            computed(5, (13, 20), &both[1..]).await,
            computed(6, (15, 15), &both[1..]).await,
            computed(7, (5, 30), &both).await,
        ];
        let with_two = [
            computed(8, (11, 20), &all).await,
            computed(9, (16, 20), &all[2..]).await,
        ];
        publish_one(&mut publisher, published).await;

        // The second late row has the right inputs in any case.
        for (id, key, inputs) in [(50, 15, inputs), (51, 18, from(1))] {
            let row = late(&publisher, id, &[key], inputs);
            publisher
                .publish_revision(&row, &Terms::default())
                .await
                .unwrap();
        }
        let version = publisher.snapshot().version();
        for original in originals {
            let outcome = publish_one(&mut publisher, original).await;
            assert_eq!(outcome, PartOutcome::AlreadyPublished);
        }
        let [with_one @ .., wider] = with_one;
        let [with_two, second_alone] = with_two;
        for submission in with_one.into_iter().chain([with_two]) {
            if is_same {
                let outcome = publish_one(&mut publisher, submission).await;
                assert_eq!(outcome, PartOutcome::AlreadyPublished);
                continue;
            }
            let report = publisher.publish(vec![submission]).await.unwrap();
            let Err(Error::ConflictingContent { reason, .. }) = &report.submissions[0] else {
                panic!("{:?}", report.submissions);
            };
            assert!(reason.contains("other input versions"), "{reason}");
        }
        let outcome = publish_one(&mut publisher, second_alone).await;
        assert_eq!(outcome, PartOutcome::AlreadyPublished);
        assert_eq!(publisher.snapshot().version(), version);

        // Nothing of a wider publication is added either.
        let report = publisher.publish(vec![wider]).await.unwrap();
        assert_eq!(report.submissions[0].is_ok(), is_same);
        assert_eq!(publisher.snapshot().version() > version, is_same);
    }
}

#[tokio::test]
async fn rows_are_deleted_and_the_interval_stays_covered() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = published(&world, &definition).await;
    // A late row is part of what is deleted.
    let late = Revision {
        partition: partition("p"),
        physical: None,
        rows: rows([(12, -1.0)]),
        source_positions: vec!["late".into()],
        inputs: Default::default(),
        id: PartId(Digest::from_bytes([50; 32])),
        attempt: attempt(&publisher, 50),
    };
    publisher
        .publish_revision(&late, &Terms::default())
        .await
        .unwrap();
    let old = publisher.snapshot().version();
    let before = read(&world.storage, &definition, "p", (0, 29), None).await;
    assert_eq!(before.num_rows(), 31);

    // One interval that is a whole file for `p`, and shared with `q`.
    let deletion = correction(&world, &publisher, 1, (10, 19), &[]).await;
    assert!(deletion.submission.files.is_empty());
    let revised = publisher
        .replace_interval(&deletion, &Terms::default())
        .await
        .unwrap();
    assert_eq!((revised.record.rows, revised.already_published), (0, false));
    let left = read(&world.storage, &definition, "p", (0, 29), None).await;
    assert_eq!(keys_of(&left), Vec::from_iter((0..10).chain(20..30)));
    let other = read(&world.storage, &definition, "q", (0, 19), None).await;
    assert_eq!(other, keyed(0..=19));
    let requirement = Requirement::partitions(["p"]);
    let snapshot = publisher.snapshot().clone();
    assert!(
        snapshot
            .find_gaps(&range(0, 29), &requirement)
            .unwrap()
            .is_empty()
    );
    let earlier = read(&world.storage, &definition, "p", (0, 29), Some(old)).await;
    assert_eq!(earlier, before);

    // The source repeats the late row, which the deletion has settled.
    let again = publisher
        .publish_revision(&late, &Terms::default())
        .await
        .unwrap();
    assert!(again.already_published);
    assert_eq!(publisher.snapshot().version(), snapshot.version());
    // A new one is added to the empty interval.
    let newer = Revision {
        source_positions: vec!["later".into()],
        id: PartId(Digest::from_bytes([51; 32])),
        ..late
    };
    publisher
        .publish_revision(&newer, &Terms::default())
        .await
        .unwrap();
    let left = read(&world.storage, &definition, "p", (10, 19), None).await;
    assert_eq!(left, rows([(12, -1.0)]));
}

#[tokio::test]
async fn a_repeated_correction_changes_nothing_and_a_stale_one_is_refused() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = published(&world, &definition).await;
    let first = correction(&world, &publisher, 1, (4, 6), &[(5, 1.0)]).await;
    let stale = correction(&world, &publisher, 2, (6, 8), &[(6, 2.0)]).await;
    let apart = correction(&world, &publisher, 3, (7, 8), &[(7, 3.0)]).await;
    let revised = publisher
        .replace_interval(&first, &Terms::default())
        .await
        .unwrap();
    let version = revised.record.version;

    let again = publisher
        .replace_interval(&first, &Terms::default())
        .await
        .unwrap();
    assert!(again.already_published);
    assert_eq!(again.record, revised.record);
    // The same work, done again by another attempt.
    let mut redone = correction(&world, &publisher, 1, (4, 6), &[(5, 1.0)]).await;
    redone.based_on = first.based_on;
    let again = publisher
        .replace_interval(&redone, &Terms::default())
        .await
        .unwrap();
    assert!(again.already_published);

    let other = correction(&world, &publisher, 1, (4, 6), &[(5, 7.0)]).await;
    let mut future = correction(&world, &publisher, 4, (4, 6), &[(5, 7.0)]).await;
    future.based_on = version + 1;
    let uncovered = correction(&world, &publisher, 5, (25, 35), &[(30, 7.0)]).await;
    for (refused, is_conflict) in [
        (&other, true),
        (&stale, true),
        (&future, false),
        (&uncovered, false),
    ] {
        let error = publisher
            .replace_interval(refused, &Terms::default())
            .await
            .unwrap_err();
        match error {
            Error::ConflictingContent { .. } => assert!(is_conflict, "{error}"),
            Error::InvalidInput(_) => assert!(!is_conflict, "{error}"),
            _ => panic!("{error}"),
        }
    }
    assert_eq!(publisher.snapshot().version(), version);

    // A change next to it does not matter, and a takeover fences.
    publisher
        .replace_interval(&apart, &Terms::default())
        .await
        .unwrap();
    let last = correction(&world, &publisher, 6, (0, 1), &[]).await;
    let _successor = world.publisher(&definition).await;
    let fenced = publisher.replace_interval(&last, &Terms::default()).await;
    assert!(matches!(fenced, Err(Error::Fenced { .. })));
    let found = read(&world.storage, &definition, "p", (0, 9), None).await;
    assert_eq!(keys_of(&found), [0, 1, 2, 3, 5, 7, 9]);
}

#[tokio::test]
async fn a_repeated_correction_with_other_evidence_is_a_conflict() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = published(&world, &definition).await;
    let put = async |bytes: &'static str| {
        let bytes = bytes::Bytes::from_static(bytes.as_bytes());
        let stream = definition.stream();
        let stored = world.storage.put_artifact(&stream, "state", bytes);
        stored.await.unwrap()
    };
    let (one, two) = (put("one").await, put("two").await);
    let mut fixed = correction(&world, &publisher, 1, (2, 8), &[(5, 99.0)]).await;
    let part = &mut fixed.submission.parts[0];
    part.source_position = Some("offset-8b".into());
    part.artifacts = vec![one.clone()];
    part.checkpoints = vec![Checkpoint {
        through: Bound::Included(4),
        source_position: Some("offset-4b".into()),
        artifacts: vec![one.clone()],
    }];
    let first = publisher
        .replace_interval(&fixed, &Terms::default())
        .await
        .unwrap();

    type Edit<'a> = &'a dyn Fn(&mut Part<i64>);
    let changes: [(&str, Edit<'_>); 9] = [
        ("position", &|part| {
            part.source_position = Some("offset-8c".into())
        }),
        ("no position", &|part| part.source_position = None),
        ("artifact", &|part| part.artifacts = vec![two.clone()]),
        ("no artifact", &|part| part.artifacts.clear()),
        ("checkpoint position", &|part| {
            part.checkpoints[0].source_position = Some("offset-4c".into());
        }),
        ("checkpoint artifact", &|part| {
            part.checkpoints[0].artifacts = vec![two.clone()];
        }),
        ("checkpoint bound", &|part| {
            part.checkpoints[0].through = Bound::Included(3);
        }),
        ("no checkpoint", &|part| part.checkpoints.clear()),
        ("another checkpoint", &|part| {
            let mut other = part.checkpoints[0].clone();
            other.through = Bound::Included(6);
            part.checkpoints.push(other);
        }),
    ];
    // The record keeps the evidence, also when the coverage that had it was
    // replaced by a later correction.
    for id in [2, 3] {
        for (name, change) in &changes {
            let mut other = fixed.clone();
            change(&mut other.submission.parts[0]);
            let refused = publisher.replace_interval(&other, &Terms::default()).await;
            assert!(
                matches!(refused, Err(Error::ConflictingContent { .. })),
                "{name}: {refused:?}"
            );
        }
        let again = publisher
            .replace_interval(&fixed, &Terms::default())
            .await
            .unwrap();
        assert!(again.already_published);
        assert_eq!(again.record, first.record);
        let later = correction(&world, &publisher, id, (0, 9), &[(5, 100.0)]).await;
        publisher
            .replace_interval(&later, &Terms::default())
            .await
            .unwrap();
    }
}
