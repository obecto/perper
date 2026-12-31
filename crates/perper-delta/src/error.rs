//! The error type of the crate.

use std::path::PathBuf;

use perper_core::identity::LogicalStreamId;

/// The result type of the crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Everything that can go wrong while storing or reading durable history.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A setting is invalid.
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
    /// The dataset schema cannot be stored without loss.
    #[error("unsupported schema: {0}")]
    UnsupportedSchema(String),
    /// A batch or an identity does not match what the table declares.
    #[error("the table of {stream} does not match: {reason}")]
    IdentityMismatch {
        /// The stream that was asked for.
        stream: LogicalStreamId,
        /// What differs.
        reason: String,
    },
    /// Rows or a proof break the contract of the writer.
    #[error("invalid input of the writer: {0}")]
    InvalidInput(String),
    /// The requested keys are not published.
    #[error("the range is not fully covered; first gap: {first_gap}")]
    Uncovered {
        /// The first missing interval, formatted.
        first_gap: String,
    },
    /// A reversed or empty range.
    #[error("invalid range: {0}")]
    InvalidRange(String),
    /// The requested version is not in the log.
    #[error("version {version} of {stream} is not available: {reason}")]
    VersionUnavailable {
        /// The stream that was read.
        stream: LogicalStreamId,
        /// The requested version.
        version: u64,
        /// Why it cannot be read.
        reason: String,
    },
    /// The dataset has no table yet.
    #[error("{0} has no published table")]
    Uninitialized(LogicalStreamId),
    /// Another holder has the role, or the whole table.
    #[error("{}", describe_fence(.role.as_deref(), *.epoch, *.current, .holder.as_deref()))]
    Fenced {
        /// The role. `None` stands for the table and its generation.
        role: Option<String>,
        /// The epoch that was offered.
        epoch: u64,
        /// The epoch recorded in the table, or 0 when nobody has had the role.
        current: u64,
        /// Who is recorded there.
        holder: Option<String>,
    },
    /// A fact has another value than the publication was computed from.
    #[error("the fact `{name}` is {}, not {}", in_words(.found), in_words(.expected))]
    FactChanged {
        /// The name of the fact.
        name: String,
        /// The value it had to have. `None` when it had to be absent.
        expected: Option<String>,
        /// The value it has.
        found: Option<String>,
    },
    /// The same keys were already published with other content.
    #[error("conflicting content for {interval} of partition `{partition}`: {reason}")]
    ConflictingContent {
        /// The logical partition.
        partition: String,
        /// The disputed interval, formatted.
        interval: String,
        /// What differs.
        reason: String,
    },
    /// The store does not guarantee that a log entry is created at most once.
    #[error("the store cannot create log entries atomically, writing is refused: {0}")]
    NoConditionalPut(String),
    /// Other writers kept winning the next version.
    #[error("no commit after {attempts} attempts, the last tried version was {version}")]
    CommitContention {
        /// How many versions were tried.
        attempts: usize,
        /// The last version tried.
        version: u64,
    },
    /// It could not be established whether the commit landed. The keys must
    /// be reconciled with the table before they are assigned again.
    #[error("the outcome of the commit is unknown: {0}")]
    UnknownOutcome(String),
    /// The deadline had passed before the transaction was sent, or before its
    /// files were uploaded. Nothing of it is published.
    #[error("the deadline had passed before the transaction was sent")]
    DeadlinePassed,
    /// A protection against `VACUUM`, or the right to run it, was lost because
    /// the store could not be reached in time. Start the operation again.
    #[error("the lease was lost: {0}")]
    LeaseLost(String),
    /// An external object is missing or is not what its reference says.
    #[error("artifact {uri} is unusable: {reason}")]
    CorruptArtifact {
        /// The address of the object.
        uri: String,
        /// What is wrong.
        reason: String,
    },
    /// Stored bytes are not what the log or a descriptor says.
    #[error("corrupt data at {path}: {reason}")]
    Corrupt {
        /// The object.
        path: String,
        /// What is wrong.
        reason: String,
    },
    /// A maintenance step did not reproduce its input.
    #[error("OPTIMIZE verification failed: {0}")]
    OptimizeVerification(String),
    /// A local file operation failed.
    #[error("local file {path}: {source}")]
    LocalFile {
        /// The file or directory.
        path: PathBuf,
        /// The cause.
        source: std::io::Error,
    },
    /// The object store failed.
    #[error(transparent)]
    ObjectStore(#[from] object_store::Error),
    /// delta-rs failed.
    #[error(transparent)]
    Delta(#[from] deltalake::DeltaTableError),
    /// The Delta kernel failed.
    #[error(transparent)]
    Kernel(#[from] deltalake::kernel::Error),
    /// Arrow failed.
    #[error(transparent)]
    Arrow(#[from] arrow::error::ArrowError),
    /// Parquet failed.
    #[error(transparent)]
    Parquet(#[from] parquet::errors::ParquetError),
    /// A stored document could not be encoded or decoded.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// A blocking task was cancelled or panicked.
    #[error(transparent)]
    Task(#[from] tokio::task::JoinError),
}

fn describe_fence(role: Option<&str>, epoch: u64, current: u64, holder: Option<&str>) -> String {
    let what = role.map_or("the table".into(), |role| format!("the role `{role}`"));
    let holder = holder.map_or("nobody".into(), |holder| format!("`{holder}`"));
    format!("epoch {epoch} does not have {what}: the last one is {current} of {holder}")
}

fn in_words(value: &Option<String>) -> String {
    value
        .as_ref()
        .map_or("absent".into(), |value| format!("`{value}`"))
}

impl Error {
    pub(crate) fn local(path: impl Into<PathBuf>) -> impl FnOnce(std::io::Error) -> Self {
        let path = path.into();
        move |source| Self::LocalFile { path, source }
    }

    pub(crate) fn corrupt(path: impl ToString, reason: impl ToString) -> Self {
        Self::Corrupt {
            path: path.to_string(),
            reason: reason.to_string(),
        }
    }
}
