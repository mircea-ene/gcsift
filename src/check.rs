//! Limits for CI. A limit passes only on data that shows it is kept.

use crate::report::NEEDS_UPTIME;
use crate::stats::Summary;
use crate::units::{millis, percent_down};

const MAX_PAUSE: &str = "max pause";
const P99_PAUSE: &str = "P99 pause";
const FULL_GCS: &str = "full GCs";
const THROUGHPUT: &str = "throughput";

const NO_GC: &str = "no GC in this log";
const NO_PAUSES: &str = "the log has no pause data, -Xlog:gc* adds it";
const UNREAD: &str = "the log has GC lines that could not be read";
const TOO_SHORT: &str = "the log covers too little time to measure it";

#[derive(Debug, Clone, Copy, Default)]
pub struct Limits {
    pub max_pause_ms: Option<f64>,
    pub p99_ms: Option<f64>,
    pub max_full_gcs: Option<usize>,
    pub min_throughput_pct: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub name: &'static str,
    pub limit: f64,
    pub actual: Option<f64>,
    pub pass: bool,
    /// Why there is no actual value.
    pub reason: Option<&'static str>,
}

/// One verdict for each limit that is set.
pub fn check(s: &Summary, l: &Limits) -> Vec<Verdict> {
    // Nothing to judge is only good news if every GC line was understood.
    let no_gc = s.gc_events == 0 && s.unrecognized == 0;
    let why_missing = if s.gc_events == 0 {
        UNREAD
    } else if s.pauses.is_none() {
        NO_PAUSES
    } else {
        match s.wall_s {
            None => NEEDS_UPTIME,
            Some(_) => TOO_SHORT,
        }
    };
    let verdict = |name, limit, actual: Option<f64>, is_kept: fn(f64, f64) -> bool| Verdict {
        name,
        limit,
        actual: actual.filter(|_| !no_gc),
        pass: no_gc || actual.is_some_and(|actual| is_kept(actual, limit)),
        reason: if no_gc {
            Some(NO_GC)
        } else {
            actual.is_none().then_some(why_missing)
        },
    };
    let at_most: fn(f64, f64) -> bool = |actual, limit| actual <= limit;
    // Exactly the limit can come out slightly lower.
    let at_least: fn(f64, f64) -> bool = |actual, limit| actual >= limit - 1e-9;
    let pauses = s.pauses.as_ref();
    // A log can have pause data without any full GC, but not without any GC line that was read.
    let full_gcs = (s.gc_events > 0).then_some(s.full_gcs as f64);
    [
        l.max_pause_ms
            .map(|limit| verdict(MAX_PAUSE, limit, pauses.map(|p| p.max_ms), at_most)),
        l.p99_ms
            .map(|limit| verdict(P99_PAUSE, limit, pauses.map(|p| p.p99_ms), at_most)),
        l.max_full_gcs
            .map(|limit| verdict(FULL_GCS, limit as f64, full_gcs, at_most)),
        l.min_throughput_pct
            .map(|limit| verdict(THROUGHPUT, limit, s.throughput_pct, at_least)),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// One `PASS` or `FAIL` line for each verdict.
pub fn lines(verdicts: &[Verdict]) -> String {
    verdicts.iter().map(line).collect()
}

fn line(v: &Verdict) -> String {
    let result = if v.pass { "PASS" } else { "FAIL" };
    let (actual, limit) = match v.name {
        FULL_GCS => (v.actual.map(|n| n.to_string()), v.limit.to_string()),
        THROUGHPUT => {
            // Rounding must not make the value look like it is on the other side of the limit.
            let shown = v.actual.map(|pct| {
                let rounded = percent_down(pct);
                let looks_kept = rounded
                    .strip_suffix('%')
                    .and_then(|number| number.parse::<f64>().ok())
                    .is_some_and(|number| number >= v.limit);
                if looks_kept == v.pass {
                    rounded
                } else {
                    format!("{pct}%")
                }
            });
            (shown, format!("at least {}%", v.limit))
        }
        _ => match v.actual {
            // Different values that round to the same text are shown in full.
            Some(ms) if ms != v.limit && format!("{ms:.3}") == format!("{:.3}", v.limit) => {
                (Some(format!("{ms} ms")), format!("{} ms", v.limit))
            }
            actual => (actual.map(millis), millis(v.limit)),
        },
    };
    let actual = actual.unwrap_or_else(|| {
        let reason = v.reason.unwrap_or_default();
        if v.pass {
            reason.to_string()
        } else {
            format!("not available, {reason}")
        }
    });
    format!("{result}  {}: {actual} (limit {limit})\n", v.name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse;
    use crate::stats::summarize;

    const ALL: Limits = Limits {
        max_pause_ms: Some(10.0),
        p99_ms: Some(10.0),
        max_full_gcs: Some(1),
        min_throughput_pct: Some(99.0),
    };

    fn verdicts(lines: &str, limits: &Limits) -> Vec<Verdict> {
        let text = format!("[0.000s][info][gc] Using G1\n{lines}");
        check(&summarize(&parse(text.as_bytes()).unwrap()), limits)
    }

    fn passes(verdicts: &[Verdict]) -> Vec<bool> {
        verdicts.iter().map(|v| v.pass).collect()
    }

    fn reasons(verdicts: &[Verdict]) -> Vec<Option<&str>> {
        verdicts.iter().map(|v| v.reason).collect()
    }

    const FULL: &str = "Pause Full (System.gc()) 60M->6M(64M)";

    #[test]
    fn a_value_equal_to_the_limit_passes() {
        // 10 ms of 1 s is 99% throughput, which binary floating point puts just below.
        let lines = format!("[1.000s][info][gc] GC(0) {FULL} 10.000ms\n");
        let got = verdicts(&lines, &ALL);
        assert_eq!(passes(&got), [true; 4], "{got:?}");
        assert_eq!(got[0].actual, Some(10.0));
        assert_eq!(got[2].actual, Some(1.0));
    }

    #[test]
    fn a_value_past_the_limit_fails() {
        let lines = format!(
            "[0.500s][info][gc] GC(0) {FULL} 10.001ms\n[1.000s][info][gc] GC(1) {FULL} 10.001ms\n"
        );
        let got = verdicts(&lines, &ALL);
        assert_eq!(passes(&got), [false; 4], "{got:?}");
        assert_eq!(reasons(&got), [None; 4]);
    }

    #[test]
    fn only_the_limits_that_are_set_are_checked() {
        let got = verdicts(
            "",
            &Limits {
                p99_ms: Some(1.0),
                ..Limits::default()
            },
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "P99 pause");
    }

    #[test]
    fn a_log_without_gc_passes_and_says_so() {
        let got = verdicts("[9.000s][info][gc,init] Version: 17\n", &ALL);
        assert_eq!(passes(&got), [true; 4]);
        assert_eq!(reasons(&got), [Some(NO_GC); 4]);
    }

    #[test]
    fn gc_without_pause_data_fails_the_pause_and_throughput_limits() {
        let got = verdicts(
            "[9.000s][info][gc] GC(0) Concurrent Mark Cycle 5.000ms\n",
            &ALL,
        );
        assert_eq!(passes(&got), [false, false, true, false]);
        assert_eq!(
            reasons(&got),
            [Some(NO_PAUSES), Some(NO_PAUSES), None, Some(NO_PAUSES)]
        );
    }

    #[test]
    fn a_log_whose_only_gc_lines_cannot_be_read_fails() {
        let got = verdicts("[9.000s][info][gc] GC(0) Pause Mystery 9000.000ms\n", &ALL);
        assert_eq!(passes(&got), [false; 4]);
        assert_eq!(reasons(&got), [Some(UNREAD); 4]);
    }

    #[test]
    fn throughput_without_a_time_to_measure_fails() {
        let limits = Limits {
            min_throughput_pct: Some(0.0),
            ..Limits::default()
        };
        let pause = "GC(0) Pause Young (Normal) 60M->6M(64M) 1.000ms";
        let text = format!("[gc] Using G1\n[gc] {pause}\n");
        let got = check(&summarize(&parse(text.as_bytes()).unwrap()), &limits);
        assert_eq!(
            (passes(&got), reasons(&got)),
            (vec![false], vec![Some(NEEDS_UPTIME)])
        );
        let got = verdicts(&format!("[0.000s][info][gc] {pause}\n"), &limits);
        assert_eq!(
            (passes(&got), reasons(&got)),
            (vec![false], vec![Some(TOO_SHORT)])
        );
    }
}
