//! Retries that divide the same work differently (spec §5.2).

use std::collections::BTreeMap;

use bytes::Bytes;
use perper_core::identity::{Digest, PartId};
use perper_core::interval::Bound;
use perper_delta::Error;
use perper_delta::artifacts::ArtifactRef;
use perper_delta::catalog::DatasetDefinition;
use perper_delta::publisher::{PartOutcome, Publisher, PublisherConfig};
use perper_delta::reader::History;
use perper_delta::revision::{Correction, Revision};
use perper_delta::service::{Attempt, InputRef, Part};
use perper_delta::table::Snapshot;
use perper_delta::terms::Terms;
use perper_delta::writer::{Proof, Submission, WriterOptions};

use crate::common::*;

/// A submission with one file per row.
async fn submit_finely(
    world: &World,
    definition: &DatasetDefinition,
    attempt: Attempt,
    keys: (i64, i64),
) -> Submission<i64> {
    let mut writer = writer(&world.storage, definition, attempt, options(1, 60.0));
    writer
        .assign(assignment("p", keys.0, Some(keys.1)))
        .unwrap();
    let batch = keyed(keys.0..=keys.1);
    writer.push(&partition("p"), None, &batch).unwrap();
    writer.finish().await.unwrap().submissions.remove(0)
}

#[tokio::test]
async fn a_retry_in_many_files_around_published_rows_stays_in_order() {
    // The remaining rows go to one file, or to many.
    for target in [16 * MIB, 1] {
        let world = World::new();
        let definition = definition("A");
        let config = PublisherConfig {
            publish: options(target, 60.0).publish,
            ..PublisherConfig::new("coordinator")
        };
        let mut publisher = take_over::<i64>(&world.storage, &definition, config)
            .await
            .unwrap();
        let id = attempt(&publisher, 1);
        let middle = keyed(10..=19);
        let first = submit(&world.storage, &definition, id, "p", (10, 19), &middle).await;
        publish_one(&mut publisher, first).await;

        let mut wide = submit_finely(&world, &definition, id, (0, 29)).await;
        let first_keys: Vec<i64> = wide.files.iter().map(|file| file.min_key).collect();
        assert_eq!(first_keys, Vec::from_iter(0..=29), "uploaded in key order");
        // The order in the submission is not relied upon either.
        wide.files.reverse();
        let outcome = publish_one(&mut publisher, wide.clone()).await;
        let version = publisher.snapshot().version();
        let added = vec![interval(0, 9), interval(20, 29)];
        assert_eq!(outcome, PartOutcome::Completed { version, added });
        let files = publisher.snapshot().files().len();
        assert_eq!(files, if target == 1 { 21 } else { 2 });

        let fresh = world.reopen("team", "fresh");
        let all = read(&fresh, &definition, "p", (0, 29), None).await;
        assert_eq!(all, keyed(0..=29));
        let outcome = publish_one(&mut publisher, wide).await;
        assert_eq!(outcome, PartOutcome::AlreadyPublished);
    }
}

#[tokio::test]
async fn rows_of_one_key_keep_their_order_when_a_retry_is_rebuilt() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let id = attempt(&publisher, 1);
    let all = rows([(1, 0.0), (5, 3.0), (5, 1.0), (5, 2.0), (5, 0.0), (7, 9.0)]);
    let first = submit(
        &world.storage,
        &definition,
        id,
        "p",
        (0, 4),
        &all.slice(0, 1),
    )
    .await;
    publish_one(&mut publisher, first).await;

    // Two physical partitions share the key, and every row has its own file.
    let mut writer = writer(&world.storage, &definition, id, options(1, 60.0));
    writer.assign(assignment("p", 0, Some(9))).unwrap();
    for (start, name) in [(0, "x"), (2, "y"), (4, "x")] {
        let batch = all.slice(start, 2);
        let physical = physical(name);
        writer
            .push(&partition("p"), Some(&physical), &batch)
            .unwrap();
    }
    let mut wide = writer.finish().await.unwrap().submissions.remove(0);
    assert_eq!(wide.files.len(), 6);
    wide.files.reverse();
    let outcome = publish_one(&mut publisher, wide).await;
    assert!(matches!(outcome, PartOutcome::Completed { .. }));
    assert_eq!(
        read(&world.storage, &definition, "p", (0, 9), None).await,
        all
    );
}

fn late(publisher: &Publisher<i64>, id: u8, values: &[(i64, f64, &str)]) -> Revision<i64> {
    Revision {
        partition: partition("p"),
        physical: None,
        rows: rows(values.iter().map(|(key, value, _)| (*key, *value))),
        source_positions: values.iter().map(|(.., at)| (*at).to_owned()).collect(),
        inputs: BTreeMap::new(),
        id: PartId(Digest::from_bytes([id; 32])),
        attempt: attempt(publisher, u64::from(id)),
    }
}

/// A table with the row 0 and the covered keys 0 to 9.
async fn with_one_row(world: &World, definition: &DatasetDefinition) -> Publisher<i64> {
    let mut publisher = world.publisher(definition).await;
    let id = attempt(&publisher, 100);
    let batch = keyed(0..=0);
    let submission = submit(&world.storage, definition, id, "p", (0, 9), &batch).await;
    publish_one(&mut publisher, submission).await;
    publisher
}

#[tokio::test]
async fn late_rows_are_recognized_however_a_retry_groups_them() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = with_one_row(&world, &definition).await;
    let two = (2, 2.0, "offset 7");
    let three = (3, 3.0, "offset 8");
    let four = (3, 4.0, "offset 9");

    let together = late(&publisher, 1, &[two, three]);
    let revised = publisher
        .publish_revision(&together, &Terms::default())
        .await
        .unwrap();
    assert!(!revised.already_published);
    let version = publisher.snapshot().version();
    for (id, row) in [(2, two), (3, three)] {
        let alone = late(&publisher, id, &[row]);
        let again = publisher
            .publish_revision(&alone, &Terms::default())
            .await
            .unwrap();
        assert!(again.already_published);
        assert_eq!(again.record, revised.record);
    }
    assert_eq!(publisher.snapshot().version(), version);

    // The other way round: only the row that is really new is added.
    let more = late(&publisher, 4, &[two, three, four]);
    let revised = publisher
        .publish_revision(&more, &Terms::default())
        .await
        .unwrap();
    assert!(!revised.already_published);
    assert_eq!(revised.record.affected, [interval(3, 3)]);
    assert_eq!(revised.record.rows, 1);
    let again = publisher
        .publish_revision(&more, &Terms::default())
        .await
        .unwrap();
    assert!(again.already_published);

    let expected = rows([(0, 0.0), (2, 2.0), (3, 3.0), (3, 4.0)]);
    let found = read(&world.storage, &definition, "p", (0, 9), None).await;
    assert_eq!(found, expected);

    // Two equal rows from two positions are two rows.
    let twin = late(&publisher, 5, &[(2, 2.0, "offset 10")]);
    let revised = publisher
        .publish_revision(&twin, &Terms::default())
        .await
        .unwrap();
    assert!(!revised.already_published);
    let found = read(&world.storage, &definition, "p", (0, 2), None).await;
    assert_eq!(found, rows([(0, 0.0), (2, 2.0), (2, 2.0)]));
}

#[tokio::test]
async fn a_known_source_position_with_another_payload_is_a_conflict() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = with_one_row(&world, &definition).await;
    let first = late(&publisher, 1, &[(2, 2.0, "offset 7"), (3, 3.0, "offset 8")]);
    publisher
        .publish_revision(&first, &Terms::default())
        .await
        .unwrap();
    let version = publisher.snapshot().version();

    let value = late(&publisher, 2, &[(2, 2.5, "offset 7")]);
    let key = late(&publisher, 3, &[(4, 2.0, "offset 7")]);
    let mut inputs = late(&publisher, 4, &[(2, 2.0, "offset 7")]);
    let input = InputRef {
        stream: versioned("source", "A", "1").stream(),
        version: 3,
        ranges: Vec::new(),
    };
    inputs.inputs.insert("source".into(), input);
    for other in [value, key, inputs] {
        let result = publisher.publish_revision(&other, &Terms::default()).await;
        assert!(
            matches!(result, Err(Error::ConflictingContent { .. })),
            "{result:?}"
        );
    }
    let mut unknown = late(&publisher, 5, &[(2, 2.0, "offset 7"), (3, 3.0, "offset 7")]);
    let result = publisher
        .publish_revision(&unknown, &Terms::default())
        .await;
    assert!(matches!(result, Err(Error::InvalidInput(_))));
    unknown.source_positions.pop();
    let result = publisher
        .publish_revision(&unknown, &Terms::default())
        .await;
    assert!(matches!(result, Err(Error::InvalidInput(_))));
    assert_eq!(publisher.snapshot().version(), version);
}

#[tokio::test]
async fn an_ordinary_retry_ignores_later_revisions_however_it_is_divided() {
    let world = World::new();
    let definition = definition("A");
    let storage = &world.storage;
    let mut publisher = world.publisher(&definition).await;
    let id = attempt(&publisher, 1);
    let whole = submit(storage, &definition, id, "p", (0, 9), &keyed(0..=9)).await;
    publish_one(&mut publisher, whole.clone()).await;
    for (id, row) in [(2, (3, -1.0, "a")), (3, (7, -2.0, "b"))] {
        let revision = late(&publisher, id, &[row]);
        publisher
            .publish_revision(&revision, &Terms::default())
            .await
            .unwrap();
    }
    let version = publisher.snapshot().version();
    let published = read(storage, &definition, "p", (0, 9), None).await;
    assert_eq!(published.num_rows(), 12);

    // The interval as it was, in halves, and across its end.
    let mut retries = vec![whole];
    for (start, end) in [(0, 4), (5, 9)] {
        let batch = keyed(start..=end);
        retries.push(submit(storage, &definition, id, "p", (start, end), &batch).await);
    }
    for retry in retries {
        let outcome = publish_one(&mut publisher, retry).await;
        assert_eq!(outcome, PartOutcome::AlreadyPublished);
    }
    // A source that delivers the late rows in their place now.
    let with_late = submit(storage, &definition, id, "p", (0, 9), &published).await;
    let outcome = publish_one(&mut publisher, with_late).await;
    assert_eq!(outcome, PartOutcome::AlreadyPublished);
    assert_eq!(publisher.snapshot().version(), version);

    let wide = submit(storage, &definition, id, "p", (5, 14), &keyed(5..=14)).await;
    let outcome = publish_one(&mut publisher, wide).await;
    let added = vec![interval(10, 14)];
    let version = version + 1;
    assert_eq!(outcome, PartOutcome::Completed { version, added });
    let all = read(storage, &definition, "p", (0, 14), None).await;
    assert_eq!(all.slice(0, 12), published);
    assert_eq!(all.slice(12, 5), keyed(10..=14));

    // Really different rows are still a conflict, in whole and in part.
    for (start, end) in [(0, 9), (5, 9)] {
        let batch = rows((start..=end).map(|key| (key, -1.0)));
        let other = submit(storage, &definition, id, "p", (start, end), &batch).await;
        let report = publisher.publish(vec![other]).await.unwrap();
        assert!(matches!(
            report.submissions[0],
            Err(Error::ConflictingContent { .. })
        ));
    }
}

fn proof(end: i64, position: &str, artifacts: &[&ArtifactRef]) -> Proof<i64> {
    Proof {
        source_position: Some(position.into()),
        artifacts: artifacts.iter().map(|one| (*one).clone()).collect(),
        ..through(end)
    }
}

/// A submission of `keyed` rows with the given proofs, the last at its end.
async fn proven(
    world: &World,
    attempt: Attempt,
    start: i64,
    proofs: &[Proof<i64>],
) -> Submission<i64> {
    let definition = definition("A");
    let Bound::Included(end) = proofs[proofs.len() - 1].through else {
        panic!("an included end");
    };
    let mut writer = writer(
        &world.storage,
        &definition,
        attempt,
        WriterOptions::default(),
    );
    writer.assign(assignment("p", start, Some(end))).unwrap();
    writer
        .push(&partition("p"), None, &keyed(start..=end))
        .unwrap();
    for proof in proofs {
        writer.prove(&partition("p"), proof.clone()).unwrap();
    }
    writer.finish().await.unwrap().submissions.remove(0)
}

#[tokio::test]
async fn artifacts_and_not_source_positions_are_compared() {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    let id = attempt(&publisher, 1);
    let stream = definition("A").stream();
    let mut artifacts = Vec::new();
    for bytes in ["one", "two"] {
        let bytes = Bytes::from_static(bytes.as_bytes());
        artifacts.push(
            world
                .storage
                .put_artifact(&stream, "raw", bytes)
                .await
                .unwrap(),
        );
    }
    let [one, two] = [&artifacts[0], &artifacts[1]];
    let first = [proof(4, "offset-4", &[one]), proof(9, "offset-9", &[one])];
    let first = proven(&world, id, 0, &first).await;
    assert_eq!(first.parts[0].checkpoints.len(), 1);
    publish_one(&mut publisher, first.clone()).await;
    let outcome = publish_one(&mut publisher, first).await;
    assert_eq!(outcome, PartOutcome::AlreadyPublished);

    // The same rows and intervals, but the artifact at 9 or at 4 differs.
    let different = [
        (0, vec![proof(9, "offset-9", &[two])]),
        (
            0,
            vec![proof(4, "offset-4", &[two]), proof(9, "offset-9", &[one])],
        ),
    ];
    let version = publisher.snapshot().version();
    for (start, proofs) in different {
        let other = proven(&world, id, start, &proofs).await;
        let report = publisher.publish(vec![other]).await.unwrap();
        assert!(
            matches!(report.submissions[0], Err(Error::ConflictingContent { .. })),
            "{proofs:?}"
        );
    }
    // Other positions, or another division with the same evidence at the
    // shared bounds.
    for (start, proofs) in [
        (0, vec![proof(9, "offset-8", &[])]),
        (
            0,
            vec![proof(4, "offset-5", &[one]), proof(9, "offset-9", &[one])],
        ),
        (0, vec![proof(4, "offset-5", &[])]),
        (5, vec![proof(9, "offset-8", &[])]),
        (0, vec![proof(4, "offset-4", &[one])]),
        (5, vec![proof(9, "offset-9", &[one])]),
    ] {
        let same = proven(&world, id, start, &proofs).await;
        let outcome = publish_one(&mut publisher, same).await;
        assert_eq!(outcome, PartOutcome::AlreadyPublished);
    }
    assert_eq!(publisher.snapshot().version(), version);
}

#[tokio::test]
async fn evidence_moves_only_to_the_interval_whose_bound_it_proves() {
    let stream = definition("A").stream();
    // What is published before, what the retry adds, and which evidence each
    // of the new intervals gets: at its end, and at a bound inside.
    let end = Some("offset-29");
    let cases: [(_, &[_]); 3] = [
        (
            (10, 19),
            &[
                (interval(0, 9), None, vec![]),
                (interval(20, 29), end, vec![]),
            ],
        ),
        ((20, 29), &[(interval(0, 19), None, vec![14])]),
        ((0, 9), &[(interval(10, 29), end, vec![14])]),
    ];
    for (published, expected) in cases {
        let world = World::new();
        let mut publisher = world.publisher(&definition("A")).await;
        let id = attempt(&publisher, 1);
        let put = async |bytes: &'static str| {
            let bytes = Bytes::from_static(bytes.as_bytes());
            world
                .storage
                .put_artifact(&stream, "raw", bytes)
                .await
                .unwrap()
        };
        let (inside, last) = (put("state at 14").await, put("state at 29").await);
        let earlier = proven(&world, id, published.0, &[through(published.1)]).await;
        publish_one(&mut publisher, earlier).await;
        let before = publisher.snapshot().version();

        let proofs = [
            proof(14, "offset-14", &[&inside]),
            proof(29, "offset-29", &[&last]),
        ];
        let wide = proven(&world, id, 0, &proofs).await;
        let outcome = publish_one(&mut publisher, wide.clone()).await;
        assert!(matches!(outcome, PartOutcome::Completed { .. }));

        let records = publisher.snapshot().coverage_records().iter();
        let mut added: Vec<&Part<i64>> = records
            .filter(|record| record.version > before)
            .map(|record| &record.part)
            .collect();
        added.sort_by_key(|part| *part.interval.lower().key());
        assert_eq!(added.len(), expected.len());
        for (part, (interval, at_end, checkpoints)) in added.into_iter().zip(expected) {
            assert_eq!(part.interval, *interval);
            assert_eq!(part.source_position.as_deref(), *at_end);
            let artifacts = at_end.map(|_| last.clone());
            assert_eq!(part.artifacts, Vec::from_iter(artifacts));
            let bounds = part.checkpoints.iter().map(|one| *one.through.key());
            assert_eq!(bounds.collect::<Vec<i64>>(), *checkpoints);
            for checkpoint in &part.checkpoints {
                assert_eq!(checkpoint.source_position.as_deref(), Some("offset-14"));
                assert_eq!(checkpoint.artifacts, std::slice::from_ref(&inside));
            }
        }
        let outcome = publish_one(&mut publisher, wide).await;
        assert_eq!(outcome, PartOutcome::AlreadyPublished);
    }
}

#[tokio::test]
async fn every_proven_source_position_of_the_first_publication_is_kept() {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    let id = attempt(&publisher, 1);
    // Positions alone, without any object.
    let proofs = [
        proof(4, "offset-4", &[]),
        through(6),
        proof(7, "offset-7", &[]),
        proof(9, "offset-9", &[]),
    ];
    let first = proven(&world, id, 0, &proofs).await;
    publish_one(&mut publisher, first).await;
    let check_kept = |snapshot: &Snapshot<i64>| {
        let [record] = snapshot.coverage_records() else {
            panic!("one publication");
        };
        let at_end = record.part.source_position.as_deref();
        assert_eq!(at_end, Some("offset-9"));
        let inside = record.part.checkpoints.iter();
        let kept: Vec<_> = inside
            .map(|one| (*one.through.key(), one.source_position.as_deref()))
            .collect();
        assert_eq!(kept, [(4, Some("offset-4")), (7, Some("offset-7"))]);
    };
    check_kept(publisher.snapshot());

    let version = publisher.snapshot().version();
    for (start, end) in [(0, 4), (5, 7), (0, 7)] {
        let other = [proof(end, "offset-other", &[])];
        let other = proven(&world, id, start, &other).await;
        let outcome = publish_one(&mut publisher, other).await;
        assert_eq!(outcome, PartOutcome::AlreadyPublished);
    }
    assert_eq!(publisher.snapshot().version(), version);
    check_kept(publisher.snapshot());
    // Whoever reads the table now finds the same.
    let history = History::<i64>::new(&world.storage, definition("A").stream());
    check_kept(&history.snapshot(None).await.unwrap().unwrap());
}

#[tokio::test]
async fn a_late_row_is_compared_with_its_publication_after_a_correction() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = with_one_row(&world, &definition).await;
    let row = late(&publisher, 1, &[(3, 30.0, "late-3")]);
    let first = publisher
        .publish_revision(&row, &Terms::default())
        .await
        .unwrap();

    // A correction replaces the late row, once by another value, once by none.
    let mut based_on = first.record.version;
    for (id, values) in [(50, vec![(3, 33.0)]), (51, vec![])] {
        let fixed = rows(values.iter().copied());
        let by = attempt(&publisher, 200);
        let submission = submit(&world.storage, &definition, by, "p", (3, 3), &fixed).await;
        let correction = Correction {
            id: PartId(Digest::from_bytes([id; 32])),
            based_on,
            submission,
        };
        let corrected = publisher
            .replace_interval(&correction, &Terms::default())
            .await
            .unwrap();
        based_on = corrected.record.version;

        // Under its own identity or another one, alone or with a new row.
        for revision in [1, 2] {
            for values in [
                vec![(3, 31.0, "late-3")],
                vec![(3, 33.0, "late-3")],
                vec![(3, 31.0, "late-3"), (4, 40.0, "late-4")],
            ] {
                let other = late(&publisher, revision, &values);
                let refused = publisher.publish_revision(&other, &Terms::default()).await;
                assert!(
                    matches!(refused, Err(Error::ConflictingContent { .. })),
                    "{values:?}: {refused:?}"
                );
            }
            let same = late(&publisher, revision, &[(3, 30.0, "late-3")]);
            let known = publisher
                .publish_revision(&same, &Terms::default())
                .await
                .unwrap();
            assert!(known.already_published);
            assert_eq!(known.record, first.record);
        }
        assert_eq!(publisher.snapshot().version(), based_on);
        let found = read(&world.storage, &definition, "p", (3, 3), None).await;
        assert_eq!(found, fixed, "the correction stays");
    }
}

/// The data uploads since the last call, as paths inside the table.
fn uploads(world: &World) -> Vec<String> {
    let requests = world.take_requests();
    let data = requests.iter().filter(|request| request.starts_with("PUT"));
    data.filter_map(|request| Some(request[request.find("/data/")? + 1..].to_owned()))
        .collect()
}

#[tokio::test]
async fn uploads_and_rebuilt_files_are_ordered_by_key_whichever_lane_fills_first() {
    let world = World::new();
    let definition = definition("A");
    let config = PublisherConfig {
        publish: options(1, 60.0).publish,
        ..PublisherConfig::new("coordinator")
    };
    let mut publisher = take_over::<i64>(&world.storage, &definition, config)
        .await
        .unwrap();
    let id = attempt(&publisher, 1);
    // What is there already forces the submission below to be rebuilt.
    let middle = submit(
        &world.storage,
        &definition,
        id,
        "low",
        (1, 1),
        &keyed(1..=1),
    )
    .await;
    publish_one(&mut publisher, middle).await;

    // Every row fills a file. The lanes also have physical partitions whose
    // names are in the opposite order.
    let mut writer = writer(&world.storage, &definition, id, options(1, 60.0));
    for (name, keys, folder) in [("high", 10..=12, "a"), ("low", 0..=2, "b")] {
        let assigned = assignment(name, *keys.start(), Some(*keys.end()));
        writer.assign(assigned).unwrap();
        let batch = keyed(keys.clone());
        let folder = physical(folder);
        writer
            .push(&partition(name), Some(&folder), &batch)
            .unwrap();
        writer
            .prove(&partition(name), through(*keys.end()))
            .unwrap();
    }
    world.take_requests();
    let submission = writer.finish().await.unwrap().submissions.remove(0);
    let keys: Vec<i64> = submission.files.iter().map(|file| file.min_key).collect();
    assert_eq!(keys, [0, 1, 2, 10, 11, 12]);
    let paths = submission.files.iter().map(|file| file.path.clone());
    assert_eq!(uploads(&world), paths.collect::<Vec<_>>());

    let report = publisher.publish(vec![submission]).await.unwrap();
    assert!(report.submissions[0].is_ok(), "{report:?}");
    let uploaded = uploads(&world);
    let snapshot = publisher.snapshot();
    let key_of = |path: &String| {
        let mut files = snapshot.files().iter();
        let file = files.find(|(file, _)| file.path == *path);
        file.map(|(file, _)| file.min_key)
    };
    let keys: Vec<_> = uploaded.iter().filter_map(key_of).collect();
    assert_eq!(keys, [0, 2, 10, 11, 12]);
}

#[tokio::test]
async fn files_with_the_same_first_key_are_uploaded_in_the_order_of_their_creation() {
    let world = World::new();
    let definition = definition("A");
    let publisher = world.publisher(&definition).await;
    // Rows of one key and one partition go to two folders. Their names are in
    // the opposite order, and the files close in the order of the names.
    let order = ["z", "a"];
    let mut writer = writer(
        &world.storage,
        &definition,
        attempt(&publisher, 1),
        WriterOptions::default(),
    );
    writer.assign(assignment("p", 0, Some(9))).unwrap();
    for folder in order {
        let folder = physical(folder);
        writer
            .push(&partition("p"), Some(&folder), &keyed(5..=5))
            .unwrap();
    }
    world.take_requests();
    let submission = writer.finish().await.unwrap().submissions.remove(0);
    let folders: Vec<_> = submission
        .files
        .iter()
        .map(|file| (file.min_key, file.physical.as_deref()))
        .collect();
    assert_eq!(folders, order.map(|folder| (5, Some(folder))));
    let paths = submission.files.iter().map(|file| file.path.clone());
    assert_eq!(uploads(&world), paths.collect::<Vec<_>>());
}
