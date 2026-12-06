//! `sctl obd`: a vehicle's OBD-II read through a USB adapter the agent
//! drives itself (ADR-015, TRD-12).
//!
//! - [`usbfs`]: the adapter found in sysfs and driven through usbfs ioctls
//! - [`ftdi`]: the adapter's USB serial chip
//! - [`elm`]: the ELM327 dialogue
//! - [`guard`]: the allow-list, the only commands that can be written
//! - [`pids`]: what the answers mean

pub mod elm;
pub mod ftdi;
pub mod guard;
pub mod pids;
pub mod usbfs;
