//! Integration tests against real Parquet files, Delta logs and stores.

mod catalog;
mod common;
mod correcting;
#[cfg(target_os = "linux")]
mod descriptors;
mod facts;
mod independent;
mod integrity;
mod loaded;
mod maintenance;
mod protecting;
mod proving;
mod publishing;
mod racing;
mod reading;
mod reconciling;
mod refreshing;
mod roles;
mod s3;
mod scanning;
mod types;
mod verifying;
mod writing;
