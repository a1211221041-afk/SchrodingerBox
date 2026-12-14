//! Native OS process telemetry and future managed-process primitives (M0-12+).
//!
//! Currently implements zero-subprocess Windows private working set sampling.

pub mod memory;

pub use memory::{ProcessMemorySample, sample_current_process_memory};
