//! Equal-size Parquet substitutions must not become published rows.

use std::fs;
use std::path::{Path, PathBuf};

use perper_core::identity::{Digest, PartId, PublishConfig};
use perper_delta::Error;
use perper_delta::config::DEFAULT_LEASE_TTL;
use perper_delta::maintenance::{MaintenanceConfig, OptimizePlan};
use perper_delta::reader::{History, ScanRequest};
use perper_delta::revision::Correction;
use perper_delta::storage::Storage;
use perper_delta::table::Requirement;
use perper_delta::terms::Terms;

use crate::common::*;

#[tokio::test]
async fn authenticated_parquet_survives_checkpoint_and_cache_corruption() {
    check_integrity(false).await;
}

#[tokio::test]
async fn legacy_parquet_is_fetched_and_upgraded_by_compaction() {
    check_integrity(true).await;
}

/// Recreate pre-tag commits, including the service files.
fn remove_digests(commits: &[PathBuf]) {
    for path in commits {
        let mut lines = String::new();
        for line in fs::read_to_string(path).unwrap().lines() {
            let mut action: serde_json::Value = serde_json::from_str(line).unwrap();
            if let Some(add) = action["add"].as_object_mut() {
                let tags = add.remove("tags").unwrap();
                assert!(tags["perper.sha256"].is_string());
            }
            lines.push_str(&action.to_string());
            lines.push('\n');
        }
        fs::write(path, lines).unwrap();
    }
}

async fn check_integrity(legacy: bool) {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("store")).unwrap();
    let config = config(dir.path(), "team", "cache");
    let storage = Storage::open(&config).unwrap();
    let definition = definition("integrity");
    let mut publisher = acquire(&storage, &definition).await;
    let log = storage.local_log(&definition.stream()).unwrap().unwrap();
    let table = log.parent().unwrap();
    let mut commits = Vec::new();
    for key in [1, 2] {
        let submission = submit(
            &storage,
            &definition,
            attempt(&publisher, key as u64),
            "p",
            (key, key),
            &rows([(key, 1.0)]),
        )
        .await;
        publish_one(&mut publisher, submission).await;
        commits.push(log.join(format!("{:020}.json", publisher.snapshot().version())));
    }
    let altered = submit(
        &storage,
        &definition,
        attempt(&publisher, 3),
        "p",
        (1, 1),
        &rows([(1, 2.0)]),
    )
    .await;
    let replacement = fs::read(table.join(&altered.files[0].path)).unwrap();
    if legacy {
        drop(publisher);
        remove_digests(&commits);
    } else {
        assert!(publisher.checkpoint(1).await.unwrap().is_some());
        drop(publisher);
    }

    let mut publisher = acquire(&storage, &definition).await;
    let snapshot = publisher.snapshot();
    assert_eq!(snapshot.files().len(), 2);
    assert!(
        snapshot
            .files()
            .iter()
            .all(|(f, _)| f.sha256.is_none() == legacy)
    );
    let file = &snapshot
        .files()
        .iter()
        .find(|(f, _)| f.min_key == 1)
        .unwrap()
        .0;
    let source = table.join(&file.path);
    let original = fs::read(&source).unwrap();
    assert_eq!(original.len(), replacement.len());
    assert_ne!(original, replacement);
    let expected = rows([(1, 1.0), (2, 1.0)]);
    let read_all = || read(&storage, &definition, "p", (1, 2), None);
    assert_eq!(read_all().await, expected);
    let copy = fs::read_dir(config.cache_dir.join(".perper-copies"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|path| fs::read(path).unwrap() == original)
        .unwrap();
    fs::write(&copy, &replacement).unwrap();
    assert_eq!(read_all().await, expected);
    assert_eq!(fs::read(&copy).unwrap(), original);

    let config = MaintenanceConfig {
        min_small_files: 2,
        ..Default::default()
    };
    let plan = OptimizePlan::new(snapshot, &PublishConfig::default(), &config, 0);
    let id = attempt(&publisher, 4);
    fs::write(&copy, &replacement).unwrap();
    if !legacy {
        fs::write(&source, &replacement).unwrap();
        let request = ScanRequest::new(range(1, 2), Requirement::partitions(["p"]));
        let error = snapshot.scan(request).unwrap().collect().await.unwrap_err();
        assert!(matches!(error, Error::Corrupt { .. }) && error.to_string().contains("SHA-256"));
        assert!(!copy.exists());
        let error = snapshot.prepare_optimize(&plan, id).await.unwrap_err();
        assert!(matches!(error, Error::Corrupt { .. }) && error.to_string().contains("SHA-256"));
        fs::write(&source, &original).unwrap();
        fs::write(&copy, &replacement).unwrap();
    }
    let prepared = snapshot.prepare_optimize(&plan, id).await.unwrap();
    publisher.commit_optimize(prepared).await.unwrap();
    let latest = History::<i64>::new(&storage, definition.stream())
        .snapshot(None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest.files().len(), 1);
    assert!(latest.files()[0].0.sha256.is_some());
    assert_eq!(read_all().await, expected);
}

/// Changes one byte, which leaves the size as it is.
fn change(path: &Path) {
    let mut bytes = fs::read(path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    fs::write(path, bytes).unwrap();
}

#[tokio::test]
async fn a_reader_downloads_a_file_without_a_digest_once() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let log = world.storage.local_log(&definition.stream());
    let log = log.unwrap().unwrap();
    let mut commits = Vec::new();
    for start in [0, 10] {
        let (id, keys) = (attempt(&publisher, 1), (start, start + 9));
        let batch = keyed(start..=start + 9);
        let submission = submit(&world.storage, &definition, id, "p", keys, &batch).await;
        publish_one(&mut publisher, submission).await;
        commits.push(log.join(format!("{:020}.json", publisher.snapshot().version())));
    }
    drop(publisher);
    remove_digests(&commits);

    let (storage, script) = world.reopen_with_ttl("reader", DEFAULT_LEASE_TTL);
    let mut publisher = acquire(&storage, &definition).await;
    let snapshot = publisher.snapshot().clone();
    let paths: Vec<_> = snapshot.files().iter().map(|(f, _)| &f.path).collect();
    assert_eq!(paths.len(), 2);
    assert!(snapshot.files().iter().all(|(f, _)| f.sha256.is_none()));
    let is_data = |request: &String| {
        request.starts_with("GET ") && paths.iter().any(|path| request.ends_with(*path))
    };
    // The downloads of data files since the last time.
    let downloads = || {
        let requests = std::mem::take(&mut script.lock().unwrap().requests);
        requests.iter().filter(|request| is_data(request)).count()
    };
    let scan = |start, end, reuse_downloads| {
        let mut request = ScanRequest::new(range(start, end), Requirement::partitions(["p"]));
        request.reuse_downloads = reuse_downloads;
        snapshot.scan(request).unwrap().collect()
    };

    for key in 0..20 {
        assert_eq!(scan(key, key, true).await.unwrap(), keyed(key..=key));
    }
    assert_eq!(downloads(), 2);

    // A changed copy of the same size is downloaded again and never returned.
    let table = log.parent().unwrap();
    let original = fs::read(table.join(paths[0])).unwrap();
    let copy = fs::read_dir(world.directory.path().join("reader/.perper-copies"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| fs::read(path).unwrap() == original)
        .unwrap();
    change(&copy);
    assert_eq!(scan(0, 19, true).await.unwrap(), keyed(0..=19));
    assert_eq!(downloads(), 1);
    assert_eq!(fs::read(&copy).unwrap(), original);

    // So is an evicted one.
    storage.cache().evict_to(0).unwrap();
    for _ in 0..2 {
        assert_eq!(scan(0, 19, true).await.unwrap(), keyed(0..=19));
    }
    assert_eq!(downloads(), 2);

    // Whoever does not ask for it, a merge and a correction get new downloads.
    for _ in 0..2 {
        assert_eq!(scan(0, 19, false).await.unwrap(), keyed(0..=19));
        assert_eq!(downloads(), 2);
    }
    let config = MaintenanceConfig {
        min_small_files: 2,
        ..Default::default()
    };
    let plan = OptimizePlan::new(&snapshot, &PublishConfig::default(), &config, 0);
    let id = attempt(&publisher, 2);
    let _ = snapshot.prepare_optimize(&plan, id).await.unwrap();
    assert_eq!(downloads(), 2);
    let correction = Correction {
        id: PartId(Digest::from_bytes([1; 32])),
        based_on: snapshot.version(),
        submission: submit(&storage, &definition, id, "p", (5, 5), &rows([(5, 9.0)])).await,
    };
    publisher
        .replace_interval(&correction, &Terms::default())
        .await
        .unwrap();
    // To rewrite the file, and to prove what stays before and after the key.
    assert_eq!(downloads(), 3);
}

#[tokio::test]
async fn the_check_of_an_upload_never_uses_an_earlier_download() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let id = attempt(&publisher, 1);
    let worker = world.reopen("team", "worker");
    let submission = submit(&worker, &definition, id, "p", (0, 9), &keyed(0..=9)).await;
    let version = publisher.snapshot().version() + 1;

    // The check succeeds and leaves a good copy, only the commit fails.
    for _ in 0..4 {
        world.fault(&format!("{version:020}.json"), Fault::Refuse);
    }
    world.take_requests();
    publisher
        .publish(vec![submission.clone()])
        .await
        .unwrap_err();
    let path = submission.files[0].path.clone();
    let is_download = |r: &String| r.starts_with("GET ") && r.ends_with(&path);
    assert_eq!(
        world
            .take_requests()
            .iter()
            .filter(|r| is_download(r))
            .count(),
        1
    );

    // The object changes. The copy would still pass.
    let log = world.storage.local_log(&definition.stream());
    let table = log.unwrap().unwrap().parent().unwrap().to_owned();
    change(&table.join(&path));
    let report = publisher.publish(vec![submission]).await.unwrap();
    let refused = &report.submissions[0];
    assert!(matches!(refused, Err(Error::Corrupt { .. })), "{refused:?}");
    assert_eq!(
        world
            .take_requests()
            .iter()
            .filter(|r| is_download(r))
            .count(),
        1
    );
}
