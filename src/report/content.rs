//! What the reports for people say, in whatever format.

use std::borrow::Cow;

use crate::collector;
use crate::findings::{Finding, Severity};
use crate::line::format_utc;
use crate::model::{Clock, Collector, Event, StallTimes, Stalls};
use crate::stats::{MIN_CYCLES, NO_CAUSE, NoAllocation, Pacing, PauseStats, Summary};
use crate::units::{
    count, millis, percent_down, share_of_its_run_time, share_of_run_time, size, span,
};

pub(crate) const NEEDS_UPTIME: &str =
    "add the uptime decorator: -Xlog:gc*:file=gc.log:time,uptime,level,tags";
const NEEDS_SAFEPOINT: &str = "add safepoint: -Xlog:gc*,safepoint:file=gc.log";
const NEEDS_START: &str = "-Xlog:gc* logs it at startup from JDK 17 on";
pub(super) const NEEDS_PAUSES: &str = "no pauses in this log, -Xlog:gc* logs all of them";

const NEEDS_STALLS: &str = "-Xlog:gc* logs them";
const NEEDS_TABLES: &str = "needs the heap tables that -Xlog:gc* logs, of all collections";
const NEEDS_GARBAGE: &str = "needs what -Xlog:gc* logs about each collection";

pub(super) const WARNINGS_TITLE: &str = "About the input (numbers may be affected)";
pub(super) const CAUSES_TITLE: &str = "Pauses by cause (times in ms)";

pub(super) fn severity_label(severity: Severity) -> &'static str {
    match severity {
        Severity::Critical => "CRITICAL",
        Severity::Warning => "WARNING",
        Severity::Info => "NOTE",
    }
}

/// Whether a character can change what is shown of the text around it: control characters, and
/// those that change the direction of text.
pub(super) fn is_unprintable(c: char) -> bool {
    let turns_text = matches!(
        c,
        '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    );
    turns_text || c.is_control()
}

/// Text from a log or a file name, safe to print.
pub fn printable(text: &str) -> Cow<'_, str> {
    if text.contains(is_unprintable) {
        text.replace(is_unprintable, "\u{fffd}").into()
    } else {
        text.into()
    }
}

pub(super) fn verdict(s: &Summary, f: &[Finding]) -> String {
    let number = |severity| f.iter().filter(|f| f.severity == severity).count();
    let critical = number(Severity::Critical);
    let warnings = number(Severity::Warning);
    let notes = number(Severity::Info);
    let mut counts = Vec::new();
    if critical > 0 {
        counts.push(count(critical, "critical problem"));
    }
    if warnings > 0 {
        counts.push(count(warnings, "warning"));
    }
    if notes > 0 {
        counts.push(count(notes, "note"));
    }
    let judgement = if critical > 0 || warnings > 0 {
        "GC needs attention: "
    } else if s.incomplete.is_some() {
        ""
    } else if s.pauses.is_none() && !s.cycles.is_empty() {
        "gcsift cannot tell whether GC is a problem. "
    } else if s.pauses.is_none() {
        "No GC pauses in this log, so gcsift cannot tell whether GC is a problem. "
    } else if s.notable_pacing().is_some() {
        "Pacing slowed down threads, otherwise no GC problems found. "
    } else {
        "No GC problems found. "
    };
    let mut verdict = match &s.incomplete {
        Some(why) => format!("The numbers may be incomplete: {why}. "),
        None => String::new(),
    };
    verdict.push_str(judgement);
    verdict.push_str(&counts.join(", "));
    if !counts.is_empty() {
        verdict.push_str(". ");
    }
    if let Some(stalls) = s.stall_times.filter(|stalls| stalls.count() > 0) {
        verdict.push_str(&format!("Longest stall {}. ", millis(stalls.max_ms())));
    }
    match s.notable_pacing() {
        Some(Pacing::WorstThread { ms, .. }) => {
            verdict.push_str(&format!("Pacing up to {} for one thread. ", millis(ms)));
        }
        Some(Pacing::AllThreads { ms, .. }) => {
            verdict.push_str(&format!("Pacing {} over all threads. ", millis(ms)));
        }
        None => {}
    }
    if s.pauses.is_none() && !s.cycles.is_empty() {
        verdict.push_str("This log has no pauses, -Xlog:gc* adds them.");
    }
    if let Some(p) = &s.pauses {
        verdict.push_str(&format!(
            "Longest pause {}, P99 {}",
            millis(p.max_ms),
            millis(p.p99_ms)
        ));
        if let Some(throughput) = s.throughput_pct {
            verdict.push_str(&format!(", throughput {}", percent_down(throughput)));
        }
        verdict.push('.');
    }
    verdict
}

/// Labels and values.
pub(super) fn summary(s: &Summary) -> Vec<(&'static str, String)> {
    let or_missing = |value: Option<String>, why: &str| {
        value.unwrap_or_else(|| format!("not available ({why})"))
    };
    let why_no_time = s.why_no_run_time();
    let no_rate = match s.wall_s {
        _ if why_no_time.is_some() => why_no_time.unwrap_or_default(),
        None => NEEDS_UPTIME,
        Some(0.0) => "all lines have the same time",
        Some(_) if s.pauses.is_none() => NEEDS_PAUSES,
        Some(_) if s.throughput_pct.is_none() => "the log shows no time besides the pauses",
        Some(_) => "needs two collections with heap sizes in one JVM run",
    };
    let no_allocation = match s.no_allocation.filter(|_| s.throughput_pct.is_some()) {
        Some(NoAllocation::NoTables) if s.collector == Collector::Shenandoah => {
            NEEDS_GARBAGE.to_string()
        }
        Some(NoAllocation::NoTables) => NEEDS_TABLES.to_string(),
        Some(NoAllocation::FewCycles(number)) => format!(
            "only {}, at least {MIN_CYCLES} are needed",
            count(number, "collection")
        ),
        Some(NoAllocation::BeforeFirst) => {
            "too little was allocated after the first collection".to_string()
        }
        None => no_rate.to_string(),
    };
    let can_stall = collector::can_stall(s.collector);
    // The tables of ZGC are in whole MB. It and Shenandoah count what they take from the heap for
    // threads.
    let about = if collector::hides_allocation(s.collector) {
        "about "
    } else {
        ""
    };
    let not_counted = if can_stall {
        ", stalls not counted"
    } else if s.pacing_ms.is_some_and(|ms| ms > 0.0) {
        ", pacing not counted"
    } else {
        ""
    };
    let paused_ms = s.pauses.as_ref().map_or(0.0, |p| p.total_ms);
    // GC pauses are safepoint stops too, so a smaller total misses some.
    let stops = if s.safepoint_total_ms.is_some_and(|ms| ms < paused_ms) {
        "incomplete: part of the log has no safepoint lines"
    } else {
        "GC pauses and all other stops"
    };
    let mut rows = vec![
        ("Collector", s.collector.to_string()),
        ("JDK", or_missing(s.jdk.clone(), NEEDS_START)),
        (
            "Maximum heap",
            or_missing(max_heap(&s.max_heap_kb), NEEDS_START),
        ),
        (
            "JVM runs",
            s.runs
                .map_or_else(|| "several".to_string(), |runs| runs.to_string()),
        ),
        (
            "Run time",
            or_missing(s.wall_s.map(span), why_no_time.unwrap_or(NEEDS_UPTIME)),
        ),
        (
            "Throughput",
            or_missing(
                s.throughput_pct.map(|pct| {
                    let pct = percent_down(pct);
                    format!("{pct} of run time is outside GC pauses{not_counted}")
                }),
                no_rate,
            ),
        ),
        (
            "Allocation rate",
            or_missing(
                s.alloc_mb_per_s
                    .map(|rate| format!("{about}{rate:.1} MB/s")),
                &no_allocation,
            ),
        ),
        (
            "GC pauses, total",
            or_missing(
                s.pauses
                    .as_ref()
                    .map(|p| format!("{} in {}", millis(p.total_ms), count(p.count, "pause"))),
                NEEDS_PAUSES,
            ),
        ),
        (
            "Safepoint stops, total",
            or_missing(
                s.safepoint_total_ms
                    .map(|ms| format!("{} ({stops})", millis(ms))),
                NEEDS_SAFEPOINT,
            ),
        ),
        (
            "Longest time to safepoint",
            or_missing(s.max_time_to_safepoint_ms.map(millis), NEEDS_SAFEPOINT),
        ),
    ];
    if can_stall {
        let stalls = |of: fn(&Stalls) -> StallTimes| {
            or_missing(s.stall_times.map(|s| stall_times(of(&s))), NEEDS_STALLS)
        };
        rows.push(("Allocation stalls", stalls(|s| s.allocation)));
        rows.push(("Relocation stalls", stalls(|s| s.relocation)));
    }
    if let Some(ms) = s.pacing_ms {
        let share = s.pacing_share_pct();
        let share = share.map_or_else(String::new, |share| {
            format!(", {}", share_of_run_time(share))
        });
        let worst = s.worst_pacing_ms.map_or_else(String::new, |ms| {
            let share = s.worst_pacing_pct.map_or_else(String::new, |share| {
                format!(", {}", share_of_its_run_time(share, s.worst_pacing_run))
            });
            format!(
                "; {}{share}, for the thread that waited longest",
                millis(ms)
            )
        });
        rows.push((
            "Pacing",
            if ms > 0.0 {
                format!(
                    "at least {}{share}, added up over all threads that had to wait{worst}",
                    millis(ms)
                )
            } else {
                "none".to_string()
            },
        ));
    }
    if !s.cycles.is_empty() {
        rows.push(("Collections", cycles(&s.cycles)));
    }
    if let Some(p) = &s.pauses {
        if let Some(number) = s.degenerated_gcs {
            rows.push(("Degenerated GCs", number.to_string()));
        }
        rows.push(("Full GCs", s.full_gcs.to_string()));
        rows.push((
            "Pause length",
            format!(
                "min {}, average {}, max {}",
                millis(p.min_ms),
                millis(p.avg_ms),
                millis(p.max_ms)
            ),
        ));
        rows.push((
            "Pause percentiles",
            format!(
                "P50 {}, P95 {}, P99 {}, P99.9 {}",
                millis(p.p50_ms),
                millis(p.p95_ms),
                millis(p.p99_ms),
                millis(p.p999_ms)
            ),
        ));
    }
    rows
}

fn stall_times(stalls: StallTimes) -> String {
    let longest = millis(stalls.max_ms);
    match stalls.count {
        0 => "none".to_string(),
        1 => format!("1 wait of a single thread, {longest}"),
        n => format!(
            "{n} waits of single threads, {} in total, the longest {longest}",
            millis(stalls.total_ms)
        ),
    }
}

/// `12 while the application ran: Warmup (3), System.gc() (9)`
fn cycles(by_cause: &[(String, usize)]) -> String {
    const SHOWN: usize = 5;
    let number: usize = by_cause.iter().map(|(_, n)| n).sum();
    let shown = by_cause.iter().take(SHOWN);
    let mut causes: Vec<String> = shown.map(|(cause, n)| format!("{cause} ({n})")).collect();
    let rest: usize = by_cause.iter().skip(SHOWN).map(|(_, n)| n).sum();
    if rest > 0 {
        causes.push(format!("others ({rest})"));
    }
    format!("{number} while the application ran: {}", causes.join(", "))
}

/// Whether the table of causes says anything. Pauses of ZGC have no cause, only its cycles do.
pub(super) fn has_causes(s: &Summary) -> bool {
    let is_none = |(cause, _): &(String, PauseStats)| cause == NO_CAUSE;
    !s.by_cause.is_empty() && !(s.by_cause.iter().all(is_none) && !s.cycles.is_empty())
}

/// The maximum heap of all runs, or `None` if no run logged it.
pub(super) fn max_heap(runs: &[Option<u64>]) -> Option<String> {
    let known = || runs.iter().flatten().copied();
    let (least, most) = (known().min()?, known().max()?);
    let (least, most) = (size(least), size(most));
    let mut text = if least == most {
        most
    } else {
        format!("{least} to {most}, depending on the JVM run")
    };
    let missing = runs.len() - known().count();
    if missing > 0 {
        text.push_str(&format!(
            " (not logged in {missing} of {})",
            count(runs.len(), "JVM run")
        ));
    }
    Some(text)
}

/// The columns of `cause_row`.
pub(super) const CAUSE_COLUMNS: [&str; 6] = ["Cause", "Count", "Total", "Average", "P99", "Max"];

pub(super) fn cause_row((cause, p): &(String, PauseStats)) -> [String; 6] {
    let [total, average, p99, max] =
        [p.total_ms, p.avg_ms, p.p99_ms, p.max_ms].map(|ms| format!("{ms:.3}"));
    let number = p.count.to_string();
    [cause.clone(), number, total, average, p99, max]
}

/// Says what the times in `longest_rows` are.
pub(super) fn longest_title(s: &Summary) -> &'static str {
    match s.clock {
        Some(Clock::Uptime) => {
            "Longest pauses (Time is JVM uptime in seconds at the end of the pause)"
        }
        Some(Clock::UnixTime) => "Longest pauses (Time is the date in UTC at the end of the pause)",
        None => "Longest pauses (no times in this log: add the uptime decorator to -Xlog)",
    }
}

/// The names of the columns, then a row for each pause, without columns that say nothing here.
/// The last column is text, the others are numbers or times.
pub(super) fn longest_rows(s: &Summary) -> Vec<Vec<String>> {
    let time = |e: &Event| match (e.time, s.clock) {
        (Some(t), Some(Clock::Uptime)) => format!("{t:.3}"),
        (Some(t), Some(Clock::UnixTime)) => format_utc(t),
        _ => "not available".to_string(),
    };
    let mut rows = vec![["Run", "Time", "GC id", "ms", "Pause"].map(String::from)];
    for e in &s.longest {
        rows.push([
            e.run.to_string(),
            time(e),
            e.gc_id.map(|id| id.to_string()).unwrap_or_default(),
            format!("{:.3}", e.duration_ms),
            name_and_cause(e),
        ]);
    }
    let shown = [
        s.runs.is_some_and(|runs| runs > 1),
        s.clock.is_some(),
        true,
        true,
        true,
    ];
    rows.into_iter()
        .map(|row| {
            let cells = row.into_iter().zip(shown);
            cells.filter(|(_, shown)| *shown).map(|(c, _)| c).collect()
        })
        .collect()
}

pub(super) fn name_and_cause(e: &Event) -> String {
    match &e.cause {
        Some(cause) => format!("{}, {cause}", e.name),
        None => e.name.clone(),
    }
}
