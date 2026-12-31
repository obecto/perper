//! One implementation gives the same results and the same state over history,
//! in batches, across a checkpoint and embedded in a program (spec §7.1).

use std::collections::BTreeMap;

use perper_core::embedded::{
    CapacityRule, EmbeddedPlan, FixedBuf, RouteTable, SingleNode, StepError,
};
use perper_core::graph::{
    Capabilities, DataType, EmbeddedBlocker, FieldSpec, Graph, GraphError, NodeKind, NodeSpec,
    RemoteIo, SchemaDescriptor,
};
use perper_core::identity::{Digest, LogicalPartitionId, LogicalStreamId};
use perper_core::interval::ClosedRange;
use perper_core::operator::{
    merge_steps, replay_steps, run_steps, CheckpointBoundary, CheckpointEnvelope, Emitted, Event,
    EventOperator, EventPosition, InputCheckpoint, InputPort, Interruption, InterruptionReason,
    InterruptionScope, InvalidReason, OperatorDescriptor, OperatorError, OutputSink, RecordedStep,
    RestoreError, RestoreTarget, Step, StepCursor, StepOrdering, StepOutcome, StepPhase, Validity,
};
use perper_core::rolling_sum::{RollingSum, RollingSum3, MEASUREMENTS_ROLE};

type Results = Vec<Emitted<i64, Validity<i64>>>;

fn source_id() -> LogicalStreamId {
    LogicalStreamId(Digest::from_bytes([7; 32]))
}

fn operator() -> RollingSum3 {
    RollingSum3::new("equivalence", source_id()).unwrap()
}

/// 600 deterministic measurements. Keys repeat and skip; values change sign.
fn measurements() -> Vec<Event<i64, i64>> {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut key = 0i64;
    let mut seq = 0u64;
    (0..600)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let step = (state >> 60) as i64 % 3;
            seq = if step == 0 { seq + 1 } else { 0 };
            key += step;
            Event::new(InputPort(0), key, seq, (state >> 33) as i64 % 2_001 - 1_000)
        })
        .collect()
}

fn snapshot(operator: &RollingSum3) -> Vec<u8> {
    let mut payload = Vec::new();
    operator.snapshot(&mut payload);
    payload
}

fn one_by_one(operator: &mut RollingSum3, events: &[Event<i64, i64>]) -> Results {
    let mut out = Results::new();
    for event in events {
        operator.on_event(event, &mut out).unwrap();
    }
    out
}

fn in_batches(operator: &mut RollingSum3, events: &[Event<i64, i64>], size: usize) -> Results {
    let mut out = Results::new();
    for batch in events.chunks(size) {
        operator
            .process_batch(batch.iter().copied(), &mut out)
            .unwrap();
    }
    out
}

fn embedded(
    plan: &mut EmbeddedPlan<SingleNode<RollingSum3>>,
    events: &[Event<i64, i64>],
) -> Results {
    let mut step_out: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1);
    let mut out = Results::new();
    for event in events {
        step_out.clear();
        plan.step_event(event, &mut step_out).unwrap();
        out.extend_from_slice(step_out.as_slice());
    }
    out
}

fn boundary(last: Option<&Event<i64, i64>>) -> CheckpointBoundary<i64> {
    let cursor = last.and_then(|event| {
        StepCursor::after_event(None, StepOrdering::Canonical, event.input, &event.position)
    });
    boundary_at(cursor, last.map(|event| event.position))
}

/// The boundary of a checkpoint taken after the step `cursor` stands at.
///
/// These checkpoints resume the run that took them, at any step. None of
/// them claims that its last key is complete.
fn boundary_at(
    cursor: Option<StepCursor<i64>>,
    position: Option<EventPosition<i64>>,
) -> CheckpointBoundary<i64> {
    CheckpointBoundary {
        partition: LogicalPartitionId("p0".to_owned()),
        inputs: BTreeMap::from([(
            MEASUREMENTS_ROLE.to_owned(),
            InputCheckpoint {
                stream: source_id(),
                version: 4,
                position,
            },
        )]),
        cursor,
        last_output: position,
        complete_through: None,
    }
}

fn target(version: u64) -> RestoreTarget {
    RestoreTarget {
        partition: LogicalPartitionId("p0".to_owned()),
        inputs: BTreeMap::from([(MEASUREMENTS_ROLE.to_owned(), (source_id(), version))]),
    }
}

#[test]
fn history_batches_and_embedded_give_identical_results_and_state() {
    let events = measurements();
    let mut reference = operator();
    let expected = one_by_one(&mut reference, &events);
    assert_eq!(expected.len(), events.len());
    assert!(expected
        .iter()
        .skip(2)
        .all(|emitted| emitted.value.valid().is_some()));

    for size in [1, 2, 3, 7, 64, events.len()] {
        let mut batched = operator();
        assert_eq!(
            in_batches(&mut batched, &events, size),
            expected,
            "batch size {size}"
        );
        assert_eq!(
            snapshot(&batched),
            snapshot(&reference),
            "batch size {size}"
        );
    }

    let mut plan = EmbeddedPlan::single(operator(), CapacityRule::Halt);
    assert_eq!(embedded(&mut plan, &events), expected);
    assert_eq!(snapshot(plan.operator()), snapshot(&reference));

    // Logical moments between the events change neither results nor state.
    let timers: Vec<i64> = (0..events.last().unwrap().position.key)
        .step_by(5)
        .collect();
    let mut stepped = operator();
    let mut out = Results::new();
    let mut cursor = None;
    let steps = merge_steps(events.clone(), timers);
    let step_count = steps.len() as u64;
    run_steps(
        &mut stepped,
        StepOrdering::Canonical,
        &mut cursor,
        steps,
        &mut out,
    )
    .unwrap();
    let last = events.last().unwrap();
    // The cursor stands at the last record and has counted every step.
    assert_eq!(
        cursor,
        Some(StepCursor {
            key: last.position.key,
            phase: StepPhase::Events {
                input: last.input,
                seq: last.position.seq
            },
            step_seq: step_count,
        })
    );
    assert_eq!(out, expected);
    assert_eq!(snapshot(&stepped), snapshot(&reference));
}

#[test]
fn checkpoint_after_the_third_measurement_continues_with_17() {
    let first =
        [(1, 2), (2, 5), (3, 4)].map(|(key, value)| Event::new(InputPort(0), key, 0, value));
    let mut original = operator();
    let before = one_by_one(&mut original, &first);
    assert_eq!(before[2].value, Validity::Valid(11));

    let envelope = CheckpointEnvelope::capture(&original, boundary(first.last()));
    assert_eq!(
        envelope.boundary.last_output,
        Some(EventPosition { key: 3, seq: 0 })
    );

    let mut restored = operator();
    envelope.restore_into(&mut restored, &target(4)).unwrap();
    let fourth = Event::new(InputPort(0), 4, 0, 8);
    let after = one_by_one(&mut restored, &[fourth]);
    assert_eq!(
        after,
        vec![Emitted {
            key: 4,
            value: Validity::Valid(17)
        }]
    );

    // The uninterrupted computation gives the same result and state.
    assert_eq!(one_by_one(&mut original, &[fourth]), after);
    assert_eq!(snapshot(&restored), snapshot(&original));

    // The same holds when the restored state continues embedded.
    let mut plan = EmbeddedPlan::single(operator(), CapacityRule::Halt);
    envelope
        .restore_into(plan.operator_mut(), &target(4))
        .unwrap();
    plan.restore_position(envelope.boundary.cursor);
    assert_eq!(embedded(&mut plan, &[fourth]), after);
}

#[test]
fn a_checkpoint_at_any_position_continues_like_the_uninterrupted_run() {
    let events = measurements();
    let mut reference = operator();
    let expected = one_by_one(&mut reference, &events);

    for cut in (0..=events.len())
        .step_by(37)
        .chain([1, 2, 3, events.len()])
    {
        let (head, tail) = events.split_at(cut);
        let mut first_half = operator();
        let mut results = one_by_one(&mut first_half, head);
        let envelope = CheckpointEnvelope::capture(&first_half, boundary(head.last()));

        let mut second_half = operator();
        envelope.restore_into(&mut second_half, &target(4)).unwrap();
        results.extend(in_batches(&mut second_half, tail, 5));
        assert_eq!(results, expected, "cut at {cut}");
        assert_eq!(snapshot(&second_half), snapshot(&reference), "cut at {cut}");
    }
}

/// Steps with several timers at one key and several records at one key:
/// two moments at key 10 before its three records, and so on.
fn steps_with_repeated_keys() -> Vec<Step<i64, i64>> {
    let events = [
        (5, 0, 2),
        (10, 0, 5),
        (10, 1, 4),
        (10, 2, 8),
        (20, 0, -3),
        (20, 1, 7),
        (30, 0, 1),
    ]
    .map(|(key, seq, value)| Event::new(InputPort(0), key, seq, value));
    let steps = merge_steps(events.to_vec(), vec![10, 10, 20, 20, 20, 25, 30]);
    assert_eq!(steps.len(), 14);
    steps
}

fn run_embedded(
    plan: &mut EmbeddedPlan<SingleNode<RollingSum3>>,
    steps: &[Step<i64, i64>],
) -> Result<Results, StepError> {
    let mut step_out: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1);
    let mut out = Results::new();
    for step in steps {
        step_out.clear();
        match step {
            Step::Time(time) => plan.step_time(*time, &mut step_out)?,
            Step::Event(event) => plan.step_event(event, &mut step_out)?,
        }
        out.extend_from_slice(step_out.as_slice());
    }
    Ok(out)
}

#[test]
fn a_checkpoint_between_any_two_steps_resumes_with_exactly_the_rest() {
    let steps = steps_with_repeated_keys();
    let mut reference = operator();
    let mut expected = Results::new();
    run_steps(
        &mut reference,
        StepOrdering::Canonical,
        &mut None,
        steps.iter().copied(),
        &mut expected,
    )
    .unwrap();
    assert_eq!(expected.len(), 7);

    for cut in 0..=steps.len() {
        let (head, tail) = steps.split_at(cut);
        let mut first_half = operator();
        let mut cursor = None;
        let mut results = Results::new();
        run_steps(
            &mut first_half,
            StepOrdering::Canonical,
            &mut cursor,
            head.iter().copied(),
            &mut results,
        )
        .unwrap();

        // The checkpoint stores the whole position: the key, whether timers
        // or records of that key have run, and how far.
        let envelope = CheckpointEnvelope::capture(&first_half, boundary_at(cursor, None));
        let restored_cursor = envelope.boundary.cursor;
        assert_eq!(restored_cursor, cursor, "cut at {cut}");
        assert_eq!(
            restored_cursor.map_or(0, |cursor| cursor.step_seq),
            cut as u64,
            "cut at {cut}"
        );

        // Historical execution continues after the restored position.
        let mut second_half = operator();
        envelope.restore_into(&mut second_half, &target(4)).unwrap();
        let mut resumed = restored_cursor;
        let mut rest = Results::new();
        run_steps(
            &mut second_half,
            StepOrdering::Canonical,
            &mut resumed,
            tail.iter().copied(),
            &mut rest,
        )
        .unwrap();
        assert_eq!(
            [results.clone(), rest.clone()].concat(),
            expected,
            "cut at {cut}"
        );
        assert_eq!(snapshot(&second_half), snapshot(&reference), "cut at {cut}");

        // Embedded execution accepts the same rest and gives the same results.
        let mut plan = EmbeddedPlan::single(operator(), CapacityRule::Halt);
        envelope
            .restore_into(plan.operator_mut(), &target(4))
            .unwrap();
        plan.restore_position(restored_cursor);
        assert_eq!(run_embedded(&mut plan, tail), Ok(rest), "cut at {cut}");
        assert_eq!(
            snapshot(plan.operator()),
            snapshot(&reference),
            "cut at {cut}"
        );
        assert_eq!(plan.cursor(), resumed, "cut at {cut}");

        // A record the checkpoint already holds is refused by both, so
        // nothing is applied twice.
        for applied in head.iter().filter(|step| matches!(step, Step::Event(_))) {
            let mut plan = EmbeddedPlan::single(operator(), CapacityRule::Halt);
            envelope
                .restore_into(plan.operator_mut(), &target(4))
                .unwrap();
            plan.restore_position(restored_cursor);
            assert_eq!(
                run_embedded(&mut plan, std::slice::from_ref(applied)),
                Err(StepError::OutOfOrder),
                "cut at {cut}"
            );
            let mut replayed = operator();
            envelope.restore_into(&mut replayed, &target(4)).unwrap();
            assert_eq!(
                run_steps(
                    &mut replayed,
                    StepOrdering::Canonical,
                    &mut restored_cursor.clone(),
                    [*applied],
                    &mut Results::new()
                ),
                Err(OperatorError::StepOutOfOrder),
                "cut at {cut}"
            );
            assert_eq!(snapshot(&replayed), snapshot(&first_half), "cut at {cut}");
        }
    }
}

#[test]
fn a_checkpoint_between_two_timers_of_one_key_accepts_the_remaining_timer() {
    let steps = steps_with_repeated_keys();
    // Steps: record 5, then the two moments of key 10, then its records.
    let (head, tail) = steps.split_at(2);
    assert!(matches!(head[1], Step::Time(10)) && matches!(tail[0], Step::Time(10)));

    let mut original = operator();
    let mut cursor = None;
    run_steps(
        &mut original,
        StepOrdering::Canonical,
        &mut cursor,
        head.iter().copied(),
        &mut Results::new(),
    )
    .unwrap();
    assert_eq!(
        cursor,
        Some(StepCursor {
            key: 10,
            phase: StepPhase::Timers { fired: 1 },
            step_seq: 2,
        })
    );

    let envelope = CheckpointEnvelope::capture(&original, boundary_at(cursor, None));
    let mut plan = EmbeddedPlan::single(operator(), CapacityRule::Halt);
    envelope
        .restore_into(plan.operator_mut(), &target(4))
        .unwrap();
    plan.restore_position(envelope.boundary.cursor);

    // The second moment of key 10 and the records of key 10 follow.
    let rest = run_embedded(&mut plan, &tail[..4]).unwrap();
    assert_eq!(
        rest,
        vec![
            Emitted {
                key: 10,
                value: Validity::Invalid(InvalidReason::InsufficientHistory)
            },
            Emitted {
                key: 10,
                value: Validity::Valid(11)
            },
            Emitted {
                key: 10,
                value: Validity::Valid(17)
            },
        ]
    );
    assert_eq!(
        plan.cursor(),
        Some(StepCursor {
            key: 10,
            phase: StepPhase::Events {
                input: InputPort(0),
                seq: 2
            },
            step_seq: 6,
        })
    );
    // Once records of key 10 have run, a moment of key 10 is in the past.
    let mut late: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1);
    assert_eq!(plan.step_time(10, &mut late), Err(StepError::OutOfOrder));
}

/// A function of two inputs whose results depend on the order of its steps:
/// a record on input 0 adds its value, a record on input 1 multiplies by it
/// and a logical moment changes the sign.
struct Mix {
    descriptor: OperatorDescriptor,
    total: i64,
}

fn mix() -> Mix {
    Mix {
        descriptor: OperatorDescriptor {
            operator_id: LogicalStreamId(Digest::from_bytes([5; 32])),
            code_version: "1".to_owned(),
            state_format_version: 1,
            params_hash: Digest::from_bytes([6; 32]),
        },
        total: 0,
    }
}

impl Mix {
    fn apply(
        &mut self,
        key: i64,
        next: Option<i64>,
        out: &mut dyn OutputSink<i64, Validity<i64>>,
    ) -> Result<(), OperatorError> {
        let next = next.ok_or(OperatorError::ArithmeticOverflow)?;
        out.emit(key, Validity::Valid(next))?;
        self.total = next;
        Ok(())
    }
}

impl EventOperator for Mix {
    type Key = i64;
    type Input<'a> = i64;
    type Output<'o> = dyn OutputSink<i64, Validity<i64>> + 'o;

    fn descriptor(&self) -> &OperatorDescriptor {
        &self.descriptor
    }

    fn on_event(
        &mut self,
        event: &Event<i64, i64>,
        out: &mut Self::Output<'_>,
    ) -> Result<(), OperatorError> {
        let next = match event.input.0 {
            0 => self.total.checked_add(event.value),
            1 => self.total.checked_mul(event.value),
            _ => return Err(OperatorError::UnknownInput(event.input)),
        };
        self.apply(event.position.key, next, out)
    }

    fn on_time(&mut self, time: &i64, out: &mut Self::Output<'_>) -> Result<(), OperatorError> {
        self.apply(*time, self.total.checked_neg(), out)
    }

    fn reset(&mut self, _interruption: &Interruption<i64>) {
        self.total = 0;
    }

    fn snapshot(&self, payload: &mut Vec<u8>) {
        payload.extend_from_slice(&self.total.to_le_bytes());
    }

    fn restore(&mut self, payload: &[u8]) -> Result<(), RestoreError> {
        let bytes = payload
            .try_into()
            .map_err(|_| RestoreError::CorruptState("length"))?;
        self.total = i64::from_le_bytes(bytes);
        Ok(())
    }
}

type MixPlan = EmbeddedPlan<SingleNode<Mix>>;

/// A live program around [`Mix`]: both inputs reach the one node.
fn mix_plan(ordering: StepOrdering, rule: CapacityRule) -> MixPlan {
    let routes = RouteTable::new(vec![vec![0], vec![0]], vec![0], 1).unwrap();
    EmbeddedPlan::prepare(SingleNode(mix()), routes, rule)
        .unwrap()
        .with_step_ordering(ordering)
}

fn mix_state(operator: &Mix) -> Vec<u8> {
    let mut payload = Vec::new();
    operator.snapshot(&mut payload);
    payload
}

/// What a live run saw, in the order it arrived. At key 7 the record on
/// input 0 arrives after the record on input 1 has already run, and another
/// record on input 1 arrives after that.
fn live_arrivals() -> Vec<Step<i64, i64>> {
    vec![
        Step::Event(Event::new(InputPort(0), 5, 0, 2)),
        Step::Time(7),
        Step::Event(Event::new(InputPort(1), 7, 0, 3)),
        Step::Event(Event::new(InputPort(0), 7, 0, 4)),
        Step::Event(Event::new(InputPort(1), 7, 1, 2)),
        Step::Event(Event::new(InputPort(0), 8, 0, 10)),
    ]
}

/// The totals after each step in the order of arrival, and in the order a
/// stored history is merged in.
const LIVE_TOTALS: [i64; 6] = [2, -2, -6, -2, -4, 6];
const CANONICAL_TOTALS: [i64; 6] = [2, -2, 2, 6, 12, 22];

fn totals(results: &Results) -> Vec<i64> {
    results
        .iter()
        .map(|emitted| emitted.value.valid().unwrap())
        .collect()
}

/// Carries out `steps` as they arrive and records each one with its number.
fn run_live(
    plan: &mut MixPlan,
    steps: &[Step<i64, i64>],
    tape: &mut Vec<RecordedStep<i64, i64>>,
) -> Result<Results, StepError> {
    let mut step_out: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1);
    let mut out = Results::new();
    for step in steps {
        step_out.clear();
        match step {
            Step::Time(time) => plan.step_time(*time, &mut step_out)?,
            Step::Event(event) => plan.step_event(event, &mut step_out)?,
        }
        tape.push(plan.record(*step));
        out.extend_from_slice(step_out.as_slice());
    }
    Ok(out)
}

#[test]
fn a_record_that_arrives_after_a_step_of_its_key_runs_in_the_order_of_arrival() {
    let arrivals = live_arrivals();

    // A live program takes each record when it arrives.
    let mut live = mix_plan(StepOrdering::Recorded, CapacityRule::Halt);
    let mut tape = Vec::new();
    let results = run_live(&mut live, &arrivals, &mut tape).unwrap();
    assert_eq!(totals(&results), LIVE_TOTALS);
    assert_eq!(live.operator().total, 6);
    assert_eq!(
        tape.iter()
            .map(|recorded| recorded.step_seq)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5, 6]
    );
    assert_eq!(
        live.cursor(),
        Some(StepCursor {
            key: 8,
            phase: StepPhase::Events {
                input: InputPort(0),
                seq: 0
            },
            step_seq: 6,
        })
    );

    // The order of a stored history would not let input 0 follow input 1 at
    // key 7. A plan in that ordering refuses the late record untouched.
    let mut buffered = mix_plan(StepOrdering::Canonical, CapacityRule::Halt);
    let mut ignored = Vec::new();
    run_live(&mut buffered, &arrivals[..3], &mut ignored).unwrap();
    let before = (buffered.cursor(), mix_state(buffered.operator()));
    assert_eq!(
        run_live(&mut buffered, &arrivals[3..4], &mut ignored),
        Err(StepError::OutOfOrder)
    );
    assert_eq!((buffered.cursor(), mix_state(buffered.operator())), before);

    // Arrival does not lift the rules that hold in any order: the key never
    // goes back and a moment never follows a record of its key.
    let mut scratch: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1);
    let position = (live.cursor(), mix_state(live.operator()));
    assert_eq!(
        live.step_event(&Event::new(InputPort(0), 7, 9, 1), &mut scratch),
        Err(StepError::OutOfOrder)
    );
    assert_eq!(live.step_time(8, &mut scratch), Err(StepError::OutOfOrder));
    assert_eq!((live.cursor(), mix_state(live.operator())), position);
}

#[test]
fn a_checkpoint_between_two_arrivals_of_one_key_resumes_in_the_order_of_arrival() {
    let arrivals = live_arrivals();
    let mut uninterrupted = mix_plan(StepOrdering::Recorded, CapacityRule::Halt);
    let mut tape = Vec::new();
    let expected = run_live(&mut uninterrupted, &arrivals, &mut tape).unwrap();

    // Cut 3 lies between the record on input 1 and the late one on input 0.
    for cut in 0..=arrivals.len() {
        let mut first_half = mix_plan(StepOrdering::Recorded, CapacityRule::Halt);
        let mut head_tape = Vec::new();
        let head = run_live(&mut first_half, &arrivals[..cut], &mut head_tape).unwrap();
        let envelope = CheckpointEnvelope::capture(
            first_half.operator(),
            boundary_at(first_half.cursor(), None),
        );
        // The checkpoint holds the whole position, the step number included.
        assert_eq!(
            envelope.boundary.cursor.map_or(0, |cursor| cursor.step_seq),
            cut as u64
        );

        // A restored live program takes the remaining arrivals as they come.
        let mut resumed = mix_plan(StepOrdering::Recorded, CapacityRule::Halt);
        envelope
            .restore_into(resumed.operator_mut(), &target(4))
            .unwrap();
        resumed.restore_position(envelope.boundary.cursor);
        let mut tail_tape = Vec::new();
        let tail = run_live(&mut resumed, &arrivals[cut..], &mut tail_tape).unwrap();
        assert_eq!([head.clone(), tail.clone()].concat(), expected, "cut {cut}");
        assert_eq!(resumed.cursor(), uninterrupted.cursor(), "cut {cut}");
        assert_eq!(
            mix_state(resumed.operator()),
            mix_state(uninterrupted.operator()),
            "cut {cut}"
        );
        // Both halves together recorded exactly the tape of the whole run.
        assert_eq!([head_tape, tail_tape].concat(), tape, "cut {cut}");

        // A restored program that replays the tape gets the same, whatever
        // ordering it uses for new steps.
        let mut replaying = mix_plan(StepOrdering::Canonical, CapacityRule::Halt);
        envelope
            .restore_into(replaying.operator_mut(), &target(4))
            .unwrap();
        replaying.restore_position(envelope.boundary.cursor);
        let mut step_out: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1);
        let mut replayed = Results::new();
        for recorded in &tape[cut..] {
            step_out.clear();
            replaying.replay_step(recorded, &mut step_out).unwrap();
            replayed.extend_from_slice(step_out.as_slice());
        }
        assert_eq!(replayed, tail, "cut {cut}");
        assert_eq!(replaying.cursor(), uninterrupted.cursor(), "cut {cut}");

        // So does the historical runner, from the same cursor.
        let mut historical = mix();
        envelope.restore_into(&mut historical, &target(4)).unwrap();
        let mut cursor = envelope.boundary.cursor;
        let mut rest = Results::new();
        replay_steps(
            &mut historical,
            &mut cursor,
            tape[cut..].iter().copied(),
            &mut rest,
        )
        .unwrap();
        assert_eq!(rest, tail, "cut {cut}");
        assert_eq!(cursor, uninterrupted.cursor(), "cut {cut}");
        assert_eq!(
            mix_state(&historical),
            mix_state(uninterrupted.operator()),
            "cut {cut}"
        );

        // A step the checkpoint already holds is refused by number.
        for applied in &tape[..cut] {
            let mut again = mix();
            envelope.restore_into(&mut again, &target(4)).unwrap();
            assert_eq!(
                replay_steps(
                    &mut again,
                    &mut envelope.boundary.cursor.clone(),
                    [*applied],
                    &mut Results::new()
                ),
                Err(OperatorError::StepOutOfOrder),
                "cut {cut}"
            );
            assert_eq!(mix_state(&again), envelope.state, "cut {cut}");
        }
    }
}

#[test]
fn a_historical_replay_of_the_tape_reproduces_the_live_run_exactly() {
    let arrivals = live_arrivals();
    let mut live = mix_plan(StepOrdering::Recorded, CapacityRule::Halt);
    let mut tape = Vec::new();
    let expected = run_live(&mut live, &arrivals, &mut tape).unwrap();

    let mut historical = mix();
    let mut cursor = None;
    let mut replayed = Results::new();
    replay_steps(
        &mut historical,
        &mut cursor,
        tape.iter().copied(),
        &mut replayed,
    )
    .unwrap();
    assert_eq!(replayed, expected);
    assert_eq!(totals(&replayed), LIVE_TOTALS);
    assert_eq!(cursor, live.cursor());
    assert_eq!(mix_state(&historical), mix_state(live.operator()));

    // Sorting the same steps into the order of a stored history is a
    // different run with different results: it is no replay.
    let events: Vec<Event<i64, i64>> = arrivals
        .iter()
        .filter_map(|step| match step {
            Step::Event(event) => Some(*event),
            Step::Time(_) => None,
        })
        .collect();
    let mut sorted = mix();
    let mut sorted_results = Results::new();
    run_steps(
        &mut sorted,
        StepOrdering::Canonical,
        &mut None,
        merge_steps(events, vec![7]),
        &mut sorted_results,
    )
    .unwrap();
    assert_eq!(totals(&sorted_results), CANONICAL_TOTALS);
    assert_ne!(sorted_results, expected);
    // In canonical order the steps of the tape themselves are out of order.
    let mut strict = mix();
    assert_eq!(
        run_steps(
            &mut strict,
            StepOrdering::Canonical,
            &mut None,
            arrivals.iter().copied(),
            &mut Results::new()
        ),
        Err(OperatorError::StepOutOfOrder)
    );
    assert_eq!(strict.total, -6);

    // A tape is replayed only as recorded. Each damaged tape stops at the
    // damaged place, before that step reaches the function.
    let renumbered = |from: usize, numbers: &[u64]| -> Vec<RecordedStep<i64, i64>> {
        let mut damaged = tape.clone();
        for (recorded, number) in damaged[from..].iter_mut().zip(numbers) {
            recorded.step_seq = *number;
        }
        damaged
    };
    let mut swapped = tape.clone();
    swapped.swap(2, 3);
    let mut skipped = tape.clone();
    skipped.remove(3);
    let mut backwards = tape.clone();
    backwards[4].step = Step::Event(Event::new(InputPort(0), 6, 0, 1));
    let mut late_timer = tape.clone();
    late_timer[4].step = Step::Time(7);
    let damaged_tapes = [
        ("two steps swapped", swapped, 2),
        ("a step skipped", skipped, 3),
        ("a number repeated", renumbered(3, &[3]), 3),
        ("a number that goes back", renumbered(3, &[2]), 3),
        ("a number that jumps", renumbered(3, &[5]), 3),
        ("a first number other than 1", renumbered(0, &[0]), 0),
        ("a key that goes back", backwards, 4),
        ("a moment after a record of its key", late_timer, 4),
    ];
    for (what, damaged, carried_out) in damaged_tapes {
        let mut operator = mix();
        let mut cursor = None;
        let mut out = Results::new();
        assert_eq!(
            replay_steps(&mut operator, &mut cursor, damaged, &mut out),
            Err(OperatorError::StepOutOfOrder),
            "{what}"
        );
        assert_eq!(out, expected[..carried_out], "{what}");
        assert_eq!(
            cursor.map_or(0, |cursor| cursor.step_seq),
            carried_out as u64,
            "{what}"
        );
    }
}

/// The outcome of a step whose overrun reset the operator.
const RESET: StepOutcome = StepOutcome::Interrupted(InterruptionReason::CapacityExceeded);

#[test]
fn a_replay_repeats_the_resets_of_a_live_run_that_overran() {
    // The buffer of the live run is full at keys 4 and 9.
    let events: Vec<Event<i64, i64>> = (1..=12)
        .map(|key| Event::new(InputPort(0), key, 0, key * key))
        .collect();
    let mut live = EmbeddedPlan::single(operator(), CapacityRule::ResetAffected)
        .with_step_ordering(StepOrdering::Recorded);
    let mut step_out: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1);
    let mut expected = Results::new();
    let mut tape = Vec::new();
    let mut states = Vec::new();
    for event in &events {
        let overruns = matches!(event.position.key, 4 | 9);
        if !overruns {
            step_out.clear();
        }
        let result = live.step_event(event, &mut step_out);
        if overruns {
            assert_eq!(result, Err(StepError::CapacityExceeded));
        } else {
            result.unwrap();
            expected.extend_from_slice(step_out.as_slice());
        }
        tape.push(live.record(Step::Event(*event)));
        states.push(snapshot(live.operator()));
    }
    assert_eq!(live.stats().capacity_overruns, 2);
    let resets: Vec<u64> = tape
        .iter()
        .filter(|recorded| recorded.outcome == RESET)
        .map(|recorded| recorded.step_seq)
        .collect();
    assert_eq!(resets, vec![4, 9]);
    // Two results after each reset are invalid for that reason, then the sum
    // is rebuilt from the records after the reset only.
    let values: Vec<Validity<i64>> = expected.iter().map(|emitted| emitted.value).collect();
    let short = Validity::Invalid(InvalidReason::InsufficientHistory);
    let lost = Validity::Invalid(InvalidReason::Interrupted);
    let sum = |last: i64| Validity::Valid((last - 2..=last).map(|key| key * key).sum());
    assert_eq!(
        values,
        vec![
            short,
            short,
            sum(3),
            lost,
            lost,
            sum(7),
            sum(8),
            lost,
            lost,
            sum(12)
        ]
    );

    // Neither replay is short of room anywhere.
    let mut roomy: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1_000);
    let mut replayed = EmbeddedPlan::single(operator(), CapacityRule::ResetAffected);
    for (recorded, state) in tape.iter().zip(&states) {
        replayed.replay_step(recorded, &mut roomy).unwrap();
        assert_eq!(&snapshot(replayed.operator()), state);
    }
    assert_eq!(roomy.as_slice(), expected.as_slice());
    assert_eq!(replayed.cursor(), live.cursor());
    assert_eq!(snapshot(replayed.operator()), snapshot(live.operator()));

    let mut historical = operator();
    let mut cursor = None;
    let mut out = Results::new();
    for (recorded, state) in tape.iter().zip(&states) {
        replay_steps(&mut historical, &mut cursor, [*recorded], &mut out).unwrap();
        assert_eq!(&snapshot(&historical), state);
    }
    assert_eq!(out, expected);
    assert_eq!(cursor, live.cursor());
    assert_eq!(snapshot(&historical), snapshot(live.operator()));

    // The same steps without the resets are another run.
    let mut forgetful = operator();
    let mut other = Results::new();
    let applied = tape.iter().map(|recorded| RecordedStep {
        outcome: StepOutcome::Applied,
        ..*recorded
    });
    replay_steps(&mut forgetful, &mut None, applied, &mut other).unwrap();
    assert_ne!(other, expected);
}

#[test]
fn a_replay_repeats_resets_at_moments_and_records_from_any_checkpoint() {
    // Two inputs in the order of arrival. The moment at 7 and the late
    // record on input 0 at 7 overrun the full buffer.
    let arrivals = live_arrivals();
    let mut live = mix_plan(StepOrdering::Recorded, CapacityRule::ResetAffected);
    let mut step_out: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1);
    let mut tape = Vec::new();
    // The results of each step, and a checkpoint before the first and after each.
    let mut results: Vec<Results> = Vec::new();
    let capture = |plan: &MixPlan| {
        CheckpointEnvelope::capture(plan.operator(), boundary_at(plan.cursor(), None))
    };
    let mut checkpoints = vec![capture(&live)];
    for (index, step) in arrivals.iter().enumerate() {
        let overruns = matches!(index, 1 | 3);
        if !overruns {
            step_out.clear();
        }
        let result = match step {
            Step::Time(time) => live.step_time(*time, &mut step_out),
            Step::Event(event) => live.step_event(event, &mut step_out),
        };
        if overruns {
            assert_eq!(result, Err(StepError::CapacityExceeded));
            results.push(Results::new());
        } else {
            result.unwrap();
            results.push(step_out.as_slice().to_vec());
        }
        tape.push(live.record(*step));
        checkpoints.push(capture(&live));
    }
    assert_eq!(totals(&results.concat()), [2, 0, 0, 10]);

    for (cut, checkpoint) in checkpoints.iter().enumerate() {
        let expected = results[cut..].concat();
        let mut replayed = mix_plan(StepOrdering::Canonical, CapacityRule::Halt);
        checkpoint
            .restore_into(replayed.operator_mut(), &target(4))
            .unwrap();
        replayed.restore_position(checkpoint.boundary.cursor);
        let mut roomy: FixedBuf<Emitted<i64, Validity<i64>>> = FixedBuf::with_capacity(1_000);
        for recorded in &tape[cut..] {
            replayed.replay_step(recorded, &mut roomy).unwrap();
        }
        assert_eq!(roomy.as_slice(), expected.as_slice(), "cut {cut}");
        assert_eq!(replayed.cursor(), live.cursor(), "cut {cut}");

        let mut historical = mix();
        checkpoint
            .restore_into(&mut historical, &target(4))
            .unwrap();
        let mut cursor = checkpoint.boundary.cursor;
        let mut out = Results::new();
        replay_steps(
            &mut historical,
            &mut cursor,
            tape[cut..].iter().copied(),
            &mut out,
        )
        .unwrap();
        assert_eq!(out, expected, "cut {cut}");
        assert_eq!(cursor, live.cursor(), "cut {cut}");
        for state in [mix_state(replayed.operator()), mix_state(&historical)] {
            assert_eq!(state, mix_state(live.operator()), "cut {cut}");
        }
    }
}

#[test]
fn an_incompatible_checkpoint_is_never_applied() {
    let events = measurements();
    let mut original = operator();
    one_by_one(&mut original, &events[..10]);
    let envelope = CheckpointEnvelope::capture(&original, boundary(events.get(9)));

    let mut fresh = operator();
    let untouched = snapshot(&fresh);

    // Another input version.
    assert_eq!(
        envelope.restore_into(&mut fresh, &target(5)),
        Err(RestoreError::InputMismatch {
            role: MEASUREMENTS_ROLE.to_owned()
        })
    );
    // Another logical partition.
    let other_partition = RestoreTarget {
        partition: LogicalPartitionId("p1".to_owned()),
        ..target(4)
    };
    assert_eq!(
        envelope.restore_into(&mut fresh, &other_partition),
        Err(RestoreError::PartitionMismatch)
    );
    // An input the checkpoint does not know.
    let mut extra_input = target(4);
    extra_input
        .inputs
        .insert("extra".to_owned(), (source_id(), 1));
    assert_eq!(
        envelope.restore_into(&mut fresh, &extra_input),
        Err(RestoreError::InputMismatch {
            role: "extra".to_owned()
        })
    );
    assert_eq!(snapshot(&fresh), untouched);

    // Another window, namespace or input stream is another operator.
    let mut wider = RollingSum::<4>::new("equivalence", source_id()).unwrap();
    assert_eq!(
        envelope.restore_into(&mut wider, &target(4)),
        Err(RestoreError::OperatorMismatch)
    );
    let mut elsewhere = RollingSum3::new("other", source_id()).unwrap();
    assert_eq!(
        envelope.restore_into(&mut elsewhere, &target(4)),
        Err(RestoreError::OperatorMismatch)
    );

    // Changed code or state layout is detected even for the same stream.
    let mut newer = envelope.clone();
    newer.operator.code_version.push_str("-next");
    assert_eq!(
        newer.restore_into(&mut fresh, &target(4)),
        Err(RestoreError::CodeVersionMismatch)
    );
    let mut reformatted = envelope.clone();
    reformatted.operator.state_format_version += 1;
    assert_eq!(
        reformatted.restore_into(&mut fresh, &target(4)),
        Err(RestoreError::StateFormatMismatch)
    );
    let mut reparameterized = envelope.clone();
    reparameterized.operator.params_hash = Digest::from_bytes([1; 32]);
    assert_eq!(
        reparameterized.restore_into(&mut fresh, &target(4)),
        Err(RestoreError::ParamsMismatch)
    );
    assert_eq!(snapshot(&fresh), untouched);

    // The matching target is accepted.
    envelope.restore_into(&mut fresh, &target(4)).unwrap();
    assert_eq!(snapshot(&fresh), snapshot(&original));
}

#[test]
fn an_interruption_invalidates_results_identically_in_every_mode() {
    let events = measurements();
    let (head, tail) = events.split_at(50);
    let gap = Interruption {
        scope: InterruptionScope::AllState,
        reason: InterruptionReason::InputGap,
    };

    let mut single = operator();
    one_by_one(&mut single, head);
    single.reset(&gap);
    let expected = one_by_one(&mut single, tail);
    let interrupted = Validity::Invalid(InvalidReason::Interrupted);
    assert_eq!(expected[0].value, interrupted);
    assert_eq!(expected[1].value, interrupted);
    assert!(expected
        .iter()
        .skip(2)
        .all(|emitted| emitted.value.valid().is_some()));
    // Lost input is not reported as a short history.
    assert_ne!(
        expected[0].value,
        Validity::Invalid(InvalidReason::InsufficientHistory)
    );

    let mut batched = operator();
    in_batches(&mut batched, head, 8);
    batched.reset(&gap);
    assert_eq!(in_batches(&mut batched, tail, 8), expected);
    assert_eq!(snapshot(&batched), snapshot(&single));

    let mut plan = EmbeddedPlan::single(operator(), CapacityRule::Halt);
    embedded(&mut plan, head);
    plan.reset(&gap);
    assert_eq!(embedded(&mut plan, tail), expected);
    assert_eq!(snapshot(plan.operator()), snapshot(&single));

    // A checkpoint taken while interrupted keeps the interruption.
    let mut paused = operator();
    one_by_one(&mut paused, head);
    paused.reset(&gap);
    one_by_one(&mut paused, &tail[..1]);
    let envelope = CheckpointEnvelope::capture(&paused, boundary(tail.first()));
    let mut resumed = operator();
    envelope.restore_into(&mut resumed, &target(4)).unwrap();
    assert_eq!(one_by_one(&mut resumed, &tail[1..]), expected[1..]);
}

fn source_node(capabilities: Capabilities) -> NodeSpec {
    NodeSpec {
        id: source_id(),
        name: "measurements".to_owned(),
        kind: NodeKind::Source,
        capabilities,
        inputs: Vec::new(),
        output_schema: SchemaDescriptor {
            fields: vec![FieldSpec {
                name: "value".to_owned(),
                data_type: DataType::Int64,
                unit: None,
                nullable: false,
            }],
        },
    }
}

fn local_rust() -> Capabilities {
    Capabilities {
        supports_history: true,
        supports_live: true,
        supports_batches: true,
        supports_embedded: true,
        requires_full_range: false,
        is_python: false,
        remote_io: RemoteIo::None,
    }
}

fn graph_with(source: Capabilities) -> (Graph, LogicalStreamId) {
    let rolling = operator();
    let node = rolling.node_spec();
    let id = node.id;
    let mut graph = Graph::new();
    graph.add_node(source_node(source)).unwrap();
    graph.add_node(node).unwrap();
    (graph, id)
}

#[test]
fn embedding_rejects_python_and_storage_dependencies_before_the_first_step() {
    let blocker = |capabilities: Capabilities| {
        let (graph, output) = graph_with(capabilities);
        match graph.embedded_schedule(&[output], &[]) {
            Err(GraphError::NotEmbeddable { path, blocker }) => {
                let names: Vec<&str> = path.iter().map(|step| step.name.as_str()).collect();
                assert_eq!(names, ["rolling_sum[3]", "measurements"]);
                blocker
            }
            other => panic!("expected an embedding error, got {other:?}"),
        }
    };
    assert_eq!(
        blocker(Capabilities {
            is_python: true,
            ..local_rust()
        }),
        EmbeddedBlocker::Python
    );
    for remote in [RemoteIo::Delta, RemoteIo::ObjectStore, RemoteIo::Ray] {
        assert_eq!(
            blocker(Capabilities {
                remote_io: remote,
                ..local_rust()
            }),
            EmbeddedBlocker::RemoteIo(remote)
        );
    }
    assert_eq!(
        blocker(Capabilities {
            supports_live: false,
            ..local_rust()
        }),
        EmbeddedBlocker::HistoryOnly
    );
}

#[test]
fn a_program_that_provides_the_input_embeds_the_same_function() {
    // The stored source needs Delta, but the program feeds the measurements itself.
    let (graph, output) = graph_with(Capabilities {
        remote_io: RemoteIo::Delta,
        ..local_rust()
    });
    let schedule = graph.embedded_schedule(&[output], &[source_id()]).unwrap();
    assert_eq!(schedule.nodes, vec![output]);
    assert_eq!(
        schedule.routes.event_route(InputPort(0)),
        Some(&[0usize][..])
    );

    let events = measurements();
    let mut plan =
        EmbeddedPlan::prepare(SingleNode(operator()), schedule.routes, CapacityRule::Halt).unwrap();
    let mut reference = operator();
    assert_eq!(
        embedded(&mut plan, &events),
        one_by_one(&mut reference, &events)
    );
}

#[test]
fn adjacent_output_parts_read_overlapping_input_and_agree_with_one_pass() {
    let (graph, output) = graph_with(local_rust());
    let events = measurements();
    let keys: Vec<i64> = events.iter().map(|event| event.position.key).collect();
    let mut reference = operator();
    let expected = one_by_one(&mut reference, &events);

    let last_key = *keys.last().unwrap();
    let middle = last_key / 2;
    let mut joined = Results::new();
    for part in [
        ClosedRange::new(0, middle),
        ClosedRange::new(middle + 1, last_key),
    ] {
        let requests = graph
            .plan_inputs(&output, &part.to_interval().unwrap())
            .unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].preceding_records, 2);
        let read = requests[0].resolve_with_keys(&keys);
        let input: Vec<Event<i64, i64>> = events
            .iter()
            .filter(|event| read.contains_key(&event.position.key))
            .copied()
            .collect();
        let mut worker = operator();
        let produced = one_by_one(&mut worker, &input);
        // The worker emits only the output part; the lookback only warms the state.
        joined.extend(
            produced
                .into_iter()
                .filter(|emitted| part.start <= emitted.key && emitted.key <= part.end),
        );
    }
    // The first two results of the stream have no history in either plan.
    assert_eq!(joined, expected);
}
