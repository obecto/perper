//! Service records: what a table knows about its own rows (spec §5.1).
//!
//! They are JSON lines in Parquet files of their own kind, written in the same
//! transaction as the rows they describe.

use std::collections::BTreeMap;
use std::fmt;

use perper_core::identity::{Digest, LogicalPartitionId, LogicalStreamId, PartId, PinnedInput};
use perper_core::interval::{Bound, Interval};
use serde::{Deserialize, Serialize};

use crate::artifacts::ArtifactRef;
use crate::catalog::DatasetDescriptor;
use crate::codec::{
    DurableKey, bound_json, digest_hex, interval_json, intervals_json, part_hex, partition_text,
    stream_hex,
};
use crate::lease::WriterId;
use crate::rows::RowSetDigest;

/// One line of a service file.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[serde(bound(serialize = "K: DurableKey", deserialize = "K: DurableKey"))]
pub(crate) enum ServiceRecord<K> {
    /// The descriptor of the dataset, written with the first coverage.
    Dataset(DatasetDescriptor),
    /// A covered interval.
    Coverage(CoverageRecord<K>),
    /// A change of an interval that was already covered.
    Revision(RevisionRecord<K>),
    /// A named value of the dataset itself.
    Fact(FactRecord),
}

/// A named value that belongs to a version of a dataset, for example a
/// declared gap. The last record of a name holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactRecord {
    /// The table version of the record.
    pub version: u64,
    /// The name.
    pub name: String,
    /// The value. Absent when the fact does not hold any more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

/// New values of facts by name. `None` ends a fact.
pub type Facts = BTreeMap<String, Option<String>>;

/// The exact input version a result was computed from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound(serialize = "K: DurableKey", deserialize = "K: DurableKey"))]
pub struct InputRef<K> {
    /// The input stream.
    #[serde(with = "stream_hex")]
    pub stream: LogicalStreamId,
    /// The pinned version.
    pub version: u64,
    /// The spans read, lookback included.
    #[serde(with = "intervals_json")]
    pub ranges: Vec<Interval<K>>,
}

/// The input versions by role. Two results from different versions are never
/// interchangeable, even when their rows are equal.
pub(crate) fn input_versions<K>(
    inputs: &BTreeMap<String, InputRef<K>>,
) -> BTreeMap<&str, (LogicalStreamId, u64)> {
    inputs
        .iter()
        .map(|(role, input)| (role.as_str(), (input.stream, input.version)))
        .collect()
}

impl<K> From<PinnedInput<K>> for InputRef<K> {
    fn from(input: PinnedInput<K>) -> Self {
        Self {
            stream: input.stream,
            version: input.version,
            ranges: input.ranges,
        }
    }
}

/// Which execution produced a part.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Attempt {
    /// The coordinator generation that issued the attempt.
    pub generation: u64,
    /// The attempt number inside that generation.
    pub attempt: u64,
    /// The writer whose [`crate::lease::WriterLease`] protects the files.
    /// Absent only in what earlier releases have written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer: Option<WriterId>,
}

impl fmt::Display for Attempt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(writer) = self.writer {
            write!(f, "w{writer}-")?;
        }
        write!(f, "g{}-a{}", self.generation, self.attempt)
    }
}

/// A complete, verified interval of one logical partition.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(bound(serialize = "K: DurableKey", deserialize = "K: DurableKey"))]
pub struct Part<K> {
    /// The logical partition.
    #[serde(with = "partition_text")]
    pub partition: LogicalPartitionId,
    /// Every key in here is final, including keys without rows.
    #[serde(with = "interval_json")]
    pub interval: Interval<K>,
    /// How many rows the interval has. Zero is proof of emptiness.
    pub rows: u64,
    /// The [`crate::rows::RowSetDigest`] of the rows.
    #[serde(with = "digest_hex")]
    pub checksum: Digest,
    /// The identity of the computation and the interval.
    #[serde(with = "part_hex")]
    pub id: PartId,
    /// The execution that produced it.
    pub attempt: Attempt,
    /// The pinned inputs by role.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, InputRef<K>>,
    /// The position in the source that proves the end of the interval, in the
    /// notation of the source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_position: Option<String>,
    /// External objects that hold the state at the end of the interval, for
    /// example a checkpoint of the computation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<ArtifactRef>,
    /// Evidence for earlier bounds inside the interval.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checkpoints: Vec<Checkpoint<K>>,
}

/// Evidence that belongs to one bound inside a part.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(bound(serialize = "K: DurableKey", deserialize = "K: DurableKey"))]
pub struct Checkpoint<K> {
    /// Up to where the evidence holds.
    #[serde(with = "bound_json")]
    pub through: Bound<K>,
    /// The position in the source that proves the bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_position: Option<String>,
    /// External objects that hold the state at the bound.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<ArtifactRef>,
}

impl<K: DurableKey> From<Evidence<'_, K>> for Checkpoint<K> {
    fn from(evidence: Evidence<'_, K>) -> Self {
        Self {
            through: evidence.through.clone(),
            source_position: evidence.source_position.map(str::to_owned),
            artifacts: evidence.artifacts.to_vec(),
        }
    }
}

/// A borrowed [`Checkpoint`], or the evidence for the end of a part.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Evidence<'a, K> {
    pub through: &'a Bound<K>,
    pub source_position: Option<&'a str>,
    pub artifacts: &'a [ArtifactRef],
}

impl<K: DurableKey> Part<K> {
    /// All evidence with the bounds it belongs to, the end of the part last.
    pub(crate) fn evidence(&self) -> impl Iterator<Item = Evidence<'_, K>> {
        let earlier = self.checkpoints.iter().map(|checkpoint| Evidence {
            through: &checkpoint.through,
            source_position: checkpoint.source_position.as_deref(),
            artifacts: &checkpoint.artifacts,
        });
        earlier.chain([Evidence {
            through: self.interval.upper(),
            source_position: self.source_position.as_deref(),
            artifacts: &self.artifacts,
        }])
    }

    /// The part for a piece of its interval, with the given rows. A position
    /// or an object moves along only when its own bound lies in the piece.
    pub(crate) fn restrict(&self, piece: &Interval<K>, content: &RowSetDigest) -> Self {
        let mut part = Self {
            interval: piece.clone(),
            id: PartId::derive(&self.id.0, piece),
            rows: content.rows(),
            checksum: content.checksum(),
            source_position: None,
            artifacts: Vec::new(),
            checkpoints: Vec::new(),
            ..self.clone()
        };
        for evidence in self.evidence() {
            let evidence = Checkpoint::from(evidence);
            if evidence.through.cmp_as_end(piece.upper()).is_eq() {
                part.source_position = evidence.source_position;
                part.artifacts = evidence.artifacts;
            } else if evidence.through.cmp_as_end(piece.upper()).is_lt()
                && Interval::new(piece.lower().clone(), evidence.through.clone()).is_ok()
            {
                part.checkpoints.push(evidence);
            }
        }
        part
    }

    /// The first bound for which both parts have evidence that differs.
    ///
    /// Evidence that only one of them has is no contradiction: a retry that
    /// divides the work differently records positions for other bounds.
    pub(crate) fn contradicting_evidence(&self, other: &Self) -> Option<String> {
        self.evidence().find_map(|own| {
            let mut same_bound = other
                .evidence()
                .filter(|theirs| own.through.cmp_as_end(theirs.through).is_eq());
            same_bound.find_map(|theirs| {
                let key = own.through.key();
                match (own.source_position, theirs.source_position) {
                    (Some(a), Some(b)) if a != b => {
                        return Some(format!("the source position at {key} is `{a}`, not `{b}`"));
                    }
                    _ => {}
                }
                let differ = !own.artifacts.is_empty()
                    && !theirs.artifacts.is_empty()
                    && own.artifacts != theirs.artifacts;
                differ.then(|| format!("the artifacts at {key} differ"))
            })
        })
    }
}

/// A part and the version that published it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(bound(serialize = "K: DurableKey", deserialize = "K: DurableKey"))]
pub struct CoverageRecord<K> {
    /// The table version of the publication.
    pub version: u64,
    /// The published part.
    pub part: Part<K>,
}

/// A change of keys that were already covered.
///
/// Readers that passed an affected interval have to read it again.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(bound(serialize = "K: DurableKey", deserialize = "K: DurableKey"))]
pub struct RevisionRecord<K> {
    /// The table version that made the change.
    pub version: u64,
    /// The logical partition.
    #[serde(with = "partition_text")]
    pub partition: LogicalPartitionId,
    /// Exactly the keys that changed.
    #[serde(with = "intervals_json")]
    pub affected: Vec<Interval<K>>,
    /// How many rows were added.
    pub rows: u64,
    /// The checksum of the added rows with their positions in the table.
    #[serde(with = "digest_hex")]
    pub checksum: Digest,
    /// The identity of the change. Repeating it changes nothing.
    #[serde(with = "part_hex")]
    pub id: PartId,
    /// The pinned inputs by role.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, InputRef<K>>,
    /// What happened to the rows that were there.
    pub change: Change<K>,
}

/// How a revision treats the published rows of its affected keys.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[serde(bound(serialize = "K: DurableKey", deserialize = "K: DurableKey"))]
pub enum Change<K> {
    /// They stay, and late rows follow them.
    Late {
        /// Every added row and where it came from.
        rows: Vec<LateRow<K>>,
    },
    /// The new rows replace all of them.
    Correction {
        /// All evidence of the correction, the end of the interval last. The
        /// coverage can be replaced again later, this record stays.
        evidence: Vec<Checkpoint<K>>,
    },
}

/// Where a late row is in the table and where it was in the source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound(serialize = "K: DurableKey", deserialize = "K: DurableKey"))]
pub struct LateRow<K> {
    /// The key.
    pub key: K,
    /// The position inside the equal-key group.
    pub seq: i64,
    /// The durable position in the source, unique within the partition.
    pub source_position: String,
    /// The [`crate::rows::RowSetDigest`] of this row alone. It tells what was
    /// published here even after a correction has replaced the row.
    #[serde(with = "digest_hex")]
    pub checksum: Digest,
}

impl<K: DurableKey> RevisionRecord<K> {
    pub(crate) fn affects(&self, partition: &LogicalPartitionId, key: &K) -> bool {
        self.partition == *partition && self.affected.iter().any(|keys| keys.contains_key(key))
    }
}
