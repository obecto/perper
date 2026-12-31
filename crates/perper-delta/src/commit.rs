//! One attempt to create one exact version of the Delta log.

use std::collections::HashMap;

use bytes::Bytes;
use deltalake::kernel::transaction::TransactionError;
use deltalake::kernel::{Action, CommitInfo};
use deltalake::logstore::{CommitOrBytes, LogStore};
use object_store::path::Path;
use perper_core::identity::LogicalStreamId;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::clock::Deadline;
use crate::error::{Error, Result};
use crate::lease::WriterLease;
use crate::storage::Storage;

/// How often a request with an unclear answer is repeated for one version.
const UNCLEAR_ATTEMPTS: usize = 4;

/// What became of the attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The version holds exactly these actions.
    Committed,
    /// Another transaction holds the version.
    VersionTaken,
}

/// The transaction that a coordinator wants to publish.
#[derive(Debug)]
pub(crate) struct Transaction {
    /// Unique for every attempt. The log entry and the lease carry it.
    pub id: Uuid,
    pub operation: &'static str,
    pub generation: u64,
    pub coordinator_id: String,
    /// Protects the files until the request is sent.
    pub writer: WriterLease,
    pub timestamp: i64,
    pub actions: Vec<Action>,
    /// By when the first request for the version has to be sent.
    pub deadline: Option<Deadline>,
}

/// The object of one log entry.
pub(crate) fn log_entry(storage: &Storage, stream: &LogicalStreamId, version: u64) -> Path {
    storage.table_object(stream, &format!("_delta_log/{version:020}.json"))
}

/// Makes sure that a version this process has read survives a loss of power.
/// Its entry may be gone when a checkpoint has replaced it.
pub(crate) async fn persist_version(
    storage: &Storage,
    stream: &LogicalStreamId,
    version: u64,
) -> Result<()> {
    match storage.persist([log_entry(storage, stream, version)]).await {
        Err(Error::LocalFile { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            Ok(())
        }
        result => result,
    }
}

impl Transaction {
    /// Publishes `version` with everything that has to happen around it.
    ///
    /// Before the request, the files of the transaction and the version it
    /// builds on are made durable, and the files are registered with a lease.
    /// The lease stays when the caller is cancelled or the outcome is unknown,
    /// so that `VACUUM` spares the files until the log has decided. The version
    /// itself is durable before this returns.
    pub(crate) async fn commit(
        &self,
        storage: &Storage,
        stream: &LogicalStreamId,
        version: u64,
    ) -> Result<Outcome> {
        let has_files = self.paths().next().is_some();
        let preparing = self.prepare(storage, stream, version);
        let prepared = match &self.deadline {
            Some(deadline) => deadline.bound(preparing).await,
            None => preparing.await,
        };
        if let Err(error) = prepared {
            if has_files {
                storage.forget_commit(stream, self.id);
            }
            return Err(error);
        }
        let log = storage.log_store(stream);
        let outcome = self.commit_at(log.as_ref(), version).await;
        if matches!(outcome, Err(Error::UnknownOutcome(_))) {
            return outcome;
        }
        if matches!(outcome, Ok(Outcome::Committed)) {
            let entry = log_entry(storage, stream, version);
            storage.persist([entry]).await.map_err(|error| {
                Error::UnknownOutcome(format!("version {version} may not be durable: {error}"))
            })?;
        }
        if has_files {
            storage.forget_commit(stream, self.id);
        }
        outcome
    }

    /// The files that the transaction adds.
    fn paths(&self) -> impl Iterator<Item = &String> {
        self.actions.iter().filter_map(|action| match action {
            Action::Add(add) => Some(&add.path),
            _ => None,
        })
    }

    /// Everything that has to be stored before the request.
    async fn prepare(
        &self,
        storage: &Storage,
        stream: &LogicalStreamId,
        version: u64,
    ) -> Result<()> {
        let objects = self.paths().map(|path| storage.table_object(stream, path));
        storage.persist(objects).await?;
        if let Some(previous) = version.checked_sub(1) {
            persist_version(storage, stream, previous).await?;
        }
        let paths: Vec<String> = self.paths().cloned().collect();
        if !paths.is_empty() {
            storage
                .register_commit(stream, self.id, version, paths)
                .await?;
        }
        Ok(())
    }

    fn encode(&self) -> Result<Bytes> {
        let info = Action::CommitInfo(CommitInfo {
            timestamp: Some(self.timestamp),
            operation: Some(self.operation.to_owned()),
            engine_info: Some(concat!("perper-delta/", env!("CARGO_PKG_VERSION")).to_owned()),
            info: HashMap::from([
                ("txnId".to_owned(), json!(self.id.to_string())),
                ("perperGeneration".to_owned(), json!(self.generation)),
                ("perperCoordinatorId".to_owned(), json!(self.coordinator_id)),
                ("perperWriterId".to_owned(), json!(self.writer.id())),
            ]),
            ..CommitInfo::default()
        });
        let mut lines = Vec::new();
        for action in std::iter::once(&info).chain(&self.actions) {
            serde_json::to_writer(&mut lines, action)?;
            lines.push(b'\n');
        }
        Ok(lines.into())
    }

    /// Tries to create `version` and nothing else.
    ///
    /// delta-rs would move a conflicting transaction to the next version by
    /// itself. That is wrong here: ownership and coverage were checked against
    /// `version - 1` (spec §5.2), so the caller has to check them again.
    ///
    /// When the answer is lost, the log decides. Repeating the same bytes for
    /// the same version is safe, because only one of the requests can create
    /// it. [`Error::UnknownOutcome`] remains when the log cannot be read or
    /// the store keeps failing; the request may still take effect later.
    ///
    /// The deadline and the lease of the writer are checked last, when only the
    /// request is left. The files are registered by then, so a `VACUUM` that
    /// takes the writer for expired after this check still spares them. A
    /// request that was sent in time may be repeated later, because the first
    /// one may have taken effect.
    async fn commit_at(&self, log: &dyn LogStore, version: u64) -> Result<Outcome> {
        let id = self.id;
        let bytes = self.encode()?;
        let mut last_error = String::new();
        if let Some(deadline) = &self.deadline {
            deadline.check()?;
        }
        self.writer.check()?;
        for _ in 0..UNCLEAR_ATTEMPTS {
            let entry = CommitOrBytes::LogBytes(bytes.clone());
            match log.write_commit_entry(version, entry, id).await {
                Ok(()) => return Ok(Outcome::Committed),
                Err(TransactionError::ObjectStore {
                    source:
                        source @ (object_store::Error::NotImplemented { .. }
                        | object_store::Error::NotSupported { .. }),
                }) => return Err(Error::NoConditionalPut(source.to_string())),
                // The client repeats requests by itself, so the existing
                // entry can be the result of our own lost request.
                Err(error) => last_error = error.to_string(),
            }
            match log.read_commit_entry(version).await {
                Ok(Some(entry)) if transaction_id(&entry) == Some(id) => {
                    return Ok(Outcome::Committed);
                }
                Ok(Some(_)) => return Ok(Outcome::VersionTaken),
                Ok(None) => {}
                Err(error) => last_error = format!("{last_error}; then {error}"),
            }
        }
        Err(Error::UnknownOutcome(format!(
            "version {version}: {last_error}"
        )))
    }
}

fn transaction_id(entry: &[u8]) -> Option<Uuid> {
    entry.split(|byte| *byte == b'\n').find_map(|line| {
        let action: Value = serde_json::from_slice(line).ok()?;
        Uuid::parse_str(action["commitInfo"]["txnId"].as_str()?).ok()
    })
}
