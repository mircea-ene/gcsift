//! What changed between two logs, such as before and after a tuning change.

use crate::check::why_unavailable;
use crate::collector::{can_stall, hides_stalls};
use crate::model::Stalls;
use crate::stats::Summary;
use crate::units::{count, millis, percent_down};

/// Below this, one pause moves the high percentiles.
const FEW_PAUSES: usize = 30;

/// Pauses and stalls whose lengths differ by less than this are alike: two runs of one setup differ
/// by that much, and nobody can notice it.
const LEAST_MS: f64 = 0.1;

/// The same for the sum of all pauses or stalls in a minute, which has the noise of each: 0.01% of
/// the time.
const LEAST_MS_PER_MINUTE: f64 = 6.0;

/// The same for throughput, in percentage points.
const LEAST_THROUGHPUT_PCT: f64 = 0.01;

/// Which direction of change is an improvement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Better {
    Lower,
    /// Lower, and any rise is a failure, however small.
    NoRise,
    /// None at all. Whether more of them are worse is for other figures to say.
    None,
    Higher,
    Neither,
}

struct Metric {
    name: &'static str,
    value: fn(&Summary) -> Option<f64>,
    kind: Kind,
}

const fn pause_metric(
    name: &'static str,
    least_change: f64,
    value: fn(&Summary) -> Option<f64>,
) -> Metric {
    Metric {
        name,
        value,
        kind: Kind {
            unit: Unit::Millis,
            better: Better::Lower,
            of_pauses: true,
            least_change,
        },
    }
}

const fn stall_metric(
    name: &'static str,
    least_change: f64,
    value: fn(&Summary) -> Option<f64>,
) -> Metric {
    Metric {
        name,
        value,
        kind: Kind {
            unit: Unit::Millis,
            better: Better::Lower,
            of_pauses: false,
            least_change,
        },
    }
}

const fn other_metric(
    name: &'static str,
    unit: Unit,
    better: Better,
    value: fn(&Summary) -> Option<f64>,
) -> Metric {
    Metric {
        name,
        value,
        kind: Kind {
            unit,
            better,
            of_pauses: false,
            least_change: 0.0,
        },
    }
}

/// Rates, because two logs can cover different lengths of time.
const METRICS: [Metric; 8] = [
    pause_metric("P50 pause", LEAST_MS, |s| Some(s.pauses.as_ref()?.p50_ms)),
    pause_metric("P95 pause", LEAST_MS, |s| Some(s.pauses.as_ref()?.p95_ms)),
    pause_metric("P99 pause", LEAST_MS, |s| Some(s.pauses.as_ref()?.p99_ms)),
    pause_metric("max pause", LEAST_MS, |s| Some(s.pauses.as_ref()?.max_ms)),
    pause_metric("pause time per minute", LEAST_MS_PER_MINUTE, |s| {
        Some(s.pauses.as_ref()?.total_ms * 60.0 / measured_s(s)?)
    }),
    Metric {
        name: "throughput",
        value: |s| s.throughput_pct,
        kind: Kind {
            unit: Unit::Percent,
            better: Better::Higher,
            of_pauses: false,
            least_change: LEAST_THROUGHPUT_PCT,
        },
    },
    other_metric("full GCs per hour", Unit::PerHour, Better::Lower, |s| {
        Some(s.full_gcs as f64 * 3600.0 / measured_s(s)?)
    }),
    other_metric("allocation rate", Unit::Allocation, Better::Neither, |s| {
        s.alloc_mb_per_s
    }),
];

/// Only if one of the collectors can stall threads. The other has no stalls then.
const STALL_METRICS: [Metric; 3] = [
    stall_metric("max stall", LEAST_MS, |s| Some(stalls(s)?.max_ms())),
    stall_metric("stall time per minute", LEAST_MS_PER_MINUTE, |s| {
        Some(stalls(s)?.total_ms() * 60.0 / measured_s(s)?)
    }),
    // The first ones say that ZGC found no room, however short they are.
    other_metric("allocation stalls", Unit::Count, Better::None, |s| {
        Some(stalls(s)?.allocation.count as f64)
    }),
];

/// Only if one of the logs has such lines. Named after them, because only ZGC logs them.
const OUT_OF_MEMORY: Metric =
    other_metric("OutOfMemoryError lines", Unit::Count, Better::NoRise, |s| {
        Some(s.out_of_memory as f64)
    });

/// Only if one of the logs has it. Not judged: it adds up all threads, and most of it can be waits
/// that nobody notices.
const PACING: Metric = other_metric("pacing per minute", Unit::Millis, Better::Neither, |s| {
    Some(s.pacing_ms? * 60.0 / measured_s(s)?)
});

fn stalls(s: &Summary) -> Option<Stalls> {
    let has_none = !can_stall(s.collector) && !hides_stalls(s.collector);
    let none = has_none.then(Stalls::default);
    s.stall_times.or(none)
}

/// Compared in place of the rate when neither log has one.
const FULL_GC_COUNT: Metric = other_metric("full GCs", Unit::Count, Better::Lower, |s| {
    s.pauses.as_ref().map(|_| s.full_gcs as f64)
});

/// The run time, if it says enough to divide by, which is when there is a throughput.
fn measured_s(s: &Summary) -> Option<f64> {
    s.throughput_pct.and(s.wall_s)
}

/// How a figure is shown and judged.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Kind {
    unit: Unit,
    better: Better,
    of_pauses: bool,
    /// A smaller difference is not worse.
    least_change: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unit {
    Millis,
    Percent,
    PerHour,
    Count,
    Allocation,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Delta {
    pub metric: &'static str,
    pub before: Option<f64>,
    pub after: Option<f64>,
    /// `None` if a value is missing or `before` is 0.
    pub change_pct: Option<f64>,
    pub worse: bool,
    kind: Kind,
}

pub fn compare(a: &Summary, b: &Summary) -> Vec<Delta> {
    let have_stalls = can_stall(a.collector) || can_stall(b.collector);
    let stall_metrics = STALL_METRICS.iter().filter(|_| have_stalls);
    let have_pacing = a.pacing_ms.is_some() || b.pacing_ms.is_some();
    let ran_out = a.out_of_memory > 0 || b.out_of_memory > 0;
    METRICS
        .iter()
        .chain(stall_metrics)
        .chain(ran_out.then_some(&OUT_OF_MEMORY))
        .chain(have_pacing.then_some(&PACING))
        .map(|metric| {
            let has_no_rate = [a, b].into_iter().all(|s| measured_s(s).is_none());
            let metric = if metric.kind.unit == Unit::PerHour && has_no_rate {
                &FULL_GC_COUNT
            } else {
                metric
            };
            let (before, after) = ((metric.value)(a), (metric.value)(b));
            let both = before.zip(after);
            Delta {
                metric: metric.name,
                before,
                after,
                change_pct: both
                    .filter(|&(before, _)| before != 0.0)
                    .map(|(before, after)| {
                        if differ(before, after) {
                            (after - before) / before * 100.0
                        } else {
                            0.0
                        }
                    }),
                worse: both.is_some_and(|(before, after)| {
                    differ(before, after)
                        // 0.2 to 0.3 can come out slightly below 0.1.
                        && (after - before).abs() >= metric.kind.least_change - 1e-9
                        && match metric.kind.better {
                            Better::Lower | Better::NoRise => after > before,
                            Better::None => before == 0.0,
                            Better::Higher => after < before,
                            Better::Neither => false,
                        }
                }),
                kind: metric.kind,
            }
        })
        .collect()
}

/// Whether the difference is more than the rounding of binary floating point.
fn differ(a: f64, b: f64) -> bool {
    (a - b).abs() > 1e-9 * a.abs().max(b.abs())
}

/// The metrics that `failures` cannot judge and does not fail for.
pub fn not_compared(deltas: &[Delta]) -> Vec<&'static str> {
    deltas
        .iter()
        .filter(|d| match (d.before, d.after) {
            (Some(_), Some(_)) => false,
            (None, None) => true,
            _ => d.kind.better == Better::Neither,
        })
        .map(|d| d.metric)
        .collect()
}

/// Why `b` does not pass as a change that makes nothing worse by more than `max_pct`.
pub fn failures(deltas: &[Delta], max_pct: f64) -> Vec<String> {
    let mut failures: Vec<String> = deltas.iter().filter_map(|d| failure(d, max_pct)).collect();
    let no_pause_figures = deltas
        .iter()
        .filter(|d| d.kind.of_pauses)
        .all(|d| d.before.is_none() && d.after.is_none());
    if no_pause_figures {
        failures.push("no pause figures to compare in either log".to_string());
    }
    failures
}

fn failure(d: &Delta, max_pct: f64) -> Option<String> {
    let metric = d.metric;
    // What the application allocates is not for the collector to answer for.
    if d.kind.better == Better::Neither {
        return None;
    }
    match (d.before, d.after) {
        (Some(_), None) => Some(format!("{metric} is not available after, only before")),
        (None, Some(_)) => Some(format!("{metric} is not available before, only after")),
        (None, None) => None,
        (Some(_), Some(_)) if !d.worse => None,
        (Some(before), Some(after)) if d.kind.better == Better::NoRise => {
            Some(format!("{metric} rose from {before} to {after}"))
        }
        (Some(_), Some(_)) => {
            let Some(change) = d.change_pct else {
                return Some(format!("{metric} rose from 0"));
            };
            let change = change.abs();
            // Exactly the threshold can come out slightly higher: 1.0 to 1.1 is over 10%.
            (change > max_pct * (1.0 + 1e-9) + 1e-9).then(|| {
                let rounded = format!("{change:.1}");
                let looks_allowed = rounded.parse().is_ok_and(|shown: f64| shown <= max_pct);
                let change = if looks_allowed {
                    change.to_string()
                } else {
                    rounded
                };
                format!("{metric} is worse by {change}%, more than {max_pct}%")
            })
        }
    }
}

/// What makes the comparison doubtful. The names are what the two logs are called.
pub fn doubts(a: &Summary, b: &Summary, names: [&str; 2]) -> Vec<String> {
    let mut doubts = Vec::new();
    for (s, name) in [a, b].into_iter().zip(names) {
        let pauses = s.pauses.as_ref().map_or(0, |p| p.count);
        if pauses < FEW_PAUSES {
            doubts.push(format!(
                "{name}: only {}, too few for reliable percentiles",
                count(pauses, "pause")
            ));
        }
        if s.throughput_pct.is_none() {
            doubts.push(format!(
                "{name}: no throughput or rates per time, {}",
                why_unavailable(s)
            ));
        } else if s.wall_s.is_some_and(|secs| secs < 60.0) {
            doubts.push(format!(
                "{name}: less than 1 minute of run time, too little for reliable rates"
            ));
        }
    }
    if a.collector != b.collector {
        let [before, after] = names;
        doubts.push(format!(
            "the collectors differ: {} in {before}, {} in {after}",
            a.collector, b.collector
        ));
    }
    doubts
}

/// The deltas as a table for a terminal.
pub fn table(deltas: &[Delta]) -> String {
    let row = |cells: [&str; 4], mark: &str| {
        let [metric, before, after, change] = cells;
        let line = format!("{metric:<23}{before:>16}{after:>16}  {change:<24}{mark}");
        format!("{}\n", line.trim_end())
    };
    let mut out = row(["Metric", "Before", "After", "Change"], "");
    for d in deltas {
        let show = |value: Option<f64>| {
            value.map_or_else(
                || "not available".to_string(),
                |value| match d.kind.unit {
                    Unit::Millis => millis(value),
                    Unit::Percent => percent_down(value),
                    Unit::PerHour => format!("{value:.2}"),
                    Unit::Count => value.to_string(),
                    Unit::Allocation => format!("{value:.1} MB/s"),
                },
            )
        };
        let change = match (d.before, d.after, d.change_pct) {
            (_, _, Some(0.0)) => "0.0%".to_string(),
            (_, _, Some(pct)) => format!("{pct:+.1}%"),
            (Some(_), Some(after), None) if after != 0.0 => "from 0".to_string(),
            (Some(_), Some(_), None) => "0.0%".to_string(),
            _ => String::new(),
        };
        // A drop from 99% to 98% is 1% of throughput, and twice the time lost.
        let change = match (d.before, d.after) {
            (Some(before), Some(after)) if d.kind.unit == Unit::Percent => {
                format!("{change} ({:+.2} points)", after - before)
            }
            _ => change,
        };
        // Less than 1% is within what two runs of one setup differ by.
        let is_noise = d.kind.better != Better::NoRise
            && d.change_pct.is_some_and(|pct| pct.abs() < 1.0 - 1e-9);
        let is_marked = d.worse && !is_noise;
        let mark = if is_marked { "worse" } else { "" };
        out.push_str(&row(
            [d.metric, &show(d.before), &show(d.after), &change],
            mark,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Collector;
    use crate::parse::parse;
    use crate::stats::summarize;

    /// 100 pauses of `ms` in 100 s.
    fn summary(ms: f64) -> Summary {
        let mut text = "[0.000s][info][gc] Using G1\n".to_string();
        for id in 0..100 {
            let at = id + 1;
            text.push_str(&format!(
                "[{at}.000s][info][gc] GC({id}) Pause Young (Normal) 60M->6M(64M) {ms:.3}ms\n"
            ));
        }
        summarize(&parse(text.as_bytes()).unwrap())
    }

    fn delta(deltas: &[Delta], metric: &str) -> Delta {
        deltas.iter().find(|d| d.metric == metric).unwrap().clone()
    }

    #[test]
    fn identical_logs_change_nothing() {
        let deltas = compare(&summary(10.0), &summary(10.0));
        let names: Vec<_> = deltas.iter().map(|d| d.metric).collect();
        assert_eq!(
            names,
            [
                "P50 pause",
                "P95 pause",
                "P99 pause",
                "max pause",
                "pause time per minute",
                "throughput",
                "full GCs per hour",
                "allocation rate",
            ]
        );
        assert!(deltas.iter().all(|d| !d.worse), "{deltas:?}");
        // Nothing rises from 0 full GCs.
        let changes: Vec<_> = deltas.iter().filter_map(|d| d.change_pct).collect();
        assert_eq!(changes, [0.0; 7]);
        assert_eq!(failures(&deltas, 0.0), Vec::<String>::new());
    }

    #[test]
    fn longer_pauses_are_worse() {
        let deltas = compare(&summary(10.0), &summary(12.0));
        let p99 = delta(&deltas, "P99 pause");
        assert_eq!((p99.before, p99.after), (Some(10.0), Some(12.0)));
        assert_eq!((p99.change_pct, p99.worse), (Some(20.0), true));
        assert_eq!(delta(&deltas, "pause time per minute").after, Some(720.0));
        assert!(delta(&deltas, "throughput").worse);
        assert!(!delta(&compare(&summary(12.0), &summary(10.0)), "P99 pause").worse);
    }

    #[test]
    fn pauses_that_differ_by_less_than_timers_can_tell_are_not_worse() {
        // 12.5% more, but nobody can notice it.
        let deltas = compare(&summary(0.008), &summary(0.009));
        assert!(table(&deltas).contains("+12.5%"));
        assert_eq!(failures(&deltas, 10.0), Vec::<String>::new());
        assert!(!table(&deltas).contains("worse"));
        let is_worse = |before, after| {
            let deltas = compare(&summary(before), &summary(after));
            ["P50 pause", "P95 pause", "P99 pause", "max pause"].map(|m| delta(&deltas, m).worse)
        };
        assert_eq!(is_worse(0.0, 0.001), [false; 4]);
        assert_eq!(is_worse(0.2, 0.299), [false; 4]);
        assert_eq!(is_worse(0.2, 0.3), [true; 4]);
        assert_eq!(is_worse(10.0, 10.1), [true; 4]);
        // As many pauses of 0.2 ms more are 12 ms per minute.
        let total = |after| {
            delta(
                &compare(&summary(0.1), &summary(after)),
                "pause time per minute",
            )
            .worse
        };
        assert!(!total(0.199));
        assert!(total(0.3));
    }

    #[test]
    fn lower_throughput_is_worse() {
        let (mut a, mut b) = (summary(10.0), summary(10.0));
        (a.throughput_pct, b.throughput_pct) = (Some(99.0), Some(98.0));
        assert!(delta(&compare(&a, &b), "throughput").worse);
        assert!(!delta(&compare(&b, &a), "throughput").worse);
        // Two runs of one setup differ by a few thousandths of a percentage point.
        let mut is_worse = |before, after| {
            (a.throughput_pct, b.throughput_pct) = (Some(before), Some(after));
            let deltas = compare(&a, &b);
            let worse = delta(&deltas, "throughput").worse;
            assert_eq!(failures(&deltas, 0.0).len(), usize::from(worse));
            worse
        };
        assert!(!is_worse(99.99, 99.9801));
        assert!(is_worse(99.99, 99.98));
        assert!(is_worse(50.0, 49.99));
    }

    #[test]
    fn there_is_no_percentage_of_zero() {
        let mut after = summary(10.0);
        after.full_gcs = 1;
        let full = delta(&compare(&summary(10.0), &after), "full GCs per hour");
        assert_eq!(full.before, Some(0.0));
        assert_eq!((full.change_pct, full.worse), (None, true));
    }

    #[test]
    fn allocation_rate_is_never_worse() {
        let (mut a, mut b) = (summary(10.0), summary(10.0));
        (a.alloc_mb_per_s, b.alloc_mb_per_s) = (Some(1.0), Some(9.0));
        assert!(!delta(&compare(&a, &b), "allocation rate").worse);
        assert!(!delta(&compare(&b, &a), "allocation rate").worse);
        assert_eq!(failures(&compare(&a, &b), 0.0), Vec::<String>::new());
    }

    #[test]
    fn different_collectors_are_a_doubt() {
        let mut after = summary(10.0);
        assert_eq!(
            doubts(&summary(10.0), &after, ["a", "b"]),
            Vec::<String>::new()
        );
        after.collector = Collector::Zgc;
        let got = doubts(&summary(10.0), &after, ["a", "b"]);
        assert_eq!(got, ["the collectors differ: G1 in a, ZGC in b"]);
    }
}
