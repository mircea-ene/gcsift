//! Limits for CI. A limit passes only on data that shows it is kept.

use std::borrow::Cow;

use crate::collector::{can_stall, has_full_gcs, hides_stalls};
use crate::report::NEEDS_UPTIME;
use crate::stats::{Pacing, Summary};
use crate::units::{count, millis, percent_down, share_of_its_run_time, share_of_run_time};

const MAX_PAUSE: &str = "max pause";
const P99_PAUSE: &str = "P99 pause";
const LONGEST_STALL: &str = "longest stall";
const PACING: &str = "pacing";
const OUT_OF_MEMORY: &str = "out of memory";
const FULL_GCS: &str = "full GCs";
const THROUGHPUT: &str = "throughput";

const NO_GC: &str = "no GC in this log";
const NO_PAUSES: &str = "the log has no pause data, -Xlog:gc* adds it";
const NO_STALLS: &str = "the log does not show stalls, -Xlog:gc* adds them";
const HIDDEN_STALLS: &str = "this collector does not log single waits";
const NO_STALL_LIMIT: &str = "not checked without --max-stall, --max-pause or --p99";
const TOO_SHORT: &str = "the log covers too little time to measure it";

#[derive(Debug, Clone, Copy, Default)]
pub struct Limits {
    pub max_pause_ms: Option<f64>,
    pub p99_ms: Option<f64>,
    pub max_full_gcs: Option<usize>,
    pub min_throughput_pct: Option<f64>,
    /// Without it, stalls must keep `max_pause_ms`, or else `p99_ms`. If neither is set, they only
    /// get a note.
    pub max_stall_ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub name: &'static str,
    /// `None` for what is said without a limit. That is a note if it passes.
    pub limit: Option<f64>,
    pub actual: Option<f64>,
    pub pass: bool,
    /// Why there is no actual value, or why it cannot be trusted.
    pub reason: Option<Cow<'static, str>>,
}

/// One verdict for each limit that is set. A limit fails if pauses or stalls are known to be
/// missing. An application that ran out of memory fails whatever the limits are, and stalls that no
/// limit was set for get a note. So does pacing that takes much time, for which there is no limit.
pub fn check(s: &Summary, l: &Limits) -> Vec<Verdict> {
    // Nothing to judge is only good news if there is no sign of GC.
    let no_gc = !s.may_have_gc && s.unrecognized == 0;
    let why_no_value = s
        .incomplete
        .clone()
        .map_or_else(|| Cow::from(why_unavailable(s)), Cow::from);
    let verdict = |name, limit, actual: Option<f64>, is_kept: fn(f64, f64) -> bool| {
        let is_kept = no_gc || actual.is_some_and(|actual| is_kept(actual, limit));
        let reason = match &s.incomplete {
            // A limit that fails anyway has said enough.
            Some(missing) if is_kept => Some(Cow::from(missing.clone())),
            _ if no_gc => Some(Cow::from(NO_GC)),
            _ => actual.is_none().then(|| why_no_value.clone()),
        };
        Verdict {
            name,
            limit: Some(limit),
            actual: actual.filter(|_| !no_gc),
            pass: is_kept && s.incomplete.is_none(),
            reason,
        }
    };
    let at_most: fn(f64, f64) -> bool = |actual, limit| actual <= limit;
    // Exactly the limit can come out slightly lower.
    let at_least: fn(f64, f64) -> bool = |actual, limit| actual >= limit - 1e-9;
    let longest_stall_ms = match s.stall_times {
        None if can_stall(s.collector) || hides_stalls(s.collector) => None,
        stalls => Some(stalls.map_or(0.0, |stalls| stalls.max_ms())),
    };
    let stall = |limit| {
        let mut verdict = verdict(LONGEST_STALL, limit, longest_stall_ms, at_most);
        if longest_stall_ms.is_none() && s.incomplete.is_none() && !no_gc {
            verdict.reason = Some(Cow::from(if hides_stalls(s.collector) {
                HIDDEN_STALLS
            } else {
                NO_STALLS
            }));
        }
        verdict
    };
    // A thread that waits for 10 s is as bad as a pause of 10 s for whoever waits for the thread.
    let stall_limit = l.max_stall_ms.or(l.max_pause_ms).or(l.p99_ms);
    let has_nothing_to_say = no_gc || longest_stall_ms == Some(0.0) || hides_stalls(s.collector);
    let stall = match stall_limit {
        Some(limit) => (l.max_stall_ms.is_some() || !has_nothing_to_say).then(|| stall(limit)),
        None => (!has_nothing_to_say).then(|| Verdict {
            name: LONGEST_STALL,
            limit: None,
            actual: longest_stall_ms,
            pass: true,
            reason: Some(Cow::from(match longest_stall_ms {
                Some(_) => NO_STALL_LIMIT,
                None => NO_STALLS,
            })),
        }),
    };
    let out_of_memory = (s.out_of_memory > 0).then_some(Verdict {
        name: OUT_OF_MEMORY,
        limit: None,
        actual: Some(s.out_of_memory as f64),
        pass: false,
        reason: None,
    });
    let pacing = s.notable_pacing().map(|pacing| {
        let (ms, whose, share) = match pacing {
            Pacing::WorstThread { ms, share_pct, run } => (
                ms,
                "for the thread that waited longest",
                share_pct.map(|share| share_of_its_run_time(share, run)),
            ),
            Pacing::AllThreads { ms, share_pct } => (
                ms,
                "added up over all threads",
                share_pct.map(share_of_run_time),
            ),
        };
        let share = share.map_or_else(String::new, |share| format!(" ({share})"));
        Verdict {
            name: PACING,
            limit: None,
            actual: Some(ms),
            pass: true,
            reason: Some(Cow::from(format!(
                "{whose}{share}, not in the pauses or the throughput"
            ))),
        }
    });
    let pauses = s.pauses.as_ref();
    // Full GCs are pauses, unless the collector has none at all.
    let shows_full_gcs = pauses.is_some() || !has_full_gcs(s.collector);
    let full_gcs = shows_full_gcs.then_some(s.full_gcs as f64);
    [
        out_of_memory,
        l.max_pause_ms
            .map(|limit| verdict(MAX_PAUSE, limit, pauses.map(|p| p.max_ms), at_most)),
        l.p99_ms
            .map(|limit| verdict(P99_PAUSE, limit, pauses.map(|p| p.p99_ms), at_most)),
        stall,
        l.max_full_gcs
            .map(|limit| verdict(FULL_GCS, limit as f64, full_gcs, at_most)),
        l.min_throughput_pct
            .map(|limit| verdict(THROUGHPUT, limit, s.throughput_pct, at_least)),
        pacing,
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Why a log has no value for a pause figure or for what is computed from them.
pub(crate) fn why_unavailable(s: &Summary) -> &'static str {
    if s.pauses.is_none() {
        NO_PAUSES
    } else if let Some(why) = s.why_no_run_time() {
        why
    } else if s.wall_s.is_none() {
        NEEDS_UPTIME
    } else {
        TOO_SHORT
    }
}

/// One `PASS`, `FAIL` or `NOTE` line for each verdict.
pub fn lines(verdicts: &[Verdict]) -> String {
    verdicts.iter().map(line).collect()
}

fn line(v: &Verdict) -> String {
    let result = if v.pass { "PASS" } else { "FAIL" };
    let Some(limit) = v.limit else {
        return line_without_limit(v);
    };
    let (actual, limit) = match v.name {
        FULL_GCS => (v.actual.map(|n| n.to_string()), limit.to_string()),
        THROUGHPUT => {
            // Rounding must not make the value look like it is on the other side of the limit.
            let shown = v.actual.map(|pct| {
                let rounded = percent_down(pct);
                let looks_kept = rounded
                    .strip_suffix('%')
                    .and_then(|number| number.parse::<f64>().ok())
                    .is_some_and(|number| number >= limit);
                if looks_kept == (v.pass || v.reason.is_some()) {
                    rounded
                } else {
                    format!("{pct}%")
                }
            });
            (shown, format!("at least {limit}%"))
        }
        _ => match v.actual {
            // Different values that round to the same text are shown in full.
            Some(ms)
                if ms != limit
                    && (millis(ms) == millis(limit)
                        || format!("{ms:.3}") == format!("{limit:.3}")) =>
            {
                (Some(format!("{ms} ms")), format!("{limit} ms"))
            }
            actual => (actual.map(millis), millis(limit)),
        },
    };
    let reason = v.reason.as_deref().unwrap_or_default();
    let actual = match actual {
        // A value within the limit that still fails needs its reason too.
        Some(actual) if !reason.is_empty() => format!("{actual}, but {reason}"),
        Some(actual) => actual,
        None if v.pass => reason.to_string(),
        None => format!("not available, {reason}"),
    };
    format!("{result}  {}: {actual} (limit {limit})\n", v.name)
}

fn line_without_limit(v: &Verdict) -> String {
    let result = if v.pass { "NOTE" } else { "FAIL" };
    let reason = v.reason.as_deref().unwrap_or_default();
    let what = match v.actual {
        Some(n) if v.name == OUT_OF_MEMORY => format!(
            "{} failed with an OutOfMemoryError",
            count(n as u64, "allocation")
        ),
        Some(ms) => format!("{}, {reason}", millis(ms)),
        None => format!("not available, {reason}"),
    };
    format!("{result}  {}: {what}\n", v.name)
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
        max_stall_ms: None,
    };

    fn verdicts(lines: &str, limits: &Limits) -> Vec<Verdict> {
        let text = format!("[0.000s][info][gc] Using G1\n{lines}");
        check(&summarize(&parse(text.as_bytes()).unwrap()), limits)
    }

    fn passes(verdicts: &[Verdict]) -> Vec<bool> {
        verdicts.iter().map(|v| v.pass).collect()
    }

    fn reasons(verdicts: &[Verdict]) -> Vec<Option<&str>> {
        verdicts.iter().map(|v| v.reason.as_deref()).collect()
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
        assert_eq!(passes(&got), [false; 4]);
        assert_eq!(reasons(&got), [Some(NO_PAUSES); 4]);
    }

    #[test]
    fn a_log_whose_only_gc_lines_cannot_be_read_fails() {
        let got = verdicts("[9.000s][info][gc] GC(0) Pause Mystery 9000.000ms\n", &ALL);
        assert_eq!(passes(&got), [false; 4]);
        let unread = "the log has a pause that could not be read";
        assert_eq!(reasons(&got), [Some(unread); 4]);
    }

    #[test]
    fn a_line_that_may_be_about_gc_is_no_log_without_gc() {
        let text = "[0.000s][info][gc] Using G1\n";
        let mut s = summarize(&parse(text.as_bytes()).unwrap());
        s.unrecognized = 1;
        assert_eq!(passes(&check(&s, &ALL)), [false; 4]);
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
