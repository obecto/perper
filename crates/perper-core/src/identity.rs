//! Deterministic typed parameters and the four layers of identity (spec §3.1).
//!
//! Every identifier is a SHA-256 digest over a canonical, domain-separated,
//! length-prefixed encoding. Rust and Python obtain identifiers from this one
//! implementation; object addresses and language hashes never take part.
//!
//! The four layers are deliberately separate types:
//!
//! | Layer | Type |
//! |---|---|
//! | Logical stream | [`LogicalStreamId`] |
//! | Concrete computation | [`ComputationId`] |
//! | Record | [`RecordId`] |
//! | Reader position | [`ReaderPosition`] |
//!
//! A `split_range` part ([`PartId`]) and an execution attempt ([`AttemptId`])
//! are distinct as well: a retried part keeps its identifier, each attempt
//! gets a new number inside the coordinator generation.

use std::collections::BTreeMap;
use std::fmt;

use sha2::{Digest as _, Sha256};

use crate::interval::{Interval, StreamKey};

/// A 256-bit identifier digest.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Digest([u8; 32]);

impl Digest {
    /// Wraps raw digest bytes.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The raw digest bytes.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Builds a digest from self-delimiting fields under one domain label.
pub(crate) struct CanonicalHasher {
    hasher: Sha256,
}

impl CanonicalHasher {
    pub(crate) fn new(domain: &str) -> Self {
        let mut this = Self {
            hasher: Sha256::new(),
        };
        this.text(domain);
        this
    }

    pub(crate) fn u64(&mut self, value: u64) -> &mut Self {
        self.hasher.update(value.to_be_bytes());
        self
    }

    pub(crate) fn bytes(&mut self, value: &[u8]) -> &mut Self {
        self.u64(value.len() as u64);
        self.hasher.update(value);
        self
    }

    pub(crate) fn text(&mut self, value: &str) -> &mut Self {
        self.bytes(value.as_bytes())
    }

    pub(crate) fn digest(&mut self, value: &Digest) -> &mut Self {
        self.hasher.update(value.as_bytes());
        self
    }

    pub(crate) fn finish(self) -> Digest {
        Digest(self.hasher.finalize().into())
    }
}

/// An exact decimal magnitude with a unit: `mantissa * 10^exponent unit`.
///
/// The representation is normalized so that `1.50 s` and `1.5 s` are equal.
/// Units are compared as written: `1 s` and `1000 ms` are different values,
/// because unit conversion is a property of the stream, not of the encoding.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Quantity {
    mantissa: i128,
    exponent: i32,
    unit: String,
}

impl Quantity {
    /// Builds a normalized quantity.
    pub fn new(mantissa: i128, exponent: i32, unit: impl Into<String>) -> Self {
        let (mut mantissa, mut exponent) = (mantissa, exponent);
        if mantissa == 0 {
            exponent = 0;
        }
        while mantissa != 0 && mantissa % 10 == 0 {
            let Some(next) = exponent.checked_add(1) else {
                break;
            };
            mantissa /= 10;
            exponent = next;
        }
        Self {
            mantissa,
            exponent,
            unit: unit.into(),
        }
    }

    /// The normalized decimal mantissa.
    pub fn mantissa(&self) -> i128 {
        self.mantissa
    }

    /// The normalized power of ten.
    pub fn exponent(&self) -> i32 {
        self.exponent
    }

    /// The unit, exactly as declared.
    pub fn unit(&self) -> &str {
        &self.unit
    }
}

/// Named parameters with canonically ordered keys.
pub type ParamMap = BTreeMap<String, ParamValue>;

/// A typed parameter value shared by Rust and Python.
///
/// Canonical rules: every NaN is one value and `-0.0` equals `0.0`; `Int64`
/// and `UInt64` holding the same number are the same value, so the identifier
/// does not depend on which integer type a language binding picked; a float is
/// never equal to an integer; list order is significant; map keys are ordered
/// by their UTF-8 bytes.
#[derive(Clone, Debug, PartialEq)]
pub enum ParamValue {
    /// An explicitly absent value.
    Null,
    /// A boolean.
    Bool(bool),
    /// A signed integer.
    Int64(i64),
    /// An unsigned integer.
    UInt64(u64),
    /// A binary64 float.
    Float64(f64),
    /// UTF-8 text.
    String(String),
    /// Opaque bytes.
    Bytes(Vec<u8>),
    /// An ordered list. The order is part of the value.
    List(Vec<ParamValue>),
    /// A map. Keys are stored and encoded in canonical order.
    Map(ParamMap),
    /// A unit-aware exact decimal.
    Quantity(Quantity),
}

const CANONICAL_NAN_BITS: u64 = 0x7ff8_0000_0000_0000;

impl ParamValue {
    /// Appends the canonical encoding of the value.
    pub fn encode_canonical(&self, out: &mut Vec<u8>) {
        match self {
            Self::Null => out.push(0),
            Self::Bool(value) => out.extend_from_slice(&[1, u8::from(*value)]),
            Self::Int64(value) => encode_integer(i128::from(*value), out),
            Self::UInt64(value) => encode_integer(i128::from(*value), out),
            Self::Float64(value) => {
                let bits = if value.is_nan() {
                    CANONICAL_NAN_BITS
                } else if *value == 0.0 {
                    0
                } else {
                    value.to_bits()
                };
                out.push(3);
                out.extend_from_slice(&bits.to_be_bytes());
            }
            Self::String(value) => {
                out.push(4);
                encode_bytes(value.as_bytes(), out);
            }
            Self::Bytes(value) => {
                out.push(5);
                encode_bytes(value, out);
            }
            Self::List(items) => {
                out.push(6);
                out.extend_from_slice(&(items.len() as u64).to_be_bytes());
                for item in items {
                    item.encode_canonical(out);
                }
            }
            Self::Map(entries) => {
                out.push(7);
                encode_params(entries, out);
            }
            Self::Quantity(quantity) => {
                out.push(8);
                out.extend_from_slice(&quantity.mantissa.to_be_bytes());
                out.extend_from_slice(&quantity.exponent.to_be_bytes());
                encode_bytes(quantity.unit.as_bytes(), out);
            }
        }
    }

    /// Whether two values are the same parameter under the canonical rules.
    pub fn canonical_eq(&self, other: &Self) -> bool {
        let (mut left, mut right) = (Vec::new(), Vec::new());
        self.encode_canonical(&mut left);
        other.encode_canonical(&mut right);
        left == right
    }
}

fn encode_integer(value: i128, out: &mut Vec<u8>) {
    out.push(2);
    out.extend_from_slice(&value.to_be_bytes());
}

fn encode_bytes(value: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&(value.len() as u64).to_be_bytes());
    out.extend_from_slice(value);
}

fn encode_params(params: &ParamMap, out: &mut Vec<u8>) {
    out.extend_from_slice(&(params.len() as u64).to_be_bytes());
    for (name, value) in params {
        encode_bytes(name.as_bytes(), out);
        value.encode_canonical(out);
    }
}

/// The digest of a normalized parameter map.
pub fn params_digest(params: &ParamMap) -> Digest {
    let mut encoded = Vec::new();
    encode_params(params, &mut encoded);
    let mut hasher = CanonicalHasher::new("perper.v2.params");
    hasher.bytes(&encoded);
    hasher.finish()
}

/// A parameter problem found while normalizing a definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdentityError {
    /// An explicit parameter is not declared by the definition.
    UnknownParameter(String),
    /// A declared parameter has neither an explicit value nor a default.
    MissingParameter(String),
}

impl fmt::Display for IdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownParameter(name) => write!(f, "parameter `{name}` is not declared"),
            Self::MissingParameter(name) => {
                write!(f, "parameter `{name}` has no value and no default")
            }
        }
    }
}

impl std::error::Error for IdentityError {}

/// Completes explicit parameters with the declared defaults.
///
/// `declared` maps every parameter name to its default, or to `None` when the
/// parameter is required. The result contains every declared parameter, so an
/// omitted parameter and one passed explicitly with its default value give the
/// same identifier.
pub fn normalize_params(
    declared: &BTreeMap<String, Option<ParamValue>>,
    explicit: &ParamMap,
) -> Result<ParamMap, IdentityError> {
    if let Some(unknown) = explicit.keys().find(|name| !declared.contains_key(*name)) {
        return Err(IdentityError::UnknownParameter(unknown.clone()));
    }
    declared
        .iter()
        .map(|(name, default)| {
            explicit
                .get(name)
                .or(default.as_ref())
                .map(|value| (name.clone(), value.clone()))
                .ok_or_else(|| IdentityError::MissingParameter(name.clone()))
        })
        .collect()
}

/// The identifier of a logical stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LogicalStreamId(pub Digest);

impl fmt::Display for LogicalStreamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// Everything that identifies a logical stream, and nothing else.
///
/// Adding a record to an input continues the same stream. The machine, the
/// client, publication settings, transport batch size and the last
/// transaction number are not fields of this type and therefore cannot reach
/// the identifier.
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalStreamSpec {
    /// The data namespace the stream lives in.
    pub namespace: String,
    /// The family name of the definition.
    pub name: String,
    /// The version of the computation code.
    pub code_version: String,
    /// The version of the output schema.
    pub schema_version: String,
    /// Normalized parameters, defaults included (see [`normalize_params`]).
    pub params: ParamMap,
    /// Settings that change the result, such as a numeric contract option.
    pub affecting_settings: ParamMap,
    /// The identity of every input, keyed by its role.
    pub inputs: BTreeMap<String, LogicalStreamId>,
}

impl LogicalStreamSpec {
    /// Computes the stream identifier.
    pub fn logical_stream_id(&self) -> LogicalStreamId {
        let mut encoded = Vec::new();
        encode_params(&self.params, &mut encoded);
        let params_len = encoded.len();
        encode_params(&self.affecting_settings, &mut encoded);
        let (params, settings) = encoded.split_at(params_len);

        let mut hasher = CanonicalHasher::new("perper.v2.logical-stream");
        hasher
            .text(&self.namespace)
            .text(&self.name)
            .text(&self.code_version)
            .text(&self.schema_version)
            .bytes(params)
            .bytes(settings)
            .u64(self.inputs.len() as u64);
        for (role, input) in &self.inputs {
            hasher.text(role).digest(&input.0);
        }
        LogicalStreamId(hasher.finish())
    }
}

/// Why a publication configuration was rejected (spec §2.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishConfigError {
    /// The target file size must be a positive number of bytes.
    ZeroTargetFileSize,
    /// The flush interval must be a finite, non-negative duration that fits
    /// the nanosecond representation.
    InvalidFlushInterval,
}

impl fmt::Display for PublishConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroTargetFileSize => write!(f, "target_file_size_bytes must be positive"),
            Self::InvalidFlushInterval => {
                write!(f, "flush_interval must be a finite non-negative duration")
            }
        }
    }
}

impl std::error::Error for PublishConfigError {}

/// The two publication settings of a durable dataset (spec §2.6).
///
/// They steer when a writer hands over a finished span. They never take part
/// in [`LogicalStreamId`]: changing them keeps the coverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PublishConfig {
    target_file_size_bytes: u64,
    flush_interval_nanos: u64,
}

impl PublishConfig {
    /// The initial target size of one Parquet file: 16 MiB.
    pub const DEFAULT_TARGET_FILE_SIZE_BYTES: u64 = 16 * 1024 * 1024;
    /// The initial collection time: 60 seconds.
    pub const DEFAULT_FLUSH_INTERVAL_NANOS: u64 = 60_000_000_000;

    /// Validates the settings. A zero interval hands over every ready span at once.
    pub fn new(
        target_file_size_bytes: u64,
        flush_interval_nanos: u64,
    ) -> Result<Self, PublishConfigError> {
        if target_file_size_bytes == 0 {
            return Err(PublishConfigError::ZeroTargetFileSize);
        }
        Ok(Self {
            target_file_size_bytes,
            flush_interval_nanos,
        })
    }

    /// Validates settings whose interval is given in (fractional) seconds.
    pub fn from_seconds(
        target_file_size_bytes: u64,
        flush_interval_seconds: f64,
    ) -> Result<Self, PublishConfigError> {
        let nanos = (flush_interval_seconds * 1e9).round();
        // `u64::MAX as f64` rounds up to 2^64, which itself does not fit.
        if !nanos.is_finite() || nanos < 0.0 || nanos >= u64::MAX as f64 {
            return Err(PublishConfigError::InvalidFlushInterval);
        }
        Self::new(target_file_size_bytes, nanos as u64)
    }

    /// The target size of one Parquet file, for writing and for `OPTIMIZE`.
    pub fn target_file_size_bytes(&self) -> u64 {
        self.target_file_size_bytes
    }

    /// How long a writer may keep collecting, in nanoseconds.
    pub fn flush_interval_nanos(&self) -> u64 {
        self.flush_interval_nanos
    }

    /// Half the target: files strictly below it count as small (spec §5.5).
    pub fn small_file_threshold_bytes(&self) -> u64 {
        self.target_file_size_bytes / 2
    }

    /// Whether a closed file of this size counts as small.
    pub fn is_small_file(&self, size_bytes: u64) -> bool {
        size_bytes < self.small_file_threshold_bytes()
    }
}

impl Default for PublishConfig {
    fn default() -> Self {
        Self {
            target_file_size_bytes: Self::DEFAULT_TARGET_FILE_SIZE_BYTES,
            flush_interval_nanos: Self::DEFAULT_FLUSH_INTERVAL_NANOS,
        }
    }
}

/// Execution settings that never change what a stream is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RuntimeSettings {
    /// When durable results are handed over for publication.
    pub publish: PublishConfig,
    /// How many records travel in one transport batch, when bounded.
    pub transport_batch_size: Option<u64>,
}

/// A stream definition as an application configures it: identity plus knobs.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamDefinition {
    /// The identifying part.
    pub identity: LogicalStreamSpec,
    /// The non-identifying execution settings.
    pub runtime: RuntimeSettings,
}

impl StreamDefinition {
    /// The stream identifier. Only [`StreamDefinition::identity`] contributes.
    pub fn logical_stream_id(&self) -> LogicalStreamId {
        self.identity.logical_stream_id()
    }
}

/// A logical partition: one independently ordered series of a stream.
///
/// Order, coverage and reader positions are tracked per logical partition.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LogicalPartitionId(pub String);

/// A physical partition: a storage directory of the table.
///
/// It only groups files. One logical partition may span several physical
/// partitions and one physical partition may hold several logical ones.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PhysicalPartitionId(pub String);

/// The exact input a computation is pinned to for one role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedInput<K> {
    /// The input stream.
    pub stream: LogicalStreamId,
    /// The published version the computation reads.
    pub version: u64,
    /// The spans read, lookback included.
    pub ranges: Vec<Interval<K>>,
}

/// The state a computation starts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InitialStateRef {
    /// The computation starts from the known beginning, with empty state.
    Fresh,
    /// The computation restores the checkpoint with this content digest.
    Checkpoint(Digest),
}

/// Everything that identifies one concrete computation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComputationSpec<K> {
    /// The stream being computed.
    pub stream: LogicalStreamId,
    /// The logical partition being computed.
    pub partition: LogicalPartitionId,
    /// The output span.
    pub output_range: Interval<K>,
    /// The pinned inputs, keyed by role.
    pub inputs: BTreeMap<String, PinnedInput<K>>,
    /// The state the computation starts from.
    pub initial_state: InitialStateRef,
}

/// The identifier of one concrete computation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ComputationId(pub Digest);

impl<K: StreamKey> ComputationSpec<K> {
    /// Computes the computation identifier.
    pub fn computation_id(&self) -> ComputationId {
        let mut hasher = self.scope_hasher("perper.v2.computation");
        hasher.bytes(&encode_interval(&self.output_range));
        for input in self.inputs.values() {
            hasher.u64(input.ranges.len() as u64);
            for range in &input.ranges {
                hasher.bytes(&encode_interval(range));
            }
        }
        ComputationId(hasher.finish())
    }

    /// The identity shared by all compatible computations of one partition:
    /// stream, partition, pinned input versions and initial state, without the
    /// output span. Parts of one coordinator are derived from it.
    pub fn scope_digest(&self) -> Digest {
        self.scope_hasher("perper.v2.computation-scope").finish()
    }

    fn scope_hasher(&self, domain: &str) -> CanonicalHasher {
        let mut hasher = CanonicalHasher::new(domain);
        hasher
            .digest(&self.stream.0)
            .text(&self.partition.0)
            .u64(self.inputs.len() as u64);
        for (role, input) in &self.inputs {
            hasher.text(role).digest(&input.stream.0).u64(input.version);
        }
        match &self.initial_state {
            InitialStateRef::Fresh => hasher.u64(0),
            InitialStateRef::Checkpoint(digest) => hasher.u64(1).digest(digest),
        };
        hasher
    }
}

fn encode_interval<K: StreamKey>(interval: &Interval<K>) -> Vec<u8> {
    let mut encoded = Vec::new();
    interval.encode_canonical(&mut encoded);
    encoded
}

/// The stable identifier of a `split_range` part: a computation scope and an
/// output span. A retried part keeps it; a re-planned remainder gets a new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PartId(pub Digest);

impl PartId {
    /// Derives the identifier from the computation scope and the output span.
    pub fn derive<K: StreamKey>(scope: &Digest, output_range: &Interval<K>) -> Self {
        let mut hasher = CanonicalHasher::new("perper.v2.part");
        hasher.digest(scope).bytes(&encode_interval(output_range));
        Self(hasher.finish())
    }
}

/// One execution attempt of a part or of a live assignment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AttemptId {
    /// The coordinator generation that issued the attempt.
    pub generation: u64,
    /// The attempt number inside that generation.
    pub attempt: u64,
}

/// The identity of one record. Equal keys are allowed; the source defines a
/// stable order between them.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RecordId {
    /// The logical partition the record belongs to.
    pub partition: LogicalPartitionId,
    /// The identifier that stays stable across re-reads of the source.
    pub stable_id: Vec<u8>,
    /// The revision of the record; a correction raises it.
    pub revision: u64,
}

/// Where one traversal stands in one partition.
///
/// File names and the number of the last publication never replace it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ReaderPosition<K> {
    /// The published version the traversal reads.
    pub version: u64,
    /// The logical partition being read.
    pub partition: LogicalPartitionId,
    /// The key of the last record read.
    pub key: K,
    /// Which record of the equal-key group was read last, in source order.
    pub seq_in_key: u64,
}

impl<K: Ord> ReaderPosition<K> {
    /// Whether a record at `(key, seq_in_key)` still lies ahead of the position.
    pub fn is_before(&self, key: &K, seq_in_key: u64) -> bool {
        (&self.key, self.seq_in_key) < (key, seq_in_key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(entries: &[(&str, ParamValue)]) -> ParamMap {
        entries
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect()
    }

    fn source_id() -> LogicalStreamId {
        LogicalStreamSpec {
            namespace: "lab".into(),
            name: "measurements".into(),
            code_version: "1".into(),
            schema_version: "1".into(),
            params: params(&[("device", ParamValue::String("A".into()))]),
            affecting_settings: ParamMap::new(),
            inputs: BTreeMap::new(),
        }
        .logical_stream_id()
    }

    fn rolling_sum_spec() -> LogicalStreamSpec {
        LogicalStreamSpec {
            namespace: "lab".into(),
            name: "rolling_sum".into(),
            code_version: "1".into(),
            schema_version: "1".into(),
            params: params(&[
                ("window", ParamValue::UInt64(3)),
                (
                    "weights",
                    ParamValue::List(vec![ParamValue::Float64(1.0), ParamValue::Float64(2.0)]),
                ),
            ]),
            affecting_settings: params(&[("fast_math", ParamValue::Bool(false))]),
            inputs: [("measurements".to_owned(), source_id())].into(),
        }
    }

    #[test]
    fn equivalent_definitions_share_one_identifier() {
        let reference = rolling_sum_spec();
        let mut reordered = rolling_sum_spec();
        reordered.params = params(&[
            (
                "weights",
                ParamValue::List(vec![ParamValue::Float64(1.0), ParamValue::Float64(2.0)]),
            ),
            ("window", ParamValue::Int64(3)),
        ]);
        assert_eq!(reference.logical_stream_id(), reordered.logical_stream_id());
        assert_eq!(
            reference.logical_stream_id(),
            reference.clone().logical_stream_id()
        );
    }

    #[test]
    fn every_identity_field_changes_the_identifier() {
        let reference = rolling_sum_spec().logical_stream_id();
        type Change = Box<dyn Fn(&mut LogicalStreamSpec)>;
        let variants: Vec<Change> = vec![
            Box::new(|spec| spec.namespace = "prod".into()),
            Box::new(|spec| spec.name = "rolling_mean".into()),
            Box::new(|spec| spec.code_version = "2".into()),
            Box::new(|spec| spec.schema_version = "2".into()),
            Box::new(|spec| {
                spec.params.insert("window".into(), ParamValue::UInt64(4));
            }),
            Box::new(|spec| {
                spec.params.insert(
                    "weights".into(),
                    ParamValue::List(vec![ParamValue::Float64(2.0), ParamValue::Float64(1.0)]),
                );
            }),
            Box::new(|spec| {
                spec.affecting_settings
                    .insert("fast_math".into(), ParamValue::Bool(true));
            }),
            Box::new(|spec| {
                spec.inputs.insert(
                    "measurements".into(),
                    LogicalStreamId(Digest::from_bytes([7; 32])),
                );
            }),
            Box::new(|spec| {
                let input = spec.inputs.remove("measurements").unwrap();
                spec.inputs.insert("samples".into(), input);
            }),
        ];
        let mut seen = vec![reference];
        for mutate in variants {
            let mut spec = rolling_sum_spec();
            mutate(&mut spec);
            let id = spec.logical_stream_id();
            assert!(
                !seen.contains(&id),
                "a changed identity field kept an existing identifier"
            );
            seen.push(id);
        }
    }

    #[test]
    fn field_boundaries_are_unambiguous() {
        let mut left = rolling_sum_spec();
        left.namespace = "ab".into();
        left.name = "c".into();
        let mut right = rolling_sum_spec();
        right.namespace = "a".into();
        right.name = "bc".into();
        assert_ne!(left.logical_stream_id(), right.logical_stream_id());

        let mut as_param = rolling_sum_spec();
        as_param.affecting_settings.clear();
        as_param
            .params
            .insert("fast_math".into(), ParamValue::Bool(false));
        assert_ne!(
            as_param.logical_stream_id(),
            rolling_sum_spec().logical_stream_id()
        );
    }

    #[test]
    fn runtime_knobs_do_not_reach_the_identifier() {
        let default = StreamDefinition {
            identity: rolling_sum_spec(),
            runtime: RuntimeSettings::default(),
        };
        let tuned = StreamDefinition {
            identity: rolling_sum_spec(),
            runtime: RuntimeSettings {
                publish: PublishConfig::new(32 * 1024 * 1024, 5_000_000_000).unwrap(),
                transport_batch_size: Some(4096),
            },
        };
        assert_ne!(default.runtime, tuned.runtime);
        assert_eq!(default.logical_stream_id(), tuned.logical_stream_id());
    }

    #[test]
    fn floats_have_canonical_nan_and_zero() {
        let quiet = ParamValue::Float64(f64::NAN);
        let payload = ParamValue::Float64(f64::from_bits(0x7ff0_0000_0000_0001));
        let negative = ParamValue::Float64(-f64::NAN);
        assert!(quiet.canonical_eq(&payload));
        assert!(quiet.canonical_eq(&negative));
        assert!(ParamValue::Float64(0.0).canonical_eq(&ParamValue::Float64(-0.0)));
        assert!(!ParamValue::Float64(1.0).canonical_eq(&ParamValue::Float64(-1.0)));
        assert!(!ParamValue::Float64(f64::INFINITY).canonical_eq(&quiet));
    }

    #[test]
    fn value_types_stay_distinct_except_integer_width() {
        assert!(ParamValue::Int64(5).canonical_eq(&ParamValue::UInt64(5)));
        assert!(!ParamValue::Int64(-1).canonical_eq(&ParamValue::UInt64(u64::MAX)));
        assert!(!ParamValue::Int64(1).canonical_eq(&ParamValue::Float64(1.0)));
        assert!(!ParamValue::Null.canonical_eq(&ParamValue::Bool(false)));
        assert!(!ParamValue::String("ab".into()).canonical_eq(&ParamValue::Bytes(b"ab".to_vec())));
        assert!(!ParamValue::List(vec![]).canonical_eq(&ParamValue::Map(ParamMap::new())));
        let nested = ParamValue::List(vec![
            ParamValue::List(vec![ParamValue::Int64(1)]),
            ParamValue::Int64(2),
        ]);
        let flat = ParamValue::List(vec![ParamValue::Int64(1), ParamValue::Int64(2)]);
        assert!(!nested.canonical_eq(&flat));
    }

    #[test]
    fn quantities_normalize_precision_and_keep_units() {
        assert_eq!(Quantity::new(150, -2, "s"), Quantity::new(15, -1, "s"));
        assert_eq!(Quantity::new(0, 7, "s"), Quantity::new(0, 0, "s"));
        assert_eq!(Quantity::new(1000, 0, "ms").mantissa(), 1);
        assert_eq!(Quantity::new(1000, 0, "ms").exponent(), 3);
        assert_ne!(Quantity::new(1, 0, "s"), Quantity::new(1000, 0, "ms"));
        assert_eq!(Quantity::new(10, i32::MAX, "s").exponent(), i32::MAX);
        let seconds = ParamValue::Quantity(Quantity::new(15, -1, "s"));
        assert!(seconds.canonical_eq(&ParamValue::Quantity(Quantity::new(1500, -3, "s"))));
        assert!(!seconds.canonical_eq(&ParamValue::Quantity(Quantity::new(15, -1, "ms"))));
    }

    #[test]
    fn defaults_are_part_of_the_normalized_parameters() {
        let declared: BTreeMap<String, Option<ParamValue>> = [
            ("device".to_owned(), None),
            ("window".to_owned(), Some(ParamValue::UInt64(3))),
        ]
        .into();
        let omitted = normalize_params(
            &declared,
            &params(&[("device", ParamValue::String("A".into()))]),
        )
        .unwrap();
        let explicit = normalize_params(
            &declared,
            &params(&[
                ("device", ParamValue::String("A".into())),
                ("window", ParamValue::UInt64(3)),
            ]),
        )
        .unwrap();
        assert_eq!(omitted, explicit);
        assert_eq!(params_digest(&omitted), params_digest(&explicit));

        let changed = normalize_params(
            &declared,
            &params(&[
                ("device", ParamValue::String("A".into())),
                ("window", ParamValue::UInt64(5)),
            ]),
        )
        .unwrap();
        assert_ne!(params_digest(&omitted), params_digest(&changed));

        assert_eq!(
            normalize_params(&declared, &ParamMap::new()),
            Err(IdentityError::MissingParameter("device".into()))
        );
        assert_eq!(
            normalize_params(
                &declared,
                &params(&[("device", ParamValue::Null), ("span", ParamValue::Null)])
            ),
            Err(IdentityError::UnknownParameter("span".into()))
        );
    }

    #[test]
    fn publish_config_defaults_and_validation() {
        let config = PublishConfig::default();
        assert_eq!(config.target_file_size_bytes(), 16_777_216);
        assert_eq!(config.flush_interval_nanos(), 60_000_000_000);
        assert_eq!(
            PublishConfig::new(0, 1),
            Err(PublishConfigError::ZeroTargetFileSize)
        );
        assert_eq!(PublishConfig::new(1, 0).unwrap().flush_interval_nanos(), 0);
        assert_eq!(
            PublishConfig::from_seconds(1024, 0.25)
                .unwrap()
                .flush_interval_nanos(),
            250_000_000
        );
        for invalid in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e30] {
            assert_eq!(
                PublishConfig::from_seconds(1024, invalid),
                Err(PublishConfigError::InvalidFlushInterval)
            );
        }
        assert_eq!(
            PublishConfig::from_seconds(0, 1.0),
            Err(PublishConfigError::ZeroTargetFileSize)
        );
    }

    #[test]
    fn small_file_threshold_is_strictly_below_half_the_target() {
        const MIB: u64 = 1024 * 1024;
        let default = PublishConfig::default();
        assert_eq!(default.small_file_threshold_bytes(), 8 * MIB);
        assert!(default.is_small_file(8 * MIB - 1));
        assert!(!default.is_small_file(8 * MIB));

        let larger = PublishConfig::new(32 * MIB, default.flush_interval_nanos()).unwrap();
        assert!(larger.is_small_file(12 * MIB));
        assert!(!larger.is_small_file(16 * MIB));
    }

    fn computation(output: (i64, i64), version: u64) -> ComputationSpec<i64> {
        ComputationSpec {
            stream: rolling_sum_spec().logical_stream_id(),
            partition: LogicalPartitionId("device=A".into()),
            output_range: Interval::closed(output.0, output.1).unwrap(),
            inputs: [(
                "measurements".to_owned(),
                PinnedInput {
                    stream: source_id(),
                    version,
                    ranges: vec![Interval::closed(output.0 - 2, output.1).unwrap()],
                },
            )]
            .into(),
            initial_state: InitialStateRef::Fresh,
        }
    }

    #[test]
    fn computation_identity_covers_range_inputs_and_state() {
        let reference = computation((3, 4), 7);
        assert_eq!(
            reference.computation_id(),
            computation((3, 4), 7).computation_id()
        );
        assert_ne!(
            reference.computation_id(),
            computation((3, 3), 7).computation_id()
        );
        assert_ne!(
            reference.computation_id(),
            computation((3, 4), 8).computation_id()
        );

        let mut other_partition = computation((3, 4), 7);
        other_partition.partition = LogicalPartitionId("device=B".into());
        assert_ne!(reference.computation_id(), other_partition.computation_id());

        let mut restored = computation((3, 4), 7);
        restored.initial_state = InitialStateRef::Checkpoint(Digest::from_bytes([1; 32]));
        assert_ne!(reference.computation_id(), restored.computation_id());
        assert_ne!(reference.scope_digest(), restored.scope_digest());
    }

    #[test]
    fn parts_share_a_scope_and_differ_by_span() {
        let scope = computation((3, 4), 7).scope_digest();
        assert_eq!(scope, computation((3, 3), 7).scope_digest());
        let whole = PartId::derive(&scope, &Interval::closed(200i64, 299).unwrap());
        assert_eq!(
            whole,
            PartId::derive(&scope, &Interval::closed(200i64, 299).unwrap())
        );
        assert_ne!(
            whole,
            PartId::derive(&scope, &Interval::closed(250i64, 299).unwrap())
        );
        assert_ne!(
            whole,
            PartId::derive(
                &computation((3, 4), 8).scope_digest(),
                &Interval::closed(200i64, 299).unwrap()
            )
        );
    }

    #[test]
    fn open_and_closed_spans_have_different_part_identity() {
        let scope = Digest::from_bytes([0; 32]);
        let closed = Interval::closed("b".to_owned(), "c".to_owned()).unwrap();
        let open = Interval::open_closed("b".to_owned(), "c".to_owned()).unwrap();
        assert_ne!(
            PartId::derive(&scope, &closed),
            PartId::derive(&scope, &open)
        );
    }

    #[test]
    fn reader_position_orders_records_inside_an_equal_key_group() {
        let position = ReaderPosition {
            version: 3,
            partition: LogicalPartitionId("device=A".into()),
            key: 2i64,
            seq_in_key: 0,
        };
        assert!(position.is_before(&2, 1));
        assert!(position.is_before(&3, 0));
        assert!(!position.is_before(&2, 0));
        assert!(!position.is_before(&1, 9));
    }

    #[test]
    fn digest_renders_as_lowercase_hex() {
        let mut bytes = [0u8; 32];
        bytes[0] = 0xab;
        bytes[31] = 0x01;
        let text = Digest::from_bytes(bytes).to_string();
        assert_eq!(text.len(), 64);
        assert!(text.starts_with("ab00"));
        assert!(text.ends_with("01"));
    }
}
