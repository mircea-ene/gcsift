use std::borrow::Cow;

use crate::findings::{Finding, Severity};
use crate::line::format_utc;
use crate::model::{Clock, Event};
use crate::stats::Summary;
use crate::units::{count, millis, percent_down, size, span};

const WIDTH: usize = 100;
/// Where the values of the summary begin.
const VALUE_COLUMN: usize = 29;
const MAX_CAUSE: usize = 44;

pub(crate) const NEEDS_UPTIME: &str =
    "add the uptime decorator: -Xlog:gc*:file=gc.log:time,uptime,level,tags";
const NEEDS_SAFEPOINT: &str = "add safepoint: -Xlog:gc*,safepoint:file=gc.log";
const NEEDS_START: &str = "-Xlog:gc* logs it at startup from JDK 17 on";
pub(crate) const MIXED: &str = "lines of several JVMs are mixed in this log";
const NEEDS_PAUSES: &str = "no pauses in this log, -Xlog:gc* logs all of them";

/// The report for a terminal.
pub fn text(s: &Summary, f: &[Finding]) -> String {
    let mut out = String::new();
    wrap(&mut out, "", "", &verdict(s, f));
    if !s.warnings.is_empty() {
        out.push_str("\nAbout the input (numbers may be affected)\n");
        for warning in &s.warnings {
            wrap(&mut out, "  - ", "    ", warning);
        }
    }
    if !f.is_empty() {
        out.push_str("\nFindings\n");
        for finding in f {
            let label = match finding.severity {
                Severity::Critical => "  CRITICAL  ",
                Severity::Warning => "  WARNING   ",
                Severity::Info => "  NOTE      ",
            };
            let indent = " ".repeat(label.len());
            wrap(&mut out, label, &indent, &finding.title);
            wrap(&mut out, &indent, &indent, &finding.evidence);
            let advice = format!("Advice: {}", finding.advice);
            wrap(&mut out, &indent, &indent, &advice);
        }
    }
    out.push_str("\nSummary\n");
    for (label, value) in summary(s) {
        let label = format!("  {label:<width$}", width = VALUE_COLUMN - 2);
        wrap(&mut out, &label, &" ".repeat(VALUE_COLUMN), &value);
    }
    if !s.by_cause.is_empty() {
        out.push_str("\nPauses by cause (times in ms)\n");
        out.push_str(&causes(s));
    }
    if !s.longest.is_empty() {
        out.push_str(match s.clock {
            Some(Clock::Uptime) => {
                "\nLongest pauses (Time is JVM uptime in seconds at the end of the pause)\n"
            }
            Some(Clock::UnixTime) => {
                "\nLongest pauses (Time is the date in UTC at the end of the pause)\n"
            }
            None => "\nLongest pauses (no times in this log: add the uptime decorator to -Xlog)\n",
        });
        out.push_str(&longest(s));
    }
    out
}

/// Text from a log or a file name, safe to print: without control characters, which could
/// change what a terminal shows.
pub fn printable(text: &str) -> Cow<'_, str> {
    if text.contains(char::is_control) {
        text.replace(char::is_control, "\u{fffd}").into()
    } else {
        text.into()
    }
}

fn verdict(s: &Summary, f: &[Finding]) -> String {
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
    } else if s.pauses.is_none() {
        "No GC pauses in this log, so gcsift cannot tell whether GC is a problem. "
    } else {
        "No GC problems found. "
    };
    let mut verdict = format!("{judgement}{}", counts.join(", "));
    if !counts.is_empty() {
        verdict.push_str(". ");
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
fn summary(s: &Summary) -> Vec<(&'static str, String)> {
    let or_missing = |value: Option<String>, why: &str| {
        value.unwrap_or_else(|| format!("not available ({why})"))
    };
    let no_rate = match s.wall_s {
        _ if s.mixed => MIXED,
        None => NEEDS_UPTIME,
        Some(0.0) => "all lines have the same time",
        Some(_) if s.pauses.is_none() => NEEDS_PAUSES,
        Some(_) if s.throughput_pct.is_none() => "the log shows no time besides the pauses",
        Some(_) => "needs two collections with heap sizes in one JVM run",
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
            or_missing(
                s.wall_s.map(span),
                if s.mixed { MIXED } else { NEEDS_UPTIME },
            ),
        ),
        (
            "Throughput",
            or_missing(
                s.throughput_pct
                    .map(|pct| format!("{} of run time is outside GC pauses", percent_down(pct))),
                no_rate,
            ),
        ),
        (
            "Allocation rate",
            or_missing(
                s.alloc_mb_per_s.map(|rate| format!("{rate:.1} MB/s")),
                no_rate,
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
    if let Some(p) = &s.pauses {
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

/// The maximum heap of all runs, or `None` if no run logged it.
fn max_heap(runs: &[Option<u64>]) -> Option<String> {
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

fn causes(s: &Summary) -> String {
    let mut rows = vec![["Cause", "Count", "Total", "Average", "P99", "Max"].map(String::from)];
    for (cause, p) in &s.by_cause {
        let [total, average, p99, max] =
            [p.total_ms, p.avg_ms, p.p99_ms, p.max_ms].map(|ms| format!("{ms:.3}"));
        rows.push([
            cut(cause, MAX_CAUSE),
            p.count.to_string(),
            total,
            average,
            p99,
            max,
        ]);
    }
    table(&rows, 0)
}

fn longest(s: &Summary) -> String {
    let time = |e: &Event| match (e.time, s.clock) {
        (Some(t), Some(Clock::Uptime)) => format!("{t:.3}"),
        (Some(t), Some(Clock::UnixTime)) => format_utc(t),
        _ => "not available".to_string(),
    };
    let mut rows = vec![["Run", "Time", "GC id", "ms", "Pause"].map(String::from)];
    for e in &s.longest {
        let cause = e.cause.as_ref().map(|cause| format!(", {cause}"));
        rows.push([
            e.run.to_string(),
            time(e),
            e.gc_id.map(|id| id.to_string()).unwrap_or_default(),
            format!("{:.3}", e.duration_ms),
            printable(&format!("{}{}", e.name, cause.unwrap_or_default())).into_owned(),
        ]);
    }
    // Columns that say nothing here.
    let shown = [
        s.runs.is_some_and(|runs| runs > 1),
        s.clock.is_some(),
        true,
        true,
        true,
    ];
    let rows: Vec<Vec<String>> = rows
        .into_iter()
        .map(|row| {
            let cells = row.into_iter().zip(shown);
            cells.filter(|(_, shown)| *shown).map(|(c, _)| c).collect()
        })
        .collect();
    let last = shown.iter().filter(|shown| **shown).count() - 1;
    table(&rows, last)
}

/// Aligns columns: `text_column` to the left, numbers to the right. Cuts lines at the full width.
fn table<R: AsRef<[String]>>(rows: &[R], text_column: usize) -> String {
    let mut widths: Vec<usize> = Vec::new();
    for row in rows {
        let row = row.as_ref();
        widths.resize(row.len(), 0);
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for row in rows {
        let mut line = String::new();
        for (column, (cell, &width)) in row.as_ref().iter().zip(&widths).enumerate() {
            line.push_str("  ");
            line.push_str(&if column == text_column {
                format!("{cell:<width$}")
            } else {
                format!("{cell:>width$}")
            });
        }
        out.push_str(&cut(line.trim_end(), WIDTH));
        out.push('\n');
    }
    out
}

fn cut(text: &str, width: usize) -> String {
    let text = printable(text);
    if text.chars().count() <= width {
        return text.into_owned();
    }
    let start: String = text.chars().take(width - 3).collect();
    format!("{}...", start.trim_end())
}

/// Adds a paragraph, breaking lines between words. The first line begins with `first`, the
/// others with `indent`.
fn wrap(out: &mut String, first: &str, indent: &str, text: &str) {
    let mut line = first.to_string();
    let mut width = first.chars().count();
    let mut is_empty = true;
    for word in text.split_whitespace() {
        let word = printable(word);
        let word_width = word.chars().count();
        if !is_empty && width + 1 + word_width > WIDTH {
            out.push_str(&line);
            out.push('\n');
            line = indent.to_string();
            width = indent.chars().count();
            is_empty = true;
        }
        if !is_empty {
            line.push(' ');
            width += 1;
        }
        line.push_str(&word);
        width += word_width;
        is_empty = false;
    }
    out.push_str(line.trim_end());
    out.push('\n');
}
