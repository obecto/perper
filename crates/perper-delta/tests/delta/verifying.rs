//! What has to be true before a version is acknowledged (spec §5.2).

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use perper_core::identity::Digest;
use perper_delta::Error;
use perper_delta::catalog::DatasetDefinition;
use perper_delta::publisher::PartOutcome;
use perper_delta::service::Attempt;
use perper_delta::storage::Storage;
use perper_delta::writer::{Proof, Submission, WriterOptions};
use tokio::sync::Notify;

use crate::common::*;

/// The table as a directory.
fn table(world: &World, definition: &DatasetDefinition) -> PathBuf {
    let table = world.storage.layout().table(&definition.stream());
    Path::new("/").join(table.to_string())
}

/// Changes one byte in the middle of a file.
fn corrupt(path: &Path) {
    let mut bytes = std::fs::read(path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    std::fs::write(path, bytes).unwrap();
}

#[tokio::test]
async fn a_corrupted_data_file_of_the_same_length_is_not_published() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let version = publisher.snapshot().version();
    // Written by this process, or by one whose uploads it knows nothing about.
    let worker = world.reopen("team", "worker");
    for (storage, is_last) in [(&world.storage, false), (&worker, true)] {
        let id = attempt(&publisher, 1);
        let submission = submit(storage, &definition, id, "p", (0, 9), &keyed(0..=9)).await;
        let path = table(&world, &definition).join(&submission.files[0].path);
        let intact = std::fs::read(&path).unwrap();
        corrupt(&path);
        for _ in 0..2 {
            let report = publisher.publish(vec![submission.clone()]).await.unwrap();
            let Err(error @ Error::Corrupt { .. }) = &report.submissions[0] else {
                panic!("{report:?}");
            };
            assert!(error.to_string().contains("SHA-256"), "{error}");
        }
        assert_eq!(publisher.snapshot().version(), version);
        assert!(publisher.snapshot().coverage_records().is_empty());

        // The same bytes under a new entity tag are read and accepted, and
        // the damaged copy is not left in the cache.
        std::fs::write(&path, intact).unwrap();
        if is_last {
            publish_one(&mut publisher, submission).await;
        }
    }
    let found = read(&world.storage, &definition, "p", (0, 9), None).await;
    assert_eq!(found, keyed(0..=9));
}

#[tokio::test]
async fn a_submission_from_elsewhere_is_compared_with_its_files() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let id = attempt(&publisher, 1);
    let worker = world.reopen("team", "worker");
    let good = submit(&worker, &definition, id, "p", (0, 9), &keyed(0..=9)).await;

    let change = |change: &dyn Fn(&mut Submission<i64>)| {
        let mut changed = good.clone();
        change(&mut changed);
        changed
    };
    let wrong = [
        (
            "hash",
            change(&|s| s.files[0].sha256 = Some(Digest::from_bytes([1; 32]))),
        ),
        ("no hash", change(&|s| s.files[0].sha256 = None)),
        ("bounds", change(&|s| s.files[0].min_key = -5)),
        (
            "partition",
            change(&|s| s.files[0].max_partition = "z".into()),
        ),
        (
            "row count",
            change(&|s| {
                s.files[0].rows = 9;
                s.parts[0].rows = 9;
            }),
        ),
        (
            "checksum",
            change(&|s| s.parts[0].checksum = Digest::from_bytes([1; 32])),
        ),
        (
            "interval",
            change(&|s| s.parts[0].interval = interval(0, 8)),
        ),
        (
            "other partition",
            change(&|s| s.parts[0].partition = partition("q")),
        ),
    ];
    for (what, bad) in wrong {
        let report = publisher.publish(vec![bad]).await.unwrap();
        assert!(report.submissions[0].is_err(), "{what}");
    }
    assert!(publisher.snapshot().coverage_records().is_empty());
    let outcome = publish_one(&mut publisher, good).await;
    assert!(matches!(outcome, PartOutcome::Published { .. }));
}

/// One empty interval whose end is proven by an artifact.
async fn with_artifact(
    storage: &Storage,
    definition: &DatasetDefinition,
    attempt: Attempt,
    artifact: &perper_delta::artifacts::ArtifactRef,
) -> Submission<i64> {
    let mut writer = writer(storage, definition, attempt, WriterOptions::default());
    writer.assign(assignment("p", 0, Some(9))).unwrap();
    // The artifact belongs to a bound inside the interval.
    let proof = Proof {
        artifacts: vec![artifact.clone()],
        ..through(4)
    };
    writer.prove(&partition("p"), proof).unwrap();
    writer.prove(&partition("p"), through(9)).unwrap();
    writer.finish().await.unwrap().submissions.remove(0)
}

#[tokio::test]
async fn a_corrupted_artifact_of_the_same_length_is_not_referred_to() {
    let world = World::new();
    let definition = definition("A");
    let stream = definition.stream();
    let mut publisher = world.publisher(&definition).await;
    let worker = world.reopen("team", "worker");
    for (storage, is_last) in [(&world.storage, false), (&worker, true)] {
        let bytes = Bytes::from(format!("weights {is_last}"));
        let artifact = storage
            .put_artifact(&stream, "onnx", bytes.clone())
            .await
            .unwrap();
        let folder = world.storage.layout().artifacts(&stream);
        let path = Path::new("/")
            .join(folder.to_string())
            .join(artifact.sha256.to_string());
        corrupt(&path);
        let id = attempt(&publisher, 1);
        let submission = with_artifact(storage, &definition, id, &artifact).await;
        assert_eq!(submission.parts[0].checkpoints.len(), 1);
        let report = publisher.publish(vec![submission.clone()]).await.unwrap();
        assert!(
            matches!(report.submissions[0], Err(Error::CorruptArtifact { .. })),
            "{report:?}"
        );
        assert!(publisher.snapshot().coverage_records().is_empty());
        std::fs::write(&path, bytes).unwrap();
        if is_last {
            publish_one(&mut publisher, submission).await;
        }
    }
}

/// Lets a directory be written to but not opened, so it cannot be synced.
/// Returns whether that has an effect: it has none for the superuser.
fn forbid_sync(directory: &Path, is_forbidden: bool) -> bool {
    let mode = if is_forbidden { 0o300 } else { 0o755 };
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(mode)).unwrap();
    std::fs::File::open(directory).is_err()
}

#[tokio::test]
async fn nothing_is_acknowledged_before_it_is_synced_to_the_local_disk() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let id = attempt(&publisher, 1);
    let submission = submit(&world.storage, &definition, id, "p", (0, 9), &keyed(0..=9)).await;
    let version = publisher.snapshot().version() + 1;
    let log = table(&world, &definition).join("_delta_log");
    let entry = log.join(format!("{version:020}.json"));

    // The names of the data files are not durable: no log entry is sent.
    let file = table(&world, &definition).join(&submission.files[0].path);
    let data = file.parent().unwrap();
    if !forbid_sync(data, true) {
        assert!(!forbid_sync(data, false));
        eprintln!("not checked: the superuser can open every directory");
        return;
    }
    let failed = publisher.publish(vec![submission.clone()]).await;
    assert!(matches!(failed, Err(Error::LocalFile { .. })), "{failed:?}");
    assert!(!std::fs::exists(&entry).unwrap());
    forbid_sync(data, false);

    // The entry exists and its name is not durable: no success.
    let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let fault = Fault::Pause {
        reached: Arc::clone(&reached),
        go_on: Arc::clone(&go_on),
    };
    world.fault(&format!("{version:020}.json"), fault);
    let again = submission.clone();
    let publication = tokio::spawn(async move {
        let result = publisher.publish(vec![again]).await;
        (publisher, result)
    });
    reached.notified().await;
    assert!(forbid_sync(&log, true));
    go_on.notify_one();
    let (mut publisher, failed) = publication.await.unwrap();
    forbid_sync(&log, false);
    assert!(
        matches!(failed, Err(Error::UnknownOutcome(_))),
        "{failed:?}"
    );
    assert!(std::fs::exists(&entry).unwrap());

    // Repeating it syncs the entry and recognizes the publication.
    let outcome = publish_one(&mut publisher, submission).await;
    assert_eq!(outcome, PartOutcome::AlreadyPublished);
    assert_eq!(publisher.snapshot().version(), version);
}
