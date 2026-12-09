//! `cdc-verifier` — High-performance open-source EDA CDC/RDC verification engine.

#[cfg(not(target_os = "linux"))]
compile_error!(
    "cdc-verifier requires a Linux host (POSIX process groups, sched_setaffinity, and /proc session-tree reaping)."
);

pub mod config;
pub mod corpus;
pub mod dynamic;
pub mod eda;
pub mod formal;
pub mod ir;
pub mod model;
pub mod pipeline;
pub mod setup;
pub mod structural;
