//! One visible result, whatever fails or competes (spec §5.1, §5.2, §7.4).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use object_store::ObjectStoreExt as _;
use perper_core::identity::{Digest, PartId};
use perper_delta::Error;
use perper_delta::config::{Backend, S3Config, StorageConfig};
use perper_delta::publisher::{PartOutcome, PublisherConfig};
use perper_delta::reader::{History, ScanRequest};
use perper_delta::revision::Revision;
use perper_delta::service::InputRef;
use perper_delta::storage::Storage;
use perper_delta::table::Requirement;
use perper_delta::terms::Terms;
use perper_delta::writer::{Proof, WriterOptions};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use crate::common::*;
use crate::s3::S3Server;

/// The log entry of a version, as a part of its path.
fn entry(version: u64) -> String {
    format!("_delta_log/{version:020}.json")
}

#[tokio::test]
async fn rows_and_coverage_appear_together() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let submission = submit(
        &world.storage,
        &definition,
        attempt(&publisher, 1),
        "p",
        (0, 9),
        &keyed(2..=8),
    )
    .await;
    // Uploaded files prove nothing.
    assert!(
        publisher
            .refresh()
            .await
            .unwrap()
            .coverage(&partition("p"))
            .is_empty()
    );
    let version = publisher.snapshot().version() + 1;
    assert_eq!(
        publish_one(&mut publisher, submission.clone()).await,
        PartOutcome::Published { version }
    );
    let snapshot = publisher.snapshot();
    assert_eq!(
        snapshot.coverage(&partition("p")).intervals(),
        [interval(0, 9)]
    );
    let record = &snapshot.coverage_records()[0];
    assert_eq!(
        (record.version, &record.part),
        (version, &submission.parts[0])
    );
    assert_eq!(snapshot.descriptor().unwrap().stream, definition.stream());
    assert_eq!(
        read(&world.storage, &definition, "p", (0, 9), None).await,
        keyed(2..=8)
    );
}

#[tokio::test]
async fn ready_parts_share_one_transaction() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let mut submissions = Vec::new();
    for (index, start) in [40, 0, 20, 60].into_iter().enumerate() {
        let id = attempt(&publisher, index as u64);
        let batch = keyed(start..=start + 9);
        submissions.push(
            submit(
                &world.storage,
                &definition,
                id,
                "p",
                (start, start + 9),
                &batch,
            )
            .await,
        );
    }
    // Submissions travel between processes as plain data.
    let text = serde_json::to_string(&submissions).unwrap();
    let submissions = serde_json::from_str(&text).unwrap();
    let before = publisher.snapshot().version();
    let report = publisher.publish(submissions).await.unwrap();
    assert_eq!(report.version, before + 1);
    let gaps = publisher
        .snapshot()
        .find_gaps(&range(0, 79), &Requirement::partitions(["p"]))
        .unwrap();
    assert_eq!(
        gaps,
        [
            interval(10, 19),
            interval(30, 39),
            interval(50, 59),
            interval(70, 79)
        ]
    );
}

#[tokio::test]
async fn a_lost_answer_does_not_duplicate_anything() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let submission = submit(
        &world.storage,
        &definition,
        attempt(&publisher, 1),
        "p",
        (0, 9),
        &keyed(0..=9),
    )
    .await;
    let version = publisher.snapshot().version() + 1;

    // The log settles it inside the call.
    world.fault(&entry(version), Fault::LoseAnswer);
    let outcome = publish_one(&mut publisher, submission.clone()).await;
    assert_eq!(outcome, PartOutcome::Published { version });

    // The caller repeats the whole publication.
    let outcome = publish_one(&mut publisher, submission.clone()).await;
    assert_eq!(outcome, PartOutcome::AlreadyPublished);
    let report = publisher
        .publish(vec![submission.clone(), submission])
        .await
        .unwrap();
    assert_eq!(report.version, version);
    assert_eq!(
        read(&world.storage, &definition, "p", (0, 9), None).await,
        keyed(0..=9)
    );
}

#[tokio::test]
async fn a_failing_log_is_an_unknown_outcome_and_can_be_repeated() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let submission = submit(
        &world.storage,
        &definition,
        attempt(&publisher, 1),
        "p",
        (0, 9),
        &keyed(0..=9),
    )
    .await;
    let version = publisher.snapshot().version() + 1;
    for _ in 0..4 {
        world.fault(&entry(version), Fault::Refuse);
    }
    let error = publisher
        .publish(vec![submission.clone()])
        .await
        .unwrap_err();
    assert!(matches!(error, Error::UnknownOutcome(_)), "{error}");
    let outcome = publish_one(&mut publisher, submission).await;
    assert_eq!(outcome, PartOutcome::Published { version });
}

#[tokio::test]
async fn a_stale_generation_cannot_slip_into_the_next_version() {
    let world = World::new();
    let definition = definition("A");
    let mut old = world.publisher(&definition).await;
    let submission = submit(
        &world.storage,
        &definition,
        attempt(&old, 1),
        "p",
        (0, 9),
        &keyed(0..=9),
    )
    .await;
    let version = old.snapshot().version() + 1;

    // The old coordinator has checked version v and is about to write v+1.
    let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    world.fault(
        &entry(version),
        Fault::Pause {
            reached: Arc::clone(&reached),
            go_on: Arc::clone(&go_on),
        },
    );
    let other = world.reopen("team", "other-cache");
    let successor = async {
        reached.notified().await;
        let config = PublisherConfig::new("successor");
        let new = take_over::<i64>(&other, &definition, config).await.unwrap();
        assert_eq!((new.generation(), new.snapshot().version()), (2, version));
        go_on.notify_one();
        new
    };
    let (result, mut new) = during(old.publish(vec![submission]), successor).await;
    let error = result.unwrap_err();
    assert!(
        matches!(&error, Error::Fenced { role: None, epoch: 1, current: 2, holder: Some(holder) } if holder == "successor"),
        "{error}"
    );
    assert!(matches!(old.refresh().await, Err(Error::Fenced { .. })));
    assert_eq!(
        new.refresh().await.unwrap().version(),
        version,
        "nothing was added"
    );

    // The work itself is accepted from an attempt of the new generation only.
    let stale = submit(
        &other,
        &definition,
        attempt(&old, 2),
        "p",
        (0, 9),
        &keyed(0..=9),
    )
    .await;
    let report = new.publish(vec![stale]).await.unwrap();
    assert!(matches!(report.submissions[0], Err(Error::Fenced { .. })));
    let fresh = submit(
        &other,
        &definition,
        attempt(&new, 1),
        "p",
        (0, 9),
        &keyed(0..=9),
    )
    .await;
    publish_one(&mut new, fresh).await;
}

#[tokio::test]
async fn only_one_of_two_simultaneous_takeovers_owns_a_generation() {
    let world = World::new();
    let definition = definition("A");
    let acquisitions = (0..6).map(|index| {
        let storage = world.reopen("team", &format!("cache-{index}"));
        let (definition, config) = (
            definition.clone(),
            PublisherConfig::new(format!("c{index}")),
        );
        tokio::spawn(async move { take_over::<i64>(&storage, &definition, config).await })
    });
    let mut generations = Vec::new();
    for acquisition in acquisitions.collect::<Vec<_>>() {
        match acquisition.await.unwrap() {
            Ok(publisher) => generations.push(publisher.generation()),
            Err(Error::Fenced { .. }) => {}
            Err(error) => panic!("{error}"),
        }
    }
    let winners = generations.len();
    generations.sort_unstable();
    generations.dedup();
    assert_eq!(generations.len(), winners);
    let history = History::<i64>::new(&world.storage, definition.stream());
    let latest = history.snapshot(None).await.unwrap().unwrap();
    assert_eq!((latest.generation(), latest.version()), (6, 5));
}

#[tokio::test]
async fn overlap_is_completed_and_conflicts_are_rejected() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let storage = &world.storage;
    let id = attempt(&publisher, 1);
    let first = submit(storage, &definition, id, "p", (10, 19), &keyed(10..=19)).await;
    publish_one(&mut publisher, first).await;

    // Another division of the same keys, partly published already.
    let wide = submit(storage, &definition, id, "p", (0, 29), &keyed(0..=29)).await;
    let outcome = publish_one(&mut publisher, wide.clone()).await;
    let version = publisher.snapshot().version();
    let added = vec![interval(0, 9), interval(20, 29)];
    assert_eq!(outcome, PartOutcome::Completed { version, added });
    assert_eq!(
        read(storage, &definition, "p", (0, 29), None).await,
        keyed(0..=29)
    );
    assert_eq!(
        publish_one(&mut publisher, wide).await,
        PartOutcome::AlreadyPublished
    );

    // The same interval, a part of it and an overlap, each with other rows.
    let mut different = Vec::new();
    for (start, end) in [(10, 19), (12, 14), (25, 35)] {
        let batch = rows((start..=end).map(|key| (key, -1.0)));
        different.push(submit(storage, &definition, id, "p", (start, end), &batch).await);
    }
    let good = submit(storage, &definition, id, "p", (40, 49), &keyed(40..=49)).await;
    different.push(good);
    let report = publisher.publish(different).await.unwrap();
    for rejected in &report.submissions[..3] {
        assert!(
            matches!(rejected, Err(Error::ConflictingContent { .. })),
            "{rejected:?}"
        );
    }
    assert!(report.submissions[3].is_ok(), "the others still go through");
    assert_eq!(
        publisher.snapshot().coverage(&partition("p")).intervals(),
        [interval(0, 29), interval(40, 49)]
    );
    assert_eq!(
        read(storage, &definition, "p", (0, 29), None).await,
        keyed(0..=29)
    );
}

#[tokio::test]
async fn results_from_other_input_versions_conflict() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let input = |version| InputRef {
        stream: versioned("source", "A", "1").stream(),
        version,
        ranges: vec![interval(0, 9)],
    };
    let mut submissions = Vec::new();
    for version in [3, 4] {
        let id = attempt(&publisher, version);
        let mut writer = writer(&world.storage, &definition, id, WriterOptions::default());
        let mut assignment = assignment("p", 0, Some(9));
        assignment.inputs.insert("source".into(), input(version));
        writer.assign(assignment).unwrap();
        writer.push(&partition("p"), None, &keyed(0..=9)).unwrap();
        submissions.push(writer.finish().await.unwrap().submissions.remove(0));
    }
    let report = publisher.publish(submissions).await.unwrap();
    assert!(report.submissions[0].is_ok());
    assert!(matches!(
        report.submissions[1],
        Err(Error::ConflictingContent { .. })
    ));

    let mut requirement = Requirement::partitions(["p"]);
    requirement.input_versions.insert("source".into(), 3);
    let snapshot = publisher.snapshot();
    assert!(
        snapshot
            .find_gaps(&range(0, 9), &requirement)
            .unwrap()
            .is_empty()
    );
    requirement.input_versions.insert("source".into(), 4);
    assert_eq!(
        snapshot.find_gaps(&range(0, 9), &requirement).unwrap(),
        [interval(0, 9)]
    );
}

#[tokio::test]
async fn missing_or_foreign_files_are_rejected() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let id = attempt(&publisher, 1);
    let good = submit(&world.storage, &definition, id, "p", (0, 9), &keyed(0..=9)).await;

    let mut missing = good.clone();
    missing.files[0].path = missing.files[0].path.replace("-g1-a1-", "-g1-a1-0");
    assert_ne!(missing.files[0].path, good.files[0].path);
    let mut renamed = good.clone();
    renamed.files[0].path = "data/all/part-00000.parquet".into();
    let mut short = good.clone();
    short.files[0].size_bytes += 1;
    let mut rowless = good.clone();
    rowless.files.clear();
    for bad in [missing, renamed, short, rowless] {
        let report = publisher.publish(vec![bad]).await.unwrap();
        assert!(report.submissions[0].is_err());
    }
    let mut foreign = good.clone();
    foreign.stream = versioned("other", "A", "1").stream();
    let report = publisher.publish(vec![foreign]).await.unwrap();
    assert!(matches!(
        report.submissions[0],
        Err(Error::IdentityMismatch { .. })
    ));
    assert!(publisher.snapshot().coverage_records().is_empty());
    publish_one(&mut publisher, good).await;
}

#[tokio::test]
async fn artifacts_count_only_when_a_part_refers_to_them() {
    let world = World::new();
    let definition = definition("A");
    let stream = definition.stream();
    let storage = &world.storage;
    let mut publisher = world.publisher(&definition).await;
    let model = Bytes::from_static(b"weights");

    // A crash after the upload leaves an object that proves nothing.
    let artifact = storage
        .put_artifact(&stream, "onnx", model.clone())
        .await
        .unwrap();
    assert!(
        publisher
            .refresh()
            .await
            .unwrap()
            .coverage_records()
            .is_empty()
    );
    assert_eq!(
        storage
            .put_artifact(&stream, "onnx", model.clone())
            .await
            .unwrap(),
        artifact
    );

    let mut submissions = Vec::new();
    for (index, sha) in [None, Some([9; 32])].into_iter().enumerate() {
        let id = attempt(&publisher, index as u64);
        let mut writer = writer(storage, &definition, id, WriterOptions::default());
        writer
            .assign(assignment(
                "p",
                index as i64 * 10,
                Some(index as i64 * 10 + 9),
            ))
            .unwrap();
        let mut artifact = artifact.clone();
        if let Some(sha) = sha {
            // A reference to something that was never uploaded.
            let missing = Digest::from_bytes(sha);
            artifact.uri = artifact
                .uri
                .replace(&artifact.sha256.to_string(), &missing.to_string());
            artifact.sha256 = missing;
        }
        let proof = Proof {
            source_position: Some("offset 7".into()),
            artifacts: vec![artifact],
            ..through(index as i64 * 10 + 9)
        };
        writer.prove(&partition("p"), proof).unwrap();
        submissions.push(writer.finish().await.unwrap().submissions.remove(0));
    }
    let report = publisher.publish(submissions).await.unwrap();
    assert!(report.submissions[0].is_ok());
    assert!(matches!(
        report.submissions[1],
        Err(Error::CorruptArtifact { .. })
    ));
    let part = &publisher.snapshot().coverage_records()[0].part;
    assert_eq!(part.source_position.as_deref(), Some("offset 7"));
    assert_eq!(part.artifacts, std::slice::from_ref(&artifact));
    assert_eq!(
        storage
            .read_artifact(&stream, &part.artifacts[0])
            .await
            .unwrap(),
        model
    );

    // Damage and foreign addresses are detected on reading.
    let folder = storage.layout().artifacts(&stream);
    let path = folder.clone().join(artifact.sha256.to_string());
    storage
        .object_store()
        .put(&path, "Weights".into())
        .await
        .unwrap();
    let damaged = storage.read_artifact(&stream, &artifact).await;
    assert!(matches!(damaged, Err(Error::CorruptArtifact { .. })));
    assert!(storage.put_artifact(&stream, "onnx", model).await.is_err());
    storage.object_store().delete(&path).await.unwrap();
    let missing = storage.read_artifact(&stream, &artifact).await;
    assert!(matches!(missing, Err(Error::CorruptArtifact { .. })));
    let other = versioned("other", "A", "1").stream();
    assert!(storage.read_artifact(&other, &artifact).await.is_err());
}

#[tokio::test]
async fn a_damaged_artifact_is_refused_without_reading_more_than_its_length() {
    let world = World::new();
    let (storage, stream) = (&world.storage, definition("A").stream());
    let model = Bytes::from_static(b"sixteen bytes ok");
    let artifact = storage
        .put_artifact(&stream, "raw", model.clone())
        .await
        .unwrap();
    assert_eq!(artifact.size_bytes, 16);
    let folder = storage.layout().artifacts(&stream);
    let path = folder.join(artifact.sha256.to_string());
    let read = async |stored: Option<Vec<u8>>, claimed_size: Option<u64>| {
        match stored {
            Some(bytes) => {
                let stored = storage.object_store().put(&path, bytes.into()).await;
                stored.unwrap();
            }
            None => storage.object_store().delete(&path).await.unwrap(),
        }
        {
            let mut script = world.script.lock().unwrap();
            (script.claimed_size, script.served_bytes) = (claimed_size, Some(0));
        }
        let result = storage.read_artifact(&stream, &artifact).await;
        (result, world.script.lock().unwrap().served_bytes.unwrap())
    };
    let refused = |result: perper_delta::Result<Bytes>, expected: &str| match result {
        Err(Error::CorruptArtifact { reason, .. }) => {
            assert!(reason.contains(expected), "{reason}");
        }
        other => panic!("{other:?}"),
    };

    let (result, served) = read(Some(model.to_vec()), None).await;
    assert_eq!((result.unwrap(), served), (model.clone(), 16));

    // The length alone tells, so no content is read.
    let huge = vec![0; 1024 * 1024];
    let (result, served) = read(Some(huge.clone()), None).await;
    refused(result, "1048576 bytes instead of 16");
    assert_eq!(served, 0);
    let (result, served) = read(Some(b"short".to_vec()), None).await;
    refused(result, "5 bytes instead of 16");
    assert_eq!(served, 0);

    // A store that reports the right length and sends another one. The first
    // part is refused, and no more are requested.
    let (result, served) = read(Some(huge), Some(16)).await;
    refused(result, "more than 16 bytes");
    assert!(served <= 64 * 1024, "{served}");
    let (result, _) = read(Some(b"short".to_vec()), Some(16)).await;
    refused(result, "5 bytes with SHA-256");

    let (result, _) = read(Some(b"SIXTEEN bytes ok".to_vec()), None).await;
    refused(result, "16 bytes with SHA-256");
    let (result, _) = read(None, None).await;
    refused(result, "the object is missing");
}

#[tokio::test]
async fn a_local_artifact_that_is_cut_while_it_is_read_is_refused() {
    let world = World::new();
    let stream = definition("A").stream();
    let model = Bytes::from_static(b"sixteen bytes ok");
    let put = |storage: Storage| {
        let model = model.clone();
        async move { storage.put_artifact(&stream, "raw", model).await }
    };
    let artifact = put(world.storage.clone()).await.unwrap();
    let limit = Duration::from_secs(10);
    let refused = |result: perper_delta::Result<()>, length: u64| match result {
        Err(Error::CorruptArtifact { reason, .. }) => {
            assert!(reason.starts_with(&format!("{length} bytes")), "{reason}");
        }
        other => panic!("{other:?}"),
    };
    let path = world.storage.layout().artifacts(&stream);
    let path = format!("/{path}/{}", artifact.sha256);
    for length in [0, 5] {
        std::fs::write(&path, &model).unwrap();
        world.script.lock().unwrap().cut_after_open = Some(length);
        let reading = world.storage.read_artifact(&stream, &artifact);
        let result = tokio::time::timeout(limit, reading).await;
        refused(result.expect("reading hangs").map(drop), length);

        // A process without a receipt checks the content before a commit.
        std::fs::write(&path, &model).unwrap();
        let config = world.config("team", "other");
        let (other, script) = open_recorded(&config, world.clock.clone());
        script.lock().unwrap().cut_after_open = Some(length);
        let result = tokio::time::timeout(limit, put(other)).await;
        refused(result.expect("checking hangs").map(drop), length);
        assert_eq!(script.lock().unwrap().cut_after_open, None);
    }
    std::fs::write(&path, &model).unwrap();
    let whole = world.storage.read_artifact(&stream, &artifact).await;
    assert_eq!(whole.unwrap(), model);
}

#[tokio::test]
async fn an_artifact_is_refused_when_its_length_changes_before_the_content_is_read() {
    let world = World::new();
    let stream = definition("A").stream();
    let model = Bytes::from_static(b"sixteen bytes ok");
    let put = |storage: Storage| {
        let model = model.clone();
        async move { storage.put_artifact(&stream, "raw", model).await }
    };
    let artifact = put(world.storage.clone()).await.unwrap();

    // The store announces 17 bytes, and all that can be read are the right 16.
    let change = |script: &Mutex<Script>| {
        let mut script = script.lock().unwrap();
        (script.extend_before_open, script.cut_after_open) = (Some(17), Some(16));
    };
    let config = world.config("team", "other");
    let (other, script) = open_recorded(&config, world.clock.clone());
    change(&world.script);
    let read = world.storage.read_artifact(&stream, &artifact).await;
    change(&script);
    let checked = put(other.clone()).await;
    for result in [read.map(drop), checked.map(drop)] {
        match result {
            Err(Error::CorruptArtifact { reason, .. }) => {
                assert_eq!(reason, "17 bytes instead of 16");
            }
            other => panic!("{other:?}"),
        }
    }
    let script = script.lock().unwrap().cut_after_open;
    assert_eq!(script, None, "the content was asked for");
    assert_eq!(put(other).await.unwrap(), artifact);
}

/// Answers like S3, but every body breaks off after `short`.
async fn serve_broken_bodies(listener: TcpListener) {
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        tokio::spawn(async move {
            let mut stream = BufReader::new(stream);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                if stream.read_line(&mut request).await.unwrap() == 0 {
                    return;
                }
            }
            let request = request.to_lowercase();
            let length = request
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .map_or(0, |length| length.parse().unwrap());
            stream.read_exact(&mut vec![0; length]).await.unwrap();
            let (length, body) = match request.split(' ').next().unwrap() {
                "put" => (0, ""),
                "head" => (16, ""),
                _ => (16, "short"),
            };
            let answer = format!(
                "HTTP/1.1 200 OK\r\nETag: \"1\"\r\n\
                 Last-Modified: Tue, 22 Dec 2026 10:00:00 GMT\r\n\
                 Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
            );
            stream.write_all(answer.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        });
    }
}

#[tokio::test]
async fn an_artifact_whose_transfer_breaks_off_is_an_error_of_the_store() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(serve_broken_bodies(listener));
    let (_, s3) = S3Server::default().start().await;
    let world = World::new();
    let config = StorageConfig {
        backend: Backend::S3(S3Config {
            endpoint: Some(endpoint),
            ..s3
        }),
        ..world.config("team", "s3")
    };
    let storage = Storage::open(&config).unwrap();
    let stream = definition("A").stream();
    let model = Bytes::from_static(b"sixteen bytes ok");
    // The same object from a store that works.
    let (_, s3) = S3Server::default().start().await;
    let config = StorageConfig {
        backend: Backend::S3(s3),
        ..world.config("team", "s3")
    };
    let intact = Storage::open(&config).unwrap();
    let artifact = intact.put_artifact(&stream, "raw", model.clone()).await;
    let artifact = artifact.unwrap();
    let limit = Duration::from_secs(10);
    // The object may be whole, so it is not called corrupt, and the caller can
    // try again.
    let read = storage.read_artifact(&stream, &artifact);
    let read = tokio::time::timeout(limit, read).await.expect("hangs");
    assert!(matches!(read, Err(Error::ObjectStore(_))), "{read:?}");
    let put = storage.put_artifact(&stream, "raw", model);
    let put = tokio::time::timeout(limit, put).await.expect("hangs");
    assert!(matches!(put, Err(Error::ObjectStore(_))), "{put:?}");
}

#[tokio::test]
async fn an_absurd_length_of_an_artifact_is_an_error() {
    let world = World::new();
    let (storage, stream) = (&world.storage, definition("A").stream());
    let mut artifact = storage
        .put_artifact(&stream, "raw", Bytes::from_static(b"x"))
        .await
        .unwrap();
    // With the true length in the store, and with a store that repeats it.
    for size_bytes in [u64::MAX, 1 << 62, 1 << 45] {
        artifact.size_bytes = size_bytes;
        for claimed_size in [None, Some(size_bytes)] {
            world.script.lock().unwrap().claimed_size = claimed_size;
            let result = storage.read_artifact(&stream, &artifact).await;
            assert!(
                matches!(result, Err(Error::CorruptArtifact { .. })),
                "{result:?}"
            );
        }
    }
}

#[tokio::test]
async fn late_rows_are_a_revision_with_exact_bounds() {
    let world = World::new();
    let definition = definition("A");
    let storage = &world.storage;
    let mut publisher = world.publisher(&definition).await;
    let id = attempt(&publisher, 1);
    let published = rows([(99, 0.0), (100, 1.0), (100, 2.0), (103, 3.0)]);
    let submission = submit(storage, &definition, id, "p", (0, 110), &published).await;
    publish_one(&mut publisher, submission).await;
    let before = publisher.snapshot().version();
    let history = History::<i64>::new(storage, definition.stream());
    let pinned = history.snapshot(None).await.unwrap().unwrap();

    let revision = Revision {
        partition: partition("p"),
        physical: None,
        rows: rows([(100, 7.0), (102, 8.0), (103, 9.0), (103, 9.5)]),
        source_positions: ["a", "b", "c", "d"].map(String::from).to_vec(),
        inputs: Default::default(),
        id: PartId(Digest::from_bytes([1; 32])),
        attempt: attempt(&publisher, 2),
    };
    let version = before + 1;
    world.fault(&entry(version), Fault::LoseAnswer);
    let revised = publisher
        .publish_revision(&revision, &Terms::default())
        .await
        .unwrap();
    assert_eq!(
        (revised.record.version, revised.already_published),
        (version, false)
    );
    assert_eq!(
        revised.record.affected,
        [interval(100, 100), interval(102, 103)]
    );
    assert!(
        publisher
            .publish_revision(&revision, &Terms::default())
            .await
            .unwrap()
            .already_published
    );
    let mut other = revision.clone();
    other.rows = rows([(100, 7.5)]);
    other.source_positions.truncate(1);
    let conflict = publisher.publish_revision(&other, &Terms::default()).await;
    assert!(matches!(conflict, Err(Error::ConflictingContent { .. })));

    // A reader that missed every notice finds it by comparing versions.
    let latest = history.snapshot(None).await.unwrap().unwrap();
    assert_eq!(
        latest.revisions_since(before),
        std::slice::from_ref(&revised.record)
    );
    assert!(latest.revisions_since(version).is_empty());
    assert_eq!(
        latest.coverage(&partition("p")).intervals(),
        [interval(0, 110)]
    );
    assert_eq!(
        read(storage, &definition, "p", (0, 110), None).await,
        rows([
            (99, 0.0),
            (100, 1.0),
            (100, 2.0),
            (100, 7.0),
            (102, 8.0),
            (103, 3.0),
            (103, 9.0),
            (103, 9.5)
        ])
    );
    let request = ScanRequest::new(range(0, 110), Requirement::partitions(["p"]));
    let old = pinned.scan(request).unwrap().collect().await.unwrap();
    assert_eq!(old, published, "the pinned version did not change");

    let mut open = revision;
    open.rows = rows([(111, 0.0)]);
    open.source_positions = vec!["e".into()];
    open.id = PartId(Digest::from_bytes([2; 32]));
    assert!(matches!(
        publisher.publish_revision(&open, &Terms::default()).await,
        Err(Error::InvalidInput(_))
    ));
}

#[tokio::test]
async fn parts_with_common_keys_are_refused_and_the_first_repeated_one_is_named() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let mut writer = writer(
        &world.storage,
        &definition,
        attempt(&publisher, 1),
        options(16 * MIB, 1.0),
    );
    writer.assign(assignment("p", 0, Some(99))).unwrap();
    let submission = writer.finish().await;
    let mut submission = submission.unwrap().submissions.remove(0);
    let part = submission.parts.remove(0);
    let with = |name: &str, start, end| {
        let mut part = part.clone();
        part.partition = partition(name);
        part.interval = interval(start, end);
        part
    };

    let apart = [("p", 20, 29), ("q", 0, 29), ("p", 0, 9), ("p", 10, 19)];
    for (repeated, named) in [
        (&[("p", 25, 26), ("p", 5, 5)][..], ("p", 25, 26)),
        (&[("p", 30, 39), ("q", 29, 40), ("p", 0, 9)], ("q", 29, 40)),
        (
            &[("p", 30, 90), ("p", 40, 41), ("p", 80, 95)],
            ("p", 40, 41),
        ),
    ] {
        let parts = apart.iter().chain(repeated);
        submission.parts = parts.map(|(name, a, b)| with(name, *a, *b)).collect();
        let report = publisher.publish(vec![submission.clone()]).await.unwrap();
        let error = report.submissions[0].as_ref().unwrap_err();
        let (name, start, end) = named;
        let expected = format!(
            "{} of partition `{name}` is submitted twice",
            interval(start, end)
        );
        assert!(error.to_string().contains(&expected), "{error}");
    }

    submission.parts = apart.map(|(name, a, b)| with(name, a, b)).to_vec();
    let report = publisher.publish(vec![submission]).await.unwrap();
    assert_eq!(report.submissions[0].as_ref().unwrap().len(), 4);
}

/// The parts before the repeated one follow each other without a gap.
#[tokio::test]
async fn a_late_repeated_part_among_many_is_found_quickly() {
    const PARTS: i64 = 8000;
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let mut writer = writer(
        &world.storage,
        &definition,
        attempt(&publisher, 1),
        options(16 * MIB, 1.0),
    );
    writer.assign(assignment("p", 0, Some(99))).unwrap();
    let submission = writer.finish().await;
    let mut submission = submission.unwrap().submissions.remove(0);
    let part = submission.parts.remove(0);
    let keys = (0..PARTS).chain([PARTS - 1]);
    submission.parts = keys
        .map(|key| {
            let mut part = part.clone();
            part.interval = interval(key, key);
            part
        })
        .collect();

    let mut times = Vec::new();
    for _ in 0..3 {
        let submissions = vec![submission.clone()];
        let began = std::time::Instant::now();
        let report = publisher.publish(submissions).await.unwrap();
        times.push(began.elapsed());
        let error = report.submissions[0].as_ref().unwrap_err().to_string();
        let expected = "[7999, 7999] of partition `p` is submitted twice";
        assert!(error.contains(expected), "{error}");
    }
    let shortest = times.iter().min().unwrap();
    println!("{PARTS} parts and a repeated one: {shortest:?}");
    assert!(*shortest < Duration::from_secs(1), "{times:?}");
}

#[tokio::test]
async fn publish_settings_do_not_change_the_identity() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    for (index, target) in [16 * MIB, 32 * MIB].into_iter().enumerate() {
        let id = attempt(&publisher, index as u64);
        let mut writer = writer(&world.storage, &definition, id, options(target, 1.0));
        let start = index as i64 * 10;
        writer
            .assign(assignment("p", start, Some(start + 9)))
            .unwrap();
        writer
            .push(&partition("p"), None, &keyed(start..=start + 9))
            .unwrap();
        let submission = writer.finish().await.unwrap().submissions.remove(0);
        publish_one(&mut publisher, submission).await;
    }
    assert_eq!(
        read(&world.storage, &definition, "p", (0, 19), None).await,
        keyed(0..=19)
    );
}

#[tokio::test]
async fn a_definition_with_other_columns_does_not_take_over_the_table() {
    let world = World::new();
    let definition = definition("A");
    let publisher = world.publisher(&definition).await;
    let mut changed = definition.clone();
    let fields = simple_schema().arrow().fields()[..1].to_vec();
    changed.schema = perper_delta::schema::DatasetSchema::new::<i64>(
        Arc::new(arrow::datatypes::Schema::new(fields)),
        "ts",
    )
    .unwrap();
    let result = take_over::<i64>(&world.storage, &changed, PublisherConfig::new("x")).await;
    assert!(matches!(result, Err(Error::IdentityMismatch { .. })));
    drop(publisher);
}
