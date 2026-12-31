//! The acyclic stream graph: validation, input planning and embedding checks
//! (spec §3.1, §3.2, §4.1, §4.6).
//!
//! The graph is checked from the requested outputs towards the inputs. Every
//! problem is reported with the path of nodes that leads to it, before any
//! work is assigned.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::embedded::RouteTable;
use crate::identity::LogicalStreamId;
use crate::interval::{Bound, Interval, StreamKey};

/// What role a node plays in the graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NodeKind {
    /// Produces records from outside the graph. It has no inputs.
    Source,
    /// A stateless function of its inputs.
    Transform,
    /// A function with accumulated state (spec §3.3).
    Stateful,
    /// A function linked into the embedding program.
    Embedded,
    /// A slower branch that delivers whole prepared versions (spec §4.6).
    AsyncExternal,
}

/// Remote I/O a node performs while it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RemoteIo {
    /// The node only uses what the caller hands it.
    None,
    /// The node calls a remote Ray actor or task.
    Ray,
    /// The node reads or writes a Delta table.
    Delta,
    /// The node reads or writes an object store such as S3.
    ObjectStore,
}

/// What a node declares it can do (spec §3.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Capabilities {
    /// The node can compute finished history.
    pub supports_history: bool,
    /// The node can process live events one at a time.
    pub supports_live: bool,
    /// The node can process ordered batches.
    pub supports_batches: bool,
    /// The node can run inside an embedding Rust program.
    pub supports_embedded: bool,
    /// The node needs its whole requested interval at once and is never split.
    pub requires_full_range: bool,
    /// The node is implemented in Python.
    pub is_python: bool,
    /// Remote I/O the node performs while it runs.
    pub remote_io: RemoteIo,
}

/// The type of one schema field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DataType {
    /// A boolean.
    Bool,
    /// A signed 64-bit integer.
    Int64,
    /// An unsigned 64-bit integer.
    UInt64,
    /// A binary64 float.
    Float64,
    /// UTF-8 text.
    Utf8,
    /// Opaque bytes.
    Binary,
}

/// One field of a schema.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FieldSpec {
    /// The field name.
    pub name: String,
    /// The field type.
    pub data_type: DataType,
    /// The unit of measure, when the field has one.
    pub unit: Option<String>,
    /// Whether a missing value is allowed.
    pub nullable: bool,
}

/// The ordered fields a stream delivers or an input expects.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct SchemaDescriptor {
    /// The fields, in order.
    pub fields: Vec<FieldSpec>,
}

impl SchemaDescriptor {
    /// Checks that a stream with this schema satisfies an input expecting
    /// `expected`: same fields in the same order with the same types and
    /// units. A field that cannot be missing may feed one that may be.
    pub fn check_delivers(&self, expected: &Self) -> Result<(), SchemaMismatch> {
        if self.fields.len() != expected.fields.len() {
            return Err(SchemaMismatch::FieldCount {
                delivered: self.fields.len(),
                expected: expected.fields.len(),
            });
        }
        for (index, (delivered, expected)) in self.fields.iter().zip(&expected.fields).enumerate() {
            let same_shape = delivered.name == expected.name
                && delivered.data_type == expected.data_type
                && delivered.unit == expected.unit;
            if !same_shape || (delivered.nullable && !expected.nullable) {
                return Err(SchemaMismatch::Field {
                    index,
                    name: expected.name.clone(),
                });
            }
        }
        Ok(())
    }
}

/// How a delivered schema differs from the expected one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SchemaMismatch {
    /// The number of fields differs.
    FieldCount {
        /// How many fields the upstream delivers.
        delivered: usize,
        /// How many fields the input expects.
        expected: usize,
    },
    /// A field differs in name, type, unit or nullability.
    Field {
        /// The position of the field.
        index: usize,
        /// The expected field name.
        name: String,
    },
}

/// How much input before an output part a function needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lookback {
    /// Only the keys of the output part itself.
    None,
    /// Every key up to this many key steps before the output part.
    KeyDistance(u64),
    /// This many records before the output part, however sparse the keys are.
    PrecedingRecords(u64),
}

/// How an input reaches its consumer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InputDelivery {
    /// The consumer runs in the same step as its input.
    Synchronous,
    /// The input is a whole version prepared outside the step (spec §4.6).
    AsyncVersioned,
}

/// One input of a node: which stream fills which role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputBinding {
    /// The role the input plays for the node.
    pub role: String,
    /// The stream that delivers the input.
    pub upstream: LogicalStreamId,
    /// The schema the node expects on this input.
    pub expected_schema: SchemaDescriptor,
    /// How much input before an output part the node needs.
    pub lookback: Lookback,
    /// How the input reaches the node.
    pub delivery: InputDelivery,
}

/// The description of one node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeSpec {
    /// The logical stream the node computes.
    pub id: LogicalStreamId,
    /// A readable name for error paths.
    pub name: String,
    /// The role of the node.
    pub kind: NodeKind,
    /// What the node can do.
    pub capabilities: Capabilities,
    /// The inputs of the node.
    pub inputs: Vec<InputBinding>,
    /// The schema the node delivers.
    pub output_schema: SchemaDescriptor,
}

impl NodeSpec {
    /// Whether the output of the node may be split into several parts.
    pub fn allows_split(&self) -> bool {
        !self.capabilities.requires_full_range
    }
}

/// One node on an error path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathStep {
    /// The stream identifier of the node.
    pub id: LogicalStreamId,
    /// The readable name of the node, or `?` when the node is not registered.
    pub name: String,
}

/// Why a synchronous dependency cannot run inside an embedding program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbeddedBlocker {
    /// The node is implemented in Python.
    Python,
    /// The node performs remote I/O while it runs.
    RemoteIo(RemoteIo),
    /// The node needs its whole interval at once.
    FullRangeOnly,
    /// The node only computes finished history.
    HistoryOnly,
    /// The node does not declare embedded execution.
    NotEmbeddable,
    /// The node delivers prepared versions but is bound as a synchronous input.
    AsyncBoundSynchronously,
}

/// A problem found while preparing a graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraphError {
    /// The same stream was registered with a different description.
    ConflictingDefinition(LogicalStreamId),
    /// A source declares inputs, or a node binds one role twice.
    InvalidNode {
        /// The offending node.
        id: LogicalStreamId,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// A requested or referenced stream is not registered. The path ends at it.
    UnknownNode {
        /// The nodes from the requested output to the missing one.
        path: Vec<PathStep>,
    },
    /// The dependencies form a cycle. The path starts and ends at the same node.
    Cycle {
        /// The nodes of the cycle in dependency order.
        path: Vec<PathStep>,
    },
    /// An upstream does not deliver the schema an input expects.
    IncompatibleSchema {
        /// The nodes from the requested output to the upstream.
        path: Vec<PathStep>,
        /// The role of the mismatching input.
        role: String,
        /// The difference.
        mismatch: SchemaMismatch,
    },
    /// A synchronous dependency of a low-latency output cannot be embedded.
    NotEmbeddable {
        /// The nodes from the requested output to the blocking dependency.
        path: Vec<PathStep>,
        /// Why the dependency blocks embedding.
        blocker: EmbeddedBlocker,
    },
    /// An input asks for a lookback by key distance, and the key type of the
    /// output part has no fixed step between keys.
    KeyDistanceUnsupported {
        /// The node whose input was planned.
        path: Vec<PathStep>,
        /// The role of the input.
        role: String,
    },
}

impl fmt::Display for GraphError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn route(path: &[PathStep]) -> String {
            path.iter()
                .map(|step| step.name.as_str())
                .collect::<Vec<_>>()
                .join(" -> ")
        }
        match self {
            Self::ConflictingDefinition(id) => {
                write!(
                    f,
                    "stream {id} is already registered with another description"
                )
            }
            Self::InvalidNode { id, reason } => write!(f, "node {id} is invalid: {reason}"),
            Self::UnknownNode { path } => write!(f, "unknown stream at the end of {}", route(path)),
            Self::Cycle { path } => write!(f, "dependency cycle: {}", route(path)),
            Self::IncompatibleSchema {
                path,
                role,
                mismatch,
            } => {
                write!(
                    f,
                    "input `{role}` at the end of {} is incompatible: {mismatch:?}",
                    route(path)
                )
            }
            Self::NotEmbeddable { path, blocker } => {
                write!(f, "cannot embed {}: {blocker:?}", route(path))
            }
            Self::KeyDistanceUnsupported { path, role } => write!(
                f,
                "input `{role}` of {} looks back by key distance, which its keys do not have",
                route(path)
            ),
        }
    }
}

impl std::error::Error for GraphError {}

/// The input a node needs for one output part.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputRequest<K> {
    /// The role of the input.
    pub role: String,
    /// The stream that delivers it.
    pub upstream: LogicalStreamId,
    /// The keys to read, key-distance lookback included. Without such a
    /// lookback these are the exact bounds of the output part.
    pub range: Interval<K>,
    /// Records to read before `range`, whatever their keys are.
    pub preceding_records: u64,
}

impl<K: StreamKey> InputRequest<K> {
    /// The keys to read once the keys present in the input are known.
    ///
    /// `sorted_keys` lists the input keys in ascending order, one entry per
    /// record. The range is widened to the key of the earliest preceding
    /// record needed; the whole equal-key group of that key is then read.
    pub fn resolve_with_keys(&self, sorted_keys: &[K]) -> Interval<K> {
        let first_in_range = sorted_keys.partition_point(|key| match self.range.lower() {
            Bound::Included(start) => key < start,
            Bound::Excluded(start) => key <= start,
        });
        let lookback = usize::try_from(self.preceding_records).unwrap_or(usize::MAX);
        match sorted_keys.get(first_in_range.saturating_sub(lookback)) {
            Some(earliest) => self.range.extended_down_to(earliest.clone()),
            None => self.range.clone(),
        }
    }
}

/// The nodes an embedding program runs and how events reach them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmbeddedSchedule {
    /// The nodes to link into the program, dependencies first. A node's
    /// position is its slot in the [`RouteTable`].
    pub nodes: Vec<LogicalStreamId>,
    /// Which slots an event on each program-provided input affects, and which
    /// slots receive logical moments.
    pub routes: RouteTable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Visit {
    InProgress,
    Done,
}

/// Whether the walk continues into the inputs of a node.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Descend {
    Yes,
    No,
}

/// A set of node descriptions, deduplicated by logical stream.
#[derive(Clone, Debug, Default)]
pub struct Graph {
    nodes: BTreeMap<LogicalStreamId, NodeSpec>,
}

impl Graph {
    /// An empty graph.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a node. Registering the same description again has no
    /// effect and returns `false`; a different description for the same
    /// stream is an error.
    pub fn add_node(&mut self, node: NodeSpec) -> Result<bool, GraphError> {
        if node.kind == NodeKind::Source && !node.inputs.is_empty() {
            return Err(GraphError::InvalidNode {
                id: node.id,
                reason: "a source has no inputs",
            });
        }
        let roles: BTreeSet<&str> = node
            .inputs
            .iter()
            .map(|input| input.role.as_str())
            .collect();
        if roles.len() != node.inputs.len() {
            return Err(GraphError::InvalidNode {
                id: node.id,
                reason: "an input role is bound twice",
            });
        }
        match self.nodes.get(&node.id) {
            Some(existing) if *existing == node => Ok(false),
            Some(_) => Err(GraphError::ConflictingDefinition(node.id)),
            None => {
                self.nodes.insert(node.id, node);
                Ok(true)
            }
        }
    }

    /// The description of a stream, when registered.
    pub fn node(&self, id: &LogicalStreamId) -> Option<&NodeSpec> {
        self.nodes.get(id)
    }

    /// How many distinct streams are registered.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether no stream is registered.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Checks everything the requested outputs depend on for missing nodes,
    /// cycles and incompatible schemas. Returns the nodes in dependency
    /// order, each exactly once.
    pub fn validate(
        &self,
        outputs: &[LogicalStreamId],
    ) -> Result<Vec<LogicalStreamId>, GraphError> {
        self.walk(outputs, |_| true, |_, _| Ok(Descend::Yes))
    }

    /// The input each binding of `node` needs for one output part (spec §4.1).
    ///
    /// Splitting the output and preparing the input are separate: two
    /// adjacent output parts usually need overlapping input.
    ///
    /// The part is a validated interval with any bounds and any key type,
    /// exactly as a coordinator assigns it; a reversed range cannot become
    /// one. The bounds are kept as they are. Only a lookback by key distance
    /// moves the start, and only that needs keys with a fixed step.
    pub fn plan_inputs<K: StreamKey>(
        &self,
        node: &LogicalStreamId,
        output_part: &Interval<K>,
    ) -> Result<Vec<InputRequest<K>>, GraphError> {
        let spec = self
            .nodes
            .get(node)
            .ok_or_else(|| GraphError::UnknownNode {
                path: vec![self.path_step(node)],
            })?;
        spec.inputs
            .iter()
            .map(|input| {
                let (range, preceding_records) =
                    match input.lookback {
                        Lookback::None => (output_part.clone(), 0),
                        Lookback::KeyDistance(distance) => {
                            // No key exists below the first key of the domain, so
                            // reading from there is the exact lookback.
                            let start = output_part.lower().key().key_before(distance).ok_or_else(
                                || GraphError::KeyDistanceUnsupported {
                                    path: vec![self.path_step(node)],
                                    role: input.role.clone(),
                                },
                            )?;
                            (output_part.extended_down_to(start), 0)
                        }
                        Lookback::PrecedingRecords(records) => (output_part.clone(), records),
                    };
                Ok(InputRequest {
                    role: input.role.clone(),
                    upstream: input.upstream,
                    range,
                    preceding_records,
                })
            })
            .collect()
    }

    /// Prepares the low-latency `outputs` for an embedding program that
    /// provides `provided_inputs` itself (spec §4.6).
    ///
    /// Every synchronous dependency between the outputs and the provided
    /// inputs must be local Rust that can run event by event. A dependency
    /// that needs Python, remote I/O, a whole interval or history-only
    /// execution is reported with the path that leads to it. Inputs bound as
    /// [`InputDelivery::AsyncVersioned`] are delivered between steps and are
    /// not traced.
    ///
    /// Events on provided input `i` use [`crate::operator::InputPort`]`(i)`.
    pub fn embedded_schedule(
        &self,
        outputs: &[LogicalStreamId],
        provided_inputs: &[LogicalStreamId],
    ) -> Result<EmbeddedSchedule, GraphError> {
        let provided: BTreeSet<&LogicalStreamId> = provided_inputs.iter().collect();
        let synchronous = |input: &InputBinding| input.delivery == InputDelivery::Synchronous;
        let order = self.walk(outputs, synchronous, |node, path| {
            if provided.contains(&node.id) {
                return Ok(Descend::No);
            }
            match embedded_blocker(node) {
                Some(blocker) => Err(GraphError::NotEmbeddable {
                    path: path.to_vec(),
                    blocker,
                }),
                None => Ok(Descend::Yes),
            }
        })?;
        let nodes: Vec<LogicalStreamId> = order
            .into_iter()
            .filter(|id| !provided.contains(id))
            .collect();

        let event_routes = provided_inputs
            .iter()
            .map(|input| {
                let mut affected: BTreeSet<&LogicalStreamId> = BTreeSet::from([input]);
                let mut slots = Vec::new();
                for (slot, id) in nodes.iter().enumerate() {
                    let depends = self.nodes.get(id).is_some_and(|node| {
                        node.inputs.iter().any(|binding| {
                            synchronous(binding) && affected.contains(&binding.upstream)
                        })
                    });
                    if depends {
                        affected.insert(id);
                        slots.push(slot);
                    }
                }
                slots
            })
            .collect();
        let routes =
            RouteTable::from_ordered(event_routes, (0..nodes.len()).collect(), nodes.len());
        Ok(EmbeddedSchedule { nodes, routes })
    }

    fn path_step(&self, id: &LogicalStreamId) -> PathStep {
        let name = self
            .nodes
            .get(id)
            .map_or_else(|| "?".to_owned(), |node| node.name.clone());
        PathStep { id: *id, name }
    }

    /// Depth-first walk from `outputs` along the bindings `follow` accepts.
    ///
    /// `enter` sees each node once, with the path from the requested output
    /// to it, and decides whether its inputs are walked. The walk is
    /// iterative, so a deep graph cannot exhaust the call stack.
    fn walk<F, E>(
        &self,
        outputs: &[LogicalStreamId],
        follow: F,
        mut enter: E,
    ) -> Result<Vec<LogicalStreamId>, GraphError>
    where
        F: Fn(&InputBinding) -> bool,
        E: FnMut(&NodeSpec, &[PathStep]) -> Result<Descend, GraphError>,
    {
        let mut visits: BTreeMap<LogicalStreamId, Visit> = BTreeMap::new();
        let mut order = Vec::new();
        let mut path: Vec<PathStep> = Vec::new();
        // Each frame is a node on the current path and its next input to look at.
        let mut stack: Vec<(&NodeSpec, usize)> = Vec::new();

        for output in outputs {
            if visits.contains_key(output) {
                continue;
            }
            self.enter_node(output, None, &mut visits, &mut path, &mut stack, &mut enter)?;
            while let Some(frame) = stack.last_mut() {
                let (node, next_input) = *frame;
                frame.1 = next_input.saturating_add(1);
                let Some(binding) = node.inputs.get(next_input) else {
                    visits.insert(node.id, Visit::Done);
                    order.push(node.id);
                    stack.pop();
                    path.pop();
                    continue;
                };
                if !follow(binding) {
                    continue;
                }
                match visits.get(&binding.upstream) {
                    Some(Visit::InProgress) => {
                        let start = path
                            .iter()
                            .position(|step| step.id == binding.upstream)
                            .unwrap_or(0);
                        let mut cycle: Vec<PathStep> = path.iter().skip(start).cloned().collect();
                        cycle.push(self.path_step(&binding.upstream));
                        return Err(GraphError::Cycle { path: cycle });
                    }
                    Some(Visit::Done) => self.check_schema(binding, &path)?,
                    None => self.enter_node(
                        &binding.upstream,
                        Some(binding),
                        &mut visits,
                        &mut path,
                        &mut stack,
                        &mut enter,
                    )?,
                }
            }
        }
        Ok(order)
    }

    fn enter_node<'g, E>(
        &'g self,
        id: &LogicalStreamId,
        via: Option<&InputBinding>,
        visits: &mut BTreeMap<LogicalStreamId, Visit>,
        path: &mut Vec<PathStep>,
        stack: &mut Vec<(&'g NodeSpec, usize)>,
        enter: &mut E,
    ) -> Result<(), GraphError>
    where
        E: FnMut(&NodeSpec, &[PathStep]) -> Result<Descend, GraphError>,
    {
        if let Some(binding) = via {
            self.check_schema(binding, path)?;
        }
        path.push(self.path_step(id));
        let Some(node) = self.nodes.get(id) else {
            return Err(GraphError::UnknownNode { path: path.clone() });
        };
        visits.insert(*id, Visit::InProgress);
        let first_input = match enter(node, path)? {
            Descend::Yes => 0,
            Descend::No => node.inputs.len(),
        };
        stack.push((node, first_input));
        Ok(())
    }

    /// Checks one binding against its upstream; `path` ends at the consumer.
    fn check_schema(&self, binding: &InputBinding, path: &[PathStep]) -> Result<(), GraphError> {
        let with_upstream = || {
            let mut full = path.to_vec();
            full.push(self.path_step(&binding.upstream));
            full
        };
        let Some(upstream) = self.nodes.get(&binding.upstream) else {
            return Err(GraphError::UnknownNode {
                path: with_upstream(),
            });
        };
        upstream
            .output_schema
            .check_delivers(&binding.expected_schema)
            .map_err(|mismatch| GraphError::IncompatibleSchema {
                path: with_upstream(),
                role: binding.role.clone(),
                mismatch,
            })
    }
}

fn embedded_blocker(node: &NodeSpec) -> Option<EmbeddedBlocker> {
    let capabilities = &node.capabilities;
    if capabilities.is_python {
        Some(EmbeddedBlocker::Python)
    } else if capabilities.remote_io != RemoteIo::None {
        Some(EmbeddedBlocker::RemoteIo(capabilities.remote_io))
    } else if capabilities.requires_full_range {
        Some(EmbeddedBlocker::FullRangeOnly)
    } else if !capabilities.supports_live {
        Some(EmbeddedBlocker::HistoryOnly)
    } else if node.kind == NodeKind::AsyncExternal {
        Some(EmbeddedBlocker::AsyncBoundSynchronously)
    } else if !capabilities.supports_embedded {
        Some(EmbeddedBlocker::NotEmbeddable)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Digest;
    use crate::operator::InputPort;
    use crate::rolling_sum::RollingSum3;

    fn id(tag: u8) -> LogicalStreamId {
        LogicalStreamId(Digest::from_bytes([tag; 32]))
    }

    fn field(name: &str, nullable: bool) -> FieldSpec {
        FieldSpec {
            name: name.to_owned(),
            data_type: DataType::Int64,
            unit: None,
            nullable,
        }
    }

    fn schema(name: &str) -> SchemaDescriptor {
        SchemaDescriptor {
            fields: vec![field(name, false)],
        }
    }

    fn local() -> Capabilities {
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

    fn source(tag: u8) -> NodeSpec {
        NodeSpec {
            id: id(tag),
            name: format!("source{tag}"),
            kind: NodeKind::Source,
            capabilities: Capabilities {
                remote_io: RemoteIo::Delta,
                ..local()
            },
            inputs: vec![],
            output_schema: schema("value"),
        }
    }

    fn bind(upstream: u8) -> InputBinding {
        InputBinding {
            role: format!("in{upstream}"),
            upstream: id(upstream),
            expected_schema: schema("value"),
            lookback: Lookback::None,
            delivery: InputDelivery::Synchronous,
        }
    }

    fn node(tag: u8, upstreams: &[u8]) -> NodeSpec {
        NodeSpec {
            id: id(tag),
            name: format!("node{tag}"),
            kind: NodeKind::Transform,
            capabilities: local(),
            inputs: upstreams.iter().map(|upstream| bind(*upstream)).collect(),
            output_schema: schema("value"),
        }
    }

    fn graph(nodes: Vec<NodeSpec>) -> Graph {
        let mut graph = Graph::new();
        for node in nodes {
            graph.add_node(node).unwrap();
        }
        graph
    }

    fn closed<K: StreamKey + fmt::Debug>(start: K, end: K) -> Interval<K> {
        Interval::closed(start, end).unwrap()
    }

    fn names(path: &[PathStep]) -> Vec<&str> {
        path.iter().map(|step| step.name.as_str()).collect()
    }

    #[test]
    fn identical_nodes_are_deduplicated_and_conflicts_rejected() {
        let mut graph = Graph::new();
        assert_eq!(graph.add_node(source(1)), Ok(true));
        assert_eq!(graph.add_node(source(1)), Ok(false));
        assert_eq!(graph.len(), 1);
        let mut conflicting = source(1);
        conflicting.output_schema = schema("other");
        assert_eq!(
            graph.add_node(conflicting),
            Err(GraphError::ConflictingDefinition(id(1)))
        );
    }

    #[test]
    fn malformed_nodes_are_rejected() {
        let mut with_input = source(1);
        with_input.inputs.push(bind(2));
        assert!(matches!(
            Graph::new().add_node(with_input),
            Err(GraphError::InvalidNode { .. })
        ));
        assert!(matches!(
            Graph::new().add_node(node(3, &[1, 1])),
            Err(GraphError::InvalidNode { .. })
        ));
    }

    #[test]
    fn validation_orders_dependencies_first_and_visits_shared_nodes_once() {
        let graph = graph(vec![
            source(1),
            node(2, &[1]),
            node(3, &[1]),
            node(4, &[2, 3]),
        ]);
        assert_eq!(
            graph.validate(&[id(4), id(3)]).unwrap(),
            vec![id(1), id(2), id(3), id(4)]
        );
        assert_eq!(graph.validate(&[id(2)]).unwrap(), vec![id(1), id(2)]);
    }

    #[test]
    fn cycle_is_reported_with_its_exact_path() {
        let graph = graph(vec![
            node(1, &[2]),
            node(2, &[3]),
            node(3, &[4]),
            node(4, &[2]),
        ]);
        match graph.validate(&[id(1)]) {
            Err(GraphError::Cycle { path }) => {
                assert_eq!(names(&path), ["node2", "node3", "node4", "node2"]);
            }
            other => panic!("expected a cycle, got {other:?}"),
        }
        let self_loop = self::graph(vec![node(5, &[5])]);
        assert!(matches!(
            self_loop.validate(&[id(5)]),
            Err(GraphError::Cycle { path }) if names(&path) == ["node5", "node5"]
        ));
    }

    #[test]
    fn missing_dependency_is_reported_with_the_path_to_it() {
        let graph = graph(vec![node(1, &[2]), node(2, &[9])]);
        match graph.validate(&[id(1)]) {
            Err(GraphError::UnknownNode { path }) => {
                assert_eq!(names(&path), ["node1", "node2", "?"])
            }
            other => panic!("expected an unknown node, got {other:?}"),
        }
        assert!(
            matches!(graph.validate(&[id(7)]), Err(GraphError::UnknownNode { path }) if path.len() == 1)
        );
    }

    #[test]
    fn incompatible_schema_is_reported_on_every_consumer() {
        let mut consumer = node(2, &[1]);
        consumer.inputs[0].expected_schema = schema("level");
        let graph = graph(vec![source(1), node(3, &[1]), consumer, node(4, &[3, 2])]);
        match graph.validate(&[id(4)]) {
            Err(GraphError::IncompatibleSchema {
                path,
                role,
                mismatch,
            }) => {
                assert_eq!(names(&path), ["node4", "node2", "source1"]);
                assert_eq!(role, "in1");
                assert_eq!(
                    mismatch,
                    SchemaMismatch::Field {
                        index: 0,
                        name: "level".into()
                    }
                );
            }
            other => panic!("expected a schema error, got {other:?}"),
        }
    }

    #[test]
    fn schema_compatibility_rules() {
        let delivered = SchemaDescriptor {
            fields: vec![field("a", false), field("b", true)],
        };
        assert_eq!(delivered.check_delivers(&delivered), Ok(()));
        let widened = SchemaDescriptor {
            fields: vec![field("a", true), field("b", true)],
        };
        assert_eq!(delivered.check_delivers(&widened), Ok(()));
        let narrowed = SchemaDescriptor {
            fields: vec![field("a", false), field("b", false)],
        };
        assert!(delivered.check_delivers(&narrowed).is_err());
        let reordered = SchemaDescriptor {
            fields: vec![field("b", true), field("a", false)],
        };
        assert!(delivered.check_delivers(&reordered).is_err());
        let mut other_unit = delivered.clone();
        other_unit.fields[0].unit = Some("ms".into());
        assert!(delivered.check_delivers(&other_unit).is_err());
        assert_eq!(
            delivered.check_delivers(&schema("a")),
            Err(SchemaMismatch::FieldCount {
                delivered: 2,
                expected: 1
            })
        );
    }

    #[test]
    fn rolling_sum_parts_need_overlapping_inputs() {
        let operator = RollingSum3::new("test", id(1)).unwrap();
        let sum = operator.node_spec();
        let graph = graph(vec![source(1), sum.clone()]);
        graph.validate(&[sum.id]).unwrap();

        let keys = [1i64, 2, 3, 4];
        let resolve = |part: Interval<i64>| {
            let requests = graph.plan_inputs(&sum.id, &part).unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].upstream, id(1));
            assert_eq!(requests[0].range, part);
            assert_eq!(requests[0].preceding_records, 2);
            requests[0].resolve_with_keys(&keys)
        };
        assert_eq!(resolve(closed(3, 3)), closed(1, 3));
        assert_eq!(resolve(closed(4, 4)), closed(2, 4));
        assert_eq!(resolve(closed(3, 4)), closed(1, 4));
    }

    #[test]
    fn record_lookback_follows_sparse_and_repeated_keys() {
        let request = InputRequest {
            role: "measurements".to_owned(),
            upstream: id(1),
            range: closed(40i64, 40),
            preceding_records: 2,
        };
        assert_eq!(request.resolve_with_keys(&[10, 20, 30, 40]), closed(20, 40));
        assert_eq!(request.resolve_with_keys(&[10, 30, 30, 40]), closed(30, 40));
        assert_eq!(request.resolve_with_keys(&[30, 40]), closed(30, 40));
        assert_eq!(request.resolve_with_keys(&[40, 50]), closed(40, 40));
        assert_eq!(request.resolve_with_keys(&[]), closed(40, 40));
        assert_eq!(request.resolve_with_keys(&[10, 20, 50]), closed(10, 40));
    }

    #[test]
    fn key_distance_lookback_stops_at_the_domain_minimum() {
        let mut windowed = node(2, &[1]);
        windowed.inputs[0].lookback = Lookback::KeyDistance(2);
        let graph = graph(vec![source(1), windowed]);
        let plan = |start: u64, end: u64| {
            graph.plan_inputs(&id(2), &closed(start, end)).unwrap()[0]
                .range
                .clone()
        };
        assert_eq!(plan(3, 3), closed(1, 3));
        assert_eq!(plan(4, 4), closed(2, 4));
        assert_eq!(plan(1, 5), closed(0, 5));
        assert_eq!(plan(0, 0), closed(0, 0));
        assert!(matches!(
            graph.plan_inputs(&id(9), &closed(0u64, 0)),
            Err(GraphError::UnknownNode { .. })
        ));
    }

    #[test]
    fn a_part_with_an_open_bound_and_text_keys_keeps_its_exact_bounds() {
        // The coordinator assigns `(b, c]` for keys without provable
        // neighbours. Planning keeps the open start: key `b` belongs to the
        // part before.
        let text = |value: &str| value.to_owned();
        let part = Interval::open_closed(text("b"), text("c")).unwrap();
        let mut exact = node(2, &[1]);
        exact.inputs[0].lookback = Lookback::None;
        let mut by_records = node(3, &[1]);
        by_records.inputs[0].lookback = Lookback::PrecedingRecords(2);
        let mut by_distance = node(4, &[1]);
        by_distance.inputs[0].lookback = Lookback::KeyDistance(1);
        let graph = graph(vec![source(1), exact, by_records, by_distance]);

        let request = &graph.plan_inputs(&id(2), &part).unwrap()[0];
        assert_eq!((&request.range, request.preceding_records), (&part, 0));
        assert_eq!(request.resolve_with_keys(&[text("a"), text("b")]), part);

        let request = &graph.plan_inputs(&id(3), &part).unwrap()[0];
        assert_eq!((&request.range, request.preceding_records), (&part, 2));
        // `ab` and `b` precede the first key of the part, `c`. The read
        // starts at `ab`, which is then included.
        let keys = [text("a"), text("ab"), text("b"), text("c"), text("d")];
        assert_eq!(
            request.resolve_with_keys(&keys),
            Interval::closed(text("ab"), text("c")).unwrap()
        );
        // When the earliest record needed is at `b` itself, `b` is included.
        assert_eq!(
            request.resolve_with_keys(&[text("b"), text("c")]),
            Interval::closed(text("b"), text("c")).unwrap()
        );
        // A key inside the part is not a preceding record.
        assert_eq!(
            request.resolve_with_keys(&[text("b"), text("bz"), text("c")]),
            Interval::closed(text("b"), text("c")).unwrap()
        );
        assert_eq!(request.resolve_with_keys(&[text("bz"), text("c")]), part);

        // Text keys have no fixed step, so a key distance cannot be planned.
        match graph.plan_inputs(&id(4), &part) {
            Err(GraphError::KeyDistanceUnsupported { path, role }) => {
                assert_eq!((names(&path), role.as_str()), (vec!["node4"], "in1"));
            }
            other => panic!("expected an unsupported key distance, got {other:?}"),
        }
    }

    #[test]
    fn a_reversed_range_never_reaches_input_planning() {
        use crate::interval::{ClosedRange, IntervalError};

        // Planning takes a validated interval. A reversed pair of bounds is
        // refused where the interval is built, for integers and text alike.
        assert_eq!(
            ClosedRange::new(5i64, 3).to_interval(),
            Err(IntervalError::ReversedRange { from: 5, to: 3 })
        );
        assert!(matches!(
            Interval::open_closed("c".to_owned(), "b".to_owned()),
            Err(IntervalError::ReversedRange { .. })
        ));
        // A single-key part is valid and plans normally.
        let mut windowed = node(2, &[1]);
        windowed.inputs[0].lookback = Lookback::KeyDistance(2);
        let graph = graph(vec![source(1), windowed]);
        let part = ClosedRange::new(5i64, 5).to_interval().unwrap();
        assert_eq!(
            graph.plan_inputs(&id(2), &part).unwrap()[0].range,
            closed(3, 5)
        );
    }

    #[test]
    fn embedded_schedule_routes_each_input_to_its_dependents_only() {
        // 1 -> 3 -> 5 <- 4 <- 2, and 6 depends on 2 only.
        let graph = graph(vec![
            source(1),
            source(2),
            node(3, &[1]),
            node(4, &[2]),
            node(5, &[3, 4]),
            node(6, &[2]),
        ]);
        let schedule = graph
            .embedded_schedule(&[id(5), id(6)], &[id(1), id(2)])
            .unwrap();
        assert_eq!(schedule.nodes, vec![id(3), id(4), id(5), id(6)]);
        assert_eq!(schedule.routes.node_count(), 4);
        assert_eq!(
            schedule.routes.event_route(InputPort(0)),
            Some(&[0usize, 2][..])
        );
        assert_eq!(
            schedule.routes.event_route(InputPort(1)),
            Some(&[1usize, 2, 3][..])
        );
        assert_eq!(schedule.routes.event_route(InputPort(2)), None);
        assert_eq!(schedule.routes.timer_route(), &[0, 1, 2, 3]);
    }

    #[test]
    fn embedding_rejects_blocking_synchronous_dependencies_with_the_path() {
        let blocked = |mutate: fn(&mut NodeSpec)| {
            let mut middle = node(2, &[1]);
            mutate(&mut middle);
            let graph = graph(vec![source(1), middle, node(3, &[2])]);
            match graph.embedded_schedule(&[id(3)], &[id(1)]) {
                Err(GraphError::NotEmbeddable { path, blocker }) => {
                    assert_eq!(names(&path), ["node3", "node2"]);
                    blocker
                }
                other => panic!("expected an embedding error, got {other:?}"),
            }
        };
        assert_eq!(
            blocked(|node| node.capabilities.is_python = true),
            EmbeddedBlocker::Python
        );
        for remote in [RemoteIo::Ray, RemoteIo::Delta, RemoteIo::ObjectStore] {
            let mut middle = node(2, &[1]);
            middle.capabilities.remote_io = remote;
            let graph = graph(vec![source(1), middle, node(3, &[2])]);
            assert!(matches!(
                graph.embedded_schedule(&[id(3)], &[id(1)]),
                Err(GraphError::NotEmbeddable { blocker: EmbeddedBlocker::RemoteIo(io), .. }) if io == remote
            ));
        }
        assert_eq!(
            blocked(|node| node.capabilities.requires_full_range = true),
            EmbeddedBlocker::FullRangeOnly
        );
        assert_eq!(
            blocked(|node| node.capabilities.supports_live = false),
            EmbeddedBlocker::HistoryOnly
        );
        assert_eq!(
            blocked(|node| node.capabilities.supports_embedded = false),
            EmbeddedBlocker::NotEmbeddable
        );
        assert_eq!(
            blocked(|node| node.kind = NodeKind::AsyncExternal),
            EmbeddedBlocker::AsyncBoundSynchronously
        );
    }

    #[test]
    fn embedding_rejects_a_storage_source_the_program_does_not_provide() {
        let graph = graph(vec![source(1), source(2), node(3, &[1, 2])]);
        match graph.embedded_schedule(&[id(3)], &[id(1)]) {
            Err(GraphError::NotEmbeddable { path, blocker }) => {
                assert_eq!(names(&path), ["node3", "source2"]);
                assert_eq!(blocker, EmbeddedBlocker::RemoteIo(RemoteIo::Delta));
            }
            other => panic!("expected an embedding error, got {other:?}"),
        }
    }

    #[test]
    fn asynchronous_inputs_are_not_traced_for_embedding() {
        let mut model = node(4, &[2]);
        model.kind = NodeKind::AsyncExternal;
        model.capabilities.is_python = true;
        let mut consumer = node(3, &[1, 4]);
        consumer.inputs[1].delivery = InputDelivery::AsyncVersioned;
        let graph = graph(vec![source(1), source(2), model, consumer]);
        graph.validate(&[id(3)]).unwrap();
        let schedule = graph.embedded_schedule(&[id(3)], &[id(1)]).unwrap();
        assert_eq!(schedule.nodes, vec![id(3)]);
        assert_eq!(
            schedule.routes.event_route(InputPort(0)),
            Some(&[0usize][..])
        );
    }

    #[test]
    fn full_range_nodes_are_not_split() {
        let mut whole = node(2, &[1]);
        assert!(whole.allows_split());
        whole.capabilities.requires_full_range = true;
        assert!(!whole.allows_split());
    }
}
