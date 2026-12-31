//! Finding datasets, over S3 and over a directory (spec §2.7, §5.6, §7.5).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use perper_core::identity::{ParamMap, ParamValue};
use perper_delta::Error;
use perper_delta::catalog::{CatalogStatus, DatasetDefinition};
use perper_delta::clock::SystemClock;
use perper_delta::config::{Backend, ChecksumMode, ConditionalPut, S3Config, StorageConfig};
use perper_delta::publisher::{Publisher, PublisherConfig};
use perper_delta::reader::History;
use perper_delta::storage::Storage;
use perper_delta::table::Requirement;
use tokio::sync::Notify;

use crate::common::*;
use crate::s3::S3Server;
use crate::writing::Noise;

fn s3_storage(config: S3Config, scope: &str, cache: &std::path::Path) -> Storage {
    Storage::open(&StorageConfig {
        backend: Backend::S3(config),
        root_prefix: "lab/history".into(),
        access_scope: scope.into(),
        cache_dir: cache.to_owned(),
        cache_max_bytes: None,
        lease_ttl: perper_delta::config::DEFAULT_LEASE_TTL,
    })
    .unwrap()
}

/// Publishes ten covered keys, without rows when `empty`.
async fn fill(storage: &Storage, definition: &DatasetDefinition, empty: bool) {
    let mut publisher = acquire(storage, definition).await;
    let id = attempt(&publisher, 1);
    let batch = if empty {
        keyed(0..=9).slice(0, 0)
    } else {
        keyed(0..=9)
    };
    let submission = submit(storage, definition, id, "p", (0, 9), &batch).await;
    publish_one(&mut publisher, submission).await;
}

fn device(name: &str) -> ParamMap {
    ParamMap::from([("device".into(), ParamValue::String(name.into()))])
}

#[tokio::test]
async fn a_second_process_finds_and_reads_datasets_over_s3() {
    let (server, config) = S3Server::default().start().await;
    let caches = tempfile::tempdir().unwrap();
    let producer = s3_storage(config.clone(), "team", &caches.path().join("a"));
    for name in ["A", "B", "C", "D", "E"] {
        fill(&producer, &definition(name), name == "B").await;
    }
    fill(&producer, &versioned("measurements", "A", "2"), false).await;
    fill(&producer, &versioned("other/family", "A", "1"), false).await;

    // Another process, another cache, no definition loaded.
    let reader = s3_storage(config.clone(), "team", &caches.path().join("b"));
    server.pages.store(0, Ordering::SeqCst);
    let all = reader.list_instances(None, &ParamMap::new()).await.unwrap();
    assert_eq!(all.len(), 7);
    assert_eq!(
        server.pages.load(Ordering::SeqCst),
        3,
        "seven objects, three per page"
    );
    let found = reader
        .list_instances(Some("measurements"), &device("A"))
        .await
        .unwrap();
    let versions: Vec<&str> = found
        .iter()
        .map(|found| found.code_version.as_str())
        .collect();
    assert_eq!(
        versions,
        ["1", "2"],
        "every matching version of the definition"
    );
    assert_eq!(
        reader
            .list_instances(Some("other/family"), &ParamMap::new())
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        reader
            .list_instances(Some("other"), &ParamMap::new())
            .await
            .unwrap()
            .is_empty()
    );
    let typed = ParamMap::from([("device".into(), ParamValue::Int64(1))]);
    assert!(
        reader
            .list_instances(None, &typed)
            .await
            .unwrap()
            .is_empty()
    );

    // Unchanged descriptors come from the cache, per access scope.
    let reads = server.descriptor_reads.load(Ordering::SeqCst);
    reader.list_instances(None, &ParamMap::new()).await.unwrap();
    assert_eq!(server.descriptor_reads.load(Ordering::SeqCst), reads);
    let guest = s3_storage(config.clone(), "guest", &caches.path().join("b"));
    guest.list_instances(None, &ParamMap::new()).await.unwrap();
    assert_eq!(server.descriptor_reads.load(Ordering::SeqCst), reads + 7);

    let history = History::<i64>::from_descriptor(&reader, &found[0]);
    assert_eq!(found[0].schema().unwrap(), simple_schema());
    let gaps = history
        .find_gaps(&range(0, 12), &Requirement::partitions(["p"]), None)
        .await;
    assert_eq!(gaps.unwrap(), [interval(10, 12)]);
    assert_eq!(
        read(&reader, &definition("A"), "p", (0, 9), None).await,
        keyed(0..=9)
    );

    // An unreadable page is an error and never a shorter list.
    for page in 1..=3 {
        server.pages.store(0, Ordering::SeqCst);
        server.broken_page.store(page, Ordering::SeqCst);
        let result = reader.list_instances(None, &ParamMap::new()).await;
        assert!(matches!(result, Err(Error::ObjectStore(_))), "page {page}");
    }
    assert!(
        server.checksums.lock().unwrap().is_empty(),
        "no optional checksums"
    );
    // Every lease was given back.
    for storage in [&producer, &reader, &guest] {
        storage.settle_releases().await.unwrap();
    }
    let roots: BTreeSet<String> = server
        .keys()
        .iter()
        .map(|key| key.split('/').take(3).collect::<Vec<_>>().join("/"))
        .collect();
    assert_eq!(
        roots,
        BTreeSet::from(["lab/history/catalog".into(), "lab/history/tables".into()])
    );
}

#[tokio::test]
async fn s3_settings_reach_the_requests() {
    let (server, config) = S3Server::default().start().await;
    let caches = tempfile::tempdir().unwrap();
    let checked = S3Config {
        checksum_mode: ChecksumMode::Sha256,
        ..config.clone()
    };
    let storage = s3_storage(checked, "team", caches.path());
    fill(&storage, &definition("A"), false).await;
    assert!(!server.checksums.lock().unwrap().is_empty());

    // Two coordinators on the same bucket: the log entry is created once.
    let other = s3_storage(config, "team", &caches.path().join("other"));
    let (a, b) = (definition("race"), definition("race"));
    let (first, second) = tokio::join!(
        take_over::<i64>(&storage, &a, PublisherConfig::new("a")),
        take_over::<i64>(&other, &b, PublisherConfig::new("b")),
    );
    let generations: Vec<u64> = [first, second]
        .iter()
        .flatten()
        .map(Publisher::generation)
        .collect();
    assert!(generations.contains(&2), "{generations:?}");
    let history = History::<i64>::new(&storage, definition("race").stream());
    assert_eq!(history.snapshot(None).await.unwrap().unwrap().version(), 1);
}

#[tokio::test]
async fn a_large_file_reaches_s3_in_parts_or_not_at_all() {
    let (server, config) = S3Server::default().start().await;
    let caches = tempfile::tempdir().unwrap();
    let storage = s3_storage(config, "team", caches.path());
    let mut definition = definition("A");
    definition.schema = Noise::schema();
    let mut publisher = acquire(&storage, &definition).await;
    // Longer than one part of 16 MiB.
    let batch = Noise(21).rows(0..5, 4 * MIB as usize);
    let options = options(64 * MIB, 60.0);
    let mut writer = writer(&storage, &definition, attempt(&publisher, 1), options);
    writer.assign(assignment("p", 0, Some(4))).unwrap();
    writer.push(&partition("p"), None, &batch).unwrap();

    server.broken_part.store(2, Ordering::SeqCst);
    assert!(writer.finish().await.is_err());
    let has_data = || server.keys().iter().any(|key| key.contains("/data/all/"));
    assert!(!has_data());
    assert!(server.uploads.lock().unwrap().is_empty(), "aborted");
    server.broken_part.store(0, Ordering::SeqCst);
    let submission = writer.finish().await.unwrap().submissions.remove(0);
    assert!(submission.files[0].size_bytes > 16 * MIB && has_data());
    publish_one(&mut publisher, submission).await;
    let found = read(&storage, &definition, "p", (0, 4), None).await;
    assert!(found == batch);
    drop(publisher);
}

#[tokio::test]
async fn a_store_without_conditional_creation_is_read_only() {
    let caches = tempfile::tempdir().unwrap();
    // Declared by the configuration, or found out by the probe.
    let declared = |config| S3Config {
        conditional_put: ConditionalPut::Unsupported,
        ..config
    };
    let mut ignoring = S3Server::default();
    ignoring.ignore_conditions = true;
    for (server, declare) in [(S3Server::default(), true), (ignoring, false)] {
        let (server, config) = server.start().await;
        let config = if declare { declared(config) } else { config };
        let storage = s3_storage(config, "team", caches.path());
        let definition = definition("A");
        let history = History::<i64>::new(&storage, definition.stream());
        assert!(history.snapshot(None).await.unwrap().is_none());
        let result = take_over::<i64>(&storage, &definition, PublisherConfig::new("a")).await;
        assert!(
            matches!(result, Err(Error::NoConditionalPut(_))),
            "{result:?}"
        );
        storage.settle_releases().await.unwrap();
        assert!(server.keys().is_empty(), "nothing is left behind");
    }
}

#[tokio::test]
async fn a_known_dataset_is_opened_without_the_catalog() {
    let world = World::new();
    let definition = definition("A");
    fill(&world.storage, &definition, false).await;
    world.take_requests();
    read(&world.storage, &definition, "p", (0, 9), None).await;
    let requests = world.take_requests();
    assert!(
        !requests.iter().any(|request| request.contains("/catalog")),
        "{requests:?}"
    );
}

#[tokio::test]
async fn the_catalog_is_rebuilt_from_the_tables() {
    let world = World::new();
    let storage = &world.storage;
    fill(storage, &definition("A"), false).await;
    fill(storage, &definition("empty"), true).await;
    // Owned, but nothing was ever published.
    let idle = world.publisher(&definition("idle")).await;
    let before = storage
        .list_instances(None, &ParamMap::new())
        .await
        .unwrap();
    assert_eq!(before.len(), 2);

    let catalog = format!("/{}", storage.layout().catalog());
    std::fs::remove_dir_all(&catalog).unwrap();
    assert!(
        storage
            .list_instances(None, &ParamMap::new())
            .await
            .unwrap()
            .is_empty()
    );
    let recovery = storage.recover_catalog().await.unwrap();
    assert_eq!(recovery.restored.len(), 2);
    assert_eq!(recovery.without_coverage, [*idle.snapshot().stream()]);
    assert!(recovery.failed.is_empty(), "{recovery:?}");
    let after = storage
        .list_instances(None, &ParamMap::new())
        .await
        .unwrap();
    assert_eq!(before, after);
    let again = storage.recover_catalog().await.unwrap();
    assert_eq!((again.restored.len(), again.intact.len()), (0, 2));

    // A table that cannot be read is reported and does not stop the rest.
    let broken = format!("/{}/not-a-stream", storage.layout().tables());
    std::fs::create_dir(&broken).unwrap();
    std::fs::write(format!("{broken}/x"), "x").unwrap();
    let recovery = storage.recover_catalog().await.unwrap();
    assert_eq!((recovery.intact.len(), recovery.failed.len()), (2, 1));
}

#[tokio::test]
async fn a_failing_catalog_fails_neither_a_commit_nor_a_takeover() {
    let world = World::new();
    let definition = definition("A");
    let listed = async || {
        let found = world.storage.list_instances(None, &ParamMap::new()).await;
        found.unwrap().len()
    };
    let mut publisher = world.publisher(&definition).await;
    assert_eq!(publisher.catalog().status(), CatalogStatus::NotDue);
    let id = attempt(&publisher, 1);
    let submission = submit(&world.storage, &definition, id, "p", (0, 9), &keyed(0..=9)).await;

    // The commit is confirmed, and the failure is reported next to it.
    world.fault("catalog/", Fault::Refuse);
    let report = publisher.publish(vec![submission]).await.unwrap();
    assert!(report.submissions[0].is_ok());
    let status = publisher.catalog().settled().await;
    let CatalogStatus::Failed { error } = status else {
        panic!("{status:?}");
    };
    assert!(error.contains("the request was refused"), "{error}");
    assert_eq!((publisher.catalog().failures(), listed().await), (1, 0));
    assert_eq!(
        read(&world.storage, &definition, "p", (0, 9), None).await,
        keyed(0..=9)
    );

    // So is a takeover.
    world.fault("catalog/", Fault::Refuse);
    let mut successor = world.publisher(&definition).await;
    assert_eq!(successor.generation(), 2);
    let status = successor.catalog().settled().await;
    assert!(matches!(status, CatalogStatus::Failed { .. }), "{status:?}");
    assert_eq!((successor.catalog().failures(), listed().await), (1, 0));

    // A catalog without an answer delays nothing, and the next publication
    // repairs the copy.
    let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    world.fault(
        "catalog/",
        Fault::Pause {
            reached: Arc::clone(&reached),
            go_on: Arc::clone(&go_on),
        },
    );
    let id = attempt(&successor, 1);
    for start in [10, 20] {
        let batch = keyed(start..=start + 9);
        let keys = (start, start + 9);
        let submission = submit(&world.storage, &definition, id, "p", keys, &batch).await;
        let report = successor.publish(vec![submission]).await.unwrap();
        assert!(report.submissions[0].is_ok());
    }
    reached.notified().await;
    assert_eq!(successor.catalog().status(), CatalogStatus::Writing);
    assert_eq!(listed().await, 0);
    go_on.notify_one();
    assert_eq!(successor.catalog().settled().await, CatalogStatus::InPlace);
    assert_eq!((successor.catalog().failures(), listed().await), (1, 1));
}

#[tokio::test]
async fn a_stale_descriptor_does_not_open_another_table() {
    let world = World::new();
    let definition = definition("A");
    fill(&world.storage, &definition, false).await;
    let stale = world
        .storage
        .list_instances(None, &ParamMap::new())
        .await
        .unwrap()
        .remove(0);
    let table = world.storage.layout().table(&definition.stream());
    std::fs::remove_dir_all(format!("/{table}")).unwrap();
    fill(&world.storage, &definition, false).await;

    let old = History::<i64>::from_descriptor(&world.storage, &stale);
    assert!(matches!(
        old.snapshot(None).await,
        Err(Error::IdentityMismatch { .. })
    ));
    let current = world
        .storage
        .list_instances(None, &ParamMap::new())
        .await
        .unwrap()
        .remove(0);
    assert_ne!(current.table_id, stale.table_id);
    let new = History::<i64>::from_descriptor(&world.storage, &current);
    assert!(new.snapshot(None).await.unwrap().is_some());

    // A table that was copied to the address of another stream is refused.
    let other = versioned("other", "A", "1");
    let target = format!("/{}", world.storage.layout().table(&other.stream()));
    std::fs::rename(format!("/{table}"), target).unwrap();
    let moved = History::<i64>::new(&world.storage, other.stream());
    assert!(matches!(
        moved.snapshot(None).await,
        Err(Error::IdentityMismatch { .. })
    ));
}

#[tokio::test]
async fn private_parameters_and_credentials_stay_out_of_the_catalog() {
    let world = World::new();
    let mut definition = definition("A");
    let token = ParamValue::String("token-4711".into());
    definition
        .spec
        .params
        .insert("source_account".into(), token);
    definition.private.insert("source_account".into());
    fill(&world.storage, &definition, false).await;
    let found = world
        .storage
        .list_instances(None, &device("A"))
        .await
        .unwrap()
        .remove(0);
    assert!(found.has_private_params && !found.params.contains_key("source_account"));
    let text = serde_json::to_string(&found).unwrap();
    let paths = world.objects().await.join("\n");
    for secret in ["token-4711", "source_account"] {
        assert!(!text.contains(secret) && !paths.contains(secret));
    }
    let wanted = ParamMap::from([("source_account".into(), ParamValue::Null)]);
    assert!(
        world
            .storage
            .list_instances(None, &wanted)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_family_without_history_is_an_empty_list() {
    let world = World::new();
    let storage =
        Storage::open_with_clock(&world.config("team", "c"), Arc::new(SystemClock::default()));
    let found = storage
        .unwrap()
        .list_instances(Some("measurements"), &ParamMap::new())
        .await;
    assert!(found.unwrap().is_empty());
    assert!(world.objects().await.is_empty());
}
