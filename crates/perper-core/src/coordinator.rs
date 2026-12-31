//! The driver-side state machine that turns requests into shared, parallel
//! backfill work (spec §4.3–§4.5, §5.2).
//!
//! One [`Coordinator`] serves one logical partition of one compatible
//! computation. It is plain synchronous state: every method is a short
//! decision without waiting, so the driver that owns it stays free to accept
//! requests while planning, workers and storage take their time.
//!
//! Three concepts are kept apart:
//!
//! - the *logical partition* ([`LogicalPartitionId`]) scopes keys and coverage;
//! - a *part* ([`PartId`]) is one output span that `split_range` produced and
//!   that one worker computes at a time;
//! - a *physical partition* ([`PhysicalPartitionId`]) is where a published
//!   file is stored, reported in [`FileMeta`].
//!
//! Every key of the partition is in exactly one of these states: confirmed
//! (committed to the table), pending (accepted from a worker and waiting for
//! the commit), reserved (waiting for `split_range`), unfinished work of a
//! planned part, or free. A request only ever reserves free keys, which is
//! what makes concurrent readers share one computation.
//!
//! Answers that arrive later than the decision they belong to are refused by
//! identity, never by coincidence of bounds: a split answer names its
//! [`ReservationId`], a worker report names its [`AttemptId`], and both carry
//! the generation that issued them.
//!
//! A method that returns `Err` leaves the state unchanged.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::identity::{
    AttemptId, Digest, LogicalPartitionId, LogicalStreamId, PartId, PhysicalPartitionId,
};
use crate::interval::{
    validate_split_range, Bound, ClosedRange, CoverageSet, Interval, IntervalError, SplitError,
    StreamKey,
};
use crate::operator::{
    CheckpointBoundary, EventPosition, OperatorDescriptor, RestoreError, RestoreTarget,
};

/// The client-chosen identifier of one request. Repeating a request with the
/// same identifier adds no interest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestId(pub u128);

/// The identifier of one worker instance.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkerId(pub String);

/// The identity of one reservation: one free remainder waiting for one
/// `split_range` answer.
///
/// Numbers grow inside a generation and are never reused, so an answer for a
/// reservation that was released is refused even when a later reservation
/// has exactly the same bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReservationId {
    /// The coordinator generation that made the reservation.
    pub generation: u64,
    /// The number of the reservation inside that generation.
    pub number: u64,
}

/// The identity of one accepted publication: one sub-range accepted from one
/// attempt.
///
/// Numbers grow inside a generation and are never reused. Commits and
/// rejections name publications by this identity, so a message about an
/// earlier publication can never be taken for a later one, not even when
/// both cover exactly the same keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PublicationId {
    /// The coordinator generation that accepted the publication.
    pub generation: u64,
    /// The number of the publication inside that generation.
    pub number: u64,
}

/// One free remainder the driver must split.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitRequest<K> {
    /// The token the answer must carry.
    pub reservation: ReservationId,
    /// The free remainder handed to `split_range`.
    pub free_range: ClosedRange<K>,
}

/// The description of one uploaded file, as the worker reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileMeta {
    /// The path of the file inside the table.
    pub path: String,
    /// The physical partition the file is stored in.
    pub physical_partition: PhysicalPartitionId,
    /// The actual size of the file.
    pub size_bytes: u64,
    /// How many records the file holds.
    pub record_count: u64,
}

/// What proves that a sub-range is complete.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublicationEvidence {
    /// The records of the sub-range are in these files.
    Rows {
        /// The uploaded files.
        files: Vec<FileMeta>,
    },
    /// The worker proved that the source has no record in the sub-range.
    ProvenEmpty,
}

/// What the state of a stateful computation is bound to.
///
/// Published output proves nothing about accumulated state: a part may start
/// only from state that was verified against this contract, or from the
/// declared start of the history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateContract<K> {
    /// The code, state layout and parameters a checkpoint must match.
    pub operator: OperatorDescriptor,
    /// The stream and version of every input, keyed by role.
    pub inputs: BTreeMap<String, (LogicalStreamId, u64)>,
    /// The first key that can hold a record of any input, when it is known.
    /// Nothing precedes it, so the initial state is exact for a part that
    /// starts at or before this key.
    pub known_start: Option<K>,
}

/// What a coordinator is responsible for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoordinatorConfig<K> {
    /// The digest of the compatible computation; part identifiers derive from it.
    pub scope: Digest,
    /// The logical partition the coordinator serves.
    pub partition: LogicalPartitionId,
    /// `None` when every part can be computed on its own. Otherwise a part
    /// needs the state at the end of everything before it, and the contract
    /// says which state counts.
    pub prior_state: Option<StateContract<K>>,
}

/// Where the state of a stateful part comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StateOrigin<K> {
    /// The initial state, exact up to the declared first key of the history.
    KnownStart(K),
    /// A verified checkpoint that has consumed everything up to this bound.
    Checkpoint(Bound<K>),
}

/// The state a worker starts a part with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartState<K> {
    /// The computation keeps no state between parts.
    Stateless,
    /// The state at the origin is exactly the state right before the part.
    Exact(StateOrigin<K>),
    /// The worker rebuilds the state by re-reading the inputs from the origin
    /// up to the part. It publishes nothing for that stretch.
    Replay(StateOrigin<K>),
}

/// A worker that currently computes a part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveAttempt {
    /// The attempt the worker was given.
    pub id: AttemptId,
    /// The worker.
    pub worker: WorkerId,
}

/// One planned output span.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartState<K> {
    /// The stable identifier, derived from the computation and the span.
    pub id: PartId,
    /// The output span.
    pub range: Interval<K>,
    /// The sub-ranges already accepted from the current or an earlier attempt.
    pub accepted: CoverageSet<K>,
    /// The replay the driver allowed for the part, see [`Coordinator::plan_replay`].
    pub planned_replay: Option<StateOrigin<K>>,
    /// The worker computing the part, if any.
    pub attempt: Option<ActiveAttempt>,
    /// The start state that worker was given.
    pub assigned_start: Option<StartState<K>>,
}

impl<K: StreamKey> PartState<K> {
    /// The sub-ranges of the part nobody has delivered yet, in key order.
    pub fn unfinished(&self) -> Vec<Interval<K>> {
        self.accepted.uncovered_within(&self.range)
    }
}

/// A sub-range accepted from a worker and not yet committed to the table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingPublication<K> {
    /// The identity commits and rejections name the publication by.
    pub id: PublicationId,
    /// The part the sub-range belongs to.
    pub part: PartId,
    /// The attempt that produced it.
    pub attempt: AttemptId,
    /// The exact sub-range.
    pub sub_range: Interval<K>,
    /// What proves the sub-range complete.
    pub evidence: PublicationEvidence,
}

/// Why a coordinator call was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoordinatorError<K> {
    /// The requested range is invalid.
    Interval(IntervalError<K>),
    /// The request identifier is already in use for a different range.
    RequestIdConflict {
        /// The reused identifier.
        request: RequestId,
        /// The range the identifier stands for.
        existing: Interval<K>,
    },
    /// No reservation with this token waits for a split.
    UnknownReservation(ReservationId),
    /// The part is not planned.
    UnknownPart(PartId),
    /// The call carries a generation other than the current one.
    StaleGeneration {
        /// The current generation.
        current: u64,
        /// The generation of the call.
        offered: u64,
    },
    /// The attempt is not the active attempt of any part.
    SupersededAttempt(AttemptId),
    /// The reported sub-range reaches outside the part of the attempt.
    OutsidePart {
        /// The part of the attempt.
        part: PartId,
        /// The span of that part.
        part_range: Interval<K>,
        /// The reported sub-range.
        sub_range: Interval<K>,
    },
    /// The reported sub-range overlaps one that is already accepted.
    OverlapsAccepted {
        /// The part of the attempt.
        part: PartId,
        /// The reported sub-range.
        sub_range: Interval<K>,
    },
    /// The same attempt reported the same sub-range with different evidence.
    ConflictingEvidence {
        /// The reported sub-range.
        sub_range: Interval<K>,
    },
    /// A publication of records names no file.
    NoFiles,
    /// A commit names a publication that is no longer pending: it was
    /// confirmed, rejected or superseded before.
    NotPending(PublicationId),
    /// The coordinator never accepted a publication with this identity.
    UnknownPublication(PublicationId),
    /// A publication is named twice in one call.
    PublicationNamedTwice(PublicationId),
    /// A publication reported as committed is not covered by the observed table.
    NotCovered(Interval<K>),
    /// The table version of a commit does not exceed the known one.
    VersionNotAdvanced {
        /// The known table version.
        current: Option<u64>,
        /// The version of the commit.
        offered: u64,
    },
    /// The observed table version is older than the known one.
    TableVersionRegressed {
        /// The known table version.
        current: u64,
        /// The observed version.
        offered: u64,
    },
    /// The observed table no longer covers keys that were confirmed.
    CoverageRegressed(Interval<K>),
    /// The new generation does not exceed the current one.
    GenerationNotAdvanced {
        /// The current generation.
        current: u64,
        /// The offered generation.
        offered: u64,
    },
    /// The attempt counter of this generation is exhausted.
    AttemptCounterExhausted,
    /// The reservation counter of this generation is exhausted.
    ReservationCounterExhausted,
    /// The publication counter of this generation is exhausted.
    PublicationCounterExhausted,
    /// The computation keeps no state between parts, so it has no state to record or replay.
    Stateless,
    /// The checkpoint does not match the state contract of the computation.
    IncompatibleState(RestoreError),
    /// The checkpoint has already carried out a step beyond the bound it is offered for.
    CheckpointPastBoundary,
    /// The checkpoint was taken in the middle of a key: it names no bound up
    /// to which its state is complete.
    CheckpointMidKey,
    /// No verified state lies at or before the part, so a replay has nowhere to start.
    NoStateOrigin(PartId),
}

impl<K: fmt::Debug> fmt::Display for CoordinatorError<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Interval(error) => write!(f, "{error}"),
            Self::RequestIdConflict { request, existing } => {
                write!(f, "request {} already stands for {existing}", request.0)
            }
            Self::UnknownReservation(reservation) => write!(
                f,
                "no reservation {}.{} waits for a split",
                reservation.generation, reservation.number
            ),
            Self::UnknownPart(part) => write!(f, "part {} is not planned", part.0),
            Self::StaleGeneration { current, offered } => {
                write!(
                    f,
                    "generation {offered} is not the current generation {current}"
                )
            }
            Self::SupersededAttempt(attempt) => {
                write!(
                    f,
                    "attempt {}.{} is not active",
                    attempt.generation, attempt.attempt
                )
            }
            Self::OutsidePart {
                part,
                part_range,
                sub_range,
            } => {
                write!(f, "{sub_range} is outside part {} {part_range}", part.0)
            }
            Self::OverlapsAccepted { part, sub_range } => {
                write!(f, "{sub_range} overlaps accepted work of part {}", part.0)
            }
            Self::ConflictingEvidence { sub_range } => {
                write!(f, "{sub_range} was reported twice with different content")
            }
            Self::NoFiles => write!(f, "a publication of records names no file"),
            Self::NotPending(publication) => write!(
                f,
                "publication {}.{} is no longer pending",
                publication.generation, publication.number
            ),
            Self::UnknownPublication(publication) => write!(
                f,
                "publication {}.{} was never accepted",
                publication.generation, publication.number
            ),
            Self::PublicationNamedTwice(publication) => write!(
                f,
                "publication {}.{} is named twice",
                publication.generation, publication.number
            ),
            Self::NotCovered(interval) => {
                write!(f, "{interval} is not covered by the observed table")
            }
            Self::VersionNotAdvanced { current, offered } => {
                write!(f, "table version {offered} does not exceed {current:?}")
            }
            Self::TableVersionRegressed { current, offered } => {
                write!(f, "table version {offered} is older than {current}")
            }
            Self::CoverageRegressed(interval) => {
                write!(f, "the observed table no longer covers {interval}")
            }
            Self::GenerationNotAdvanced { current, offered } => {
                write!(f, "generation {offered} does not exceed {current}")
            }
            Self::AttemptCounterExhausted => write!(f, "the attempt counter is exhausted"),
            Self::ReservationCounterExhausted => {
                write!(f, "the reservation counter is exhausted")
            }
            Self::PublicationCounterExhausted => {
                write!(f, "the publication counter is exhausted")
            }
            Self::Stateless => write!(f, "the computation keeps no state between parts"),
            Self::IncompatibleState(error) => write!(f, "{error}"),
            Self::CheckpointPastBoundary => {
                write!(f, "the checkpoint is past the bound it is offered for")
            }
            Self::CheckpointMidKey => {
                write!(f, "the checkpoint was taken in the middle of a key")
            }
            Self::NoStateOrigin(part) => {
                write!(f, "no verified state lies before part {}", part.0)
            }
        }
    }
}

impl<K: fmt::Debug> std::error::Error for CoordinatorError<K> {}

/// How a request relates to the work that exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestDisposition {
    /// The whole range is confirmed; nothing was registered.
    Covered,
    /// Every missing key is already reserved or planned; the request shares that work.
    Joined,
    /// New free remainders were reserved for the request.
    Reserved,
    /// The same request was submitted before; no interest was added.
    Duplicate,
}

/// The result of submitting a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmitOutcome<K> {
    /// How the request relates to existing work.
    pub disposition: RequestDisposition,
    /// The new free remainders. The driver calls `split_range` once for each
    /// and answers with [`Coordinator::apply_split`] or [`Coordinator::fail_split`].
    pub split_requests: Vec<SplitRequest<K>>,
    /// New remainders without inclusive bounds; they were planned as whole parts.
    pub whole_parts: Vec<PartId>,
}

/// Work that stopped being needed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Released<K> {
    /// Parts removed from the plan.
    pub cancelled_parts: Vec<PartId>,
    /// Attempts the driver must stop at a safe boundary.
    pub stopped_attempts: Vec<ActiveAttempt>,
    /// Reservations dropped before their split arrived. A late answer for
    /// one of them is refused.
    pub released_reservations: Vec<SplitRequest<K>>,
}

impl<K> Released<K> {
    fn nothing() -> Self {
        Self {
            cancelled_parts: Vec::new(),
            stopped_attempts: Vec::new(),
            released_reservations: Vec::new(),
        }
    }

    fn absorb(&mut self, other: Self) {
        self.cancelled_parts.extend(other.cancelled_parts);
        self.stopped_attempts.extend(other.stopped_attempts);
        self.released_reservations
            .extend(other.released_reservations);
    }

    /// Whether nothing was released.
    pub fn is_empty(&self) -> bool {
        self.cancelled_parts.is_empty()
            && self.stopped_attempts.is_empty()
            && self.released_reservations.is_empty()
    }
}

/// Why a free remainder could not be split.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SplitFailure<K> {
    /// `split_range` returned an answer that breaks the contract.
    Invalid(SplitError<K>),
    /// `split_range` itself failed.
    MethodFailed(String),
}

/// What the waiting readers are told when a split is rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitRejection<K> {
    /// The reservation the split was for.
    pub reservation: ReservationId,
    /// The free remainder of that reservation.
    pub free_range: ClosedRange<K>,
    /// The reason.
    pub failure: SplitFailure<K>,
    /// The requests that needed the remainder. They have been failed and removed.
    pub affected_requests: Vec<RequestId>,
    /// Other work that only those requests needed.
    pub released: Released<K>,
}

/// The result of answering a split request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SplitOutcome<K> {
    /// The parts replaced the reservation in one step.
    Applied {
        /// The planned parts, in key order.
        parts: Vec<PartId>,
        /// Parts no remaining request needs; they were dropped again.
        released: Released<K>,
    },
    /// The answer was invalid; the reservation is released and no work started.
    Rejected(SplitRejection<K>),
}

/// One part handed to a worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assignment<K> {
    /// The part.
    pub part: PartId,
    /// The generation and attempt number the worker must report with.
    pub attempt: AttemptId,
    /// The output span.
    pub range: Interval<K>,
    /// The worker.
    pub worker: WorkerId,
    /// The state the worker starts with.
    pub start: StartState<K>,
    /// Whether the worker already holds this assignment. A repeated delivery
    /// must not start a second retrieval.
    pub redelivered: bool,
}

/// The result of accepting a report from a worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AcceptOutcome {
    /// The sub-range now waits for its commit.
    Accepted {
        /// The identity the commit or rejection must name.
        publication: PublicationId,
        /// Whether the whole part is accepted, which frees the worker.
        part_complete: bool,
    },
    /// The same report was accepted before and still waits for its commit.
    Duplicate {
        /// The identity the first report was given.
        publication: PublicationId,
    },
}

impl AcceptOutcome {
    /// The identity of the publication the report stands for.
    pub fn publication(&self) -> PublicationId {
        match self {
            Self::Accepted { publication, .. } | Self::Duplicate { publication } => *publication,
        }
    }
}

/// The result of a confirmed commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitOutcome<K> {
    /// Requests whose whole range is now confirmed. They have been removed.
    pub completed: Vec<RequestId>,
    /// Requests that can read further than before but are not complete.
    pub advanced: Vec<RequestId>,
    /// Work only the completed requests needed. The driver stops these
    /// attempts; without it a worker would run on for nobody.
    pub released: Released<K>,
    /// Whether no request, work or pending publication remains.
    pub idle: bool,
}

/// The result of reconciling with the table after a commit of unknown outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReconcileOutcome<K> {
    /// Pending publications the driver reported as committed; the table covers them.
    pub confirmed: Vec<PublicationId>,
    /// Pending publications the driver reported as rejected. Their files
    /// will never be committed.
    pub rejected: Vec<PublicationId>,
    /// Pending publications the table covers with somebody else's data.
    /// Their own files are not part of the table.
    pub superseded: Vec<PublicationId>,
    /// Pending publications that are neither covered nor rejected. They stay
    /// protected: nobody else is given their keys.
    pub unresolved: Vec<PublicationId>,
    /// Named publications that were settled before this call, e.g. by the
    /// first delivery of the same message. Naming them changed nothing.
    pub already_settled: Vec<PublicationId>,
    /// Requests whose whole range is now confirmed. They have been removed.
    pub completed: Vec<RequestId>,
    /// Requests that can read further than before but are not complete.
    pub advanced: Vec<RequestId>,
    /// Work the table made unnecessary, and work nobody needs any more.
    pub released: Released<K>,
    /// The uncommitted remainders that are free again and still wanted, to be split.
    pub split_requests: Vec<SplitRequest<K>>,
    /// Such remainders without inclusive bounds, planned as whole parts.
    pub whole_parts: Vec<PartId>,
    /// Whether no request, work or pending publication remains.
    pub idle: bool,
}

/// The result of withdrawing an attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FailureOutcome {
    /// Nothing of the part was accepted: the same part and bounds get a new attempt.
    RetrySamePart {
        /// The part.
        part: PartId,
    },
    /// Some of the part was accepted: only the remainder is planned, under new identifiers.
    Replanned {
        /// The part that no longer exists.
        retired: PartId,
        /// The parts for the remaining sub-ranges, in key order.
        new_parts: Vec<PartId>,
    },
}

/// The result of cancelling a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CancelOutcome<K> {
    /// Whether the request was registered.
    pub known: bool,
    /// The work only this request needed.
    pub released: Released<K>,
    /// Whether no request, work or pending publication remains.
    pub idle: bool,
}

/// The result of a change of coordinator generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenerationOutcome<K> {
    /// The attempts of the old generation; their reports are no longer accepted.
    pub fenced_attempts: Vec<ActiveAttempt>,
    /// Requests the recovered coverage already satisfies. They have been removed.
    pub completed: Vec<RequestId>,
    /// The free remainders of the renewed requests, to be split.
    pub split_requests: Vec<SplitRequest<K>>,
    /// Remainders without inclusive bounds, planned as whole parts.
    pub whole_parts: Vec<PartId>,
    /// Whether no request, work or pending publication remains.
    pub idle: bool,
}

/// Counters that tell clients, plans, assignments and publications apart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoordinatorStats {
    /// Free remainders handed to `split_range`.
    pub split_requests: u64,
    /// Parts planned.
    pub parts_planned: u64,
    /// New attempts handed to workers; each one is a `_retrieve_range` call.
    pub assignments: u64,
    /// Repeated deliveries of an assignment a worker already holds.
    pub redeliveries: u64,
    /// Sub-ranges accepted for publication.
    pub accepted_publications: u64,
    /// Repeated reports recognized as already accepted.
    pub duplicate_reports: u64,
    /// Reports refused, for example from an old attempt or generation.
    pub rejected_reports: u64,
    /// Parts given back for a new attempt with the same bounds.
    pub retries: u64,
    /// Parts replaced by their unfinished remainder.
    pub replans: u64,
    /// Commits confirmed.
    pub commits: u64,
    /// Reconciliations with the observed table.
    pub reconciliations: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Reservation<K> {
    request: SplitRequest<K>,
    interval: Interval<K>,
}

/// The state machine for one logical partition of one compatible computation.
#[derive(Clone, Debug)]
pub struct Coordinator<K> {
    config: CoordinatorConfig<K>,
    generation: u64,
    table_version: Option<u64>,
    confirmed: CoverageSet<K>,
    /// The verified ends of accumulated state.
    state_boundaries: Vec<Bound<K>>,
    reservations: Vec<Reservation<K>>,
    /// Sorted by start; their unfinished sub-ranges are pairwise disjoint.
    parts: Vec<PartState<K>>,
    pending: Vec<PendingPublication<K>>,
    requests: BTreeMap<RequestId, Interval<K>>,
    next_attempt: u64,
    next_reservation: u64,
    next_publication: u64,
    stats: CoordinatorStats,
}

impl<K: StreamKey> Coordinator<K> {
    /// A coordinator of generation 1 for a table without confirmed data.
    pub fn new(config: CoordinatorConfig<K>) -> Self {
        Self::recover(config, 1, CoverageSet::new(), None)
    }

    /// A coordinator that starts from the coverage and version read from the table.
    pub fn recover(
        config: CoordinatorConfig<K>,
        generation: u64,
        confirmed: CoverageSet<K>,
        table_version: Option<u64>,
    ) -> Self {
        Self {
            config,
            generation,
            table_version,
            confirmed,
            state_boundaries: Vec::new(),
            reservations: Vec::new(),
            parts: Vec::new(),
            pending: Vec::new(),
            requests: BTreeMap::new(),
            next_attempt: 0,
            next_reservation: 0,
            next_publication: 0,
            stats: CoordinatorStats::default(),
        }
    }

    /// Registers a request for `range` and reserves every free remainder.
    ///
    /// Covered keys are subtracted, keys that are already reserved or planned
    /// are shared, and each maximal free remainder is reserved before any
    /// planning or worker is awaited. A reversed range is rejected before
    /// coverage is consulted.
    pub fn submit_request(
        &mut self,
        request: RequestId,
        range: &ClosedRange<K>,
    ) -> Result<SubmitOutcome<K>, CoordinatorError<K>> {
        let interval = range.to_interval().map_err(CoordinatorError::Interval)?;
        let mut outcome = SubmitOutcome {
            disposition: RequestDisposition::Duplicate,
            split_requests: Vec::new(),
            whole_parts: Vec::new(),
        };
        if let Some(existing) = self.requests.get(&request) {
            if *existing != interval {
                return Err(CoordinatorError::RequestIdConflict {
                    request,
                    existing: existing.clone(),
                });
            }
            return Ok(outcome);
        }
        if self.confirmed.covers(&interval) {
            outcome.disposition = RequestDisposition::Covered;
            return Ok(outcome);
        }
        self.plan_free_remainders(
            &interval,
            &mut outcome.split_requests,
            &mut outcome.whole_parts,
        )?;
        outcome.disposition = if outcome.split_requests.is_empty() && outcome.whole_parts.is_empty()
        {
            RequestDisposition::Joined
        } else {
            RequestDisposition::Reserved
        };
        self.requests.insert(request, interval);
        Ok(outcome)
    }

    /// Replaces a reservation by the parts `split_range` returned for it.
    ///
    /// The answer must name the reservation it was computed for. An answer
    /// of another generation, or for a reservation that was released in the
    /// meantime, is refused even when a current reservation has the same
    /// bounds. The whole answer is validated before the first assignment for
    /// the gap. An invalid answer releases the reservation, fails the
    /// requests that needed it and leaves no started work and no coverage
    /// behind.
    pub fn apply_split(
        &mut self,
        reservation: ReservationId,
        parts: &[ClosedRange<K>],
    ) -> Result<SplitOutcome<K>, CoordinatorError<K>> {
        let index = self.reservation_index(reservation)?;
        let Some(free_range) = self
            .reservations
            .get(index)
            .map(|held| held.request.free_range.clone())
        else {
            return Err(CoordinatorError::UnknownReservation(reservation));
        };
        let spans = validate_split_range(&free_range, parts).and_then(|()| {
            parts
                .iter()
                .map(|part| part.to_interval().map_err(SplitError::InvalidFreeRange))
                .collect::<Result<Vec<_>, _>>()
        });
        let spans = match spans {
            Ok(spans) => spans,
            Err(error) => {
                let rejection = self.reject_split(index, SplitFailure::Invalid(error));
                return Ok(SplitOutcome::Rejected(rejection));
            }
        };
        self.reservations.remove(index);
        let planned: Vec<PartId> = spans.into_iter().map(|span| self.plan_part(span)).collect();
        let released = self.release_unneeded();
        let parts = planned
            .into_iter()
            .filter(|part| !released.cancelled_parts.contains(part))
            .collect();
        Ok(SplitOutcome::Applied { parts, released })
    }

    /// Releases a reservation because `split_range` itself failed. The
    /// reservation is named by its token, exactly as in [`Coordinator::apply_split`].
    pub fn fail_split(
        &mut self,
        reservation: ReservationId,
        reason: impl Into<String>,
    ) -> Result<SplitRejection<K>, CoordinatorError<K>> {
        let index = self.reservation_index(reservation)?;
        Ok(self.reject_split(index, SplitFailure::MethodFailed(reason.into())))
    }

    /// Records a verified end of accumulated state.
    ///
    /// `operator` and `boundary` describe a checkpoint. The end recorded is
    /// [`CheckpointBoundary::complete_through`]: the bound up to which the
    /// run that took the checkpoint had carried out every step. A part that
    /// starts right after it may then start from that state.
    ///
    /// A checkpoint taken in the middle of a key names no such bound and is
    /// refused with [`CoordinatorError::CheckpointMidKey`]. Its cursor
    /// stands at the key, yet steps of the key are still to come, so its
    /// state is not the state before the next key. The part after it starts
    /// from an earlier complete state by replay, or waits for a complete
    /// checkpoint.
    ///
    /// The checkpoint must match the state contract of the computation:
    /// stream, code version, state layout, parameters, partition and the
    /// version of every input. Recording the same bound again changes
    /// nothing.
    pub fn record_checkpoint(
        &mut self,
        operator: &OperatorDescriptor,
        boundary: &CheckpointBoundary<K>,
    ) -> Result<(), CoordinatorError<K>> {
        let Some(contract) = &self.config.prior_state else {
            return Err(CoordinatorError::Stateless);
        };
        let Some(through) = boundary.complete_through.clone() else {
            return Err(CoordinatorError::CheckpointMidKey);
        };
        let target = RestoreTarget {
            partition: self.config.partition.clone(),
            inputs: contract.inputs.clone(),
        };
        boundary
            .check_compatible(operator, &contract.operator, &target)
            .map_err(CoordinatorError::IncompatibleState)?;
        let past = boundary
            .cursor
            .as_ref()
            .is_some_and(|cursor| match &through {
                Bound::Included(last) => cursor.key > *last,
                Bound::Excluded(end) => cursor.key >= *end,
            });
        if past {
            return Err(CoordinatorError::CheckpointPastBoundary);
        }
        if !self.state_boundaries.contains(&through) {
            self.state_boundaries.push(through);
        }
        Ok(())
    }

    /// Allows a part to rebuild its state by replaying the inputs from the
    /// latest verified state before it.
    ///
    /// The origin is the latest recorded checkpoint that lies before the
    /// part, or else the declared start of the history. Without either the
    /// replay has nowhere to start and the call is refused. A checkpoint
    /// right before the part is still preferred when one is recorded later.
    pub fn plan_replay(&mut self, part: PartId) -> Result<StateOrigin<K>, CoordinatorError<K>> {
        let Some(contract) = &self.config.prior_state else {
            return Err(CoordinatorError::Stateless);
        };
        let index = self
            .parts
            .iter()
            .position(|state| state.id == part)
            .ok_or(CoordinatorError::UnknownPart(part))?;
        let Some(state) = self.parts.get_mut(index) else {
            return Err(CoordinatorError::UnknownPart(part));
        };
        let checkpoint = self
            .state_boundaries
            .iter()
            .filter(|boundary| state.range.starts_after(boundary))
            .max_by(|a, b| a.cmp_as_end(b));
        let origin = checkpoint
            .map(|boundary| StateOrigin::Checkpoint(boundary.clone()))
            .or_else(|| contract.known_start.clone().map(StateOrigin::KnownStart))
            .ok_or(CoordinatorError::NoStateOrigin(part))?;
        state.planned_replay = Some(origin.clone());
        Ok(origin)
    }

    /// Hands the next part that can start to `worker`.
    ///
    /// A worker that already holds an assignment gets the same one back,
    /// marked as redelivered. `max_inflight` is the caller's current limit on
    /// concurrently assigned parts. `Ok(None)` means nothing can start now.
    ///
    /// A part of a stateful computation starts only with verified state:
    /// a recorded checkpoint right before it, the declared start of the
    /// history, or a replay the driver allowed. Output that is merely
    /// published before the part never counts.
    pub fn assign_next_part(
        &mut self,
        worker: &WorkerId,
        max_inflight: usize,
    ) -> Result<Option<Assignment<K>>, CoordinatorError<K>> {
        let held = self.parts.iter().find(|part| {
            part.attempt
                .as_ref()
                .is_some_and(|attempt| attempt.worker == *worker)
        });
        if let Some(part) = held {
            self.stats.redeliveries = self.stats.redeliveries.saturating_add(1);
            return Ok(Self::assignment_of(part, true));
        }
        let inflight = self
            .parts
            .iter()
            .filter(|part| part.attempt.is_some())
            .count();
        if inflight >= max_inflight {
            return Ok(None);
        }
        let startable = self.parts.iter().enumerate().find_map(|(index, part)| {
            if part.attempt.is_some() {
                return None;
            }
            self.start_state_of(part).map(|start| (index, start))
        });
        let Some((index, start)) = startable else {
            return Ok(None);
        };
        let following = self
            .next_attempt
            .checked_add(1)
            .ok_or(CoordinatorError::AttemptCounterExhausted)?;
        let id = AttemptId {
            generation: self.generation,
            attempt: self.next_attempt,
        };
        let Some(part) = self.parts.get_mut(index) else {
            return Ok(None);
        };
        part.attempt = Some(ActiveAttempt {
            id,
            worker: worker.clone(),
        });
        part.assigned_start = Some(start);
        self.next_attempt = following;
        self.stats.assignments = self.stats.assignments.saturating_add(1);
        Ok(Self::assignment_of(part, false))
    }

    /// Accepts the files of a finished sub-range from the attempt that produced them.
    ///
    /// The worker may go on with the rest of the same part. Reports from an
    /// old generation or a withdrawn attempt are refused.
    pub fn accept_partial_publication(
        &mut self,
        attempt: AttemptId,
        sub_range: Interval<K>,
        files: Vec<FileMeta>,
    ) -> Result<AcceptOutcome, CoordinatorError<K>> {
        self.accept(attempt, sub_range, PublicationEvidence::Rows { files })
    }

    /// Accepts the proof that the source has no record in a sub-range.
    ///
    /// Proven-empty progress counts as coverage exactly like published rows,
    /// and is reported separately from them.
    pub fn accept_proven_empty(
        &mut self,
        attempt: AttemptId,
        sub_range: Interval<K>,
    ) -> Result<AcceptOutcome, CoordinatorError<K>> {
        self.accept(attempt, sub_range, PublicationEvidence::ProvenEmpty)
    }

    /// Turns pending publications into confirmed coverage in one step, after
    /// the table committed them as `new_table_version`.
    ///
    /// `committed` names the publications by the identity their acceptance
    /// returned. Each must still be pending and be named once.
    ///
    /// Interest is recalculated afterwards: unfinished work that only the
    /// completed requests needed is released, and the attempts to stop are
    /// returned.
    pub fn confirm_commit(
        &mut self,
        generation: u64,
        committed: &[PublicationId],
        new_table_version: u64,
    ) -> Result<CommitOutcome<K>, CoordinatorError<K>> {
        self.check_generation(generation)?;
        if self
            .table_version
            .is_some_and(|current| new_table_version <= current)
        {
            return Err(CoordinatorError::VersionNotAdvanced {
                current: self.table_version,
                offered: new_table_version,
            });
        }
        let already_settled = self.check_named_publications(committed.iter())?;
        if let Some(settled) = already_settled.first() {
            return Err(CoordinatorError::NotPending(*settled));
        }
        let mut newly_confirmed = Vec::new();
        self.pending.retain(|publication| {
            let named = committed.contains(&publication.id);
            if named {
                newly_confirmed.push(publication.sub_range.clone());
            }
            !named
        });
        for interval in &newly_confirmed {
            self.confirmed.insert_covered(interval.clone());
        }
        self.table_version = Some(new_table_version);
        self.stats.commits = self.stats.commits.saturating_add(1);

        let (completed, advanced) = self.settle_requests(&newly_confirmed);
        let released = self.release_unneeded();
        Ok(CommitOutcome {
            completed,
            advanced,
            released,
            idle: self.is_idle(),
        })
    }

    /// Brings the coordinator in line with the table after a commit whose
    /// outcome is not known, without a change of generation.
    ///
    /// `observed` is the coverage read from the table at
    /// `observed_table_version`. `committed` names the pending publications
    /// the driver found committed; the observed coverage must contain each
    /// of them. `rejected` names the pending publications whose files will
    /// never be committed. Both name publications by the identity their
    /// acceptance returned, never by their keys.
    ///
    /// - Observed coverage becomes confirmed coverage.
    /// - A pending publication that is neither covered nor rejected stays
    ///   pending, so nobody else is given its keys.
    /// - Of a rejected publication only the keys the table does not cover
    ///   become free. They are reserved again for the requests that still
    ///   want them and come back in `split_requests`.
    /// - Planned work the table now covers in part is replaced by its
    ///   uncovered remainder in the same way; work the table does not touch
    ///   continues undisturbed.
    ///
    /// The message may arrive more than once. A named publication that was
    /// settled before is left alone and reported in
    /// [`ReconcileOutcome::already_settled`]: a repeated rejection of an
    /// earlier publication does not touch a later one for the same keys,
    /// whatever the observed table version. That includes the unchanged first
    /// message after the table has moved on: when everything it names is
    /// settled and all it observed is confirmed, it changes nothing and is
    /// not refused for its older table version. An identity this generation
    /// never gave out is refused; one of an earlier generation counts as
    /// settled, because the change of generation ended all of them.
    pub fn reconcile_commit(
        &mut self,
        generation: u64,
        observed: &CoverageSet<K>,
        observed_table_version: u64,
        committed: &[PublicationId],
        rejected: &[PublicationId],
    ) -> Result<ReconcileOutcome<K>, CoordinatorError<K>> {
        self.check_generation(generation)?;
        if let Some(current) = self.table_version {
            if observed_table_version < current {
                if let Some(repeated) = self.repeated_message(observed, committed, rejected) {
                    return Ok(repeated);
                }
                return Err(CoordinatorError::TableVersionRegressed {
                    current,
                    offered: observed_table_version,
                });
            }
        }
        let lost = self
            .confirmed
            .intervals()
            .iter()
            .find_map(|known| observed.uncovered_within(known).into_iter().next());
        if let Some(lost) = lost {
            return Err(CoordinatorError::CoverageRegressed(lost));
        }
        let already_settled = self.check_named_publications(committed.iter().chain(rejected))?;
        let missing = self.pending.iter().find(|publication| {
            committed.contains(&publication.id) && !observed.covers(&publication.sub_range)
        });
        if let Some(missing) = missing {
            return Err(CoordinatorError::NotCovered(missing.sub_range.clone()));
        }
        let mut next = self.clone();
        let mut outcome = next.reconcile(observed, observed_table_version, committed, rejected)?;
        outcome.already_settled = already_settled;
        *self = next;
        Ok(outcome)
    }

    /// Withdraws an attempt whose worker was lost or whose assignment expired.
    ///
    /// If nothing of the part was accepted, the same part keeps its bounds
    /// and identifier and gets a new attempt number without a new split. If
    /// some sub-ranges were accepted, only the remainder is planned, with
    /// identifiers of its own. A late report of the withdrawn attempt is
    /// refused either way. In a stateful computation the remainder needs
    /// verified state like any other part.
    pub fn handle_worker_failure(
        &mut self,
        attempt: AttemptId,
    ) -> Result<FailureOutcome, CoordinatorError<K>> {
        self.check_generation(attempt.generation)?;
        let index = self.part_index_of(attempt)?;
        let Some(part) = self.parts.get_mut(index) else {
            return Err(CoordinatorError::SupersededAttempt(attempt));
        };
        part.attempt = None;
        part.assigned_start = None;
        if part.accepted.is_empty() {
            let part = part.id;
            self.stats.retries = self.stats.retries.saturating_add(1);
            return Ok(FailureOutcome::RetrySamePart { part });
        }
        let retired = self.parts.remove(index);
        let new_parts = retired
            .unfinished()
            .into_iter()
            .map(|span| self.plan_part(span))
            .collect();
        self.stats.replans = self.stats.replans.saturating_add(1);
        Ok(FailureOutcome::Replanned {
            retired: retired.id,
            new_parts,
        })
    }

    /// Drops the interest of one request.
    ///
    /// Work other requests still need is kept. Work nobody needs is released,
    /// and accepted publications are still completed.
    pub fn cancel_request(&mut self, request: RequestId) -> CancelOutcome<K> {
        let known = self.requests.remove(&request).is_some();
        let released = self.release_unneeded();
        CancelOutcome {
            known,
            released,
            idle: self.is_idle(),
        }
    }

    /// Takes over as a new generation from the state recovered from the table.
    ///
    /// Every attempt and reservation of the old generation is fenced: its
    /// reports, split answers and commits are refused from now on. A file
    /// that was accepted but never committed proves no coverage, so the plan
    /// is rebuilt for the active requests from the recovered coverage alone.
    /// Recorded checkpoints are dropped with the rest; the new generation
    /// records the ones it verifies itself.
    pub fn advance_generation(
        &mut self,
        new_generation: u64,
        recovered: CoverageSet<K>,
        recovered_table_version: Option<u64>,
    ) -> Result<GenerationOutcome<K>, CoordinatorError<K>> {
        if new_generation <= self.generation {
            return Err(CoordinatorError::GenerationNotAdvanced {
                current: self.generation,
                offered: new_generation,
            });
        }
        let mut next = self.clone();
        let outcome = next.take_over(new_generation, recovered, recovered_table_version)?;
        *self = next;
        Ok(outcome)
    }

    /// The current generation.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The last confirmed table version.
    pub fn table_version(&self) -> Option<u64> {
        self.table_version
    }

    /// The configuration of the coordinator.
    pub fn config(&self) -> &CoordinatorConfig<K> {
        &self.config
    }

    /// The confirmed coverage.
    pub fn confirmed(&self) -> &CoverageSet<K> {
        &self.confirmed
    }

    /// The confirmed gaps of `range`, as a reader sees them before it asks for work.
    pub fn find_gaps(&self, range: &ClosedRange<K>) -> Result<Vec<Interval<K>>, IntervalError<K>> {
        self.confirmed.find_gaps(range)
    }

    /// The confirmed keys a reader of `range` can read before the first gap.
    pub fn readable_prefix(
        &self,
        range: &ClosedRange<K>,
    ) -> Result<Option<Interval<K>>, IntervalError<K>> {
        range.validate()?;
        let Some(covered) = self
            .confirmed
            .intervals()
            .iter()
            .find(|covered| covered.contains_key(&range.start))
        else {
            return Ok(None);
        };
        let upper = if covered.contains_key(&range.end) {
            Bound::Included(range.end.clone())
        } else {
            covered.upper().clone()
        };
        Interval::new(Bound::Included(range.start.clone()), upper).map(Some)
    }

    /// The planned parts, in key order.
    pub fn parts(&self) -> &[PartState<K>] {
        &self.parts
    }

    /// The parts no worker computes and that cannot start: they wait for a
    /// checkpoint right before them or for [`Coordinator::plan_replay`].
    pub fn parts_waiting_for_state(&self) -> Vec<PartId> {
        self.parts
            .iter()
            .filter(|part| part.attempt.is_none() && self.start_state_of(part).is_none())
            .map(|part| part.id)
            .collect()
    }

    /// The verified ends of accumulated state recorded in this generation.
    pub fn state_boundaries(&self) -> &[Bound<K>] {
        &self.state_boundaries
    }

    /// The free remainders that wait for `split_range`.
    pub fn reservations(&self) -> impl Iterator<Item = &SplitRequest<K>> {
        self.reservations
            .iter()
            .map(|reservation| &reservation.request)
    }

    /// The accepted sub-ranges that wait for their commit.
    pub fn pending_publications(&self) -> &[PendingPublication<K>] {
        &self.pending
    }

    /// The registered requests and their ranges.
    pub fn active_requests(&self) -> impl Iterator<Item = (RequestId, &Interval<K>)> {
        self.requests
            .iter()
            .map(|(request, interval)| (*request, interval))
    }

    /// The requests that need `part`: those whose range reaches into its
    /// unfinished sub-ranges.
    pub fn interests_of(&self, part: PartId) -> Vec<RequestId> {
        let Some(state) = self.parts.iter().find(|state| state.id == part) else {
            return Vec::new();
        };
        let unfinished = state.unfinished();
        self.requests
            .iter()
            .filter(|(_, interval)| unfinished.iter().any(|span| interval.intersects(span)))
            .map(|(request, _)| *request)
            .collect()
    }

    /// Whether no request, reservation, part or pending publication remains,
    /// so the driver may release its workers.
    pub fn is_idle(&self) -> bool {
        self.requests.is_empty()
            && self.reservations.is_empty()
            && self.parts.is_empty()
            && self.pending.is_empty()
    }

    /// The counters of the coordinator.
    pub fn stats(&self) -> CoordinatorStats {
        self.stats
    }

    /// Everything that is confirmed, pending, reserved or still to be
    /// computed by a planned part.
    fn claimed(&self) -> CoverageSet<K> {
        let confirmed = self.confirmed.intervals().iter();
        let pending = self
            .pending
            .iter()
            .map(|publication| &publication.sub_range);
        let reserved = self
            .reservations
            .iter()
            .map(|reservation| &reservation.interval);
        confirmed
            .chain(pending)
            .chain(reserved)
            .cloned()
            .chain(self.parts.iter().flat_map(PartState::unfinished))
            .collect()
    }

    /// Reserves each maximal free remainder of `interval`. A remainder with
    /// inclusive bounds waits for `split_range`; any other is one whole part.
    /// Nothing changes when the reservation counter cannot number them all.
    fn plan_free_remainders(
        &mut self,
        interval: &Interval<K>,
        split_requests: &mut Vec<SplitRequest<K>>,
        whole_parts: &mut Vec<PartId>,
    ) -> Result<(), CoordinatorError<K>> {
        let gaps = self.claimed().uncovered_within(interval);
        let to_split = gaps.iter().filter(|gap| gap.as_closed().is_some()).count();
        u64::try_from(to_split)
            .ok()
            .and_then(|count| self.next_reservation.checked_add(count))
            .ok_or(CoordinatorError::ReservationCounterExhausted)?;
        for gap in gaps {
            match gap.as_closed() {
                Some(free_range) => {
                    let request = SplitRequest {
                        reservation: ReservationId {
                            generation: self.generation,
                            number: self.next_reservation,
                        },
                        free_range,
                    };
                    self.next_reservation = self.next_reservation.saturating_add(1);
                    self.reservations.push(Reservation {
                        request: request.clone(),
                        interval: gap,
                    });
                    self.stats.split_requests = self.stats.split_requests.saturating_add(1);
                    split_requests.push(request);
                }
                None => whole_parts.push(self.plan_part(gap)),
            }
        }
        Ok(())
    }

    fn plan_part(&mut self, range: Interval<K>) -> PartId {
        let id = PartId::derive(&self.config.scope, &range);
        let position = self
            .parts
            .partition_point(|part| part.range.cmp_start(&range) == Ordering::Less);
        let part = PartState {
            id,
            range,
            accepted: CoverageSet::new(),
            planned_replay: None,
            attempt: None,
            assigned_start: None,
        };
        self.parts.insert(position, part);
        self.stats.parts_planned = self.stats.parts_planned.saturating_add(1);
        id
    }

    fn reservation_index(&self, reservation: ReservationId) -> Result<usize, CoordinatorError<K>> {
        self.check_generation(reservation.generation)?;
        self.reservations
            .iter()
            .position(|held| held.request.reservation == reservation)
            .ok_or(CoordinatorError::UnknownReservation(reservation))
    }

    fn reject_split(&mut self, index: usize, failure: SplitFailure<K>) -> SplitRejection<K> {
        let reservation = self.reservations.remove(index);
        let mut affected_requests = Vec::new();
        self.requests.retain(|request, interval| {
            let affected = interval.intersects(&reservation.interval);
            if affected {
                affected_requests.push(*request);
            }
            !affected
        });
        let released = self.release_unneeded();
        SplitRejection {
            reservation: reservation.request.reservation,
            free_range: reservation.request.free_range,
            failure,
            affected_requests,
            released,
        }
    }

    fn check_generation(&self, offered: u64) -> Result<(), CoordinatorError<K>> {
        if offered == self.generation {
            Ok(())
        } else {
            Err(CoordinatorError::StaleGeneration {
                current: self.generation,
                offered,
            })
        }
    }

    /// The outcome of a message about an older table version that has
    /// nothing left to say: it names publications, all of them are settled,
    /// and the coverage it observed is confirmed. Any other message about an
    /// older version gives `None`.
    fn repeated_message(
        &self,
        observed: &CoverageSet<K>,
        committed: &[PublicationId],
        rejected: &[PublicationId],
    ) -> Option<ReconcileOutcome<K>> {
        let already_settled = self
            .check_named_publications(committed.iter().chain(rejected))
            .ok()?;
        let named = committed.len().saturating_add(rejected.len());
        let known = observed
            .intervals()
            .iter()
            .all(|interval| self.confirmed.covers(interval));
        if named == 0 || already_settled.len() != named || !known {
            return None;
        }
        Some(ReconcileOutcome {
            confirmed: Vec::new(),
            rejected: Vec::new(),
            superseded: Vec::new(),
            unresolved: self
                .pending
                .iter()
                .map(|publication| publication.id)
                .collect(),
            already_settled,
            completed: Vec::new(),
            advanced: Vec::new(),
            released: Released::nothing(),
            split_requests: Vec::new(),
            whole_parts: Vec::new(),
            idle: self.is_idle(),
        })
    }

    /// Checks that every named publication was accepted by this coordinator
    /// or an earlier generation of it and is named once. Returns the ones
    /// that are no longer pending.
    ///
    /// Numbers are given out in order, so every number below the next one
    /// of this generation was accepted; an earlier generation ended with
    /// all of its publications settled.
    fn check_named_publications<'a>(
        &self,
        named: impl Iterator<Item = &'a PublicationId>,
    ) -> Result<Vec<PublicationId>, CoordinatorError<K>> {
        let mut seen: Vec<PublicationId> = Vec::new();
        let mut settled = Vec::new();
        for id in named {
            if seen.contains(id) {
                return Err(CoordinatorError::PublicationNamedTwice(*id));
            }
            seen.push(*id);
            let accepted = id.generation < self.generation
                || (id.generation == self.generation && id.number < self.next_publication);
            if !accepted {
                return Err(CoordinatorError::UnknownPublication(*id));
            }
            if !self.pending.iter().any(|publication| publication.id == *id) {
                settled.push(*id);
            }
        }
        Ok(settled)
    }

    /// Removes the requests the confirmed coverage satisfies and names the
    /// ones that reach into `newly_confirmed` without being complete.
    fn settle_requests(
        &mut self,
        newly_confirmed: &[Interval<K>],
    ) -> (Vec<RequestId>, Vec<RequestId>) {
        let confirmed = &self.confirmed;
        let mut completed = Vec::new();
        let mut advanced = Vec::new();
        self.requests.retain(|request, interval| {
            if confirmed.covers(interval) {
                completed.push(*request);
                return false;
            }
            if newly_confirmed
                .iter()
                .any(|published| published.intersects(interval))
            {
                advanced.push(*request);
            }
            true
        });
        (completed, advanced)
    }

    fn reconcile(
        &mut self,
        observed: &CoverageSet<K>,
        observed_table_version: u64,
        committed: &[PublicationId],
        rejected: &[PublicationId],
    ) -> Result<ReconcileOutcome<K>, CoordinatorError<K>> {
        let newly_confirmed: Vec<Interval<K>> = observed
            .intervals()
            .iter()
            .flat_map(|interval| self.confirmed.uncovered_within(interval))
            .collect();
        self.confirmed = observed.clone();
        self.table_version = Some(observed_table_version);
        self.stats.reconciliations = self.stats.reconciliations.saturating_add(1);

        // A publication is settled by its own identity only. One that is not
        // named keeps its place, whoever else published the same keys before.
        let mut confirmed = Vec::new();
        let mut dismissed = Vec::new();
        let mut superseded = Vec::new();
        let mut unresolved = Vec::new();
        self.pending.retain(|publication| {
            let id = publication.id;
            if committed.contains(&id) {
                confirmed.push(id);
                false
            } else if rejected.contains(&id) {
                dismissed.push(id);
                false
            } else if observed.covers(&publication.sub_range) {
                superseded.push(id);
                false
            } else {
                unresolved.push(id);
                true
            }
        });

        // Work the table has overtaken cannot be published as planned any
        // more. It is withdrawn; what the table does not cover is free again.
        let mut released = Released::nothing();
        self.parts.retain_mut(|part| {
            let overtaken = part
                .unfinished()
                .iter()
                .any(|span| observed.intersects(span));
            if overtaken {
                released.cancelled_parts.push(part.id);
                released.stopped_attempts.extend(part.attempt.take());
            }
            !overtaken
        });
        self.reservations.retain(|reservation| {
            let overtaken = observed.intersects(&reservation.interval);
            if overtaken {
                released
                    .released_reservations
                    .push(reservation.request.clone());
            }
            !overtaken
        });

        let (completed, advanced) = self.settle_requests(&newly_confirmed);
        released.absorb(self.release_unneeded());
        let mut split_requests = Vec::new();
        let mut whole_parts = Vec::new();
        let wanted: Vec<Interval<K>> = self.requests.values().cloned().collect();
        for interval in &wanted {
            self.plan_free_remainders(interval, &mut split_requests, &mut whole_parts)?;
        }
        Ok(ReconcileOutcome {
            confirmed,
            rejected: dismissed,
            superseded,
            unresolved,
            already_settled: Vec::new(),
            completed,
            advanced,
            released,
            split_requests,
            whole_parts,
            idle: self.is_idle(),
        })
    }

    fn take_over(
        &mut self,
        new_generation: u64,
        recovered: CoverageSet<K>,
        recovered_table_version: Option<u64>,
    ) -> Result<GenerationOutcome<K>, CoordinatorError<K>> {
        let fenced_attempts = self
            .parts
            .drain(..)
            .filter_map(|part| part.attempt)
            .collect::<Vec<_>>();
        self.reservations.clear();
        self.pending.clear();
        self.state_boundaries.clear();
        self.generation = new_generation;
        self.confirmed = recovered;
        self.table_version = recovered_table_version;
        self.next_attempt = 0;
        self.next_reservation = 0;
        self.next_publication = 0;

        let confirmed = &self.confirmed;
        let mut completed = Vec::new();
        self.requests.retain(|request, interval| {
            let covered = confirmed.covers(interval);
            if covered {
                completed.push(*request);
            }
            !covered
        });
        let mut split_requests = Vec::new();
        let mut whole_parts = Vec::new();
        let renewed: Vec<Interval<K>> = self.requests.values().cloned().collect();
        for interval in &renewed {
            self.plan_free_remainders(interval, &mut split_requests, &mut whole_parts)?;
        }
        Ok(GenerationOutcome {
            fenced_attempts,
            completed,
            split_requests,
            whole_parts,
            idle: self.is_idle(),
        })
    }

    fn part_index_of(&self, attempt: AttemptId) -> Result<usize, CoordinatorError<K>> {
        self.parts
            .iter()
            .position(|part| {
                part.attempt
                    .as_ref()
                    .is_some_and(|active| active.id == attempt)
            })
            .ok_or(CoordinatorError::SupersededAttempt(attempt))
    }

    fn assignment_of(part: &PartState<K>, redelivered: bool) -> Option<Assignment<K>> {
        let active = part.attempt.as_ref()?;
        Some(Assignment {
            part: part.id,
            attempt: active.id,
            range: part.range.clone(),
            worker: active.worker.clone(),
            start: part.assigned_start.clone()?,
            redelivered,
        })
    }

    /// The state `part` can start with now, or `None` while it has to wait.
    fn start_state_of(&self, part: &PartState<K>) -> Option<StartState<K>> {
        let Some(contract) = &self.config.prior_state else {
            return Some(StartState::Stateless);
        };
        let adjacent = self
            .state_boundaries
            .iter()
            .find(|boundary| part.range.starts_right_after(boundary));
        if let Some(boundary) = adjacent {
            return Some(StartState::Exact(StateOrigin::Checkpoint(boundary.clone())));
        }
        if let Some(start) = &contract.known_start {
            if !part.range.starts_after(&Bound::Included(start.clone())) {
                return Some(StartState::Exact(StateOrigin::KnownStart(start.clone())));
            }
        }
        part.planned_replay.clone().map(StartState::Replay)
    }

    fn accept(
        &mut self,
        attempt: AttemptId,
        sub_range: Interval<K>,
        evidence: PublicationEvidence,
    ) -> Result<AcceptOutcome, CoordinatorError<K>> {
        let checked = self.check_report(attempt, &sub_range, &evidence);
        let index = match checked {
            Ok(Ok(index)) => index,
            Ok(Err(publication)) => {
                self.stats.duplicate_reports = self.stats.duplicate_reports.saturating_add(1);
                return Ok(AcceptOutcome::Duplicate { publication });
            }
            Err(error) => {
                self.stats.rejected_reports = self.stats.rejected_reports.saturating_add(1);
                return Err(error);
            }
        };
        let following = self
            .next_publication
            .checked_add(1)
            .ok_or(CoordinatorError::PublicationCounterExhausted)?;
        let publication = PublicationId {
            generation: self.generation,
            number: self.next_publication,
        };
        let Some(part) = self.parts.get_mut(index) else {
            return Err(CoordinatorError::SupersededAttempt(attempt));
        };
        self.next_publication = following;
        part.accepted.insert_covered(sub_range.clone());
        let part_complete = part.accepted.covers(&part.range);
        self.pending.push(PendingPublication {
            id: publication,
            part: part.id,
            attempt,
            sub_range,
            evidence,
        });
        if part_complete {
            self.parts.remove(index);
        }
        self.stats.accepted_publications = self.stats.accepted_publications.saturating_add(1);
        Ok(AcceptOutcome::Accepted {
            publication,
            part_complete,
        })
    }

    /// Validates a report. `Ok(Ok(index))` names the part a new report
    /// belongs to; `Ok(Err(id))` is a repetition of the accepted, still
    /// pending report `id`.
    fn check_report(
        &self,
        attempt: AttemptId,
        sub_range: &Interval<K>,
        evidence: &PublicationEvidence,
    ) -> Result<Result<usize, PublicationId>, CoordinatorError<K>> {
        self.check_generation(attempt.generation)?;
        if matches!(evidence, PublicationEvidence::Rows { files } if files.is_empty()) {
            return Err(CoordinatorError::NoFiles);
        }
        let repeated = self.pending.iter().find(|publication| {
            publication.attempt == attempt && publication.sub_range == *sub_range
        });
        if let Some(publication) = repeated {
            if publication.evidence != *evidence {
                return Err(CoordinatorError::ConflictingEvidence {
                    sub_range: sub_range.clone(),
                });
            }
            return Ok(Err(publication.id));
        }
        let index = self.part_index_of(attempt)?;
        let part = self
            .parts
            .get(index)
            .ok_or(CoordinatorError::SupersededAttempt(attempt))?;
        if !part.range.contains_interval(sub_range) {
            return Err(CoordinatorError::OutsidePart {
                part: part.id,
                part_range: part.range.clone(),
                sub_range: sub_range.clone(),
            });
        }
        if part.accepted.intersects(sub_range) {
            return Err(CoordinatorError::OverlapsAccepted {
                part: part.id,
                sub_range: sub_range.clone(),
            });
        }
        Ok(Ok(index))
    }

    /// Drops parts and reservations no request needs.
    ///
    /// A part is needed when a request reaches into what is left of it; a
    /// reservation when a request reaches into it. In a stateful
    /// computation a needed part that cannot start yet also needs the
    /// unfinished work before it, whose end is where its state comes from.
    fn release_unneeded(&mut self) -> Released<K> {
        let wanted = |spans: &[Interval<K>]| {
            spans.iter().any(|span| {
                self.requests
                    .values()
                    .any(|request| request.intersects(span))
            })
        };
        let dependency_floor = self
            .parts
            .iter()
            .rev()
            .find(|part| {
                part.attempt.is_none()
                    && self.start_state_of(part).is_none()
                    && wanted(&part.unfinished())
            })
            .map(|part| part.range.clone());
        let before_floor = |span: &Interval<K>| {
            dependency_floor
                .as_ref()
                .is_some_and(|floor| span.cmp_start(floor) == Ordering::Less)
        };
        let keep_parts: Vec<bool> = self
            .parts
            .iter()
            .map(|part| wanted(&part.unfinished()) || before_floor(&part.range))
            .collect();
        let keep_reservations: Vec<bool> = self
            .reservations
            .iter()
            .map(|reservation| {
                wanted(std::slice::from_ref(&reservation.interval))
                    || before_floor(&reservation.interval)
            })
            .collect();

        let mut released = Released::nothing();
        let mut keep = keep_parts.into_iter();
        self.parts.retain_mut(|part| {
            let keep = keep.next().unwrap_or(true);
            if !keep {
                released.cancelled_parts.push(part.id);
                released.stopped_attempts.extend(part.attempt.take());
            }
            keep
        });
        let mut keep = keep_reservations.into_iter();
        self.reservations.retain(|reservation| {
            let keep = keep.next().unwrap_or(true);
            if !keep {
                released
                    .released_reservations
                    .push(reservation.request.clone());
            }
            keep
        });
        released
    }
}

/// The identifier of one live shard: one connection or socket to a source.
///
/// A shard is not a logical partition. One shard may feed several series,
/// and several shards may feed the same series at once.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ShardId(pub String);

/// Why a live-assignment call was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveAssignmentError {
    /// A shard must feed at least one logical partition.
    EmptyGroup,
    /// The shard already has an active live assignment.
    ShardAlreadyAssigned {
        /// The shard.
        shard: ShardId,
        /// The attempt that reads it.
        holder: AttemptId,
    },
    /// The call carries a generation other than the current one.
    StaleGeneration {
        /// The current generation.
        current: u64,
        /// The generation of the call.
        offered: u64,
    },
    /// The attempt is not an active live assignment.
    SupersededAttempt(AttemptId),
    /// The call carries a session of the shard other than the current one.
    StaleEpoch {
        /// The current session of the shard.
        current: u64,
        /// The session of the call.
        offered: u64,
    },
    /// The attempt does not feed the partition it reports for.
    PartitionNotCovered {
        /// The reporting attempt.
        attempt: AttemptId,
        /// The partition of the report.
        partition: LogicalPartitionId,
    },
    /// The reported position is before the last one of the same session.
    PositionRegressed,
    /// The reported watermark is below the last one of the shard.
    WatermarkRegressed,
    /// The new generation does not exceed the current one.
    GenerationNotAdvanced {
        /// The current generation.
        current: u64,
        /// The offered generation.
        offered: u64,
    },
    /// The attempt counter of this generation is exhausted.
    AttemptCounterExhausted,
    /// The session counter of the shard is exhausted.
    EpochCounterExhausted,
}

impl fmt::Display for LiveAssignmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyGroup => write!(f, "a live assignment needs at least one partition"),
            Self::ShardAlreadyAssigned { shard, holder } => write!(
                f,
                "shard {} is read live by attempt {}.{}",
                shard.0, holder.generation, holder.attempt
            ),
            Self::StaleGeneration { current, offered } => {
                write!(
                    f,
                    "generation {offered} is not the current generation {current}"
                )
            }
            Self::SupersededAttempt(attempt) => {
                write!(
                    f,
                    "attempt {}.{} is not active",
                    attempt.generation, attempt.attempt
                )
            }
            Self::StaleEpoch { current, offered } => {
                write!(f, "session {offered} is not the current session {current}")
            }
            Self::PartitionNotCovered { attempt, partition } => write!(
                f,
                "attempt {}.{} does not feed partition {}",
                attempt.generation, attempt.attempt, partition.0
            ),
            Self::PositionRegressed => write!(f, "the position is before the last one"),
            Self::WatermarkRegressed => write!(f, "the watermark is below the last one"),
            Self::GenerationNotAdvanced { current, offered } => {
                write!(f, "generation {offered} does not exceed {current}")
            }
            Self::AttemptCounterExhausted => write!(f, "the attempt counter is exhausted"),
            Self::EpochCounterExhausted => write!(f, "the session counter is exhausted"),
        }
    }
}

impl std::error::Error for LiveAssignmentError {}

/// One worker reading one live shard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveShard<K> {
    /// The shard.
    pub shard: ShardId,
    /// The generation and attempt number the worker must report with.
    pub attempt: AttemptId,
    /// The worker.
    pub worker: WorkerId,
    /// The logical partitions the shard feeds, for example every series
    /// that shares its connection.
    pub partitions: BTreeSet<LogicalPartitionId>,
    /// The session of the connection. It starts at 1 and every reconnect or
    /// replacement begins the next one.
    pub epoch: u64,
    /// The last safe position inside the current session, or `None` before
    /// the first report of that session.
    pub position: Option<EventPosition<K>>,
    /// The key up to which the shard has delivered everything it will
    /// deliver. It survives a new session and never moves back.
    pub watermark: Option<K>,
}

/// The live shards of a dataset (spec §4.4).
///
/// Each shard has at most one active live assignment. Shard identity is
/// separate from partition identity: one shard may feed a group of logical
/// partitions, and several shards may feed the same one, each with its own
/// position, session and watermark. A series is complete up to the lowest
/// watermark of the shards that feed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveAssignmentTable<K> {
    generation: u64,
    next_attempt: u64,
    shards: Vec<LiveShard<K>>,
}

impl<K: Ord + Clone> LiveAssignmentTable<K> {
    /// An empty table for a coordinator generation.
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            next_attempt: 0,
            shards: Vec::new(),
        }
    }

    /// Gives `worker` the live reading of `shard`, which feeds `partitions`.
    ///
    /// A partition may already be fed by other shards; only the shard itself
    /// must be unassigned.
    pub fn assign_live(
        &mut self,
        worker: WorkerId,
        shard: ShardId,
        partitions: impl IntoIterator<Item = LogicalPartitionId>,
    ) -> Result<AttemptId, LiveAssignmentError> {
        let partitions: BTreeSet<LogicalPartitionId> = partitions.into_iter().collect();
        if partitions.is_empty() {
            return Err(LiveAssignmentError::EmptyGroup);
        }
        if let Some(holder) = self.shard(&shard) {
            return Err(LiveAssignmentError::ShardAlreadyAssigned {
                shard,
                holder: holder.attempt,
            });
        }
        let attempt = self.next_attempt_id()?;
        self.next_attempt = self.next_attempt.saturating_add(1);
        self.shards.push(LiveShard {
            shard,
            attempt,
            worker,
            partitions,
            epoch: 1,
            position: None,
            watermark: None,
        });
        Ok(attempt)
    }

    /// Ends a live assignment and returns it. The shard no longer holds
    /// back the watermark of the series it fed.
    pub fn release_live(
        &mut self,
        attempt: AttemptId,
    ) -> Result<LiveShard<K>, LiveAssignmentError> {
        let index = self.index_of(attempt)?;
        Ok(self.shards.remove(index))
    }

    /// Moves a shard to another worker under a new attempt and a new
    /// session, so deliveries of the replaced worker are refused. The
    /// watermark is kept; the position starts over with the new connection.
    pub fn replace_live(
        &mut self,
        attempt: AttemptId,
        worker: WorkerId,
    ) -> Result<AttemptId, LiveAssignmentError> {
        let index = self.index_of(attempt)?;
        let replacement = self.next_attempt_id()?;
        let shard = self
            .shards
            .get_mut(index)
            .ok_or(LiveAssignmentError::SupersededAttempt(attempt))?;
        let epoch = shard
            .epoch
            .checked_add(1)
            .ok_or(LiveAssignmentError::EpochCounterExhausted)?;
        shard.attempt = replacement;
        shard.worker = worker;
        shard.epoch = epoch;
        shard.position = None;
        self.next_attempt = self.next_attempt.saturating_add(1);
        Ok(replacement)
    }

    /// Starts the next session of a shard after its worker reconnected, and
    /// returns it. Reports of the previous session are refused from now on;
    /// the watermark is kept.
    pub fn reconnect(&mut self, attempt: AttemptId) -> Result<u64, LiveAssignmentError> {
        let index = self.index_of(attempt)?;
        let shard = self
            .shards
            .get_mut(index)
            .ok_or(LiveAssignmentError::SupersededAttempt(attempt))?;
        let epoch = shard
            .epoch
            .checked_add(1)
            .ok_or(LiveAssignmentError::EpochCounterExhausted)?;
        shard.epoch = epoch;
        shard.position = None;
        Ok(epoch)
    }

    /// Records how far a shard has come in its current session.
    ///
    /// `position` is the last safe position of the session and `watermark`
    /// the key up to which the shard is complete; `None` leaves the value as
    /// it is. Neither may move back, and a report of an earlier session is
    /// refused.
    pub fn record_progress(
        &mut self,
        attempt: AttemptId,
        epoch: u64,
        position: Option<EventPosition<K>>,
        watermark: Option<K>,
    ) -> Result<(), LiveAssignmentError> {
        let index = self.index_of(attempt)?;
        let shard = self
            .shards
            .get_mut(index)
            .ok_or(LiveAssignmentError::SupersededAttempt(attempt))?;
        if epoch != shard.epoch {
            return Err(LiveAssignmentError::StaleEpoch {
                current: shard.epoch,
                offered: epoch,
            });
        }
        if position < shard.position && position.is_some() {
            return Err(LiveAssignmentError::PositionRegressed);
        }
        if watermark < shard.watermark && watermark.is_some() {
            return Err(LiveAssignmentError::WatermarkRegressed);
        }
        if position.is_some() {
            shard.position = position;
        }
        if watermark.is_some() {
            shard.watermark = watermark;
        }
        Ok(())
    }

    /// Checks that a delivery comes from the active assignment and the
    /// current session of a shard that feeds `partition`.
    pub fn validate_report(
        &self,
        attempt: AttemptId,
        epoch: u64,
        partition: &LogicalPartitionId,
    ) -> Result<(), LiveAssignmentError> {
        let index = self.index_of(attempt)?;
        let shard = self
            .shards
            .get(index)
            .ok_or(LiveAssignmentError::SupersededAttempt(attempt))?;
        if epoch != shard.epoch {
            return Err(LiveAssignmentError::StaleEpoch {
                current: shard.epoch,
                offered: epoch,
            });
        }
        if !shard.partitions.contains(partition) {
            return Err(LiveAssignmentError::PartitionNotCovered {
                attempt,
                partition: partition.clone(),
            });
        }
        Ok(())
    }

    /// The key up to which `partition` is complete: the lowest watermark of
    /// the active shards that feed it. `None` when no shard feeds it or one
    /// of them has not reported a watermark yet.
    pub fn series_watermark(&self, partition: &LogicalPartitionId) -> Option<&K> {
        let mut lowest: Option<&K> = None;
        let feeding = self
            .shards
            .iter()
            .filter(|shard| shard.partitions.contains(partition));
        for shard in feeding {
            let watermark = shard.watermark.as_ref()?;
            if lowest.is_none_or(|current| watermark < current) {
                lowest = Some(watermark);
            }
        }
        lowest
    }

    /// Starts a new generation; every assignment of the old one is fenced and returned.
    pub fn advance_generation(
        &mut self,
        new_generation: u64,
    ) -> Result<Vec<LiveShard<K>>, LiveAssignmentError> {
        if new_generation <= self.generation {
            return Err(LiveAssignmentError::GenerationNotAdvanced {
                current: self.generation,
                offered: new_generation,
            });
        }
        self.generation = new_generation;
        self.next_attempt = 0;
        Ok(std::mem::take(&mut self.shards))
    }

    /// The active shards that feed a partition.
    pub fn feeders<'a>(
        &'a self,
        partition: &'a LogicalPartitionId,
    ) -> impl Iterator<Item = &'a LiveShard<K>> {
        self.shards
            .iter()
            .filter(move |shard| shard.partitions.contains(partition))
    }

    /// The active assignment of a shard, if any.
    pub fn shard(&self, shard: &ShardId) -> Option<&LiveShard<K>> {
        self.shards.iter().find(|held| held.shard == *shard)
    }

    /// The active live shards.
    pub fn shards(&self) -> &[LiveShard<K>] {
        &self.shards
    }

    /// The current generation.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The identifier the next assignment gets, checked against the counter.
    fn next_attempt_id(&self) -> Result<AttemptId, LiveAssignmentError> {
        self.next_attempt
            .checked_add(1)
            .ok_or(LiveAssignmentError::AttemptCounterExhausted)?;
        Ok(AttemptId {
            generation: self.generation,
            attempt: self.next_attempt,
        })
    }

    fn index_of(&self, attempt: AttemptId) -> Result<usize, LiveAssignmentError> {
        if attempt.generation != self.generation {
            return Err(LiveAssignmentError::StaleGeneration {
                current: self.generation,
                offered: attempt.generation,
            });
        }
        self.shards
            .iter()
            .position(|shard| shard.attempt == attempt)
            .ok_or(LiveAssignmentError::SupersededAttempt(attempt))
    }
}
