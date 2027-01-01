//! The Python extension module `perper._core`.
//!
//! It adds no rules of its own: identity, ranges, coordination, operators and
//! durable history are those of `perper-core` and `perper-delta`. This crate
//! converts values, lets other Python threads run during long operations and
//! turns Rust futures into awaitables.
//!
//! Importing the module starts nothing. The runtime for storage operations is
//! created by the first operation that needs it.

#![deny(unsafe_code)]
#![deny(missing_docs)]

mod arrow_bridge;
mod coordinator;
mod delta;
mod errors;
mod identity;
mod interval;
mod operators;
mod runtime;
#[cfg(test)]
mod tests;

/// The compiled part of Perper.
#[pyo3::pymodule]
mod _core {
    use pyo3::prelude::*;

    #[pymodule_export]
    use crate::arrow_bridge::arrow_round_trip;
    #[pymodule_export]
    use crate::coordinator::{
        AcceptOutcome, Assignment, AttemptId, CancelOutcome, CommitOutcome, Coordinator,
        FailureOutcome, FileMeta, GenerationOutcome, LiveAssignmentTable, OperatorDescriptor,
        PartId, PartState, PendingPublication, PublicationId, ReconcileOutcome, Released,
        ReservationId, SplitOutcome, SplitRequest, StartState, StateContract, SubmitOutcome,
    };
    #[pymodule_export]
    use crate::delta::{
        ArtifactRef, Artifacts, BatchWriter, Catalog, CatalogRecovery, DatasetDescriptor,
        EditionRecord, History, Maintenance, MaintenanceReport, Measures, PartOutcome, PartRecord,
        PublishReport, Publisher, PublisherStats, ReaderPosition, RevisionRecord, RoleClaim, Scan,
        ScanBatch, Snapshot, Storage, StorageConfig, Submission, WriterLease, WriterStats,
        forget_loaded_versions, take_large_tables,
    };
    #[pymodule_export]
    use crate::identity::{
        LogicalStreamId, LogicalStreamSpec, ParamValue, PublishConfig, Quantity, computation_scope,
        normalize_params, params_digest,
    };
    #[pymodule_export]
    use crate::interval::{
        CoverageSet, Interval, OffsetSpec, default_split_range, validate_split_range,
    };
    #[pymodule_export]
    use crate::operators::RollingSum3;

    /// The folder inside a `cache_dir` where this package keeps its copies.
    #[pymodule_export]
    const CACHE_COPIES_FOLDER: &str = perper_delta::cache::COPIES_FOLDER;

    #[pymodule_init]
    fn init(module: &Bound<'_, PyModule>) -> PyResult<()> {
        crate::errors::register(module)
    }
}
