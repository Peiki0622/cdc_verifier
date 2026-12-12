//! Structural CDC & RDC analysis engine:
//! - Synchronizer scheme detectors and qualifier propagation (`sync_detect`)
//! - Parallel cross-domain rule engine `CDC-001..011`, `CDC-SDC`, `CDC-BBX` (`rules`)
//! - Reset-domain crossing engine `RDC-001..005` (`rdc`)
//! - Unified `CdcPlan` classifier (`classifier`)

pub mod classifier;
pub mod rdc;
pub mod rules;
pub mod sat_mask;
pub mod sync_detect;
