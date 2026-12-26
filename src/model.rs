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
    /// A cycle of Shenandoah that the application had to wait for, because memory ran out before the
    /// collector was done or could start.
    Degenerated,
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

/// The old generation after a pause of Parallel or Serial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OldGeneration {
    pub after_kb: u64,
    pub capacity_kb: u64,
    /// The size of the whole heap with both survivor spaces. `Heap::total_kb` has only one.
    pub committed_kb: u64,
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
    /// 0 for a cycle whose line has no length, as with ZGC on JDK 17.
    pub duration_ms: f64,
    pub heap: Option<Heap>,
    /// `None` if the log does not have it, as with `-Xlog:gc`, and for other collectors. Only
    /// findings use it, so it is not part of the JSON report.
    #[serde(skip)]
    pub old_generation: Option<OldGeneration>,
    pub evacuation_failure: Option<EvacuationFailure>,
    /// What the application allocated during this cycle or pause and since the one before it. Only
    /// for ZGC and Shenandoah, and `None` if the log does not have it, as with `-Xlog:gc`.
    #[serde(skip)]
    pub allocated_kb: Option<u64>,
    /// The large object that Shenandoah had no room for right before it stopped the application.
    #[serde(skip)]
    pub large_object: Option<LargeObject>,
}

/// An object that needs free memory in one piece, for which there was no room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LargeObject {
    pub size_kb: u64,
    /// Whether the log shows that enough memory was free, but not in one piece.
    pub is_split: bool,
}

/// How long the thread that pacing slowed down most had to wait in one run, at least.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorstPacing {
    pub run: u32,
    pub ms: f64,
    /// The time that the log looks at, which ends with the last collection.
    pub period_ms: f64,
    /// The run time of its JVM. `None` if the log does not tell.
    pub run_s: Option<f64>,
}

impl WorstPacing {
    /// The share of its JVM's run time. A log that begins late can look at more time than it covers.
    pub fn share_pct(&self) -> Option<f64> {
        let run_ms = (self.run_s? * 1000.0).max(self.period_ms);
        (run_ms > 0.0).then(|| (self.ms / run_ms * 100.0).min(100.0))
    }
}

impl Event {
    pub fn is_pause(&self) -> bool {
        self.kind != Kind::Concurrent
    }
}

/// Waits of single threads, while the others went on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct StallTimes {
    pub count: u64,
    pub total_ms: f64,
    pub max_ms: f64,
    /// `None` if one of them has no time, or if they do not have the same clock. The uptimes of
    /// several JVM runs are not told apart.
    #[serde(skip)]
    pub period: Option<Period>,
}

/// From the start of the first of some events to the end of the last one, in seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Period {
    pub clock: Clock,
    pub start: f64,
    pub end: f64,
}

impl StallTimes {
    /// Adds a wait of `ms` that ended at `end`.
    pub(crate) fn add(&mut self, ms: f64, end: Option<(Clock, f64)>) {
        let new = end.map(|(clock, end)| Period {
            clock,
            start: end - ms / 1000.0,
            end,
        });
        self.period = if self.count == 0 {
            new
        } else {
            let both = self.period.zip(new).filter(|(a, b)| a.clock == b.clock);
            both.map(|(a, b)| Period {
                clock: a.clock,
                start: a.start.min(b.start),
                end: a.end.max(b.end),
            })
        };
        self.count += 1;
        self.total_ms += ms;
        self.max_ms = self.max_ms.max(ms);
    }
}

/// How often application threads had to wait for ZGC, or got no memory from it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Stalls {
    /// Waits for free memory.
    pub allocation: StallTimes,
    /// Waits for an object that was being moved.
    pub relocation: StallTimes,
    /// Allocations that failed with an `OutOfMemoryError`.
    pub out_of_memory: u64,
    /// Lines that are cut off or have an unknown form.
    #[serde(skip)]
    pub unread: u64,
    /// Whether the log would show them. If not, their number says nothing.
    #[serde(skip)]
    pub are_logged: bool,
}

impl Stalls {
    pub fn count(&self) -> u64 {
        self.allocation.count + self.relocation.count
    }

    pub fn total_ms(&self) -> f64 {
        self.allocation.total_ms + self.relocation.total_ms
    }

    pub fn max_ms(&self) -> f64 {
        self.allocation.max_ms.max(self.relocation.max_ms)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Safepoint {
    pub time: Option<f64>,
    pub reaching_ms: f64,
    pub total_ms: f64,
}

/// Pauses of one JVM run that started and have no end in the log, so their length is not known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unfinished {
    pub run: u32,
    pub count: u64,
    /// The last of them, such as `Pause Full`, or `a pause` if the line does not tell.
    pub name: &'static str,
    /// Whether the log ends inside it.
    pub at_end: bool,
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
    pub stalls: Stalls,
    /// How long Shenandoah slowed down threads that allocate, added up over all of them, in
    /// milliseconds. `None` if the log does not have it.
    pub pacing_ms: Option<f64>,
    /// One for each run whose log tells the threads apart, in run order.
    pub worst_pacing: Vec<WorstPacing>,
    pub safepoints: Vec<Safepoint>,
    /// Lines that look like a completed pause or concurrent phase but match no rule, and GC lines
    /// too long to read.
    pub unrecognized: u64,
    /// Those of `unrecognized` that may be pauses: they look like one or are too long to read.
    pub unread_pauses: u64,
    /// In run order.
    pub unfinished: Vec<Unfinished>,
    /// Whether the lines of several JVMs are mixed in one stream, so that the runs cannot be
    /// told apart or timed. `runs` is then 1.
    pub mixed: bool,
    /// Whether the runs look out of order or mixed, too little to say which. `wall_s` is then
    /// `None`.
    pub times_unclear: bool,
    /// Whether compressed input stops too early, or a line stops before it says what it is about.
    pub cut_off: bool,
    /// Whether a file from the middle of a JVM run is surely missing.
    pub missing_file: bool,
    /// Whether a line has a GC id or the input is cut off. If not, there was no GC.
    pub may_have_gc: bool,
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
    #[error(
        "the log has more than 10 million GC events, safepoints or JVM runs, which is the limit; \
         pass fewer files or a shorter period"
    )]
    TooLong,
    #[error("the log is empty")]
    Empty,
    #[error("JDK 8 GC output found; JDK 9+ unified logging (-Xlog:gc*) is required")]
    LegacyFormat,
    #[error("no JVM GC logging found")]
    NotGcLog,
    /// Pauses that several collectors log alike.
    #[error(
        "cannot tell which collector wrote this log, because its first lines are missing; \
         add the first file of the log, or log with -Xlog:gc*"
    )]
    UnknownCollector,
    #[error("unsupported collector: {0}")]
    UnsupportedCollector(String),
}
