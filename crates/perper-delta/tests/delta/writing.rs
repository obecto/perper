//! When a writer submits, and what (spec §2.6, §5.1, §7.4).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use arrow::array::{BinaryArray, Int64Array, RecordBatch};
use arrow::datatypes::{DataType, Field, Schema};
use parquet::file::reader::{FileReader as _, SerializedFileReader};
use perper_core::interval::Bound;
use perper_delta::clock::Deadline;
use perper_delta::schema::DatasetSchema;
use perper_delta::service::Attempt;
use perper_delta::writer::{HistoryWriter, Measures, Reason, Submission, WriterOptions};
use perper_delta::{Error, storage::Storage};
use tokio::sync::Notify;

use crate::common::*;

const FIRST: Attempt = Attempt {
    generation: 1,
    attempt: 1,
    writer: None,
};

/// Rows that do not compress: `ts` and `bytes` random bytes each.
pub struct Noise(pub u64);

impl Noise {
    pub fn schema() -> DatasetSchema {
        let fields = vec![
            Field::new("ts", DataType::Int64, false),
            Field::new("raw", DataType::Binary, false),
        ];
        DatasetSchema::new::<i64>(std::sync::Arc::new(Schema::new(fields)), "ts").unwrap()
    }

    pub fn rows(&mut self, keys: std::ops::Range<i64>, bytes: usize) -> RecordBatch {
        let values: Vec<Vec<u8>> = keys
            .clone()
            .map(|_| {
                std::iter::repeat_with(|| {
                    // xorshift64
                    self.0 ^= self.0 << 13;
                    self.0 ^= self.0 >> 7;
                    self.0 ^= self.0 << 17;
                    self.0.to_le_bytes()
                })
                .flatten()
                .take(bytes)
                .collect()
            })
            .collect();
        RecordBatch::try_new(
            std::sync::Arc::clone(Self::schema().arrow()),
            vec![
                std::sync::Arc::new(Int64Array::from_iter_values(keys)),
                std::sync::Arc::new(BinaryArray::from_iter_values(&values)),
            ],
        )
        .unwrap()
    }
}

fn noise_writer(storage: &Storage, options: WriterOptions) -> HistoryWriter<i64> {
    let stream = definition("A").stream();
    HistoryWriter::new(storage, stream, Noise::schema(), FIRST, options)
}

#[tokio::test]
async fn time_runs_from_the_first_waiting_row() {
    let world = World::new();
    let definition = definition("A");
    let mut writer = writer(&world.storage, &definition, FIRST, options(16 * MIB, 60.0));
    writer.assign(assignment("p", 0, None)).unwrap();
    assert_eq!(writer.next_deadline(), None);

    writer.push(&partition("p"), None, &keyed(1..=1)).unwrap();
    world.advance_secs(40);
    writer.push(&partition("p"), None, &keyed(2..=2)).unwrap();
    writer.prove(&partition("p"), through(2)).unwrap();
    world.advance_secs(19);
    assert_eq!(writer.poll().await.unwrap(), None);
    world.advance_secs(1);
    assert_eq!(writer.time_to_deadline().unwrap().as_nanos(), 0);
    let submission = writer.poll().await.unwrap().unwrap();
    assert_eq!(submission.reasons, BTreeSet::from([Reason::Time]));
    assert_eq!(submission.parts[0].interval, interval(0, 2));
    assert_eq!(submission.parts[0].rows, 2);

    // An idle writer has no timer and submits nothing.
    assert_eq!(writer.next_deadline(), None);
    world.advance_secs(600);
    assert_eq!(writer.poll().await.unwrap(), None);
    writer.prove(&partition("p"), through(2)).unwrap();
    assert_eq!(writer.next_deadline(), None);
    let finished = writer.stop().await.unwrap();
    assert!(finished.submissions.is_empty());
}

#[tokio::test]
async fn one_row_and_silence_is_submitted_without_another_event() {
    let world = World::new();
    let definition = definition("A");
    let mut writer = writer(&world.storage, &definition, FIRST, options(16 * MIB, 0.5));
    writer.assign(assignment("p", 0, None)).unwrap();
    writer.push(&partition("p"), None, &keyed(5..=5)).unwrap();
    writer.prove(&partition("p"), through(5)).unwrap();
    assert_eq!(writer.time_to_deadline().unwrap().as_millis(), 500);
    world.clock.advance_millis(500);
    assert!(writer.poll().await.unwrap().is_some());
}

#[tokio::test]
async fn an_open_key_group_waits_for_its_proof_and_not_for_another_interval() {
    let world = World::new();
    let definition = definition("A");
    let mut writer = writer(&world.storage, &definition, FIRST, options(16 * MIB, 60.0));
    writer.assign(assignment("p", 0, None)).unwrap();
    writer
        .push(&partition("p"), None, &rows([(1, 1.0), (2, 2.0), (2, 2.5)]))
        .unwrap();
    world.advance_secs(300);
    assert_eq!(writer.poll().await.unwrap(), None, "nothing is proven");

    // The first bound closes key 1 only. It is submitted at once.
    writer.prove(&partition("p"), through(1)).unwrap();
    let submission = writer.poll().await.unwrap().unwrap();
    assert_eq!(submission.reasons, BTreeSet::from([Reason::Time]));
    assert_eq!(
        (
            submission.parts[0].interval.clone(),
            submission.parts[0].rows
        ),
        (interval(0, 1), 1)
    );
    assert_eq!(writer.poll().await.unwrap(), None);

    // The rest kept its age, so its own proof is again enough.
    writer
        .push(&partition("p"), None, &rows([(2, 2.75), (3, 3.0)]))
        .unwrap();
    writer.prove(&partition("p"), through(2)).unwrap();
    let submission = writer.poll().await.unwrap().unwrap();
    assert_eq!(
        (
            submission.parts[0].interval.clone(),
            submission.parts[0].rows
        ),
        (interval(2, 2), 3)
    );

    let finished = writer.stop().await.unwrap();
    assert!(finished.submissions.is_empty());
    assert_eq!(finished.unproven_rows, 1);
}

#[tokio::test]
async fn zero_interval_submits_at_every_bound_and_empty_ranges_have_no_files() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let version = publisher.snapshot().version();
    let id = attempt(&publisher, 1);
    let mut writer = writer(&world.storage, &definition, id, options(16 * MIB, 0.0));
    writer.assign(assignment("p", 0, None)).unwrap();
    writer.push(&partition("p"), None, &keyed(3..=3)).unwrap();
    assert_eq!(writer.poll().await.unwrap(), None);

    // Neighbouring empty stretches become one part.
    writer.prove(&partition("p"), through(1)).unwrap();
    writer.prove(&partition("p"), through(2)).unwrap();
    let empty = writer.poll().await.unwrap().unwrap();
    assert!(empty.files.is_empty());
    assert_eq!((empty.parts.len(), empty.parts[0].rows), (1, 0));
    assert_eq!(empty.parts[0].interval, interval(0, 2));
    publish_one(&mut publisher, empty).await;
    assert_eq!(publisher.snapshot().version(), version + 1);
    assert!(publisher.snapshot().files().is_empty());
    assert_eq!(
        publisher.snapshot().coverage(&partition("p")).intervals(),
        [interval(0, 2)]
    );

    assert_eq!(writer.poll().await.unwrap(), None);
    let report = publisher.publish(Vec::new()).await.unwrap();
    assert_eq!(report.version, version + 1, "no empty transaction");
}

#[tokio::test]
async fn size_is_judged_per_file_and_size_with_time_is_one_submission() {
    let world = World::new();
    let mut noise = Noise(42);
    let mut writer = noise_writer(&world.storage, options(MIB, 60.0));
    writer.assign(assignment("p", 0, None)).unwrap();
    // Two files of 600 KiB in different directories do not add up.
    writer
        .push(
            &partition("p"),
            Some(&physical("a")),
            &noise.rows(0..600, 1024),
        )
        .unwrap();
    writer
        .push(
            &partition("p"),
            Some(&physical("b")),
            &noise.rows(600..1200, 1024),
        )
        .unwrap();
    writer.prove(&partition("p"), through(1199)).unwrap();
    assert_eq!(writer.poll().await.unwrap(), None);

    // One of them reaches the target exactly when the time is up.
    writer
        .push(
            &partition("p"),
            Some(&physical("b")),
            &noise.rows(1200..1800, 1024),
        )
        .unwrap();
    world.advance_secs(60);
    writer.prove(&partition("p"), through(1799)).unwrap();
    let submission = writer.poll().await.unwrap().unwrap();
    assert_eq!(
        submission.reasons,
        BTreeSet::from([Reason::Size, Reason::Time])
    );
    assert_eq!(submission.parts.len(), 1);
    assert_eq!(
        submission.files.iter().map(|file| file.rows).sum::<u64>(),
        1800
    );
    let largest = submission
        .files
        .iter()
        .map(|file| file.size_bytes)
        .max()
        .unwrap();
    assert!((MIB..MIB + MIB / 4).contains(&largest), "{largest}");
    assert_eq!(writer.poll().await.unwrap(), None, "submitted once");
}

#[tokio::test]
async fn the_estimate_is_the_encoded_size_and_not_the_memory() {
    let world = World::new();
    let definition = definition("A");
    let mut writer = writer(&world.storage, &definition, FIRST, options(MIB, 60.0));
    writer.assign(assignment("p", 0, None)).unwrap();
    // 4.8 MB in memory, a few KiB when encoded, in many small batches.
    for start in 0..300 {
        let batch = rows((start * 1000..(start + 1) * 1000).map(|_| (start, 1.0)));
        writer.push(&partition("p"), None, &batch).unwrap();
        writer.prove(&partition("p"), through(start)).unwrap();
    }
    assert_eq!(writer.poll().await.unwrap(), None);
    let finished = writer.stop().await.unwrap();
    let submission = &finished.submissions[0];
    assert_eq!(submission.reasons, BTreeSet::from([Reason::End]));
    assert_eq!(
        (submission.files.len(), submission.files[0].rows),
        (1, 300_000)
    );
    assert!(submission.files[0].size_bytes < MIB / 2);
}

#[tokio::test]
async fn an_oversized_row_stays_whole() {
    let world = World::new();
    let mut writer = noise_writer(&world.storage, options(MIB, 60.0));
    writer.assign(assignment("p", 0, Some(9))).unwrap();
    writer
        .push(
            &partition("p"),
            None,
            &Noise(1).rows(3..4, 3 * MIB as usize),
        )
        .unwrap();
    writer.prove(&partition("p"), through(3)).unwrap();
    let submission = writer.poll().await.unwrap().unwrap();
    assert_eq!((submission.files.len(), submission.files[0].rows), (1, 1));
    assert!(submission.files[0].size_bytes >= 3 * MIB);
}

#[tokio::test]
async fn a_large_group_takes_several_files_and_one_submission() {
    let world = World::new();
    let mut noise = Noise(9);
    let mut writer = noise_writer(&world.storage, options(MIB, 60.0));
    writer.assign(assignment("p", 0, None)).unwrap();
    for _ in 0..4 {
        let batch = noise.rows(0..700, 1024);
        let one_key = std::sync::Arc::new(Int64Array::from(vec![5; batch.num_rows()]));
        let batch =
            RecordBatch::try_new(batch.schema(), vec![one_key, batch.column(1).clone()]).unwrap();
        writer.push(&partition("p"), None, &batch).unwrap();
        assert_eq!(writer.poll().await.unwrap(), None, "the key is open");
    }
    writer.prove(&partition("p"), through(5)).unwrap();
    let submission = writer.poll().await.unwrap().unwrap();
    assert_eq!(submission.parts.len(), 1);
    assert_eq!(submission.parts[0].rows, 2800);
    assert!(submission.files.len() >= 2, "{}", submission.files.len());
}

#[tokio::test]
async fn memory_pressure_changes_neither_rows_nor_coverage_nor_the_timer() {
    let world = World::new();
    let definition = definition("A");
    let mut submissions = Vec::new();
    for memory_budget_bytes in [usize::MAX, 20_000] {
        let options = WriterOptions {
            memory_budget_bytes,
            ..options(16 * MIB, 60.0)
        };
        let mut writer = writer(&world.storage, &definition, FIRST, options);
        writer.assign(assignment("p", 0, None)).unwrap();
        for batch in 0..20 {
            writer
                .push(
                    &partition("p"),
                    None,
                    &keyed(batch * 1000..=batch * 1000 + 999),
                )
                .unwrap();
            assert!(writer.memory_bytes() <= memory_budget_bytes);
            // Proofs end inside earlier batches, so spooled rows are divided.
            if batch > 2 {
                writer
                    .prove(&partition("p"), through(batch * 1000 - 1500))
                    .unwrap();
                assert!(writer.memory_bytes() <= memory_budget_bytes);
            }
            world.advance_secs(2);
            assert_eq!(writer.poll().await.unwrap(), None);
        }
        assert_eq!(writer.time_to_deadline().unwrap().as_secs(), 20);
        world.advance_secs(20);
        let first = writer.poll().await.unwrap().unwrap();
        assert_eq!(first.parts[0].interval, interval(0, 17_500));
        writer.prove(&partition("p"), through(19_999)).unwrap();
        let rest = writer.stop().await.unwrap();
        submissions.push((first, rest.submissions));
    }
    let content = |index: usize| {
        let (first, rest) = &submissions[index];
        [&first.parts[0], &rest[0].parts[0]].map(|part| (part.rows, part.checksum))
    };
    assert_eq!(content(0), content(1));
    assert_eq!(content(0).map(|(rows, _)| rows), [17_501, 2_499]);
}

#[tokio::test]
async fn the_memory_budget_holds_while_many_files_are_encoded() {
    const BUDGET: usize = 1024 * 1024;
    const ROW: usize = 4096;
    let world = World::new();
    let mut noise = Noise(11);
    let options = WriterOptions {
        memory_budget_bytes: BUDGET,
        ..options(16 * MIB, 60.0)
    };
    let mut writer = noise_writer(&world.storage, options);
    writer.assign(assignment("p", 0, None)).unwrap();
    // 8 MiB for 64 files, all proven at once.
    for file in 0..64 {
        let batch = noise.rows(file * 32..(file + 1) * 32, ROW);
        let physical = physical(&file.to_string());
        writer
            .push(&partition("p"), Some(&physical), &batch)
            .unwrap();
    }
    writer.prove(&partition("p"), through(64 * 32 - 1)).unwrap();
    // The budget is checked after every slice of an eighth of it.
    let peak = writer.peak_memory_bytes() as usize;
    assert!(peak > BUDGET / 2, "{peak}");
    assert!(peak <= BUDGET + BUDGET / 4, "{peak}");

    let finished = writer.finish().await.unwrap();
    let submission = &finished.submissions[0];
    assert_eq!(submission.files.len(), 64);
    let rows: u64 = submission.files.iter().map(|file| file.rows).sum();
    assert_eq!((rows, submission.parts[0].rows), (2048, 2048));
}

#[tokio::test]
async fn one_large_batch_is_encoded_within_the_memory_budget() {
    const BUDGET: i64 = 1024 * 1024;
    let world = World::new();
    let options = WriterOptions {
        memory_budget_bytes: BUDGET as usize,
        ..options(16 * MIB, 60.0)
    };
    let mut writer = noise_writer(&world.storage, options);
    writer.assign(assignment("p", 0, Some(1535))).unwrap();
    // 6 MiB. Encoded rows leave the memory as a row group.
    let batch = Noise(13).rows(0..1536, 4096);
    writer.push(&partition("p"), None, &batch).unwrap();
    let submission = writer.finish().await.unwrap().submissions.remove(0);
    assert_eq!(
        (submission.files.len(), submission.files[0].rows),
        (1, 1536)
    );

    let table = world.storage.layout().table(&submission.stream);
    let file = std::fs::File::open(format!("/{table}/{}", submission.files[0].path)).unwrap();
    let file = SerializedFileReader::new(file).unwrap();
    let groups = file.metadata().row_groups().iter();
    let sizes: Vec<i64> = groups.map(|group| group.compressed_size()).collect();
    assert!(
        sizes.iter().all(|size| *size <= BUDGET + BUDGET / 4),
        "{sizes:?}"
    );
}

#[tokio::test]
async fn a_failed_upload_is_continued_and_nothing_is_lost() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let id = attempt(&publisher, 1);
    let mut writer = writer(&world.storage, &definition, id, WriterOptions::default());
    writer.assign(assignment("p", 0, Some(9))).unwrap();
    for (name, keys) in [("a", 0..=4), ("b", 5..=9)] {
        writer
            .push(&partition("p"), Some(&physical(name)), &keyed(keys))
            .unwrap();
    }
    world.fault("part-", Fault::Refuse);
    assert!(writer.finish().await.is_err());
    let mut finished = writer.finish().await.unwrap();
    let submission = finished.submissions.remove(0);
    assert!(finished.submissions.is_empty());
    assert_eq!(submission.files.len(), 2);
    publish_one(&mut publisher, submission).await;
    let all = read(&world.storage, &definition, "p", (0, 9), None).await;
    assert_eq!(all, keyed(0..=9));
}

#[tokio::test]
async fn an_upload_ends_at_its_deadline_and_can_be_continued() {
    let world = World::new();
    let definition = definition("A");
    let mut publisher = world.publisher(&definition).await;
    let id = attempt(&publisher, 1);
    let mut writer = writer(&world.storage, &definition, id, WriterOptions::default());
    writer.assign(assignment("p", 0, Some(9))).unwrap();
    writer.push(&partition("p"), None, &keyed(0..=9)).unwrap();
    writer.prove(&partition("p"), through(9)).unwrap();
    let go_on = Arc::new(Notify::new());
    let pause = Fault::Pause {
        reached: Arc::default(),
        go_on: Arc::clone(&go_on),
    };
    world.fault("part-", pause);
    let limit = Duration::from_secs(1);
    let deadline = Deadline::at(SystemTime::now() + limit);
    let uploading = deadline.bound(writer.flush());
    let result = tokio::time::timeout(2 * limit, uploading).await;
    let result = result.expect("it ends at the deadline");
    assert!(matches!(result, Err(Error::DeadlinePassed)));
    // The store would go on now, but nobody asks for it any more.
    assert_eq!(Arc::strong_count(&go_on), 1);
    let is_file = |path: &String| path.contains("part-");
    assert_eq!(world.objects().await.iter().find(|p| is_file(p)), None);

    let submission = writer.flush().await.unwrap().unwrap();
    assert_eq!(submission.files.len(), 1);
    publish_one(&mut publisher, submission).await;
    let all = read(&world.storage, &definition, "p", (0, 9), None).await;
    assert_eq!(all, keyed(0..=9));
}

#[tokio::test]
async fn batches_do_not_change_values_order_or_checksum() {
    let world = World::new();
    let definition = definition("A");
    let all = rows((0..500).map(|row| (row / 7, row as f64)));
    let mut parts = Vec::new();
    for size in [1, 13, 500] {
        let mut writer = writer(&world.storage, &definition, FIRST, WriterOptions::default());
        writer.assign(assignment("p", 0, Some(100))).unwrap();
        for start in (0..500).step_by(size) {
            let batch = all.slice(start, size.min(500 - start));
            writer.push(&partition("p"), None, &batch).unwrap();
            // Everything below the last key seen is complete.
            let last = keys_of(&batch).pop().unwrap();
            if last > 0 && size > 1 {
                writer.prove(&partition("p"), through(last - 1)).unwrap();
            }
        }
        parts.push(writer.finish().await.unwrap().submissions.remove(0).parts);
    }
    assert_eq!(parts[0], parts[1]);
    assert_eq!(parts[0], parts[2]);
}

#[tokio::test]
async fn contract_violations_are_reported_and_leave_the_writer_usable() {
    let world = World::new();
    let definition = definition("A");
    let mut writer = writer(&world.storage, &definition, FIRST, WriterOptions::default());
    let p = partition("p");
    writer.assign(assignment("p", 10, Some(20))).unwrap();
    assert!(writer.assign(assignment("p", 0, None)).is_err());
    assert!(writer.assign(assignment("q", 5, Some(4))).is_err());
    assert!(writer.push(&partition("q"), None, &keyed(1..=1)).is_err());
    let push = |writer: &mut HistoryWriter<i64>, keys: &[i64]| {
        writer.push(&p, None, &rows(keys.iter().map(|key| (*key, 0.0))))
    };
    for outside in [[9, 12], [19, 21], [13, 12]] {
        let error = push(&mut writer, &outside).unwrap_err();
        assert!(matches!(error, Error::InvalidInput(_)), "{error}");
    }
    push(&mut writer, &[12, 13]).unwrap();
    assert!(push(&mut writer, &[12]).is_err(), "keys never decrease");
    writer.prove(&p, through(13)).unwrap();
    assert!(push(&mut writer, &[13]).is_err(), "the key is closed");
    assert!(writer.prove(&p, through(21)).is_err());
    assert!(
        writer.push(&p, None, &Noise(1).rows(14..15, 1)).is_err(),
        "other columns"
    );
    let finished = writer.finish().await.unwrap();
    assert_eq!(finished.submissions[0].parts[0].rows, 2);
    assert_eq!(finished.submissions[0].parts[0].interval, interval(10, 20));
}

#[tokio::test]
async fn an_excluded_bound_keeps_the_open_key_out() {
    let world = World::new();
    let definition = definition("A");
    let mut writer = writer(&world.storage, &definition, FIRST, options(MIB, 0.0));
    writer.assign(assignment("p", 0, None)).unwrap();
    writer.push(&partition("p"), None, &keyed(6..=7)).unwrap();
    let proof = perper_delta::writer::Proof::through(Bound::Excluded(7));
    writer.prove(&partition("p"), proof).unwrap();
    let submission = writer.poll().await.unwrap().unwrap();
    assert_eq!(submission.parts[0].interval, interval(0, 6));
    assert_eq!(submission.parts[0].rows, 1);
}

#[tokio::test]
async fn a_submission_tells_what_it_took() {
    let world = World::new();
    let mut writer = noise_writer(&world.storage, options(MIB, 60.0));
    let meter = writer.meter();
    writer.assign(assignment("p", 0, None)).unwrap();
    writer
        .push(&partition("p"), None, &Noise(3).rows(0..768, 4096))
        .unwrap();
    let unproven = meter.stats();
    assert_eq!(unproven.input_rows, 768);
    assert!(unproven.input_bytes > 768 * 4096, "{unproven:?}");
    assert!(unproven.memory_bytes > 768 * 4096, "{unproven:?}");
    assert_eq!(unproven.waiting_uploads, 0);

    world.advance_secs(7);
    writer.prove(&partition("p"), through(767)).unwrap();
    let full = meter.stats();
    assert!(full.waiting_uploads >= 2, "{full:?}");
    assert!(full.waiting_upload_bytes >= 2 * MIB, "{full:?}");
    world.advance_secs(5);
    world.fault("part-", Fault::Refuse);
    writer.poll().await.unwrap_err();
    // The upload failed, so all files of the submission still wait.
    assert!(meter.stats().waiting_uploads >= full.waiting_uploads);

    let submission = writer.poll().await.unwrap().unwrap();
    let measures = &submission.measures;
    assert_eq!(measures.proof_wait_nanos, 7_000_000_000);
    assert_eq!(measures.limit_wait_nanos, 5_000_000_000);
    assert_eq!(measures.target_bytes, MIB);
    assert_eq!(measures.estimated_bytes.len(), submission.files.len());
    for (file, estimate) in submission.files.iter().zip(&measures.estimated_bytes) {
        // Noise does not compress, so the estimate is close.
        assert!(
            file.size_bytes.abs_diff(*estimate) < MIB / 4,
            "{file:?} {estimate}"
        );
    }
    let after = meter.stats();
    assert_eq!((after.waiting_uploads, after.waiting_upload_bytes), (0, 0));
    assert_eq!(after.memory_bytes, 0);
    assert!(after.peak_memory_bytes >= unproven.memory_bytes);

    // They travel with the submission, and one without them can be read too.
    let mut json = serde_json::to_value(&submission).unwrap();
    let back: Submission<i64> = serde_json::from_value(json.clone()).unwrap();
    assert_eq!(back, submission);
    json.as_object_mut().unwrap().remove("measures");
    let old: Submission<i64> = serde_json::from_value(json).unwrap();
    assert_eq!(old.measures, Measures::default());
}
