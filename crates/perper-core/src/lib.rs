//! Perper core: the pure-Rust contracts of a streaming framework in which
//! the same deterministic function runs over history, over live data and
//! embedded in a Rust program.
//!
//! The crate has no Python, cluster, table-format, async-runtime or network
//! dependency. It holds:
//!
//! - [`identity`]: canonical parameters, stream, computation, part and attempt identity;
//! - [`interval`]: ordered keys, intervals, coverage, offsets and split validation;
//! - [`graph`]: node declarations, graph validation and input planning;
//! - [`operator`]: the event-operator contract, step order and checkpoints;
//! - [`coordinator`]: the driver-side state machine for backfill parts;
//! - [`embedded`]: allocation-free execution inside a Rust program;
//! - [`rolling_sum`]: the reference stateful operator.

#![deny(unsafe_op_in_unsafe_fn)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects
    )
)]

pub mod coordinator;
pub mod embedded;
pub mod graph;
pub mod identity;
pub mod interval;
pub mod operator;
pub mod rolling_sum;
