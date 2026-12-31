//! The coordinator scenarios of spec §4.3–§4.5, §5.2 and §7.3.
//!
//! The checks tell clients, plans, assignments and publications apart: one
//! assignment stands for one `_retrieve_range` call.

use std::collections::BTreeMap;

use perper_core::coordinator::{
    AcceptOutcome, Assignment, CancelOutcome, Coordinator, CoordinatorConfig, CoordinatorError,
    FailureOutcome, FileMeta, LiveAssignmentError, LiveAssignmentTable, PublicationEvidence,
    PublicationId, RequestDisposition, RequestId, ReservationId, ShardId, SplitFailure,
    SplitOutcome, SplitRequest, StartState, StateContract, StateOrigin, WorkerId,
};
use perper_core::identity::{
    AttemptId, Digest, LogicalPartitionId, LogicalStreamId, PartId, PhysicalPartitionId,
};
use perper_core::interval::{
    default_split_range, Bound, ClosedRange, CoverageSet, Interval, IntervalError, SplitError,
    StreamKey,
};
use perper_core::operator::{
    CheckpointBoundary, EventPosition, InputCheckpoint, InputPort, OperatorDescriptor,
    RestoreError, StepCursor, StepPhase,
};

const SCOPE: Digest = Digest::from_bytes([3; 32]);
const A: RequestId = RequestId(1);
const B: RequestId = RequestId(2);
const C: RequestId = RequestId(3);

const INPUT: LogicalStreamId = LogicalStreamId(Digest::from_bytes([9; 32]));

/// A computation whose parts are independent of each other.
fn stateless<K>() -> CoordinatorConfig<K> {
    CoordinatorConfig {
        scope: SCOPE,
        partition: LogicalPartitionId("p0".to_owned()),
        prior_state: None,
    }
}

fn descriptor() -> OperatorDescriptor {
    OperatorDescriptor {
        operator_id: LogicalStreamId(Digest::from_bytes([7; 32])),
        code_version: "1".to_owned(),
        state_format_version: 1,
        params_hash: Digest::from_bytes([8; 32]),
    }
}

/// A computation that carries state from one part into the next. Its
/// history starts at `known_start`, when that is declared.
fn stateful(known_start: Option<i64>) -> CoordinatorConfig<i64> {
    CoordinatorConfig {
        prior_state: Some(StateContract {
            operator: descriptor(),
            inputs: BTreeMap::from([("measurements".to_owned(), (INPUT, 4))]),
            known_start,
        }),
        ..stateless()
    }
}

/// The description of a checkpoint taken after the last record of
/// `last_key`, by a run that knew no step of that key was left.
fn checkpoint_after(last_key: i64) -> CheckpointBoundary<i64> {
    checkpoint_at(last_key, Some(Bound::Included(last_key)))
}

/// The description of a checkpoint whose last step is a record of
/// `last_key` and whose state is complete up to `complete_through`.
fn checkpoint_at(last_key: i64, complete_through: Option<Bound<i64>>) -> CheckpointBoundary<i64> {
    let position = EventPosition {
        key: last_key,
        seq: 0,
    };
    CheckpointBoundary {
        partition: LogicalPartitionId("p0".to_owned()),
        inputs: BTreeMap::from([(
            "measurements".to_owned(),
            InputCheckpoint {
                stream: INPUT,
                version: 4,
                position: Some(position),
            },
        )]),
        cursor: Some(StepCursor {
            key: last_key,
            phase: StepPhase::Events {
                input: InputPort(0),
                seq: 0,
            },
            step_seq: 1,
        }),
        last_output: Some(position),
        complete_through,
    }
}

/// Records a verified checkpoint that holds every step up to `through`.
fn record_checkpoint(coordinator: &mut Coordinator<i64>, through: i64) {
    coordinator
        .record_checkpoint(&descriptor(), &checkpoint_after(through))
        .unwrap();
}

fn range(start: i64, end: i64) -> ClosedRange<i64> {
    ClosedRange::new(start, end)
}

fn span(start: i64, end: i64) -> Interval<i64> {
    Interval::closed(start, end).unwrap()
}

fn part_id(start: i64, end: i64) -> PartId {
    PartId::derive(&SCOPE, &span(start, end))
}

/// A coordinator whose table already holds `confirmed` at version 1.
fn coordinator(confirmed: &[(i64, i64)], carries_state: bool) -> Coordinator<i64> {
    let config = if carries_state {
        stateful(Some(0))
    } else {
        stateless()
    };
    Coordinator::recover(config, 1, coverage(confirmed), Some(1))
}

fn coordinator_without_state(confirmed: &[(i64, i64)]) -> Coordinator<i64> {
    coordinator(confirmed, false)
}

fn coverage(spans: &[(i64, i64)]) -> CoverageSet<i64> {
    spans
        .iter()
        .map(|(start, end)| span(*start, *end))
        .collect()
}

/// The free remainders of split requests, without their tokens.
fn ranges<K: Clone>(requests: &[SplitRequest<K>]) -> Vec<ClosedRange<K>> {
    requests
        .iter()
        .map(|request| request.free_range.clone())
        .collect()
}

/// The token of the reservation that currently waits for a split of `free`.
fn token<K: StreamKey>(coordinator: &Coordinator<K>, free: &ClosedRange<K>) -> ReservationId {
    let mut waiting = coordinator
        .reservations()
        .filter(|request| request.free_range == *free);
    let found = waiting.next().expect("no reservation for the range");
    assert!(waiting.next().is_none(), "two reservations for one range");
    found.reservation
}

/// Everything observable about a coordinator, to prove that a refused call changed nothing.
fn snapshot<K: std::fmt::Debug>(coordinator: &Coordinator<K>) -> String {
    format!("{coordinator:?}")
}

fn worker(name: &str) -> WorkerId {
    WorkerId(name.to_owned())
}

fn files(tag: &str) -> Vec<FileMeta> {
    vec![FileMeta {
        path: format!("part-{tag}.parquet"),
        physical_partition: PhysicalPartitionId("day=1".to_owned()),
        size_bytes: 4_096,
        record_count: 50,
    }]
}

/// The author's explicit split: a new part at every multiple of 100.
fn split_by_100(free: &ClosedRange<i64>) -> Vec<ClosedRange<i64>> {
    let mut parts = Vec::new();
    let mut start = free.start;
    while start <= free.end {
        let end = ((start.div_euclid(100) + 1) * 100 - 1).min(free.end);
        parts.push(range(start, end));
        start = end + 1;
    }
    parts
}

/// Answers every split request of a submission with `split`.
fn plan(
    coordinator: &mut Coordinator<i64>,
    request: RequestId,
    wanted: ClosedRange<i64>,
    split: fn(&ClosedRange<i64>) -> Vec<ClosedRange<i64>>,
) -> RequestDisposition {
    let outcome = coordinator.submit_request(request, &wanted).unwrap();
    for request in &outcome.split_requests {
        let free = &request.free_range;
        let applied = coordinator
            .apply_split(request.reservation, &split(free))
            .unwrap();
        assert!(
            matches!(applied, SplitOutcome::Applied { .. }),
            "split of {free} was rejected"
        );
    }
    outcome.disposition
}

fn assign(coordinator: &mut Coordinator<i64>, name: &str) -> Option<Assignment<i64>> {
    coordinator
        .assign_next_part(&worker(name), usize::MAX)
        .unwrap()
}

fn publish(
    coordinator: &mut Coordinator<i64>,
    attempt: AttemptId,
    start: i64,
    end: i64,
) -> PublicationId {
    let accepted = coordinator
        .accept_partial_publication(attempt, span(start, end), files("x"))
        .unwrap();
    assert!(matches!(accepted, AcceptOutcome::Accepted { .. }));
    accepted.publication()
}

/// The publication with this number accepted in generation 1.
fn publication(number: u64) -> PublicationId {
    PublicationId {
        generation: 1,
        number,
    }
}

/// The identity of the one pending publication of exactly `[start, end]`.
fn pending(coordinator: &Coordinator<i64>, start: i64, end: i64) -> PublicationId {
    let matching: Vec<PublicationId> = coordinator
        .pending_publications()
        .iter()
        .filter(|publication| publication.sub_range == span(start, end))
        .map(|publication| publication.id)
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "pending publications of [{start}, {end}]"
    );
    matching[0]
}

fn commit(
    coordinator: &mut Coordinator<i64>,
    spans: &[(i64, i64)],
) -> (Vec<RequestId>, Vec<RequestId>) {
    let committed: Vec<PublicationId> = spans
        .iter()
        .map(|(start, end)| pending(coordinator, *start, *end))
        .collect();
    let version = coordinator.table_version().map_or(1, |version| version + 1);
    let outcome = coordinator
        .confirm_commit(coordinator.generation(), &committed, version)
        .unwrap();
    (outcome.completed, outcome.advanced)
}

fn planned(coordinator: &Coordinator<i64>) -> Vec<Interval<i64>> {
    coordinator
        .parts()
        .iter()
        .map(|part| part.range.clone())
        .collect()
}

#[test]
fn two_clients_that_see_one_gap_share_one_retrieval() {
    let mut coordinator = coordinator(&[(0, 99), (200, 299)], false);
    // Both clients look before any work exists and see the same gap.
    assert_eq!(
        coordinator.find_gaps(&range(0, 299)).unwrap(),
        vec![span(100, 199)]
    );

    let first = coordinator.submit_request(A, &range(0, 299)).unwrap();
    assert_eq!(first.disposition, RequestDisposition::Reserved);
    assert_eq!(ranges(&first.split_requests), vec![range(100, 199)]);

    // B arrives while the split is still being planned: the gap is reserved already.
    let second = coordinator.submit_request(B, &range(0, 299)).unwrap();
    assert_eq!(second.disposition, RequestDisposition::Joined);
    assert!(second.split_requests.is_empty() && second.whole_parts.is_empty());

    let free = range(100, 199);
    coordinator
        .apply_split(token(&coordinator, &free), &default_split_range(&free))
        .unwrap();
    let assignment = assign(&mut coordinator, "w1").unwrap();
    assert_eq!(assignment.range, span(100, 199));
    assert_eq!(coordinator.interests_of(assignment.part), vec![A, B]);
    assert_eq!(assign(&mut coordinator, "w2"), None);

    publish(&mut coordinator, assignment.attempt, 100, 199);
    assert_eq!(
        commit(&mut coordinator, &[(100, 199)]),
        (vec![A, B], vec![])
    );
    assert!(coordinator.is_idle());

    let stats = coordinator.stats();
    assert_eq!(
        (stats.split_requests, stats.parts_planned, stats.assignments),
        (1, 1, 1)
    );
}

#[test]
fn a_late_client_joins_at_every_stage_without_a_second_retrieval() {
    let mut coordinator = coordinator(&[], false);
    assert_eq!(
        plan(&mut coordinator, A, range(100, 199), default_split_range),
        RequestDisposition::Reserved
    );
    // The same request again adds no interest.
    assert_eq!(
        plan(&mut coordinator, A, range(100, 199), default_split_range),
        RequestDisposition::Duplicate
    );

    let assignment = assign(&mut coordinator, "w1").unwrap();
    // A client arrives while the worker runs.
    assert_eq!(
        plan(&mut coordinator, B, range(100, 199), default_split_range),
        RequestDisposition::Joined
    );

    publish(&mut coordinator, assignment.attempt, 100, 199);
    // A client arrives between the upload and the commit.
    assert_eq!(
        plan(&mut coordinator, C, range(150, 199), default_split_range),
        RequestDisposition::Joined
    );
    assert_eq!(assign(&mut coordinator, "w2"), None);

    assert_eq!(
        commit(&mut coordinator, &[(100, 199)]),
        (vec![A, B, C], vec![])
    );
    // A client with a stale list of gaps finds the data ready.
    let late = coordinator
        .submit_request(RequestId(4), &range(100, 199))
        .unwrap();
    assert_eq!(late.disposition, RequestDisposition::Covered);
    assert!(coordinator.is_idle());
    assert_eq!(coordinator.stats().assignments, 1);
    assert_eq!(coordinator.stats().split_requests, 1);
}

#[test]
fn a_request_identifier_cannot_stand_for_two_ranges() {
    let mut coordinator = coordinator(&[], false);
    plan(&mut coordinator, A, range(0, 9), default_split_range);
    assert_eq!(
        coordinator.submit_request(A, &range(0, 19)),
        Err(CoordinatorError::RequestIdConflict {
            request: A,
            existing: span(0, 9)
        })
    );
    assert_eq!(coordinator.active_requests().count(), 1);
}

#[test]
fn three_readers_share_parts_of_an_explicit_split() {
    let mut coordinator = coordinator(&[(0, 199)], false);

    // A wants [0, 399]: one split request for [200, 399], answered with two parts.
    let a = coordinator.submit_request(A, &range(0, 399)).unwrap();
    assert_eq!(ranges(&a.split_requests), vec![range(200, 399)]);
    coordinator
        .apply_split(
            token(&coordinator, &range(200, 399)),
            &split_by_100(&range(200, 399)),
        )
        .unwrap();
    assert_eq!(planned(&coordinator), vec![span(200, 299), span(300, 399)]);

    // B wants [100, 499] while A waits: it joins [200, 399] and only [400, 499] is new.
    let b = coordinator.submit_request(B, &range(100, 499)).unwrap();
    assert_eq!(b.disposition, RequestDisposition::Reserved);
    assert_eq!(ranges(&b.split_requests), vec![range(400, 499)]);
    coordinator
        .apply_split(
            token(&coordinator, &range(400, 499)),
            &split_by_100(&range(400, 499)),
        )
        .unwrap();

    // C wants [400, 499]: no new split.
    let c = coordinator.submit_request(C, &range(400, 499)).unwrap();
    assert_eq!(c.disposition, RequestDisposition::Joined);
    assert!(c.split_requests.is_empty());

    assert_eq!(
        planned(&coordinator),
        vec![span(200, 299), span(300, 399), span(400, 499)]
    );
    assert_eq!(coordinator.interests_of(part_id(200, 299)), vec![A, B]);
    assert_eq!(coordinator.interests_of(part_id(300, 399)), vec![A, B]);
    assert_eq!(coordinator.interests_of(part_id(400, 499)), vec![B, C]);

    // With enough workers the three parts run in three instances at once.
    let first = assign(&mut coordinator, "w1").unwrap();
    let second = assign(&mut coordinator, "w2").unwrap();
    let third = assign(&mut coordinator, "w3").unwrap();
    assert_eq!(
        (
            first.range.clone(),
            second.range.clone(),
            third.range.clone()
        ),
        (span(200, 299), span(300, 399), span(400, 499))
    );
    assert_eq!(assign(&mut coordinator, "w4"), None);

    // The last part is published first: C reads at once, B still waits for earlier records.
    publish(&mut coordinator, third.attempt, 400, 499);
    assert_eq!(commit(&mut coordinator, &[(400, 499)]), (vec![C], vec![B]));
    assert_eq!(
        coordinator.readable_prefix(&range(100, 499)).unwrap(),
        Some(span(100, 199))
    );

    // Only [200, 249] is published: A and B can both continue up to there.
    publish(&mut coordinator, first.attempt, 200, 249);
    assert_eq!(
        commit(&mut coordinator, &[(200, 249)]),
        (vec![], vec![A, B])
    );
    assert_eq!(
        coordinator.readable_prefix(&range(0, 399)).unwrap(),
        Some(span(0, 249))
    );
    assert_eq!(
        coordinator.readable_prefix(&range(100, 499)).unwrap(),
        Some(span(100, 249))
    );
    assert_eq!(coordinator.readable_prefix(&range(250, 499)).unwrap(), None);

    // A stops: the work B needs goes on.
    let stopped = coordinator.cancel_request(A);
    assert!(stopped.known && stopped.released.is_empty() && !stopped.idle);

    publish(&mut coordinator, first.attempt, 250, 299);
    publish(&mut coordinator, second.attempt, 300, 399);
    assert_eq!(
        commit(&mut coordinator, &[(250, 299), (300, 399)]),
        (vec![B], vec![])
    );
    assert!(coordinator.is_idle());
    assert_eq!(coordinator.confirmed().intervals(), &[span(0, 499)]);

    let stats = coordinator.stats();
    assert_eq!(
        (stats.split_requests, stats.parts_planned, stats.assignments),
        (2, 3, 3)
    );
}

#[test]
fn three_readers_with_the_default_split_need_two_retrievals() {
    let mut coordinator = coordinator(&[(0, 199)], false);
    plan(&mut coordinator, A, range(0, 399), default_split_range);
    plan(&mut coordinator, B, range(100, 499), default_split_range);
    assert_eq!(
        plan(&mut coordinator, C, range(400, 499), default_split_range),
        RequestDisposition::Joined
    );
    assert_eq!(planned(&coordinator), vec![span(200, 399), span(400, 499)]);

    let first = assign(&mut coordinator, "w1").unwrap();
    let second = assign(&mut coordinator, "w2").unwrap();
    publish(&mut coordinator, first.attempt, 200, 399);
    publish(&mut coordinator, second.attempt, 400, 499);
    assert_eq!(
        commit(&mut coordinator, &[(200, 399), (400, 499)]),
        (vec![A, B, C], vec![])
    );
    assert_eq!(coordinator.stats().assignments, 2);
    assert_eq!(coordinator.stats().split_requests, 2);
}

#[test]
fn two_gaps_are_split_separately() {
    // Ready: [0, 99] and [200, 299]; the request [0, 399] has two gaps.
    let mut by_default = coordinator(&[(0, 99), (200, 299)], false);
    let outcome = by_default.submit_request(A, &range(0, 399)).unwrap();
    assert_eq!(
        ranges(&outcome.split_requests),
        vec![range(100, 199), range(300, 399)]
    );
    for request in &outcome.split_requests {
        by_default
            .apply_split(
                request.reservation,
                &default_split_range(&request.free_range),
            )
            .unwrap();
    }
    assert_eq!(by_default.parts().len(), 2);

    let halves = |free: &ClosedRange<i64>| {
        let middle = free.start + (free.end - free.start) / 2;
        vec![range(free.start, middle), range(middle + 1, free.end)]
    };
    let mut explicit = coordinator(&[(0, 99), (200, 299)], false);
    assert_eq!(
        plan(&mut explicit, A, range(0, 399), halves),
        RequestDisposition::Reserved
    );
    assert_eq!(explicit.stats().split_requests, 2);
    assert_eq!(
        planned(&explicit),
        vec![
            span(100, 149),
            span(150, 199),
            span(300, 349),
            span(350, 399)
        ]
    );

    // One large contiguous gap stays one part by default, at any length.
    let mut large = coordinator(&[], false);
    plan(
        &mut large,
        A,
        range(i64::MIN, i64::MAX),
        default_split_range,
    );
    assert_eq!(planned(&large), vec![span(i64::MIN, i64::MAX)]);
}

#[test]
fn a_fully_ready_history_needs_no_split_and_no_retrieval() {
    let mut coordinator = coordinator(&[(0, 499)], false);
    for (request, wanted) in [
        (A, range(0, 499)),
        (B, range(100, 100)),
        (C, range(250, 499)),
    ] {
        let outcome = coordinator.submit_request(request, &wanted).unwrap();
        assert_eq!(outcome.disposition, RequestDisposition::Covered);
        assert!(outcome.split_requests.is_empty() && outcome.whole_parts.is_empty());
    }
    assert!(coordinator.is_idle());
    assert_eq!(assign(&mut coordinator, "w1"), None);
    assert_eq!(coordinator.stats(), Default::default());
}

#[test]
fn a_reversed_request_is_rejected_the_same_with_empty_and_full_coverage() {
    let expected = Err(CoordinatorError::Interval(IntervalError::ReversedRange {
        from: 9,
        to: 3,
    }));
    let mut empty = coordinator(&[], false);
    let mut full = coordinator(&[(i64::MIN, i64::MAX)], false);
    assert_eq!(empty.submit_request(A, &range(9, 3)), expected);
    assert_eq!(full.submit_request(A, &range(9, 3)), expected);
    assert!(empty.is_idle() && full.is_idle());
    assert_eq!(empty.find_gaps(&range(9, 3)), full.find_gaps(&range(9, 3)));
}

#[test]
fn single_and_maximal_keys_are_planned_without_overflow() {
    let mut coordinator = coordinator(&[], false);
    let single = coordinator.submit_request(A, &range(5, 5)).unwrap();
    assert_eq!(ranges(&single.split_requests), vec![range(5, 5)]);
    // [k, k] has exactly one valid answer.
    let rejected = coordinator
        .apply_split(
            token(&coordinator, &range(5, 5)),
            &[range(5, 5), range(5, 5)],
        )
        .unwrap();
    assert!(matches!(rejected, SplitOutcome::Rejected(_)));
    assert!(coordinator.is_idle());

    plan(&mut coordinator, A, range(5, 5), default_split_range);
    let edge = range(i64::MAX - 1, i64::MAX);
    let outcome = coordinator.submit_request(B, &edge).unwrap();
    assert_eq!(ranges(&outcome.split_requests), vec![edge.clone()]);
    coordinator
        .apply_split(
            token(&coordinator, &edge),
            &[range(i64::MAX - 1, i64::MAX - 1), range(i64::MAX, i64::MAX)],
        )
        .unwrap();

    for name in ["w1", "w2", "w3"] {
        let assignment = assign(&mut coordinator, name).unwrap();
        coordinator
            .accept_partial_publication(assignment.attempt, assignment.range, files(name))
            .unwrap();
    }
    assert_eq!(
        commit(
            &mut coordinator,
            &[(5, 5), (i64::MAX - 1, i64::MAX - 1), (i64::MAX, i64::MAX)]
        ),
        (vec![A, B], vec![])
    );
    assert_eq!(
        coordinator.confirmed().intervals(),
        &[span(5, 5), span(i64::MAX - 1, i64::MAX)]
    );
}

#[test]
fn every_invalid_split_answer_releases_the_reservation_without_starting_work() {
    let free = range(0, 99);
    type Expectation = fn(&SplitError<i64>) -> bool;
    let invalid: Vec<(Vec<ClosedRange<i64>>, Expectation)> = vec![
        (vec![], |error| matches!(error, SplitError::EmptySplit)),
        (vec![range(0, 49), range(99, 50)], |error| {
            matches!(error, SplitError::ReversedPart { index: 1, .. })
        }),
        (vec![range(0, 49), range(50, 120)], |error| {
            matches!(error, SplitError::OutOfRange { index: 1, .. })
        }),
        (vec![range(50, 99), range(0, 49)], |error| {
            matches!(error, SplitError::FirstPartStart { .. })
        }),
        (vec![range(0, 59), range(50, 99)], |error| {
            matches!(error, SplitError::Overlap { index: 1, .. })
        }),
        (vec![range(0, 39), range(50, 99)], |error| {
            matches!(error, SplitError::Gap { index: 1, .. })
        }),
        (vec![range(0, 49), range(50, 98)], |error| {
            matches!(error, SplitError::LastPartEnd { .. })
        }),
        (vec![range(0, 49), range(60, 99), range(50, 59)], |error| {
            matches!(error, SplitError::Gap { .. } | SplitError::Unordered { .. })
        }),
    ];
    for (answer, expected) in invalid {
        let mut coordinator = coordinator(&[], false);
        // A waits for [0, 99]; B waits for it as well and for [100, 149].
        let first = coordinator.submit_request(A, &free).unwrap();
        assert_eq!(ranges(&first.split_requests), vec![free.clone()]);
        let reservation = first.split_requests[0].reservation;
        assert_eq!(
            ranges(
                &coordinator
                    .submit_request(B, &range(50, 149))
                    .unwrap()
                    .split_requests
            ),
            vec![range(100, 149)]
        );

        let SplitOutcome::Rejected(rejection) =
            coordinator.apply_split(reservation, &answer).unwrap()
        else {
            panic!("{answer:?} was accepted");
        };
        // The waiting readers get the reason, the token and the bounds.
        assert_eq!(
            (rejection.reservation, &rejection.free_range),
            (reservation, &free)
        );
        assert!(
            matches!(&rejection.failure, SplitFailure::Invalid(error) if expected(error)),
            "{answer:?}: {:?}",
            rejection.failure
        );
        assert_eq!(rejection.affected_requests, vec![A, B]);
        // The work only the failed readers needed is released as well.
        assert_eq!(
            ranges(&rejection.released.released_reservations),
            vec![range(100, 149)]
        );

        // No retrieval started, no reservation is left, no coverage was recorded.
        assert!(coordinator.is_idle());
        assert!(coordinator.confirmed().is_empty());
        assert_eq!(assign(&mut coordinator, "w1"), None);
        assert_eq!(coordinator.stats().assignments, 0);
        // The answer cannot be applied a second time.
        assert_eq!(
            coordinator.apply_split(reservation, &default_split_range(&free)),
            Err(CoordinatorError::UnknownReservation(reservation))
        );
        // A new request plans the range again.
        assert_eq!(
            plan(&mut coordinator, C, free.clone(), default_split_range),
            RequestDisposition::Reserved
        );
    }
}

#[test]
fn a_failing_split_method_is_reported_to_the_readers_it_affects() {
    let mut coordinator = coordinator(&[(100, 199)], false);
    let outcome = coordinator.submit_request(A, &range(0, 299)).unwrap();
    assert_eq!(
        ranges(&outcome.split_requests),
        vec![range(0, 99), range(200, 299)]
    );
    coordinator.submit_request(B, &range(250, 299)).unwrap();

    let rejection = coordinator
        .fail_split(
            token(&coordinator, &range(0, 99)),
            "source refused the bounds",
        )
        .unwrap();
    assert_eq!(
        rejection.failure,
        SplitFailure::MethodFailed("source refused the bounds".to_owned())
    );
    assert_eq!(rejection.affected_requests, vec![A]);
    // B still needs the other gap, so its reservation stays.
    assert!(rejection.released.is_empty());
    assert_eq!(
        coordinator
            .reservations()
            .map(|request| request.free_range.clone())
            .collect::<Vec<_>>(),
        vec![range(200, 299)]
    );
    assert_eq!(
        coordinator
            .active_requests()
            .map(|(request, _)| request)
            .collect::<Vec<_>>(),
        vec![B]
    );
}

#[test]
fn keys_without_a_successor_are_only_planned_whole() {
    let text = |value: &str| value.to_owned();
    let mut coordinator: Coordinator<String> = Coordinator::new(stateless());
    let free = ClosedRange::new(text("a"), text("m"));
    let outcome = coordinator.submit_request(A, &free).unwrap();
    assert_eq!(ranges(&outcome.split_requests), vec![free.clone()]);

    // Adjacency of ["a", "f"] and ["g", "m"] cannot be proven.
    let halves = [
        ClosedRange::new(text("a"), text("f")),
        ClosedRange::new(text("g"), text("m")),
    ];
    let SplitOutcome::Rejected(rejection) = coordinator
        .apply_split(token(&coordinator, &free), &halves)
        .unwrap()
    else {
        panic!("an unprovable split was accepted");
    };
    assert!(matches!(
        rejection.failure,
        SplitFailure::Invalid(SplitError::UnprovableAdjacency { index: 1, .. })
    ));
    assert!(coordinator.is_idle());

    // The unsplit answer is valid; the worker reads and publishes the part.
    coordinator.submit_request(A, &free).unwrap();
    coordinator
        .apply_split(token(&coordinator, &free), &default_split_range(&free))
        .unwrap();
    let assignment = coordinator
        .assign_next_part(&worker("w1"), usize::MAX)
        .unwrap()
        .unwrap();
    let published = Interval::closed(text("a"), text("c")).unwrap();
    let accepted = coordinator
        .accept_partial_publication(assignment.attempt, published.clone(), files("a-c"))
        .unwrap();
    coordinator
        .confirm_commit(1, &[accepted.publication()], 1)
        .unwrap();

    // The worker is lost. The remainder ("c", "m"] has an exclusive start, so
    // it is planned whole, without another `split_range` call.
    let FailureOutcome::Replanned { new_parts, .. } = coordinator
        .handle_worker_failure(assignment.attempt)
        .unwrap()
    else {
        panic!("the remainder was not replanned");
    };
    let remainder = Interval::open_closed(text("c"), text("m")).unwrap();
    assert_eq!(coordinator.parts()[0].range, remainder);
    assert_eq!(new_parts, vec![PartId::derive(&SCOPE, &remainder)]);

    // A later request for a wider range reserves only what is still free, and
    // a gap with an exclusive bound is not handed to `split_range`.
    let wider = coordinator
        .submit_request(B, &ClosedRange::new(text("a"), text("z")))
        .unwrap();
    assert!(wider.split_requests.is_empty());
    assert_eq!(
        wider.whole_parts,
        vec![PartId::derive(
            &SCOPE,
            &Interval::open_closed(text("m"), text("z")).unwrap()
        )]
    );
    assert_eq!(coordinator.stats().split_requests, 2);
}

#[test]
fn a_repeated_assignment_or_report_starts_nothing_new() {
    let mut coordinator = coordinator(&[], false);
    plan(&mut coordinator, A, range(0, 99), default_split_range);

    let first = assign(&mut coordinator, "w1").unwrap();
    assert!(!first.redelivered);
    // The reply was lost and the driver sends the command again.
    let again = assign(&mut coordinator, "w1").unwrap();
    assert!(again.redelivered);
    assert_eq!(
        (again.part, again.attempt, again.range.clone()),
        (first.part, first.attempt, first.range.clone())
    );
    assert_eq!(coordinator.stats().assignments, 1);
    assert_eq!(coordinator.stats().redeliveries, 1);

    let report = || files("0-49");
    assert_eq!(
        coordinator.accept_partial_publication(first.attempt, span(0, 49), report()),
        Ok(AcceptOutcome::Accepted {
            publication: publication(0),
            part_complete: false
        })
    );
    // The same report again is recognized and names the same publication.
    assert_eq!(
        coordinator.accept_partial_publication(first.attempt, span(0, 49), report()),
        Ok(AcceptOutcome::Duplicate {
            publication: publication(0)
        })
    );
    assert_eq!(coordinator.pending_publications().len(), 1);

    // Contradicting or misplaced reports are concrete errors.
    assert_eq!(
        coordinator.accept_partial_publication(first.attempt, span(0, 49), files("other")),
        Err(CoordinatorError::ConflictingEvidence {
            sub_range: span(0, 49)
        })
    );
    assert_eq!(
        coordinator.accept_partial_publication(first.attempt, span(40, 60), report()),
        Err(CoordinatorError::OverlapsAccepted {
            part: first.part,
            sub_range: span(40, 60)
        })
    );
    assert_eq!(
        coordinator.accept_partial_publication(first.attempt, span(50, 100), report()),
        Err(CoordinatorError::OutsidePart {
            part: first.part,
            part_range: span(0, 99),
            sub_range: span(50, 100)
        })
    );
    assert_eq!(
        coordinator.accept_partial_publication(first.attempt, span(50, 99), Vec::new()),
        Err(CoordinatorError::NoFiles)
    );
    assert_eq!(coordinator.pending_publications().len(), 1);
    assert_eq!(coordinator.stats().rejected_reports, 4);
    assert_eq!(coordinator.stats().duplicate_reports, 1);

    assert_eq!(
        coordinator.accept_partial_publication(first.attempt, span(50, 99), files("50-99")),
        Ok(AcceptOutcome::Accepted {
            publication: publication(1),
            part_complete: true
        })
    );
    // The part is complete, so the worker is free for other work.
    assert_eq!(assign(&mut coordinator, "w1"), None);
}

#[test]
fn a_lost_attempt_retries_the_same_part_without_a_new_split() {
    let mut coordinator = coordinator(&[], false);
    plan(&mut coordinator, A, range(200, 299), default_split_range);
    let first = assign(&mut coordinator, "w1").unwrap();

    assert_eq!(
        coordinator.handle_worker_failure(first.attempt),
        Ok(FailureOutcome::RetrySamePart { part: first.part })
    );
    // The late answer of the withdrawn attempt cannot confirm anything.
    assert_eq!(
        coordinator.accept_partial_publication(first.attempt, span(200, 299), files("late")),
        Err(CoordinatorError::SupersededAttempt(first.attempt))
    );
    assert_eq!(
        coordinator.handle_worker_failure(first.attempt),
        Err(CoordinatorError::SupersededAttempt(first.attempt))
    );
    assert!(coordinator.pending_publications().is_empty());

    let second = assign(&mut coordinator, "w2").unwrap();
    assert_eq!(
        (second.part, second.range.clone()),
        (first.part, first.range.clone())
    );
    assert_ne!(second.attempt, first.attempt);
    assert!(!second.redelivered);

    publish(&mut coordinator, second.attempt, 200, 299);
    assert_eq!(commit(&mut coordinator, &[(200, 299)]), (vec![A], vec![]));
    let stats = coordinator.stats();
    assert_eq!(
        (
            stats.split_requests,
            stats.parts_planned,
            stats.assignments,
            stats.retries
        ),
        (1, 1, 2, 1)
    );
}

#[test]
fn a_partly_published_attempt_is_replanned_for_the_remainder_only() {
    let mut coordinator = coordinator(&[], false);
    plan(&mut coordinator, A, range(200, 299), default_split_range);
    let first = assign(&mut coordinator, "w1").unwrap();
    assert_eq!(first.part, part_id(200, 299));

    // [200, 249] is published and committed, then the worker is lost.
    publish(&mut coordinator, first.attempt, 200, 249);
    assert_eq!(commit(&mut coordinator, &[(200, 249)]), (vec![], vec![A]));
    assert_eq!(
        coordinator.handle_worker_failure(first.attempt),
        Ok(FailureOutcome::Replanned {
            retired: part_id(200, 299),
            new_parts: vec![part_id(250, 299)]
        })
    );
    // Only [250, 299] is planned, under an identity of its own.
    assert_eq!(planned(&coordinator), vec![span(250, 299)]);
    assert_ne!(part_id(250, 299), part_id(200, 299));

    // The late answer of the first attempt is not accepted.
    assert_eq!(
        coordinator.accept_partial_publication(first.attempt, span(250, 299), files("late")),
        Err(CoordinatorError::SupersededAttempt(first.attempt))
    );
    assert_eq!(coordinator.confirmed().intervals(), &[span(200, 249)]);

    let second = assign(&mut coordinator, "w2").unwrap();
    assert_eq!(
        (second.part, second.range.clone()),
        (part_id(250, 299), span(250, 299))
    );
    publish(&mut coordinator, second.attempt, 250, 299);
    assert_eq!(commit(&mut coordinator, &[(250, 299)]), (vec![A], vec![]));
    assert_eq!(coordinator.confirmed().intervals(), &[span(200, 299)]);

    let stats = coordinator.stats();
    assert_eq!(
        (stats.split_requests, stats.assignments, stats.replans),
        (1, 2, 1)
    );
}

#[test]
fn an_accepted_but_uncommitted_sub_range_survives_the_loss_of_its_worker() {
    let mut coordinator = coordinator(&[], false);
    plan(&mut coordinator, A, range(0, 99), default_split_range);
    let first = assign(&mut coordinator, "w1").unwrap();
    publish(&mut coordinator, first.attempt, 30, 59);

    // The checked files stay valid; the two remainders around them are planned.
    let outcome = coordinator.handle_worker_failure(first.attempt).unwrap();
    assert_eq!(
        outcome,
        FailureOutcome::Replanned {
            retired: part_id(0, 99),
            new_parts: vec![part_id(0, 29), part_id(60, 99)]
        }
    );
    assert_eq!(coordinator.pending_publications().len(), 1);
    assert_eq!(commit(&mut coordinator, &[(30, 59)]), (vec![], vec![A]));

    for name in ["w2", "w3"] {
        let assignment = assign(&mut coordinator, name).unwrap();
        coordinator
            .accept_partial_publication(assignment.attempt, assignment.range, files(name))
            .unwrap();
    }
    assert_eq!(
        commit(&mut coordinator, &[(0, 29), (60, 99)]),
        (vec![A], vec![])
    );
}

#[test]
fn stopping_one_reader_keeps_shared_work_and_the_last_stop_releases_it() {
    let mut coordinator = coordinator(&[], false);
    plan(&mut coordinator, A, range(200, 399), default_split_range);
    plan(&mut coordinator, B, range(300, 499), default_split_range);
    assert_eq!(planned(&coordinator), vec![span(200, 399), span(400, 499)]);
    let shared = assign(&mut coordinator, "w1").unwrap();
    let only_b = assign(&mut coordinator, "w2").unwrap();
    publish(&mut coordinator, shared.attempt, 200, 249);

    // A leaves: B still needs both parts.
    let first: CancelOutcome<i64> = coordinator.cancel_request(A);
    assert!(first.known && first.released.is_empty() && !first.idle);
    assert_eq!(coordinator.parts().len(), 2);

    // B leaves: nobody needs the work, both attempts are stopped.
    let last = coordinator.cancel_request(B);
    assert_eq!(
        last.released.cancelled_parts,
        vec![shared.part, only_b.part]
    );
    let stopped: Vec<AttemptId> = last
        .released
        .stopped_attempts
        .iter()
        .map(|attempt| attempt.id)
        .collect();
    assert_eq!(stopped, vec![shared.attempt, only_b.attempt]);
    assert!(coordinator.parts().is_empty());

    // The accepted publication is still completed; stopping proves no coverage of the rest.
    assert!(!last.idle);
    assert_eq!(
        coordinator.accept_partial_publication(shared.attempt, span(250, 399), files("late")),
        Err(CoordinatorError::SupersededAttempt(shared.attempt))
    );
    assert_eq!(commit(&mut coordinator, &[(200, 249)]), (vec![], vec![]));
    assert!(coordinator.is_idle());
    assert_eq!(coordinator.confirmed().intervals(), &[span(200, 249)]);

    // Cancelling an unknown request changes nothing.
    let unknown = coordinator.cancel_request(C);
    assert!(!unknown.known && unknown.released.is_empty() && unknown.idle);
}

#[test]
fn a_reader_that_leaves_during_planning_takes_only_its_own_parts_with_it() {
    let mut coordinator = coordinator(&[(0, 199)], false);
    assert_eq!(
        ranges(
            &coordinator
                .submit_request(A, &range(0, 399))
                .unwrap()
                .split_requests
        ),
        vec![range(200, 399)]
    );
    assert_eq!(
        ranges(
            &coordinator
                .submit_request(B, &range(300, 499))
                .unwrap()
                .split_requests
        ),
        vec![range(400, 499)]
    );

    // A leaves before the split of [200, 399] arrives; B still needs part of it.
    assert!(coordinator.cancel_request(A).released.is_empty());
    let SplitOutcome::Applied { parts, released } = coordinator
        .apply_split(
            token(&coordinator, &range(200, 399)),
            &split_by_100(&range(200, 399)),
        )
        .unwrap()
    else {
        panic!("a valid split was rejected");
    };
    assert_eq!(parts, vec![part_id(300, 399)]);
    assert_eq!(released.cancelled_parts, vec![part_id(200, 299)]);
    assert_eq!(planned(&coordinator), vec![span(300, 399)]);

    // B leaves as well: its untouched reservation is released.
    let last = coordinator.cancel_request(B);
    assert_eq!(last.released.cancelled_parts, vec![part_id(300, 399)]);
    assert_eq!(
        ranges(&last.released.released_reservations),
        vec![range(400, 499)]
    );
    assert!(last.idle);
}

#[test]
fn a_dependent_part_waits_and_a_checkpoint_lets_it_run_in_parallel() {
    let mut coordinator = coordinator(&[], true);
    plan(&mut coordinator, A, range(0, 299), split_by_100);
    assert_eq!(
        planned(&coordinator),
        vec![span(0, 99), span(100, 199), span(200, 299)]
    );

    // The history starts at key 0, so the first part starts from the initial
    // state. The second has no state to start from yet.
    let first = assign(&mut coordinator, "w1").unwrap();
    assert_eq!(first.range, span(0, 99));
    assert_eq!(first.start, StartState::Exact(StateOrigin::KnownStart(0)));
    assert_eq!(assign(&mut coordinator, "w2"), None);
    assert_eq!(
        coordinator.parts_waiting_for_state(),
        vec![part_id(100, 199), part_id(200, 299)]
    );

    // With a verified checkpoint at the end of the first part both run in parallel.
    record_checkpoint(&mut coordinator, 99);
    let second = assign(&mut coordinator, "w2").unwrap();
    assert_eq!(second.range, span(100, 199));
    assert_eq!(
        second.start,
        StartState::Exact(StateOrigin::Checkpoint(Bound::Included(99)))
    );
    assert_eq!(assign(&mut coordinator, "w3"), None);

    // Published and committed output is not state: the third part still waits.
    publish(&mut coordinator, first.attempt, 0, 99);
    publish(&mut coordinator, second.attempt, 100, 199);
    commit(&mut coordinator, &[(0, 99), (100, 199)]);
    assert_eq!(assign(&mut coordinator, "w3"), None);
    assert_eq!(
        coordinator.parts_waiting_for_state(),
        vec![part_id(200, 299)]
    );
    record_checkpoint(&mut coordinator, 199);
    let third = assign(&mut coordinator, "w3").unwrap();
    assert_eq!(third.range, span(200, 299));
    assert_eq!(
        coordinator.state_boundaries(),
        &[Bound::Included(99), Bound::Included(199)]
    );

    assert_eq!(
        coordinator.plan_replay(part_id(700, 799)),
        Err(CoordinatorError::UnknownPart(part_id(700, 799)))
    );
}

#[test]
fn a_stateful_part_does_not_start_from_published_output_alone() {
    // The table holds [200, 249]. Nothing says where the history starts.
    let mut coordinator = Coordinator::recover(stateful(None), 1, coverage(&[(200, 249)]), Some(1));
    plan(&mut coordinator, A, range(200, 299), default_split_range);
    assert_eq!(planned(&coordinator), vec![span(250, 299)]);

    // Output coverage up to 249 proves nothing about the state at 249.
    assert_eq!(assign(&mut coordinator, "w1"), None);
    assert_eq!(
        coordinator.parts_waiting_for_state(),
        vec![part_id(250, 299)]
    );
    assert_eq!(coordinator.stats().assignments, 0);
    // A replay has nowhere to start either.
    assert_eq!(
        coordinator.plan_replay(part_id(250, 299)),
        Err(CoordinatorError::NoStateOrigin(part_id(250, 299)))
    );

    // A checkpoint that does not match the computation is refused and changes nothing.
    let before = snapshot(&coordinator);
    let mut other_code = descriptor();
    other_code.code_version = "2".to_owned();
    let mut other_layout = descriptor();
    other_layout.state_format_version = 2;
    let mut other_partition = checkpoint_after(249);
    other_partition.partition = LogicalPartitionId("p1".to_owned());
    let mut other_input = checkpoint_after(249);
    other_input.inputs.get_mut("measurements").unwrap().version = 5;
    let refused = [
        (
            coordinator.record_checkpoint(&other_code, &checkpoint_after(249)),
            CoordinatorError::IncompatibleState(RestoreError::CodeVersionMismatch),
        ),
        (
            coordinator.record_checkpoint(&other_layout, &checkpoint_after(249)),
            CoordinatorError::IncompatibleState(RestoreError::StateFormatMismatch),
        ),
        (
            coordinator.record_checkpoint(&descriptor(), &other_partition),
            CoordinatorError::IncompatibleState(RestoreError::PartitionMismatch),
        ),
        (
            coordinator.record_checkpoint(&descriptor(), &other_input),
            CoordinatorError::IncompatibleState(RestoreError::InputMismatch {
                role: "measurements".to_owned(),
            }),
        ),
        // State that already holds a step at key 260 is not the state at 249.
        (
            coordinator.record_checkpoint(
                &descriptor(),
                &checkpoint_at(260, Some(Bound::Included(249))),
            ),
            CoordinatorError::CheckpointPastBoundary,
        ),
        (
            coordinator.record_checkpoint(
                &descriptor(),
                &checkpoint_at(250, Some(Bound::Excluded(250))),
            ),
            CoordinatorError::CheckpointPastBoundary,
        ),
        // State taken between two steps of key 249 is not the state at 249 either.
        (
            coordinator.record_checkpoint(&descriptor(), &checkpoint_at(249, None)),
            CoordinatorError::CheckpointMidKey,
        ),
    ];
    for (result, expected) in refused {
        assert_eq!(result, Err(expected));
    }
    assert_eq!(snapshot(&coordinator), before);
    assert_eq!(assign(&mut coordinator, "w1"), None);

    // A verified checkpoint that ends earlier does not fit either.
    record_checkpoint(&mut coordinator, 248);
    assert_eq!(assign(&mut coordinator, "w1"), None);

    // Once a verified checkpoint at 249 is recorded the part is assigned.
    record_checkpoint(&mut coordinator, 249);
    let assignment = assign(&mut coordinator, "w1").unwrap();
    assert_eq!(assignment.range, span(250, 299));
    assert_eq!(
        assignment.start,
        StartState::Exact(StateOrigin::Checkpoint(Bound::Included(249)))
    );
    // A repeated delivery names the same start state.
    let again = assign(&mut coordinator, "w1").unwrap();
    assert!(again.redelivered);
    assert_eq!(again.start, assignment.start);

    // "Everything below 250" is the same boundary written with an open end.
    let mut open_end = Coordinator::recover(stateful(None), 1, coverage(&[(200, 249)]), Some(1));
    plan(&mut open_end, A, range(200, 299), default_split_range);
    open_end
        .record_checkpoint(
            &descriptor(),
            &checkpoint_at(249, Some(Bound::Excluded(250))),
        )
        .unwrap();
    assert_eq!(
        assign(&mut open_end, "w1").unwrap().start,
        StartState::Exact(StateOrigin::Checkpoint(Bound::Excluded(250)))
    );

    // A computation without state has nothing to record or replay.
    let mut independent = coordinator_without_state(&[(200, 249)]);
    plan(&mut independent, A, range(200, 299), default_split_range);
    assert_eq!(
        independent.record_checkpoint(&descriptor(), &checkpoint_after(249)),
        Err(CoordinatorError::Stateless)
    );
    assert_eq!(
        independent.plan_replay(part_id(250, 299)),
        Err(CoordinatorError::Stateless)
    );
    assert_eq!(
        assign(&mut independent, "w1").unwrap().start,
        StartState::Stateless
    );
}

#[test]
fn a_checkpoint_in_the_middle_of_a_key_is_not_the_state_before_the_next_key() {
    // The table holds [200, 249] and the part [250, 299] waits for state.
    let waiting = || {
        let mut coordinator =
            Coordinator::recover(stateful(None), 1, coverage(&[(200, 249)]), Some(1));
        plan(&mut coordinator, A, range(200, 299), default_split_range);
        assert_eq!(planned(&coordinator), vec![span(250, 299)]);
        assert_eq!(assign(&mut coordinator, "w1"), None);
        coordinator
    };

    // A checkpoint taken after the first of several steps of key 249: its
    // cursor stands at 249, yet the state lacks the remaining steps of 249.
    let mid_key = checkpoint_at(249, None);
    assert_eq!(mid_key.cursor.as_ref().map(|cursor| cursor.key), Some(249));
    let mut coordinator = waiting();
    let before = snapshot(&coordinator);
    assert_eq!(
        coordinator.record_checkpoint(&descriptor(), &mid_key),
        Err(CoordinatorError::CheckpointMidKey)
    );
    assert_eq!(snapshot(&coordinator), before);
    assert!(coordinator.state_boundaries().is_empty());
    // The part does not start from it and still has no origin for a replay.
    assert_eq!(assign(&mut coordinator, "w1"), None);
    assert_eq!(
        coordinator.parts_waiting_for_state(),
        vec![part_id(250, 299)]
    );
    assert_eq!(
        coordinator.plan_replay(part_id(250, 299)),
        Err(CoordinatorError::NoStateOrigin(part_id(250, 299)))
    );
    assert_eq!(coordinator.stats().assignments, 0);

    // With an earlier complete state the part runs, but only as a replay.
    record_checkpoint(&mut coordinator, 239);
    assert_eq!(assign(&mut coordinator, "w1"), None);
    assert_eq!(
        coordinator.plan_replay(part_id(250, 299)),
        Ok(StateOrigin::Checkpoint(Bound::Included(239)))
    );
    assert_eq!(
        assign(&mut coordinator, "w1").unwrap().start,
        StartState::Replay(StateOrigin::Checkpoint(Bound::Included(239)))
    );

    // The same cursor with the proof that key 249 is complete is the exact
    // state before 250.
    let complete = checkpoint_after(249);
    assert_eq!(complete.cursor, mid_key.cursor);
    let mut coordinator = waiting();
    coordinator
        .record_checkpoint(&descriptor(), &complete)
        .unwrap();
    assert_eq!(coordinator.state_boundaries(), &[Bound::Included(249)]);
    let assignment = assign(&mut coordinator, "w1").unwrap();
    assert_eq!(assignment.range, span(250, 299));
    assert_eq!(
        assignment.start,
        StartState::Exact(StateOrigin::Checkpoint(Bound::Included(249)))
    );

    // The proof does not come from the cursor. With no record in
    // [241, 249] the last step stands at 240, and the run that knows the
    // interval is empty still vouches for everything up to 249.
    let sparse = checkpoint_at(240, Some(Bound::Included(249)));
    let mut coordinator = waiting();
    coordinator
        .record_checkpoint(&descriptor(), &sparse)
        .unwrap();
    assert_eq!(
        assign(&mut coordinator, "w1").unwrap().start,
        StartState::Exact(StateOrigin::Checkpoint(Bound::Included(249)))
    );
    // The same cursor without the proof vouches for nothing past 240.
    let mut coordinator = waiting();
    coordinator
        .record_checkpoint(&descriptor(), &checkpoint_after(240))
        .unwrap();
    assert_eq!(assign(&mut coordinator, "w1"), None);
}

#[test]
fn the_remainder_of_a_partly_published_part_needs_state_too() {
    let mut coordinator = coordinator(&[], true);
    plan(&mut coordinator, A, range(0, 99), default_split_range);
    let first = assign(&mut coordinator, "w1").unwrap();
    publish(&mut coordinator, first.attempt, 0, 49);

    // The worker is lost; only [50, 99] is left to compute.
    assert_eq!(
        coordinator.handle_worker_failure(first.attempt),
        Ok(FailureOutcome::Replanned {
            retired: part_id(0, 99),
            new_parts: vec![part_id(50, 99)],
        })
    );
    // The accepted prefix, pending or committed, is output and not state.
    assert_eq!(assign(&mut coordinator, "w2"), None);
    commit(&mut coordinator, &[(0, 49)]);
    assert_eq!(assign(&mut coordinator, "w2"), None);
    assert_eq!(coordinator.parts_waiting_for_state(), vec![part_id(50, 99)]);

    // The driver allows a replay from the declared start of the history.
    let mut replaying = coordinator.clone();
    assert_eq!(
        replaying.plan_replay(part_id(50, 99)),
        Ok(StateOrigin::KnownStart(0))
    );
    let replayed = assign(&mut replaying, "w2").unwrap();
    assert_eq!(replayed.range, span(50, 99));
    assert_eq!(
        replayed.start,
        StartState::Replay(StateOrigin::KnownStart(0))
    );

    // A replay starts at the latest verified checkpoint before the part.
    let mut from_checkpoint = coordinator.clone();
    record_checkpoint(&mut from_checkpoint, 19);
    record_checkpoint(&mut from_checkpoint, 39);
    assert_eq!(
        from_checkpoint.plan_replay(part_id(50, 99)),
        Ok(StateOrigin::Checkpoint(Bound::Included(39)))
    );
    assert_eq!(
        assign(&mut from_checkpoint, "w2").unwrap().start,
        StartState::Replay(StateOrigin::Checkpoint(Bound::Included(39)))
    );

    // A checkpoint right before the part is exact and wins over a planned replay.
    let mut exact = coordinator.clone();
    exact.plan_replay(part_id(50, 99)).unwrap();
    record_checkpoint(&mut exact, 49);
    assert_eq!(
        assign(&mut exact, "w2").unwrap().start,
        StartState::Exact(StateOrigin::Checkpoint(Bound::Included(49)))
    );

    // A part that is retried whole starts again from its own start state.
    let mut retried = coordinator.clone();
    record_checkpoint(&mut retried, 49);
    let lost = assign(&mut retried, "w2").unwrap();
    assert_eq!(
        retried.handle_worker_failure(lost.attempt),
        Ok(FailureOutcome::RetrySamePart {
            part: part_id(50, 99)
        })
    );
    assert_eq!(assign(&mut retried, "w3").unwrap().start, lost.start);
}

#[test]
fn work_a_dependent_part_waits_for_is_kept_when_its_own_reader_leaves() {
    let mut coordinator = coordinator(&[], true);
    plan(&mut coordinator, A, range(0, 99), default_split_range);
    plan(&mut coordinator, B, range(100, 199), default_split_range);

    // B's part has no state to start from, so it needs A's part first.
    assert!(coordinator.cancel_request(A).released.is_empty());
    assert_eq!(planned(&coordinator), vec![span(0, 99), span(100, 199)]);

    // Once a checkpoint lets B's part start nobody needs the earlier part.
    record_checkpoint(&mut coordinator, 99);
    let released = coordinator.cancel_request(A).released;
    assert_eq!(released.cancelled_parts, vec![part_id(0, 99)]);
    assert_eq!(planned(&coordinator), vec![span(100, 199)]);
}

#[test]
fn twelve_independent_parts_run_on_three_workers() {
    let mut coordinator = coordinator(&[], false);
    plan(&mut coordinator, A, range(0, 1_199), split_by_100);
    assert_eq!(coordinator.parts().len(), 12);

    let mut retrieved = Vec::new();
    let mut rounds = 0;
    while !coordinator.is_idle() {
        rounds += 1;
        let mut batch = Vec::new();
        for name in ["w1", "w2", "w3", "w4"] {
            // The caller's limit of three concurrent parts holds the fourth worker back.
            if let Some(assignment) = coordinator.assign_next_part(&worker(name), 3).unwrap() {
                batch.push(assignment);
            }
        }
        assert_eq!(batch.len(), 3);
        let mut committed = Vec::new();
        for assignment in batch {
            let accepted = coordinator
                .accept_partial_publication(
                    assignment.attempt,
                    assignment.range.clone(),
                    files("x"),
                )
                .unwrap();
            committed.push(accepted.publication());
            retrieved.push(assignment.range);
        }
        let version = coordinator.table_version().unwrap() + 1;
        coordinator.confirm_commit(1, &committed, version).unwrap();
    }
    assert_eq!(rounds, 4);
    // Every part was retrieved exactly once, in key order.
    assert_eq!(
        retrieved,
        split_by_100(&range(0, 1_199))
            .iter()
            .map(|part| part.to_interval().unwrap())
            .collect::<Vec<_>>()
    );
    assert_eq!(coordinator.confirmed().intervals(), &[span(0, 1_199)]);
    assert_eq!(coordinator.stats().assignments, 12);
}

#[test]
fn four_ready_parts_of_six_are_published_together() {
    let mut coordinator = coordinator(&[], false);
    plan(&mut coordinator, A, range(0, 599), split_by_100);
    let assignments: Vec<Assignment<i64>> = (0..6)
        .map(|index| assign(&mut coordinator, &format!("w{index}")).unwrap())
        .collect();
    let ready: Vec<PublicationId> = [0, 2, 3, 5]
        .into_iter()
        .map(|index| {
            let assignment = &assignments[index];
            coordinator
                .accept_partial_publication(
                    assignment.attempt,
                    assignment.range.clone(),
                    files("x"),
                )
                .unwrap()
                .publication()
        })
        .collect();
    assert_eq!(ready, (0..4).map(publication).collect::<Vec<_>>());

    // A commit may only name accepted publications, each once, and the
    // table version must advance.
    assert_eq!(
        coordinator.confirm_commit(1, &[ready[0], publication(4)], 2),
        Err(CoordinatorError::UnknownPublication(publication(4)))
    );
    let of_a_later_generation = PublicationId {
        generation: 2,
        number: 0,
    };
    assert_eq!(
        coordinator.confirm_commit(1, &[of_a_later_generation], 2),
        Err(CoordinatorError::UnknownPublication(of_a_later_generation))
    );
    assert_eq!(
        coordinator.confirm_commit(1, &[ready[0], ready[0]], 2),
        Err(CoordinatorError::PublicationNamedTwice(ready[0]))
    );
    assert_eq!(
        coordinator.confirm_commit(1, &ready, 1),
        Err(CoordinatorError::VersionNotAdvanced {
            current: Some(1),
            offered: 1
        })
    );
    assert!(coordinator.confirmed().is_empty());
    assert_eq!(coordinator.pending_publications().len(), 4);

    // The four ready parts become visible in one step, before the other two.
    let outcome = coordinator.confirm_commit(1, &ready, 2).unwrap();
    assert_eq!(
        (outcome.completed, outcome.advanced, outcome.idle),
        (vec![], vec![A], false)
    );
    assert_eq!(
        coordinator.confirmed().intervals(),
        &[span(0, 99), span(200, 399), span(500, 599)]
    );
    assert_eq!(coordinator.table_version(), Some(2));
    assert_eq!(
        coordinator.readable_prefix(&range(0, 599)).unwrap(),
        Some(span(0, 99))
    );
    // A committed publication cannot be committed a second time.
    assert_eq!(
        coordinator.confirm_commit(1, &ready[..1], 3),
        Err(CoordinatorError::NotPending(ready[0]))
    );
    assert_eq!(coordinator.table_version(), Some(2));

    // A request between upload and commit of the rest starts no second retrieval.
    publish(&mut coordinator, assignments[1].attempt, 100, 199);
    assert_eq!(
        plan(&mut coordinator, B, range(100, 199), default_split_range),
        RequestDisposition::Joined
    );
    publish(&mut coordinator, assignments[4].attempt, 400, 499);
    assert_eq!(
        commit(&mut coordinator, &[(100, 199), (400, 499)]),
        (vec![A, B], vec![])
    );
    assert_eq!(coordinator.stats().assignments, 6);
}

#[test]
fn proven_empty_progress_is_coverage_and_is_reported_apart_from_rows() {
    let mut coordinator = coordinator(&[], false);
    plan(&mut coordinator, A, range(0, 99), default_split_range);
    let assignment = assign(&mut coordinator, "w1").unwrap();

    // The source has no record in [0, 49]; the worker proves it and goes on.
    assert_eq!(
        coordinator.accept_proven_empty(assignment.attempt, span(0, 49)),
        Ok(AcceptOutcome::Accepted {
            publication: publication(0),
            part_complete: false
        })
    );
    assert_eq!(
        coordinator.accept_proven_empty(assignment.attempt, span(0, 49)),
        Ok(AcceptOutcome::Duplicate {
            publication: publication(0)
        })
    );
    // The same span cannot be both empty and full of rows.
    assert_eq!(
        coordinator.accept_partial_publication(assignment.attempt, span(0, 49), files("x")),
        Err(CoordinatorError::ConflictingEvidence {
            sub_range: span(0, 49)
        })
    );
    publish(&mut coordinator, assignment.attempt, 50, 99);

    let evidence: Vec<&PublicationEvidence> = coordinator
        .pending_publications()
        .iter()
        .map(|publication| &publication.evidence)
        .collect();
    assert_eq!(evidence[0], &PublicationEvidence::ProvenEmpty);
    assert!(
        matches!(evidence[1], PublicationEvidence::Rows { files } if files[0].record_count == 50)
    );

    assert_eq!(
        commit(&mut coordinator, &[(0, 49), (50, 99)]),
        (vec![A], vec![])
    );
    assert_eq!(coordinator.confirmed().intervals(), &[span(0, 99)]);
}

#[test]
fn a_new_generation_fences_the_old_one_and_replans_from_the_table() {
    let mut coordinator = coordinator(&[], false);
    plan(&mut coordinator, A, range(0, 199), split_by_100);
    plan(&mut coordinator, B, range(100, 199), split_by_100);
    let first = assign(&mut coordinator, "w1").unwrap();
    let second = assign(&mut coordinator, "w2").unwrap();
    // [0, 99] was accepted but its commit never reached the table.
    publish(&mut coordinator, first.attempt, 0, 99);

    assert_eq!(
        coordinator
            .advance_generation(1, CoverageSet::new(), Some(1))
            .map(|_| ()),
        Err(CoordinatorError::GenerationNotAdvanced {
            current: 1,
            offered: 1
        })
    );

    // The table shows no coverage: an uploaded file outside the log proves nothing.
    let outcome = coordinator
        .advance_generation(2, CoverageSet::new(), Some(1))
        .unwrap();
    let fenced: Vec<AttemptId> = outcome
        .fenced_attempts
        .iter()
        .map(|attempt| attempt.id)
        .collect();
    assert_eq!(fenced, vec![second.attempt]);
    assert!(outcome.completed.is_empty() && !outcome.idle);
    // The renewed requests are planned again; the shared gap is still reserved once.
    assert_eq!(ranges(&outcome.split_requests), vec![range(0, 199)]);
    assert!(coordinator.pending_publications().is_empty());

    // Nothing of the old generation can write after the change.
    let stale = CoordinatorError::StaleGeneration {
        current: 2,
        offered: 1,
    };
    assert_eq!(
        coordinator.accept_partial_publication(second.attempt, span(100, 199), files("late")),
        Err(stale.clone())
    );
    assert_eq!(
        coordinator.accept_proven_empty(first.attempt, span(0, 99)),
        Err(stale.clone())
    );
    assert_eq!(
        coordinator.handle_worker_failure(second.attempt),
        Err(stale.clone())
    );
    assert_eq!(
        coordinator
            .confirm_commit(1, &[publication(0)], 2)
            .map(|_| ()),
        Err(stale)
    );
    assert!(coordinator.confirmed().is_empty());

    // The new generation assigns the work under its own attempts.
    coordinator
        .apply_split(
            token(&coordinator, &range(0, 199)),
            &split_by_100(&range(0, 199)),
        )
        .unwrap();
    let renewed = assign(&mut coordinator, "w3").unwrap();
    assert_eq!(
        renewed.attempt,
        AttemptId {
            generation: 2,
            attempt: 0
        }
    );
    assert_eq!(renewed.range, span(0, 99));
}

#[test]
fn a_publication_with_a_lost_reply_is_recognized_after_the_change() {
    let mut coordinator = coordinator(&[], false);
    plan(&mut coordinator, A, range(0, 199), split_by_100);
    plan(&mut coordinator, B, range(0, 99), split_by_100);
    let first = assign(&mut coordinator, "w1").unwrap();
    publish(&mut coordinator, first.attempt, 0, 99);

    // The commit of [0, 99] succeeded as version 2, but its reply was lost.
    let recovered: CoverageSet<i64> = [span(0, 99)].into_iter().collect();
    let outcome = coordinator
        .advance_generation(5, recovered, Some(2))
        .unwrap();
    assert_eq!(outcome.completed, vec![B]);
    assert_eq!(ranges(&outcome.split_requests), vec![range(100, 199)]);
    assert_eq!(
        (coordinator.generation(), coordinator.table_version()),
        (5, Some(2))
    );

    // When the table already holds everything, nothing is planned.
    let everything: CoverageSet<i64> = [span(0, 199)].into_iter().collect();
    let outcome = coordinator
        .advance_generation(6, everything, Some(3))
        .unwrap();
    assert_eq!(outcome.completed, vec![A]);
    assert!(outcome.split_requests.is_empty() && outcome.idle);
}

#[test]
fn a_late_split_answer_is_refused_by_its_token_in_the_same_generation() {
    let mut coordinator = coordinator(&[(0, 99)], false);
    let free = range(100, 199);
    let first = coordinator.submit_request(A, &range(0, 199)).unwrap();
    let old = first.split_requests[0].reservation;
    assert_eq!(
        old,
        ReservationId {
            generation: 1,
            number: 0
        }
    );

    // A leaves while `split_range` is still running: the reservation is released.
    let cancelled = coordinator.cancel_request(A);
    assert_eq!(
        cancelled.released.released_reservations,
        first.split_requests
    );
    assert!(cancelled.idle);

    // B asks for the same keys. The bounds repeat, the token does not.
    let second = coordinator.submit_request(B, &range(100, 199)).unwrap();
    assert_eq!(ranges(&second.split_requests), vec![free.clone()]);
    let current = second.split_requests[0].reservation;
    assert_eq!(
        current,
        ReservationId {
            generation: 1,
            number: 1
        }
    );

    // The answer computed for A's reservation arrives now. It has the right
    // bounds for B's reservation and must not be applied to it.
    let before = snapshot(&coordinator);
    assert_eq!(
        coordinator.apply_split(old, &split_by_100(&free)),
        Err(CoordinatorError::UnknownReservation(old))
    );
    // A late failure of the old call must not fail B either.
    assert_eq!(
        coordinator.fail_split(old, "the old call timed out"),
        Err(CoordinatorError::UnknownReservation(old))
    );
    assert_eq!(snapshot(&coordinator), before);
    assert_eq!(
        coordinator
            .active_requests()
            .map(|(request, _)| request)
            .collect::<Vec<_>>(),
        vec![B]
    );
    assert_eq!(assign(&mut coordinator, "w1"), None);

    // B's own answer is applied exactly once.
    let halves = [range(100, 149), range(150, 199)];
    assert!(matches!(
        coordinator.apply_split(current, &halves),
        Ok(SplitOutcome::Applied { .. })
    ));
    assert_eq!(planned(&coordinator), vec![span(100, 149), span(150, 199)]);
    assert_eq!(
        coordinator.apply_split(current, &halves),
        Err(CoordinatorError::UnknownReservation(current))
    );
}

#[test]
fn a_split_answer_of_an_old_generation_is_refused() {
    let mut coordinator = coordinator(&[], false);
    let free = range(0, 199);
    let first = coordinator.submit_request(A, &free).unwrap();
    let old = first.split_requests[0].reservation;

    // The generation changes while `split_range` runs. The request is renewed
    // and reserves the same bounds again, under the new generation.
    let outcome = coordinator
        .advance_generation(2, CoverageSet::new(), Some(1))
        .unwrap();
    assert_eq!(ranges(&outcome.split_requests), vec![free.clone()]);
    let renewed = outcome.split_requests[0].reservation;
    assert_eq!(
        renewed,
        ReservationId {
            generation: 2,
            number: 0
        }
    );
    // The numbers restart, so only the generation tells the two apart.
    assert_eq!((old.number, old.generation), (0, 1));

    let stale = CoordinatorError::StaleGeneration {
        current: 2,
        offered: 1,
    };
    let before = snapshot(&coordinator);
    assert_eq!(
        coordinator.apply_split(old, &split_by_100(&free)),
        Err(stale.clone())
    );
    assert_eq!(coordinator.fail_split(old, "old driver"), Err(stale));
    // A token of the current generation that was never issued is refused too.
    let unknown = ReservationId {
        generation: 2,
        number: 7,
    };
    assert_eq!(
        coordinator.apply_split(unknown, &split_by_100(&free)),
        Err(CoordinatorError::UnknownReservation(unknown))
    );
    assert_eq!(snapshot(&coordinator), before);
    assert!(coordinator.parts().is_empty());

    assert!(matches!(
        coordinator.apply_split(renewed, &split_by_100(&free)),
        Ok(SplitOutcome::Applied { .. })
    ));
    assert_eq!(planned(&coordinator), vec![span(0, 99), span(100, 199)]);
}

#[test]
fn a_commit_that_satisfies_the_last_reader_stops_the_work_nobody_needs() {
    let mut coordinator = coordinator(&[(0, 199)], false);
    // A asks for [200, 299]; one worker computes it as one part.
    plan(&mut coordinator, A, range(200, 299), default_split_range);
    let assignment = assign(&mut coordinator, "w1").unwrap();
    assert_eq!(assignment.range, span(200, 299));
    // B joins for the first half only, then A leaves.
    assert_eq!(
        plan(&mut coordinator, B, range(200, 249), default_split_range),
        RequestDisposition::Joined
    );
    let cancelled = coordinator.cancel_request(A);
    assert!(cancelled.released.is_empty() && !cancelled.idle);

    // The worker publishes B's half and goes on with the rest.
    assert_eq!(
        coordinator.accept_partial_publication(assignment.attempt, span(200, 249), files("a")),
        Ok(AcceptOutcome::Accepted {
            publication: publication(0),
            part_complete: false
        })
    );
    // While the half is not committed the worker is left alone.
    assert_eq!(coordinator.parts().len(), 1);

    // The commit completes B. Nobody wants [250, 299] any more, so the
    // commit itself names the attempt to stop and the coordinator is idle.
    let outcome = coordinator.confirm_commit(1, &[publication(0)], 2).unwrap();
    assert_eq!(outcome.completed, vec![B]);
    assert!(outcome.advanced.is_empty());
    assert_eq!(outcome.released.cancelled_parts, vec![part_id(200, 299)]);
    assert_eq!(
        outcome
            .released
            .stopped_attempts
            .iter()
            .map(|attempt| (attempt.id, attempt.worker.clone()))
            .collect::<Vec<_>>(),
        vec![(assignment.attempt, worker("w1"))]
    );
    assert!(outcome.idle && coordinator.is_idle());
    assert_eq!(coordinator.confirmed().intervals(), &[span(0, 249)]);

    // The stopped attempt can no longer publish.
    assert_eq!(
        coordinator.accept_partial_publication(assignment.attempt, span(250, 299), files("b")),
        Err(CoordinatorError::SupersededAttempt(assignment.attempt))
    );
}

#[test]
fn a_commit_keeps_the_work_other_readers_still_need() {
    let mut coordinator = coordinator(&[(0, 199)], false);
    plan(&mut coordinator, A, range(200, 299), default_split_range);
    let assignment = assign(&mut coordinator, "w1").unwrap();
    plan(&mut coordinator, B, range(200, 249), default_split_range);
    let half = publish(&mut coordinator, assignment.attempt, 200, 249);

    // A is still there: the commit completes B and the worker continues for A.
    let outcome = coordinator.confirm_commit(1, &[half], 2).unwrap();
    assert_eq!((outcome.completed, outcome.advanced), (vec![B], vec![A]));
    assert!(outcome.released.is_empty() && !outcome.idle);
    assert_eq!(coordinator.interests_of(assignment.part), vec![A]);

    // When A leaves after that, the rest of the part is released at once.
    let cancelled = coordinator.cancel_request(A);
    assert_eq!(cancelled.released.cancelled_parts, vec![part_id(200, 299)]);
    assert_eq!(cancelled.released.stopped_attempts.len(), 1);
    assert!(cancelled.idle);
}

#[test]
fn a_table_refresh_confirms_what_it_covers_and_retries_only_the_rest() {
    let mut coordinator = coordinator(&[(0, 199)], false);
    plan(&mut coordinator, A, range(200, 599), split_by_100);
    let first = assign(&mut coordinator, "w1").unwrap();
    let second = assign(&mut coordinator, "w2").unwrap();
    let third = assign(&mut coordinator, "w3").unwrap();
    assert_eq!(
        (&first.range, &second.range, &third.range),
        (&span(200, 299), &span(300, 399), &span(400, 499))
    );
    // w1 finished its part, w2 published the first half of its own.
    let whole = publish(&mut coordinator, first.attempt, 200, 299);
    let half = publish(&mut coordinator, second.attempt, 300, 349);

    // The commit of both did not answer. The driver reads the table again:
    // version 3 covers [0, 249]. Another writer put [200, 249] there, so the
    // file for [200, 299] can never be committed. Nothing is known yet about
    // [300, 349].
    let observed = coverage(&[(0, 249)]);

    // A refused reconciliation changes nothing.
    let before = snapshot(&coordinator);
    let refused = [
        (
            coordinator.reconcile_commit(2, &observed, 3, &[], &[whole]),
            CoordinatorError::StaleGeneration {
                current: 1,
                offered: 2,
            },
        ),
        (
            coordinator.reconcile_commit(1, &observed, 0, &[], &[whole]),
            CoordinatorError::TableVersionRegressed {
                current: 1,
                offered: 0,
            },
        ),
        (
            coordinator.reconcile_commit(1, &coverage(&[(0, 149)]), 3, &[], &[]),
            CoordinatorError::CoverageRegressed(span(150, 199)),
        ),
        // [200, 299] is not in the table, so it cannot be reported as committed.
        (
            coordinator.reconcile_commit(1, &observed, 3, &[whole], &[]),
            CoordinatorError::NotCovered(span(200, 299)),
        ),
        // Only publications this coordinator accepted can be named, each once.
        (
            coordinator.reconcile_commit(1, &observed, 3, &[], &[publication(2)]),
            CoordinatorError::UnknownPublication(publication(2)),
        ),
        (
            coordinator.reconcile_commit(1, &coverage(&[(0, 299)]), 3, &[whole], &[whole]),
            CoordinatorError::PublicationNamedTwice(whole),
        ),
    ];
    for (result, expected) in refused {
        assert_eq!(result.map(|_| ()), Err(expected));
    }
    assert_eq!(snapshot(&coordinator), before);

    let outcome = coordinator
        .reconcile_commit(1, &observed, 3, &[], &[whole])
        .unwrap();
    // The observed coverage is confirmed without a change of generation.
    assert_eq!(
        (coordinator.generation(), coordinator.table_version()),
        (1, Some(3))
    );
    assert_eq!(coordinator.confirmed().intervals(), &[span(0, 249)]);
    assert!(outcome.confirmed.is_empty() && outcome.superseded.is_empty());
    assert_eq!(outcome.rejected, vec![whole]);
    assert!(outcome.already_settled.is_empty());
    assert_eq!((&outcome.completed, &outcome.advanced), (&vec![], &vec![A]));
    // The publication nobody has ruled on stays pending and protected.
    assert_eq!(outcome.unresolved, vec![half]);
    assert_eq!(
        coordinator
            .pending_publications()
            .iter()
            .map(|publication| publication.sub_range.clone())
            .collect::<Vec<_>>(),
        vec![span(300, 349)]
    );
    // Only the remainder the table does not cover is free again.
    assert_eq!(ranges(&outcome.split_requests), vec![range(250, 299)]);
    assert!(outcome.whole_parts.is_empty());
    // Work the table did not touch goes on under the same attempts.
    assert!(outcome.released.is_empty() && !outcome.idle);
    assert_eq!(
        planned(&coordinator),
        vec![span(300, 399), span(400, 499), span(500, 599)]
    );
    assert_eq!(
        coordinator.accept_partial_publication(second.attempt, span(350, 399), files("c")),
        Ok(AcceptOutcome::Accepted {
            publication: publication(2),
            part_complete: true
        })
    );
    publish(&mut coordinator, third.attempt, 400, 499);
    // The rejected file cannot come back as a commit.
    assert_eq!(
        coordinator.confirm_commit(1, &[whole], 4).map(|_| ()),
        Err(CoordinatorError::NotPending(whole))
    );

    // The remainder is split and computed again in the same generation.
    let retry = outcome.split_requests[0].reservation;
    assert_eq!(retry.generation, 1);
    coordinator
        .apply_split(retry, &default_split_range(&range(250, 299)))
        .unwrap();
    let again = assign(&mut coordinator, "w1").unwrap();
    assert_eq!(again.range, span(250, 299));
    assert_eq!(again.attempt.generation, 1);
    assert_ne!(again.attempt, first.attempt);
    publish(&mut coordinator, again.attempt, 250, 299);
    assert_eq!(
        commit(
            &mut coordinator,
            &[(250, 299), (300, 349), (350, 399), (400, 499)]
        ),
        (vec![], vec![A])
    );
    assert_eq!(coordinator.confirmed().intervals(), &[span(0, 499)]);
    assert_eq!(coordinator.stats().reconciliations, 1);
}

#[test]
fn a_repeated_rejection_leaves_the_replacement_publication_alone() {
    let mut coordinator = coordinator(&[(0, 199)], false);
    plan(&mut coordinator, A, range(200, 299), default_split_range);
    let first = assign(&mut coordinator, "w1").unwrap();
    let original = publish(&mut coordinator, first.attempt, 200, 299);

    // The commit failed for good: the table stands at version 5 without
    // [200, 299], and the driver rejects the publication.
    let observed = coverage(&[(0, 199)]);
    let rejection = coordinator
        .reconcile_commit(1, &observed, 5, &[], &[original])
        .unwrap();
    assert_eq!(rejection.rejected, vec![original]);
    assert!(rejection.already_settled.is_empty() && rejection.unresolved.is_empty());
    assert_eq!(ranges(&rejection.split_requests), vec![range(200, 299)]);
    assert!(coordinator.pending_publications().is_empty());

    // The range is planned again and a new attempt publishes exactly the same keys.
    coordinator
        .apply_split(
            rejection.split_requests[0].reservation,
            &default_split_range(&range(200, 299)),
        )
        .unwrap();
    let second = assign(&mut coordinator, "w2").unwrap();
    assert_eq!(second.range, span(200, 299));
    assert_ne!(second.attempt, first.attempt);
    let replacement = publish(&mut coordinator, second.attempt, 200, 299);
    assert_ne!(replacement, original);
    let pending_before = coordinator.pending_publications().to_vec();
    assert_eq!(
        pending_before
            .iter()
            .map(|publication| (publication.id, publication.attempt))
            .collect::<Vec<_>>(),
        vec![(replacement, second.attempt)]
    );
    let assignments_before = coordinator.stats().assignments;

    // The rejection of the original is delivered again, at the same table
    // version. It names the original, so the replacement is not its business.
    for _ in 0..2 {
        let repeated = coordinator
            .reconcile_commit(1, &observed, 5, &[], &[original])
            .unwrap();
        assert_eq!(repeated.already_settled, vec![original]);
        assert!(repeated.rejected.is_empty() && repeated.confirmed.is_empty());
        assert!(repeated.superseded.is_empty());
        assert_eq!(repeated.unresolved, vec![replacement]);
        // Nothing is scheduled a second time.
        assert!(repeated.split_requests.is_empty() && repeated.whole_parts.is_empty());
        assert!(repeated.released.is_empty() && !repeated.idle);
        assert_eq!(
            coordinator.pending_publications(),
            pending_before.as_slice()
        );
        assert_eq!(coordinator.reservations().count(), 0);
        assert!(coordinator.parts().is_empty());
        assert_eq!(assign(&mut coordinator, "w3"), None);
    }
    assert_eq!(coordinator.stats().assignments, assignments_before);

    // The replacement is committed as if the repetition had never arrived.
    let outcome = coordinator.confirm_commit(1, &[replacement], 6).unwrap();
    assert_eq!(outcome.completed, vec![A]);
    assert!(outcome.idle);
    assert_eq!(coordinator.confirmed().intervals(), &[span(0, 299)]);

    // Later repetitions of either message change nothing either.
    let late = coordinator
        .reconcile_commit(1, &coverage(&[(0, 299)]), 6, &[replacement], &[original])
        .unwrap();
    assert_eq!(late.already_settled, vec![replacement, original]);
    assert!(late.confirmed.is_empty() && late.rejected.is_empty() && late.idle);
    assert_eq!(coordinator.confirmed().intervals(), &[span(0, 299)]);
}

#[test]
fn a_repeated_rejection_is_recognized_after_the_table_has_moved_on() {
    let mut coordinator = coordinator(&[(0, 199)], false);
    plan(&mut coordinator, A, range(200, 399), split_by_100);
    let first = assign(&mut coordinator, "w1").unwrap();
    let other = assign(&mut coordinator, "w2").unwrap();
    let original = publish(&mut coordinator, first.attempt, 200, 299);

    // Table version 5 does not hold the publication; the driver rejects it.
    let observed = coverage(&[(0, 199)]);
    let rejection = coordinator
        .reconcile_commit(1, &observed, 5, &[], &[original])
        .unwrap();
    coordinator
        .apply_split(
            rejection.split_requests[0].reservation,
            &default_split_range(&range(200, 299)),
        )
        .unwrap();
    let second = assign(&mut coordinator, "w1").unwrap();
    let replacement = publish(&mut coordinator, second.attempt, 200, 299);
    // An unrelated commit moves the table to version 6.
    let unrelated = publish(&mut coordinator, other.attempt, 300, 399);
    coordinator.confirm_commit(1, &[unrelated], 6).unwrap();

    // The very same message arrives again. It has nothing left to say.
    let before = snapshot(&coordinator);
    let repeated = coordinator
        .reconcile_commit(1, &observed, 5, &[], &[original])
        .unwrap();
    assert_eq!(repeated.already_settled, vec![original]);
    assert_eq!(repeated.unresolved, vec![replacement]);
    assert!(repeated.rejected.is_empty() && repeated.confirmed.is_empty());
    assert!(repeated.completed.is_empty() && repeated.advanced.is_empty());
    assert!(repeated.split_requests.is_empty() && repeated.whole_parts.is_empty());
    assert!(repeated.released.is_empty() && !repeated.idle);
    assert_eq!(snapshot(&coordinator), before);

    // An older table version is still refused whenever the message would
    // decide something: about a pending publication, alone or next to a
    // settled one, about coverage nobody confirmed, or about nothing named.
    let regressed = CoordinatorError::TableVersionRegressed {
        current: 6,
        offered: 5,
    };
    let more = coverage(&[(0, 299)]);
    let refused: [(&CoverageSet<i64>, &[PublicationId], &[PublicationId]); 5] = [
        (&observed, &[], &[replacement]),
        (&observed, &[], &[original, replacement]),
        (&more, &[replacement], &[original]),
        (&more, &[], &[original]),
        (&observed, &[], &[]),
    ];
    for (observed, committed, rejected) in refused {
        assert_eq!(
            coordinator
                .reconcile_commit(1, observed, 5, committed, rejected)
                .map(|_| ()),
            Err(regressed.clone())
        );
    }
    assert_eq!(snapshot(&coordinator), before);

    // The replacement is committed as if the repetition had never arrived.
    let outcome = coordinator.confirm_commit(1, &[replacement], 7).unwrap();
    assert_eq!(outcome.completed, vec![A]);
    assert_eq!(coordinator.confirmed().intervals(), &[span(0, 399)]);
}

#[test]
fn a_repeated_rejection_does_not_reach_into_a_new_generation() {
    let mut coordinator = coordinator(&[(0, 199)], false);
    plan(&mut coordinator, A, range(200, 299), default_split_range);
    let first = assign(&mut coordinator, "w1").unwrap();
    let original = publish(&mut coordinator, first.attempt, 200, 299);

    // A new generation takes over and accepts the same keys again. Its
    // first publication has the same number as the original, not the same identity.
    let renewed = coordinator
        .advance_generation(2, coverage(&[(0, 199)]), Some(5))
        .unwrap();
    coordinator
        .apply_split(
            renewed.split_requests[0].reservation,
            &default_split_range(&range(200, 299)),
        )
        .unwrap();
    let second = assign(&mut coordinator, "w2").unwrap();
    let replacement = publish(&mut coordinator, second.attempt, 200, 299);
    assert_eq!((original.number, replacement.number), (0, 0));
    assert_ne!(original, replacement);

    let repeated = coordinator
        .reconcile_commit(2, &coverage(&[(0, 199)]), 5, &[], &[original])
        .unwrap();
    assert_eq!(repeated.already_settled, vec![original]);
    assert_eq!(repeated.unresolved, vec![replacement]);
    assert!(repeated.split_requests.is_empty());
    assert_eq!(pending(&coordinator, 200, 299), replacement);
}

#[test]
fn a_table_refresh_withdraws_only_the_work_the_table_has_overtaken() {
    let mut coordinator = coordinator(&[(0, 199)], false);
    plan(&mut coordinator, A, range(200, 499), split_by_100);
    let reserved = coordinator.submit_request(B, &range(500, 699)).unwrap();
    let first = assign(&mut coordinator, "w1").unwrap();
    let second = assign(&mut coordinator, "w2").unwrap();
    let third = assign(&mut coordinator, "w3").unwrap();
    let whole = publish(&mut coordinator, first.attempt, 200, 299);
    let half = publish(&mut coordinator, second.attempt, 300, 349);

    // The table now holds [0, 299] from this coordinator's own file, plus
    // [300, 349], [400, 449] and [500, 549] from another writer.
    let observed = coverage(&[(0, 349), (400, 449), (500, 549)]);
    let outcome = coordinator
        .reconcile_commit(1, &observed, 5, &[whole], &[])
        .unwrap();
    assert_eq!(outcome.confirmed, vec![whole]);
    // [300, 349] is covered by somebody else's data; its own file is not in the table.
    assert_eq!(outcome.superseded, vec![half]);
    assert!(outcome.unresolved.is_empty() && coordinator.pending_publications().is_empty());
    assert_eq!(outcome.advanced, vec![A, B]);

    // w3 computes [400, 499], which the table has half overtaken: the attempt
    // is stopped and only [450, 499] is planned again. The reservation
    // [500, 699] is replaced by [550, 699] for the same reason.
    assert_eq!(outcome.released.cancelled_parts, vec![part_id(400, 499)]);
    assert_eq!(
        outcome
            .released
            .stopped_attempts
            .iter()
            .map(|attempt| attempt.id)
            .collect::<Vec<_>>(),
        vec![third.attempt]
    );
    assert_eq!(
        outcome.released.released_reservations,
        reserved.split_requests
    );
    assert_eq!(
        ranges(&outcome.split_requests),
        vec![range(450, 499), range(550, 699)]
    );
    // A late answer for the replaced reservation is refused by its token.
    let replaced = reserved.split_requests[0].reservation;
    assert_eq!(
        coordinator.apply_split(replaced, &split_by_100(&range(500, 699))),
        Err(CoordinatorError::UnknownReservation(replaced))
    );
    assert_eq!(
        coordinator.accept_partial_publication(third.attempt, span(450, 499), files("late")),
        Err(CoordinatorError::SupersededAttempt(third.attempt))
    );

    // w2's part is untouched by the new coverage and goes on.
    assert_eq!(planned(&coordinator), vec![span(300, 399)]);
    assert_eq!(
        coordinator.accept_partial_publication(second.attempt, span(350, 399), files("d")),
        Ok(AcceptOutcome::Accepted {
            publication: publication(2),
            part_complete: true
        })
    );

    // When the table already holds everything, the reconciliation ends the work.
    let everything = coverage(&[(0, 699)]);
    let done = coordinator
        .reconcile_commit(1, &everything, 6, &[publication(2)], &[])
        .unwrap();
    assert_eq!(done.confirmed, vec![publication(2)]);
    assert_eq!(done.completed, vec![A, B]);
    assert_eq!(done.released.released_reservations.len(), 2);
    assert!(done.split_requests.is_empty() && done.idle);
}

#[test]
fn one_live_shard_feeds_a_group_of_logical_partitions() {
    let partition = |name: &str| LogicalPartitionId(name.to_owned());
    let shard = |name: &str| ShardId(name.to_owned());
    let mut live: LiveAssignmentTable<i64> = LiveAssignmentTable::new(1);

    // One worker reads a whole group, for example all partitions of one connection.
    let group = live
        .assign_live(
            worker("w1"),
            shard("conn-1"),
            [partition("air"), partition("sea")],
        )
        .unwrap();
    assert_eq!(
        live.feeders(&partition("sea"))
            .map(|feeder| feeder.attempt)
            .collect::<Vec<_>>(),
        vec![group]
    );
    assert_eq!(
        live.assign_live(worker("w2"), shard("conn-2"), Vec::new()),
        Err(LiveAssignmentError::EmptyGroup)
    );

    // A shard has one active live assignment.
    assert_eq!(
        live.assign_live(worker("w2"), shard("conn-1"), [partition("sun")]),
        Err(LiveAssignmentError::ShardAlreadyAssigned {
            shard: shard("conn-1"),
            holder: group
        })
    );
    assert_eq!(live.feeders(&partition("sun")).count(), 0);
    let single = live
        .assign_live(worker("w2"), shard("conn-2"), [partition("sun")])
        .unwrap();
    assert_eq!(live.shards().len(), 2);

    assert_eq!(live.validate_report(group, 1, &partition("air")), Ok(()));
    assert_eq!(
        live.validate_report(group, 1, &partition("sun")),
        Err(LiveAssignmentError::PartitionNotCovered {
            attempt: group,
            partition: partition("sun")
        })
    );

    // Replacing the live worker refuses stale deliveries of the old one.
    let replacement = live.replace_live(group, worker("w3")).unwrap();
    assert_ne!(replacement, group);
    assert_eq!(
        live.validate_report(group, 1, &partition("air")),
        Err(LiveAssignmentError::SupersededAttempt(group))
    );
    // The replacement reads over a new connection: session 2.
    assert_eq!(
        live.validate_report(replacement, 1, &partition("air")),
        Err(LiveAssignmentError::StaleEpoch {
            current: 2,
            offered: 1
        })
    );
    assert_eq!(
        live.validate_report(replacement, 2, &partition("air")),
        Ok(())
    );

    // Releasing frees the shard for a new assignment.
    assert_eq!(live.release_live(single).unwrap().worker, worker("w2"));
    assert!(live
        .assign_live(worker("w4"), shard("conn-2"), [partition("sun")])
        .is_ok());

    // A new generation fences every assignment of the old one.
    assert_eq!(
        live.advance_generation(1).map(|_| ()),
        Err(LiveAssignmentError::GenerationNotAdvanced {
            current: 1,
            offered: 1
        })
    );
    assert_eq!(live.advance_generation(2).unwrap().len(), 2);
    assert_eq!(
        live.validate_report(replacement, 2, &partition("air")),
        Err(LiveAssignmentError::StaleGeneration {
            current: 2,
            offered: 1
        })
    );
    let renewed = live
        .assign_live(
            worker("w1"),
            shard("conn-1"),
            [partition("air"), partition("sea")],
        )
        .unwrap();
    assert_eq!(
        renewed,
        AttemptId {
            generation: 2,
            attempt: 0
        }
    );
}

#[test]
fn two_shards_feed_one_series_and_the_slower_one_holds_its_watermark() {
    let air = LogicalPartitionId("air".to_owned());
    let sea = LogicalPartitionId("sea".to_owned());
    let shard = |name: &str| ShardId(name.to_owned());
    let at = |key: i64, seq: u64| Some(EventPosition { key, seq });
    let mut live: LiveAssignmentTable<i64> = LiveAssignmentTable::new(1);

    // Two sockets deliver the same series; the first also carries another one.
    let fast = live
        .assign_live(worker("w1"), shard("socket-a"), [air.clone(), sea.clone()])
        .unwrap();
    let slow = live
        .assign_live(worker("w2"), shard("socket-b"), [air.clone()])
        .unwrap();
    assert_eq!(
        live.feeders(&air)
            .map(|feeder| feeder.shard.clone())
            .collect::<Vec<_>>(),
        vec![shard("socket-a"), shard("socket-b")]
    );
    assert_eq!(live.feeders(&sea).count(), 1);
    assert_eq!(live.series_watermark(&air), None);

    // Each shard has its own position and watermark. The series is complete
    // only up to the lowest watermark of the shards that feed it.
    live.record_progress(fast, 1, at(120, 3), Some(120))
        .unwrap();
    assert_eq!(live.series_watermark(&sea), Some(&120));
    // The second shard has not reported yet, so `air` has no watermark.
    assert_eq!(live.series_watermark(&air), None);
    live.record_progress(slow, 1, at(100, 0), Some(100))
        .unwrap();
    assert_eq!(live.series_watermark(&air), Some(&100));
    live.record_progress(fast, 1, at(150, 0), Some(150))
        .unwrap();
    assert_eq!(live.series_watermark(&air), Some(&100));
    assert_eq!(live.series_watermark(&sea), Some(&150));

    // The slow socket drops and reconnects: its next session begins. The
    // other shard keeps its session, and the series watermark stays put.
    assert_eq!(live.reconnect(slow), Ok(2));
    let recovering = live.shard(&shard("socket-b")).unwrap();
    assert_eq!(
        (recovering.epoch, recovering.position, recovering.watermark),
        (2, None, Some(100))
    );
    assert_eq!(live.shard(&shard("socket-a")).unwrap().epoch, 1);
    assert_eq!(live.series_watermark(&air), Some(&100));

    // What the old session still sends is refused.
    let stale = LiveAssignmentError::StaleEpoch {
        current: 2,
        offered: 1,
    };
    assert_eq!(
        live.record_progress(slow, 1, at(101, 0), Some(101)),
        Err(stale.clone())
    );
    assert_eq!(live.validate_report(slow, 1, &air), Err(stale));
    assert_eq!(live.validate_report(slow, 2, &air), Ok(()));
    assert_eq!(
        live.validate_report(slow, 2, &sea),
        Err(LiveAssignmentError::PartitionNotCovered {
            attempt: slow,
            partition: sea.clone()
        })
    );

    // The new session resumes from the last safe position, which may be
    // before the watermark. Inside a session nothing moves back.
    live.record_progress(slow, 2, at(90, 0), None).unwrap();
    assert_eq!(
        live.record_progress(slow, 2, at(80, 0), None),
        Err(LiveAssignmentError::PositionRegressed)
    );
    assert_eq!(
        live.record_progress(slow, 2, None, Some(95)),
        Err(LiveAssignmentError::WatermarkRegressed)
    );
    let recovering = live.shard(&shard("socket-b")).unwrap();
    assert_eq!(
        (recovering.position, recovering.watermark),
        (at(90, 0), Some(100))
    );
    assert_eq!(live.series_watermark(&air), Some(&100));

    // The slow shard catches up and overtakes: the series watermark advances
    // to the other shard's, which is now the lowest.
    live.record_progress(slow, 2, at(160, 1), Some(160))
        .unwrap();
    assert_eq!(live.series_watermark(&air), Some(&150));
    live.record_progress(fast, 1, at(170, 0), Some(170))
        .unwrap();
    assert_eq!(live.series_watermark(&air), Some(&160));
    assert_eq!(live.series_watermark(&sea), Some(&170));

    // Moving a shard to another worker starts a session too and keeps the watermark.
    let moved = live.replace_live(slow, worker("w3")).unwrap();
    let replaced = live.shard(&shard("socket-b")).unwrap();
    assert_eq!(
        (
            replaced.attempt,
            replaced.epoch,
            replaced.position,
            replaced.watermark
        ),
        (moved, 3, None, Some(160))
    );
    assert_eq!(
        live.record_progress(slow, 2, at(161, 0), Some(161)),
        Err(LiveAssignmentError::SupersededAttempt(slow))
    );

    // A released shard no longer holds the series back.
    live.release_live(moved).unwrap();
    assert_eq!(live.series_watermark(&air), Some(&170));
    live.release_live(fast).unwrap();
    assert_eq!(live.series_watermark(&air), None);
}
