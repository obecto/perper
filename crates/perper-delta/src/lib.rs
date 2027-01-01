//! Durable history of Perper on local disks and S3-compatible stores.
//!
//! The crate turns rows and proofs of completeness into Parquet files, and
//! publishes them together with their coverage in Delta Lake transactions
//! (specification §2.6, §2.7, §5 and §6.3).
//!
//! - [`config`] and [`storage`]: where tables, descriptors and artifacts live;
//! - [`writer`]: progressive Parquet files, submitted by size, time or end;
//! - [`publisher`]: the single, fenced owner of a table;
//! - [`terms`]: the roles and facts that a transaction depends on;
//! - [`revision`]: late rows and corrections of published intervals;
//! - [`reader`] and [`table`]: independent reads of any published version;
//! - [`catalog`]: finding datasets, and rebuilding the catalog from tables;
//! - [`artifacts`]: verified external objects that parts refer to;
//! - [`maintenance`]: merging of small files and safe cleaning up;
//! - [`lease`]: what cleaning up must spare, visible to every process;
//! - [`loaded`]: the versions a process has loaded, so that it reads their log once;
//! - [`cache`]: complete local copies of immutable objects.
//!
//! The core crate stays free of all storage dependencies; they enter here.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod artifacts;
pub mod cache;
pub mod catalog;
pub mod clock;
pub mod codec;
mod commit;
pub mod config;
mod disk;
pub mod error;
mod file_index;
pub mod files;
mod filter;
pub mod lease;
pub mod loaded;
pub mod maintenance;
mod proof;
pub mod publisher;
pub mod reader;
mod receipts;
pub mod revision;
pub mod rows;
pub mod schema;
pub mod service;
pub mod storage;
pub mod table;
pub mod terms;
pub mod writer;

pub use error::{Error, Result};
