//! Names likely problems in plain words, with the numbers behind them and what to try.

use serde::Serialize;

use crate::model::{Collector, Event, Kind, Log};
use crate::stats::Summary;
use crate::units::{count, millis, percent_down, size, span};

const MIN_THROUGHPUT_PCT: f64 = 95.0;
const MAX_REACHING_MS: f64 = 100.0;
const HUMONGOUS: &str = "G1 Humongous Allocation";
const METASPACE_LAST_RESORT: &str = "Metadata GC Clear Soft References";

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
    let mut found = full_gcs(log);
    let others = [
        heap_after_full_gc(log),
        evacuation_failures(log),
        humongous_allocations(log),
        throughput(s),
        time_to_safepoint(log),
        unrecognized(s),
    ];
    found.extend(others.into_iter().flatten());
    found.sort_by_key(|f| f.severity);
    found
}

/// Why the JVM did a full GC, as far as the advice differs.
#[derive(Clone, Copy, PartialEq)]
enum Reason {
    /// Everything that is not one of the others, because it is the one to worry about.
    Heap,
    Metaspace,
    SystemGc,
    Tool,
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
            _ => Reason::Heap,
        }
    }
}

/// One finding for each reason.
fn full_gcs(log: &Log) -> Vec<Finding> {
    [
        Reason::Heap,
        Reason::Metaspace,
        Reason::SystemGc,
        Reason::Tool,
    ]
    .into_iter()
    .filter_map(|reason| {
        let events: Vec<&Event> = full_pauses(log)
            .filter(|e| Reason::of(e) == reason)
            .collect();
        (!events.is_empty()).then(|| full_gcs_for(reason, &events, log.collector))
    })
    .collect()
}

fn full_pauses(log: &Log) -> impl Iterator<Item = &Event> {
    log.events.iter().filter(|e| e.kind == Kind::Full)
}

fn full_gcs_for(reason: Reason, events: &[&Event], collector: Collector) -> Finding {
    let number = count(events.len(), "full GC");
    let (severity, title, advice) = match reason {
        Reason::Heap => (
            Severity::Critical,
            format!("{number} stopped the application"),
            match collector {
                Collector::G1 => {
                    "Raise -Xmx, or start marking earlier with a lower \
                     -XX:InitiatingHeapOccupancyPercent."
                }
                _ => "Raise -Xmx, or reduce how much the application keeps in memory.",
            },
        ),
        Reason::Metaspace => {
            let title = format!("{number} to free metaspace");
            // The JVM does one when metaspace first grows past its initial limit.
            let is_repeated = events.windows(2).any(|pair| pair[0].run == pair[1].run);
            let is_last_resort = events
                .iter()
                .any(|e| e.cause.as_deref() == Some(METASPACE_LAST_RESORT));
            if is_repeated || is_last_resort {
                (
                    Severity::Critical,
                    title,
                    "Raise -XX:MetaspaceSize, and -XX:MaxMetaspaceSize if it is set. If these GCs \
                     go on after startup, look for a class loader leak.",
                )
            } else {
                (
                    Severity::Info,
                    title,
                    "One during startup is normal. To avoid it, raise -XX:MetaspaceSize, and \
                     -XX:MaxMetaspaceSize if it is set.",
                )
            }
        }
        Reason::SystemGc => (
            Severity::Info,
            format!("{number} requested by System.gc()"),
            match collector {
                Collector::G1 | Collector::Shenandoah => {
                    "Find the caller, or use -XX:+ExplicitGCInvokesConcurrent to collect without \
                     a long pause."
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
    };
    let total: f64 = events.iter().map(|e| e.duration_ms).sum();
    let longest = events.iter().map(|e| e.duration_ms).fold(0.0, f64::max);
    let length = if events.len() == 1 {
        format!("It took {}.", millis(total))
    } else {
        format!(
            "They took {} in total, the longest {}.",
            millis(total),
            millis(longest)
        )
    };
    Finding {
        severity,
        title,
        evidence: match reason {
            // The title says it already.
            Reason::SystemGc => length,
            _ => format!("{length} {}", causes(events)),
        },
        advice: advice.to_string(),
    }
}

/// `Cause: A.` or `Causes: A (30), B (4).`, most frequent first.
fn causes(events: &[&Event]) -> String {
    const SHOWN: usize = 3;
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for event in events {
        let cause = event.cause.as_deref().unwrap_or("no cause logged");
        match counts.iter_mut().find(|(known, _)| *known == cause) {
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

fn heap_after_full_gc(log: &Log) -> Option<Finding> {
    // A heap that can still grow is often nearly full of what is committed at the moment.
    let (limit_kb, limit) = match log.max_heap_kb {
        Some(kb) => (kb, "maximum"),
        None => {
            let totals = log.events.iter().filter_map(|e| e.heap?.total_kb);
            (totals.max()?, "committed")
        }
    };
    let left: Vec<u64> = full_pauses(log)
        .filter_map(|e| Some(e.heap?.after_kb))
        .collect();
    let is_nearly_full = |kb: u64| limit_kb > 0 && u128::from(kb) * 100 > u128::from(limit_kb) * 80;
    let nearly_full = left.iter().filter(|&&kb| is_nearly_full(kb)).count();
    let most_kb = left
        .iter()
        .copied()
        .max()
        .filter(|&kb| is_nearly_full(kb))?;
    Some(Finding {
        severity: Severity::Critical,
        title: "The heap stays nearly full after a full GC".to_string(),
        evidence: format!(
            "{nearly_full} of {} left it over 80% full. At worst, {} of {} were still in use, \
             {:.1}% of the {limit} heap.",
            count(left.len(), "full GC"),
            size(most_kb),
            size(limit_kb),
            100.0 * most_kb as f64 / limit_kb as f64,
        ),
        advice: "Live data nearly fills the heap. Raise -Xmx, or look for a leak in a heap dump."
            .to_string(),
    })
}

fn evacuation_failures(log: &Log) -> Option<Finding> {
    let failed = log.events.iter().filter(|e| e.evacuation_failure).count();
    let collections = log.events.iter().filter(|e| is_collection(e)).count();
    (failed > 0).then(|| Finding {
        severity: Severity::Warning,
        title: count(failed, "evacuation failure"),
        evidence: format!(
            "In {failed} of {}, some objects could not be moved, usually for lack of free memory. \
             This makes a pause longer and can lead to a full GC.",
            count(collections, "collection")
        ),
        advice: match log.collector {
            Collector::G1 => "Raise -Xmx, or -XX:G1ReservePercent (default 10) to keep more free.",
            _ => "Raise -Xmx.",
        }
        .to_string(),
    })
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

fn throughput(s: &Summary) -> Option<Finding> {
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
        advice: "Raise the heap size with -Xmx, or reduce allocation in the application."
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
