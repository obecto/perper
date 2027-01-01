//! Merging files whose SHA-256 the log does not have, because an earlier
//! version of the library wrote them (spec §5.5).

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use arrow::array::RecordBatch;
use parquet::arrow::ArrowWriter;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::metadata::KeyValue;
use parquet::file::properties::{EnabledStatistics, WriterProperties};
use perper_core::identity::{Digest, PartId, PublishConfig};
use perper_delta::catalog::DatasetDefinition;
use perper_delta::maintenance::{
    MaintenanceConfig, MaintenanceReport, OptimizePlan, VacuumOptions,
};
use perper_delta::publisher::Publisher;
use perper_delta::revision::{Correction, Revision};
use perper_delta::terms::Terms;
use perper_delta::writer::WriterOptions;
use perper_delta::{Error, Result};
use tokio::sync::Notify;

use crate::common::*;

/// Rows of one logical partition for a file in one physical partition.
type Rows<'a> = (&'a str, Option<&'a str>, (i64, i64));

/// Publishes one part for each partition, over all keys that `rows` has of it.
async fn add(world: &World, publisher: &mut Publisher<i64>, rows: &[Rows<'_>]) {
    let id = attempt(publisher, 1);
    let mut writer = writer(
        &world.storage,
        &definition("A"),
        id,
        WriterOptions::default(),
    );
    let mut names: Vec<_> = rows.iter().map(|(name, ..)| *name).collect();
    names.dedup();
    for name in names {
        let keys = || rows.iter().filter(|row| row.0 == name).map(|row| row.2);
        let first = keys().map(|(first, _)| first).min().unwrap();
        let last = keys().map(|(_, last)| last).max().unwrap();
        writer.assign(assignment(name, first, Some(last))).unwrap();
        for (_, place, (from, to)) in rows.iter().filter(|row| row.0 == name) {
            let place = place.map(physical);
            let batch = keyed(*from..=*to);
            writer
                .push(&partition(name), place.as_ref(), &batch)
                .unwrap();
        }
    }
    let mut finished = writer.finish().await.unwrap();
    assert_eq!((finished.submissions.len(), finished.unproven_rows), (1, 0));
    let submission = finished.submissions.remove(0);
    let report = publisher.publish(vec![submission]).await.unwrap();
    assert!(report.submissions[0].is_ok());
}

fn table(world: &World, definition: &DatasetDefinition) -> PathBuf {
    let table = world.storage.layout().table(&definition.stream());
    PathBuf::from(format!("/{table}"))
}

/// Takes the SHA-256 of the selected files out of the log, which leaves the
/// table as an earlier version of the library wrote it, and opens it again.
async fn forget_digests(world: &World, is_old: impl Fn(&str) -> bool) -> Publisher<i64> {
    let definition = definition("A");
    for entry in fs::read_dir(table(world, &definition).join("_delta_log")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let mut lines = String::new();
        for line in fs::read_to_string(&path).unwrap().lines() {
            let mut action: serde_json::Value = serde_json::from_str(line).unwrap();
            if let Some(add) = action["add"].as_object_mut()
                && is_old(add["path"].as_str().unwrap())
            {
                add.remove("tags");
            }
            lines.push_str(&action.to_string());
            lines.push('\n');
        }
        fs::write(path, lines).unwrap();
    }
    world.publisher(&definition).await
}

/// The active data files by their smallest key.
fn paths(publisher: &Publisher<i64>) -> Vec<String> {
    let mut files: Vec<_> = publisher.snapshot().files().iter().collect();
    files.sort_by_key(|(file, _)| (file.min_key, file.physical.clone(), file.path.clone()));
    files.iter().map(|(file, _)| file.path.clone()).collect()
}

fn are_tagged(publisher: &Publisher<i64>) -> Vec<bool> {
    let files = publisher.snapshot().files().iter();
    files.map(|(file, _)| file.sha256.is_some()).collect()
}

/// Replaces an object by other bytes of the same size. Returns what was there.
fn overwrite(world: &World, path: &str, change: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let object = table(world, &definition("A")).join(path);
    let intact = fs::read(&object).unwrap();
    let mut content = intact.clone();
    change(&mut content);
    assert!(content != intact && content.len() == intact.len());
    fs::write(&object, content).unwrap();
    // An intact copy would be used instead of the object.
    let _ = fs::remove_dir_all(world.directory.path().join("cache"));
    intact
}

/// The same with a readable file that has other rows.
fn damage(world: &World, path: &str, change: impl Fn(&RecordBatch) -> RecordBatch) -> Vec<u8> {
    let object = table(world, &definition("A")).join(path);
    let size = fs::metadata(&object).unwrap().len() as usize;
    let reader = ParquetRecordBatchReaderBuilder::try_new(fs::File::open(&object).unwrap());
    let batches: Vec<_> = reader
        .unwrap()
        .build()
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let [batch] = batches.as_slice() else {
        panic!("{} batches", batches.len());
    };
    let changed = change(batch);
    assert_ne!(changed, *batch);
    let write = |padding: usize| {
        let padding = KeyValue::new("padding".into(), "x".repeat(padding));
        let properties = WriterProperties::builder()
            .set_compression(Compression::ZSTD(ZstdLevel::default()))
            .set_statistics_enabled(EnabledStatistics::None)
            .set_key_value_metadata(Some(vec![padding]))
            .build();
        let mut writer =
            ArrowWriter::try_new(Vec::new(), changed.schema(), Some(properties)).unwrap();
        writer.write(&changed).unwrap();
        writer.into_inner().unwrap()
    };
    let room = size - write(0).len();
    let content = (0..=room).rev().map(write);
    let found = content.into_iter().find(|new| new.len() == size).unwrap();
    overwrite(world, path, |content| *content = found)
}

/// Another value in the last row.
fn other_value(batch: &RecordBatch) -> RecordBatch {
    let last = batch.num_rows() - 1;
    let values: arrow::array::Float64Array =
        arrow::array::AsArray::as_primitive::<arrow::datatypes::Float64Type>(batch.column(1))
            .iter()
            .enumerate()
            .map(|(row, value)| if row == last { Some(-1.0) } else { value })
            .collect();
    let mut columns = batch.columns().to_vec();
    columns[1] = std::sync::Arc::new(values);
    RecordBatch::try_new(batch.schema(), columns).unwrap()
}

/// The last key is one more, and beyond the statistics in the log.
fn other_key(batch: &RecordBatch) -> RecordBatch {
    let mut keys = keys_of(batch);
    *keys.last_mut().unwrap() += 1;
    let mut columns = batch.columns().to_vec();
    columns[0] = std::sync::Arc::new(arrow::array::Int64Array::from(keys));
    RecordBatch::try_new(batch.schema(), columns).unwrap()
}

/// The rows that belong to other keys, in the place of the own ones.
fn rows_of(batch: &RecordBatch, keys: impl IntoIterator<Item = i64>) -> RecordBatch {
    let values = rows(keys.into_iter().map(|key| (key, key as f64 / 2.0)));
    let mut columns = batch.columns().to_vec();
    columns[..2].clone_from_slice(values.columns());
    RecordBatch::try_new(batch.schema(), columns).unwrap()
}

async fn maintain(publisher: &mut Publisher<i64>) -> Result<MaintenanceReport> {
    let config = MaintenanceConfig {
        min_small_files: 2,
        ..MaintenanceConfig::default()
    };
    publisher
        .maintain(
            &PublishConfig::default(),
            &config,
            1000,
            &VacuumOptions::default(),
        )
        .await
}

/// Damages one file and checks that a cycle fails with an error that names
/// exactly `suspects`, and changes nothing. Then the file is intact again.
async fn assert_refused(
    world: &World,
    publisher: &mut Publisher<i64>,
    path: &str,
    suspects: &[&str],
    change: impl Fn(&RecordBatch) -> RecordBatch,
) {
    let intact = damage(world, path, change);
    assert_names(world, publisher, suspects).await;
    fs::write(table(world, &definition("A")).join(path), intact).unwrap();
}

/// Checks that a cycle fails with an error that names exactly `suspects`, and
/// changes nothing.
async fn assert_names(world: &World, publisher: &mut Publisher<i64>, suspects: &[&str]) {
    let (version, files) = (publisher.snapshot().version(), paths(publisher));
    let objects = world.objects().await;
    let error = maintain(publisher).await.unwrap_err();
    let Error::Corrupt { path: named, .. } = &error else {
        panic!("{error}");
    };
    let mut named: Vec<_> = named.split(", ").collect();
    named.sort_unstable();
    let mut suspects = suspects.to_vec();
    suspects.sort_unstable();
    assert_eq!(named, suspects, "{error}");
    publisher.refresh().await.unwrap();
    assert_eq!(
        (publisher.snapshot().version(), paths(publisher)),
        (version, files)
    );
    let merged = |paths: Vec<String>| {
        let data = paths.into_iter().filter(|path| path.contains("/data/"));
        data.collect::<Vec<_>>()
    };
    assert_eq!(merged(world.objects().await), merged(objects));
}

/// Checks that a cycle leaves `files` files, all of them with a SHA-256.
async fn assert_merged(publisher: &mut Publisher<i64>, files: usize) {
    let report = maintain(publisher).await.unwrap();
    assert!(report.optimize.version.is_some());
    assert_eq!(are_tagged(publisher), vec![true; files]);
}

#[tokio::test]
async fn a_damaged_file_without_a_digest_is_not_merged() {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    add(&world, &mut publisher, &[("p", None, (0, 9))]).await;
    add(&world, &mut publisher, &[("p", None, (10, 19))]).await;
    let mut publisher = forget_digests(&world, |_| true).await;
    assert_eq!(are_tagged(&publisher), [false, false]);
    for path in paths(&publisher) {
        assert_refused(&world, &mut publisher, &path, &[&path], other_value).await;
        assert_refused(&world, &mut publisher, &path, &[&path], other_key).await;
    }

    assert_merged(&mut publisher, 1).await;
    let all = read(&world.storage, &definition("A"), "p", (0, 19), None).await;
    assert_eq!(all, keyed(0..=19));
}

#[tokio::test]
async fn a_part_over_several_files_is_proven_as_a_whole() {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    // Each part has a file in both physical partitions, which are merged apart.
    for start in [0, 20] {
        let parts = [
            ("p", Some("a"), (start, start + 9)),
            ("p", Some("b"), (start + 10, start + 19)),
        ];
        add(&world, &mut publisher, &parts).await;
    }
    assert_eq!(publisher.snapshot().coverage_records().len(), 2);
    let mut publisher = forget_digests(&world, |_| true).await;
    let [a, b, c, d] = <[String; 4]>::try_from(paths(&publisher)).unwrap();
    assert_refused(&world, &mut publisher, &a, &[&a, &b], other_value).await;
    assert_refused(&world, &mut publisher, &d, &[&c, &d], other_value).await;

    assert_merged(&mut publisher, 2).await;
    let all = read(&world.storage, &definition("A"), "p", (0, 39), None).await;
    assert_eq!(all, keyed(0..=39));
}

#[tokio::test]
async fn a_file_with_several_parts_is_proven_for_each() {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    for start in [0, 10] {
        let keys = (start, start + 9);
        add(
            &world,
            &mut publisher,
            &[("p", None, keys), ("q", None, keys)],
        )
        .await;
    }
    let mut publisher = forget_digests(&world, |_| true).await;
    assert_eq!(publisher.snapshot().coverage_records().len(), 4);
    let files = paths(&publisher);
    assert_eq!(files.len(), 2);
    // The last row of a file belongs to `q`, and the first one to `p`.
    let first_value = |batch: &RecordBatch| {
        let (first, rest) = (batch.slice(0, 1), batch.slice(1, batch.num_rows() - 1));
        arrow::compute::concat_batches(&batch.schema(), &[other_value(&first), rest]).unwrap()
    };
    for path in &files {
        assert_refused(&world, &mut publisher, path, &[path.as_str()], other_value).await;
        assert_refused(&world, &mut publisher, path, &[path.as_str()], first_value).await;
    }

    assert_merged(&mut publisher, 1).await;
    for name in ["p", "q"] {
        let all = read(&world.storage, &definition("A"), name, (0, 19), None).await;
        assert_eq!(all, keyed(0..=19));
    }
}

fn late(publisher: &Publisher<i64>, id: u8, values: &[(i64, f64)]) -> Revision<i64> {
    Revision {
        partition: partition("p"),
        physical: None,
        rows: rows(values.iter().copied()),
        source_positions: values
            .iter()
            .map(|(key, _)| format!("{id}-{key}"))
            .collect(),
        inputs: Default::default(),
        id: PartId(Digest::from_bytes([id; 32])),
        attempt: attempt(publisher, u64::from(id)),
    }
}

/// Late rows, a correction that cuts the part and replaces some of them, and
/// more late rows on top of it.
#[tokio::test]
async fn revised_parts_are_proven_with_their_revisions() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    add(&world, &mut publisher, &[("p", None, (0, 9))]).await;
    let revision = late(&publisher, 1, &[(2, 20.0), (5, 50.0), (9, 90.0)]);
    publisher
        .publish_revision(&revision, &Terms::default())
        .await
        .unwrap();
    let id = attempt(&publisher, 2);
    let batch = rows([(4, 40.0), (6, 60.0)]);
    let correction = Correction {
        id: PartId(Digest::from_bytes([2; 32])),
        based_on: publisher.snapshot().version(),
        submission: submit(&world.storage, &definition, id, "p", (4, 6), &batch).await,
    };
    publisher
        .replace_interval(&correction, &Terms::default())
        .await
        .unwrap();
    let revision = late(&publisher, 3, &[(5, 55.0), (6, 66.0)]);
    publisher
        .publish_revision(&revision, &Terms::default())
        .await
        .unwrap();
    assert_eq!(publisher.snapshot().coverage_records().len(), 3);

    let expected = read(&world.storage, &definition, "p", (0, 9), None).await;
    let mut publisher = forget_digests(&world, |_| true).await;
    let files = paths(&publisher);
    assert_eq!(files.len(), 4);
    for path in &files {
        let intact = damage(&world, path, other_value);
        let error = maintain(&mut publisher).await.unwrap_err();
        assert!(
            matches!(&error, Error::Corrupt { path: named, .. } if named.contains(path)),
            "{error}"
        );
        fs::write(table(&world, &definition).join(path), intact).unwrap();
    }

    assert_merged(&mut publisher, 1).await;
    let all = read(&world.storage, &definition, "p", (0, 9), None).await;
    assert_eq!(all, expected);
    assert_eq!(keys_of(&all), [0, 1, 2, 2, 3, 4, 5, 6, 6, 7, 8, 9, 9]);
}

/// The parts have one file with a digest and one without.
#[tokio::test]
async fn only_files_without_a_digest_are_suspected() {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    for start in [0, 20] {
        let parts = [
            ("p", Some("a"), (start, start + 9)),
            ("p", Some("b"), (start + 10, start + 19)),
        ];
        add(&world, &mut publisher, &parts).await;
    }
    let [a, b, ..] = <[String; 4]>::try_from(paths(&publisher)).unwrap();
    let mut publisher = forget_digests(&world, |path| path == a).await;
    let tagged = are_tagged(&publisher).into_iter().filter(|tagged| *tagged);
    assert_eq!(tagged.count(), 3);
    assert_refused(&world, &mut publisher, &a, &[&a], other_value).await;
    // A file with a digest is refused for that alone.
    let intact = damage(&world, &b, other_value);
    let error = maintain(&mut publisher).await.unwrap_err().to_string();
    assert!(error.contains("SHA-256") && error.contains(&b), "{error}");
    fs::write(table(&world, &definition("A")).join(&b), intact).unwrap();

    assert_merged(&mut publisher, 2).await;
    let all = read(&world.storage, &definition("A"), "p", (0, 39), None).await;
    assert_eq!(all, keyed(0..=39));
}

/// A file without a digest has lost a part, and has the rows of another file
/// instead. So it seems to hold all of the part that it shares with that file.
#[tokio::test]
async fn a_part_that_is_lost_behind_repeated_rows_is_noticed() {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    let shared = [("p", Some("a"), (0, 4)), ("p", Some("b"), (5, 9))];
    add(&world, &mut publisher, &shared).await;
    for keys in [(10, 14), (20, 29)] {
        add(&world, &mut publisher, &[("p", Some("a"), keys)]).await;
    }
    assert_merged(&mut publisher, 2).await;
    for keys in [(30, 39), (40, 49)] {
        add(&world, &mut publisher, &[("p", Some("a"), keys)]).await;
    }
    let damaged = paths(&publisher).swap_remove(0);
    let mut publisher = forget_digests(&world, |path| path == damaged).await;
    let untagged = are_tagged(&publisher).into_iter().filter(|tagged| !tagged);
    assert_eq!(untagged.count(), 1);

    // The number of rows and the first and last key stay the same.
    let repeat = |batch: &RecordBatch| {
        let keys = keys_of(batch).into_iter();
        let lost = |key: i64| (10..=14).contains(&key);
        rows_of(batch, keys.map(|key| if lost(key) { key - 5 } else { key }))
    };
    assert_refused(&world, &mut publisher, &damaged, &[&damaged], repeat).await;

    assert_merged(&mut publisher, 2).await;
    for (from, to) in [(0, 14), (20, 49)] {
        let all = read(&world.storage, &definition("A"), "p", (from, to), None).await;
        assert_eq!(all, keyed(from..=to));
    }
}

/// As a merged file, and as one that is read only to prove another one.
#[tokio::test]
async fn a_file_that_is_no_parquet_file_any_more_is_named() {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    // Only the files in `a` are merged, `b` has a single one.
    let parts = [("p", Some("a"), (0, 9)), ("p", Some("b"), (10, 19))];
    add(&world, &mut publisher, &parts).await;
    add(&world, &mut publisher, &[("p", Some("a"), (20, 29))]).await;
    let mut publisher = forget_digests(&world, |_| true).await;
    let [a, b, _] = <[String; 3]>::try_from(paths(&publisher)).unwrap();
    for path in [&a, &b] {
        let end = |content: &mut Vec<u8>| {
            let magic = content.len() - 4;
            assert_eq!(&content[magic..], b"PAR1");
            content[magic..].copy_from_slice(b"XXXX");
        };
        // The magic bytes at the start are never read, the first page is.
        let start = |content: &mut Vec<u8>| content[..32].fill(b'X');
        for change in [&end as &dyn Fn(&mut Vec<u8>), &start] {
            let intact = overwrite(&world, path, change);
            assert_names(&world, &mut publisher, &[path]).await;
            fs::write(table(&world, &definition("A")).join(path), intact).unwrap();
        }
    }

    // `b` is not replaced, so it stays without a digest.
    let report = maintain(&mut publisher).await.unwrap();
    assert!(report.optimize.version.is_some());
    let files = publisher.snapshot().files();
    assert_eq!(files.len(), 2);
    assert!(files.iter().any(|(file, _)| file.path == b));
    for (file, _) in files {
        assert_eq!(file.sha256.is_none(), file.path == b, "{}", file.path);
    }
    let all = read(&world.storage, &definition("A"), "p", (0, 29), None).await;
    assert_eq!(all, keyed(0..=29));
}

/// Two files have exchanged rows of the part that they share, and only one of
/// them is merged. The part is complete, but a reader of key 1 would not open
/// the other file, because its statistics begin at 2.
#[tokio::test]
async fn a_row_that_moved_out_of_the_statistics_of_another_file_is_noticed() {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    let (a, b) = (Some("a"), Some("b"));
    let shared = [("p", a, (0, 1)), ("p", b, (2, 3)), ("p", a, (4, 4))];
    add(&world, &mut publisher, &shared).await;
    add(&world, &mut publisher, &[("p", a, (20, 29))]).await;
    let mut publisher = forget_digests(&world, |_| true).await;
    let [merged, other, _] = <[String; 3]>::try_from(paths(&publisher)).unwrap();
    damage(&world, &merged, |batch| {
        assert_eq!(keys_of(batch), [0, 1, 4]);
        rows_of(batch, [0, 2, 4])
    });
    damage(&world, &other, |batch| {
        assert_eq!(keys_of(batch), [2, 3]);
        rows_of(batch, [1, 3])
    });
    assert_names(&world, &mut publisher, &[&other]).await;
}

/// Two parts with a file in each of the physical partitions, without a digest.
async fn split_parts(world: &World, places: &[&str]) -> Publisher<i64> {
    let mut publisher = world.publisher(&definition("A")).await;
    for part in [0, 1] {
        let parts: Vec<Rows<'_>> = (part * places.len() as i64..)
            .zip(places)
            .map(|(at, place)| ("p", Some(*place), (at * 10, at * 10 + 9)))
            .collect();
        add(world, &mut publisher, &parts).await;
    }
    forget_digests(world, |_| true).await
}

fn plan(publisher: &Publisher<i64>) -> OptimizePlan {
    let config = MaintenanceConfig {
        min_small_files: 2,
        ..MaintenanceConfig::default()
    };
    OptimizePlan::new(publisher.snapshot(), &PublishConfig::default(), &config, 0)
}

/// Every proof needs all files. Each is read once to prove others, and once
/// more if it is merged after that.
#[tokio::test]
async fn many_merges_read_no_file_more_than_twice() {
    let world = World::new();
    let publisher = split_parts(&world, &["a", "b", "c", "d"]).await;
    let _ = fs::remove_dir_all(world.directory.path().join("cache"));
    world.take_requests();
    let id = attempt(&publisher, 1000);
    let plan = plan(&publisher);
    let prepared = publisher.snapshot().prepare_optimize(&plan, id).await;
    let _ = prepared.unwrap();
    let requests = world.take_requests();
    let count = |path: &String| {
        let reads = requests.iter().filter(|one| one.starts_with("GET "));
        reads.filter(|one| one.ends_with(path.as_str())).count()
    };
    let mut counts: Vec<_> = paths(&publisher).iter().map(count).collect();
    counts.sort_unstable();
    // The files of the first merge are not needed again.
    assert_eq!(counts, [1, 1, 2, 2, 2, 2, 2, 2]);
}

/// A file is intact when it is read to prove another one, and damaged when it
/// is merged itself.
#[tokio::test]
async fn merged_rows_are_proven_whatever_was_known_of_their_file() {
    let world = World::new();
    let publisher = split_parts(&world, &["a", "b"]).await;
    let [a, b, ..] = <[String; 4]>::try_from(paths(&publisher)).unwrap();
    let (reached, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let pause = Fault::Pause {
        reached: Arc::clone(&reached),
        go_on: Arc::clone(&go_on),
    };
    // The first merged file, when the second merge has not begun.
    world.fault("/data/", pause);
    let id = attempt(&publisher, 1000);
    let plan = plan(&publisher);
    let (prepared, ()) = during(publisher.snapshot().prepare_optimize(&plan, id), async {
        reached.notified().await;
        damage(&world, &b, other_value);
        go_on.notify_one();
    })
    .await;
    let error = prepared.unwrap_err();
    let Error::Corrupt { path: named, .. } = &error else {
        panic!("{error}");
    };
    assert_eq!(named.split(", ").count(), 2, "{error}");
    assert!(named.contains(&a) && named.contains(&b), "{error}");
}

/// Merges the files of `p` in `a`, and checks which files are read for it.
#[tokio::test]
async fn others_are_read_only_when_they_can_share_a_part_with_a_file_without_a_digest() {
    let (a, b) = (Some("a"), Some("b"));
    let split: &[Rows<'_>] = &[("p", a, (0, 9)), ("p", b, (10, 19))];
    // By its statistics, the file in `a` can have rows of `p` too.
    let between: &[Rows<'_>] = &[("o", a, (0, 9)), ("p", b, (0, 9)), ("q", a, (0, 9))];
    let whole_parts: [&[Rows<'_>]; 2] = [&[("p", a, (0, 9))], &[("p", b, (10, 19))]];
    let cases: [(&[&[Rows<'_>]], bool, bool); 4] = [
        (&[split], false, false),
        (&[split], true, true),
        (&whole_parts, true, false),
        (&[between], true, true),
    ];
    for (first, is_old, reads_other) in cases {
        let world = World::new();
        let mut publisher = world.publisher(&definition("A")).await;
        for rows in first {
            add(&world, &mut publisher, rows).await;
        }
        add(&world, &mut publisher, &[("p", a, (20, 29))]).await;
        let paths_in = |place: Option<&str>| {
            let files = publisher.snapshot().files().iter().map(|(file, _)| file);
            let inside = files.filter(|file| file.physical.as_deref() == place);
            inside.map(|file| file.path.clone()).collect::<Vec<_>>()
        };
        let (merged, other) = (paths_in(a), paths_in(b));
        assert_eq!((merged.len(), other.len()), (2, 1));
        let publisher = forget_digests(&world, |path| {
            is_old && merged.iter().any(|one| one == path)
        })
        .await;
        // The copies of the files are gone, so every read is a request.
        let _ = fs::remove_dir_all(world.directory.path().join("cache"));
        world.take_requests();
        let id = attempt(&publisher, 1000);
        let plan = plan(&publisher);
        let prepared = publisher.snapshot().prepare_optimize(&plan, id).await;
        let _ = prepared.unwrap();
        let requests = world.take_requests();
        let count = |path: &String| {
            let reads = requests.iter().filter(|one| one.starts_with("GET "));
            reads.filter(|one| one.ends_with(path.as_str())).count()
        };
        assert_eq!(merged.iter().map(count).collect::<Vec<_>>(), [1, 1]);
        assert_eq!(count(&other[0]), usize::from(reads_other), "{first:?}");
    }
}

/// An earlier version merged the rows and the service records.
#[tokio::test]
async fn merged_files_are_proven_by_merged_service_records() {
    let world = World::new();
    let mut publisher = world.publisher(&definition("A")).await;
    for start in [0, 10] {
        add(&world, &mut publisher, &[("p", None, (start, start + 9))]).await;
    }
    assert_merged(&mut publisher, 1).await;
    add(&world, &mut publisher, &[("p", None, (20, 29))]).await;
    add(&world, &mut publisher, &[("p", None, (30, 39))]).await;
    let mut publisher = forget_digests(&world, |_| true).await;
    let files = paths(&publisher);
    assert_eq!(files.len(), 3);
    assert_refused(&world, &mut publisher, &files[0], &[&files[0]], other_value).await;

    assert_merged(&mut publisher, 1).await;
    let all = read(&world.storage, &definition("A"), "p", (0, 39), None).await;
    assert_eq!(all, keyed(0..=39));
}
