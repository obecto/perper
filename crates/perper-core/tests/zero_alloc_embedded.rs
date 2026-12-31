//! Proof that the embedded step path neither allocates nor frees memory.
//!
//! A counting global allocator records every allocation, reallocation and
//! release made by the measuring thread. The assertions demand literally
//! zero of each while steps run, asynchronous versions are taken in, used
//! and handed back, and records are handed to the archive ring.
//!
//! Run with `--nocapture` to see the measured counts.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use perper_core::embedded::{
    AsyncInput, AsyncReaderSnapshot, AsyncVersionSlot, BoundedArchiveRing, CapacityRule,
    EmbeddedPlan, FixedBuf, PreparedVersion, PublishRejection, StepError,
};
use perper_core::identity::{Digest, LogicalStreamId};
use perper_core::operator::{
    Emitted, Event, EventOperator, InputPort, Interruption, OperatorDescriptor, OperatorError,
    RestoreError, Step, StepOrdering, Validity,
};
use perper_core::rolling_sum::RollingSum3;

#[path = "support/counting.rs"]
mod counting;
use counting::{heap_use, measure, reset_heap_use, HeapUse};

fn stream(tag: u8) -> LogicalStreamId {
    LogicalStreamId(Digest::from_bytes([tag; 32]))
}

#[test]
fn the_counting_allocator_sees_allocations_and_frees() {
    let (capacity, used) = measure(|| {
        let buffer: Vec<u64> = Vec::with_capacity(32);
        std::hint::black_box(&buffer).capacity()
    });
    assert_eq!(capacity, 32);
    assert_eq!(
        used,
        HeapUse {
            allocations: 1,
            deallocations: 1
        }
    );

    let (boxed, used) = measure(|| std::hint::black_box(Box::new(7u64)));
    assert_eq!(
        used,
        HeapUse {
            allocations: 1,
            deallocations: 0
        }
    );
    let ((), used) = measure(|| drop(boxed));
    assert_eq!(
        used,
        HeapUse {
            allocations: 0,
            deallocations: 1
        }
    );

    // Work outside a measured section is not counted.
    reset_heap_use();
    drop(std::hint::black_box(vec![1u8; 64]));
    assert_eq!(heap_use(), HeapUse::default());
}

#[test]
fn rolling_sum3_steps_allocate_and_free_nothing() {
    const STEPS: i64 = 100_000;
    let mut plan = EmbeddedPlan::single(
        RollingSum3::new("zero_alloc", stream(1)).unwrap(),
        CapacityRule::Halt,
    );
    let mut out: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1);

    let ((valid, checksum), used) = measure(|| {
        let mut valid = 0u64;
        let mut checksum = 0i64;
        for key in 0..STEPS {
            out.clear();
            if key % 64 == 0 {
                plan.step_time(key, &mut out).unwrap();
            }
            plan.step_event(&Event::new(InputPort(0), key, 0, key % 7), &mut out)
                .unwrap();
            if let Some(sum) = out.as_slice()[0].value.valid() {
                valid += 1;
                checksum += sum;
            }
        }
        (valid, checksum)
    });

    let expected: i64 = (2..STEPS)
        .map(|key| (key - 2) % 7 + (key - 1) % 7 + key % 7)
        .sum();
    assert_eq!(valid, STEPS as u64 - 2);
    assert_eq!(checksum, expected);
    assert_eq!(plan.stats().events, STEPS as u64);
    println!(
        "zero-alloc rolling_sum3: steps={} timers={} allocations={} deallocations={}",
        plan.stats().events,
        plan.stats().timers,
        used.allocations,
        used.deallocations
    );
    assert_eq!(used.allocations, 0, "a step allocated memory");
    assert_eq!(used.deallocations, 0, "a step freed memory");
}

#[test]
fn capacity_overrun_and_rejected_steps_allocate_and_free_nothing() {
    let mut plan = EmbeddedPlan::single(
        RollingSum3::new("zero_alloc", stream(1)).unwrap(),
        CapacityRule::ResetAffected,
    );
    let mut replica = plan.clone();
    let mut out: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1);

    let (outcomes, used) = measure(|| {
        let first = plan.step_event(&Event::new(InputPort(0), 5, 0, 1), &mut out);
        let before = plan.cursor();
        // The output buffer is still full: the overrun interrupts the operator.
        let overrun = plan.step_event(&Event::new(InputPort(0), 6, 0, 2), &mut out);
        // Recording that reset and replaying it stay off the heap too.
        let reset = plan.record(Step::Event(Event::new(InputPort(0), 6, 0, 2)));
        replica.restore_position(before);
        assert_eq!(replica.replay_step(&reset, &mut out), Ok(()));
        assert_eq!(replica.cursor(), plan.cursor());
        let late = plan.step_event(&Event::new(InputPort(0), 4, 0, 3), &mut out);
        let unrouted = plan.step_event(&Event::new(InputPort(9), 7, 0, 4), &mut out);
        let overflow = {
            out.clear();
            plan.step_event(&Event::new(InputPort(0), 7, 0, i64::MAX), &mut out)
                .unwrap();
            out.clear();
            plan.step_event(&Event::new(InputPort(0), 8, 0, i64::MAX), &mut out)
                .unwrap();
            out.clear();
            plan.step_event(&Event::new(InputPort(0), 9, 0, i64::MAX), &mut out)
        };
        [first, overrun, late, unrouted, overflow]
    });

    assert_eq!(
        outcomes,
        [
            Ok(()),
            Err(StepError::CapacityExceeded),
            Err(StepError::OutOfOrder),
            Err(StepError::UnroutedInput(InputPort(9))),
            Err(StepError::Operator(OperatorError::ArithmeticOverflow)),
        ]
    );
    println!(
        "zero-alloc rejected steps: allocations={} deallocations={}",
        used.allocations, used.deallocations
    );
    assert_eq!(used, HeapUse::default());
}

#[test]
fn recorded_order_steps_a_replayed_tape_and_a_retried_step_allocate_and_free_nothing() {
    const KEYS: i64 = 20_000;
    const RETRY_EVERY: i64 = 1_000;
    let new_plan = || {
        EmbeddedPlan::single(
            RollingSum3::new("zero_alloc", stream(1)).unwrap(),
            CapacityRule::Halt,
        )
    };
    // The live plan takes records as they arrive; the other replays its tape.
    let mut live = new_plan().with_step_ordering(StepOrdering::Recorded);
    let mut replayed = new_plan();
    let mut out: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1);
    let mut replay_out: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1);

    let ((live_sum, replayed_sum, retries), used) = measure(|| {
        let (mut live_sum, mut replayed_sum, mut retries) = (0i64, 0i64, 0u64);
        for key in 0..KEYS {
            // Two records share the key and arrive against the stored order.
            for seq in [1u64, 0] {
                let event = Event::new(InputPort(0), key, seq, key % 7 + seq as i64);
                if key % RETRY_EVERY == 0 && seq == 0 {
                    // The buffer is still full: the step overruns and halts
                    // without being applied, and is given again.
                    assert_eq!(
                        live.step_event(&event, &mut out),
                        Err(StepError::CapacityExceeded)
                    );
                    live.resume();
                    retries += 1;
                }
                out.clear();
                live.step_event(&event, &mut out).unwrap();
                let recorded = live.record(Step::Event(event));
                replay_out.clear();
                replayed.replay_step(&recorded, &mut replay_out).unwrap();
                live_sum += out.as_slice()[0].value.valid().unwrap_or(0);
                replayed_sum += replay_out.as_slice()[0].value.valid().unwrap_or(0);
            }
        }
        (live_sum, replayed_sum, retries)
    });

    assert_eq!(retries, (KEYS / RETRY_EVERY) as u64);
    assert_eq!(live.stats().capacity_overruns, retries);
    assert_eq!(live.stats().events, 2 * KEYS as u64);
    assert_eq!(live.step_seq(), 2 * KEYS as u64);
    assert_eq!(replayed.cursor(), live.cursor());
    assert_eq!(replayed_sum, live_sum);
    // Each record enters the window once: the retried ones are not doubled.
    let values: Vec<i64> = (0..KEYS).flat_map(|key| [key % 7 + 1, key % 7]).collect();
    let expected: i64 = values
        .windows(3)
        .map(|window| window.iter().sum::<i64>())
        .sum();
    assert_eq!(live_sum, expected);
    println!(
        "zero-alloc recorded order: steps={} replayed={} retried={} allocations={} deallocations={}",
        live.stats().events,
        replayed.stats().events,
        retries,
        used.allocations,
        used.deallocations
    );
    assert_eq!(used, HeapUse::default());
}

#[test]
fn reading_an_upcoming_version_and_restoring_a_reader_allocate_and_free_nothing() {
    let publish_both = |writer: &mut perper_core::embedded::AsyncVersionWriter<Weights, u64>| {
        // Version 1 is older and only valid from 120; version 2 is valid now.
        for (sequence, received_at, valid_from, valid_until) in
            [(1u64, 90u64, 120u64, 140u64), (2, 95, 95, 115)]
        {
            writer
                .publish(PreparedVersion {
                    sequence,
                    received_at,
                    valid_from,
                    valid_until,
                    value: Weights {
                        scale: vec![sequence as f32; WIDTH],
                        enabled: vec![true; WIDTH],
                    },
                })
                .unwrap();
        }
    };
    // Off the loop: the versions are prepared for the first run and again
    // for the restarted one.
    let (mut writer, mut reader) = AsyncVersionSlot::<Weights, u64>::new(2, 2).unwrap().split();
    publish_both(&mut writer);
    let (mut restarted_writer, mut restored) =
        AsyncVersionSlot::<Weights, u64>::new(2, 2).unwrap().split();
    publish_both(&mut restarted_writer);

    let ((upcoming, in_use, taken_in, agreeing), used) = measure(|| {
        while reader.receive().is_some() {}
        // At 94 only version 1 exists for the step, and it is not valid yet.
        let upcoming = match reader.read(94) {
            AsyncInput::NotYetValid(version) => Some((version.sequence, version.valid_from)),
            _ => None,
        };
        let in_use = match reader.read(100) {
            AsyncInput::Valid(version) => Some((version.sequence, version.value.scale[0])),
            _ => None,
        };
        let expired = matches!(reader.read(116), AsyncInput::Expired(_));
        let checkpoint = reader.snapshot();
        let taken_in = restored.restore(&checkpoint).taken_in;
        let mut agreeing = u64::from(expired);
        for now in 116..=141u64 {
            let stale = |input: AsyncInput<'_, Weights, u64>| match input {
                AsyncInput::Expired(version) => Some(version.sequence),
                _ => None,
            };
            if stale(reader.read(now)) == Some(2) && stale(restored.read(now)) == Some(2) {
                agreeing += 1;
            }
        }
        (upcoming, in_use, taken_in, agreeing)
    });

    assert_eq!(upcoming, Some((1, 120)));
    assert_eq!(in_use, Some((2, 2.0)));
    assert_eq!(taken_in, 2);
    assert_eq!(agreeing, 27);
    assert_eq!(restored.highest_activated(), Some(2));
    assert_eq!(restored.refused_retirements(), 0);
    println!(
        "zero-alloc reader restore: versions={taken_in} reads={} allocations={} deallocations={}",
        3 + 2 * 26,
        used.allocations,
        used.deallocations
    );
    assert_eq!(used, HeapUse::default());
    // Off the loop again: the writers free what the readers handed back.
    assert_eq!(writer.reclaim(), 2);
    assert_eq!(restarted_writer.reclaim(), 2);
}

#[test]
fn finishing_a_restore_through_a_one_slot_return_queue_allocates_and_frees_nothing() {
    // Three archived versions had expired before the checkpoint at 50.
    let checkpoint = AsyncReaderSnapshot {
        highest_activated: Some(3),
        last_expired: None,
        last_read: Some(50),
    };
    let (mut writer, mut reader) = AsyncVersionSlot::<Vec<f32>, u64>::new(3, 1)
        .unwrap()
        .split();
    for sequence in 1..=3u64 {
        writer
            .publish(PreparedVersion {
                sequence,
                received_at: 10,
                valid_from: 10,
                valid_until: 40,
                value: vec![1.0; WIDTH],
            })
            .unwrap();
    }
    let (restored, mut used) = measure(|| reader.restore(&checkpoint));
    assert_eq!((restored.taken_in, restored.pending_retirements), (3, 2));
    let mut pending = vec![restored.pending_retirements];
    while pending.last() != Some(&0) {
        // Only the writer frees, off the loop.
        assert_eq!(writer.reclaim(), 1);
        let (left, step) = measure(|| reader.finish_restore());
        used.allocations += step.allocations;
        used.deallocations += step.deallocations;
        pending.push(left);
    }
    assert_eq!(pending, vec![2, 1, 0]);
    println!(
        "zero-alloc finish restore: versions={} calls={} allocations={} deallocations={}",
        restored.taken_in,
        pending.len(),
        used.allocations,
        used.deallocations
    );
    assert_eq!(used, HeapUse::default());
}

#[test]
fn a_cloned_output_buffer_keeps_its_capacity_and_fills_without_allocating() {
    let mut original: FixedBuf<u64> = FixedBuf::with_capacity(8);
    original.push(1).unwrap();
    // Cloning happens while buffers are prepared, outside the loop.
    let mut cloned = original.clone();
    assert_eq!(cloned.capacity(), 8);
    assert_eq!(cloned.as_slice(), &[1]);

    let (refused, used) = measure(|| {
        for item in 2..=8u64 {
            cloned.push(item).unwrap();
        }
        // The buffer is full: the item comes back and nothing grows.
        cloned.push(9)
    });

    assert_eq!(refused, Err(9));
    assert_eq!(cloned.as_slice(), &[1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(cloned.capacity(), 8);
    println!(
        "zero-alloc cloned buffer: pushes=7 refused=1 allocations={} deallocations={}",
        used.allocations, used.deallocations
    );
    assert_eq!(
        used.allocations, 0,
        "a push into the clone allocated memory"
    );
    assert_eq!(used.deallocations, 0, "a push into the clone freed memory");
}

/// Prepared off the loop and delivered whole through an [`AsyncVersionSlot`].
struct Weights {
    scale: Vec<f32>,
    enabled: Vec<bool>,
}

/// A generic frame operator with borrowed inputs and caller-owned outputs.
///
/// Input 0 carries new weights as `(&[f32], &[bool])`: at one position the
/// weights come before the frame, as the step order demands. Input 1 carries
/// a frame of values and their validity in the same borrowed shape. Each frame adds
/// the weighted valid values to a running sum per column and writes the sums
/// and their validity into the caller's `(&mut [f32], &mut [bool])`. A
/// logical moment closes the window: it writes the sums and clears them.
struct WeightedWindow<const W: usize> {
    descriptor: OperatorDescriptor,
    scale: [f32; W],
    enabled: [bool; W],
    sum: [f32; W],
    seen: [bool; W],
    // Interior mutability makes the operator `Send` but not `Sync`.
    frames: Cell<u64>,
}

impl<const W: usize> WeightedWindow<W> {
    const WEIGHTS: InputPort = InputPort(0);
    const FRAMES: InputPort = InputPort(1);

    fn new() -> Self {
        Self {
            descriptor: OperatorDescriptor {
                operator_id: stream(2),
                code_version: "1".to_owned(),
                state_format_version: 1,
                params_hash: Digest::from_bytes([0; 32]),
            },
            scale: [1.0; W],
            enabled: [true; W],
            sum: [0.0; W],
            seen: [false; W],
            frames: Cell::new(0),
        }
    }

    fn write(&self, out: &mut (&mut [f32], &mut [bool])) -> Result<(), OperatorError> {
        if out.0.len() < W || out.1.len() < W {
            return Err(OperatorError::OutputCapacityExceeded);
        }
        out.0[..W].copy_from_slice(&self.sum);
        out.1[..W].copy_from_slice(&self.seen);
        Ok(())
    }
}

impl<const W: usize> EventOperator for WeightedWindow<W> {
    type Key = u64;
    type Input<'a> = (&'a [f32], &'a [bool]);
    type Output<'o> = (&'o mut [f32], &'o mut [bool]);

    fn descriptor(&self) -> &OperatorDescriptor {
        &self.descriptor
    }

    fn on_event(
        &mut self,
        event: &Event<u64, (&[f32], &[bool])>,
        out: &mut (&mut [f32], &mut [bool]),
    ) -> Result<(), OperatorError> {
        let (values, flags) = event.value;
        if values.len() != W || flags.len() != W {
            return Err(OperatorError::InvalidInput("frame width"));
        }
        if event.input == Self::WEIGHTS {
            self.scale.copy_from_slice(values);
            self.enabled.copy_from_slice(flags);
            return Ok(());
        }
        if event.input != Self::FRAMES {
            return Err(OperatorError::UnknownInput(event.input));
        }
        for column in 0..W {
            if flags[column] && self.enabled[column] {
                self.sum[column] += values[column] * self.scale[column];
                self.seen[column] = true;
            }
        }
        self.frames.set(self.frames.get() + 1);
        self.write(out)
    }

    fn on_time(
        &mut self,
        _time: &u64,
        out: &mut (&mut [f32], &mut [bool]),
    ) -> Result<(), OperatorError> {
        self.write(out)?;
        self.sum = [0.0; W];
        self.seen = [false; W];
        Ok(())
    }

    fn reset(&mut self, _interruption: &Interruption<u64>) {
        self.sum = [0.0; W];
        self.seen = [false; W];
    }

    fn snapshot(&self, payload: &mut Vec<u8>) {
        for value in self.sum {
            payload.extend_from_slice(&value.to_be_bytes());
        }
    }

    fn restore(&mut self, _payload: &[u8]) -> Result<(), RestoreError> {
        Err(RestoreError::CorruptState("not restorable in this test"))
    }
}

const WIDTH: usize = 8;

/// Lays the plan and its buffers out; the route sends both inputs to the one node.
fn weighted_plan() -> EmbeddedPlan<perper_core::embedded::SingleNode<WeightedWindow<WIDTH>>> {
    use perper_core::embedded::{RouteTable, SingleNode};
    let routes = RouteTable::new(vec![vec![0], vec![0]], vec![0], 1).unwrap();
    EmbeddedPlan::prepare(
        SingleNode(WeightedWindow::new()),
        routes,
        CapacityRule::Halt,
    )
    .unwrap()
}

#[test]
fn borrowed_slice_steps_and_version_hand_overs_allocate_and_free_nothing() {
    const ROUNDS: u64 = 2_000;
    const FRAMES_PER_ROUND: u64 = 16;
    const VALID_FOR: u64 = FRAMES_PER_ROUND / 2;

    let mut plan = weighted_plan();
    // One ready place and one return place: a round only works when the loop
    // has handed the previous version back.
    let (mut writer, mut reader) = AsyncVersionSlot::<Weights, u64>::new(1, 1).unwrap().split();
    let (mut archive, mut archiver) = BoundedArchiveRing::<f32, u64>::new(64).unwrap().split();

    // Inputs and outputs the caller owns; nothing in them is `'static`.
    let values: Vec<f32> = (0..WIDTH).map(|column| column as f32 + 0.5).collect();
    let flags: Vec<bool> = (0..WIDTH).map(|column| column % 3 != 0).collect();
    let mut out_values = [0.0f32; WIDTH];
    let mut out_valid = [false; WIDTH];

    let mut total = HeapUse::default();
    let mut received = 0u64;
    let mut used_versions = 0u64;
    let mut in_use = None;
    let mut expired_reads = 0u64;
    let mut missing_reads = 0u64;
    let mut archived = 0u64;
    let mut refused_archive = 0u64;
    let mut now = 0u64;

    for round in 0..ROUNDS {
        // Off the loop: a slower branch prepares a whole new version. This
        // also frees the version the loop handed back in the previous round.
        let weights = Weights {
            scale: (0..WIDTH)
                .map(|column| (round + column as u64) as f32)
                .collect(),
            enabled: (0..WIDTH)
                .map(|column| (round as usize + column).is_multiple_of(2))
                .collect(),
        };
        writer
            .publish(PreparedVersion {
                sequence: round + 1,
                received_at: now,
                valid_from: now,
                valid_until: now + VALID_FOR,
                value: weights,
            })
            .unwrap();

        // On the loop: take the version in, use it while it is valid, hand it back.
        let ((), used) = measure(|| {
            let mut out = (&mut out_values[..], &mut out_valid[..]);
            plan.step_time(now, &mut out).unwrap();
            while reader.receive().is_some() {
                received += 1;
            }
            for _ in 0..FRAMES_PER_ROUND {
                match reader.read(now) {
                    AsyncInput::Valid(version) => {
                        if in_use != Some(version.sequence) {
                            in_use = Some(version.sequence);
                            used_versions += 1;
                            let borrowed = (&version.value.scale[..], &version.value.enabled[..]);
                            let update =
                                Event::new(WeightedWindow::<WIDTH>::WEIGHTS, now, 0, borrowed);
                            plan.step_event(&update, &mut out).unwrap();
                        }
                    }
                    AsyncInput::Expired(_) => expired_reads += 1,
                    AsyncInput::Missing => missing_reads += 1,
                    AsyncInput::NotYetValid(_) | AsyncInput::PositionRegressed => {
                        panic!("unexpected read at position {now}")
                    }
                }
                let frame = Event::new(
                    WeightedWindow::<WIDTH>::FRAMES,
                    now,
                    0,
                    (&values[..], &flags[..]),
                );
                plan.step_event(&frame, &mut out).unwrap();
                match archive.push(now, out.0[1]) {
                    Ok(()) => archived += 1,
                    Err(_) => refused_archive += 1,
                }
                now += 1;
            }
        });
        total.allocations += used.allocations;
        total.deallocations += used.deallocations;

        // Off the loop: the archiver drains only now and then, so the ring overflows.
        if round % 8 == 0 {
            while archiver.pop().is_some() {}
        }
    }

    assert_eq!(received, ROUNDS);
    assert_eq!(used_versions, ROUNDS);
    // A version received at the first position of a round is used from the
    // next position on, so that first position still reads the previous
    // version as expired (nothing at all in the very first round).
    assert_eq!(missing_reads, 1);
    assert_eq!(
        expired_reads,
        ROUNDS * (FRAMES_PER_ROUND - VALID_FOR - 1) + (ROUNDS - 1)
    );
    assert_eq!(reader.highest_activated(), Some(ROUNDS));
    assert_eq!(reader.late_receipts(), 0);
    assert_eq!(reader.refused_retirements(), 0);
    assert_eq!(writer.refused_full(), 0);
    assert_eq!(archived + refused_archive, ROUNDS * FRAMES_PER_ROUND);
    assert!(refused_archive > 0, "the ring never overflowed");
    assert_eq!(archiver.dropped_total(), refused_archive);
    assert_eq!(plan.stats().events, ROUNDS * FRAMES_PER_ROUND + ROUNDS);
    assert_eq!(plan.operator().frames.get(), ROUNDS * FRAMES_PER_ROUND);
    // Column 0 is never valid in the input; column 1 is valid.
    assert!(!out_valid[0]);
    assert!(out_valid[1] || !plan.operator().enabled[1]);
    println!(
        "zero-alloc borrowed slices: frames={} versions_used={} expired_reads={} archive_pushes={} archive_refusals={} allocations={} deallocations={}",
        ROUNDS * FRAMES_PER_ROUND,
        used_versions,
        expired_reads,
        archived,
        refused_archive,
        total.allocations,
        total.deallocations
    );
    assert_eq!(total.allocations, 0, "the loop allocated memory");
    assert_eq!(total.deallocations, 0, "the loop freed memory");
}

#[test]
fn concurrent_version_delivery_never_touches_the_heap_of_the_loop() {
    const FRAMES: u64 = 200_000;
    let mut plan = weighted_plan();
    let (mut writer, mut reader) = AsyncVersionSlot::<Weights, u64>::new(4, 4).unwrap().split();
    let stop = Arc::new(AtomicBool::new(false));
    // The position of the loop, as the slower thread sees it.
    let clock = Arc::new(AtomicU64::new(0));
    // Raised once the first version waits in the queue.
    let delivering = Arc::new(AtomicBool::new(false));

    // A slower thread publishes as fast as it can. It frees every version
    // the loop hands back and every version the full queue refuses.
    let publisher = {
        let stop = Arc::clone(&stop);
        let clock = Arc::clone(&clock);
        let delivering = Arc::clone(&delivering);
        std::thread::spawn(move || {
            let mut sequence = 0u64;
            let mut queued = 0u64;
            while !stop.load(Ordering::Relaxed) {
                sequence += 1;
                let seen = clock.load(Ordering::Relaxed);
                let version = PreparedVersion {
                    sequence,
                    received_at: seen,
                    valid_from: seen,
                    valid_until: u64::MAX,
                    value: Weights {
                        scale: vec![sequence as f32; WIDTH],
                        enabled: vec![true; WIDTH],
                    },
                };
                match writer.publish(version) {
                    Ok(()) => {
                        queued += 1;
                        delivering.store(true, Ordering::Release);
                    }
                    Err(PublishRejection::ReadyQueueFull) => {}
                    Err(other) => panic!("unexpected rejection: {other}"),
                }
                std::thread::yield_now();
            }
            (queued, writer.refused_full())
        })
    };

    let values = [1.0f32; WIDTH];
    let flags = [true; WIDTH];
    let mut out_values = [0.0f32; WIDTH];
    let mut out_valid = [false; WIDTH];

    // However the threads are scheduled, the loop meets at least one version.
    while !delivering.load(Ordering::Acquire) {
        std::thread::yield_now();
    }

    let ((received, used_versions), used) = measure(|| {
        let mut out = (&mut out_values[..], &mut out_valid[..]);
        let mut received = 0u64;
        let mut last_received = 0u64;
        let mut used_versions = 0u64;
        let mut in_use = 0u64;
        for now in 0..FRAMES {
            clock.store(now, Ordering::Relaxed);
            while let Some(delivery) = reader.receive() {
                assert!(delivery.sequence > last_received);
                // A version is never used at the position it was received at.
                assert!(delivery.received_at <= now);
                last_received = delivery.sequence;
                received += 1;
            }
            if let AsyncInput::Valid(version) = reader.read(now) {
                assert!(version.received_at < now);
                assert!(version.sequence >= in_use);
                if version.sequence > in_use {
                    in_use = version.sequence;
                    used_versions += 1;
                    let borrowed = (&version.value.scale[..], &version.value.enabled[..]);
                    let update = Event::new(WeightedWindow::<WIDTH>::WEIGHTS, now, 0, borrowed);
                    plan.step_event(&update, &mut out).unwrap();
                }
            }
            let frame = Event::new(
                WeightedWindow::<WIDTH>::FRAMES,
                now,
                0,
                (&values[..], &flags[..]),
            );
            plan.step_event(&frame, &mut out).unwrap();
        }
        (received, used_versions)
    });

    stop.store(true, Ordering::Relaxed);
    let (queued, refused_full) = publisher.join().unwrap();
    println!(
        "zero-alloc concurrent delivery: frames={FRAMES} queued={queued} refused_full={refused_full} received={received} versions_used={used_versions} late_receipts={} refused_retirements={} allocations={} deallocations={}",
        reader.late_receipts(),
        reader.refused_retirements(),
        used.allocations,
        used.deallocations
    );
    assert!(used_versions > 0, "no version reached the loop");
    assert!(received <= queued);
    assert!(used_versions <= received);
    assert_eq!(plan.operator().frames.get(), FRAMES);
    assert_eq!(used.allocations, 0, "the loop allocated memory");
    assert_eq!(used.deallocations, 0, "the loop freed memory");
}
