//! The coordinator state machine of `perper-core`.
//!
//! Both the local execution and a shared actor drive this one implementation.
//! It does no I/O and holds no clock, so the caller decides how split
//! functions are called, workers are started and versions are committed.

use std::collections::BTreeMap;

use perper_core::coordinator as core;
use perper_core::identity as ids;
use perper_core::interval::{Bound as KeyBound, CoverageSet as CoreCoverage};
use perper_core::operator::{self as op, CheckpointBoundary, InputCheckpoint};
use pyo3::prelude::*;
use pyo3::types::PyBytes;

use crate::errors::{Kind, error};
use crate::identity::{LogicalStreamId, digest_from_bytes, parse_digest};
use crate::interval::{
    CoverageSet, Interval, IntervalLike, Pair, bound, closed, intervals, pair, range_error,
};

fn refused(failure: core::CoordinatorError<i64>) -> PyErr {
    match failure {
        core::CoordinatorError::Interval(failure) => range_error(failure),
        other => error(Kind::Coordinator, other).into(),
    }
}

/// An identifier that consists of a generation and a number.
macro_rules! numbered_id {
    ($(#[$doc:meta])* $name:ident, $core:ty, $number:ident) => {
        $(#[$doc])*
        #[pyclass(module = "perper._core", frozen, eq, ord, hash, from_py_object)]
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub(crate) struct $name(pub(crate) $core);

        #[pymethods]
        impl $name {
            #[new]
            fn new(generation: u64, $number: u64) -> Self {
                Self(<$core>::from_parts(generation, $number))
            }

            /// The generation of the coordinator that gave the identifier.
            #[getter]
            fn generation(&self) -> u64 {
                self.0.generation
            }

            /// The number within the generation.
            #[getter]
            fn $number(&self) -> u64 {
                self.0.$number
            }

            fn __getnewargs__(&self) -> (u64, u64) {
                (self.0.generation, self.0.$number)
            }

            fn __repr__(&self) -> String {
                format!(
                    concat!(stringify!($name), "({}, {})"),
                    self.0.generation, self.0.$number
                )
            }
        }
    };
}

trait FromParts {
    fn from_parts(generation: u64, number: u64) -> Self;
}

impl FromParts for ids::AttemptId {
    fn from_parts(generation: u64, attempt: u64) -> Self {
        Self {
            generation,
            attempt,
        }
    }
}

impl FromParts for core::ReservationId {
    fn from_parts(generation: u64, number: u64) -> Self {
        Self { generation, number }
    }
}

impl FromParts for core::PublicationId {
    fn from_parts(generation: u64, number: u64) -> Self {
        Self { generation, number }
    }
}

numbered_id!(
    /// One execution of a part.
    AttemptId,
    ids::AttemptId,
    attempt
);
numbered_id!(
    /// A free range that waits for its split.
    ReservationId,
    core::ReservationId,
    number
);
numbered_id!(
    /// An accepted result that waits for its commit.
    PublicationId,
    core::PublicationId,
    number
);

/// The stable identifier of a part. A repeated attempt keeps it.
#[pyclass(module = "perper._core", frozen, eq, ord, hash, from_py_object)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct PartId(ids::PartId);

#[pymethods]
impl PartId {
    #[new]
    fn new(hex: &str) -> PyResult<Self> {
        parse_digest(hex).map(ids::PartId).map(Self)
    }

    /// The identifier as 64 hexadecimal digits.
    #[getter]
    fn hex(&self) -> String {
        self.0.0.to_string()
    }

    fn __getnewargs__(&self) -> (String,) {
        (self.hex(),)
    }

    fn __repr__(&self) -> String {
        format!("PartId('{}')", self.0.0)
    }
}

fn parts(found: Vec<ids::PartId>) -> Vec<PartId> {
    found.into_iter().map(PartId).collect()
}

fn publications(found: Vec<core::PublicationId>) -> Vec<PublicationId> {
    found.into_iter().map(PublicationId).collect()
}

fn requests(found: Vec<core::RequestId>) -> Vec<u128> {
    found.into_iter().map(|request| request.0).collect()
}

/// What binds the saved state of an operator to the code that can read it.
#[pyclass(module = "perper._core", frozen, eq, from_py_object)]
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct OperatorDescriptor(pub(crate) op::OperatorDescriptor);

#[pymethods]
impl OperatorDescriptor {
    #[new]
    fn new(
        operator_id: LogicalStreamId,
        code_version: String,
        state_format_version: u32,
        params_hash: &[u8],
    ) -> PyResult<Self> {
        Ok(Self(op::OperatorDescriptor {
            operator_id: operator_id.0,
            code_version,
            state_format_version,
            params_hash: digest_from_bytes(params_hash)?,
        }))
    }

    /// The identity of the operator.
    #[getter]
    fn operator_id(&self) -> LogicalStreamId {
        LogicalStreamId(self.0.operator_id)
    }

    /// The version of the code.
    #[getter]
    fn code_version(&self) -> &str {
        &self.0.code_version
    }

    /// The version of the saved format.
    #[getter]
    fn state_format_version(&self) -> u32 {
        self.0.state_format_version
    }

    /// The digest of the parameters.
    #[getter]
    fn params_hash<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, self.0.params_hash.as_bytes())
    }

    fn __getnewargs__<'py>(
        &self,
        py: Python<'py>,
    ) -> (LogicalStreamId, &str, u32, Bound<'py, PyBytes>) {
        (
            self.operator_id(),
            self.code_version(),
            self.state_format_version(),
            self.params_hash(py),
        )
    }
}

/// What a computation needs from earlier keys: the operator whose state
/// carries over, the pinned inputs by role and the known start of the history.
#[pyclass(module = "perper._core", frozen, from_py_object)]
#[derive(Clone)]
pub(crate) struct StateContract(core::StateContract<i64>);

#[pymethods]
impl StateContract {
    #[new]
    #[pyo3(signature = (operator, inputs, known_start = None))]
    fn new(
        operator: OperatorDescriptor,
        inputs: BTreeMap<String, (LogicalStreamId, u64)>,
        known_start: Option<i64>,
    ) -> Self {
        Self(core::StateContract {
            operator: operator.0,
            inputs: inputs
                .into_iter()
                .map(|(role, (stream, version))| (role, (stream.0, version)))
                .collect(),
            known_start,
        })
    }
}

/// A free range whose split the caller has to compute.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
#[derive(Clone)]
pub(crate) struct SplitRequest {
    /// To be named in `apply_split` or `fail_split`.
    reservation: ReservationId,
    /// The arguments of `split_range`.
    free_range: Pair,
}

fn split_requests(found: Vec<core::SplitRequest<i64>>) -> Vec<SplitRequest> {
    found
        .into_iter()
        .map(|request| SplitRequest {
            reservation: ReservationId(request.reservation),
            free_range: pair(&request.free_range),
        })
        .collect()
}

/// What nobody needs any more.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
#[derive(Clone)]
pub(crate) struct Released {
    /// Parts that were dropped.
    cancelled_parts: Vec<PartId>,
    /// Running attempts that should stop.
    stopped_attempts: Vec<AttemptId>,
    /// Free ranges whose split is not needed.
    released_reservations: Vec<SplitRequest>,
}

impl From<core::Released<i64>> for Released {
    fn from(released: core::Released<i64>) -> Self {
        Self {
            cancelled_parts: parts(released.cancelled_parts),
            stopped_attempts: released
                .stopped_attempts
                .into_iter()
                .map(|attempt| AttemptId(attempt.id))
                .collect(),
            released_reservations: split_requests(released.released_reservations),
        }
    }
}

/// How a request was taken in.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct SubmitOutcome {
    /// `covered`, `joined`, `reserved` or `duplicate`.
    disposition: &'static str,
    /// New free ranges that wait for their split.
    split_requests: Vec<SplitRequest>,
    /// Parts planned without a split, because an end of them is excluded.
    whole_parts: Vec<PartId>,
}

/// The result of a split.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct SplitOutcome {
    /// The planned parts. Empty after a rejection.
    parts: Vec<PartId>,
    /// Why the split was refused. `None` when it was applied.
    failure: Option<String>,
    /// The requests a refused split leaves without a result.
    affected_requests: Vec<u128>,
    /// What nobody needs any more.
    released: Released,
}

impl From<core::SplitRejection<i64>> for SplitOutcome {
    fn from(rejection: core::SplitRejection<i64>) -> Self {
        Self {
            parts: Vec::new(),
            failure: Some(match rejection.failure {
                core::SplitFailure::Invalid(failure) => failure.to_string(),
                core::SplitFailure::MethodFailed(reason) => reason,
            }),
            affected_requests: requests(rejection.affected_requests),
            released: rejection.released.into(),
        }
    }
}

/// The state a part starts from.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
#[derive(Clone)]
pub(crate) struct StartState {
    /// `stateless`, `exact` or `replay`.
    kind: &'static str,
    /// `known_start` or `checkpoint`; `None` without state.
    origin: Option<&'static str>,
    /// The key of the origin.
    key: Option<i64>,
    /// Whether a checkpoint already includes its key.
    key_included: bool,
}

/// The name with the lifetime of the program.
fn known_name(name: &str, names: &[&'static str]) -> PyResult<&'static str> {
    let found = names.iter().find(|known| **known == name);
    found
        .copied()
        .ok_or_else(|| error(Kind::InvalidInput, format!("`{name}` is none of {names:?}")).into())
}

#[pymethods]
impl StartState {
    /// Coordinators make it. The constructor is for another process.
    #[new]
    fn new(
        kind: &str,
        origin: Option<&str>,
        key: Option<i64>,
        key_included: bool,
    ) -> PyResult<Self> {
        let origin = origin.map(|origin| known_name(origin, &["known_start", "checkpoint"]));
        Ok(Self {
            kind: known_name(kind, &["stateless", "exact", "replay"])?,
            origin: origin.transpose()?,
            key,
            key_included,
        })
    }

    fn __getnewargs__(&self) -> (&str, Option<&str>, Option<i64>, bool) {
        (self.kind, self.origin, self.key, self.key_included)
    }
}

impl From<core::StartState<i64>> for StartState {
    fn from(start: core::StartState<i64>) -> Self {
        let (kind, origin) = match start {
            core::StartState::Stateless => ("stateless", None),
            core::StartState::Exact(origin) => ("exact", Some(origin)),
            core::StartState::Replay(origin) => ("replay", Some(origin)),
        };
        let (origin, key, key_included) = match origin {
            None => (None, None, false),
            Some(core::StateOrigin::KnownStart(key)) => (Some("known_start"), Some(key), false),
            Some(core::StateOrigin::Checkpoint(end)) => {
                (Some("checkpoint"), Some(*end.key()), end.is_included())
            }
        };
        Self {
            kind,
            origin,
            key,
            key_included,
        }
    }
}

/// A part given to a worker.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct Assignment {
    /// The part.
    part: PartId,
    /// This execution of it.
    attempt: AttemptId,
    /// The keys to produce.
    range: Interval,
    /// The worker.
    worker: String,
    /// The state it starts from.
    start: StartState,
    /// Whether the same worker had received the same attempt before.
    redelivered: bool,
}

/// A file that holds rows of a result.
#[pyclass(module = "perper._core", frozen, eq, get_all, from_py_object)]
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct FileMeta {
    /// The path inside the table.
    path: String,
    /// The physical partition.
    physical_partition: String,
    /// The exact size.
    size_bytes: u64,
    /// The number of rows.
    record_count: u64,
}

#[pymethods]
impl FileMeta {
    #[new]
    pub(crate) fn new(
        path: String,
        physical_partition: String,
        size_bytes: u64,
        record_count: u64,
    ) -> Self {
        Self {
            path,
            physical_partition,
            size_bytes,
            record_count,
        }
    }

    fn __getnewargs__(&self) -> (&str, &str, u64, u64) {
        (
            &self.path,
            &self.physical_partition,
            self.size_bytes,
            self.record_count,
        )
    }
}

/// The answer to a report of a worker.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct AcceptOutcome {
    /// To be named in `confirm_commit`.
    publication: PublicationId,
    /// Whether nothing of the part is left to report.
    part_complete: bool,
    /// Whether the same result had been accepted before.
    duplicate: bool,
}

/// The effect of a commit.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct CommitOutcome {
    /// Requests that are now fully covered.
    completed: Vec<u128>,
    /// Requests whose readable prefix has grown.
    advanced: Vec<u128>,
    /// What nobody needs any more.
    released: Released,
    /// Whether no work is left.
    idle: bool,
}

/// The effect of comparing the state with the table.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct ReconcileOutcome {
    /// Publications that turned out to be committed.
    confirmed: Vec<PublicationId>,
    /// Publications that were refused.
    rejected: Vec<PublicationId>,
    /// Publications whose keys another result covers.
    superseded: Vec<PublicationId>,
    /// Publications whose fate is still open.
    unresolved: Vec<PublicationId>,
    /// Publications that had been settled before.
    already_settled: Vec<PublicationId>,
    /// Requests that are now fully covered.
    completed: Vec<u128>,
    /// Requests whose readable prefix has grown.
    advanced: Vec<u128>,
    /// What nobody needs any more.
    released: Released,
    /// New free ranges that wait for their split.
    split_requests: Vec<SplitRequest>,
    /// Parts planned without a split.
    whole_parts: Vec<PartId>,
    /// Whether no work is left.
    idle: bool,
}

/// What happens to the part of a failed attempt.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct FailureOutcome {
    /// The part that is assigned again as it is.
    retry: Option<PartId>,
    /// The part that was replaced, because some of it is already accepted.
    retired: Option<PartId>,
    /// The parts for the rest.
    new_parts: Vec<PartId>,
}

/// The effect of a withdrawn request.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct CancelOutcome {
    /// Whether the request was active.
    known: bool,
    /// What nobody needs any more.
    released: Released,
    /// Whether no work is left.
    idle: bool,
}

/// The effect of a new generation.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct GenerationOutcome {
    /// Attempts whose reports are refused from now on.
    fenced_attempts: Vec<AttemptId>,
    /// Requests the recovered coverage completes.
    completed: Vec<u128>,
    /// New free ranges that wait for their split.
    split_requests: Vec<SplitRequest>,
    /// Parts planned without a split.
    whole_parts: Vec<PartId>,
    /// Whether no work is left.
    idle: bool,
}

/// A planned part.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct PartState {
    /// The part.
    id: PartId,
    /// Its keys.
    range: Interval,
    /// What has been accepted of it.
    accepted: Vec<Interval>,
    /// What is still to be reported.
    unfinished: Vec<Interval>,
    /// The running attempt.
    attempt: Option<AttemptId>,
    /// The worker of the running attempt.
    worker: Option<String>,
}

/// An accepted result that waits for its commit.
#[pyclass(module = "perper._core", frozen, get_all, skip_from_py_object)]
pub(crate) struct PendingPublication {
    /// The identifier.
    id: PublicationId,
    /// The part it belongs to.
    part: PartId,
    /// The attempt that reported it.
    attempt: AttemptId,
    /// The keys.
    sub_range: Interval,
    /// The files. `None` for a range proven to be empty.
    files: Option<Vec<FileMeta>>,
}

/// Decides who computes which missing keys of one partition.
///
/// Every key is reserved once, whatever the number of requests for it, and is
/// covered only after its commit is confirmed.
#[pyclass(module = "perper._core", skip_from_py_object)]
pub(crate) struct Coordinator(core::Coordinator<i64>);

fn config(
    scope: &[u8],
    partition: String,
    prior_state: Option<StateContract>,
) -> PyResult<core::CoordinatorConfig<i64>> {
    Ok(core::CoordinatorConfig {
        scope: digest_from_bytes(scope)?,
        partition: ids::LogicalPartitionId(partition),
        prior_state: prior_state.map(|contract| contract.0),
    })
}

fn named(publications: Vec<PublicationId>) -> Vec<core::PublicationId> {
    publications.into_iter().map(|id| id.0).collect()
}

#[pymethods]
impl Coordinator {
    /// A coordinator of an empty history. `scope` comes from
    /// `computation_scope`.
    #[new]
    #[pyo3(signature = (scope, partition, prior_state = None))]
    fn new(scope: &[u8], partition: String, prior_state: Option<StateContract>) -> PyResult<Self> {
        let config = config(scope, partition, prior_state)?;
        Ok(Self(core::Coordinator::new(config)))
    }

    /// Continues from the coverage that is already committed.
    #[staticmethod]
    #[pyo3(signature = (scope, partition, generation, confirmed, table_version = None, prior_state = None))]
    fn recover(
        scope: &[u8],
        partition: String,
        generation: u64,
        confirmed: CoverageSet,
        table_version: Option<u64>,
        prior_state: Option<StateContract>,
    ) -> PyResult<Self> {
        let config = config(scope, partition, prior_state)?;
        Ok(Self(core::Coordinator::recover(
            config,
            generation,
            confirmed.0,
            table_version,
        )))
    }

    /// Asks for `[from_key, to_key]`. Only keys that are neither covered nor
    /// already in work are reserved.
    fn submit_request(
        &mut self,
        request: u128,
        from_key: i64,
        to_key: i64,
    ) -> PyResult<SubmitOutcome> {
        let outcome = self
            .0
            .submit_request(core::RequestId(request), &closed((from_key, to_key)))
            .map_err(refused)?;
        Ok(SubmitOutcome {
            disposition: match outcome.disposition {
                core::RequestDisposition::Covered => "covered",
                core::RequestDisposition::Joined => "joined",
                core::RequestDisposition::Reserved => "reserved",
                core::RequestDisposition::Duplicate => "duplicate",
            },
            split_requests: split_requests(outcome.split_requests),
            whole_parts: parts(outcome.whole_parts),
        })
    }

    /// Takes the result of `split_range`. An invalid one is refused as a whole
    /// and starts no work.
    fn apply_split(
        &mut self,
        reservation: ReservationId,
        ranges: Vec<Pair>,
    ) -> PyResult<SplitOutcome> {
        let ranges: Vec<_> = ranges.into_iter().map(closed).collect();
        let outcome = self.0.apply_split(reservation.0, &ranges);
        Ok(match outcome.map_err(refused)? {
            core::SplitOutcome::Applied {
                parts: planned,
                released,
            } => SplitOutcome {
                parts: parts(planned),
                failure: None,
                affected_requests: Vec::new(),
                released: released.into(),
            },
            core::SplitOutcome::Rejected(rejection) => rejection.into(),
        })
    }

    /// Reports that `split_range` raised an error.
    fn fail_split(&mut self, reservation: ReservationId, reason: String) -> PyResult<SplitOutcome> {
        let rejection = self.0.fail_split(reservation.0, reason);
        Ok(rejection.map_err(refused)?.into())
    }

    /// Records that the state of `operator` was saved after every key up to
    /// `through_key`, over the inputs of `contract`. A checkpoint of another
    /// operator or of other input versions is refused.
    #[pyo3(signature = (contract, through_key, through_included = true))]
    fn record_checkpoint(
        &mut self,
        contract: StateContract,
        through_key: i64,
        through_included: bool,
    ) -> PyResult<()> {
        let StateContract(contract) = contract;
        let inputs = contract.inputs.into_iter();
        let boundary = CheckpointBoundary {
            partition: self.0.config().partition.clone(),
            inputs: inputs
                .map(|(role, (stream, version))| {
                    let input = InputCheckpoint {
                        stream,
                        version,
                        position: None,
                    };
                    (role, input)
                })
                .collect(),
            cursor: None,
            last_output: None,
            complete_through: Some(bound(through_key, through_included)),
        };
        self.0
            .record_checkpoint(&contract.operator, &boundary)
            .map_err(refused)
    }

    /// Allows a part to rebuild its state from the inputs.
    fn plan_replay(&mut self, part: PartId) -> PyResult<StartState> {
        let origin = self.0.plan_replay(part.0).map_err(refused)?;
        Ok(core::StartState::Replay(origin).into())
    }

    /// Gives the worker its next part, or `None` when there is none for it.
    fn assign_next_part(
        &mut self,
        worker: String,
        max_inflight: usize,
    ) -> PyResult<Option<Assignment>> {
        let assignment = self
            .0
            .assign_next_part(&core::WorkerId(worker), max_inflight)
            .map_err(refused)?;
        Ok(assignment.map(|assignment| Assignment {
            part: PartId(assignment.part),
            attempt: AttemptId(assignment.attempt),
            range: Interval(assignment.range),
            worker: assignment.worker.0,
            start: assignment.start.into(),
            redelivered: assignment.redelivered,
        }))
    }

    /// Takes a proven interval with rows.
    fn accept_partial_publication(
        &mut self,
        attempt: AttemptId,
        sub_range: IntervalLike,
        files: Vec<FileMeta>,
    ) -> PyResult<AcceptOutcome> {
        let files = files
            .into_iter()
            .map(|file| core::FileMeta {
                path: file.path,
                physical_partition: ids::PhysicalPartitionId(file.physical_partition),
                size_bytes: file.size_bytes,
                record_count: file.record_count,
            })
            .collect();
        let sub_range = sub_range.into_core()?;
        let outcome = self
            .0
            .accept_partial_publication(attempt.0, sub_range, files);
        outcome.map(AcceptOutcome::from).map_err(refused)
    }

    /// Takes an interval that is proven to have no rows.
    fn accept_proven_empty(
        &mut self,
        attempt: AttemptId,
        sub_range: IntervalLike,
    ) -> PyResult<AcceptOutcome> {
        let outcome = self
            .0
            .accept_proven_empty(attempt.0, sub_range.into_core()?);
        outcome.map(AcceptOutcome::from).map_err(refused)
    }

    /// Turns accepted results into coverage after their commit.
    fn confirm_commit(
        &mut self,
        generation: u64,
        committed: Vec<PublicationId>,
        table_version: u64,
    ) -> PyResult<CommitOutcome> {
        let outcome = self
            .0
            .confirm_commit(generation, &named(committed), table_version)
            .map_err(refused)?;
        Ok(CommitOutcome {
            completed: requests(outcome.completed),
            advanced: requests(outcome.advanced),
            released: outcome.released.into(),
            idle: outcome.idle,
        })
    }

    /// Settles open publications against the coverage read from the table.
    fn reconcile_commit(
        &mut self,
        generation: u64,
        observed: CoverageSet,
        table_version: u64,
        committed: Vec<PublicationId>,
        rejected: Vec<PublicationId>,
    ) -> PyResult<ReconcileOutcome> {
        let outcome = self
            .0
            .reconcile_commit(
                generation,
                &observed.0,
                table_version,
                &named(committed),
                &named(rejected),
            )
            .map_err(refused)?;
        Ok(ReconcileOutcome {
            confirmed: publications(outcome.confirmed),
            rejected: publications(outcome.rejected),
            superseded: publications(outcome.superseded),
            unresolved: publications(outcome.unresolved),
            already_settled: publications(outcome.already_settled),
            completed: requests(outcome.completed),
            advanced: requests(outcome.advanced),
            released: outcome.released.into(),
            split_requests: split_requests(outcome.split_requests),
            whole_parts: parts(outcome.whole_parts),
            idle: outcome.idle,
        })
    }

    /// Reports that an attempt ended without a result.
    fn handle_worker_failure(&mut self, attempt: AttemptId) -> PyResult<FailureOutcome> {
        let outcome = self.0.handle_worker_failure(attempt.0).map_err(refused)?;
        Ok(match outcome {
            core::FailureOutcome::RetrySamePart { part } => FailureOutcome {
                retry: Some(PartId(part)),
                retired: None,
                new_parts: Vec::new(),
            },
            core::FailureOutcome::Replanned { retired, new_parts } => FailureOutcome {
                retry: None,
                retired: Some(PartId(retired)),
                new_parts: parts(new_parts),
            },
        })
    }

    /// Withdraws a request. Work other requests need goes on.
    fn cancel_request(&mut self, request: u128) -> CancelOutcome {
        let outcome = self.0.cancel_request(core::RequestId(request));
        CancelOutcome {
            known: outcome.known,
            released: outcome.released.into(),
            idle: outcome.idle,
        }
    }

    /// Takes over under a new generation, with the coverage read from the
    /// table. Reports of earlier attempts are refused from then on.
    #[pyo3(signature = (generation, recovered, table_version = None))]
    fn advance_generation(
        &mut self,
        generation: u64,
        recovered: CoverageSet,
        table_version: Option<u64>,
    ) -> PyResult<GenerationOutcome> {
        let outcome = self
            .0
            .advance_generation(generation, recovered.0, table_version)
            .map_err(refused)?;
        Ok(GenerationOutcome {
            fenced_attempts: outcome
                .fenced_attempts
                .into_iter()
                .map(|attempt| AttemptId(attempt.id))
                .collect(),
            completed: requests(outcome.completed),
            split_requests: split_requests(outcome.split_requests),
            whole_parts: parts(outcome.whole_parts),
            idle: outcome.idle,
        })
    }

    /// The current generation.
    #[getter]
    fn generation(&self) -> u64 {
        self.0.generation()
    }

    /// The last known version of the table.
    #[getter]
    fn table_version(&self) -> Option<u64> {
        self.0.table_version()
    }

    /// The committed keys.
    #[getter]
    fn confirmed(&self) -> CoverageSet {
        let confirmed: &CoreCoverage<i64> = self.0.confirmed();
        CoverageSet(confirmed.clone())
    }

    /// Whether no work is left.
    #[getter]
    fn is_idle(&self) -> bool {
        self.0.is_idle()
    }

    /// The keys of a range that are not committed. Reserves nothing.
    fn find_gaps(&self, from_key: i64, to_key: i64) -> PyResult<Vec<Interval>> {
        let gaps = self.0.find_gaps(&closed((from_key, to_key)));
        gaps.map(intervals).map_err(range_error)
    }

    /// The committed keys at the start of a range.
    fn readable_prefix(&self, from_key: i64, to_key: i64) -> PyResult<Option<Interval>> {
        let prefix = self.0.readable_prefix(&closed((from_key, to_key)));
        Ok(prefix.map_err(range_error)?.map(Interval))
    }

    /// The planned parts.
    fn parts(&self) -> Vec<PartState> {
        let parts = self.0.parts().iter();
        parts
            .map(|part| PartState {
                id: PartId(part.id),
                range: Interval(part.range.clone()),
                accepted: intervals(part.accepted.intervals().iter().cloned()),
                unfinished: intervals(part.unfinished()),
                attempt: part.attempt.as_ref().map(|attempt| AttemptId(attempt.id)),
                worker: part
                    .attempt
                    .as_ref()
                    .map(|attempt| attempt.worker.0.clone()),
            })
            .collect()
    }

    /// The parts that cannot start before an earlier state exists.
    fn parts_waiting_for_state(&self) -> Vec<PartId> {
        parts(self.0.parts_waiting_for_state())
    }

    /// The ends of the recorded checkpoints: the key and whether it is included.
    fn state_boundaries(&self) -> Vec<(i64, bool)> {
        let boundaries = self.0.state_boundaries().iter();
        boundaries
            .map(|end: &KeyBound<i64>| (*end.key(), end.is_included()))
            .collect()
    }

    /// The free ranges that wait for their split.
    fn reservations(&self) -> Vec<SplitRequest> {
        split_requests(self.0.reservations().cloned().collect())
    }

    /// The accepted results that wait for their commit.
    fn pending_publications(&self) -> Vec<PendingPublication> {
        let pending = self.0.pending_publications().iter();
        pending
            .map(|publication| PendingPublication {
                id: PublicationId(publication.id),
                part: PartId(publication.part),
                attempt: AttemptId(publication.attempt),
                sub_range: Interval(publication.sub_range.clone()),
                files: match &publication.evidence {
                    core::PublicationEvidence::ProvenEmpty => None,
                    core::PublicationEvidence::Rows { files } => Some(
                        files
                            .iter()
                            .map(|file| FileMeta {
                                path: file.path.clone(),
                                physical_partition: file.physical_partition.0.clone(),
                                size_bytes: file.size_bytes,
                                record_count: file.record_count,
                            })
                            .collect(),
                    ),
                },
            })
            .collect()
    }

    /// The active requests with their ranges.
    fn active_requests(&self) -> Vec<(u128, Interval)> {
        let requests = self.0.active_requests();
        requests
            .map(|(request, range)| (request.0, Interval(range.clone())))
            .collect()
    }

    /// The requests that need a part.
    fn interests_of(&self, part: PartId) -> Vec<u128> {
        requests(self.0.interests_of(part.0))
    }

    /// Counters since the coordinator was created.
    fn stats(&self) -> BTreeMap<&'static str, u64> {
        let stats = self.0.stats();
        BTreeMap::from([
            ("split_requests", stats.split_requests),
            ("parts_planned", stats.parts_planned),
            ("assignments", stats.assignments),
            ("redeliveries", stats.redeliveries),
            ("accepted_publications", stats.accepted_publications),
            ("duplicate_reports", stats.duplicate_reports),
            ("rejected_reports", stats.rejected_reports),
            ("retries", stats.retries),
            ("replans", stats.replans),
            ("commits", stats.commits),
            ("reconciliations", stats.reconciliations),
        ])
    }
}

impl From<core::AcceptOutcome> for AcceptOutcome {
    fn from(outcome: core::AcceptOutcome) -> Self {
        match outcome {
            core::AcceptOutcome::Accepted {
                publication,
                part_complete,
            } => Self {
                publication: PublicationId(publication),
                part_complete,
                duplicate: false,
            },
            core::AcceptOutcome::Duplicate { publication } => Self {
                publication: PublicationId(publication),
                part_complete: false,
                duplicate: true,
            },
        }
    }
}

fn live_refused(failure: core::LiveAssignmentError) -> PyErr {
    error(Kind::Coordinator, failure).into()
}

/// The live shards of a dataset under one generation.
///
/// A shard is one connection. It has at most one active assignment, may feed
/// several partitions and may share a partition with other shards. A partition
/// is complete up to the lowest watermark of the shards that feed it.
#[pyclass(module = "perper._core", skip_from_py_object)]
pub(crate) struct LiveAssignmentTable(core::LiveAssignmentTable<i64>);

#[pymethods]
impl LiveAssignmentTable {
    #[new]
    fn new(generation: u64) -> Self {
        Self(core::LiveAssignmentTable::new(generation))
    }

    /// The generation of the assignments.
    #[getter]
    fn generation(&self) -> u64 {
        self.0.generation()
    }

    /// Gives a free shard to a worker. Returns the attempt it reports with.
    fn assign_live(
        &mut self,
        worker: String,
        shard: String,
        partitions: Vec<String>,
    ) -> PyResult<AttemptId> {
        let partitions = partitions.into_iter().map(ids::LogicalPartitionId);
        let attempt = self
            .0
            .assign_live(core::WorkerId(worker), core::ShardId(shard), partitions);
        attempt.map(AttemptId).map_err(live_refused)
    }

    /// Ends an assignment.
    fn release_live(&mut self, attempt: AttemptId) -> PyResult<()> {
        let released = self.0.release_live(attempt.0);
        released.map(|_| ()).map_err(live_refused)
    }

    /// Moves a shard to another worker under a new attempt. The worker before
    /// is refused from then on, the watermark stays.
    fn replace_live(&mut self, attempt: AttemptId, worker: String) -> PyResult<AttemptId> {
        let replaced = self.0.replace_live(attempt.0, core::WorkerId(worker));
        replaced.map(AttemptId).map_err(live_refused)
    }

    /// Begins the next session of a connection and returns its number.
    fn reconnect(&mut self, attempt: AttemptId) -> PyResult<u64> {
        self.0.reconnect(attempt.0).map_err(live_refused)
    }

    /// Records up to which key a shard is complete.
    fn record_progress(
        &mut self,
        attempt: AttemptId,
        epoch: u64,
        watermark: Option<i64>,
    ) -> PyResult<()> {
        let recorded = self.0.record_progress(attempt.0, epoch, None, watermark);
        recorded.map_err(live_refused)
    }

    /// Checks that a delivery comes from the active assignment and session of
    /// a shard that feeds the partition.
    fn validate_report(&self, attempt: AttemptId, epoch: u64, partition: String) -> PyResult<()> {
        let partition = ids::LogicalPartitionId(partition);
        let valid = self.0.validate_report(attempt.0, epoch, &partition);
        valid.map_err(live_refused)
    }

    /// Up to which key a partition is complete, or `None` while one of its
    /// shards has not reported yet.
    fn series_watermark(&self, partition: String) -> Option<i64> {
        let partition = ids::LogicalPartitionId(partition);
        self.0.series_watermark(&partition).copied()
    }

    /// The active shards: name, attempt, worker, session and watermark.
    #[getter]
    fn shards(&self) -> Vec<(&str, AttemptId, &str, u64, Option<i64>)> {
        let shards = self.0.shards().iter();
        shards
            .map(|held| {
                let (shard, worker) = (held.shard.0.as_str(), held.worker.0.as_str());
                let attempt = AttemptId(held.attempt);
                (shard, attempt, worker, held.epoch, held.watermark)
            })
            .collect()
    }
}
