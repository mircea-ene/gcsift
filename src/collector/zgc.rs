//! ZGC of one generation, as in JDK 17, and of two, as from JDK 21 on. Line formats ported from
//! GCToolKit's `ZGCPatterns` and `GenZPatterns`.

use super::{CollectorParser, count_unread, parse_kb, read_timed, split_group};
use crate::line::{Line, parse_decimal};
use crate::model::{Clock, Event, Heap, Kind, Log, StallTimes};

/// A cycle stops the application at these steps only, each for well below a millisecond.
pub(super) const PAUSES: [&str; 3] = ["Pause Mark Start", "Pause Mark End", "Pause Relocate Start"];

/// Whole cycles. The first is that of a single generation.
const CYCLES: [&str; 3] = ["Garbage Collection", "Minor Collection", "Major Collection"];

const ALLOCATION_STALL: &str = "Allocation Stall (";
const RELOCATION_STALL: &str = "Relocation Stall (";
const OUT_OF_MEMORY: &str = "Out Of Memory (";

/// How many cycles can have ended their tables, but not themselves. Only two run at a time.
const MAX_OPEN_CYCLES: usize = 4;

/// Whether this says that a thread had to wait or got no memory.
pub(crate) fn is_stall(msg: &str) -> bool {
    let starts = [ALLOCATION_STALL, RELOCATION_STALL, OUT_OF_MEMORY];
    starts.iter().any(|start| msg.starts_with(start))
}

/// Whether a line that is cut here may have gone on as a stall.
pub(crate) fn may_become_stall(msg: &str) -> bool {
    let starts = [ALLOCATION_STALL, RELOCATION_STALL];
    !msg.is_empty()
        && starts
            .iter()
            .any(|start| start.len() > msg.len() && start.starts_with(msg))
}

/// Splits a line about a whole cycle into its name and the rest, which begins with the cause.
fn split_cycle(msg: &str) -> Option<(&'static str, &str)> {
    CYCLES.iter().find_map(|name| {
        let rest = msg.strip_prefix(name)?;
        rest.starts_with(" (").then_some((*name, rest))
    })
}

pub(super) fn is_cycle(msg: &str) -> bool {
    split_cycle(msg).is_some()
}

/// Whether this is the one line of each cycle that comes in the order of the GC ids. A single
/// generation has one cycle after the other, and `-Xlog:gc` logs only their ends. With two
/// generations, minor collections start and end during a major one, so only the starts are in order.
pub(crate) fn is_cycle_in_order(msg: &str) -> bool {
    split_cycle(msg).is_some_and(|(name, rest)| {
        let is_start = split_group(rest).is_some_and(|(_, rest)| rest.is_empty());
        if name == CYCLES[0] {
            rest.contains("->")
        } else {
            is_start
        }
    })
}

/// Reads pauses, cycles, stalls, and what the application allocated.
#[derive(Default)]
pub(super) struct ZgcParser {
    /// Whether the statistics of the young generation that are being read have no live objects.
    has_no_live: bool,
    /// Memory in use at the start and end of the cycle, from the table that is being read.
    used: Option<(u64, u64)>,
    /// Memory in use at the end of the cycle before it.
    left_kb: Option<u64>,
    /// What was allocated since the last event with a cycle.
    allocated_kb: u64,
    /// Cycles with a table that have not ended yet.
    with_table: Vec<u64>,
}

impl ZgcParser {
    fn table(&mut self, l: &Line) {
        /// Columns of the table: mark start, mark end, relocate start, relocate end.
        const START: usize = 0;
        const END: usize = 3;
        /// Columns of the statistics of a generation.
        const MARKED: usize = 1;
        /// Columns of the table of ages.
        const LIVE: usize = 0;
        const GARBAGE: usize = 1;
        match l.generation {
            // Eden is what was allocated since the last time that the young generation was marked.
            // The table of allocations is no help: it counts pages that ZGC fills with survivors.
            Some('y' | 'Y') => {
                if l.msg == "Age Table:" {
                    self.found_table(l);
                } else if let Some(row) = l.msg.strip_prefix("Eden ") {
                    // A dash stands for nothing.
                    for size in [LIVE, GARBAGE].map(|at| column(row, at)) {
                        self.allocated_kb = self.allocated_kb.saturating_add(size.unwrap_or(0));
                    }
                } else if let Some(row) = l.msg.strip_prefix("Live: ") {
                    self.has_no_live = column(row, MARKED) == Some(0);
                } else if let Some(row) = l.msg.strip_prefix("Garbage: ")
                    // An empty generation has no table of ages.
                    && self.has_no_live
                    && column(row, MARKED) == Some(0)
                {
                    self.found_table(l);
                }
            }
            Some(_) => {}
            None => {
                if let Some(row) = l.msg.strip_prefix("Used: ") {
                    self.used = column(row, START).zip(column(row, END));
                } else if let Some(row) = l.msg.strip_prefix("Allocated: ")
                    // The first column is a dash.
                    && let Some(during_kb) = column(row, END)
                    && let Some((start_kb, end_kb)) = self.used.take()
                {
                    let left_kb = self.left_kb.replace(end_kb);
                    let before_kb = left_kb.map_or(0, |left| start_kb.saturating_sub(left));
                    for kb in [before_kb, during_kb] {
                        self.allocated_kb = self.allocated_kb.saturating_add(kb);
                    }
                    self.found_table(l);
                }
            }
        }
    }

    fn found_table(&mut self, l: &Line) {
        let Some(id) = l.gc_id.filter(|id| !self.with_table.contains(id)) else {
            return;
        };
        self.with_table.push(id);
        if self.with_table.len() > MAX_OPEN_CYCLES {
            self.with_table.remove(0);
        }
    }

    /// Reads the line of a cycle. The one at its start has no heap.
    fn cycle(&mut self, l: &Line, out: &mut Log) -> bool {
        let Some((name, rest)) = split_cycle(l.msg) else {
            return false;
        };
        out.stalls.are_logged = true;
        if let Some((cause, sizes)) = split_group(rest)
            && let Some((heap, duration_ms)) = sizes_and_duration(sizes)
        {
            let table = self.with_table.iter().position(|&id| Some(id) == l.gc_id);
            let allocated_kb = table.map(|at| {
                self.with_table.remove(at);
                std::mem::take(&mut self.allocated_kb)
            });
            out.events.push(Event {
                run: out.runs,
                gc_id: l.gc_id,
                time: l.uptime.or(l.wall),
                kind: Kind::Concurrent,
                name: name.to_string(),
                cause: Some(cause.to_string()),
                duration_ms,
                heap: Some(heap),
                old_generation: None,
                evacuation_failure: None,
                allocated_kb,
                large_object: None,
            });
        } else if rest.contains("->") && l.msg.ends_with([')', 's']) {
            count_unread(out, l.msg);
        }
        true
    }
}

impl CollectorParser for ZgcParser {
    fn line(&mut self, l: &Line, out: &mut Log) {
        if l.gc_id.is_none() {
            stall(l, out);
            return;
        }
        // Most lines are rows of tables, and most of the others are steps beside the application.
        if !l.msg.starts_with("Pause") {
            if !self.cycle(l, out) {
                self.table(l);
            }
            return;
        }
        let Some((name, duration_ms)) = read_timed(l, out) else {
            return;
        };
        // `Pause Mark Start (Major)` is that of a major collection.
        let is_known = PAUSES.iter().any(|pause| {
            name.strip_prefix(pause).is_some_and(|rest| {
                rest.is_empty() || split_group(rest).is_some_and(|(_, rest)| rest.is_empty())
            })
        });
        if !is_known {
            count_unread(out, l.msg);
            return;
        }
        out.events.push(Event {
            run: out.runs,
            gc_id: l.gc_id,
            time: l.uptime.or(l.wall),
            kind: Kind::OtherPause,
            name: name.to_string(),
            cause: None,
            duration_ms,
            heap: None,
            old_generation: None,
            evacuation_failure: None,
            allocated_kb: None,
            large_object: None,
        });
    }
}

/// Reads `Allocation Stall (main) 10.921ms`. Those of GC threads have a GC id, and are not read.
fn stall(l: &Line, out: &mut Log) {
    let msg = l.msg;
    let stalls = &mut out.stalls;
    let (kind, rest): (&mut StallTimes, &str) =
        if let Some(rest) = msg.strip_prefix(ALLOCATION_STALL) {
            (&mut stalls.allocation, rest)
        } else if let Some(rest) = msg.strip_prefix(RELOCATION_STALL) {
            (&mut stalls.relocation, rest)
        } else {
            if msg.starts_with(OUT_OF_MEMORY) {
                stalls.out_of_memory += 1;
                stalls.are_logged = true;
                out.may_have_gc = true;
            }
            return;
        };
    stalls.are_logged = true;
    out.may_have_gc = true;
    // The name of a thread can have parentheses too.
    let parts = rest.rsplit_once(") ");
    let read =
        parts.and_then(|(thread, ms)| Some((thread, parse_decimal(ms.strip_suffix("ms")?)?)));
    match read {
        // Not a thread of the application.
        Some(("VM Thread", _)) => {}
        Some((_, ms)) => {
            let uptime = l.uptime.map(|at| (Clock::Uptime, at));
            let end = uptime.or_else(|| Some((Clock::UnixTime, l.wall?)));
            kind.add(ms, end);
        }
        None => {
            stalls.unread += 1;
            out.unrecognized += 1;
        }
    }
}

/// Reads ` 256M(100%)->98M(38%) 0.002s`. JDK 17 does not log the time.
fn sizes_and_duration(text: &str) -> Option<(Heap, f64)> {
    let (sizes, duration_ms) = match text.trim().split_once(' ') {
        Some((sizes, secs)) => (sizes, parse_decimal(secs.strip_suffix('s')?)? * 1000.0),
        None => (text.trim(), 0.0),
    };
    let (before, after) = sizes.split_once("->")?;
    let used = |text: &str| parse_kb(text.strip_suffix("%)")?.split_once('(')?.0);
    let heap = Heap {
        before_kb: used(before)?,
        after_kb: used(after)?,
        total_kb: None,
    };
    Some((heap, duration_ms))
}

/// The size in one column of a table row such as `200M (78%)  256M (100%)  -`.
fn column(row: &str, at: usize) -> Option<u64> {
    let mut cells = row.split_whitespace().filter(|cell| !cell.starts_with('('));
    parse_kb(cells.nth(at)?.split('(').next()?)
}
