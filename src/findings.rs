//! Names likely problems in plain words, with the numbers behind them and what to try.

use serde::Serialize;

use std::collections::{BTreeMap, HashMap};

use crate::model::{Collector, EvacuationFailure, Event, Kind, Log};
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
        lack_of_space(log),
        pinned_regions(log),
        humongous_allocations(log),
        throughput(log, s),
        time_to_safepoint(log),
        unrecognized(s),
    ];
    found.extend(others.into_iter().flatten());
    found.sort_by_key(|f| f.severity);
    found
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

/// One finding for each reason.
fn full_gcs(log: &Log) -> Vec<Finding> {
    [
        Reason::Heap,
        Reason::Metaspace,
        Reason::SystemGc,
        Reason::Tool,
        Reason::Timer,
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
    // Parallel and Serial do a full GC whenever metaspace has grown past a threshold, so one is
    // normal. The others grow it without a full GC until they reach the limit.
    let is_metaspace_limit = reason == Reason::Metaspace
        && !matches!(collector, Collector::Parallel | Collector::Serial);
    let (severity, title, advice) = match reason {
        Reason::Heap => (
            Severity::Critical,
            format!("{number} stopped the application"),
            match collector {
                Collector::G1 => {
                    "Raise -Xmx, or start marking earlier with -XX:-G1UseAdaptiveIHOP and a \
                     lower -XX:InitiatingHeapOccupancyPercent (default 45)."
                }
                _ => "Raise -Xmx, or reduce how much the application keeps in memory.",
            },
        ),
        Reason::Metaspace => {
            let title = format!("{number} to free metaspace");
            let is_repeated = events.windows(2).any(|pair| pair[0].run == pair[1].run);
            let is_last_resort = events
                .iter()
                .any(|e| e.cause.as_deref() == Some(METASPACE_LAST_RESORT));
            let is_severe = is_repeated || is_last_resort;
            if is_metaspace_limit {
                (
                    if is_severe {
                        Severity::Critical
                    } else {
                        Severity::Warning
                    },
                    title,
                    "Raise -XX:MaxMetaspaceSize, or -XX:CompressedClassSpaceSize if the class \
                     space is what is full. If metaspace keeps growing, look for a class loader \
                     leak.",
                )
            } else if is_severe {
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
        Reason::Timer => (
            Severity::Info,
            format!("{number} started by a timer"),
            "-XX:G1PeriodicGCInterval asks for these. Raise it, or remove \
             -XX:-G1PeriodicGCInvokesConcurrent to collect without a long pause.",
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
    let mut evidence = match reason {
        // The title says it already.
        Reason::SystemGc => length,
        _ => format!("{length} {}", causes(events)),
    };
    if is_metaspace_limit {
        evidence.push_str(
            " The metaspace limit was reached, so OutOfMemoryError: Metaspace may follow.",
        );
    }
    Finding {
        severity,
        title,
        evidence,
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

fn throughput(log: &Log, s: &Summary) -> Option<Finding> {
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
        advice: throughput_advice(log),
    })
}

fn throughput_advice(log: &Log) -> String {
    let main = main_reason(log);
    let (cause, full_gcs, otherwise) = match main {
        MainReason::Humongous => {
            return "Very large objects are the main cause of these pauses. Raise \
                    -XX:G1HeapRegionSize, or allocate them in smaller pieces."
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
