//! Shenandoah in all its modes, as in JDK 17 and 25. Line formats taken from logs, because
//! GCToolKit does not read them.

use super::{CollectorParser, count_unread, parse_kb, read_timed, split_group, split_heap};
use crate::line::{Line, parse_decimal, parse_digits};
use crate::model::{Event, Heap, Kind, LargeObject, Log, WorstPacing};

use std::collections::HashMap;
use std::collections::hash_map::{DefaultHasher, Entry};
use std::hash::{Hash, Hasher};

const DEGENERATED: &str = "Pause Degenerated GC";
const CLEANUP: &str = "Concurrent cleanup";
const ALLOCATION_FAILURE: &str = "Handle Allocation Failure";
/// The trigger of JDK 25 for a full GC that it has no name for.
const NAMELESS: &str = "GC request (unknown GCCause)";

/// Steps of a cycle that stop the application. In JDK 25, `Final Roots` is one beside it.
pub(super) const STEPS: [&str; 5] = [
    "Pause Init Mark",
    "Pause Final Mark",
    "Pause Init Update Refs",
    "Pause Final Update Refs",
    "Pause Final Roots",
];

/// How many cycles are followed. One of the old generation goes on while young ones come and go.
const MAX_CYCLES: usize = 8;

/// Whether only Shenandoah logs this, always with a GC id.
pub(super) fn is_own_event(msg: &str) -> bool {
    const OWN: [&str; 5] = [
        "Pause Init Mark",
        "Pause Init Update Refs",
        "Pause Final Update Refs",
        DEGENERATED,
        CLEANUP,
    ];
    OWN.iter().any(|start| msg.starts_with(start)) || is_upgrade(msg)
}

/// Whether this says, before the end of a degenerated GC, that it goes on as a full GC. Its last
/// line does not. JDK 17 logs one line or the other, depending on why, and JDK 25 yet another.
pub(crate) fn is_upgrade(msg: &str) -> bool {
    const WHY: [&str; 3] = [
        "Cannot finish degeneration, upgrading to Full GC",
        "Cancelling GC: Upgrade To Full GC",
        "Degenerated GC upgrading to Full GC",
    ];
    WHY.contains(&msg)
}

/// Turns the degenerated GC that ends here into the full GC that it became.
pub(crate) fn upgrade(event: &mut Event) -> bool {
    let is_degenerated = event.kind == Kind::Degenerated;
    if is_degenerated {
        event.kind = Kind::Full;
        event.name.push_str(" (Upgraded to Full GC)");
    }
    is_degenerated
}

/// The reason in `Trigger: Free (24M) is below minimum threshold (25M)`, or in
/// `Trigger (Young): ...` with several generations.
fn split_trigger(msg: &str) -> Option<&str> {
    let rest = msg.strip_prefix("Trigger")?;
    let rest = split_group(rest).map_or(rest, |(_, rest)| rest);
    rest.strip_prefix(": ")
}

/// Whether this says why the next collection starts. It has no GC id.
pub(crate) fn is_trigger(msg: &str) -> bool {
    split_trigger(msg).is_some()
}

/// Whether this says that the application stops now: in logs, only a degenerated or a full GC came
/// next. That memory ran out or that a cycle was cancelled does not say so, because the cycle may
/// still finish.
pub(crate) fn announces_stop(msg: &str) -> bool {
    split_trigger(msg) == Some(ALLOCATION_FAILURE)
}

/// Whether this says that a collection starts now that somebody asked for. The thread that logs it
/// is the one that announces stops, and it finishes one collection before the next. That is not so
/// for forecasts.
pub(crate) fn is_request(msg: &str) -> bool {
    split_trigger(msg).is_some_and(|why| why != ALLOCATION_FAILURE && Cause::of(why).is_need)
}

/// Why a collection started.
#[derive(Clone)]
struct Cause {
    name: String,
    /// Whether it can be why the application had to stop. A forecast only starts a cycle.
    is_need: bool,
}

impl Cause {
    fn of(trigger: &str) -> Self {
        let need = |name: &str| Cause {
            name: name.to_string(),
            is_need: true,
        };
        if trigger == ALLOCATION_FAILURE {
            return need("Allocation Failure");
        }
        if trigger.starts_with("Metadata GC Threshold") {
            return need("Metadata GC Threshold");
        }
        // `Explicit GC request (System.gc())`, or without the first word.
        if let Some((_, group)) = trigger.split_once("GC request ")
            && let Some((cause, _)) = split_group(group)
        {
            return need(cause);
        }
        const FORECASTS: [(&str, &str); 8] = [
            ("Free (", "Low free memory"),
            ("Learning ", "Learning"),
            ("Average GC time ", "Allocation rate"),
            ("Instantaneous ", "Allocation rate"),
            ("Time since last GC ", "Timer"),
            ("Old has overgrown", "Old generation growth"),
            ("Resume ", "Old generation marking"),
            ("Expedite ", "Mixed evacuation"),
        ];
        let known = FORECASTS
            .iter()
            .find(|(start, _)| trigger.starts_with(start));
        Cause {
            name: known.map_or("Other", |(_, name)| name).to_string(),
            is_need: false,
        }
    }
}

/// What is known of a collection until it ends.
struct Cycle {
    id: u64,
    cause: Option<Cause>,
    has_heap: bool,
    /// The garbage that it found, which is less than it frees if it copies the rest first.
    garbage_kb: Option<u64>,
    freed_kb: u64,
    copied_kb: u64,
}

/// Reads pauses, heaps, what started each collection, pacing, and what the application allocated.
#[derive(Default)]
pub(super) struct ShenandoahParser {
    /// The latest reason to start a collection, until one starts.
    trigger: Option<Cause>,
    /// The latest collections, newest last.
    cycles: Vec<Cycle>,
    newest_id: Option<u64>,
    /// Whether the first GC id was 0, so that the log has all of this JVM's collections.
    is_whole: bool,
    /// Memory in use after the last event with a heap.
    left_kb: Option<u64>,
    pacing: Pacing,
    failures: Failures,
}

/// What the log says about allocations that failed.
#[derive(Default)]
struct Failures {
    region_kb: Option<u64>,
    /// The latest one.
    latest: Option<Failure>,
    /// The one that the next degenerated or full GC is for.
    handled: Option<Failure>,
    /// Whether a trigger named no failure, which can come right after it from another thread.
    is_awaited: bool,
    /// The one that the event before was for.
    before: Option<Failure>,
}

#[derive(Clone, Copy)]
struct Failure {
    size_kb: u64,
    free: Free,
}

/// The free memory that an allocation did not find.
#[derive(Clone, Copy)]
enum Free {
    /// The log may still tell.
    Unknown,
    Known {
        all_kb: u64,
        largest_kb: u64,
    },
    /// The log did not tell until the GC began, as with `-Xlog:gc`.
    Unlogged,
    /// Memory was freed or taken before the log told.
    Lost,
}

impl Failures {
    /// Reads lines without a GC id.
    fn line(&mut self, msg: &str) {
        if let Some(trigger) = split_trigger(msg) {
            self.handled = match trigger {
                ALLOCATION_FAILURE => self.latest.take(),
                // The object that had no room did not get it from the GC before.
                NAMELESS => self.before.map(|failure| Failure {
                    free: Free::Lost,
                    ..failure
                }),
                _ => None,
            };
            self.is_awaited = trigger == ALLOCATION_FAILURE && self.handled.is_none();
        } else if let Some(size) = msg.strip_prefix("Heap Region Size: ") {
            self.region_kb = parse_kb(size);
        } else if let Some(size) = msg.strip_prefix("Failed to allocate ") {
            // Others are for small objects, which need little room.
            self.latest = size
                .strip_prefix("Shared, ")
                .and_then(parse_kb)
                .map(|size_kb| Failure {
                    size_kb,
                    free: Free::Unknown,
                });
            if std::mem::take(&mut self.is_awaited) {
                self.handled = self.latest.take();
            }
        } else if let Some(failure) = self.handled.as_mut().or(self.latest.as_mut())
            && matches!(failure.free, Free::Unknown)
            && let Some((all_kb, largest_kb)) = free_memory(msg)
        {
            failure.free = Free::Known { all_kb, largest_kb };
        }
    }

    /// Notes that a GC goes on, so that the log tells of its own changes from now on.
    fn collecting(&mut self) {
        self.is_awaited = false;
        if let Some(failure) = &mut self.handled
            && matches!(failure.free, Free::Unknown)
        {
            failure.free = Free::Unlogged;
        }
    }

    /// The large object that this degenerated or full GC came for.
    fn take(&mut self, heap: Option<Heap>) -> Option<LargeObject> {
        /// The smallest region, and how many a heap has at most.
        const MIN_REGION_KB: u64 = 256;
        const MAX_REGIONS: u64 = 2048;
        let failure = self.handled.take();
        self.before = failure;
        let Failure { size_kb, free } = failure?;
        let total_kb = heap.and_then(|heap| heap.total_kb);
        let region_kb = self.region_kb.unwrap_or_else(|| {
            total_kb.map_or(MIN_REGION_KB, |kb| (kb / MAX_REGIONS).max(MIN_REGION_KB))
        });
        let is_split = match free {
            Free::Known { all_kb, .. } if all_kb < size_kb => return None,
            Free::Known { largest_kb, .. } => largest_kb < size_kb,
            _ => {
                let used_kb = heap.map(|heap| heap.before_kb);
                let free_kb = total_kb
                    .zip(used_kb)
                    .map(|(all, used)| all.saturating_sub(used));
                if free_kb.is_some_and(|free_kb| free_kb < size_kb)
                    && matches!(free, Free::Unlogged)
                {
                    return None;
                }
                false
            }
        };
        (size_kb >= region_kb).then_some(LargeObject { size_kb, is_split })
    }

    /// Notes that the memory in use changed.
    fn changed(&mut self) {
        self.before = None;
        if let Some(failure) = &mut self.latest
            && matches!(failure.free, Free::Unknown)
        {
            failure.free = Free::Lost;
        }
    }
}

/// All free memory and its largest piece, from
/// `Free: 48896K, Max: 256K regular, 3072K humongous, Frag: ...`.
fn free_memory(msg: &str) -> Option<(u64, u64)> {
    let (all, rest) = msg.strip_prefix("Free: ")?.split_once(", Max: ")?;
    let (regular, rest) = rest.split_once(" regular, ")?;
    let (humongous, _) = rest.split_once(" humongous")?;
    let largest_kb = parse_kb(regular)?.max(parse_kb(humongous)?);
    Some((parse_kb(all)?, largest_kb))
}

/// Reads how long threads were slowed down. After each cycle, JDK 17 logs the time since the one
/// before it, and a table with a row for each thread. JDK 25 has no such table and logs the time
/// since the JVM started.
#[derive(Default)]
struct Pacing {
    last_us: Option<u64>,
    /// The time in the first row of a log that begins later than the JVM. It counts only if a table
    /// shows that it is that of one cycle.
    doubtful_us: u64,
    threads: Threads,
}

/// How long each thread was slowed down, by the tables of JDK 17.
#[derive(Default)]
struct Threads {
    /// By the hash of the name, so that long names take no memory.
    total_ms: HashMap<u64, f64>,
    /// The rows of the table that is being read, until its sums come.
    table: Option<HashMap<u64, f64>>,
    worst_ms: f64,
    period_ms: f64,
}

impl Threads {
    /// Reads a row such as `   15 of    28 ms ( 51.9%): Thread-0`.
    fn row(&mut self, msg: &str, out: &mut Log) {
        /// How many threads are followed. An application can have new ones in each cycle, so now and
        /// then only those are kept that waited longest until then. One table can have twice as many,
        /// and the rows after that are not read, so the worst thread can be missed.
        const MAX_THREADS: usize = 4096;
        let Some(table) = &mut self.table else {
            return;
        };
        let Some((period_ms, pct, name)) = thread_row(msg) else {
            return;
        };
        if name != "<total>" {
            // It is rounded less than the milliseconds.
            let ms = period_ms * pct / 100.0;
            let mut hasher = DefaultHasher::new();
            name.hash(&mut hasher);
            let is_full = table.len() == 2 * MAX_THREADS;
            match table.entry(hasher.finish()) {
                // Threads can have the same name. How long the one that waited least did is sure.
                Entry::Occupied(mut known) => *known.get_mut() = known.get().min(ms),
                Entry::Vacant(new) if !is_full => {
                    new.insert(ms);
                }
                Entry::Vacant(_) => {}
            }
            return;
        }
        self.period_ms += period_ms;
        for (name, ms) in self.table.take().unwrap_or_default() {
            let total_ms = self.total_ms.entry(name).or_default();
            *total_ms += ms;
            self.worst_ms = self.worst_ms.max(*total_ms);
        }
        if self.total_ms.len() > 2 * MAX_THREADS {
            let mut all: Vec<(u64, f64)> = self.total_ms.drain().collect();
            all.select_nth_unstable_by(MAX_THREADS, |a, b| b.1.total_cmp(&a.1));
            all.truncate(MAX_THREADS);
            self.total_ms.extend(all);
        }
        let worst = WorstPacing {
            run: out.runs,
            ms: self.worst_ms,
            period_ms: self.period_ms,
            run_s: None,
        };
        match out.worst_pacing.last_mut() {
            Some(known) if known.run == worst.run => *known = worst,
            _ => out.worst_pacing.push(worst),
        }
    }
}

/// The length of the period, the share of it that the thread waited, and the name.
fn thread_row(msg: &str) -> Option<(f64, f64, &str)> {
    let (_, rest) = msg.split_once(" of ")?;
    let (period_ms, rest) = rest.split_once(" ms (")?;
    let (pct, name) = rest.split_once("%): ")?;
    Some((
        parse_decimal(period_ms.trim_start())?,
        parse_decimal(pct.trim_start())?,
        name,
    ))
}

impl Pacing {
    /// Reads rows without a GC id. That of the whole run, `Pacing = 4.860 s ...`, is not read: in
    /// JDK 25 it is a sum of sums.
    fn row(&mut self, msg: &str, is_whole: bool, out: &mut Log) {
        let us = if msg == "Allocation pacing accrued:" {
            self.last_us = Some(0);
            self.threads.table = Some(HashMap::new());
            std::mem::take(&mut self.doubtful_us)
        } else if let Some(us) = msg
            .strip_prefix("Pacing ")
            .and_then(|rest| parse_digits(rest.strip_suffix(" us")?.trim_start()))
        {
            let last_us = self.last_us.replace(us).or(is_whole.then_some(0));
            self.doubtful_us = if last_us.is_none() { us } else { 0 };
            us.saturating_sub(last_us.unwrap_or(us))
        } else {
            self.threads.row(msg, out);
            return;
        };
        *out.pacing_ms.get_or_insert(0.0) += us as f64 / 1000.0;
    }
}

impl ShenandoahParser {
    /// Finds the collection, or begins it with the trigger that came right before. Anything later
    /// is not its own.
    fn cycle(&mut self, id: u64) -> &mut Cycle {
        if self.newest_id.is_none_or(|newest| id > newest) {
            self.is_whole |= self.newest_id.is_none() && id == 0;
            self.newest_id = Some(id);
        }
        // The newest is the last, and most lines are about it.
        let at = self.cycles.iter().rposition(|cycle| cycle.id == id);
        let at = at.unwrap_or_else(|| {
            if self.cycles.len() == MAX_CYCLES {
                self.cycles.remove(0);
            }
            self.cycles.push(Cycle {
                id,
                cause: self.trigger.take(),
                has_heap: false,
                garbage_kb: None,
                freed_kb: 0,
                copied_kb: 0,
            });
            self.cycles.len() - 1
        });
        &mut self.cycles[at]
    }

    fn event(&mut self, l: &Line, id: u64, out: &mut Log) {
        let is_pause = l.msg.starts_with("Pause");
        // Other steps beside the application are of no use, and have other names in each JDK.
        if !is_pause && !l.msg.starts_with(CLEANUP) {
            return;
        }
        let Some((text, duration_ms)) = read_timed(l, out) else {
            return;
        };
        let (name, heap) = split_heap(text);
        let kind = if name.starts_with(DEGENERATED) {
            Kind::Degenerated
        } else if name.starts_with("Pause Full") {
            Kind::Full
        } else if is_pause {
            Kind::OtherPause
        } else {
            Kind::Concurrent
        };
        let starts = [DEGENERATED, CLEANUP, "Pause Full"];
        let mut starts = starts.iter().chain(&STEPS);
        let is_known = starts.any(|start| name.strip_prefix(start).is_some_and(are_groups));
        if !is_known || (kind == Kind::Concurrent && heap.is_none()) {
            count_unread(out, l.msg);
            return;
        }
        let left_kb = self.left_kb;
        if let Some(heap) = heap {
            self.left_kb = Some(heap.after_kb);
        }
        let large_object = if matches!(kind, Kind::Full | Kind::Degenerated) {
            self.failures.take(heap)
        } else {
            self.failures.changed();
            None
        };
        let cycle = self.cycle(id);
        let must_be_need = matches!(kind, Kind::Full | Kind::Degenerated);
        let cause = cycle
            .cause
            .as_ref()
            .filter(|cause| cause.is_need || !must_be_need);
        let mut cause = cause.map(|cause| cause.name.clone());
        let mut allocated_kb = None;
        if let Some(heap) = heap {
            if kind == Kind::Concurrent {
                // A cycle can clean up twice, but is one collection, so only the first has a cause.
                cause = (!cycle.has_heap)
                    .then(|| cause.unwrap_or_else(|| "no cause logged".to_string()));
            }
            // What is moved takes new memory before the old one is free.
            let grown_kb = left_kb.map_or(0, |left| heap.before_kb.saturating_sub(left));
            cycle.freed_kb += heap.before_kb.saturating_sub(heap.after_kb);
            allocated_kb = if cycle.has_heap {
                cycle.garbage_kb.map(|garbage_kb| {
                    let copied_kb = cycle
                        .freed_kb
                        .saturating_sub(garbage_kb.saturating_add(cycle.copied_kb))
                        .min(grown_kb);
                    cycle.copied_kb += copied_kb;
                    grown_kb - copied_kb
                })
            } else {
                Some(grown_kb)
            };
            cycle.has_heap = true;
        }
        out.events.push(Event {
            run: out.runs,
            gc_id: l.gc_id,
            time: l.uptime.or(l.wall),
            kind,
            name: name.to_string(),
            cause,
            duration_ms,
            heap,
            old_generation: None,
            evacuation_failure: None,
            allocated_kb,
            large_object,
        });
    }
}

impl CollectorParser for ShenandoahParser {
    fn line(&mut self, l: &Line, out: &mut Log) {
        let Some(id) = l.gc_id else {
            self.failures.line(l.msg);
            if let Some(trigger) = split_trigger(l.msg) {
                // This one says nothing about why.
                if trigger == "GC start is already pending" {
                    return;
                }
                self.trigger = (trigger != NAMELESS).then(|| Cause::of(trigger));
            } else {
                self.pacing.row(l.msg, self.is_whole, out);
            }
            return;
        };
        self.failures.collecting();
        let cycle = self.cycle(id);
        if let Some(garbage_kb) = garbage_kb(l.msg) {
            let known = cycle.garbage_kb.get_or_insert(0);
            *known = known.saturating_add(garbage_kb);
        } else {
            self.event(l, id, out);
        }
    }
}

/// Reads `Collectable Garbage: 40M (90%), Immediate: ...`, and what a young collection frees of
/// the old generation: `Old-gen piggyback evac (2 regions, evacuating 137K, reclaiming: 371K)`.
fn garbage_kb(msg: &str) -> Option<u64> {
    let size = if let Some(rest) = msg.strip_prefix("Collectable Garbage: ") {
        // Another line about the old generation goes on with other words.
        rest.split_once(" (")?.0
    } else {
        let (_, rest) = msg.strip_prefix("Old-gen ")?.split_once("reclaiming: ")?;
        rest.strip_suffix(')')?
    };
    parse_kb(size)
}

/// Whether there is nothing but groups such as ` (Young) (unload classes)`.
fn are_groups(text: &str) -> bool {
    let mut rest = text;
    while let Some((_, after)) = split_group(rest) {
        rest = after;
    }
    rest.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_threads_do_not_fill_the_memory() {
        let mut threads = Threads::default();
        let mut out = crate::parse::parse(
            b"[0.1s][info][gc] Using Shenandoah\n[0.2s][info][gc] GC(0) Pause Init Mark 0.1ms\n"
                .as_slice(),
        )
        .unwrap();
        for id in 0..30 {
            threads.table = Some(HashMap::new());
            for n in 0..9000 {
                threads.row(&format!("5 of 10 ms ( 50.0%): t{id}-{n}"), &mut out);
            }
            threads.row("99 of 10 ms (990.0%): <total>", &mut out);
        }
        assert!(threads.total_ms.len() <= 16384);
        assert_eq!(out.worst_pacing.len(), 1);
    }
}
