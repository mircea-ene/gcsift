//! Names likely problems in plain words, with the numbers behind them and what to try.

use serde::Serialize;

use std::collections::{BTreeMap, HashMap};

use crate::line::format_utc;
use crate::model::{
    Clock, Collector, EvacuationFailure, Event, Heap, Kind, LargeObject, Log, Period, StallTimes,
};
use crate::room::{Basis, Limit, OldRemainder, SmallHeap, old_generations, small_heaps};
use crate::stats::{Pacing, Summary};
use crate::units::{
    count, millis, percent_down, share_of_its_run_time, share_of_run_time, size, span,
};

const MIN_THROUGHPUT_PCT: f64 = 95.0;
/// Of the heap or the old generation, after a full GC.
const NEARLY_FULL_PCT: f64 = 80.0;
const MAX_REACHING_MS: f64 = 100.0;
const HUMONGOUS: &str = "G1 Humongous Allocation";
const METASPACE_LAST_RESORT: &str = "Metadata GC Clear Soft References";
const METASPACE_LIMIT: &str =
    " The metaspace limit was reached, so OutOfMemoryError: Metaspace may follow.";
const METASPACE_ADVICE: &str = "Raise -XX:MaxMetaspaceSize, or -XX:CompressedClassSpaceSize if \
     the class space is what is full. If metaspace keeps growing, look for a class loader leak.";
const LARGE_OBJECT_ADVICE: &str = "Use fewer or smaller large objects, such as long arrays, because \
     each needs free memory in one piece. Or raise -Xmx.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Critical,
    Warning,
    Info,
}

/// A diagnosis. The texts can quote the log, so they are as untrusted as the log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub severity: Severity,
    pub title: String,
    pub evidence: String,
    pub advice: String,
}

/// The findings for a log and its summary, most severe first.
pub fn find(log: &Log, s: &Summary) -> Vec<Finding> {
    // Either says that live data takes too much room; the old generation is only a part.
    let after_full_gc = heap_after_full_gc(log).or_else(|| old_generation_after_full_gc(log));
    let is_nearly_full = after_full_gc.is_some();
    let throughput = throughput(log, s, is_nearly_full);
    let known = Known {
        is_nearly_full,
        is_slow: throughput.is_some(),
    };
    let mut found = full_gcs(log, s, known);
    let others = [
        after_full_gc,
        degenerated_gcs(log, s),
        full_metaspace(log),
        lack_of_space(log),
        pinned_regions(log),
        humongous_allocations(log),
        throughput,
        time_to_safepoint(log),
        out_of_memory(log),
        allocation_stalls(log, s),
        relocation_stalls(log, s),
        pacing(s),
        requested_cycles(log),
        unrecognized(s),
    ];
    found.extend(others.into_iter().flatten());
    found.sort_by_key(|f| f.severity);
    found
}

/// What other findings say already.
#[derive(Clone, Copy)]
struct Known {
    /// That live data nearly fills the heap or the old generation.
    is_nearly_full: bool,
    /// That throughput is low.
    is_slow: bool,
}

/// What made the JVM collect, as far as the advice differs.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Reason {
    /// Everything that is not one of the others, because it is the one to worry about.
    Heap,
    Metaspace,
    SystemGc,
    Tool,
    /// The user asked for collections at an interval.
    Timer,
}

impl Reason {
    fn of(event: &Event) -> Self {
        match event.cause.as_deref() {
            Some("System.gc()") => Reason::SystemGc,
            Some("Metadata GC Threshold" | METASPACE_LAST_RESORT) => Reason::Metaspace,
            Some(
                "Diagnostic Command"
                | "Heap Dump Initiated GC"
                | "Heap Inspection Initiated GC"
                | "JvmtiEnv ForceGarbageCollection",
            ) => Reason::Tool,
            Some("G1 Periodic Collection") => Reason::Timer,
            _ => Reason::Heap,
        }
    }
}

/// One finding for each reason, or two if some came while the heap could still grow.
fn full_gcs(log: &Log, s: &Summary, known: Known) -> Vec<Finding> {
    let mut found: Vec<Finding> = [
        Reason::Heap,
        Reason::Metaspace,
        Reason::SystemGc,
        Reason::Tool,
        Reason::Timer,
    ]
    .into_iter()
    .filter(|&reason| reason != Reason::Heap || !has_ordinary_full_gcs(log.collector))
    .filter_map(|reason| {
        let events: Vec<&Event> = full_pauses(log)
            .filter(|e| Reason::of(e) == reason)
            .collect();
        (!events.is_empty()).then(|| full_gcs_for(reason, &events, log, s))
    })
    .collect();
    if has_ordinary_full_gcs(log.collector) {
        found.extend(ordinary_full_gcs(log, s, known));
    }
    found
}

/// The full GCs of Parallel and Serial for lack of room in the old generation.
fn ordinary_full_gcs(log: &Log, s: &Summary, known: Known) -> Vec<Finding> {
    let with_heaps = log.events.iter().zip(small_heaps(log));
    let all: Vec<(&Event, Option<SmallHeap>)> = with_heaps
        .filter(|(e, _)| e.kind == Kind::Full && Reason::of(e) == Reason::Heap)
        .collect();
    let small: Vec<(&Event, SmallHeap)> = all
        .iter()
        .filter_map(|&(e, heap)| Some((e, heap?)))
        .collect();
    // A small heap in which they pile up is not growing, whatever keeps it small. The JVM hardly
    // runs, as in a heap that has its size, so these count with the others.
    let stuck = worst_pile_up(&events_of(&small)).map(|_| heap_sizes(&small, all.len()));
    let others: Vec<&Event> = all
        .iter()
        .filter(|(_, heap)| stuck.is_some() || heap.is_none())
        .map(|&(e, _)| e)
        .collect();
    let of_others = || old_collections(&others, stuck.as_deref(), log, s, known);
    let found = [
        (!small.is_empty() && stuck.is_none()).then(|| collections_of_small_heaps(&small, log, s)),
        (!others.is_empty()).then(of_others),
    ];
    found.into_iter().flatten().collect()
}

fn events_of<'a>(small: &[(&'a Event, SmallHeap)]) -> Vec<&'a Event> {
    small.iter().map(|&(event, _)| event).collect()
}

/// ` The heap had at most 100 MB of its maximum of 1 GB then.`, for the largest of these heaps.
/// `all` is the number of full GCs that the text around it speaks of.
fn heap_sizes(small: &[(&Event, SmallHeap)], all: usize) -> String {
    let Some((_, heap)) = small.iter().max_by_key(|(_, heap)| heap.kb) else {
        return String::new();
    };
    let at_most = if small.len() == 1 { "" } else { "at most " };
    let when = if small.len() == all {
        "then".to_string()
    } else {
        format!("in {} of them", small.len())
    };
    match heap.limit {
        Limit::Maximum(kb) => format!(
            " The heap had {at_most}{} of its maximum of {} {when}.",
            size(heap.kb),
            size(kb)
        ),
        Limit::Seen(kb) => format!(
            " The heap had {at_most}{} {when}, and {} at another time.",
            size(heap.kb),
            size(kb)
        ),
    }
}

fn full_pauses(log: &Log) -> impl Iterator<Item = &Event> {
    log.events.iter().filter(|e| e.kind == Kind::Full)
}

/// Whether full GCs are how the collector cleans its old generation. The others do that while the
/// application runs, so for them a full GC for lack of room is a failure.
fn has_ordinary_full_gcs(collector: Collector) -> bool {
    matches!(collector, Collector::Parallel | Collector::Serial)
}

fn full_gcs_for(reason: Reason, events: &[&Event], log: &Log, s: &Summary) -> Finding {
    let number = count(events.len(), "full GC");
    let mut evidence = length(events);
    if reason != Reason::SystemGc {
        // For that, the title says it already.
        evidence.push_str(&format!(" {}", causes(events)));
    }
    let large_objects = large_objects(events);
    if let Some(large_objects) = &large_objects {
        evidence.push_str(&format!(" {large_objects}"));
    }
    let (severity, title, advice) = match reason {
        Reason::Heap => (
            Severity::Critical,
            format!("{number} stopped the application"),
            match log.collector {
                Collector::G1 => {
                    "Raise -Xmx, or start marking earlier with -XX:-G1UseAdaptiveIHOP and a \
                     lower -XX:InitiatingHeapOccupancyPercent (default 45)."
                }
                Collector::Shenandoah if large_objects.is_some() => LARGE_OBJECT_ADVICE,
                Collector::Shenandoah if !is_passive(log) => {
                    "Raise -Xmx. If CPU time is left, more -XX:ConcGCThreads let Shenandoah free \
                     memory before it runs out."
                }
                _ => "Raise -Xmx, or reduce how much the application keeps in memory.",
            },
        ),
        Reason::Metaspace => return metaspace_gcs(events, evidence, log, s),
        Reason::SystemGc => (
            Severity::Info,
            format!("{number} requested by System.gc()"),
            match log.collector {
                Collector::G1 => {
                    "Find the caller, or use -XX:+ExplicitGCInvokesConcurrent to collect without \
                     a long pause."
                }
                Collector::Shenandoah => {
                    "Find the caller, or use -XX:+ExplicitGCInvokesConcurrent to collect without \
                     a long pause, which does not work in passive mode."
                }
                _ => "Find the caller and check whether it needs a full GC.",
            },
        ),
        Reason::Tool => (
            Severity::Info,
            format!("{number} requested from outside"),
            "A tool such as jcmd, jmap or a profiler asked for it. If you did not expect this, \
             check scripts and monitoring agents.",
        ),
        Reason::Timer => (
            Severity::Info,
            format!("{number} started by a timer"),
            "-XX:G1PeriodicGCInterval asks for these. Raise it, or remove \
             -XX:-G1PeriodicGCInvokesConcurrent to collect without a long pause.",
        ),
    };
    Finding {
        severity,
        title,
        evidence,
        advice: advice.to_string(),
    }
}

/// Cycles of Shenandoah that the application had to wait for.
fn degenerated_gcs(log: &Log, s: &Summary) -> Option<Finding> {
    /// Longer than what anyone expects of a collector that works beside the application.
    const LONG_MS: f64 = 100.0;
    let events: Vec<&Event> = log
        .events
        .iter()
        .filter(|e| e.kind == Kind::Degenerated)
        .collect();
    if events.is_empty() {
        return None;
    }
    let is_passive = is_passive(log);
    let cost = Cost::of(&events, log, s);
    let cycles: usize = s.cycles.iter().map(|(_, number)| number).sum();
    let collections = cycles + events.len() + s.full_gcs;
    let are_many = events.len() * 10 >= collections;
    let severity = match cost.level {
        Level::Stalled => Severity::Critical,
        Level::Often | Level::Long => Severity::Warning,
        Level::Ordinary if is_passive => Severity::Info,
        Level::Ordinary if are_many || longest_ms(&events) >= LONG_MS => Severity::Warning,
        Level::Ordinary => Severity::Info,
    };
    let number = count(events.len(), "degenerated GC");
    let mut length = format!("{}{}", length(&events), cost.evidence);
    let large_objects = large_objects(&events);
    if let Some(large_objects) = &large_objects {
        length.push_str(&format!(" {large_objects}"));
    }
    let (title, evidence, advice) = if is_passive {
        (
            format!("{number} stopped the application"),
            format!(
                "No collection in this log ran beside the application, as in passive mode. {length}"
            ),
            "Passive mode always stops the application, and is meant for tests. If you set it, \
             remove -XX:ShenandoahGCMode=passive. If not, raise -Xmx.",
        )
    } else if large_objects.is_some() {
        (
            number,
            format!(
                "In {} of {}, the application had to wait for Shenandoah. {length}",
                events.len(),
                count(collections, "collection"),
            ),
            LARGE_OBJECT_ADVICE,
        )
    } else {
        (
            number,
            format!(
                "In {} of {}, memory ran out before Shenandoah was done or could start, so \
                 the application had to wait for it. {length}",
                events.len(),
                count(collections, "collection"),
            ),
            if severity == Severity::Info {
                "They are short and a small part of the collections. If they become more, raise -Xmx."
            } else {
                "Raise -Xmx. If CPU time is left, more -XX:ConcGCThreads free memory faster. To \
                 start collections earlier, raise -XX:ShenandoahMinFreeThreshold (default 10), \
                 which needs -XX:+UnlockExperimentalVMOptions."
            },
        )
    };
    Some(Finding {
        severity,
        title,
        evidence,
        advice: advice.to_string(),
    })
}

/// Says that most of these GCs came for large objects, if so. Then more free memory or an earlier
/// start of the collections helps less than for others.
fn large_objects(events: &[&Event]) -> Option<String> {
    let objects: Vec<LargeObject> = events.iter().filter_map(|e| e.large_object).collect();
    let largest_kb = objects.iter().map(|object| object.size_kb).max()?;
    if objects.len() * 2 < events.len() {
        return None;
    }
    let largest = size(largest_kb);
    let split = objects.iter().filter(|object| object.is_split).count();
    const SPLIT: &str = "enough memory was free, but not in one piece.";
    Some(if events.len() == 1 {
        let split = if split > 0 {
            format!(" At that time, {SPLIT}")
        } else {
            String::new()
        };
        format!("It came after there was no room for a large object of {largest}.{split}")
    } else {
        let split = if split > 0 {
            format!(" In {split} of these cases, {SPLIT}")
        } else {
            String::new()
        };
        format!(
            "{} of them came after there was no room for a large object, the largest of \
             {largest}.{split}",
            objects.len()
        )
    })
}

/// Whether nothing in a log of Shenandoah ran beside the application, as in its passive mode.
fn is_passive(log: &Log) -> bool {
    // Other places are steps of a cycle, so one was running.
    let has_no_cycle = |e: &Event| match e.kind {
        Kind::Degenerated => e.name.contains("(Outside of Cycle)"),
        Kind::Full => true,
        _ => false,
    };
    log.collector == Collector::Shenandoah && log.events.iter().all(has_no_cycle)
}

/// `It took 1.000 ms.`
fn length(events: &[&Event]) -> String {
    let total = total_ms(events);
    if events.len() == 1 {
        format!("It took {}.", millis(total))
    } else {
        format!(
            "They took {} in total, the longest {}.",
            millis(total),
            millis(longest_ms(events))
        )
    }
}

fn total_ms(events: &[&Event]) -> f64 {
    events.iter().map(|e| e.duration_ms).sum()
}

fn longest_ms(events: &[&Event]) -> f64 {
    events.iter().map(|e| e.duration_ms).fold(0.0, f64::max)
}

fn metaspace_gcs(events: &[&Event], mut evidence: String, log: &Log, s: &Summary) -> Finding {
    /// Without a limit, a full GC comes each time metaspace has grown by two thirds from 21 MB,
    /// so an application that only starts would have about 800 MB of classes at this number.
    const MANY: usize = 8;

    let mut per_run: HashMap<u32, usize> = HashMap::new();
    for event in events {
        *per_run.entry(event.run).or_default() += 1;
    }
    let most = per_run.into_values().max().unwrap_or(0);
    let is_last_resort = events
        .iter()
        .any(|e| e.cause.as_deref() == Some(METASPACE_LAST_RESORT));
    let mut severity = Severity::Info;
    // The other collectors grow metaspace without a full GC until they reach the limit.
    let is_ordinary = has_ordinary_full_gcs(log.collector);
    if is_ordinary {
        let cost = Cost::of(events, log, s);
        evidence.push_str(&cost.evidence);
        severity = match cost.level {
            Level::Stalled => Severity::Critical,
            Level::Often | Level::Long => Severity::Warning,
            Level::Ordinary => Severity::Info,
        };
    }
    let advice = if is_last_resort || !is_ordinary {
        evidence.push_str(METASPACE_LIMIT);
        severity = if is_last_resort || most > 1 {
            Severity::Critical
        } else {
            Severity::Warning
        };
        METASPACE_ADVICE
    } else if most >= MANY && !log.mixed {
        severity = severity.min(Severity::Warning);
        "Look for code that keeps loading classes, such as generated proxies or scripts, or \
         for a class loader leak. If it is only a big start, raise -XX:MetaspaceSize."
    } else if severity < Severity::Info {
        "Raise -XX:MetaspaceSize above what the application needs, and -XX:MaxMetaspaceSize if \
         it is set. If metaspace keeps growing, look for a class loader leak."
    } else {
        "A few during startup are normal. To avoid them, raise -XX:MetaspaceSize, and \
         -XX:MaxMetaspaceSize if it is set. If they go on, look for a class loader leak."
    };
    Finding {
        severity,
        title: format!("{} to free metaspace", count(events.len(), "full GC")),
        evidence,
        advice: advice.to_string(),
    }
}

/// How much time full GCs of Parallel or Serial take from the application.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    /// The application hardly runs.
    Stalled,
    Often,
    /// Rare, but one is long.
    Long,
    Ordinary,
}

struct Cost {
    level: Level,
    /// The numbers behind it, to add to other evidence.
    evidence: String,
}

impl Cost {
    /// They are ordinary for these collectors, so what counts is their time.
    fn of(events: &[&Event], log: &Log, s: &Summary) -> Self {
        const MAX_ORDINARY_PCT: f64 = 100.0 - MIN_THROUGHPUT_PCT;
        const MAX_TOLERABLE_PCT: f64 = 25.0;
        const MAX_ORDINARY_MS: f64 = 1000.0;
        /// The share of a shorter time says little about how the application runs.
        const MIN_RUN_TIME_S: f64 = 1.0;

        let mut evidence = String::new();
        // Without a throughput, the run time says nothing.
        let run_time_s = s.wall_s.filter(|_| s.throughput_pct.is_some());
        let share = run_time_s.map(|run_time_s| total_ms(events) / 10.0 / run_time_s);
        if let Some(share) = share {
            evidence.push_str(&if share < 0.1 {
                " That is less than 0.1% of run time.".to_string()
            } else {
                format!(" That is {share:.1}% of run time.")
            });
        }
        let pile_up = if log.mixed {
            None
        } else {
            worst_pile_up(events)
        };
        if let Some(share) = pile_up {
            evidence.push_str(&format!(
                " At worst, {PILE_UP} in a row took {share:.1}% of the time they came in."
            ));
        }
        let is_over = |limit: f64| share.is_some_and(|share| share > limit + 1e-9);
        let is_enough_to_judge =
            events.len() >= PILE_UP && run_time_s.is_some_and(|s| s >= MIN_RUN_TIME_S);
        let level = if pile_up.is_some() || (is_enough_to_judge && is_over(MAX_TOLERABLE_PCT)) {
            Level::Stalled
        } else if is_over(MAX_ORDINARY_PCT) {
            Level::Often
        } else if longest_ms(events) >= MAX_ORDINARY_MS {
            Level::Long
        } else {
            Level::Ordinary
        };
        Cost { level, evidence }
    }
}

/// Full GCs that came because the heap had not grown yet.
fn collections_of_small_heaps(small: &[(&Event, SmallHeap)], log: &Log, s: &Summary) -> Finding {
    let events = events_of(small);
    let cost = Cost::of(&events, log, s);
    let evidence = format!(
        "{} {}{}{}",
        length(&events),
        causes(&events),
        cost.evidence,
        heap_sizes(small, small.len())
    );
    let (severity, advice) = if cost.level == Level::Ordinary {
        (
            Severity::Info,
            "This is normal while a heap grows. To avoid it, raise -Xms, up to the value of -Xmx.",
        )
    } else {
        (
            Severity::Warning,
            "Start with a larger heap: raise -Xms, up to the value of -Xmx.",
        )
    };
    Finding {
        severity,
        title: format!(
            "{} while the heap could still grow",
            count(events.len(), "full GC")
        ),
        evidence,
        advice: advice.to_string(),
    }
}

/// Full GCs for lack of room in the old generation of a heap that had its size. `stuck` has the
/// sizes of a small heap in which some of them piled up.
fn old_collections(
    events: &[&Event],
    stuck: Option<&str>,
    log: &Log,
    s: &Summary,
    known: Known,
) -> Finding {
    let is_one = events.len() == 1;
    let number = count(events.len(), "full GC");
    let cost = Cost::of(events, log, s);
    let mut evidence = format!("{} {}{}", length(events), causes(events), cost.evidence);
    let row = longest_row(events, log);
    if row >= PILE_UP {
        evidence.push_str(&format!(
            " Up to {row} came in a row, with no young GC in between that freed memory."
        ));
    }
    let collections = log.events.iter().filter(|e| is_collection(e)).count();
    let are_most = s.throughput_pct.is_none() && !is_one && events.len() * 2 >= collections;
    let is_row = (row >= PILE_UP || are_most) && !known.is_nearly_full;
    // How full the last of them left the old generation, if that is no reason for the next one.
    let has_room = events
        .last()
        .and_then(|e| e.old_generation)
        .and_then(|old| {
            let percent = 100.0 * old.after_kb as f64 / old.capacity_kb as f64;
            (percent <= NEARLY_FULL_PCT).then_some(percent)
        });
    if let Some(percent) = has_room.filter(|_| is_row) {
        evidence.push_str(&format!(
            " The last one left the old generation {percent:.1}% full."
        ));
    }
    let (severity, title, advice) = if cost.level == Level::Stalled || stuck.is_some() {
        (
            Severity::Critical,
            format!("{number} left the application little time to run"),
            // The log does not show whether the JVM could not grow that heap, or only did not.
            if let Some(sizes) = stuck.filter(|_| !known.is_nearly_full) {
                evidence.push_str(&format!(
                    "{sizes} The JVM did not make room by growing it while they piled up."
                ));
                if let Some(old) = events.last().and_then(|e| e.old_generation) {
                    evidence.push_str(&format!(
                        " The last one left {} in an old generation of {}.",
                        size(old.after_kb),
                        size(old.capacity_kb)
                    ));
                }
                "Start with a larger heap: raise -Xms, up to the value of -Xmx. If full GCs still \
                 pile up then, the heap is too small for what the application keeps in memory: \
                 raise -Xmx, or look for a leak in a heap dump."
            } else {
                "The heap is too small for what the application keeps in memory. Raise -Xmx, or \
                 look for a leak in a heap dump."
            },
        )
    } else if cost.level == Level::Often {
        (
            Severity::Warning,
            format!("{number} cost the application much time"),
            if is_one {
                "Raise -Xmx, or reduce how much the application keeps in memory."
            } else {
                "Raise -Xmx so that they come less often, or reduce how much the application \
                 keeps in memory."
            },
        )
    } else if is_row && has_room.is_none() {
        (
            Severity::Warning,
            format!("{number} in {}", count(collections, "collection")),
            "The old generation is full, gets objects too large for the young one, or has less \
             room than the JVM expects the next young GC to need. Raise -Xmx. If the heap in use \
             after full GCs keeps growing, look for a leak in a heap dump.",
        )
    } else if cost.level == Level::Long {
        let longest = millis(longest_ms(events));
        (
            Severity::Warning,
            if is_one {
                format!("{number} took {longest}")
            } else {
                format!("{number}, the longest {longest}")
            },
            if is_one {
                "Its length depends on how much the application keeps in memory. A larger -Xmx \
                 only puts off the next one. To avoid such pauses, use a collector that works \
                 while the application runs."
            } else {
                "Their length depends on how much the application keeps in memory. Raise -Xmx so \
                 that they come less often. To avoid such pauses, use a collector that works \
                 while the application runs."
            },
        )
    } else if is_row {
        (
            Severity::Info,
            format!("{number} in {}", count(collections, "collection")),
            if known.is_slow {
                "This usually means that the old generation has less room than the JVM expects the \
                 next young GC to need, or gets objects too large for the young one. A larger \
                 -Xmx makes such full GCs rarer."
            } else {
                "This usually means that the old generation has less room than the JVM expects the \
                 next young GC to need, or gets objects too large for the young one. A larger \
                 -Xmx makes such full GCs rarer. Nothing to do if these pauses are short enough."
            },
        )
    } else {
        (
            Severity::Info,
            format!("{number} to clean the old generation"),
            if known.is_nearly_full || known.is_slow {
                "This collector always cleans it that way. See the other findings for what to \
                 change."
            } else if is_one {
                "This collector always cleans it that way. Nothing to do if this pause is short \
                 enough."
            } else {
                "This collector always cleans it that way. Nothing to do if these pauses are \
                 short enough."
            },
        )
    };
    Finding {
        severity,
        title,
        evidence,
        advice: advice.to_string(),
    }
}

/// How many of these full GCs came one after the other in a run. Young GCs that freed nothing do
/// not count: Serial tries one before a full GC.
fn longest_row(full_gcs: &[&Event], log: &Log) -> usize {
    if log.mixed {
        return 0;
    }
    let mut full_gcs = full_gcs.iter().peekable();
    let (mut row, mut longest, mut run) = (0, 0, 0);
    for event in log.events.iter().filter(|e| is_collection(e)) {
        if event.run != run {
            (row, run) = (0, event.run);
        }
        if full_gcs.next_if(|e| std::ptr::eq(**e, event)).is_some() {
            row += 1;
            longest = longest.max(row);
        } else if event.kind == Kind::Full
            || event.heap.is_none_or(|heap| heap.after_kb < heap.before_kb)
        {
            row = 0;
        }
    }
    longest
}

/// How many full GCs in a row make a pile-up, if they leave the application no time between.
const PILE_UP: usize = 5;

/// The largest share of time that `PILE_UP` full GCs of one run in a row took, in percent, if the
/// application hardly ran between them. The share of the whole run time hides this when a leak
/// fills the heap after days. A heap that the JVM grew over them until it had room again got what
/// they came for, so that is no pile-up.
fn worst_pile_up(events: &[&Event]) -> Option<f64> {
    const MIN_PCT: f64 = 75.0;
    /// Timestamps are rounded to milliseconds.
    const ROUNDING_S: f64 = 0.001;
    let shares = events.windows(PILE_UP).filter_map(|row| {
        let (first, last) = (row.first()?, row.last()?);
        let paused_s = total_ms(row) / 1000.0;
        let elapsed_s = last.time? - first.time? + first.duration_ms / 1000.0 + ROUNDING_S;
        let size = |e: &Event| e.heap.and_then(|heap| heap.total_kb);
        let grew = size(first).zip(size(last)).is_some_and(|(a, b)| a < b);
        let has_room =
            Reason::of(last) == Reason::Heap && grew && !last.heap.is_some_and(has_little_room);
        (first.run == last.run && !has_room).then_some((100.0 * paused_s / elapsed_s).min(100.0))
    });
    shares
        .filter(|&share| share > MIN_PCT)
        .max_by(f64::total_cmp)
}

/// Whether a collection left the heap over 80% full of the size that it has now.
fn has_little_room(heap: Heap) -> bool {
    let after = u128::from(heap.after_kb) * 100;
    heap.total_kb
        .is_some_and(|kb| after > u128::from(kb) * NEARLY_FULL_PCT as u128)
}

/// `Cause: A.` or `Causes: A (30), B (4).`, most frequent first.
fn causes(events: &[&Event]) -> String {
    const SHOWN: usize = 3;
    // In order of appearance, which also settles ties.
    let mut counts: Vec<(&str, usize)> = Vec::new();
    let mut known = HashMap::new();
    for event in events {
        let cause = event.cause.as_deref().unwrap_or("no cause logged");
        let at = *known.entry(cause).or_insert(counts.len());
        match counts.get_mut(at) {
            Some((_, n)) => *n += 1,
            None => counts.push((cause, 1)),
        }
    }
    if let [(cause, _)] = counts[..] {
        return format!("Cause: {cause}.");
    }
    counts.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
    let shown: Vec<String> = counts
        .iter()
        .take(SHOWN)
        .map(|(cause, n)| format!("{cause} ({n})"))
        .collect();
    let rest = match counts.len().saturating_sub(SHOWN) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    format!("Causes: {}{rest}.", shown.join(", "))
}

/// The old generation is only part of the heap, so it can be full in a heap that is not. Then nearly
/// every collection is a full GC.
fn old_generation_after_full_gc(log: &Log) -> Option<Finding> {
    /// From here on it has no room for what young GCs move there.
    const NO_ROOM_PCT: f64 = 95.0;

    let percent = |r: &OldRemainder| 100.0 * r.after_kb as f64 / r.limit_kb as f64;
    let is_nearly_full = |r: &&OldRemainder| r.limit_kb > 0 && percent(r) > NEARLY_FULL_PCT;
    // One peak that is gone at the next full GC is no lasting state.
    let runs: Vec<_> = old_generations(log, |e| Reason::of(e) == Reason::Heap)
        .into_iter()
        .filter(|left| {
            let nearly_full = left.iter().filter(is_nearly_full).count();
            nearly_full * 2 >= left.len() || left.last().as_ref().is_some_and(is_nearly_full)
        })
        .collect();
    let left = || runs.iter().flatten();
    let worst = left()
        .filter(is_nearly_full)
        .max_by(|a, b| percent(a).total_cmp(&percent(b)))?;
    let place = if log.runs > 1 {
        format!(" in run {}", worst.run)
    } else {
        String::new()
    };
    let (after, limit) = (size(worst.after_kb), size(worst.limit_kb));
    let percent = percent(worst);
    let in_use = match worst.basis {
        Basis::Proven => format!("{after} of its {limit} were still in use{place}, {percent:.1}%"),
        Basis::Maximum => {
            format!("{after} were still in use{place}, about {percent:.1}% of what it can have")
        }
        Basis::Seen => format!(
            "{after} were still in use{place}, about {percent:.1}% of {limit}, its largest size in \
             this log. The log does not show whether it could grow"
        ),
    };
    Some(Finding {
        severity: if percent > NO_ROOM_PCT && worst.basis != Basis::Seen {
            Severity::Critical
        } else {
            Severity::Warning
        },
        title: "The old generation stays nearly full after a full GC".to_string(),
        evidence: format!(
            "{} of {} left it over 80% full. At worst, {in_use}.",
            left().filter(is_nearly_full).count(),
            count(left().count(), "full GC"),
        ),
        advice: "Live data nearly fills this part of the heap, by default two thirds of it. Raise \
                 -Xmx, or look for a leak in a heap dump."
            .to_string(),
    })
}

/// How full a full GC left the heap of its run.
struct Remainder {
    run: u32,
    after_kb: u64,
    limit_kb: u64,
    /// Whether the limit is the maximum heap, not just the largest one seen.
    is_maximum: bool,
}

impl Remainder {
    fn percent(&self) -> f64 {
        100.0 * self.after_kb as f64 / self.limit_kb as f64
    }

    fn is_nearly_full(&self) -> bool {
        self.limit_kb > 0 && u128::from(self.after_kb) * 100 > u128::from(self.limit_kb) * 80
    }
}

fn heap_after_full_gc(log: &Log) -> Option<Finding> {
    // A heap that can still grow is often nearly full of what is committed at the moment, so
    // without a maximum, the largest size that the run reached has to do.
    let mut committed: HashMap<u32, u64> = HashMap::new();
    for (run, kb) in log
        .events
        .iter()
        .filter_map(|e| Some((e.run, e.heap?.total_kb?)))
    {
        let most = committed.entry(run).or_default();
        *most = kb.max(*most);
    }
    let left: Vec<Remainder> = full_pauses(log)
        .filter_map(|e| {
            let maximum_kb = log.max_heap_kb.get(e.run as usize - 1).copied().flatten();
            Some(Remainder {
                run: e.run,
                after_kb: e.heap?.after_kb,
                limit_kb: maximum_kb.or_else(|| committed.get(&e.run).copied())?,
                is_maximum: maximum_kb.is_some(),
            })
        })
        .collect();
    let nearly_full = || left.iter().filter(|r| r.is_nearly_full());
    let worst = nearly_full().max_by(|a, b| a.percent().total_cmp(&b.percent()))?;
    let place = if log.runs > 1 {
        format!(" in run {}", worst.run)
    } else {
        String::new()
    };
    Some(Finding {
        severity: Severity::Critical,
        title: "The heap stays nearly full after a full GC".to_string(),
        evidence: format!(
            "{} of {} left it over 80% full. At worst, {} of {} were still in use{place}, \
             {:.1}% of the {} heap.",
            nearly_full().count(),
            count(left.len(), "full GC"),
            size(worst.after_kb),
            size(worst.limit_kb),
            worst.percent(),
            if worst.is_maximum {
                "maximum"
            } else {
                "committed"
            },
        ),
        advice: "Live data nearly fills the heap. Raise -Xmx, or look for a leak in a heap dump."
            .to_string(),
    })
}

fn lack_of_space(log: &Log) -> Option<Finding> {
    let failed = failures(log, |f| f != EvacuationFailure::Pinned);
    (failed > 0).then(|| Finding {
        severity: Severity::Warning,
        title: count(failed, "evacuation failure"),
        evidence: format!(
            "In {failed} of {}, some objects could not be moved for lack of free memory. This \
             makes a pause longer and can lead to a full GC.",
            collections(log)
        ),
        advice: match log.collector {
            Collector::G1 => "Raise -Xmx, or -XX:G1ReservePercent (default 10) to keep more free.",
            _ => "Raise -Xmx.",
        }
        .to_string(),
    })
}

fn pinned_regions(log: &Log) -> Option<Finding> {
    let failed = failures(log, |f| f == EvacuationFailure::Pinned);
    (failed > 0).then(|| Finding {
        severity: Severity::Info,
        title: "Native code kept objects from being moved".to_string(),
        evidence: format!(
            "In {failed} of {}, some objects stayed in place because native code was using arrays \
             next to them, as compression does.",
            collections(log)
        ),
        advice: "Nothing to do if pauses are short enough. This is not a lack of memory, and more \
                 heap does not prevent it."
            .to_string(),
    })
}

fn failures(log: &Log, is_wanted: impl Fn(EvacuationFailure) -> bool) -> usize {
    let failures = log.events.iter().filter_map(|e| e.evacuation_failure);
    failures.filter(|&f| is_wanted(f)).count()
}

/// `119 collections`
fn collections(log: &Log) -> String {
    let number = log.events.iter().filter(|e| is_collection(e)).count();
    count(number, "collection")
}

/// Whether this frees memory by itself, unlike Remark and Cleanup, which are steps of a cycle.
fn is_collection(event: &Event) -> bool {
    matches!(event.kind, Kind::Young | Kind::Mixed | Kind::Full)
}

fn humongous_allocations(log: &Log) -> Option<Finding> {
    let collections = log.events.iter().filter(|e| is_collection(e));
    let (mut all, mut humongous) = (0, 0);
    for event in collections {
        all += 1;
        humongous += usize::from(event.cause.as_deref() == Some(HUMONGOUS));
    }
    (humongous > 0 && humongous * 10 >= all).then(|| Finding {
        severity: Severity::Warning,
        title: "Very large objects cause many collections".to_string(),
        evidence: format!(
            "{humongous} of {} ({:.1}%) were started by objects larger than half a G1 region.",
            count(all, "collection"),
            100.0 * humongous as f64 / all as f64
        ),
        advice: "Raise -XX:G1HeapRegionSize to at least twice the size of these objects, or \
                 allocate them in smaller pieces."
            .to_string(),
    })
}

fn throughput(log: &Log, s: &Summary, is_nearly_full: bool) -> Option<Finding> {
    // Exactly 95% can come out slightly lower.
    let throughput = s
        .throughput_pct
        .filter(|&pct| pct < MIN_THROUGHPUT_PCT - 1e-9)?;
    let paused_ms = s.pauses.as_ref()?.total_ms;
    Some(Finding {
        severity: Severity::Warning,
        title: format!("Throughput is only {}", percent_down(throughput)),
        evidence: format!(
            "GC pauses took {} of {} run time. At least 95% should be left for the application.",
            millis(paused_ms),
            span(s.wall_s?)
        ),
        advice: throughput_advice(log, is_nearly_full),
    })
}

fn throughput_advice(log: &Log, is_nearly_full: bool) -> String {
    if log.collector == Collector::Zgc {
        return "Pauses of ZGC do not grow with the heap, so -Xmx hardly changes them. Long ones \
                usually mean that the JVM gets too little CPU time: check the CPU limit of its \
                container and what else runs on the machine."
            .to_string();
    }
    let main = main_reason(log);
    let (cause, full_gcs, otherwise) = match main {
        MainReason::Humongous => {
            return "Very large objects are the main cause of these pauses. Raise \
                    -XX:G1HeapRegionSize, or allocate them in smaller pieces."
                .to_string();
        }
        // A heap that live data nearly fills needs more than a larger start.
        MainReason::Other(Reason::Heap) if !is_nearly_full && are_most_heaps_small(log) => {
            return "Most of these pauses came while the heap could still grow. Raise -Xms, up to \
                    the value of -Xmx."
                .to_string();
        }
        MainReason::Other(Reason::Heap) => {
            return "Raise the heap size with -Xmx, or reduce allocation in the application."
                .to_string();
        }
        MainReason::Other(Reason::Metaspace) => (
            "Metaspace is",
            "to free metaspace",
            "Look for code that keeps loading classes, such as generated proxies or scripts.",
        ),
        MainReason::Other(Reason::SystemGc) => (
            "Calls to System.gc() are",
            "requested by System.gc()",
            "Find the caller and check whether it needs them.",
        ),
        MainReason::Other(Reason::Tool) => (
            "GCs requested from outside are",
            "requested from outside",
            "Check scripts and monitoring agents.",
        ),
        MainReason::Other(Reason::Timer) => (
            "GCs started by a timer are",
            "started by a timer",
            "Raise -XX:G1PeriodicGCInterval.",
        ),
    };
    let has_finding = full_pauses(log).any(|e| MainReason::Other(Reason::of(e)) == main);
    let action = if has_finding {
        format!("See the finding about full GCs {full_gcs}.")
    } else {
        otherwise.to_string()
    };
    // Their pauses log no cause, so the table of causes does not show whose they are.
    let has_marking = log
        .events
        .iter()
        .any(|e| e.name.contains("(Concurrent Start)") && MainReason::of(e) == main);
    let marking = if has_marking && main == MainReason::Other(Reason::Metaspace) {
        ", including the marking pauses it triggers"
    } else {
        ""
    };
    format!(
        "{cause} the main cause of these pauses{marking}, so more heap alone won't improve throughput \
         much. {action}"
    )
}

/// Whether most of the time for lack of room in the heap was before the heap had its size. Only for
/// Parallel and Serial, whose full GCs are judged in the same way.
fn are_most_heaps_small(log: &Log) -> bool {
    if !has_ordinary_full_gcs(log.collector) {
        return false;
    }
    let (mut small_ms, mut all_ms) = (0.0, 0.0);
    for (event, heap) in log.events.iter().zip(small_heaps(log)) {
        if Reason::of(event) == Reason::Heap {
            all_ms += event.duration_ms;
            small_ms += heap.map_or(0.0, |_| event.duration_ms);
        }
    }
    small_ms * 2.0 > all_ms
}

/// What most of the pause time goes back to.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MainReason {
    Humongous,
    Other(Reason),
}

impl MainReason {
    fn of(event: &Event) -> Self {
        // A full GC for a humongous object is a lack of room first of all.
        if event.kind != Kind::Full && event.cause.as_deref() == Some(HUMONGOUS) {
            MainReason::Humongous
        } else {
            MainReason::Other(Reason::of(event))
        }
    }
}

fn main_reason(log: &Log) -> MainReason {
    const HEAP: MainReason = MainReason::Other(Reason::Heap);
    let mut total_ms: BTreeMap<MainReason, f64> = BTreeMap::new();
    // The run and reason of the latest pause that started a concurrent cycle.
    let mut cycle: Option<(u32, MainReason)> = None;
    for event in log.events.iter().filter(|e| e.is_pause()) {
        let reason = if matches!(event.kind, Kind::Remark | Kind::Cleanup) {
            // Steps of a cycle, which log no cause of their own.
            match cycle {
                Some((run, reason)) if run == event.run => reason,
                _ => continue,
            }
        } else {
            MainReason::of(event)
        };
        if event.name.contains("(Concurrent Start)") || event.name == "Pause Initial Mark" {
            cycle = Some((event.run, reason));
        }
        *total_ms.entry(reason).or_default() += event.duration_ms;
    }
    let heap_ms = total_ms.remove(&HEAP).unwrap_or(0.0);
    total_ms
        .into_iter()
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .filter(|&(_, ms)| ms > heap_ms)
        .map_or(HEAP, |(reason, _)| reason)
}

fn out_of_memory(log: &Log) -> Option<Finding> {
    let number = log.stalls.out_of_memory;
    let after = most_used_after_cycle(log);
    let is_nearly_full = after.as_ref().map(Remainder::is_nearly_full);
    let in_use = after.map_or_else(String::new, |r| {
        format!(
            " Up to {} of {} were still in use after a collection.",
            size(r.after_kb),
            size(r.limit_kb)
        )
    });
    let advice = match is_nearly_full {
        Some(true) => {
            "Raise -Xmx, or look for a leak in a heap dump. -XX:+HeapDumpOnOutOfMemoryError writes \
             one when this happens."
        }
        Some(false) => {
            "A very large array can need more memory than is free, even in a heap that is mostly \
             free after collections. The stack trace of the error shows what asked for it. Raise \
             -Xmx, or allocate smaller arrays."
        }
        None => {
            "Raise -Xmx. A very large array can need more memory than is free: the stack trace of \
             the error shows what asked for it. If the heap in use after collections keeps growing, \
             look for a leak in a heap dump."
        }
    };
    (number > 0).then(|| Finding {
        severity: Severity::Critical,
        title: "The application ran out of memory".to_string(),
        evidence: format!(
            "{} failed with an OutOfMemoryError, because ZGC found no room for {}.{in_use}",
            count(number, "allocation"),
            if number == 1 { "it" } else { "them" }
        ),
        advice: advice.to_string(),
    })
}

/// The fullest that a cycle left the heap, of the runs that logged their maximum.
fn most_used_after_cycle(log: &Log) -> Option<Remainder> {
    let cycles = log.events.iter().filter(|e| !e.is_pause());
    let left = cycles.filter_map(|e| {
        let limit_kb = log.max_heap_kb.get(e.run as usize - 1).copied().flatten()?;
        Some(Remainder {
            run: e.run,
            after_kb: e.heap?.after_kb,
            limit_kb,
            is_maximum: true,
        })
    });
    left.filter(|r| r.limit_kb > 0)
        .max_by(|a, b| a.percent().total_cmp(&b.percent()))
}

/// ` They happened between 0.060 s and 0.740 s of JVM uptime.` Empty if the log does not tell, or if
/// the uptimes may be those of several JVMs.
fn when(stalls: StallTimes, log: &Log, s: &Summary) -> String {
    let is_clear =
        |p: &Period| s.why_no_run_time().is_none() && (p.clock == Clock::UnixTime || log.runs == 1);
    let Some(Period { clock, start, end }) = stalls.period.filter(is_clear) else {
        return String::new();
    };
    let show = |at: f64| match clock {
        // A length is rounded, so the start can come out just before that of the JVM.
        Clock::Uptime => format!("{:.3} s", at.max(0.0)),
        Clock::UnixTime => format_utc(at),
    };
    let clock = match clock {
        Clock::Uptime => " of JVM uptime",
        Clock::UnixTime => " UTC",
    };
    if stalls.count == 1 {
        format!(" It ended at {}{clock}.", show(end))
    } else {
        let (start, end) = (show(start), show(end));
        format!(" They happened between {start} and {end}{clock}.")
    }
}

/// `2 allocation stalls, the longest 1.000 s`
fn stall_title(noun: &str, stalls: StallTimes) -> String {
    let longest = millis(stalls.max_ms);
    if stalls.count == 1 {
        format!("1 {noun} of {longest}")
    } else {
        format!("{}, the longest {longest}", count(stalls.count, noun))
    }
}

/// `, 12.000 s in total`. For one, the title says it already.
fn stall_total(stalls: StallTimes) -> String {
    if stalls.count == 1 {
        String::new()
    } else {
        format!(", {} in total", millis(stalls.total_ms))
    }
}

fn allocation_stalls(log: &Log, s: &Summary) -> Option<Finding> {
    let stalls = log.stalls.allocation;
    (stalls.count > 0).then(|| Finding {
        severity: Severity::Critical,
        title: stall_title("allocation stall", stalls),
        evidence: format!(
            "ZGC found no room for new objects, so threads had to wait until it freed memory{}.{} \
             Each stall holds up one thread, not the whole application.",
            stall_total(stalls),
            when(stalls, log, s)
        ),
        advice: "Raise -Xmx. If CPU time is left, more -XX:ConcGCThreads let ZGC free memory \
                 faster. If the heap in use after collections keeps growing, look for a leak in a \
                 heap dump."
            .to_string(),
    })
}

fn relocation_stalls(log: &Log, s: &Summary) -> Option<Finding> {
    /// The longest pause that ZGC was designed to make (JEP 333).
    const LONG_MS: f64 = 10.0;
    let stalls = log.stalls.relocation;
    let is_long = stalls.max_ms >= LONG_MS;
    (stalls.count > 0).then(|| Finding {
        severity: if is_long {
            Severity::Warning
        } else {
            Severity::Info
        },
        title: stall_title("relocation stall", stalls),
        evidence: format!(
            "Threads had to wait for objects that ZGC was moving{}.{} Each stall holds up one \
             thread, not the whole application.",
            stall_total(stalls),
            when(stalls, log, s)
        ),
        advice: if is_long {
            "This usually means that ZGC had too little free memory to move objects to. Raise -Xmx."
        } else {
            "Nothing to do about waits this short, unless they add up. A larger -Xmx makes them \
             rarer."
        }
        .to_string(),
    })
}

/// Shenandoah makes threads that allocate wait a little, so that it can free memory in time.
fn pacing(s: &Summary) -> Option<Finding> {
    /// Of the run time, for a single thread. A sum over all threads is no reason to worry: many
    /// threads of a busy application can have waited for a moment each without any harm.
    const LARGE_PCT: f64 = 25.0;
    let (severity, evidence) = match s.notable_pacing()? {
        Pacing::WorstThread { ms, share_pct, run } => {
            let sum = s.pacing_ms.map_or_else(String::new, |ms| {
                format!(", all threads together at least {}", millis(ms))
            });
            let severity = if share_pct.is_some_and(|share| share >= LARGE_PCT) {
                Severity::Warning
            } else {
                Severity::Info
            };
            let lost = share_pct.map_or_else(
                || millis(ms),
                |share| format!("{} ({})", share_of_its_run_time(share, run), millis(ms)),
            );
            let evidence = format!("The thread that waited longest lost {lost}{sum}.");
            (severity, evidence)
        }
        Pacing::AllThreads { ms, share_pct } => {
            let share = share_pct.map_or_else(String::new, |share| {
                format!(", {}", share_of_run_time(share))
            });
            let evidence = format!(
                "They waited at least {} in total{share}. This adds up all threads, and the log \
                 does not say how long any single one waited.",
                millis(ms)
            );
            (Severity::Info, evidence)
        }
    };
    Some(Finding {
        severity,
        title: "Pacing slowed down threads that allocate".to_string(),
        evidence: format!(
            "{evidence} It is not in the pauses or the throughput, so these can look better than \
             the application ran."
        ),
        advice: if severity == Severity::Info {
            "Shenandoah does this to free memory before it runs out. If the application is too \
             slow, raise -Xmx, or allocate less."
        } else {
            "Shenandoah does this to free memory before it runs out. Raise -Xmx, or allocate \
             less. If CPU time is left, more -XX:ConcGCThreads free memory faster."
        }
        .to_string(),
    })
}

/// Collections of ZGC and Shenandoah that are the last attempt before the JVM gives up. Those that
/// come while metaspace grows are normal.
fn full_metaspace(log: &Log) -> Option<Finding> {
    let is_last_resort = |e: &&Event| {
        matches!(e.kind, Kind::Concurrent | Kind::Degenerated)
            && e.cause.as_deref() == Some(METASPACE_LAST_RESORT)
    };
    let number = log.events.iter().filter(is_last_resort).count();
    (number > 0).then(|| Finding {
        severity: Severity::Critical,
        title: format!("{} to free metaspace", count(number, "collection")),
        evidence: format!(
            "{} did this as a last resort.{METASPACE_LIMIT}",
            log.collector
        ),
        advice: METASPACE_ADVICE.to_string(),
    })
}

/// Cycles of a collector that runs beside the application, so that a request does not stop it.
fn requested_cycles(log: &Log) -> Option<Finding> {
    let is_requested = |e: &&Event| !e.is_pause() && Reason::of(e) == Reason::SystemGc;
    let number = log.events.iter().filter(is_requested).count();
    (number > 0).then(|| Finding {
        severity: Severity::Info,
        title: format!("{} requested by System.gc()", count(number, "collection")),
        evidence: format!(
            "{} collected while the application ran. Only the thread that calls System.gc() waits \
             for the end.",
            log.collector
        ),
        advice: "Find the caller and check whether it needs this, because each collection takes \
                 CPU time."
            .to_string(),
    })
}

fn time_to_safepoint(log: &Log) -> Option<Finding> {
    let slow = log
        .safepoints
        .iter()
        .filter(|s| s.reaching_ms > MAX_REACHING_MS);
    let (number, longest) = slow.fold((0, 0.0_f64), |(n, longest), s| {
        (n + 1, longest.max(s.reaching_ms))
    });
    (number > 0).then(|| Finding {
        severity: Severity::Warning,
        title: "Threads are slow to stop for a safepoint".to_string(),
        evidence: format!(
            "{number} of {} took over 100 ms to begin, the longest {}.",
            count(log.safepoints.len(), "stop"),
            millis(longest)
        ),
        advice: "The delay is before GC starts, so GC tuning won't fix it. To see which threads \
                 are late, use -XX:+SafepointTimeout -XX:SafepointTimeoutDelay=100."
            .to_string(),
    })
}

fn unrecognized(s: &Summary) -> Option<Finding> {
    (s.unrecognized > 0).then(|| Finding {
        severity: Severity::Info,
        title: format!("{} not understood", count(s.unrecognized, "GC line")),
        evidence: "They look like pauses or concurrent work, but are not in the numbers here."
            .to_string(),
        advice: concat!(
            "Totals may be incomplete. Please report the log format at ",
            env!("CARGO_PKG_REPOSITORY"),
            "/issues."
        )
        .to_string(),
    })
}
