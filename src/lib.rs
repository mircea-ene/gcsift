//! The library behind the `gcsift` command.
//!
//! Only the command line and the JSON report are stable. Until version 1.0, any release can change
//! what this crate exports.

pub mod check;
mod collector;
pub mod compare;
pub mod findings;
mod input;
pub mod line;
pub mod model;
pub mod parse;
pub mod report;
mod room;
mod runs;
pub mod stats;
mod units;
