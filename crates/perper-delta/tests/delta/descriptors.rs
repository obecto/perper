//! Descriptor counts and automatic cleanup in an isolated process.

use std::{env, fs, process::Command};

use perper_delta::reader::ScanRequest;
use perper_delta::service::Attempt;
use perper_delta::storage::Storage;
use perper_delta::table::Requirement;
use perper_delta::writer::WriterOptions;

use crate::common::*;

// Other integration tests also open files and spill into the temp directory.
fn isolated() -> bool {
    if env::var_os("PERPER_FD_TEST").is_some() {
        return true;
    }
    let dir = tempfile::tempdir().unwrap();
    let result = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            std::thread::current().name().unwrap(),
            "--nocapture",
        ])
        .env("TMPDIR", dir.path())
        .env("PERPER_FD_TEST", "1")
        .status()
        .unwrap();
    assert!(result.success());
    false
}

fn descriptors() -> usize {
    fs::read_dir("/proc/self/fd").unwrap().count()
}

fn spills() -> usize {
    fs::read_dir(env::temp_dir())
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("perper-")
        })
        .count()
}

fn local_store() -> (tempfile::TempDir, Storage) {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("store")).unwrap();
    let storage = Storage::open(&config(dir.path(), "team", "cache")).unwrap();
    (dir, storage)
}

#[tokio::test]
async fn spilled_chunks_close_their_files_and_drop_removes_them() {
    if !isolated() {
        return;
    }
    let (_dir, storage) = local_store();
    let mut writer = writer(
        &storage,
        &definition("spool"),
        Attempt {
            generation: 1,
            attempt: 1,
            writer: None,
        },
        WriterOptions {
            memory_budget_bytes: 1,
            ..Default::default()
        },
    );
    writer.assign(assignment("p", 1, None)).unwrap();
    let before = descriptors();
    let batch = keyed(1..=1);
    for _ in 0..1101 {
        writer.push(&partition("p"), None, &batch).unwrap();
    }
    assert_eq!(spills(), 1101);
    assert!(descriptors() <= before + 1);
    drop(writer);
    assert_eq!(spills(), 0);
}

#[tokio::test]
async fn overlapping_files_merge_in_position_order_with_bounded_descriptors() {
    if !isolated() {
        return;
    }
    check_overlap(161, 1).await;
}

#[tokio::test]
async fn staggered_files_stay_lazy_until_their_first_key() {
    if !isolated() {
        return;
    }
    check_overlap(33, 12).await;
}

async fn check_overlap(count: i64, files: i64) {
    let (dir, storage) = local_store();
    let definition = definition("fan-in");
    let mut publisher = acquire(&storage, &definition).await;
    let mut expected = Vec::new();
    let mut submissions = Vec::new();
    let mut partitions = Vec::new();
    // Offset boundaries by partition so the overlap chain spans the full
    // history, but only one file per partition covers any given key.
    let last = count * (files - 1) + 3;
    for index in (0..count).rev() {
        let name = format!("p{index}");
        let mut start = 1;
        for part in 0..files {
            let end = if part == files - 1 {
                last
            } else {
                part * count + index + 2
            };
            let batch = rows([(start, 1.0), (start, 2.0), (end, 3.0)]);
            submissions.push(
                submit(
                    &storage,
                    &definition,
                    attempt(&publisher, submissions.len() as u64),
                    &name,
                    (start, end),
                    &batch,
                )
                .await,
            );
            for (key, seq) in [(start, 0), (start, 1), (end, 0)] {
                expected.push((key, name.clone(), seq));
            }
            start = end + 1;
        }
        partitions.push(name);
    }
    expected.sort();
    for outcomes in publisher.publish(submissions).await.unwrap().submissions {
        outcomes.unwrap();
    }
    let snapshot = publisher.snapshot();
    assert_eq!(snapshot.files().len(), (count * files) as usize);
    storage.cache().evict_to(0).unwrap();
    let downloaded = || {
        fs::read_dir(dir.path().join("cache/.perper-copies"))
            .unwrap()
            .count()
    };
    let mut request = ScanRequest::new(range(1, last), Requirement::partitions(partitions));
    request.batch_rows = 8;
    let mut scan = snapshot.scan(request).unwrap();
    let mut found = Vec::new();
    let before = descriptors();
    let mut peak = before;
    loop {
        let mut next = std::pin::pin!(scan.next_batch());
        let batch = loop {
            peak = peak.max(descriptors());
            tokio::select! {
                result = &mut next => break result.unwrap(),
                _ = tokio::time::sleep(std::time::Duration::from_millis(1)) => {}
            }
        };
        let Some(batch) = batch else { break };
        if found.is_empty() {
            assert_eq!(batch.rows.num_rows(), 8);
            assert_eq!(downloaded(), count as usize);
            eprintln!(
                "first batch opened {} of {} files",
                downloaded(),
                snapshot.files().len()
            );
        }
        for ((key, name), seq) in keys_of(&batch.rows)
            .into_iter()
            .zip(batch.partitions)
            .zip(batch.positions)
        {
            found.push((key, name.0, seq));
        }
    }
    eprintln!("scan descriptors: baseline {before}, peak {peak}");
    assert!(peak <= before + 32 + 4);
    assert_eq!(downloaded(), snapshot.files().len());
    assert_eq!(found, expected);
    assert_eq!(spills(), 0);
}
