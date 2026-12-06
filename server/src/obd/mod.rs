//! `sctl obd`: a vehicle's OBD-II read through a USB adapter the agent
//! drives itself (ADR-015, TRD-12).
//!
//! - [`guard`]: the allow-list, the only commands that can be written
//! - [`pids`]: what the answers mean

pub mod guard;
pub mod pids;
