//! Collector-neutral events that statistics and reports work on.

use std::fmt;

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Collector {
    G1,
    Parallel,
    Serial,
    Zgc,
    Shenandoah,
}

impl fmt::Display for Collector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Collector::G1 => "G1",
            Collector::Parallel => "Parallel",
            Collector::Serial => "Serial",
            Collector::Zgc => "ZGC",
            Collector::Shenandoah => "Shenandoah",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Young,
    Mixed,
    Full,
    Remark,
    Cleanup,
    OtherPause,
    Concurrent,
}

/// What `Event::time` counts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Clock {
    /// The start of the event's JVM run.
    Uptime,
    /// 1970-01-01 UTC.
    UnixTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Heap {
    pub before_kb: u64,
    pub after_kb: u64,
    pub total_kb: Option<u64>,
}

/// Why some objects stayed where they were in an evacuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvacuationFailure {
    /// No free memory to move them to, or no reason given, as before JDK 22.
    Space,
    /// Native code was using an object in their region.
    Pinned,
    Both,
}

/// One completed pause or concurrent cycle.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Event {
    /// Which JVM lifetime this belongs to, counted from 1. GC ids repeat between runs.
    pub run: u32,
    pub gc_id: Option<u64>,
    /// When it was logged, which is at its end, in seconds by `Log::clock`.
    pub time: Option<f64>,
    pub kind: Kind,
    /// The event without its cause, such as `Pause Young (Normal)`.
    pub name: String,
    pub cause: Option<String>,
    pub duration_ms: f64,
    pub heap: Option<Heap>,
    pub evacuation_failure: Option<EvacuationFailure>,
}

impl Event {
    pub fn is_pause(&self) -> bool {
        self.kind != Kind::Concurrent
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Safepoint {
    pub time: Option<f64>,
    pub reaching_ms: f64,
    pub total_ms: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Log {
    pub collector: Collector,
    pub jdk: Option<String>,
    pub runs: u32,
    /// Measured time of each run, summed: from its first timestamp, or the start of its first
    /// pause if that is earlier, to its last timestamp. `None` without timestamps.
    pub wall_s: Option<f64>,
    /// The clock of all event times. `None` if no event has one.
    pub clock: Option<Clock>,
    pub events: Vec<Event>,
    pub stalls: u64,
    pub safepoints: Vec<Safepoint>,
    /// Lines that look like a completed pause or concurrent phase but match no rule, and GC lines
    /// too long to read.
    pub unrecognized: u64,
    /// Doubts about the input, as plain sentences for the user.
    pub warnings: Vec<String>,
    /// `Heap Max Capacity` of each run, in order. `None` for a run that did not log it.
    pub max_heap_kb: Vec<Option<u64>>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Zip or UTF-16 input, with what to do about it.
    #[error("{0}")]
    Unreadable(String),
    #[error("the log is empty")]
    Empty,
    #[error("JDK 8 GC output found; JDK 9+ unified logging (-Xlog:gc*) is required")]
    LegacyFormat,
    #[error("no JVM GC logging found")]
    NotGcLog,
    #[error("unsupported collector: {0}")]
    UnsupportedCollector(String),
}
