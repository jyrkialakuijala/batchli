//! The rules of Batchli. Everything here is a pure function of its input: no clock, files, threads or system calls.
//! Times are seconds since 1970 (UTC) as `f64`, memory is in bytes.
#![forbid(unsafe_code)]

pub mod arguments;
pub mod digest;
pub mod estimate;
pub mod event;
pub mod hash;
pub mod items;
pub mod message;
pub mod outcome;
pub mod random;
pub mod report;
pub mod schedule;
pub mod state;
pub mod units;
