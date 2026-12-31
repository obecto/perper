//! Event, time, state and checkpoint contracts of a stream function (spec §3.3).
//!
//! One implementation of [`EventOperator`] serves local Python calls, a
//! distributed worker and a program that embeds it. Inputs are borrowed for the
//! duration of a step and results are written into an output target the caller
//! owns, so a step needs no allocation, no `'static` data and no shared
//! ownership.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

use crate::identity::{Digest, LogicalPartitionId, LogicalStreamId};
use crate::interval::Bound;

/// Which input of an operator or of an embedded program an event arrived on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InputPort(pub u16);

/// The exact position of a record: its key and its place among equal keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventPosition<K> {
    /// The key, which is also the logical time of the record.
    pub key: K,
    /// The place of the record inside its equal-key group, in source order.
    pub seq: u64,
}

/// One input event. `V` may borrow, e.g. `&[f32]` or `(&[f32], &[bool])`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event<K, V> {
    /// The input the event arrived on.
    pub input: InputPort,
    /// The position of the event on that input.
    pub position: EventPosition<K>,
    /// The payload.
    pub value: V,
}

impl<K, V> Event<K, V> {
    /// Builds an event.
    pub const fn new(input: InputPort, key: K, seq: u64, value: V) -> Self {
        Self {
            input,
            position: EventPosition { key, seq },
            value,
        }
    }
}

/// One keyed result written to an [`OutputSink`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Emitted<K, V> {
    /// The key of the result.
    pub key: K,
    /// The value of the result.
    pub value: V,
}

/// A result that may be unavailable for a stated reason.
///
/// The reasons are kept apart because the start of a stream, a known empty
/// span and lost records mean different things to a consumer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Validity<T> {
    /// The result is available.
    Valid(T),
    /// The result is unavailable.
    Invalid(InvalidReason),
}

impl<T> Validity<T> {
    /// The value, when available.
    pub fn valid(self) -> Option<T> {
        match self {
            Self::Valid(value) => Some(value),
            Self::Invalid(_) => None,
        }
    }
}

/// Why a result is unavailable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InvalidReason {
    /// The stream has not yet delivered enough history.
    InsufficientHistory,
    /// State was lost in an interruption and has not been rebuilt yet.
    Interrupted,
}

/// A failure inside an operator step. It never carries allocated data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperatorError {
    /// The caller-owned output target cannot hold another result.
    OutputCapacityExceeded,
    /// A result does not fit its numeric type.
    ArithmeticOverflow,
    /// The operator has no such input.
    UnknownInput(InputPort),
    /// The input violates the operator contract.
    InvalidInput(&'static str),
    /// A step does not follow the previous one in the deterministic order.
    StepOutOfOrder,
}

impl fmt::Display for OperatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutputCapacityExceeded => write!(f, "the output target is full"),
            Self::ArithmeticOverflow => write!(f, "a result does not fit its numeric type"),
            Self::UnknownInput(port) => write!(f, "the operator has no input {}", port.0),
            Self::InvalidInput(reason) => write!(f, "invalid input: {reason}"),
            Self::StepOutOfOrder => write!(f, "the step is out of order"),
        }
    }
}

impl std::error::Error for OperatorError {}

/// A caller-owned target for keyed results.
pub trait OutputSink<K, V> {
    /// Appends one result, or reports that the target is full.
    fn emit(&mut self, key: K, value: V) -> Result<(), OperatorError>;
}

impl<K, V> OutputSink<K, V> for Vec<Emitted<K, V>> {
    fn emit(&mut self, key: K, value: V) -> Result<(), OperatorError> {
        self.push(Emitted { key, value });
        Ok(())
    }
}

/// Which state an interruption invalidates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptionScope<K> {
    /// All state of the operator.
    AllState,
    /// State derived from one input.
    Input(InputPort),
    /// State derived from keys at or after this key.
    KeysFrom(K),
}

/// Why state was interrupted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InterruptionReason {
    /// Records of an input were lost or are unrecoverable.
    InputGap,
    /// A step exceeded its prepared capacity.
    CapacityExceeded,
    /// The program asked for a fresh start.
    Requested,
}

/// An explicit interruption with its scope and reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interruption<K> {
    /// Which state is lost.
    pub scope: InterruptionScope<K>,
    /// Why it is lost.
    pub reason: InterruptionReason,
}

/// What binds serialized state to the code that can read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperatorDescriptor {
    /// The logical stream the operator computes.
    pub operator_id: LogicalStreamId,
    /// The version of the computation code.
    pub code_version: String,
    /// The version of the serialized state layout.
    pub state_format_version: u32,
    /// The digest of the normalized parameters.
    pub params_hash: Digest,
}

/// Why a checkpoint cannot be restored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestoreError {
    /// The checkpoint belongs to another logical stream.
    OperatorMismatch,
    /// The checkpoint was taken by another version of the code.
    CodeVersionMismatch,
    /// The checkpoint uses another state layout.
    StateFormatMismatch,
    /// The checkpoint was taken with other parameters.
    ParamsMismatch,
    /// The checkpoint belongs to another logical partition.
    PartitionMismatch,
    /// The inputs of the checkpoint and of the computation differ for a role.
    InputMismatch {
        /// The role whose stream, version or presence differs.
        role: String,
    },
    /// The state payload cannot be decoded.
    CorruptState(&'static str),
}

impl fmt::Display for RestoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OperatorMismatch => write!(f, "the checkpoint belongs to another stream"),
            Self::CodeVersionMismatch => write!(f, "the checkpoint has another code version"),
            Self::StateFormatMismatch => write!(f, "the checkpoint has another state format"),
            Self::ParamsMismatch => write!(f, "the checkpoint has other parameters"),
            Self::PartitionMismatch => write!(f, "the checkpoint belongs to another partition"),
            Self::InputMismatch { role } => write!(f, "input `{role}` differs from the checkpoint"),
            Self::CorruptState(reason) => write!(f, "corrupt state: {reason}"),
        }
    }
}

impl std::error::Error for RestoreError {}

/// A stream function with explicit event, time and state transitions.
///
/// `Input<'a>` is the borrowed payload of one event and `Output<'o>` is the
/// caller-owned target results are written into: a sink of keyed records such
/// as `dyn OutputSink<K, V>`, or plain buffers such as
/// `(&'o mut [f32], &'o mut [bool])`. Operators are `Send` so a prepared plan
/// can move to its thread; they need not be `Sync`.
///
/// Contract:
/// - a failed step leaves the state as it was before the step;
/// - one event at a time, arbitrary batches and a whole interval give the same
///   ordered results and the same final state;
/// - wall-clock time, publication thresholds and transport batch ends never
///   reach the operator: logical time advances only through `on_time`.
pub trait EventOperator: Send {
    /// The key, which is also the logical time.
    type Key;
    /// The payload of one event, borrowed for the step.
    type Input<'a>;
    /// The caller-owned output target.
    type Output<'o>: ?Sized;

    /// What binds the serialized state to this code and these parameters.
    fn descriptor(&self) -> &OperatorDescriptor;

    /// Takes one event, updates the state and writes zero or more ordered results.
    fn on_event(
        &mut self,
        event: &Event<Self::Key, Self::Input<'_>>,
        out: &mut Self::Output<'_>,
    ) -> Result<(), OperatorError>;

    /// Takes a logical moment. The function may produce a result without a new record.
    fn on_time(
        &mut self,
        time: &Self::Key,
        out: &mut Self::Output<'_>,
    ) -> Result<(), OperatorError>;

    /// Handles an explicit interruption. The definition states which state is
    /// lost and when results are valid again.
    ///
    /// An interruption of [`InterruptionScope::AllState`] leaves a state that
    /// depends only on the definition and the reason, not on the steps
    /// before it. A replay relies on this: it applies a recorded reset
    /// without the step that overran.
    fn reset(&mut self, interruption: &Interruption<Self::Key>);

    /// Appends the state between two steps, pending timers and partial groups included.
    fn snapshot(&self, payload: &mut Vec<u8>);

    /// Replaces the state with a snapshot. On error the state is unchanged.
    fn restore(&mut self, payload: &[u8]) -> Result<(), RestoreError>;

    /// Processes an ordered run of events. The default steps one by one; an
    /// override must give the same results and final state.
    fn process_batch<'a, I>(
        &mut self,
        events: I,
        out: &mut Self::Output<'_>,
    ) -> Result<(), OperatorError>
    where
        I: IntoIterator<Item = Event<Self::Key, Self::Input<'a>>>,
    {
        events
            .into_iter()
            .try_for_each(|event| self.on_event(&event, &mut *out))
    }
}

/// One step of a replayable schedule: a logical moment or an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step<K, V> {
    /// The timer for a logical moment.
    Time(K),
    /// An input event.
    Event(Event<K, V>),
}

impl<K, V> Step<K, V> {
    /// The key the step happens at.
    pub fn key(&self) -> &K {
        match self {
            Self::Time(time) => time,
            Self::Event(event) => &event.position.key,
        }
    }
}

/// Where a step stands among the steps of its key.
///
/// The derived order is the canonical order of execution: timers come before
/// events, and events are ordered by input and then by their place among
/// equal keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StepPhase {
    /// Timers of the key have run and no event of the key yet.
    Timers {
        /// How many timers have run at the key.
        fired: u64,
    },
    /// Events of the key are running.
    Events {
        /// The input of the last event.
        input: InputPort,
        /// The place of the last event inside its equal-key group.
        seq: u64,
    },
}

/// How the steps of a run follow one another.
///
/// The timer for `t` runs after all events below `t` and before the events
/// with key exactly `t`. That order applies to everything that is waiting
/// when a step runs. What arrives later comes later, whatever its input and
/// its place, and a replay follows the order the run recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StepOrdering {
    /// Everything is waiting: a stored history, or one batch of waiting
    /// steps. The steps come in the order of [`merge_steps`]: by key, timers
    /// before events, events by input and then by their place inside the
    /// equal-key group. Delivering a position twice is refused like any
    /// other regression.
    Canonical,
    /// The order in which a live run carried its steps out. An event of key
    /// `t` may follow any earlier step of key `t`: it arrived after that
    /// step had run. The key still never decreases and a timer for `t` still
    /// never follows an event of key `t`. A step is identified by its number
    /// in the sequence, see [`RecordedStep`].
    Recorded,
}

/// The position of the last step carried out (spec §3.3, rule "before `t`").
///
/// This is the one ordering contract of historical and embedded execution.
/// A step is admitted only when it may follow the cursor:
///
/// - a timer is admitted at a later key, or at the same key while no event
///   of that key has run; several timers may share a key and are counted;
/// - an event is admitted at a later key or after the timers of its own
///   key. After an event of its own key it is admitted under
///   [`StepOrdering::Canonical`] when its `(input, seq)` is larger, and
///   under [`StepOrdering::Recorded`] always.
///
/// The ordering says how the next step is admitted; it is not a property of
/// the cursor. A history replayed in canonical order can therefore go on
/// live in recorded order from the same cursor.
///
/// Every step carried out gets the next number of one sequence. A checkpoint
/// stores the whole cursor, which is enough to resume between two timers or
/// two events of one key, in either ordering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StepCursor<K> {
    /// The key of the last step.
    pub key: K,
    /// Where the last step stands among the steps of that key.
    pub phase: StepPhase,
    /// The number of the last step in the sequence of all steps carried
    /// out. The first step has number 1.
    pub step_seq: u64,
}

impl<K: Ord + Clone> StepCursor<K> {
    /// The number the step after `last` gets, or `None` when the sequence
    /// is exhausted.
    fn following_seq(last: Option<&Self>) -> Option<u64> {
        match last {
            None => Some(1),
            Some(last) => last.step_seq.checked_add(1),
        }
    }

    /// The cursor after a timer for `time` follows `last`, or `None` when
    /// the timer would be out of order. The rule is the same in both
    /// orderings.
    pub fn after_timer(last: Option<&Self>, time: &K) -> Option<Self> {
        let fired = match last {
            None => 1,
            Some(last) => match (time.cmp(&last.key), last.phase) {
                (Ordering::Less, _) | (Ordering::Equal, StepPhase::Events { .. }) => return None,
                (Ordering::Greater, _) => 1,
                (Ordering::Equal, StepPhase::Timers { fired }) => fired.saturating_add(1),
            },
        };
        Some(Self {
            key: time.clone(),
            phase: StepPhase::Timers { fired },
            step_seq: Self::following_seq(last)?,
        })
    }

    /// The cursor after an event on `input` at `position` follows `last`
    /// under `ordering`, or `None` when the event would be out of order.
    pub fn after_event(
        last: Option<&Self>,
        ordering: StepOrdering,
        input: InputPort,
        position: &EventPosition<K>,
    ) -> Option<Self> {
        let phase = StepPhase::Events {
            input,
            seq: position.seq,
        };
        let admitted = match last {
            None => true,
            Some(last) => match position.key.cmp(&last.key) {
                Ordering::Less => false,
                Ordering::Greater => true,
                Ordering::Equal => match ordering {
                    StepOrdering::Canonical => phase > last.phase,
                    StepOrdering::Recorded => true,
                },
            },
        };
        if !admitted {
            return None;
        }
        Some(Self {
            key: position.key.clone(),
            phase,
            step_seq: Self::following_seq(last)?,
        })
    }

    /// The cursor after `step` follows `last` under `ordering`, or `None`
    /// when the step would be out of order.
    pub fn after_step<V>(
        last: Option<&Self>,
        ordering: StepOrdering,
        step: &Step<K, V>,
    ) -> Option<Self> {
        match step {
            Step::Time(time) => Self::after_timer(last, time),
            Step::Event(event) => Self::after_event(last, ordering, event.input, &event.position),
        }
    }

    /// The cursor after the recorded step follows `last`, or `None` when it
    /// would be out of order or its number is not the next one.
    pub fn after_recorded<V>(last: Option<&Self>, recorded: &RecordedStep<K, V>) -> Option<Self> {
        Self::after_step(last, StepOrdering::Recorded, &recorded.step)
            .filter(|next| next.step_seq == recorded.step_seq)
    }
}

/// How a run carried a step out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StepOutcome {
    /// The step was applied and its results count.
    Applied,
    /// The step was not applied. All state of the nodes it affects was reset
    /// for this reason instead, and it has no results.
    Interrupted(InterruptionReason),
}

/// One step together with its number in the sequence a run carried its
/// steps out in, and with what came of it. A tape of these replays the run
/// exactly.
///
/// The outcome is part of the tape because the steps alone do not determine
/// it: whether a step overran a capacity depends on the buffers of the run.
/// A replay follows the recorded outcome, whatever room it has itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordedStep<K, V> {
    /// The number of the step. The first step of a run has number 1.
    pub step_seq: u64,
    /// The step.
    pub step: Step<K, V>,
    /// How the run carried the step out.
    pub outcome: StepOutcome,
}

/// Compares two steps in the order of [`StepOrdering::Canonical`].
///
/// Timers of one key compare equal: they run in the order they are given.
pub fn step_order<K: Ord, V>(a: &Step<K, V>, b: &Step<K, V>) -> Ordering {
    fn phase<K, V>(step: &Step<K, V>) -> StepPhase {
        match step {
            Step::Time(_) => StepPhase::Timers { fired: 0 },
            Step::Event(event) => StepPhase::Events {
                input: event.input,
                seq: event.position.seq,
            },
        }
    }
    a.key().cmp(b.key()).then_with(|| phase(a).cmp(&phase(b)))
}

/// Merges waiting events and timers into the order of
/// [`StepOrdering::Canonical`].
pub fn merge_steps<K: Ord, V>(events: Vec<Event<K, V>>, timers: Vec<K>) -> Vec<Step<K, V>> {
    let mut steps: Vec<Step<K, V>> = timers
        .into_iter()
        .map(Step::Time)
        .chain(events.into_iter().map(Step::Event))
        .collect();
    steps.sort_by(step_order);
    steps
}

/// Feeds steps to an operator one at a time, starting after `cursor`.
///
/// Every step is checked against the cursor under `ordering` first, exactly
/// as an embedded plan does, so a step that is out of order stops the run
/// with [`OperatorError::StepOutOfOrder`] before it reaches the operator. On
/// return the cursor stands at the last step carried out.
pub fn run_steps<'a, O, I>(
    operator: &mut O,
    ordering: StepOrdering,
    cursor: &mut Option<StepCursor<O::Key>>,
    steps: I,
    out: &mut O::Output<'_>,
) -> Result<(), OperatorError>
where
    O: EventOperator,
    O::Key: Ord + Clone,
    I: IntoIterator<Item = Step<O::Key, O::Input<'a>>>,
{
    steps.into_iter().try_for_each(|step| {
        let next = StepCursor::after_step(cursor.as_ref(), ordering, &step)
            .ok_or(OperatorError::StepOutOfOrder)?;
        carry_out(operator, &step, out)?;
        *cursor = Some(next);
        Ok(())
    })
}

/// Replays the tape of a run: the steps in the order they were carried out.
///
/// Each step must carry the number that follows the cursor and must be
/// admitted under [`StepOrdering::Recorded`]. A step that was skipped,
/// repeated or moved stops the replay with
/// [`OperatorError::StepOutOfOrder`] before it reaches the operator.
///
/// A step the run recorded as [`StepOutcome::Interrupted`] resets the
/// operator at its place in the sequence and writes nothing, even when
/// `out` has room for its results.
pub fn replay_steps<'a, O, I>(
    operator: &mut O,
    cursor: &mut Option<StepCursor<O::Key>>,
    tape: I,
    out: &mut O::Output<'_>,
) -> Result<(), OperatorError>
where
    O: EventOperator,
    O::Key: Ord + Clone,
    I: IntoIterator<Item = RecordedStep<O::Key, O::Input<'a>>>,
{
    tape.into_iter().try_for_each(|recorded| {
        let next = StepCursor::after_recorded(cursor.as_ref(), &recorded)
            .ok_or(OperatorError::StepOutOfOrder)?;
        match recorded.outcome {
            StepOutcome::Applied => carry_out(operator, &recorded.step, out)?,
            StepOutcome::Interrupted(reason) => operator.reset(&Interruption {
                scope: InterruptionScope::AllState,
                reason,
            }),
        }
        *cursor = Some(next);
        Ok(())
    })
}

fn carry_out<O: EventOperator>(
    operator: &mut O,
    step: &Step<O::Key, O::Input<'_>>,
    out: &mut O::Output<'_>,
) -> Result<(), OperatorError> {
    match step {
        Step::Time(time) => operator.on_time(time, out),
        Step::Event(event) => operator.on_event(event, out),
    }
}

/// What a live input does with a key below the last accepted key.
///
/// Equal keys are never late. The decision is part of the definition and is
/// recorded, so a replay makes the same choice (spec §3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LateKeyPolicy {
    /// Refuse the record and report it.
    Reject,
    /// Keep the source key and deliver the record as a revision of history.
    RouteAsRevision,
    /// Deliver the record at the last accepted key. The source key is preserved.
    ClampMonotonic,
}

/// The recorded outcome of [`LateKeyPolicy::admit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyAdmission<K> {
    /// The key is not below the last accepted key.
    InOrder {
        /// The key the record is delivered at.
        key: K,
    },
    /// The late record is refused.
    Rejected {
        /// The key the source reported.
        source_key: K,
        /// The last accepted key.
        last_key: K,
    },
    /// The late record is delivered as a revision at its own key.
    Revision {
        /// The key the source reported.
        source_key: K,
    },
    /// The late record is delivered at the last accepted key.
    Clamped {
        /// The key the record is delivered at.
        key: K,
        /// The key the source reported, kept as data.
        source_key: K,
    },
}

impl LateKeyPolicy {
    /// Decides how a record with `source_key` enters a live input whose last
    /// accepted key is `last_key`.
    pub fn admit<K: Ord + Clone>(self, last_key: Option<&K>, source_key: K) -> KeyAdmission<K> {
        match last_key {
            Some(last) if source_key < *last => match self {
                Self::Reject => KeyAdmission::Rejected {
                    source_key,
                    last_key: last.clone(),
                },
                Self::RouteAsRevision => KeyAdmission::Revision { source_key },
                Self::ClampMonotonic => KeyAdmission::Clamped {
                    key: last.clone(),
                    source_key,
                },
            },
            _ => KeyAdmission::InOrder { key: source_key },
        }
    }
}

/// The pinned state of one input at a checkpoint boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputCheckpoint<K> {
    /// The input stream.
    pub stream: LogicalStreamId,
    /// The published version of the input.
    pub version: u64,
    /// The last record consumed, or `None` before the first.
    pub position: Option<EventPosition<K>>,
}

/// The boundary a checkpoint is taken at: positions and state are captured together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointBoundary<K> {
    /// The logical partition the state belongs to.
    pub partition: LogicalPartitionId,
    /// The pinned inputs, keyed by role.
    pub inputs: BTreeMap<String, InputCheckpoint<K>>,
    /// The last step carried out: the logical time reached and where the
    /// step stands among the timers and events of that key. A restoring
    /// computation continues after it.
    pub cursor: Option<StepCursor<K>>,
    /// The last result produced.
    pub last_output: Option<EventPosition<K>>,
    /// The end of the keys whose steps the state holds completely, as the
    /// run that captured the state established it: it had carried out every
    /// step with a key up to this bound and knew that none was left. The
    /// cursor cannot show that. It may stand at an earlier key when the
    /// inputs are sparse, and at the last key while more steps of that key
    /// are still to come.
    ///
    /// `None` marks a checkpoint in the middle of a key. It resumes the run
    /// that took it and is never the exact state before a later key.
    pub complete_through: Option<Bound<K>>,
}

impl<K> CheckpointBoundary<K> {
    /// Checks that state written by `saved` at this boundary may be applied
    /// to `operator` for `target`.
    ///
    /// The check needs no state payload, so whoever holds only the
    /// description of a checkpoint can verify it.
    pub fn check_compatible(
        &self,
        saved: &OperatorDescriptor,
        operator: &OperatorDescriptor,
        target: &RestoreTarget,
    ) -> Result<(), RestoreError> {
        if saved.operator_id != operator.operator_id {
            return Err(RestoreError::OperatorMismatch);
        }
        if saved.code_version != operator.code_version {
            return Err(RestoreError::CodeVersionMismatch);
        }
        if saved.state_format_version != operator.state_format_version {
            return Err(RestoreError::StateFormatMismatch);
        }
        if saved.params_hash != operator.params_hash {
            return Err(RestoreError::ParamsMismatch);
        }
        if self.partition != target.partition {
            return Err(RestoreError::PartitionMismatch);
        }
        let roles = self.inputs.keys().chain(target.inputs.keys());
        for role in roles {
            let saved = self
                .inputs
                .get(role)
                .map(|input| (input.stream, input.version));
            if saved != target.inputs.get(role).copied() {
                return Err(RestoreError::InputMismatch { role: role.clone() });
            }
        }
        Ok(())
    }
}

/// What a restoring computation is pinned to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreTarget {
    /// The logical partition being computed.
    pub partition: LogicalPartitionId,
    /// The stream and version of every input, keyed by role.
    pub inputs: BTreeMap<String, (LogicalStreamId, u64)>,
}

/// A checkpoint of accumulated state, bound to everything it depends on.
///
/// A checkpoint whose function version, state format, parameters, partition
/// or input versions differ from the restoring computation is never applied:
/// unknown compatibility means separate results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointEnvelope<K> {
    /// The code and parameters that wrote the state.
    pub operator: OperatorDescriptor,
    /// The boundary the state was captured at.
    pub boundary: CheckpointBoundary<K>,
    /// The serialized state.
    pub state: Vec<u8>,
}

impl<K> CheckpointEnvelope<K> {
    /// Captures the state of `operator` at `boundary`.
    pub fn capture<O>(operator: &O, boundary: CheckpointBoundary<K>) -> Self
    where
        O: EventOperator<Key = K>,
    {
        let mut state = Vec::new();
        operator.snapshot(&mut state);
        Self {
            operator: operator.descriptor().clone(),
            boundary,
            state,
        }
    }

    /// Checks that the checkpoint may be applied to `operator` for `target`.
    pub fn check_compatible(
        &self,
        operator: &OperatorDescriptor,
        target: &RestoreTarget,
    ) -> Result<(), RestoreError> {
        self.boundary
            .check_compatible(&self.operator, operator, target)
    }

    /// Restores the state into `operator` after the strict compatibility check.
    pub fn restore_into<O>(
        &self,
        operator: &mut O,
        target: &RestoreTarget,
    ) -> Result<(), RestoreError>
    where
        O: EventOperator<Key = K>,
    {
        self.check_compatible(operator.descriptor(), target)?;
        operator.restore(&self.state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(input: u16, key: i64, seq: u64) -> Event<i64, &'static str> {
        Event::new(InputPort(input), key, seq, "payload")
    }

    #[test]
    fn timer_runs_after_earlier_events_and_before_events_at_the_same_key() {
        let events = vec![
            event(0, 5, 0),
            event(0, 4, 0),
            event(0, 6, 0),
            event(0, 5, 1),
        ];
        let steps = merge_steps(events, vec![6, 5]);
        assert_eq!(
            steps,
            vec![
                Step::Event(event(0, 4, 0)),
                Step::Time(5),
                Step::Event(event(0, 5, 0)),
                Step::Event(event(0, 5, 1)),
                Step::Time(6),
                Step::Event(event(0, 6, 0)),
            ]
        );
    }

    #[test]
    fn equal_keys_are_ordered_by_input_then_by_position() {
        let events = vec![
            event(1, 7, 0),
            event(0, 7, 1),
            event(1, 7, 1),
            event(0, 7, 0),
        ];
        let order: Vec<(u16, u64)> = merge_steps(events, vec![])
            .iter()
            .map(|step| match step {
                Step::Event(event) => (event.input.0, event.position.seq),
                Step::Time(_) => unreachable!(),
            })
            .collect();
        assert_eq!(order, vec![(0, 0), (0, 1), (1, 0), (1, 1)]);
    }

    #[test]
    fn the_cursor_admits_exactly_the_steps_that_come_later_in_the_order() {
        let steps = merge_steps(
            vec![
                event(1, 7, 1),
                event(0, 7, 0),
                event(0, 7, 3),
                event(1, 7, 0),
                event(0, 9, 0),
                event(0, 4, 2),
            ],
            vec![7, 9, 7],
        );
        // The sorted run is admitted step by step.
        let mut cursor = None;
        for step in &steps {
            cursor = Some(
                StepCursor::after_step(cursor.as_ref(), StepOrdering::Canonical, step).unwrap(),
            );
        }
        assert_eq!(
            cursor,
            Some(StepCursor {
                key: 9,
                phase: StepPhase::Events {
                    input: InputPort(0),
                    seq: 0
                },
                step_seq: steps.len() as u64,
            })
        );
        // Any step is refused right after a step that sorts later, and an
        // event is refused right after itself.
        for (later_index, later) in steps.iter().enumerate() {
            let after_later = StepCursor::after_step(None, StepOrdering::Canonical, later);
            for earlier in &steps[..later_index] {
                if step_order(earlier, later) == Ordering::Less {
                    assert_eq!(
                        StepCursor::after_step(
                            after_later.as_ref(),
                            StepOrdering::Canonical,
                            earlier
                        ),
                        None,
                        "{earlier:?} after {later:?}"
                    );
                }
            }
            if matches!(later, Step::Event(_)) {
                assert_eq!(
                    StepCursor::after_step(after_later.as_ref(), StepOrdering::Canonical, later),
                    None
                );
            }
        }
    }

    #[test]
    fn timers_of_one_key_are_counted_and_precede_its_events() {
        let first = StepCursor::after_timer(None, &5).unwrap();
        let second = StepCursor::after_timer(Some(&first), &5).unwrap();
        assert_eq!(first.phase, StepPhase::Timers { fired: 1 });
        assert_eq!(second.phase, StepPhase::Timers { fired: 2 });
        assert_eq!(
            StepCursor::after_timer(Some(&second), &6).map(|cursor| cursor.phase),
            Some(StepPhase::Timers { fired: 1 })
        );
        assert_eq!(StepCursor::after_timer(Some(&second), &4), None);

        let position = EventPosition { key: 5, seq: 0 };
        for ordering in [StepOrdering::Canonical, StepOrdering::Recorded] {
            let at_event =
                StepCursor::after_event(Some(&second), ordering, InputPort(0), &position).unwrap();
            assert_eq!(at_event.step_seq, 3);
            assert_eq!(StepCursor::after_timer(Some(&at_event), &5), None);
            assert!(StepCursor::after_timer(Some(&at_event), &6).is_some());
        }
    }

    #[test]
    fn an_event_that_arrives_after_a_step_of_its_key_follows_it_in_recorded_order() {
        let at = |seq| EventPosition { key: 7, seq };
        let after_input_1 =
            StepCursor::after_event(None, StepOrdering::Recorded, InputPort(1), &at(0)).unwrap();

        // Input 0 sorts before input 1, so the canonical order refuses it here.
        assert_eq!(
            StepCursor::after_event(
                Some(&after_input_1),
                StepOrdering::Canonical,
                InputPort(0),
                &at(0)
            ),
            None
        );
        // It arrived after input 1 had run, so the recorded order takes it.
        let after_input_0 = StepCursor::after_event(
            Some(&after_input_1),
            StepOrdering::Recorded,
            InputPort(0),
            &at(0),
        )
        .unwrap();
        assert_eq!(
            after_input_0,
            StepCursor {
                key: 7,
                phase: StepPhase::Events {
                    input: InputPort(0),
                    seq: 0
                },
                step_seq: 2,
            }
        );

        // The key never goes back and the timer of the key stays before its events.
        let earlier = EventPosition { key: 6, seq: 9 };
        assert_eq!(
            StepCursor::after_event(
                Some(&after_input_0),
                StepOrdering::Recorded,
                InputPort(0),
                &earlier
            ),
            None
        );
        assert_eq!(StepCursor::after_timer(Some(&after_input_0), &7), None);
    }

    #[test]
    fn a_recorded_step_is_admitted_only_with_the_next_number() {
        let first = RecordedStep {
            step_seq: 1,
            step: Step::Event(event(1, 7, 0)),
            outcome: StepOutcome::Applied,
        };
        let cursor = StepCursor::after_recorded(None, &first).unwrap();
        let second = |step_seq| RecordedStep {
            step_seq,
            step: Step::Event(event(0, 7, 0)),
            outcome: StepOutcome::Applied,
        };
        // A repeated number, a skipped number and the next number.
        assert_eq!(StepCursor::after_recorded(Some(&cursor), &second(1)), None);
        assert_eq!(StepCursor::after_recorded(Some(&cursor), &second(3)), None);
        assert_eq!(
            StepCursor::after_recorded(Some(&cursor), &second(2)).map(|next| next.step_seq),
            Some(2)
        );
        // The first step of a tape has number 1.
        assert_eq!(StepCursor::after_recorded(None, &second(2)), None);

        // The last number of the sequence cannot be followed.
        let exhausted = StepCursor {
            step_seq: u64::MAX,
            ..cursor
        };
        assert_eq!(StepCursor::after_timer(Some(&exhausted), &8), None);
        assert_eq!(
            StepCursor::after_event(
                Some(&exhausted),
                StepOrdering::Recorded,
                InputPort(0),
                &EventPosition { key: 8, seq: 0 }
            ),
            None
        );
    }

    #[test]
    fn late_key_policies_are_explicit() {
        for policy in [
            LateKeyPolicy::Reject,
            LateKeyPolicy::RouteAsRevision,
            LateKeyPolicy::ClampMonotonic,
        ] {
            assert_eq!(policy.admit(None, 5), KeyAdmission::InOrder { key: 5 });
            assert_eq!(policy.admit(Some(&5), 5), KeyAdmission::InOrder { key: 5 });
            assert_eq!(policy.admit(Some(&5), 9), KeyAdmission::InOrder { key: 9 });
        }
        assert_eq!(
            LateKeyPolicy::Reject.admit(Some(&5), 3),
            KeyAdmission::Rejected {
                source_key: 3,
                last_key: 5
            }
        );
        assert_eq!(
            LateKeyPolicy::RouteAsRevision.admit(Some(&5), 3),
            KeyAdmission::Revision { source_key: 3 }
        );
        assert_eq!(
            LateKeyPolicy::ClampMonotonic.admit(Some(&5), 3),
            KeyAdmission::Clamped {
                key: 5,
                source_key: 3
            }
        );
    }

    #[test]
    fn vec_sink_keeps_results_in_order() {
        let mut sink: Vec<Emitted<i64, Validity<i64>>> = Vec::new();
        sink.emit(1, Validity::Invalid(InvalidReason::InsufficientHistory))
            .unwrap();
        sink.emit(2, Validity::Valid(7)).unwrap();
        assert_eq!(
            sink.iter()
                .map(|emitted| emitted.value.valid())
                .collect::<Vec<_>>(),
            vec![None, Some(7)]
        );
    }
}
