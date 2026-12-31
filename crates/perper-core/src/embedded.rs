//! Embedded execution inside a Rust program (spec §4.6, §7.1).
//!
//! Everything a step needs is prepared up front: operator state, routes and
//! the buffers the caller owns. During [`EmbeddedPlan::step_event`] and
//! [`EmbeddedPlan::step_time`] there is no allocation or release of memory,
//! no blocking lock, no I/O and no serialization.
//!
//! Two wait-free single-producer/single-consumer primitives connect the step
//! loop to slower threads without ever blocking it:
//!
//! - [`AsyncVersionSlot`] delivers whole prepared versions of an asynchronous
//!   input into the loop through a bounded ready queue and hands superseded
//!   and expired versions back out, so they are freed off the loop;
//! - [`BoundedArchiveRing`] hands records out of the loop for archiving and
//!   keeps exact account of the positions it had to drop when full.

use std::cell::UnsafeCell;
use std::fmt;
use std::marker::PhantomData;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::Arc;

use crate::operator::{
    Emitted, Event, EventOperator, InputPort, Interruption, InterruptionReason, InterruptionScope,
    OperatorError, OutputSink, RecordedStep, Step, StepCursor, StepOrdering, StepOutcome,
};

/// A pre-allocated buffer that never grows.
///
/// It is the caller-owned output target of record-emitting operators and
/// serves equally as scratch space between the nodes of a program.
#[derive(Debug, PartialEq, Eq)]
pub struct FixedBuf<T> {
    items: Vec<T>,
    capacity: usize,
}

/// A clone reserves the full capacity again, so pushing into it never
/// allocates either.
impl<T: Clone> Clone for FixedBuf<T> {
    fn clone(&self) -> Self {
        let mut items = Vec::with_capacity(self.capacity);
        items.extend(self.items.iter().cloned());
        Self {
            items,
            capacity: self.capacity,
        }
    }
}

impl<T> FixedBuf<T> {
    /// Allocates room for exactly `capacity` items.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            items: Vec::with_capacity(capacity),
            capacity,
        }
    }

    /// Appends an item, or returns it when the buffer is full.
    pub fn push(&mut self, item: T) -> Result<(), T> {
        if self.items.len() >= self.capacity {
            return Err(item);
        }
        self.items.push(item);
        Ok(())
    }

    /// Removes all items and keeps the memory.
    ///
    /// Items are dropped here; use item types that own no heap memory when the
    /// buffer is cleared inside the step loop.
    pub fn clear(&mut self) {
        self.items.clear();
    }

    /// The items in insertion order.
    pub fn as_slice(&self) -> &[T] {
        &self.items
    }

    /// How many items the buffer holds.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether the buffer holds no item.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// How many items the buffer can hold.
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

impl<K, V> OutputSink<K, V> for FixedBuf<Emitted<K, V>> {
    fn emit(&mut self, key: K, value: V) -> Result<(), OperatorError> {
        self.push(Emitted { key, value })
            .map_err(|_| OperatorError::OutputCapacityExceeded)
    }
}

/// A problem found while preparing embedded execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrepareError {
    /// A route names a slot the program does not have.
    SlotOutOfRange {
        /// The offending slot.
        slot: usize,
        /// How many slots the program has.
        node_count: usize,
    },
    /// A route is not in strictly ascending slot order, which is the dependency order.
    RouteNotInDependencyOrder,
    /// The routes were prepared for a different number of nodes.
    NodeCountMismatch {
        /// How many slots the routes cover.
        routes: usize,
        /// How many nodes the program has.
        nodes: usize,
    },
    /// A buffer or queue was requested with no capacity.
    ZeroCapacity,
}

impl fmt::Display for PrepareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SlotOutOfRange { slot, node_count } => {
                write!(
                    f,
                    "route slot {slot} is outside the {node_count} prepared nodes"
                )
            }
            Self::RouteNotInDependencyOrder => write!(f, "a route is not in dependency order"),
            Self::NodeCountMismatch { routes, nodes } => {
                write!(f, "routes cover {routes} nodes but the program has {nodes}")
            }
            Self::ZeroCapacity => write!(f, "capacity must be positive"),
        }
    }
}

impl std::error::Error for PrepareError {}

/// Which nodes each program input affects, fixed before the first step.
///
/// A node is addressed by its slot: its position in dependency order. An
/// event is dispatched only to the slots on the route of its input, so a
/// record on one input never runs functions that do not depend on it.
/// Logical moments go to the timer route. Periodic frames are just one kind
/// of timer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteTable {
    event_routes: Vec<Vec<usize>>,
    timer_route: Vec<usize>,
    node_count: usize,
}

impl RouteTable {
    /// Validates routes. `event_routes[i]` lists the slots affected by
    /// [`InputPort`]`(i)`; every route must be in strictly ascending order.
    pub fn new(
        event_routes: Vec<Vec<usize>>,
        timer_route: Vec<usize>,
        node_count: usize,
    ) -> Result<Self, PrepareError> {
        for route in event_routes.iter().chain(std::iter::once(&timer_route)) {
            if let Some(slot) = route.iter().copied().find(|slot| *slot >= node_count) {
                return Err(PrepareError::SlotOutOfRange { slot, node_count });
            }
            if route
                .iter()
                .zip(route.iter().skip(1))
                .any(|(earlier, later)| earlier >= later)
            {
                return Err(PrepareError::RouteNotInDependencyOrder);
            }
        }
        Ok(Self {
            event_routes,
            timer_route,
            node_count,
        })
    }

    /// Routes that are valid by construction.
    pub(crate) fn from_ordered(
        event_routes: Vec<Vec<usize>>,
        timer_route: Vec<usize>,
        node_count: usize,
    ) -> Self {
        Self {
            event_routes,
            timer_route,
            node_count,
        }
    }

    /// One node that receives every event of input 0 and every logical moment.
    pub fn single() -> Self {
        Self {
            event_routes: vec![vec![0]],
            timer_route: vec![0],
            node_count: 1,
        }
    }

    /// The slots an event on `input` affects, or `None` for an unknown input.
    pub fn event_route(&self, input: InputPort) -> Option<&[usize]> {
        self.event_routes
            .get(usize::from(input.0))
            .map(Vec::as_slice)
    }

    /// The slots that receive logical moments.
    pub fn timer_route(&self) -> &[usize] {
        &self.timer_route
    }

    /// How many slots the routes cover.
    pub fn node_count(&self) -> usize {
        self.node_count
    }
}

/// The statically linked functions of an embedding program.
///
/// The program owns its operators and the pre-allocated buffers between them
/// and calls them directly. The plan decides which slots run for a step and
/// in which order. `Send` is required so a prepared plan can move to its
/// thread; `Sync` is not.
pub trait EmbeddedNodes: Send {
    /// The key, which is also the logical time.
    type Key: Copy + Ord;
    /// The payload of one program input event, borrowed for the step.
    type Input<'a>;
    /// The caller-owned output target of the program.
    type Output<'o>: ?Sized;

    /// How many slots the program has.
    fn node_count(&self) -> usize;

    /// Runs the node in `slot` for an event that affects it.
    fn on_event(
        &mut self,
        slot: usize,
        event: &Event<Self::Key, Self::Input<'_>>,
        out: &mut Self::Output<'_>,
    ) -> Result<(), OperatorError>;

    /// Runs the node in `slot` for a logical moment.
    fn on_time(
        &mut self,
        slot: usize,
        time: &Self::Key,
        out: &mut Self::Output<'_>,
    ) -> Result<(), OperatorError>;

    /// Interrupts the node in `slot`.
    fn reset(&mut self, slot: usize, interruption: &Interruption<Self::Key>);
}

/// A program that consists of one operator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SingleNode<O>(pub O);

impl<O> EmbeddedNodes for SingleNode<O>
where
    O: EventOperator,
    O::Key: Copy + Ord,
{
    type Key = O::Key;
    type Input<'a> = O::Input<'a>;
    type Output<'o> = O::Output<'o>;

    fn node_count(&self) -> usize {
        1
    }

    fn on_event(
        &mut self,
        _slot: usize,
        event: &Event<Self::Key, Self::Input<'_>>,
        out: &mut Self::Output<'_>,
    ) -> Result<(), OperatorError> {
        self.0.on_event(event, out)
    }

    fn on_time(
        &mut self,
        _slot: usize,
        time: &Self::Key,
        out: &mut Self::Output<'_>,
    ) -> Result<(), OperatorError> {
        self.0.on_time(time, out)
    }

    fn reset(&mut self, _slot: usize, interruption: &Interruption<Self::Key>) {
        self.0.reset(interruption);
    }
}

/// What the plan does when a step exceeds a prepared capacity.
///
/// The rule is chosen before the first step. Either way the step reports
/// [`StepError::CapacityExceeded`] and its output must be discarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapacityRule {
    /// Interrupt every node the step affects, whether or not the step
    /// reached it; their results are invalid until rebuilt. The interruption
    /// is how the step was carried out: it takes its number in the step
    /// sequence and cannot be given again.
    ResetAffected,
    /// Refuse every further step until [`EmbeddedPlan::resume`]. The step
    /// was not carried out and the step position stays where it was. When
    /// the first node of the step overran, no state has changed and the same
    /// step can be given again after the resume.
    Halt,
}

/// Why a step was not carried out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepError {
    /// The step does not come after the last one in the order of [`StepCursor`].
    OutOfOrder,
    /// No route was prepared for the input of the event.
    UnroutedInput(InputPort),
    /// A prepared capacity was exceeded; the capacity rule has been applied.
    CapacityExceeded,
    /// The plan is halted after a capacity overrun.
    Halted,
    /// A node failed. When it was the first node of the step, the plan state
    /// is as before the step. When earlier nodes had already run, the plan is
    /// interrupted and refuses steps with [`StepError::Interrupted`].
    Operator(OperatorError),
    /// An earlier step was applied only in part. The plan refuses steps until
    /// every node is reset or restored from a checkpoint.
    Interrupted,
}

impl fmt::Display for StepError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfOrder => write!(f, "the step is out of order"),
            Self::UnroutedInput(port) => write!(f, "no route for input {}", port.0),
            Self::CapacityExceeded => write!(f, "a prepared capacity was exceeded"),
            Self::Halted => write!(f, "the plan is halted"),
            Self::Operator(error) => write!(f, "a node failed: {error}"),
            Self::Interrupted => write!(f, "an earlier step was applied only in part"),
        }
    }
}

impl std::error::Error for StepError {}

/// Counters of an embedded plan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StepStats {
    /// Event steps carried out.
    pub events: u64,
    /// Timer steps carried out.
    pub timers: u64,
    /// Node invocations across all steps.
    pub node_runs: u64,
    /// Steps that exceeded a prepared capacity of this plan. A reset
    /// replayed from a tape is not counted.
    pub capacity_overruns: u64,
}

/// A prepared execution plan: nodes, routes and the step order.
///
/// Steps must follow one another as [`StepCursor`] admits them, for
/// historical and embedded execution alike. The plan enforces it, so a
/// replay of the same steps reaches the same state.
///
/// A new plan admits steps in [`StepOrdering::Canonical`], the order of a
/// stored history. A live program, where an event can arrive after a step of
/// its key has already run, chooses [`StepOrdering::Recorded`] with
/// [`EmbeddedPlan::with_step_ordering`]. It records every step carried out
/// with [`EmbeddedPlan::record`], and replays that tape with
/// [`EmbeddedPlan::replay_step`] or
/// [`replay_steps`](crate::operator::replay_steps).
#[derive(Clone, Debug)]
pub struct EmbeddedPlan<N: EmbeddedNodes> {
    nodes: N,
    routes: RouteTable,
    capacity_rule: CapacityRule,
    ordering: StepOrdering,
    cursor: Option<StepCursor<N::Key>>,
    /// The outcome of the last step carried out.
    last_outcome: StepOutcome,
    halted: bool,
    interrupted: bool,
    stats: StepStats,
}

impl<O> EmbeddedPlan<SingleNode<O>>
where
    O: EventOperator,
    O::Key: Copy + Ord,
{
    /// Prepares a plan for one operator fed through input 0.
    pub fn single(operator: O, capacity_rule: CapacityRule) -> Self {
        Self {
            nodes: SingleNode(operator),
            routes: RouteTable::single(),
            capacity_rule,
            ordering: StepOrdering::Canonical,
            cursor: None,
            last_outcome: StepOutcome::Applied,
            halted: false,
            interrupted: false,
            stats: StepStats::default(),
        }
    }

    /// The operator.
    pub fn operator(&self) -> &O {
        &self.nodes.0
    }

    /// The operator, for restoring a checkpoint between steps.
    pub fn operator_mut(&mut self) -> &mut O {
        &mut self.nodes.0
    }
}

impl<N: EmbeddedNodes> EmbeddedPlan<N> {
    /// Prepares a plan for a program and its routes.
    pub fn prepare(
        nodes: N,
        routes: RouteTable,
        capacity_rule: CapacityRule,
    ) -> Result<Self, PrepareError> {
        if routes.node_count() != nodes.node_count() {
            return Err(PrepareError::NodeCountMismatch {
                routes: routes.node_count(),
                nodes: nodes.node_count(),
            });
        }
        Ok(Self {
            nodes,
            routes,
            capacity_rule,
            ordering: StepOrdering::Canonical,
            cursor: None,
            last_outcome: StepOutcome::Applied,
            halted: false,
            interrupted: false,
            stats: StepStats::default(),
        })
    }

    /// Chooses how the next steps are admitted.
    pub fn with_step_ordering(mut self, ordering: StepOrdering) -> Self {
        self.ordering = ordering;
        self
    }

    /// Changes how the next steps are admitted, e.g. when a program that
    /// has caught up on its history goes on with live input. The step
    /// position is kept.
    pub fn set_step_ordering(&mut self, ordering: StepOrdering) {
        self.ordering = ordering;
    }

    /// How the next steps are admitted.
    pub fn step_ordering(&self) -> StepOrdering {
        self.ordering
    }

    /// Dispatches one event to the nodes its input affects, in dependency order.
    pub fn step_event(
        &mut self,
        event: &Event<N::Key, N::Input<'_>>,
        out: &mut N::Output<'_>,
    ) -> Result<(), StepError> {
        self.check_ready()?;
        let next = StepCursor::after_event(
            self.cursor.as_ref(),
            self.ordering,
            event.input,
            &event.position,
        )
        .ok_or(StepError::OutOfOrder)?;
        self.dispatch_event(next, event, out, self.capacity_rule)
    }

    /// Dispatches a logical moment to the nodes on the timer route.
    pub fn step_time(&mut self, time: N::Key, out: &mut N::Output<'_>) -> Result<(), StepError> {
        self.check_ready()?;
        let next =
            StepCursor::after_timer(self.cursor.as_ref(), &time).ok_or(StepError::OutOfOrder)?;
        self.dispatch_time(next, &time, out, self.capacity_rule)
    }

    /// The tape entry of `step`, the last step carried out: its number and
    /// its outcome. Call it whenever [`EmbeddedPlan::step_seq`] has grown,
    /// also after an overrun that reset the affected nodes under
    /// [`CapacityRule::ResetAffected`].
    pub fn record<V>(&self, step: Step<N::Key, V>) -> RecordedStep<N::Key, V> {
        RecordedStep {
            step_seq: self.step_seq(),
            step,
            outcome: self.last_outcome,
        }
    }

    /// Carries out one step of a recorded tape.
    ///
    /// The step must carry the number that follows the step position and
    /// is admitted in [`StepOrdering::Recorded`], whatever ordering the plan
    /// uses for new steps. A step that was skipped, repeated or moved is
    /// refused with [`StepError::OutOfOrder`].
    ///
    /// The recorded outcome decides what happens, not the room in `out`. A
    /// step recorded as [`StepOutcome::Interrupted`] resets the nodes it
    /// affects and writes nothing. A step recorded as applied that overruns
    /// a capacity of this plan halts it as under [`CapacityRule::Halt`],
    /// because a reset here would leave the recorded run.
    pub fn replay_step(
        &mut self,
        recorded: &RecordedStep<N::Key, N::Input<'_>>,
        out: &mut N::Output<'_>,
    ) -> Result<(), StepError> {
        self.check_ready()?;
        let next = StepCursor::after_recorded(self.cursor.as_ref(), recorded)
            .ok_or(StepError::OutOfOrder)?;
        match (recorded.outcome, &recorded.step) {
            (StepOutcome::Applied, Step::Time(time)) => {
                self.dispatch_time(next, time, out, CapacityRule::Halt)
            }
            (StepOutcome::Applied, Step::Event(event)) => {
                self.dispatch_event(next, event, out, CapacityRule::Halt)
            }
            (StepOutcome::Interrupted(reason), Step::Time(_)) => {
                self.interrupt_affected(next, None, reason);
                Ok(())
            }
            (StepOutcome::Interrupted(reason), Step::Event(event)) => {
                if self.routes.event_route(event.input).is_none() {
                    return Err(StepError::UnroutedInput(event.input));
                }
                self.interrupt_affected(next, Some(event.input), reason);
                Ok(())
            }
        }
    }

    fn dispatch_event(
        &mut self,
        next: StepCursor<N::Key>,
        event: &Event<N::Key, N::Input<'_>>,
        out: &mut N::Output<'_>,
        on_overrun: CapacityRule,
    ) -> Result<(), StepError> {
        let Self {
            nodes,
            routes,
            stats,
            ..
        } = self;
        let route = routes
            .event_route(event.input)
            .ok_or(StepError::UnroutedInput(event.input))?;
        let mut ran = 0usize;
        let result = route.iter().try_for_each(|slot| {
            ran = ran.saturating_add(1);
            stats.node_runs = stats.node_runs.saturating_add(1);
            nodes.on_event(*slot, event, &mut *out)
        });
        self.finish(result, next, Some(event.input), ran, on_overrun)?;
        self.stats.events = self.stats.events.saturating_add(1);
        Ok(())
    }

    fn dispatch_time(
        &mut self,
        next: StepCursor<N::Key>,
        time: &N::Key,
        out: &mut N::Output<'_>,
        on_overrun: CapacityRule,
    ) -> Result<(), StepError> {
        let Self {
            nodes,
            routes,
            stats,
            ..
        } = self;
        let mut ran = 0usize;
        let result = routes.timer_route().iter().try_for_each(|slot| {
            ran = ran.saturating_add(1);
            stats.node_runs = stats.node_runs.saturating_add(1);
            nodes.on_time(*slot, time, &mut *out)
        });
        self.finish(result, next, None, ran, on_overrun)?;
        self.stats.timers = self.stats.timers.saturating_add(1);
        Ok(())
    }

    fn check_ready(&self) -> Result<(), StepError> {
        if self.interrupted {
            Err(StepError::Interrupted)
        } else if self.halted {
            Err(StepError::Halted)
        } else {
            Ok(())
        }
    }

    /// Records a finished step or deals with a failed one.
    ///
    /// `ran` counts the nodes the step invoked, the failing one included. An
    /// operator leaves its own state untouched when it fails, so a step is
    /// applied in part exactly when a node fails after at least one other ran.
    ///
    /// The step position moves only when the step was carried out: when it
    /// succeeded, or when its overrun interrupted the route under
    /// [`CapacityRule::ResetAffected`]. Any other failure leaves the position
    /// where it was, so a step that changed nothing can be given again.
    fn finish(
        &mut self,
        result: Result<(), OperatorError>,
        next: StepCursor<N::Key>,
        input: Option<InputPort>,
        ran: usize,
        on_overrun: CapacityRule,
    ) -> Result<(), StepError> {
        let applied_in_part = ran > 1;
        match result {
            Ok(()) => {
                self.cursor = Some(next);
                self.last_outcome = StepOutcome::Applied;
                Ok(())
            }
            Err(OperatorError::OutputCapacityExceeded) => {
                self.stats.capacity_overruns = self.stats.capacity_overruns.saturating_add(1);
                match on_overrun {
                    CapacityRule::Halt => {
                        self.halted = true;
                        self.interrupted |= applied_in_part;
                    }
                    CapacityRule::ResetAffected => {
                        self.interrupt_affected(next, input, InterruptionReason::CapacityExceeded);
                    }
                }
                Err(StepError::CapacityExceeded)
            }
            Err(error) => {
                self.interrupted |= applied_in_part;
                Err(StepError::Operator(error))
            }
        }
    }

    /// Carries a step out as a reset of every node it affects. The route
    /// lists them all, so nodes a live dispatch never reached are reset too.
    fn interrupt_affected(
        &mut self,
        next: StepCursor<N::Key>,
        input: Option<InputPort>,
        reason: InterruptionReason,
    ) {
        self.cursor = Some(next);
        self.last_outcome = StepOutcome::Interrupted(reason);
        let interruption = Interruption {
            scope: InterruptionScope::AllState,
            reason,
        };
        let route = match input {
            Some(input) => self.routes.event_route(input).unwrap_or(&[]),
            None => self.routes.timer_route(),
        };
        for slot in route {
            self.nodes.reset(*slot, &interruption);
        }
    }

    /// Interrupts every node, e.g. after input was lost.
    ///
    /// The program decides on this call between two steps, so it is not on
    /// the tape: a replay calls it again at the same step number.
    ///
    /// An interruption of all state also clears a step applied in part: every
    /// node then starts from the same known state.
    pub fn reset(&mut self, interruption: &Interruption<N::Key>) {
        for slot in 0..self.nodes.node_count() {
            self.nodes.reset(slot, interruption);
        }
        if matches!(interruption.scope, InterruptionScope::AllState) {
            self.interrupted = false;
        }
    }

    /// Lifts a halt after the program has dealt with the overrun. The step
    /// that overran was not carried out: when its first node overran it can
    /// be given again. A step applied in part still needs
    /// [`EmbeddedPlan::reset`] or a checkpoint.
    pub fn resume(&mut self) {
        self.halted = false;
    }

    /// The last step carried out. Store it with a checkpoint of the nodes.
    pub fn cursor(&self) -> Option<StepCursor<N::Key>> {
        self.cursor
    }

    /// The number of the last step carried out in the sequence of all
    /// steps, or 0 before the first. [`EmbeddedPlan::record`] puts it on the
    /// tape.
    pub fn step_seq(&self) -> u64 {
        self.cursor.as_ref().map_or(0, |cursor| cursor.step_seq)
    }

    /// Sets the step position after the state of every node was restored
    /// from a checkpoint taken at `cursor`, and clears a step applied in part.
    ///
    /// The cursor holds the place among the timers and events of its key, so
    /// a plan restored between two timers or two events of one key accepts
    /// exactly the remaining ones.
    pub fn restore_position(&mut self, cursor: Option<StepCursor<N::Key>>) {
        self.cursor = cursor;
        self.interrupted = false;
    }

    /// Whether the plan refuses steps after a capacity overrun.
    pub fn is_halted(&self) -> bool {
        self.halted
    }

    /// Whether the plan refuses steps because one was applied only in part.
    pub fn is_interrupted(&self) -> bool {
        self.interrupted
    }

    /// The nodes of the program.
    pub fn nodes(&self) -> &N {
        &self.nodes
    }

    /// The nodes of the program, for restoring checkpoints between steps.
    pub fn nodes_mut(&mut self) -> &mut N {
        &mut self.nodes
    }

    /// The routes of the plan.
    pub fn routes(&self) -> &RouteTable {
        &self.routes
    }

    /// The counters of the plan.
    pub fn stats(&self) -> StepStats {
        self.stats
    }
}

// ---------------------------------------------------------------------------
// Asynchronous versioned input
// ---------------------------------------------------------------------------

/// One whole version of an asynchronous input, prepared outside the step loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedVersion<T, P> {
    /// The sequence number. Later versions have higher numbers.
    pub sequence: u64,
    /// The position at which the program received the version.
    pub received_at: P,
    /// The first position the version is valid at.
    pub valid_from: P,
    /// The last position the version is valid at.
    pub valid_until: P,
    /// The prepared value.
    pub value: T,
}

type VersionSlot<T, P> = AtomicPtr<PreparedVersion<T, P>>;

/// The state shared by the writer and the reader of one slot.
///
/// A version is owned by exactly one side at any time and ownership moves
/// through the atomic pointers. Only the writer stores a version into a
/// `ready` slot and only the reader empties one; only the reader stores a
/// version into a `returned` slot and only the writer empties one. A slot one
/// side has seen empty therefore stays empty until that side fills it, and a
/// version one side has seen stays in place until that side takes it.
///
/// `published` counts the versions the writer has stored. The writer raises
/// it after each store, so a reader that finds the same count before and
/// after looking at every ready slot has missed no version older than one it
/// saw.
struct SlotShared<T, P> {
    ready: Box<[VersionSlot<T, P>]>,
    returned: Box<[VersionSlot<T, P>]>,
    published: AtomicU64,
    _owns: PhantomData<PreparedVersion<T, P>>,
}

// SAFETY: a version is reachable from one side at a time (see the ownership
// rules on the type), so sharing the state only ever moves whole versions
// from one thread to the other, like a channel. `T: Send` and `P: Send` are
// sufficient for that.
unsafe impl<T: Send, P: Send> Sync for SlotShared<T, P> {}

impl<T, P> SlotShared<T, P> {
    /// Takes ownership of the version behind `slot`, if any.
    fn take(slot: &VersionSlot<T, P>) -> Option<Box<PreparedVersion<T, P>>> {
        let version = slot.swap(ptr::null_mut(), Ordering::AcqRel);
        // SAFETY: every non-null pointer in a slot came from `Box::into_raw`
        // and swapping it out transfers its unique ownership to this caller.
        (!version.is_null()).then(|| unsafe { Box::from_raw(version) })
    }

    fn empty_slots(count: usize) -> Box<[VersionSlot<T, P>]> {
        (0..count)
            .map(|_| AtomicPtr::new(ptr::null_mut()))
            .collect()
    }
}

impl<T, P> Drop for SlotShared<T, P> {
    fn drop(&mut self) {
        type Slots<'a, T, P> = std::iter::Chain<
            std::slice::Iter<'a, VersionSlot<T, P>>,
            std::slice::Iter<'a, VersionSlot<T, P>>,
        >;

        /// The slots not emptied yet. When the destructor of one value
        /// panics, the unwind drops this guard, which frees the versions in
        /// the slots after it.
        struct Remaining<'a, T, P>(Slots<'a, T, P>);

        impl<T, P> Drop for Remaining<'_, T, P> {
            fn drop(&mut self) {
                for slot in self.0.by_ref() {
                    drop(SlotShared::take(slot));
                }
            }
        }

        let mut remaining = Remaining(self.ready.iter().chain(self.returned.iter()));
        for slot in remaining.0.by_ref() {
            drop(SlotShared::take(slot));
        }
    }
}

/// The delivery point of whole prepared versions of an asynchronous input
/// (spec §4.6).
///
/// A slower branch prepares a complete version outside the step loop and
/// publishes it with a sequence number, the position at which the program
/// received it and a validity window. The versions wait in a bounded ready
/// queue whose memory is allocated once.
///
/// A step at position `t` may use a version only when it was received
/// strictly before `t` and `t` lies inside its validity window. Among those
/// the version with the highest sequence number is in use, and once a
/// version has been in use no older one is ever used again. Nothing received
/// at or after `t` can influence the step at `t`, however late the step runs.
///
/// While steps read a version it is immutable. Superseded and expired
/// versions are handed back through a bounded return queue and freed by the
/// writer, never inside the loop.
pub struct AsyncVersionSlot<T, P> {
    shared: Arc<SlotShared<T, P>>,
}

impl<T, P> AsyncVersionSlot<T, P> {
    /// Creates a slot whose ready queue holds `ready_capacity` versions and
    /// whose return queue holds `return_capacity` versions.
    pub fn new(ready_capacity: usize, return_capacity: usize) -> Result<Self, PrepareError> {
        if ready_capacity == 0 || return_capacity == 0 {
            return Err(PrepareError::ZeroCapacity);
        }
        let shared = SlotShared {
            ready: SlotShared::empty_slots(ready_capacity),
            returned: SlotShared::empty_slots(return_capacity),
            published: AtomicU64::new(0),
            _owns: PhantomData,
        };
        Ok(Self {
            shared: Arc::new(shared),
        })
    }

    /// Splits the slot into the producing and the consuming end.
    pub fn split(self) -> (AsyncVersionWriter<T, P>, AsyncVersionReader<T, P>) {
        let receipts = self.shared.ready.iter().map(|_| None).collect();
        let writer = AsyncVersionWriter {
            shared: Arc::clone(&self.shared),
            last_sequence: None,
            refused_full: 0,
        };
        let reader = AsyncVersionReader {
            shared: self.shared,
            receipts,
            last_read: None,
            highest_activated: None,
            last_expired: None,
            late_receipts: 0,
            refused_retirements: 0,
        };
        (writer, reader)
    }
}

/// Why a version was not published.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishRejection {
    /// The sequence number does not exceed the last published one.
    StaleSequence {
        /// The last published sequence number.
        latest: u64,
        /// The rejected sequence number.
        offered: u64,
    },
    /// `valid_from` lies after `valid_until`.
    InvalidWindow,
    /// The ready queue is full. The versions already queued stay in place
    /// and the same sequence number may be offered again later.
    ReadyQueueFull,
}

impl fmt::Display for PublishRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleSequence { latest, offered } => {
                write!(f, "version {offered} is not newer than version {latest}")
            }
            Self::InvalidWindow => write!(f, "the validity window is reversed"),
            Self::ReadyQueueFull => write!(f, "the ready queue is full"),
        }
    }
}

impl std::error::Error for PublishRejection {}

/// The producing end of an [`AsyncVersionSlot`]. It lives outside the step loop.
pub struct AsyncVersionWriter<T, P> {
    shared: Arc<SlotShared<T, P>>,
    last_sequence: Option<u64>,
    refused_full: u64,
}

impl<T, P: Ord> AsyncVersionWriter<T, P> {
    /// Queues a version for the reader.
    ///
    /// Sequence numbers must strictly increase: a delayed or reordered
    /// delivery is rejected and dropped here, outside the loop. When the
    /// ready queue is full the new version is refused and counted, and
    /// nothing already queued is displaced.
    ///
    /// The bookkeeping is complete before any destructor runs, so a value
    /// whose destructor panics cannot make an older sequence acceptable again.
    pub fn publish(&mut self, version: PreparedVersion<T, P>) -> Result<(), PublishRejection> {
        if let Some(latest) = self
            .last_sequence
            .filter(|latest| version.sequence <= *latest)
        {
            return Err(PublishRejection::StaleSequence {
                latest,
                offered: version.sequence,
            });
        }
        if version.valid_from > version.valid_until {
            return Err(PublishRejection::InvalidWindow);
        }
        let free = self
            .shared
            .ready
            .iter()
            .find(|slot| slot.load(Ordering::Acquire).is_null());
        let Some(slot) = free else {
            self.refused_full = self.refused_full.saturating_add(1);
            return Err(PublishRejection::ReadyQueueFull);
        };
        self.last_sequence = Some(version.sequence);
        slot.store(Box::into_raw(Box::new(version)), Ordering::Release);
        self.shared.published.fetch_add(1, Ordering::Release);
        self.reclaim();
        Ok(())
    }
}

impl<T, P> AsyncVersionWriter<T, P> {
    /// Frees the versions the reader handed back. Returns how many were freed.
    pub fn reclaim(&mut self) -> usize {
        self.shared
            .returned
            .iter()
            .filter_map(SlotShared::take)
            .count()
    }

    /// How many versions were refused because the ready queue was full.
    pub fn refused_full(&self) -> u64 {
        self.refused_full
    }
}

/// A version the loop received, and the position it counts as received at.
///
/// Archiving these deliveries is what makes a run replayable: publishing the
/// same versions with these receipt positions gives the same results.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Delivery<P> {
    /// The sequence number of the received version.
    pub sequence: u64,
    /// The position the version counts as received at.
    pub received_at: P,
}

/// What is known about the newest version that expired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExpiredVersion<P> {
    /// The sequence number of the version.
    pub sequence: u64,
    /// The position the version counted as received at.
    pub received_at: P,
    /// The last position the version was valid at.
    pub valid_until: P,
}

/// What a step may know about a received version it cannot use yet: the
/// description without the value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VersionMeta<P> {
    /// The sequence number of the version.
    pub sequence: u64,
    /// The position the version counts as received at.
    pub received_at: P,
    /// The first position the version is valid at.
    pub valid_from: P,
    /// The last position the version is valid at.
    pub valid_until: P,
}

/// What a step sees when it reads the asynchronous input at a position.
///
/// Only versions received strictly before the position exist for the step.
/// A version received at or after it shows in no variant: neither its value
/// nor its sequence number, receipt or validity window.
#[derive(Debug, PartialEq, Eq)]
pub enum AsyncInput<'a, T, P> {
    /// A version received before the position is valid at it. This is the
    /// only variant that gives access to a value.
    Valid(VersionRef<'a, T, P>),
    /// No version was received before the position.
    Missing,
    /// The newest version received before the position only becomes valid
    /// later. Its value stays out of reach until then.
    NotYetValid(VersionMeta<P>),
    /// The newest version received before the position is no longer valid.
    Expired(ExpiredVersion<P>),
    /// The position lies before an earlier read. Versions retired since then
    /// are gone, so nothing is exposed.
    PositionRegressed,
}

impl<'a, T, P> AsyncInput<'a, T, P> {
    /// The value, when it may be used at the position.
    pub fn valid(self) -> Option<&'a T> {
        match self {
            Self::Valid(version) => Some(version.value),
            _ => None,
        }
    }
}

/// The reader state a checkpoint needs next to the archived deliveries.
///
/// A program that restarts publishes the archived versions again and gives
/// this state back with [`AsyncVersionReader::restore`]. Without it a fresh
/// reader would not know which versions had already been in use, and could
/// use an older one that the interrupted run had retired.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AsyncReaderSnapshot<P> {
    /// The highest sequence number that has been in use.
    pub highest_activated: Option<u64>,
    /// The newest version that expired.
    pub last_expired: Option<ExpiredVersion<P>>,
    /// The position of the last read.
    pub last_read: Option<P>,
}

/// What [`AsyncVersionReader::restore`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use = "live delivery may only resume once no retirement is pending"]
pub struct RestoreStats {
    /// How many versions the reader took in.
    pub taken_in: usize,
    /// How many versions can no longer be used but still occupy a ready
    /// slot, because the return queue was full. While it is not 0, finish
    /// with [`AsyncVersionReader::finish_restore`].
    pub pending_retirements: usize,
}

/// A borrowed view of a received version that is valid at the position read.
#[derive(Debug, PartialEq, Eq)]
pub struct VersionRef<'a, T, P> {
    /// The sequence number of the version.
    pub sequence: u64,
    /// The position the version counts as received at.
    pub received_at: P,
    /// The first position the version is valid at.
    pub valid_from: &'a P,
    /// The last position the version is valid at.
    pub valid_until: &'a P,
    /// The prepared value.
    pub value: &'a T,
}

/// The consuming end of an [`AsyncVersionSlot`]. It lives in the step loop.
///
/// Neither [`AsyncVersionReader::receive`] nor [`AsyncVersionReader::read`]
/// allocates, frees or waits.
pub struct AsyncVersionReader<T, P> {
    shared: Arc<SlotShared<T, P>>,
    /// Per ready slot: the position its version counts as received at, once
    /// the loop has taken the version in.
    receipts: Box<[Option<P>]>,
    last_read: Option<P>,
    highest_activated: Option<u64>,
    last_expired: Option<ExpiredVersion<P>>,
    late_receipts: u64,
    refused_retirements: u64,
}

impl<T, P: Copy + Ord> AsyncVersionReader<T, P> {
    /// The version in ready slot `index`, if the slot holds one.
    fn version(&self, index: usize) -> Option<&PreparedVersion<T, P>> {
        let version = self.shared.ready.get(index)?.load(Ordering::Acquire);
        // SAFETY: the writer never touches a version it has stored and only
        // this reader empties a ready slot, which needs `&mut self`. The
        // version therefore stays alive and unchanged for the borrow of
        // `self` the returned reference is tied to.
        unsafe { version.as_ref() }
    }

    /// The waiting version with the lowest sequence number: its ready slot,
    /// its sequence number and its stamped receipt position.
    ///
    /// The writer may fill a slot this scan has already passed and then a
    /// slot it has not reached yet, which would show the newer version
    /// without the older one. A scan therefore counts only when no version
    /// was published while it ran. The writer can publish at most one
    /// version per free slot before this side frees another, so one more
    /// scan than there are slots always finds a quiet one; the loop never
    /// waits for the writer.
    fn oldest_waiting(&self) -> Option<(usize, u64, P)> {
        for _ in 0..=self.receipts.len() {
            let before = self.shared.published.load(Ordering::Acquire);
            let mut oldest: Option<(usize, u64, P)> = None;
            for (index, receipt) in self.receipts.iter().enumerate() {
                if receipt.is_some() {
                    continue;
                }
                let Some(version) = self.version(index) else {
                    continue;
                };
                if oldest.is_none_or(|(_, sequence, _)| version.sequence < sequence) {
                    oldest = Some((index, version.sequence, version.received_at));
                }
            }
            if self.shared.published.load(Ordering::Acquire) == before {
                return oldest;
            }
        }
        None
    }

    /// Takes in the next version that arrived, lowest sequence number first.
    /// Call between two steps until it returns `None`, and archive every
    /// delivery.
    ///
    /// A version normally counts as received at the position its publisher
    /// stamped. When it only reaches the loop after a read at a later
    /// position, that read could not see it, so it counts as received at the
    /// position of that read instead and the late receipt is counted. The
    /// returned delivery carries the position that applies.
    pub fn receive(&mut self) -> Option<Delivery<P>> {
        let (index, sequence, stamped) = self.oldest_waiting()?;
        let received_at = match self.last_read {
            Some(last_read) if stamped < last_read => {
                self.late_receipts = self.late_receipts.saturating_add(1);
                last_read
            }
            _ => stamped,
        };
        *self.receipts.get_mut(index)? = Some(received_at);
        Some(Delivery {
            sequence,
            received_at,
        })
    }

    /// Reads the input for a step at position `now`. Positions must not
    /// decrease from one read to the next.
    ///
    /// Only the versions received strictly before `now` exist for this read:
    /// the others are neither used, nor reported, nor retired. Among the
    /// existing ones that are valid at `now` the version with the highest
    /// sequence number is used; a version becomes valid again neither after
    /// it expired nor after a newer one was in use. Versions that can no
    /// longer be used are handed to the return queue. A version that is only
    /// valid later does not stand in the way of another one.
    pub fn read(&mut self, now: P) -> AsyncInput<'_, T, P> {
        if self.last_read.is_some_and(|last_read| now < last_read) {
            return AsyncInput::PositionRegressed;
        }
        self.last_read = Some(now);

        // The newest usable version, and the newest one that is only valid later.
        let mut usable: Option<(usize, u64)> = None;
        let mut upcoming: Option<VersionMeta<P>> = None;
        for (index, receipt) in self.receipts.iter().enumerate() {
            // Receipt comes first: of a version received at or after `now`
            // nothing else is looked at.
            let Some(received_at) = receipt.filter(|received_at| *received_at < now) else {
                continue;
            };
            let Some(version) = self.version(index) else {
                continue;
            };
            let superseded = self
                .highest_activated
                .is_some_and(|activated| version.sequence < activated);
            if superseded || version.valid_until < now {
                continue;
            }
            if version.valid_from > now {
                if upcoming.is_none_or(|best| version.sequence > best.sequence) {
                    upcoming = Some(VersionMeta {
                        sequence: version.sequence,
                        received_at,
                        valid_from: version.valid_from,
                        valid_until: version.valid_until,
                    });
                }
            } else if usable.is_none_or(|(_, sequence)| version.sequence > sequence) {
                usable = Some((index, version.sequence));
            }
        }
        if let Some((_, sequence)) = usable {
            self.highest_activated = Some(sequence);
        }
        self.retire_unusable(now);

        let in_use = usable.and_then(|(index, _)| {
            let version = self.version(index)?;
            Some(VersionRef {
                sequence: version.sequence,
                received_at: (*self.receipts.get(index)?)?,
                valid_from: &version.valid_from,
                valid_until: &version.valid_until,
                value: &version.value,
            })
        });
        if let Some(version) = in_use {
            return AsyncInput::Valid(version);
        }
        match (upcoming, self.last_expired) {
            (Some(version), Some(expired)) if version.sequence < expired.sequence => {
                AsyncInput::Expired(expired)
            }
            (Some(version), _) => AsyncInput::NotYetValid(version),
            (None, Some(expired)) => AsyncInput::Expired(expired),
            (None, None) => AsyncInput::Missing,
        }
    }

    /// Hands every version that exists for a read at `now` and can never be
    /// used at or after it to the return queue: the expired ones and those
    /// older than a version that has been in use.
    ///
    /// A version received at or after `now` does not exist for that read. It
    /// is left alone, so nothing about it reaches the result: not even the
    /// fact that it has expired. A later read deals with it.
    ///
    /// Returns how many of these versions stay in their ready slots because
    /// the return queue is full.
    fn retire_unusable(&mut self, now: P) -> usize {
        let mut pending = 0usize;
        for index in 0..self.receipts.len() {
            let Some(received_at) = self.receipts.get(index).copied().flatten() else {
                continue;
            };
            if received_at >= now {
                continue;
            }
            let Some((sequence, valid_until)) = self
                .version(index)
                .map(|version| (version.sequence, version.valid_until))
            else {
                continue;
            };
            let expired = valid_until < now;
            if expired
                && self
                    .last_expired
                    .is_none_or(|known| sequence > known.sequence)
            {
                self.last_expired = Some(ExpiredVersion {
                    sequence,
                    received_at,
                    valid_until,
                });
            }
            let superseded = self
                .highest_activated
                .is_some_and(|activated| sequence < activated);
            if (expired || superseded) && !self.retire(index) {
                pending = pending.saturating_add(1);
            }
        }
        pending
    }

    /// The state to store with a checkpoint, next to the archived deliveries.
    pub fn snapshot(&self) -> AsyncReaderSnapshot<P> {
        AsyncReaderSnapshot {
            highest_activated: self.highest_activated,
            last_expired: self.last_expired,
            last_read: self.last_read,
        }
    }

    /// Restores a new reader to the state of a checkpoint.
    ///
    /// The writer first publishes again the archived versions that were
    /// received before the checkpoint, each with the receipt position of its
    /// archived delivery. The call takes them in at exactly those positions
    /// and makes the reader continue like the interrupted one. The versions
    /// the interrupted reader had already handed back, because they expired
    /// or a newer one was in use, go to the return queue at once.
    ///
    /// The interrupted reader may have handed them back over many reads, so
    /// they need not fit into the return queue together. The rest is
    /// reported in [`RestoreStats::pending_retirements`]. Before live
    /// delivery resumes, let the writer
    /// [`reclaim`](AsyncVersionWriter::reclaim) and call
    /// [`AsyncVersionReader::finish_restore`] until none is pending, and
    /// reclaim once more, because the last versions handed back still occupy
    /// the return queue. The ready queue then has at least the free places
    /// it had before the restart, the return queue is empty, and the next
    /// versions are accepted without waiting for a read.
    ///
    /// When the archived versions do not fit into the ready queue together,
    /// publish, restore and finish them in turns with the same snapshot,
    /// before the first read.
    ///
    /// The restored state never falls behind what the reader already
    /// knows, so no older version can come back through a restore.
    pub fn restore(&mut self, snapshot: &AsyncReaderSnapshot<P>) -> RestoreStats {
        // Until a read goes past the checkpoint, what is waiting are archived
        // deliveries. Their receipt positions already account for the reads
        // of the interrupted run and must not be moved to the last of them.
        let last_read = self.last_read.max(snapshot.last_read);
        if self.last_read <= snapshot.last_read {
            self.last_read = None;
        }
        let mut taken_in = 0usize;
        while self.receive().is_some() {
            taken_in = taken_in.saturating_add(1);
        }
        self.last_read = last_read;
        self.highest_activated = self.highest_activated.max(snapshot.highest_activated);
        let newer = |known: ExpiredVersion<P>| {
            snapshot
                .last_expired
                .is_none_or(|restored| known.sequence >= restored.sequence)
        };
        if !self.last_expired.is_some_and(newer) {
            self.last_expired = snapshot.last_expired;
        }
        RestoreStats {
            taken_in,
            pending_retirements: self.finish_restore(),
        }
    }

    /// Hands back the versions a restore could not, as far as the return
    /// queue has room now. Returns how many are still pending.
    ///
    /// Every call after the writer reclaimed hands back at least one, so
    /// the loop ends. The `reclaim` after it is needed also when nothing was
    /// pending: it empties the return queue, so the next read can hand back
    /// a version that expires by then.
    ///
    /// ```
    /// # use perper_core::embedded::{AsyncReaderSnapshot, AsyncVersionReader, AsyncVersionWriter};
    /// # fn resume(
    /// #     writer: &mut AsyncVersionWriter<Vec<f32>, u64>,
    /// #     reader: &mut AsyncVersionReader<Vec<f32>, u64>,
    /// #     checkpoint: &AsyncReaderSnapshot<u64>,
    /// # ) {
    /// let mut pending = reader.restore(checkpoint).pending_retirements;
    /// while pending > 0 {
    ///     writer.reclaim();
    ///     pending = reader.finish_restore();
    /// }
    /// writer.reclaim();
    /// # }
    /// ```
    ///
    /// It only touches versions that were already unusable at the last read,
    /// so it changes no result, and it neither allocates nor frees.
    #[must_use = "live delivery may only resume once no retirement is pending"]
    pub fn finish_restore(&mut self) -> usize {
        self.last_read
            .map_or(0, |last_read| self.retire_unusable(last_read))
    }

    /// Moves the version in ready slot `index` to a free return slot. When
    /// the return queue is full the version stays where it is, the refusal
    /// is counted and nothing is freed. Returns whether it was moved.
    fn retire(&mut self, index: usize) -> bool {
        // Only this side stores into a return slot, so one seen empty stays empty.
        let free = self
            .shared
            .returned
            .iter()
            .find(|slot| slot.load(Ordering::Acquire).is_null());
        let (Some(free), Some(ready), Some(receipt)) = (
            free,
            self.shared.ready.get(index),
            self.receipts.get_mut(index),
        ) else {
            self.refused_retirements = self.refused_retirements.saturating_add(1);
            return false;
        };
        free.store(
            ready.swap(ptr::null_mut(), Ordering::AcqRel),
            Ordering::Release,
        );
        *receipt = None;
        true
    }

    /// The highest sequence number that has been in use, if any. A restored
    /// program needs it together with the deliveries it replays.
    pub fn highest_activated(&self) -> Option<u64> {
        self.highest_activated
    }

    /// How many versions reached the loop after a read at a later position
    /// than their stamped receipt.
    pub fn late_receipts(&self) -> u64 {
        self.late_receipts
    }

    /// How many times a version could not be handed back because the return
    /// queue was full.
    pub fn refused_retirements(&self) -> u64 {
        self.refused_retirements
    }
}

// ---------------------------------------------------------------------------
// Bounded archive hand-off
// ---------------------------------------------------------------------------

/// A contiguous run of positions the archive ring had to drop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DroppedRange<P> {
    /// The first dropped position.
    pub first: P,
    /// The last dropped position.
    pub last: P,
    /// How many records were dropped.
    pub count: u64,
}

/// One record handed to the archiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArchiveRecord<T, P> {
    /// The position of the record.
    pub position: P,
    /// The record.
    pub value: T,
    /// The positions dropped between the previous delivered record and this one.
    pub dropped_before: Option<DroppedRange<P>>,
}

type ArchiveSlot<T, P> = UnsafeCell<Option<ArchiveRecord<T, P>>>;

/// The state shared by the two ends of the ring.
///
/// `pushed` and `popped` count records modulo 2^64 and are only ever
/// compared by their wrapping difference, the number of records in flight,
/// which never exceeds the capacity. Which slot a record lives in is not
/// derived from these counters: each end walks the slots with its own cursor
/// that wraps at the capacity, so the slot sequence stays exact when the
/// counters wrap, whatever the capacity is.
struct RingShared<T, P> {
    slots: Box<[ArchiveSlot<T, P>]>,
    /// How many records the consumer has taken, modulo 2^64.
    popped: AtomicU64,
    /// How many records the producer has stored, modulo 2^64.
    pushed: AtomicU64,
    dropped: AtomicU64,
}

// SAFETY: both ends visit the slots in the same cyclic order and the
// producer is never more than `slots.len()` records ahead of the consumer.
// The producer accesses a slot only before it publishes the record through
// `pushed`, and the consumer only after that and before it releases the slot
// through `popped`. The two sides therefore never touch the same slot at the
// same time, and records only move between threads, which needs `T: Send`
// and `P: Send`.
unsafe impl<T: Send, P: Send> Sync for RingShared<T, P> {}

impl<T, P> RingShared<T, P> {
    /// The slot after `slot` in the cyclic order.
    fn following(&self, slot: usize) -> usize {
        match slot.checked_add(1) {
            Some(next) if next < self.slots.len() => next,
            _ => 0,
        }
    }
}

/// A bounded single-producer/single-consumer ring between the step loop and
/// an archiver (spec §4.6).
///
/// The memory is allocated once. A push never waits: when the ring is full
/// the record is refused and its position is accounted for, so a slow
/// archiver cannot hold up execution and every gap is explicit.
pub struct BoundedArchiveRing<T, P> {
    shared: Arc<RingShared<T, P>>,
}

impl<T, P> BoundedArchiveRing<T, P> {
    /// Allocates a ring for `capacity` records.
    pub fn new(capacity: usize) -> Result<Self, PrepareError> {
        Self::counting_from(capacity, 0)
    }

    /// A ring whose record counters start at `start` instead of zero.
    fn counting_from(capacity: usize, start: u64) -> Result<Self, PrepareError> {
        if capacity == 0 {
            return Err(PrepareError::ZeroCapacity);
        }
        let shared = RingShared {
            slots: (0..capacity).map(|_| UnsafeCell::new(None)).collect(),
            popped: AtomicU64::new(start),
            pushed: AtomicU64::new(start),
            dropped: AtomicU64::new(0),
        };
        Ok(Self {
            shared: Arc::new(shared),
        })
    }

    /// Splits the ring into the producing and the consuming end.
    pub fn split(self) -> (ArchiveProducer<T, P>, ArchiveConsumer<T, P>) {
        let start = self.shared.pushed.load(Ordering::Acquire);
        let producer = ArchiveProducer {
            shared: Arc::clone(&self.shared),
            pushed: start,
            slot: 0,
            pending_drop: None,
        };
        let consumer = ArchiveConsumer {
            shared: self.shared,
            popped: start,
            slot: 0,
        };
        (producer, consumer)
    }
}

/// The producing end of a [`BoundedArchiveRing`]. It lives in the step loop.
pub struct ArchiveProducer<T, P> {
    shared: Arc<RingShared<T, P>>,
    /// How many records this end has stored, modulo 2^64.
    pushed: u64,
    /// The slot the next record goes into.
    slot: usize,
    pending_drop: Option<DroppedRange<P>>,
}

impl<T, P: Copy> ArchiveProducer<T, P> {
    /// Hands a record to the archiver without waiting or allocating.
    ///
    /// When the ring is full the record comes back as `Err` and its position
    /// joins the pending dropped range, which travels with the next record
    /// that fits. Use record types that own no heap memory, or keep the
    /// returned record alive until the step is over.
    pub fn push(&mut self, position: P, value: T) -> Result<(), T> {
        let popped = self.shared.popped.load(Ordering::Acquire);
        let in_flight = self.pushed.wrapping_sub(popped);
        let slot = match self.shared.slots.get(self.slot) {
            Some(slot) if in_flight < self.shared.slots.len() as u64 => slot,
            _ => {
                self.pending_drop = Some(match self.pending_drop {
                    Some(run) => DroppedRange {
                        last: position,
                        count: run.count.saturating_add(1),
                        ..run
                    },
                    None => DroppedRange {
                        first: position,
                        last: position,
                        count: 1,
                    },
                });
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                return Err(value);
            }
        };
        let record = ArchiveRecord {
            position,
            value,
            dropped_before: self.pending_drop.take(),
        };
        // SAFETY: fewer than `slots.len()` records are in flight, so the
        // consumer has released this slot and cannot reach it again before
        // the record is published below: the producer has exclusive access.
        // The consumer left `None` behind, so the assignment drops nothing.
        unsafe { *slot.get() = Some(record) };
        self.slot = self.shared.following(self.slot);
        self.pushed = self.pushed.wrapping_add(1);
        self.shared.pushed.store(self.pushed, Ordering::Release);
        Ok(())
    }

    /// The dropped positions no later record has reported yet.
    pub fn pending_drop(&self) -> Option<DroppedRange<P>> {
        self.pending_drop
    }

    /// Takes the trailing dropped range at the end of a run, when no further
    /// record will carry it.
    pub fn take_pending_drop(&mut self) -> Option<DroppedRange<P>> {
        self.pending_drop.take()
    }
}

/// The consuming end of a [`BoundedArchiveRing`]. It lives with the archiver.
pub struct ArchiveConsumer<T, P> {
    shared: Arc<RingShared<T, P>>,
    /// How many records this end has taken, modulo 2^64.
    popped: u64,
    /// The slot the next record comes from.
    slot: usize,
}

impl<T, P> ArchiveConsumer<T, P> {
    /// Takes the oldest record, if any.
    pub fn pop(&mut self) -> Option<ArchiveRecord<T, P>> {
        if self.popped == self.shared.pushed.load(Ordering::Acquire) {
            return None;
        }
        let slot = self.shared.slots.get(self.slot)?;
        // SAFETY: at least one record is in flight, so the producer has
        // published this slot and cannot reach it again before it is
        // released below: the consumer has exclusive access.
        let record = unsafe { (*slot.get()).take() };
        self.slot = self.shared.following(self.slot);
        self.popped = self.popped.wrapping_add(1);
        self.shared.popped.store(self.popped, Ordering::Release);
        record
    }

    /// How many records the ring has refused so far.
    pub fn dropped_total(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{Digest, LogicalStreamId};
    use crate::operator::{
        merge_steps, replay_steps, run_steps, InvalidReason, OperatorDescriptor, RestoreError,
        Step, StepPhase, Validity,
    };
    use crate::rolling_sum::RollingSum3;
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::atomic::AtomicBool;

    type SumOut = FixedBuf<Emitted<i64, Validity<i64>>>;

    fn rolling_sum() -> RollingSum3 {
        RollingSum3::new("test", LogicalStreamId(Digest::from_bytes([1; 32]))).unwrap()
    }

    fn sum_plan(rule: CapacityRule) -> EmbeddedPlan<SingleNode<RollingSum3>> {
        EmbeddedPlan::single(rolling_sum(), rule)
    }

    fn measurement(key: i64, value: i64) -> Event<i64, i64> {
        Event::new(InputPort(0), key, 0, value)
    }

    #[test]
    fn embedded_rolling_sum_matches_the_specification_example() {
        let mut plan = sum_plan(CapacityRule::Halt);
        let mut out = SumOut::with_capacity(1);
        let mut results = Vec::new();
        for (key, value) in [(1, 2), (2, 5), (3, 4), (4, 8)] {
            out.clear();
            plan.step_event(&measurement(key, value), &mut out).unwrap();
            results.push(out.as_slice()[0].value.valid());
        }
        assert_eq!(results, vec![None, None, Some(11), Some(17)]);
        assert_eq!(plan.stats().events, 4);
        assert_eq!(plan.stats().node_runs, 4);
    }

    #[test]
    fn steps_must_follow_the_deterministic_order() {
        let mut plan = sum_plan(CapacityRule::Halt);
        let mut out = SumOut::with_capacity(8);
        plan.step_event(&measurement(4, 1), &mut out).unwrap();
        plan.step_time(5, &mut out).unwrap();
        plan.step_event(&Event::new(InputPort(0), 5, 0, 1), &mut out)
            .unwrap();
        plan.step_event(&Event::new(InputPort(0), 5, 1, 1), &mut out)
            .unwrap();
        // The timer for 5 must precede the events at 5.
        assert_eq!(plan.step_time(5, &mut out), Err(StepError::OutOfOrder));
        assert_eq!(
            plan.step_event(&measurement(4, 1), &mut out),
            Err(StepError::OutOfOrder)
        );
        plan.step_time(6, &mut out).unwrap();
        assert_eq!(
            plan.step_event(&measurement(5, 1), &mut out),
            Err(StepError::OutOfOrder)
        );
        assert_eq!(out.len(), 3);
        assert_eq!(plan.stats().timers, 2);
    }

    #[test]
    fn equal_key_events_must_arrive_in_the_historical_order() {
        // Four measurements share key 7. In the order of the contract their
        // values are 10, 20, 30, 40, so the last rolling sum is 90. Taking
        // them as 20, 10, 30, 40 would give 80.
        let event = |seq: u64| Event::new(InputPort(0), 7, seq, (seq as i64 + 1) * 10);
        let arrival = [1, 0, 2, 3];

        let mut historical = rolling_sum();
        let mut expected: Vec<Emitted<i64, Validity<i64>>> = Vec::new();
        let mut cursor = None;
        let steps = merge_steps(arrival.map(event).to_vec(), vec![]);
        run_steps(
            &mut historical,
            StepOrdering::Canonical,
            &mut cursor,
            steps,
            &mut expected,
        )
        .unwrap();
        assert_eq!(expected.last().unwrap().value, Validity::Valid(90));

        let mut plan = sum_plan(CapacityRule::Halt);
        let mut out = SumOut::with_capacity(8);
        plan.step_event(&event(1), &mut out).unwrap();
        // The earlier place and the same place again are both regressions.
        assert_eq!(
            plan.step_event(&event(0), &mut out),
            Err(StepError::OutOfOrder)
        );
        assert_eq!(
            plan.step_event(&event(1), &mut out),
            Err(StepError::OutOfOrder)
        );
        assert_eq!(plan.stats().events, 1);

        let mut plan = sum_plan(CapacityRule::Halt);
        out.clear();
        for seq in 0..4 {
            plan.step_event(&event(seq), &mut out).unwrap();
        }
        assert_eq!(out.as_slice(), expected.as_slice());
        assert_eq!(plan.cursor(), cursor);

        // The historical runner refuses the same regression.
        let mut unordered = rolling_sum();
        let mut sink: Vec<Emitted<i64, Validity<i64>>> = Vec::new();
        assert_eq!(
            run_steps(
                &mut unordered,
                StepOrdering::Canonical,
                &mut None,
                arrival.map(|seq| Step::Event(event(seq))),
                &mut sink
            ),
            Err(OperatorError::StepOutOfOrder)
        );
        assert_eq!(unordered.filled(), 1);
    }

    #[test]
    fn events_of_one_key_are_ordered_by_input_before_place() {
        let mut plan = counting_plan();
        let mut out = FixedBuf::with_capacity(16);
        let frame = [1.0f32];
        let mut step = |input: u16, seq: u64| {
            plan.step_event(&Event::new(InputPort(input), 1, seq, &frame[..]), &mut out)
        };
        step(0, 4).unwrap();
        step(1, 0).unwrap();
        assert_eq!(step(0, 5), Err(StepError::OutOfOrder));
        assert_eq!(step(1, 0), Err(StepError::OutOfOrder));
        step(1, 1).unwrap();
    }

    #[test]
    fn a_plan_restored_between_two_timers_of_one_key_accepts_the_rest() {
        let mut plan = sum_plan(CapacityRule::Halt);
        let mut out = SumOut::with_capacity(8);
        plan.step_event(&measurement(4, 1), &mut out).unwrap();
        plan.step_time(5, &mut out).unwrap();
        let cursor = plan.cursor();
        assert_eq!(
            cursor,
            Some(StepCursor {
                key: 5,
                phase: StepPhase::Timers { fired: 1 },
                step_seq: 2,
            })
        );
        let mut state = Vec::new();
        plan.operator().snapshot(&mut state);

        let mut restored = sum_plan(CapacityRule::Halt);
        restored.operator_mut().restore(&state).unwrap();
        restored.restore_position(cursor);
        // The second timer of key 5 and the events of key 5 are still to come.
        restored.step_time(5, &mut out).unwrap();
        assert_eq!(
            restored.cursor().map(|cursor| cursor.phase),
            Some(StepPhase::Timers { fired: 2 })
        );
        restored.step_event(&measurement(5, 2), &mut out).unwrap();
        assert_eq!(restored.step_time(5, &mut out), Err(StepError::OutOfOrder));
        assert_eq!(
            restored.step_event(&measurement(4, 9), &mut out),
            Err(StepError::OutOfOrder)
        );
        assert_eq!(restored.operator().filled(), 2);
    }

    #[test]
    fn a_plan_restored_between_two_events_of_one_key_accepts_only_the_rest() {
        let event = |seq: u64| Event::new(InputPort(0), 7, seq, (seq as i64 + 1) * 10);
        let mut whole = sum_plan(CapacityRule::Halt);
        let mut expected = SumOut::with_capacity(8);
        for seq in 0..4 {
            whole.step_event(&event(seq), &mut expected).unwrap();
        }

        let mut plan = sum_plan(CapacityRule::Halt);
        let mut out = SumOut::with_capacity(8);
        plan.step_event(&event(0), &mut out).unwrap();
        plan.step_event(&event(1), &mut out).unwrap();
        let cursor = plan.cursor();
        let mut state = Vec::new();
        plan.operator().snapshot(&mut state);

        let mut restored = sum_plan(CapacityRule::Halt);
        restored.operator_mut().restore(&state).unwrap();
        restored.restore_position(cursor);
        for refused in [0, 1] {
            assert_eq!(
                restored.step_event(&event(refused), &mut out),
                Err(StepError::OutOfOrder)
            );
        }
        assert_eq!(restored.step_time(7, &mut out), Err(StepError::OutOfOrder));
        restored.step_event(&event(2), &mut out).unwrap();
        restored.step_event(&event(3), &mut out).unwrap();
        assert_eq!(out.as_slice(), expected.as_slice());
        assert_eq!(restored.cursor(), whole.cursor());
    }

    #[test]
    fn unrouted_input_is_reported_without_running_a_node() {
        let mut plan = sum_plan(CapacityRule::Halt);
        let mut out = SumOut::with_capacity(1);
        let stray = Event::new(InputPort(3), 1, 0, 1);
        assert_eq!(
            plan.step_event(&stray, &mut out),
            Err(StepError::UnroutedInput(InputPort(3)))
        );
        assert_eq!(plan.stats().node_runs, 0);
    }

    #[test]
    fn capacity_overrun_halts_until_resumed() {
        let mut plan = sum_plan(CapacityRule::Halt);
        let mut out = SumOut::with_capacity(1);
        plan.step_event(&measurement(1, 2), &mut out).unwrap();
        assert_eq!(
            plan.step_event(&measurement(2, 5), &mut out),
            Err(StepError::CapacityExceeded)
        );
        assert!(plan.is_halted());
        out.clear();
        assert_eq!(
            plan.step_event(&measurement(3, 4), &mut out),
            Err(StepError::Halted)
        );
        plan.resume();
        plan.step_event(&measurement(3, 4), &mut out).unwrap();
        // The overrun step was not applied: only two measurements are in the window.
        assert_eq!(plan.operator().filled(), 2);
        assert_eq!(plan.stats().capacity_overruns, 1);
    }

    #[test]
    fn a_step_whose_first_node_overran_is_retried_after_the_halt() {
        // Measurements 2, 5, 4, 8 at keys 1..=4 give the sums 11 and 17.
        let mut plan = sum_plan(CapacityRule::Halt);
        let mut out = SumOut::with_capacity(1);
        plan.step_event(&measurement(1, 2), &mut out).unwrap();
        out.clear();
        plan.step_event(&measurement(2, 5), &mut out).unwrap();
        let before = plan.cursor();
        assert_eq!(plan.step_seq(), 2);

        // The buffer is still full: the third measurement cannot be emitted.
        assert_eq!(
            plan.step_event(&measurement(3, 4), &mut out),
            Err(StepError::CapacityExceeded)
        );
        assert!(plan.is_halted() && !plan.is_interrupted());
        // Nothing of the step was applied, and the position did not move.
        assert_eq!(plan.operator().filled(), 2);
        assert_eq!(plan.cursor(), before);
        assert_eq!(plan.stats().events, 2);

        plan.resume();
        out.clear();
        // The very same measurement is accepted now and counts once.
        plan.step_event(&measurement(3, 4), &mut out).unwrap();
        assert_eq!(out.as_slice()[0].value, Validity::Valid(11));
        assert_eq!(plan.step_seq(), 3);
        assert_eq!(
            plan.step_event(&measurement(3, 4), &mut out),
            Err(StepError::OutOfOrder)
        );
        out.clear();
        plan.step_event(&measurement(4, 8), &mut out).unwrap();
        assert_eq!(out.as_slice()[0].value, Validity::Valid(17));
        assert_eq!(plan.stats().events, 4);
        assert_eq!(plan.stats().capacity_overruns, 1);
    }

    #[test]
    fn a_timer_whose_first_node_overran_is_retried_after_the_halt() {
        let routes = RouteTable::new(vec![vec![0, 2], vec![1, 2]], vec![1], 3).unwrap();
        let nodes = Counting {
            event_runs: [0; 3],
            timer_runs: [0; 3],
            failing: None,
        };
        let mut plan = EmbeddedPlan::prepare(nodes, routes, CapacityRule::Halt).unwrap();
        let mut full = FixedBuf::with_capacity(1);
        full.push(9).unwrap();
        assert_eq!(
            plan.step_time(5, &mut full),
            Err(StepError::CapacityExceeded)
        );
        assert_eq!(plan.cursor(), None);
        assert!(!plan.is_interrupted());
        plan.resume();
        full.clear();
        plan.step_time(5, &mut full).unwrap();
        assert_eq!(plan.nodes().timer_runs, [0, 1, 0]);
        assert_eq!(
            plan.cursor(),
            Some(StepCursor {
                key: 5,
                phase: StepPhase::Timers { fired: 1 },
                step_seq: 1,
            })
        );
    }

    #[test]
    fn a_late_event_of_the_current_key_runs_in_the_order_it_arrived() {
        let frame = [1.0f32];
        let event =
            |input: u16, key: i64, seq: u64| Event::new(InputPort(input), key, seq, &frame[..]);

        // Waiting events are taken in canonical order: input 0 cannot follow
        // input 1 at one key.
        let mut buffered = counting_plan();
        let mut out = FixedBuf::with_capacity(16);
        assert_eq!(buffered.step_ordering(), StepOrdering::Canonical);
        buffered.step_event(&event(1, 7, 0), &mut out).unwrap();
        assert_eq!(
            buffered.step_event(&event(0, 7, 0), &mut out),
            Err(StepError::OutOfOrder)
        );

        // A live program records the order of arrival: the event on input 0
        // reached it after the one on input 1 had run.
        let mut live = counting_plan().with_step_ordering(StepOrdering::Recorded);
        out.clear();
        live.step_time(7, &mut out).unwrap();
        live.step_event(&event(1, 7, 0), &mut out).unwrap();
        live.step_event(&event(0, 7, 0), &mut out).unwrap();
        assert_eq!(out.as_slice(), &[1, 1, 2, 0, 2]);
        assert_eq!(
            live.cursor(),
            Some(StepCursor {
                key: 7,
                phase: StepPhase::Events {
                    input: InputPort(0),
                    seq: 0
                },
                step_seq: 3,
            })
        );
        // The rules that do not depend on arrival still hold.
        assert_eq!(live.step_time(7, &mut out), Err(StepError::OutOfOrder));
        assert_eq!(
            live.step_event(&event(0, 6, 0), &mut out),
            Err(StepError::OutOfOrder)
        );
        assert_eq!(live.step_seq(), 3);
        live.step_event(&event(1, 8, 0), &mut out).unwrap();
        assert_eq!(live.step_seq(), 4);
    }

    #[test]
    fn a_plan_restored_between_two_arrivals_of_one_key_accepts_the_late_one() {
        let frame = [1.0f32];
        let event = |input: u16, seq: u64| Event::new(InputPort(input), 7, seq, &frame[..]);
        let mut live = counting_plan().with_step_ordering(StepOrdering::Recorded);
        let mut out = FixedBuf::with_capacity(16);
        live.step_event(&event(1, 0), &mut out).unwrap();
        let cursor = live.cursor();
        let runs = live.nodes().event_runs;

        let mut restored = counting_plan().with_step_ordering(StepOrdering::Recorded);
        restored.nodes_mut().event_runs = runs;
        restored.restore_position(cursor);
        assert_eq!(restored.step_seq(), 1);

        for plan in [&mut live, &mut restored] {
            out.clear();
            plan.step_event(&event(0, 0), &mut out).unwrap();
            assert_eq!(out.as_slice(), &[0, 2]);
            assert_eq!(plan.nodes().event_runs, [1, 1, 2]);
            assert_eq!(plan.step_seq(), 2);
        }
        assert_eq!(restored.cursor(), live.cursor());
    }

    #[test]
    fn a_recorded_tape_replays_only_in_its_own_order() {
        let frame = [1.0f32];
        let event = |input: u16, key: i64| Event::new(InputPort(input), key, 0, &frame[..]);
        // What a live run carried out, numbered as it went.
        let tape = [
            RecordedStep {
                step_seq: 1,
                step: Step::Time(7),
                outcome: StepOutcome::Applied,
            },
            RecordedStep {
                step_seq: 2,
                step: Step::Event(event(1, 7)),
                outcome: StepOutcome::Applied,
            },
            RecordedStep {
                step_seq: 3,
                step: Step::Event(event(0, 7)),
                outcome: StepOutcome::Applied,
            },
            RecordedStep {
                step_seq: 4,
                step: Step::Event(event(0, 8)),
                outcome: StepOutcome::Applied,
            },
        ];
        let mut live = counting_plan().with_step_ordering(StepOrdering::Recorded);
        let mut expected = FixedBuf::with_capacity(16);
        live.step_time(7, &mut expected).unwrap();
        live.step_event(&event(1, 7), &mut expected).unwrap();
        live.step_event(&event(0, 7), &mut expected).unwrap();
        live.step_event(&event(0, 8), &mut expected).unwrap();

        // A plan replays the tape whatever ordering it uses for new steps.
        let mut replayed = counting_plan();
        let mut out = FixedBuf::with_capacity(16);
        for recorded in &tape {
            replayed.replay_step(recorded, &mut out).unwrap();
        }
        assert_eq!(out.as_slice(), expected.as_slice());
        assert_eq!(replayed.cursor(), live.cursor());
        assert_eq!(replayed.nodes().event_runs, live.nodes().event_runs);

        // A step that is skipped, repeated or moved is refused untouched.
        let mut strict = counting_plan();
        out.clear();
        strict.replay_step(&tape[0], &mut out).unwrap();
        for wrong in [&tape[0], &tape[2], &tape[3]] {
            assert_eq!(
                strict.replay_step(wrong, &mut out),
                Err(StepError::OutOfOrder)
            );
        }
        // The right number on a step that goes back in key is refused too.
        let backwards = RecordedStep {
            step_seq: 2,
            step: Step::Event(event(0, 6)),
            outcome: StepOutcome::Applied,
        };
        assert_eq!(
            strict.replay_step(&backwards, &mut out),
            Err(StepError::OutOfOrder)
        );
        assert_eq!(strict.step_seq(), 1);
        assert_eq!(strict.nodes().event_runs, [0, 0, 0]);
        strict.replay_step(&tape[1], &mut out).unwrap();
    }

    #[test]
    fn the_historical_runner_replays_a_live_tape_of_one_operator() {
        // Key 7 arrives as 20 then 10: the live order, not the stored one.
        let event = |seq: u64, value: i64| Event::new(InputPort(0), 7, seq, value);
        let mut live = sum_plan(CapacityRule::Halt).with_step_ordering(StepOrdering::Recorded);
        let mut expected = SumOut::with_capacity(8);
        let mut tape = Vec::new();
        for step in [
            Step::Event(event(1, 20)),
            Step::Event(event(0, 10)),
            Step::Event(event(2, 30)),
        ] {
            let Step::Event(arrived) = &step else {
                unreachable!()
            };
            live.step_event(arrived, &mut expected).unwrap();
            tape.push(live.record(step));
        }

        let mut historical = rolling_sum();
        let mut cursor = None;
        let mut out: Vec<Emitted<i64, Validity<i64>>> = Vec::new();
        replay_steps(&mut historical, &mut cursor, tape.clone(), &mut out).unwrap();
        assert_eq!(out.as_slice(), expected.as_slice());
        assert_eq!(cursor, live.cursor());
        let (mut live_state, mut replayed_state) = (Vec::new(), Vec::new());
        live.operator().snapshot(&mut live_state);
        historical.snapshot(&mut replayed_state);
        assert_eq!(replayed_state, live_state);

        // The same steps in canonical order are a different run.
        let mut other = rolling_sum();
        tape.swap(0, 1);
        assert_eq!(
            replay_steps(&mut other, &mut None, tape, &mut out),
            Err(OperatorError::StepOutOfOrder)
        );
        assert_eq!(other.filled(), 0);
    }

    #[test]
    fn a_replayed_overrun_resets_the_whole_route_of_the_step() {
        let frame = [1.0f32];
        let event = |input: u16, key: i64| Event::new(InputPort(input), key, 0, &frame[..]);
        let mut live = counting_plan();
        let mut out = FixedBuf::with_capacity(2);
        let mut tape = Vec::new();
        live.step_event(&event(0, 1), &mut out).unwrap();
        tape.push(live.record(Step::Event(event(0, 1))));
        out.clear();
        live.step_event(&event(1, 2), &mut out).unwrap();
        tape.push(live.record(Step::Event(event(1, 2))));
        // One place is left: slot 0 runs, slot 2 overruns, both are reset.
        out.clear();
        out.push(9).unwrap();
        assert_eq!(
            live.step_event(&event(0, 3), &mut out),
            Err(StepError::CapacityExceeded)
        );
        tape.push(live.record(Step::Event(event(0, 3))));
        assert_eq!(
            tape[2].outcome,
            StepOutcome::Interrupted(InterruptionReason::CapacityExceeded)
        );
        assert_eq!(live.nodes().event_runs, [0, 1, 0]);

        let mut replayed = counting_plan();
        let mut roomy = FixedBuf::with_capacity(64);
        for recorded in &tape {
            replayed.replay_step(recorded, &mut roomy).unwrap();
        }
        assert_eq!(replayed.nodes().event_runs, live.nodes().event_runs);
        assert_eq!(replayed.cursor(), live.cursor());
        // The reset step wrote nothing, and its tape entry can be recorded again.
        assert_eq!(roomy.as_slice(), &[0, 2, 1, 2]);
        assert_eq!(replayed.record(tape[2].step), tape[2]);

        // A recorded reset of an unknown input is refused untouched.
        let stray = RecordedStep {
            step_seq: 4,
            step: Step::Event(event(7, 4)),
            outcome: tape[2].outcome,
        };
        assert_eq!(
            replayed.replay_step(&stray, &mut roomy),
            Err(StepError::UnroutedInput(InputPort(7)))
        );
        assert_eq!(replayed.step_seq(), 3);
    }

    #[test]
    fn a_replay_without_room_halts_instead_of_inventing_a_reset() {
        // The live run had room for every step; the replay buffer is full.
        let mut live = sum_plan(CapacityRule::ResetAffected);
        let mut out = SumOut::with_capacity(8);
        let tape = [(1, 2), (2, 5), (3, 4)].map(|(key, value)| {
            live.step_event(&measurement(key, value), &mut out).unwrap();
            live.record(Step::Event(measurement(key, value)))
        });
        let mut replayed = sum_plan(CapacityRule::ResetAffected);
        let mut tight = SumOut::with_capacity(2);
        replayed.replay_step(&tape[0], &mut tight).unwrap();
        replayed.replay_step(&tape[1], &mut tight).unwrap();
        assert_eq!(
            replayed.replay_step(&tape[2], &mut tight),
            Err(StepError::CapacityExceeded)
        );
        assert!(replayed.is_halted());
        assert_eq!((replayed.step_seq(), replayed.operator().filled()), (2, 2));
        // With room the same entry goes through and the replay is exact.
        replayed.resume();
        tight.clear();
        replayed.replay_step(&tape[2], &mut tight).unwrap();
        assert_eq!(tight.as_slice(), &out.as_slice()[2..]);
        assert_eq!(replayed.cursor(), live.cursor());
        assert_eq!(replayed.operator().filled(), live.operator().filled());
    }

    #[test]
    fn capacity_overrun_can_interrupt_the_affected_nodes() {
        let mut plan = sum_plan(CapacityRule::ResetAffected);
        let mut out = SumOut::with_capacity(1);
        plan.step_event(&measurement(1, 2), &mut out).unwrap();
        assert_eq!(
            plan.step_event(&measurement(2, 5), &mut out),
            Err(StepError::CapacityExceeded)
        );
        assert!(!plan.is_halted());
        assert_eq!(plan.operator().filled(), 0);
        out.clear();
        plan.step_event(&measurement(3, 4), &mut out).unwrap();
        assert_eq!(
            out.as_slice()[0].value,
            Validity::Invalid(InvalidReason::Interrupted)
        );
    }

    /// A two-input program: slot 0 follows input 0, slot 1 follows input 1 and
    /// slot 2 follows both. Each node counts its runs and logs its slot.
    struct Counting {
        event_runs: [u32; 3],
        timer_runs: [u32; 3],
        /// A slot whose node fails with an overflow before changing its state.
        failing: Option<usize>,
    }

    impl EmbeddedNodes for Counting {
        type Key = i64;
        type Input<'a> = &'a [f32];
        type Output<'o> = FixedBuf<usize>;

        fn node_count(&self) -> usize {
            3
        }

        fn on_event(
            &mut self,
            slot: usize,
            event: &Event<i64, &[f32]>,
            out: &mut FixedBuf<usize>,
        ) -> Result<(), OperatorError> {
            if event.value.is_empty() {
                return Err(OperatorError::InvalidInput("empty frame"));
            }
            if self.failing == Some(slot) {
                return Err(OperatorError::ArithmeticOverflow);
            }
            // Like every operator, the node changes nothing when it fails.
            out.push(slot)
                .map_err(|_| OperatorError::OutputCapacityExceeded)?;
            self.event_runs[slot] += 1;
            Ok(())
        }

        fn on_time(
            &mut self,
            slot: usize,
            _time: &i64,
            out: &mut FixedBuf<usize>,
        ) -> Result<(), OperatorError> {
            out.push(slot)
                .map_err(|_| OperatorError::OutputCapacityExceeded)?;
            self.timer_runs[slot] += 1;
            Ok(())
        }

        fn reset(&mut self, slot: usize, _interruption: &Interruption<i64>) {
            self.event_runs[slot] = 0;
        }
    }

    fn counting_plan() -> EmbeddedPlan<Counting> {
        let routes = RouteTable::new(vec![vec![0, 2], vec![1, 2]], vec![1], 3).unwrap();
        let nodes = Counting {
            event_runs: [0; 3],
            timer_runs: [0; 3],
            failing: None,
        };
        EmbeddedPlan::prepare(nodes, routes, CapacityRule::ResetAffected).unwrap()
    }

    #[test]
    fn events_reach_only_the_affected_nodes_in_dependency_order() {
        let mut plan = counting_plan();
        let mut out = FixedBuf::with_capacity(8);
        let frame = [1.0f32, 2.0];
        plan.step_event(&Event::new(InputPort(0), 1, 0, &frame[..]), &mut out)
            .unwrap();
        assert_eq!(out.as_slice(), &[0, 2]);
        out.clear();
        plan.step_event(&Event::new(InputPort(1), 1, 0, &frame[..]), &mut out)
            .unwrap();
        assert_eq!(out.as_slice(), &[1, 2]);
        out.clear();
        plan.step_time(2, &mut out).unwrap();
        assert_eq!(out.as_slice(), &[1]);
        assert_eq!(plan.nodes().event_runs, [1, 1, 2]);
        assert_eq!(plan.nodes().timer_runs, [0, 1, 0]);
        assert_eq!(plan.stats().node_runs, 5);
    }

    #[test]
    fn a_failing_node_stops_the_step_and_is_reported() {
        let mut plan = counting_plan();
        let mut out = FixedBuf::with_capacity(8);
        let empty: [f32; 0] = [];
        assert_eq!(
            plan.step_event(&Event::new(InputPort(0), 1, 0, &empty[..]), &mut out),
            Err(StepError::Operator(OperatorError::InvalidInput(
                "empty frame"
            )))
        );
        assert_eq!(plan.nodes().event_runs, [0, 0, 0]);
    }

    #[test]
    fn a_step_applied_in_part_cannot_be_applied_twice() {
        let mut plan = counting_plan();
        plan.nodes_mut().failing = Some(2);
        let mut out = FixedBuf::with_capacity(8);
        let frame = [1.0f32];
        let event = Event::new(InputPort(0), 1, 0, &frame[..]);
        // Slot 0 runs, then slot 2 fails.
        assert_eq!(
            plan.step_event(&event, &mut out),
            Err(StepError::Operator(OperatorError::ArithmeticOverflow))
        );
        assert_eq!(plan.nodes().event_runs, [1, 0, 0]);
        assert!(plan.is_interrupted());

        // Neither a retry nor any other step runs a node again.
        plan.nodes_mut().failing = None;
        assert_eq!(
            plan.step_event(&event, &mut out),
            Err(StepError::Interrupted)
        );
        assert_eq!(plan.step_time(2, &mut out), Err(StepError::Interrupted));
        plan.resume();
        assert_eq!(
            plan.step_event(&event, &mut out),
            Err(StepError::Interrupted)
        );
        assert_eq!(plan.nodes().event_runs, [1, 0, 0]);
        assert_eq!(plan.stats().node_runs, 2);

        // An interruption of one input does not make the nodes consistent.
        plan.reset(&Interruption {
            scope: InterruptionScope::Input(InputPort(1)),
            reason: InterruptionReason::Requested,
        });
        assert!(plan.is_interrupted());

        plan.reset(&Interruption {
            scope: InterruptionScope::AllState,
            reason: InterruptionReason::Requested,
        });
        assert!(!plan.is_interrupted());
        assert_eq!(plan.nodes().event_runs, [0, 0, 0]);
        plan.step_event(&event, &mut out).unwrap();
        assert_eq!(plan.nodes().event_runs, [1, 0, 1]);
    }

    #[test]
    fn a_checkpoint_restore_clears_a_step_applied_in_part() {
        let mut plan = counting_plan();
        let mut out = FixedBuf::with_capacity(8);
        let frame = [1.0f32];
        plan.step_event(&Event::new(InputPort(0), 1, 0, &frame[..]), &mut out)
            .unwrap();
        let (saved_runs, saved_cursor) = (plan.nodes().event_runs, plan.cursor());

        plan.nodes_mut().failing = Some(2);
        let failing = Event::new(InputPort(0), 2, 0, &frame[..]);
        assert_eq!(
            plan.step_event(&failing, &mut out),
            Err(StepError::Operator(OperatorError::ArithmeticOverflow))
        );
        assert_eq!(
            plan.step_event(&failing, &mut out),
            Err(StepError::Interrupted)
        );

        plan.nodes_mut().event_runs = saved_runs;
        plan.nodes_mut().failing = None;
        plan.restore_position(saved_cursor);
        plan.step_event(&failing, &mut out).unwrap();
        assert_eq!(plan.nodes().event_runs, [2, 0, 2]);
    }

    #[test]
    fn a_halting_overrun_after_another_node_ran_needs_more_than_a_resume() {
        let routes = RouteTable::new(vec![vec![0, 2], vec![1, 2]], vec![1], 3).unwrap();
        let nodes = Counting {
            event_runs: [0; 3],
            timer_runs: [0; 3],
            failing: None,
        };
        let mut plan = EmbeddedPlan::prepare(nodes, routes, CapacityRule::Halt).unwrap();
        let frame = [1.0f32];
        let mut tight = FixedBuf::with_capacity(1);
        // Slot 0 fills the buffer, slot 2 overruns it.
        assert_eq!(
            plan.step_event(&Event::new(InputPort(0), 1, 0, &frame[..]), &mut tight),
            Err(StepError::CapacityExceeded)
        );
        assert!(plan.is_halted() && plan.is_interrupted());
        plan.resume();
        tight.clear();
        assert_eq!(
            plan.step_event(&Event::new(InputPort(0), 2, 0, &frame[..]), &mut tight),
            Err(StepError::Interrupted)
        );
        assert_eq!(plan.nodes().event_runs, [1, 0, 0]);
    }

    #[test]
    fn capacity_overrun_resets_every_affected_node() {
        let mut plan = counting_plan();
        let frame = [1.0f32];
        let mut roomy = FixedBuf::with_capacity(8);
        for input in [0, 1] {
            plan.step_event(&Event::new(InputPort(input), 1, 0, &frame[..]), &mut roomy)
                .unwrap();
        }
        assert_eq!(plan.nodes().event_runs, [1, 1, 2]);

        // Slot 0 overruns at once, so dispatch never reaches slot 2. Slot 2
        // depends on the same input and is interrupted all the same; slot 1
        // keeps its state.
        let mut none = FixedBuf::with_capacity(0);
        assert_eq!(
            plan.step_event(&Event::new(InputPort(0), 2, 0, &frame[..]), &mut none),
            Err(StepError::CapacityExceeded)
        );
        assert_eq!(plan.nodes().event_runs, [0, 1, 0]);
        assert!(!plan.is_interrupted() && !plan.is_halted());

        // The step counts as taken: the plan continues after it.
        plan.step_event(&Event::new(InputPort(0), 3, 0, &frame[..]), &mut roomy)
            .unwrap();
        assert_eq!(plan.nodes().event_runs, [1, 1, 1]);
    }

    #[test]
    fn a_cloned_buffer_reserves_its_full_capacity() {
        let mut original = FixedBuf::with_capacity(4);
        original.push(7u32).unwrap();
        let mut cloned = original.clone();
        assert_eq!(cloned, original);
        assert!(cloned.items.capacity() >= 4);
        let reserved = cloned.items.as_ptr();
        for item in 0..3 {
            cloned.push(item).unwrap();
        }
        assert_eq!(cloned.push(9), Err(9));
        // The items never moved: no push had to grow the buffer.
        assert_eq!(cloned.items.as_ptr(), reserved);
        assert_eq!(original.len(), 1);
    }

    #[test]
    fn routes_are_validated_when_prepared() {
        assert_eq!(
            RouteTable::new(vec![vec![0, 3]], vec![], 3),
            Err(PrepareError::SlotOutOfRange {
                slot: 3,
                node_count: 3
            })
        );
        assert_eq!(
            RouteTable::new(vec![vec![2, 1]], vec![], 3),
            Err(PrepareError::RouteNotInDependencyOrder)
        );
        assert_eq!(
            RouteTable::new(vec![], vec![1, 1], 3),
            Err(PrepareError::RouteNotInDependencyOrder)
        );
        let nodes = Counting {
            event_runs: [0; 3],
            timer_runs: [0; 3],
            failing: None,
        };
        assert_eq!(
            EmbeddedPlan::prepare(nodes, RouteTable::single(), CapacityRule::Halt).err(),
            Some(PrepareError::NodeCountMismatch {
                routes: 1,
                nodes: 3
            })
        );
    }

    #[test]
    fn operators_and_plans_are_send_without_being_sync() {
        struct NotSync {
            descriptor: OperatorDescriptor,
            scratch: std::cell::Cell<f32>,
        }
        impl EventOperator for NotSync {
            type Key = i64;
            type Input<'a> = (&'a [f32], &'a [bool]);
            type Output<'o> = [f32];

            fn descriptor(&self) -> &OperatorDescriptor {
                &self.descriptor
            }
            fn on_event(
                &mut self,
                event: &Event<i64, (&[f32], &[bool])>,
                out: &mut [f32],
            ) -> Result<(), OperatorError> {
                let (values, valid) = event.value;
                for ((slot, value), valid) in out.iter_mut().zip(values).zip(valid) {
                    self.scratch.set(*value);
                    *slot = if *valid { self.scratch.get() } else { 0.0 };
                }
                Ok(())
            }
            fn on_time(&mut self, _time: &i64, _out: &mut [f32]) -> Result<(), OperatorError> {
                Ok(())
            }
            fn reset(&mut self, _interruption: &Interruption<i64>) {}
            fn snapshot(&self, _payload: &mut Vec<u8>) {}
            fn restore(&mut self, _payload: &[u8]) -> Result<(), RestoreError> {
                Ok(())
            }
        }
        fn assert_send<T: Send>(_: &T) {}

        let operator = NotSync {
            descriptor: OperatorDescriptor {
                operator_id: LogicalStreamId(Digest::from_bytes([2; 32])),
                code_version: "1".into(),
                state_format_version: 1,
                params_hash: Digest::from_bytes([0; 32]),
            },
            scratch: std::cell::Cell::new(0.0),
        };
        let mut plan = EmbeddedPlan::single(operator, CapacityRule::Halt);
        assert_send(&plan);
        let (values, valid, mut out) = ([1.0f32, 2.0, 3.0], [true, false, true], [9.0f32; 3]);
        plan.step_event(
            &Event::new(InputPort(0), 1, 0, (&values[..], &valid[..])),
            &mut out[..],
        )
        .unwrap();
        assert_eq!(out, [1.0, 0.0, 3.0]);
    }

    type Versions = (
        AsyncVersionWriter<Vec<f32>, u64>,
        AsyncVersionReader<Vec<f32>, u64>,
    );

    fn slot() -> Versions {
        AsyncVersionSlot::new(4, 4).unwrap().split()
    }

    /// A version whose value is its sequence number.
    fn version(
        sequence: u64,
        received_at: u64,
        valid_from: u64,
        valid_until: u64,
    ) -> PreparedVersion<Vec<f32>, u64> {
        PreparedVersion {
            sequence,
            received_at,
            valid_from,
            valid_until,
            value: vec![sequence as f32],
        }
    }

    /// A restore that took `taken_in` versions in and left nothing pending.
    fn complete(taken_in: usize) -> RestoreStats {
        RestoreStats {
            taken_in,
            pending_retirements: 0,
        }
    }

    fn receive_all<T>(reader: &mut AsyncVersionReader<T, u64>) -> Vec<(u64, u64)> {
        std::iter::from_fn(|| reader.receive())
            .map(|delivery| (delivery.sequence, delivery.received_at))
            .collect()
    }

    /// The sequence number of the version a step at `now` uses.
    fn used<T>(reader: &mut AsyncVersionReader<T, u64>, now: u64) -> Option<u64> {
        match reader.read(now) {
            AsyncInput::Valid(version) => Some(version.sequence),
            _ => None,
        }
    }

    #[test]
    fn missing_version_is_explicit() {
        let (_writer, mut reader) = slot();
        assert_eq!(reader.receive(), None);
        assert_eq!(reader.read(1), AsyncInput::Missing);
    }

    #[test]
    fn a_version_is_usable_only_strictly_after_its_receipt() {
        let (mut writer, mut reader) = slot();
        writer.publish(version(1, 50, 0, 100)).unwrap();
        assert_eq!(receive_all(&mut reader), vec![(1, 50)]);
        // Received at 50: a step at 49 or at 50 itself must not see it.
        assert_eq!(reader.read(49), AsyncInput::Missing);
        assert_eq!(reader.read(50), AsyncInput::Missing);
        match reader.read(51) {
            AsyncInput::Valid(version) => {
                assert_eq!((version.sequence, version.received_at), (1, 50));
                assert_eq!((*version.valid_from, *version.valid_until), (0, 100));
                assert_eq!(version.value, &vec![1.0]);
            }
            other => panic!("expected a valid version, got {other:?}"),
        }
        assert_eq!(reader.read(100).valid(), Some(&vec![1.0]));
        let expired = ExpiredVersion {
            sequence: 1,
            received_at: 50,
            valid_until: 100,
        };
        assert_eq!(reader.read(101), AsyncInput::Expired(expired));
        // The expired version went back to the writer and stays reported.
        assert_eq!(writer.reclaim(), 1);
        assert_eq!(reader.read(102), AsyncInput::Expired(expired));
    }

    #[test]
    fn a_version_is_not_used_before_its_window_opens() {
        let (mut writer, mut reader) = slot();
        writer.publish(version(1, 7, 10, 20)).unwrap();
        receive_all(&mut reader);
        // Before the window opens the step learns what is coming, not its value.
        let upcoming = reader.read(9);
        assert_eq!(
            upcoming,
            AsyncInput::NotYetValid(VersionMeta {
                sequence: 1,
                received_at: 7,
                valid_from: 10,
                valid_until: 20,
            })
        );
        assert_eq!(upcoming.valid(), None);
        // From the first valid position on the value is there.
        match reader.read(10) {
            AsyncInput::Valid(version) => {
                assert_eq!((version.sequence, version.received_at), (1, 7));
                assert_eq!((*version.valid_from, *version.valid_until), (10, 20));
                assert_eq!(version.value, &vec![1.0f32]);
            }
            other => panic!("expected the version, got {other:?}"),
        }
        assert_eq!(reader.read(10).valid(), Some(&vec![1.0f32]));
        assert_eq!(used(&mut reader, 20), Some(1));
        assert!(matches!(reader.read(21), AsyncInput::Expired(_)));
    }

    #[test]
    fn a_version_that_arrives_expired_shows_nothing_until_after_its_receipt() {
        // Received at 50, yet valid only up to 40.
        let (mut writer, mut reader) = slot();
        writer.publish(version(1, 50, 30, 40)).unwrap();
        assert_eq!(receive_all(&mut reader), vec![(1, 50)]);
        // Steps up to the receipt position know nothing of the version.
        for now in [45, 50] {
            assert_eq!(reader.read(now), AsyncInput::Missing);
            assert_eq!(reader.snapshot().last_expired, None);
            assert_eq!(reader.highest_activated(), None);
            assert_eq!(writer.reclaim(), 0);
        }
        // The first later step finds it expired and hands it back.
        assert_eq!(
            reader.read(51),
            AsyncInput::Expired(ExpiredVersion {
                sequence: 1,
                received_at: 50,
                valid_until: 40,
            })
        );
        assert_eq!(writer.reclaim(), 1);
    }

    #[test]
    fn a_version_received_later_does_not_replace_what_earlier_steps_report() {
        // Version 1 expired at 20. Version 2 is received at 50, already
        // expired, and version 3 at 50 as well, valid from 60.
        let run = |with_later: bool| {
            let (mut writer, mut reader) = slot();
            writer.publish(version(1, 5, 5, 20)).unwrap();
            if with_later {
                writer.publish(version(2, 50, 30, 40)).unwrap();
                writer.publish(version(3, 50, 60, 70)).unwrap();
            }
            receive_all(&mut reader);
            let seen: Vec<String> = [10, 21, 45, 50]
                .into_iter()
                .map(|now| format!("{:?}", reader.read(now)))
                .collect();
            (seen, writer, reader)
        };
        let (with_later, _writer, mut reader) = run(true);
        let (without_later, ..) = run(false);
        // Up to the receipt position both runs read exactly the same.
        assert_eq!(with_later, without_later);
        assert!(with_later[3].contains("Expired") && with_later[3].contains("sequence: 1"));
        // After it the newest of the received versions is reported.
        assert_eq!(
            reader.read(51),
            AsyncInput::NotYetValid(VersionMeta {
                sequence: 3,
                received_at: 50,
                valid_from: 60,
                valid_until: 70,
            })
        );
        assert_eq!(used(&mut reader, 60), Some(3));
    }

    #[test]
    fn a_restored_reader_never_uses_a_version_older_than_one_that_was_in_use() {
        // Version 1 is older and valid in [120, 140]; version 2 is valid in
        // [95, 115], comes into use and expires before the checkpoint.
        let publish_both = |writer: &mut AsyncVersionWriter<Vec<f32>, u64>| {
            writer.publish(version(1, 90, 120, 140)).unwrap();
            writer.publish(version(2, 95, 95, 115)).unwrap();
        };
        let (mut writer, mut uninterrupted) = slot();
        publish_both(&mut writer);
        receive_all(&mut uninterrupted);
        assert_eq!(used(&mut uninterrupted, 100), Some(2));
        let expired = ExpiredVersion {
            sequence: 2,
            received_at: 95,
            valid_until: 115,
        };
        assert_eq!(uninterrupted.read(116), AsyncInput::Expired(expired));
        let checkpoint = uninterrupted.snapshot();
        assert_eq!(
            checkpoint,
            AsyncReaderSnapshot {
                highest_activated: Some(2),
                last_expired: Some(expired),
                last_read: Some(116),
            }
        );

        // The restarted program publishes the archived versions again.
        let (mut restarted_writer, mut restored) = slot();
        publish_both(&mut restarted_writer);
        assert_eq!(restored.restore(&checkpoint), complete(2));
        assert_eq!(restored.snapshot(), checkpoint);
        assert_eq!(restored.highest_activated(), Some(2));

        // Without the snapshot a fresh reader takes version 1 into use.
        let (mut forgetful_writer, mut forgetful) = slot();
        publish_both(&mut forgetful_writer);
        receive_all(&mut forgetful);
        assert_eq!(used(&mut forgetful, 120), Some(1));

        for now in 116..=141 {
            let after_restore = format!("{:?}", restored.read(now));
            assert_eq!(after_restore, format!("{:?}", uninterrupted.read(now)));
            assert_eq!(
                after_restore,
                format!("{:?}", AsyncInput::<Vec<f32>, u64>::Expired(expired))
            );
        }
        // Both versions went back to the writer at the first read.
        assert_eq!(restarted_writer.reclaim(), 2);
        assert_eq!(restored.read(115), AsyncInput::PositionRegressed);

        // Only a newer version ends the gap, exactly as without the restart.
        for (writer, reader) in [
            (&mut writer, &mut uninterrupted),
            (&mut restarted_writer, &mut restored),
        ] {
            writer.publish(version(3, 141, 0, u64::MAX)).unwrap();
            assert_eq!(receive_all(reader), vec![(3, 141)]);
            assert_eq!(used(reader, 142), Some(3));
        }
    }

    #[test]
    fn a_restored_one_slot_queue_accepts_the_next_version_before_the_next_read() {
        let one_slot = || -> Versions { AsyncVersionSlot::new(1, 1).unwrap().split() };
        // Version 1 was in use, expired and was handed back by the read at 50.
        let (mut writer, mut uninterrupted) = one_slot();
        writer.publish(version(1, 10, 10, 40)).unwrap();
        receive_all(&mut uninterrupted);
        assert_eq!(used(&mut uninterrupted, 20), Some(1));
        assert!(matches!(uninterrupted.read(50), AsyncInput::Expired(_)));
        let checkpoint = uninterrupted.snapshot();
        assert_eq!(checkpoint.last_read, Some(50));

        // The restart publishes the archived version again and restores.
        let (mut restarted_writer, mut restored) = one_slot();
        restarted_writer.publish(version(1, 10, 10, 40)).unwrap();
        assert_eq!(
            restarted_writer.publish(version(2, 51, 51, 90)),
            Err(PublishRejection::ReadyQueueFull)
        );
        assert_eq!(restored.restore(&checkpoint), complete(1));
        assert_eq!(restored.snapshot(), checkpoint);

        // Both accept the next version before any further read.
        for (writer, reader) in [
            (&mut writer, &mut uninterrupted),
            (&mut restarted_writer, &mut restored),
        ] {
            writer.publish(version(3, 51, 51, 90)).unwrap();
            assert_eq!(receive_all(reader), vec![(3, 51)]);
            assert!(matches!(reader.read(51), AsyncInput::Expired(old) if old.sequence == 1));
            assert_eq!(used(reader, 52), Some(3));
            assert_eq!(reader.refused_retirements(), 0);
        }
        assert_eq!(restored.snapshot(), uninterrupted.snapshot());
    }

    #[test]
    fn a_restore_with_a_smaller_return_queue_is_finished_before_live_delivery() {
        let archived = || [version(1, 10, 10, 40), version(2, 11, 11, 50)];
        let small = || -> Versions { AsyncVersionSlot::new(2, 1).unwrap().split() };
        // Each read retires one version, and the writer reclaims in between.
        let (mut writer, mut uninterrupted) = small();
        for version in archived() {
            writer.publish(version).unwrap();
        }
        receive_all(&mut uninterrupted);
        for now in [45, 55] {
            uninterrupted.read(now);
            assert_eq!(writer.reclaim(), 1);
        }
        assert_eq!(uninterrupted.refused_retirements(), 0);
        let checkpoint = uninterrupted.snapshot();

        // The restart has both to hand back at once, with room for one.
        let (mut restarted_writer, mut restored) = small();
        for version in archived() {
            restarted_writer.publish(version).unwrap();
        }
        assert_eq!(
            restored.restore(&checkpoint),
            RestoreStats {
                taken_in: 2,
                pending_retirements: 1,
            }
        );
        // Without a reclaim nothing moves, and the call can be repeated.
        assert_eq!(restored.finish_restore(), 1);
        assert_eq!(restarted_writer.reclaim(), 1);
        assert_eq!(restored.finish_restore(), 0);
        assert_eq!(restarted_writer.reclaim(), 1);
        assert_eq!(restored.finish_restore(), 0);
        assert_eq!(restored.snapshot(), checkpoint);

        // Both ready slots are free: two versions arrive before the next read.
        for (writer, reader) in [
            (&mut writer, &mut uninterrupted),
            (&mut restarted_writer, &mut restored),
        ] {
            writer.publish(version(3, 56, 56, 70)).unwrap();
            writer.publish(version(4, 57, 60, 90)).unwrap();
            assert_eq!(writer.refused_full(), 0);
            assert_eq!(receive_all(reader), vec![(3, 56), (4, 57)]);
        }
        for now in 55..=92 {
            assert_eq!(
                format!("{:?}", restored.read(now)),
                format!("{:?}", uninterrupted.read(now))
            );
        }
        assert_eq!(restored.snapshot(), uninterrupted.snapshot());
    }

    #[test]
    fn a_finished_restore_leaves_room_to_retire_a_version_at_the_next_read() {
        let archived = || {
            [
                version(1, 10, 10, 40),
                version(2, 11, 11, 50),
                version(3, 12, 12, 60),
            ]
        };
        let small = || -> Versions { AsyncVersionSlot::new(3, 1).unwrap().split() };
        // Versions 1 and 2 are retired one by one; 3 survives the checkpoint.
        let (mut writer, mut uninterrupted) = small();
        for version in archived() {
            writer.publish(version).unwrap();
        }
        receive_all(&mut uninterrupted);
        for now in [45, 55] {
            assert_eq!(used(&mut uninterrupted, now), Some(3));
            assert_eq!(writer.reclaim(), 1);
        }
        let checkpoint = uninterrupted.snapshot();

        // The documented sequence, with the reclaim after the loop.
        let (mut restarted_writer, mut restored) = small();
        for version in archived() {
            restarted_writer.publish(version).unwrap();
        }
        let mut pending = restored.restore(&checkpoint).pending_retirements;
        assert_eq!(pending, 1);
        while pending > 0 {
            restarted_writer.reclaim();
            pending = restored.finish_restore();
        }
        assert_eq!(restarted_writer.reclaim(), 1);

        // Version 3 expires before the first live publish. The read hands it
        // back, so all three ready slots are free for fresh versions.
        let refused = restored.refused_retirements();
        for (writer, reader) in [
            (&mut writer, &mut uninterrupted),
            (&mut restarted_writer, &mut restored),
        ] {
            assert!(matches!(reader.read(61), AsyncInput::Expired(old) if old.sequence == 3));
            for sequence in 4..=6 {
                writer.publish(version(sequence, 62, 62, 90)).unwrap();
            }
            assert_eq!(writer.refused_full(), 0);
            assert_eq!(receive_all(reader), vec![(4, 62), (5, 62), (6, 62)]);
        }
        assert_eq!(restored.refused_retirements(), refused);
        for now in 62..=92 {
            assert_eq!(
                format!("{:?}", restored.read(now)),
                format!("{:?}", uninterrupted.read(now))
            );
        }
        assert_eq!(restored.snapshot(), uninterrupted.snapshot());
    }

    #[test]
    fn archived_versions_are_restored_in_turns_through_a_one_slot_queue() {
        // Versions 1 and 2 were in use one after the other; 2 still is.
        let archived = || [version(1, 10, 10, 40), version(2, 50, 50, 90)];
        let (mut writer, mut uninterrupted) = AsyncVersionSlot::new(1, 1).unwrap().split();
        for (version, now) in archived().into_iter().zip([20, 60]) {
            let sequence = version.sequence;
            writer.publish(version).unwrap();
            receive_all(&mut uninterrupted);
            assert_eq!(used(&mut uninterrupted, now), Some(sequence));
            if sequence == 1 {
                uninterrupted.read(50);
            }
        }
        let checkpoint = uninterrupted.snapshot();

        let (mut restarted_writer, mut restored) = AsyncVersionSlot::new(1, 1).unwrap().split();
        for version in archived() {
            restarted_writer.publish(version).unwrap();
            assert_eq!(restored.restore(&checkpoint), complete(1));
        }
        // Each kept its archived receipt position: none counts as late, and
        // a read at the checkpoint position itself sees version 2 again.
        assert_eq!(restored.late_receipts(), 0);
        for now in 60..=92 {
            assert_eq!(
                format!("{:?}", restored.read(now)),
                format!("{:?}", uninterrupted.read(now))
            );
        }
        assert_eq!(restored.snapshot(), uninterrupted.snapshot());
    }

    #[test]
    fn a_restore_keeps_what_the_interrupted_reader_still_held() {
        // At the last read, 100, version 2 is in use, version 3 is valid only
        // later, and version 4 is received at 100, already past its window.
        let publish_all = |writer: &mut AsyncVersionWriter<Vec<f32>, u64>| {
            writer.publish(version(2, 90, 90, 110)).unwrap();
            writer.publish(version(3, 95, 120, 130)).unwrap();
            writer.publish(version(4, 100, 80, 85)).unwrap();
        };
        let (mut writer, mut uninterrupted) = slot();
        publish_all(&mut writer);
        receive_all(&mut uninterrupted);
        assert_eq!(used(&mut uninterrupted, 100), Some(2));
        let checkpoint = uninterrupted.snapshot();

        let (mut restarted_writer, mut restored) = slot();
        publish_all(&mut restarted_writer);
        assert_eq!(restored.restore(&checkpoint), complete(3));
        // Nothing went back early, and nothing about version 4 shows.
        assert_eq!((writer.reclaim(), restarted_writer.reclaim()), (0, 0));
        assert_eq!(restored.snapshot(), checkpoint);
        for now in 100..=131 {
            assert_eq!(
                format!("{:?}", restored.read(now)),
                format!("{:?}", uninterrupted.read(now))
            );
            assert_eq!(restarted_writer.reclaim(), writer.reclaim());
        }
    }

    #[test]
    fn a_restore_never_moves_a_reader_backwards() {
        let (mut writer, mut reader) = slot();
        writer.publish(version(4, 10, 10, 20)).unwrap();
        receive_all(&mut reader);
        assert_eq!(used(&mut reader, 15), Some(4));
        assert!(matches!(reader.read(30), AsyncInput::Expired(_)));
        let current = reader.snapshot();
        let older = AsyncReaderSnapshot {
            highest_activated: Some(2),
            last_expired: Some(ExpiredVersion {
                sequence: 2,
                received_at: 1,
                valid_until: 5,
            }),
            last_read: Some(8),
        };
        assert_eq!(reader.restore(&older), complete(0));
        assert_eq!(reader.snapshot(), current);
        assert_eq!(
            reader.restore(&AsyncReaderSnapshot {
                highest_activated: None,
                last_expired: None,
                last_read: None,
            }),
            complete(0)
        );
        assert_eq!(reader.snapshot(), current);
    }

    #[test]
    fn a_delayed_wake_uses_only_what_was_received_before_each_step() {
        // A arrives at 99 and B at 105. The step for deadline 100 only runs
        // when the loop wakes at 110, with both versions already queued.
        let run = |with_b: bool| {
            let (mut writer, mut reader) = slot();
            writer.publish(version(1, 99, 0, u64::MAX)).unwrap();
            if with_b {
                writer.publish(version(2, 105, 0, u64::MAX)).unwrap();
            }
            let deliveries = receive_all(&mut reader);
            let used: Vec<Option<u64>> = [100, 105, 106]
                .into_iter()
                .map(|now| used(&mut reader, now))
                .collect();
            (deliveries, used, writer.reclaim())
        };
        let (deliveries, used_with_b, handed_back) = run(true);
        assert_eq!(deliveries, vec![(1, 99), (2, 105)]);
        assert_eq!(used_with_b, vec![Some(1), Some(1), Some(2)]);
        // A went back to the writer once B was in use.
        assert_eq!(handed_back, 1);

        // Without B the steps up to 105 see exactly the same.
        let (_, used_without_b, _) = run(false);
        assert_eq!(used_without_b, vec![Some(1), Some(1), Some(1)]);
        assert_eq!(used_with_b[..2], used_without_b[..2]);
    }

    #[test]
    fn timers_and_events_of_the_receipt_key_do_not_see_the_version() {
        let (mut writer, mut reader) = slot();
        writer.publish(version(1, 50, 0, u64::MAX)).unwrap();
        receive_all(&mut reader);
        let events = vec![
            Event::new(InputPort(0), 51, 0, ()),
            Event::new(InputPort(0), 50, 1, ()),
            Event::new(InputPort(0), 50, 0, ()),
            Event::new(InputPort(0), 49, 0, ()),
        ];
        let seen: Vec<(u64, bool, Option<u64>)> = merge_steps(events, vec![51, 50])
            .iter()
            .map(|step| {
                let is_timer = matches!(step, Step::Time(_));
                (*step.key(), is_timer, used(&mut reader, *step.key()))
            })
            .collect();
        assert_eq!(
            seen,
            vec![
                (49, false, None),
                (50, true, None),
                (50, false, None),
                (50, false, None),
                (51, true, Some(1)),
                (51, false, Some(1)),
            ]
        );
    }

    #[test]
    fn a_version_valid_only_later_does_not_block_another_one() {
        // A is older and only valid from 120; B is valid now.
        let (mut writer, mut reader) = slot();
        writer.publish(version(1, 90, 120, 200)).unwrap();
        writer.publish(version(2, 95, 95, 115)).unwrap();
        assert_eq!(receive_all(&mut reader), vec![(1, 90), (2, 95)]);
        assert_eq!(used(&mut reader, 100), Some(2));
        assert_eq!(reader.highest_activated(), Some(2));
        // A is older than a version that has been in use: it goes back and
        // never becomes active, not even after B expires.
        assert_eq!(writer.reclaim(), 1);
        assert_eq!(used(&mut reader, 115), Some(2));
        let expired = AsyncInput::Expired(ExpiredVersion {
            sequence: 2,
            received_at: 95,
            valid_until: 115,
        });
        assert_eq!(reader.read(116), expired);
        assert_eq!(reader.read(120), expired);
        assert_eq!(writer.reclaim(), 1);

        // Only a newer version ends the gap.
        writer.publish(version(3, 121, 0, u64::MAX)).unwrap();
        assert_eq!(receive_all(&mut reader), vec![(3, 121)]);
        assert_eq!(reader.read(121), expired);
        assert_eq!(used(&mut reader, 122), Some(3));
    }

    #[test]
    fn a_newer_version_valid_only_later_leaves_the_older_one_in_use() {
        let (mut writer, mut reader) = slot();
        writer.publish(version(1, 90, 0, 200)).unwrap();
        writer.publish(version(2, 95, 120, 200)).unwrap();
        receive_all(&mut reader);
        assert_eq!(used(&mut reader, 100), Some(1));
        assert_eq!(writer.reclaim(), 0);
        assert_eq!(used(&mut reader, 119), Some(1));
        assert_eq!(used(&mut reader, 120), Some(2));
        assert_eq!(writer.reclaim(), 1);
    }

    #[test]
    fn a_version_that_reaches_the_loop_late_counts_from_the_last_read() {
        let (mut writer, mut reader) = slot();
        // The step at 100 runs before the version stamped 99 reaches the loop.
        assert_eq!(reader.read(100), AsyncInput::Missing);
        writer.publish(version(1, 99, 0, u64::MAX)).unwrap();
        assert_eq!(receive_all(&mut reader), vec![(1, 100)]);
        assert_eq!(reader.late_receipts(), 1);
        // Another step at 100 sees what the first one saw.
        assert_eq!(reader.read(100), AsyncInput::Missing);
        assert!(matches!(
            reader.read(101),
            AsyncInput::Valid(version) if version.received_at == 100
        ));

        // Replaying the archived delivery gives the same picture.
        let (mut writer, mut replay) = slot();
        writer.publish(version(1, 100, 0, u64::MAX)).unwrap();
        receive_all(&mut replay);
        assert_eq!(used(&mut replay, 100), None);
        assert_eq!(used(&mut replay, 101), Some(1));
        assert_eq!(replay.late_receipts(), 0);
    }

    #[test]
    fn a_read_before_an_earlier_one_exposes_nothing() {
        let (mut writer, mut reader) = slot();
        writer.publish(version(1, 0, 0, u64::MAX)).unwrap();
        receive_all(&mut reader);
        assert_eq!(used(&mut reader, 10), Some(1));
        assert_eq!(reader.read(9), AsyncInput::PositionRegressed);
        assert_eq!(used(&mut reader, 10), Some(1));
    }

    #[test]
    fn a_version_is_not_used_before_the_loop_took_it_in() {
        let (mut writer, mut reader) = slot();
        writer.publish(version(1, 0, 0, u64::MAX)).unwrap();
        assert_eq!(reader.read(5), AsyncInput::Missing);
        assert_eq!(receive_all(&mut reader), vec![(1, 5)]);
        assert_eq!(used(&mut reader, 6), Some(1));
    }

    #[test]
    fn stale_and_reordered_deliveries_are_rejected() {
        let (mut writer, mut reader) = slot();
        writer.publish(version(5, 0, 0, 100)).unwrap();
        assert_eq!(
            writer.publish(version(4, 0, 0, 100)),
            Err(PublishRejection::StaleSequence {
                latest: 5,
                offered: 4
            })
        );
        assert_eq!(
            writer.publish(version(5, 0, 0, 100)),
            Err(PublishRejection::StaleSequence {
                latest: 5,
                offered: 5
            })
        );
        assert_eq!(
            writer.publish(version(6, 0, 9, 3)),
            Err(PublishRejection::InvalidWindow)
        );
        assert_eq!(receive_all(&mut reader), vec![(5, 0)]);
        assert_eq!(reader.read(1).valid(), Some(&vec![5.0]));
    }

    #[test]
    fn a_full_ready_queue_refuses_the_new_arrival_and_keeps_the_queued_ones() {
        let (mut writer, mut reader) = AsyncVersionSlot::new(2, 2).unwrap().split();
        writer.publish(version(1, 10, 0, u64::MAX)).unwrap();
        writer.publish(version(2, 20, 0, u64::MAX)).unwrap();
        assert_eq!(
            writer.publish(version(3, 30, 0, u64::MAX)),
            Err(PublishRejection::ReadyQueueFull)
        );
        assert_eq!(writer.refused_full(), 1);
        // Both queued versions are still delivered and usable in turn.
        assert_eq!(receive_all(&mut reader), vec![(1, 10), (2, 20)]);
        assert_eq!(used(&mut reader, 15), Some(1));
        assert_eq!(used(&mut reader, 25), Some(2));
        // Version 1 left the queue, so the refused sequence fits now.
        writer.publish(version(3, 30, 0, u64::MAX)).unwrap();
        assert_eq!(receive_all(&mut reader), vec![(3, 30)]);
        assert_eq!(used(&mut reader, 31), Some(3));
    }

    #[test]
    fn a_full_return_queue_keeps_versions_in_place_and_counts_the_refusal() {
        let (mut writer, mut reader) = AsyncVersionSlot::new(4, 1).unwrap().split();
        for sequence in 1..=3 {
            writer.publish(version(sequence, 0, 0, u64::MAX)).unwrap();
        }
        receive_all(&mut reader);
        // Versions 1 and 2 are both superseded, but only one fits the return queue.
        assert_eq!(used(&mut reader, 1), Some(3));
        assert_eq!(reader.refused_retirements(), 1);
        assert_eq!(used(&mut reader, 2), Some(3));
        assert_eq!(reader.refused_retirements(), 2);

        assert_eq!(writer.reclaim(), 1);
        assert_eq!(used(&mut reader, 3), Some(3));
        assert_eq!(reader.refused_retirements(), 2);
        assert_eq!(writer.reclaim(), 1);
        assert_eq!(writer.reclaim(), 0);
    }

    #[test]
    fn slot_rejects_zero_capacity() {
        for (ready, returned) in [(0, 1), (1, 0)] {
            assert!(matches!(
                AsyncVersionSlot::<u8, u64>::new(ready, returned),
                Err(PrepareError::ZeroCapacity)
            ));
        }
        assert!(matches!(
            BoundedArchiveRing::<u8, u64>::new(0),
            Err(PrepareError::ZeroCapacity)
        ));
    }

    /// A value that counts its destructor runs and panics in the first one
    /// that finds the shared flag armed.
    struct Explosive {
        armed: Arc<AtomicBool>,
        freed: Arc<AtomicU64>,
    }

    impl Drop for Explosive {
        fn drop(&mut self) {
            self.freed.fetch_add(1, Ordering::Relaxed);
            if self.armed.swap(false, Ordering::Relaxed) {
                panic!("the destructor of a version failed");
            }
        }
    }

    type Explosives = (
        AsyncVersionWriter<Explosive, u64>,
        AsyncVersionReader<Explosive, u64>,
    );

    fn explosive_slot() -> (Explosives, Arc<AtomicBool>, Arc<AtomicU64>) {
        (
            AsyncVersionSlot::new(4, 4).unwrap().split(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
        )
    }

    #[test]
    fn a_panicking_destructor_cannot_make_an_older_sequence_acceptable() {
        let ((mut writer, mut reader), armed, freed) = explosive_slot();
        let explosive = |sequence: u64| PreparedVersion {
            sequence,
            received_at: 0,
            valid_from: 0,
            valid_until: u64::MAX,
            value: Explosive {
                armed: Arc::clone(&armed),
                freed: Arc::clone(&freed),
            },
        };
        writer.publish(explosive(1)).unwrap();
        writer.publish(explosive(2)).unwrap();
        receive_all(&mut reader);
        // Version 1 is superseded and waits in the return queue.
        assert_eq!(used(&mut reader, 1), Some(2));

        // Publishing version 3 frees version 1, whose destructor panics.
        armed.store(true, Ordering::Relaxed);
        let third = explosive(3);
        assert!(catch_unwind(AssertUnwindSafe(|| writer.publish(third))).is_err());
        assert_eq!(freed.load(Ordering::Relaxed), 1);

        // Version 3 is published all the same and nothing older gets in.
        assert_eq!(
            writer.publish(explosive(2)).err(),
            Some(PublishRejection::StaleSequence {
                latest: 3,
                offered: 2
            })
        );
        assert_eq!(
            writer.publish(explosive(3)).err(),
            Some(PublishRejection::StaleSequence {
                latest: 3,
                offered: 3
            })
        );
        assert_eq!(receive_all(&mut reader), vec![(3, 1)]);
        assert_eq!(used(&mut reader, 2), Some(3));
    }

    #[test]
    fn teardown_frees_every_version_even_when_a_destructor_panics() {
        let ((mut writer, mut reader), armed, freed) = explosive_slot();
        let explosive = |sequence: u64| PreparedVersion {
            sequence,
            received_at: 0,
            valid_from: 0,
            valid_until: u64::MAX,
            value: Explosive {
                armed: Arc::clone(&armed),
                freed: Arc::clone(&freed),
            },
        };
        for sequence in 1..=3 {
            writer.publish(explosive(sequence)).unwrap();
        }
        // Version 3 is in use, versions 1 and 2 wait in the return queue and
        // version 4 is queued but not taken in yet.
        assert_eq!(receive_all(&mut reader).len(), 3);
        assert_eq!(used(&mut reader, 1), Some(3));
        reader.shared.ready[3].store(Box::into_raw(Box::new(explosive(4))), Ordering::Release);
        assert_eq!(freed.load(Ordering::Relaxed), 0);

        armed.store(true, Ordering::Relaxed);
        let teardown = catch_unwind(AssertUnwindSafe(move || drop((writer, reader))));
        assert!(teardown.is_err());
        assert_eq!(freed.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn versions_cross_threads_and_every_one_is_freed() {
        struct Tracked(Arc<AtomicU64>, u64);
        impl Drop for Tracked {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        const VERSIONS: u64 = 2_000;
        let freed = Arc::new(AtomicU64::new(0));
        let (mut writer, mut reader) = AsyncVersionSlot::<Tracked, u64>::new(2, 2).unwrap().split();
        let producer = {
            let freed = Arc::clone(&freed);
            std::thread::spawn(move || {
                let mut created = 0u64;
                for sequence in 1..=VERSIONS {
                    loop {
                        created += 1;
                        let published = writer.publish(PreparedVersion {
                            sequence,
                            received_at: 0,
                            valid_from: 0,
                            valid_until: u64::MAX,
                            value: Tracked(Arc::clone(&freed), sequence),
                        });
                        match published {
                            Ok(()) => break,
                            Err(PublishRejection::ReadyQueueFull) => std::thread::yield_now(),
                            Err(other) => panic!("unexpected rejection: {other}"),
                        }
                    }
                }
                (writer, created)
            })
        };
        let mut last_seen = 0;
        let mut position = 0;
        while last_seen < VERSIONS {
            position += 1;
            while let Some(delivery) = reader.receive() {
                assert!(delivery.received_at < position);
            }
            if let AsyncInput::Valid(version) = reader.read(position) {
                assert!(version.value.1 >= last_seen, "versions went backwards");
                assert_eq!(version.value.1, version.sequence);
                assert!(version.received_at < position);
                last_seen = version.value.1;
            }
            std::thread::yield_now();
        }
        let (writer, created) = producer.join().unwrap();
        drop(writer);
        drop(reader);
        assert_eq!(freed.load(Ordering::Relaxed), created);
    }

    #[test]
    fn archive_ring_delivers_in_order() {
        let (mut producer, mut consumer) = BoundedArchiveRing::<i64, u64>::new(3).unwrap().split();
        assert_eq!(consumer.pop(), None);
        for position in 0..3 {
            producer.push(position, position as i64 * 10).unwrap();
        }
        for position in 0..3 {
            assert_eq!(
                consumer.pop(),
                Some(ArchiveRecord {
                    position,
                    value: position as i64 * 10,
                    dropped_before: None
                })
            );
        }
        assert_eq!(consumer.pop(), None);
        assert_eq!(consumer.dropped_total(), 0);
    }

    #[test]
    fn archive_ring_slots_stay_exclusive_when_the_counters_wrap() {
        // Capacity 3 does not divide 2^64: `u64::MAX % 3` and `0 % 3` are
        // both 0, so a slot derived from the wrapped counter would be used
        // twice in a row and overwrite a record that is still in flight.
        let ring = BoundedArchiveRing::<u64, u64>::counting_from(3, u64::MAX - 1).unwrap();
        let (mut producer, mut consumer) = ring.split();
        for position in 0..3 {
            producer.push(position, position * 10).unwrap();
        }
        // The three pushes carried the counter across `u64::MAX` to 1.
        assert_eq!(producer.pushed, 1);
        assert_eq!(producer.push(3, 30), Err(30));
        for position in 0..3 {
            assert_eq!(
                consumer.pop().map(|record| (record.position, record.value)),
                Some((position, position * 10))
            );
        }
        assert_eq!(consumer.pop(), None);
        assert_eq!(consumer.popped, 1);

        // Keep going with two records in flight across many laps.
        producer.push(4, 40).unwrap();
        for position in 5..50 {
            producer.push(position, position * 10).unwrap();
            let popped = position - 1;
            let record = consumer.pop().unwrap();
            assert_eq!((record.position, record.value), (popped, popped * 10));
            assert_eq!(
                record.dropped_before.map(|gap| (gap.first, gap.last)),
                (popped == 4).then_some((3, 3))
            );
        }
        assert_eq!(consumer.dropped_total(), 1);
    }

    #[test]
    fn archive_overflow_leaves_an_exact_gap() {
        let (mut producer, mut consumer) = BoundedArchiveRing::<i64, u64>::new(2).unwrap().split();
        producer.push(10, 1).unwrap();
        producer.push(11, 2).unwrap();
        assert_eq!(producer.push(12, 3), Err(3));
        assert_eq!(producer.push(13, 4), Err(4));
        assert_eq!(producer.push(14, 5), Err(5));
        assert_eq!(
            producer.pending_drop(),
            Some(DroppedRange {
                first: 12,
                last: 14,
                count: 3
            })
        );

        assert_eq!(consumer.pop().map(|record| record.position), Some(10));
        producer.push(15, 6).unwrap();
        assert_eq!(producer.pending_drop(), None);
        assert_eq!(
            consumer
                .pop()
                .map(|record| (record.position, record.dropped_before)),
            Some((11, None))
        );
        assert_eq!(
            consumer.pop(),
            Some(ArchiveRecord {
                position: 15,
                value: 6,
                dropped_before: Some(DroppedRange {
                    first: 12,
                    last: 14,
                    count: 3
                }),
            })
        );
        assert_eq!(consumer.dropped_total(), 3);

        producer.push(16, 7).unwrap();
        producer.push(17, 8).unwrap();
        assert_eq!(producer.push(18, 9), Err(9));
        assert_eq!(
            producer.take_pending_drop(),
            Some(DroppedRange {
                first: 18,
                last: 18,
                count: 1
            })
        );
        assert_eq!(producer.take_pending_drop(), None);
    }

    #[test]
    fn archive_ring_accounts_for_every_position_across_threads() {
        const RECORDS: u64 = 50_000;
        let (mut producer, mut consumer) = BoundedArchiveRing::<u64, u64>::new(64).unwrap().split();
        let writer = std::thread::spawn(move || {
            for position in 0..RECORDS {
                let _ = producer.push(position, position * 3);
            }
            producer.take_pending_drop()
        });

        let mut next_expected = 0;
        let mut received = 0u64;
        let mut dropped = 0u64;
        let mut check = |record: ArchiveRecord<u64, u64>| {
            if let Some(gap) = record.dropped_before {
                assert_eq!(gap.first, next_expected);
                assert_eq!(gap.last + 1, record.position);
                assert_eq!(gap.count, gap.last - gap.first + 1);
                dropped += gap.count;
                next_expected = gap.last + 1;
            }
            assert_eq!(record.position, next_expected);
            assert_eq!(record.value, record.position * 3);
            next_expected += 1;
            received += 1;
        };
        while !writer.is_finished() {
            match consumer.pop() {
                Some(record) => check(record),
                None => std::thread::yield_now(),
            }
        }
        let trailing = writer.join().unwrap();
        while let Some(record) = consumer.pop() {
            check(record);
        }
        if let Some(gap) = trailing {
            assert_eq!(gap.first, next_expected);
            assert_eq!(gap.last, RECORDS - 1);
            dropped += gap.count;
            next_expected = gap.last + 1;
        }
        assert_eq!(next_expected, RECORDS);
        assert_eq!(received + dropped, RECORDS);
        assert_eq!(consumer.dropped_total(), dropped);
    }
}
