//! Numbers computed from a parsed log.

use std::cmp::Ordering;
use std::collections::HashMap;

use serde::{Serialize, Serializer};

use crate::collector;
use crate::model::{Clock, Collector, Event, Kind, Log, Stalls, Unfinished, WorstPacing};

const LONGEST: usize = 5;

/// With fewer, what was allocated before the first cycle and after the last one, which is not
/// counted, is too large a part.
pub(crate) const MIN_CYCLES: usize = 10;

/// What `by_cause` calls pauses that log no cause, such as Remark and Cleanup.
pub(crate) const NO_CAUSE: &str = "(no cause)";

/// Durations of a set of pauses, in milliseconds. Percentiles use nearest rank.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PauseStats {
    pub count: usize,
    pub total_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
    pub avg_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub p999_ms: f64,
}

/// What a report says about a log. `None` means the log does not give the value.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Summary {
    pub collector: Collector,
    pub jdk: Option<String>,
    /// `None` in a mixed log.
    pub runs: Option<u32>,
    pub wall_s: Option<f64>,
    /// The clock of the times in `longest`.
    pub clock: Option<Clock>,
    /// Share of the run time not spent in GC pauses. Safepoints are not counted.
    pub throughput_pct: Option<f64>,
    pub pauses: Option<PauseStats>,
    /// Whether there may have been GC, though `pauses` may have nothing of it.
    #[serde(skip)]
    pub may_have_gc: bool,
    /// Lines of several JVMs are mixed, so there is no run time, throughput or allocation rate.
    #[serde(skip)]
    pub mixed: bool,
    #[serde(skip)]
    pub times_unclear: bool,
    #[serde(skip)]
    pub cut_off: bool,
    #[serde(skip)]
    pub missing_file: bool,
    pub full_gcs: usize,
    /// Only for Shenandoah.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degenerated_gcs: Option<usize>,
    /// Pauses by cause, by total time, largest first.
    #[serde(serialize_with = "causes_as_objects")]
    pub by_cause: Vec<(String, PauseStats)>,
    /// The longest pauses, at most 5, longest first.
    pub longest: Vec<Event>,
    /// Allocation rate in MiB per second.
    pub alloc_mb_per_s: Option<f64>,
    /// What the cycles lack to tell the allocation rate. `None` for collectors without cycles.
    #[serde(skip)]
    pub no_allocation: Option<NoAllocation>,
    pub safepoint_total_ms: Option<f64>,
    pub max_time_to_safepoint_ms: Option<f64>,
    /// How often single threads had to wait. Not in the pauses or the throughput. `None` if the log
    /// would not show it, as that of Shenandoah, and 0 for collectors that cannot stall threads.
    pub stalls: Option<u64>,
    /// `None` also for collectors that cannot stall threads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stall_times: Option<Stalls>,
    /// How long threads were slowed down, added up over all of them, at least. Not in the pauses or
    /// the throughput. `None` if the log does not have it.
    #[serde(rename = "pacing_total_ms", skip_serializing_if = "Option::is_none")]
    pub pacing_ms: Option<f64>,
    /// How long the thread that waited longest was slowed down, at least, and which share of its
    /// JVM's run time that is, in the run with the largest share. `None` if the log does not tell
    /// the threads apart, as with JDK 25. The share is also `None` without a run time.
    #[serde(
        rename = "pacing_worst_thread_ms",
        skip_serializing_if = "Option::is_none"
    )]
    pub worst_pacing_ms: Option<f64>,
    #[serde(
        rename = "pacing_worst_thread_pct",
        skip_serializing_if = "Option::is_none"
    )]
    pub worst_pacing_pct: Option<f64>,
    /// Which run that is, if there are several.
    #[serde(skip)]
    pub worst_pacing_run: Option<u32>,
    /// Collections that ran beside the application, by cause, most frequent first.
    #[serde(
        rename = "collections_by_cause",
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "cycles_as_objects"
    )]
    pub cycles: Vec<(String, usize)>,
    #[serde(skip)]
    pub unread_stalls: u64,
    /// Allocations that failed with an `OutOfMemoryError`, as far as the log has them.
    #[serde(skip)]
    pub out_of_memory: u64,
    pub unrecognized: u64,
    #[serde(skip)]
    pub unread_pauses: u64,
    #[serde(skip)]
    pub unfinished: Vec<Unfinished>,
    pub warnings: Vec<String>,
    /// The maximum heap of each run, in order.
    pub max_heap_kb: Vec<Option<u64>>,
}

/// Why the cycles of a log do not tell what was allocated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoAllocation {
    /// Not all of them have their tables.
    NoTables,
    /// There are only so many, less than `MIN_CYCLES`.
    FewCycles(usize),
    /// Too little was allocated after the first cycle of a run.
    BeforeFirst,
}

/// How long threads were slowed down, by what the log can tell.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Pacing {
    WorstThread {
        ms: f64,
        share_pct: Option<f64>,
        run: Option<u32>,
    },
    AllThreads {
        ms: f64,
        share_pct: Option<f64>,
    },
}

impl Summary {
    /// Why there is no run time although the log has times.
    pub(crate) fn why_no_run_time(&self) -> Option<&'static str> {
        if self.mixed {
            Some("lines of several JVMs are mixed in this log")
        } else {
            self.times_unclear
                .then_some("the order of the JVM runs in this log is not clear")
        }
    }

    /// The time in which threads were slowed down, as a share of the run time. The first is a sum
    /// over all threads, so this can be over 100%.
    pub(crate) fn pacing_share_pct(&self) -> Option<f64> {
        let run_time_s = self.wall_s.filter(|_| self.throughput_pct.is_some())?;
        Some(self.pacing_ms? / 10.0 / run_time_s)
    }

    /// The time in which threads were slowed down, if it is enough to speak of. That of a single
    /// thread decides if the log has it: a sum over many threads can be large without any harm.
    pub(crate) fn notable_pacing(&self) -> Option<Pacing> {
        const LEAST_PCT: f64 = 5.0;
        /// If there is no run time to compare with.
        const LEAST_MS: f64 = 1000.0;
        let is_enough = |ms: f64, share_pct: Option<f64>| {
            share_pct.map_or(ms >= LEAST_MS, |share| share >= LEAST_PCT)
        };
        if let Some(ms) = self.worst_pacing_ms {
            let share_pct = self.worst_pacing_pct;
            return is_enough(ms, share_pct).then_some(Pacing::WorstThread {
                ms,
                share_pct,
                run: self.worst_pacing_run,
            });
        }
        let ms = self.pacing_ms?;
        let share_pct = self.pacing_share_pct();
        is_enough(ms, share_pct).then_some(Pacing::AllThreads { ms, share_pct })
    }

    /// Why pauses or stalls are missing from the numbers, if some are known to be.
    pub fn missing_pauses(&self) -> Option<String> {
        if let Some(last) = self.unfinished.last() {
            Some(if last.at_end {
                format!("the log ends inside {}", last.name)
            } else {
                format!("the log has no end for {}", last.name)
            })
        } else if self.unread_pauses > 0 {
            Some("the log has a pause that could not be read".into())
        } else if self.unread_stalls > 0 {
            Some("the log has a stall that could not be read".into())
        } else if self.missing_file {
            Some("a file of the log is missing".into())
        } else {
            self.cut_off.then(|| "the log is cut off".into())
        }
    }
}

/// The nearest-rank percentile of values in ascending order. `None` if there are none.
pub fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    let last = sorted.len().checked_sub(1)?;
    let rank = p * sorted.len() as f64 / 100.0;
    // Without the allowance, 99.9 of 1000 values would round up to the 1000th.
    let index = (rank - rank * 1e-12).ceil() as usize;
    Some(sorted[index.saturating_sub(1).min(last)])
}

pub fn summarize(log: &Log) -> Summary {
    let worst_pacing = log.worst_pacing.iter().max_by(|a, b| {
        // A run without a share is below all others.
        let by_share = a.share_pct().partial_cmp(&b.share_pct());
        by_share
            .unwrap_or(Ordering::Equal)
            .then(a.ms.total_cmp(&b.ms))
    });
    let mut durations = Vec::new();
    let mut causes: HashMap<&str, Vec<f64>> = HashMap::new();
    let mut longest: Vec<&Event> = Vec::with_capacity(LONGEST + 1);
    let (mut full_gcs, mut degenerated_gcs) = (0, 0);
    let mut cycles: HashMap<&str, usize> = HashMap::new();
    for event in log
        .events
        .iter()
        .filter(|e| !e.is_pause() && e.heap.is_some())
    {
        // Shenandoah frees memory twice in a cycle, and only the first of these has the cause.
        let Some(cause) = event.cause.as_deref() else {
            continue;
        };
        *cycles.entry(cause).or_default() += 1;
    }
    let mut cycles: Vec<(String, usize)> = cycles
        .into_iter()
        .map(|(cause, number)| (cause.to_string(), number))
        .collect();
    cycles.sort_by(|(a, x), (b, y)| y.cmp(x).then_with(|| a.cmp(b)));
    for event in log.events.iter().filter(|e| e.is_pause()) {
        let cause = event.cause.as_deref().unwrap_or(NO_CAUSE);
        durations.push(event.duration_ms);
        causes.entry(cause).or_default().push(event.duration_ms);
        full_gcs += usize::from(event.kind == Kind::Full);
        degenerated_gcs += usize::from(event.kind == Kind::Degenerated);
        // After any of the same length, so that ties stay in log order.
        let at = longest.partition_point(|e| e.duration_ms >= event.duration_ms);
        if at < LONGEST {
            longest.insert(at, event);
            longest.truncate(LONGEST);
        }
    }
    let pauses = pause_stats(durations);
    let mut by_cause: Vec<(String, PauseStats)> = causes
        .into_iter()
        .filter_map(|(cause, durations)| Some((cause.to_string(), pause_stats(durations)?)))
        .collect();
    by_cause.sort_by(|(a, x), (b, y)| y.total_ms.total_cmp(&x.total_ms).then_with(|| a.cmp(b)));

    let wall_s = log.wall_s.filter(|&s| s > time_of_lone_pauses(&log.events));
    let throughput_pct = wall_s.zip(pauses.as_ref()).map(|(wall_s, pauses)| {
        (100.0 * (1.0 - pauses.total_ms / 1000.0 / wall_s)).clamp(0.0, 100.0)
    });
    let (allocated_kb, no_allocation) = if collector::hides_allocation(log.collector) {
        let allocated = allocated_in_cycles_kb(&log.events);
        (allocated.ok(), allocated.err())
    } else {
        (allocated_kb(&log.events), None)
    };
    let alloc_mb_per_s = wall_s
        .zip(allocated_kb)
        .map(|(wall_s, kb)| kb as f64 / 1024.0 / wall_s);
    let stalls = collector::can_stall(log.collector).then_some(log.stalls);
    let stalls = stalls.map(|stalls| stalls.are_logged.then_some(stalls));
    let safepoints = (!log.safepoints.is_empty()).then_some(&log.safepoints);

    Summary {
        collector: log.collector,
        jdk: log.jdk.clone(),
        runs: (!log.mixed).then_some(log.runs),
        wall_s: log.wall_s,
        clock: log.clock,
        throughput_pct,
        pauses,
        may_have_gc: log.may_have_gc,
        mixed: log.mixed,
        times_unclear: log.times_unclear,
        cut_off: log.cut_off,
        missing_file: log.missing_file,
        full_gcs,
        degenerated_gcs: (log.collector == Collector::Shenandoah).then_some(degenerated_gcs),
        by_cause,
        longest: longest.into_iter().cloned().collect(),
        alloc_mb_per_s,
        no_allocation,
        safepoint_total_ms: safepoints.map(|all| all.iter().map(|s| s.total_ms).sum()),
        max_time_to_safepoint_ms: safepoints
            .map(|all| all.iter().map(|s| s.reaching_ms).fold(0.0, f64::max)),
        stalls: if collector::hides_stalls(log.collector) {
            None
        } else {
            stalls.map_or(Some(0), |stalls| Some(stalls?.count()))
        },
        stall_times: stalls.flatten(),
        pacing_ms: log.pacing_ms,
        worst_pacing_ms: worst_pacing.map(|worst| worst.ms),
        worst_pacing_pct: worst_pacing.and_then(WorstPacing::share_pct),
        worst_pacing_run: worst_pacing.filter(|_| log.runs > 1).map(|worst| worst.run),
        cycles,
        unread_stalls: log.stalls.unread,
        out_of_memory: log.stalls.out_of_memory,
        unrecognized: log.unrecognized,
        unread_pauses: log.unread_pauses,
        unfinished: log.unfinished.clone(),
        warnings: log.warnings.clone(),
        max_heap_kb: log.max_heap_kb.clone(),
    }
}

/// The most run time, in seconds, that a log can have if each run shows only one pause and
/// nothing around it. Such a log says nothing about the time between pauses.
fn time_of_lone_pauses(events: &[Event]) -> f64 {
    /// Timestamps are rounded to milliseconds, at both ends of the pause.
    const ROUNDING_S: f64 = 0.001 + 1e-9;
    let mut longest: HashMap<u32, f64> = HashMap::new();
    for event in events.iter().filter(|e| e.is_pause()) {
        let longest = longest.entry(event.run).or_default();
        *longest = longest.max(event.duration_ms);
    }
    longest.values().map(|ms| ms / 1000.0 + ROUNDING_S).sum()
}

/// Writes `{"cause": .., "count": .., ..}` instead of a pair for each cause.
fn causes_as_objects<S: Serializer>(
    by_cause: &[(String, PauseStats)],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Entry<'a> {
        cause: &'a str,
        #[serde(flatten)]
        stats: &'a PauseStats,
    }
    serializer.collect_seq(by_cause.iter().map(|(cause, stats)| Entry { cause, stats }))
}

/// Writes `{"cause": .., "count": ..}` instead of a pair for each cause.
fn cycles_as_objects<S: Serializer>(
    cycles: &[(String, usize)],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Entry<'a> {
        cause: &'a str,
        count: usize,
    }
    serializer.collect_seq(
        cycles
            .iter()
            .map(|&(ref cause, count)| Entry { cause, count }),
    )
}

fn pause_stats(mut durations: Vec<f64>) -> Option<PauseStats> {
    durations.sort_unstable_by(f64::total_cmp);
    let total_ms: f64 = durations.iter().sum();
    Some(PauseStats {
        count: durations.len(),
        total_ms,
        min_ms: *durations.first()?,
        max_ms: *durations.last()?,
        avg_ms: total_ms / durations.len() as f64,
        p50_ms: percentile(&durations, 50.0)?,
        p95_ms: percentile(&durations, 95.0)?,
        p99_ms: percentile(&durations, 99.0)?,
        p999_ms: percentile(&durations, 99.9)?,
    })
}

/// How much the heap grew from the end of one event to the start of the next, within each run.
/// Shrinking counts as nothing. `None` if no run has two events with a heap.
fn allocated_kb(events: &[Event]) -> Option<u64> {
    let mut previous: Option<(u32, u64)> = None;
    let mut allocated = None;
    for (run, heap) in events.iter().filter_map(|e| Some((e.run, e.heap?))) {
        if let Some((previous_run, after_kb)) = previous
            && previous_run == run
        {
            *allocated.get_or_insert(0) += heap.before_kb.saturating_sub(after_kb);
        }
        previous = Some((run, heap.after_kb));
    }
    allocated
}

/// What the log says was allocated during cycles and between them. All cycles must tell, except that
/// a run whose first lines are missing can begin with the ends of some that do not. There must be
/// enough of them, and two in one run. A JVM may have allocated more before its first cycle, which
/// can be missing here, than after it: then this says nothing.
fn allocated_in_cycles_kb(events: &[Event]) -> Result<u64, NoAllocation> {
    let (mut allocated, mut has_two) = (0_u64, false);
    let mut number = 0;
    let mut before_first_kb = 0_u64;
    for events in events.chunk_by(|a, b| a.run == b.run) {
        let mut least_id = None;
        let mut last_id = None;
        for cycle in events.iter().filter(|e| e.heap.is_some()) {
            // Shenandoah can log the heap several times in a cycle.
            let is_next = last_id.replace(cycle.gc_id) != Some(cycle.gc_id);
            match (cycle.allocated_kb, least_id) {
                (Some(kb), known) => {
                    if let (Some(0), Some(heap), true) = (cycle.gc_id, cycle.heap, is_next) {
                        before_first_kb = before_first_kb.saturating_add(heap.before_kb);
                    }
                    allocated = allocated.saturating_add(kb);
                    number += usize::from(is_next);
                    has_two |= is_next && known.is_some();
                    least_id = known.or(Some(cycle.gc_id)).min(Some(cycle.gc_id));
                }
                (None, Some(least_id)) if cycle.gc_id > least_id => {
                    return Err(NoAllocation::NoTables);
                }
                (None, _) => {}
            }
        }
        let has_cycles = events.iter().any(|e| e.heap.is_some());
        if has_cycles && least_id.is_none() {
            return Err(NoAllocation::NoTables);
        }
    }
    if number == 0 {
        Err(NoAllocation::NoTables)
    } else if number < MIN_CYCLES {
        Err(NoAllocation::FewCycles(number))
    } else if !has_two || allocated < before_first_kb {
        Err(NoAllocation::BeforeFirst)
    } else {
        Ok(allocated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Heap, Safepoint, Stalls};

    fn pause(duration_ms: f64) -> Event {
        Event {
            run: 1,
            gc_id: None,
            time: None,
            kind: Kind::Young,
            name: "Pause Young (Normal)".to_string(),
            cause: None,
            duration_ms,
            heap: None,
            old_generation: None,
            evacuation_failure: None,
            allocated_kb: None,
            large_object: None,
        }
    }

    fn concurrent(duration_ms: f64) -> Event {
        Event {
            kind: Kind::Concurrent,
            ..pause(duration_ms)
        }
    }

    fn caused(cause: &str, duration_ms: f64) -> Event {
        Event {
            cause: Some(cause.to_string()),
            ..pause(duration_ms)
        }
    }

    fn heap(run: u32, before_kb: u64, after_kb: u64) -> Event {
        Event {
            run,
            heap: Some(Heap {
                before_kb,
                after_kb,
                total_kb: None,
            }),
            ..pause(1.0)
        }
    }

    fn log(wall_s: Option<f64>, events: Vec<Event>) -> Log {
        Log {
            collector: Collector::G1,
            jdk: None,
            runs: 1,
            wall_s,
            clock: None,
            events,
            stalls: Stalls::default(),
            pacing_ms: None,
            worst_pacing: Vec::new(),
            safepoints: Vec::new(),
            unrecognized: 0,
            unread_pauses: 0,
            unfinished: Vec::new(),
            may_have_gc: false,
            mixed: false,
            times_unclear: false,
            cut_off: false,
            missing_file: false,
            warnings: Vec::new(),
            max_heap_kb: vec![None],
        }
    }

    fn up_to(n: u32) -> Vec<f64> {
        (1..=n).map(f64::from).collect()
    }

    #[test]
    fn percentile_takes_the_nearest_rank() {
        let values = up_to(100);
        assert_eq!(percentile(&values, 50.0), Some(50.0));
        assert_eq!(percentile(&values, 95.0), Some(95.0));
        assert_eq!(percentile(&values, 99.0), Some(99.0));
        assert_eq!(percentile(&values, 99.9), Some(100.0));
        assert_eq!(percentile(&values, 0.0), Some(1.0));
        assert_eq!(percentile(&values, 100.0), Some(100.0));
    }

    #[test]
    fn percentile_is_not_pushed_up_by_rounding_error() {
        // 99.9 / 100 * 1000 is just above 999 in binary floating point.
        assert_eq!(percentile(&up_to(1000), 99.9), Some(999.0));
        assert_eq!(percentile(&up_to(3_000_000), 99.9), Some(2_997_000.0));
    }

    #[test]
    fn percentile_of_one_value_and_of_none() {
        assert_eq!(percentile(&[7.0], 50.0), Some(7.0));
        assert_eq!(percentile(&[7.0], 99.9), Some(7.0));
        assert_eq!(percentile(&[], 50.0), None);
    }

    #[test]
    fn pause_statistics_cover_unsorted_pauses() {
        let events = [30.0, 10.0, 20.0, 40.0].map(pause).to_vec();
        let stats = summarize(&log(None, events)).pauses.unwrap();
        assert_eq!(
            stats,
            PauseStats {
                count: 4,
                total_ms: 100.0,
                min_ms: 10.0,
                max_ms: 40.0,
                avg_ms: 25.0,
                p50_ms: 20.0,
                p95_ms: 40.0,
                p99_ms: 40.0,
                p999_ms: 40.0,
            }
        );
    }

    #[test]
    fn throughput_is_the_time_outside_pauses() {
        let s = summarize(&log(Some(10.0), vec![pause(100.0), pause(300.0)]));
        assert_eq!(s.throughput_pct, Some(96.0));
    }

    #[test]
    fn throughput_never_goes_below_zero() {
        let s = summarize(&log(Some(4.0), vec![pause(3010.0), pause(2000.0)]));
        assert_eq!(s.throughput_pct, Some(0.0));
    }

    #[test]
    fn a_first_pause_longer_than_the_logged_time_counts_from_its_start() {
        let text = "\
[100.000s][info][gc] Using G1
[100.000s][info][gc] GC(9) Pause Full (G1 Compaction Pause) 61M->6M(64M) 5000.000ms
[101.000s][info][gc] GC(10) Pause Young (Normal) (G1 Evacuation Pause) 61M->6M(64M) 10.000ms
";
        let s = summarize(&crate::parse::parse(text.as_bytes()).unwrap());
        assert_eq!(s.wall_s, Some(6.0));
        let throughput = s.throughput_pct.unwrap();
        assert!((throughput - 16.5).abs() < 1e-9, "{throughput}");
    }

    #[test]
    fn without_a_clock_or_with_one_timestamp_there_are_no_rates() {
        for wall_s in [None, Some(0.0)] {
            let s = summarize(&log(wall_s, vec![heap(1, 100, 50), heap(1, 200, 60)]));
            assert_eq!(s.wall_s, wall_s);
            assert_eq!(s.throughput_pct, None);
            assert_eq!(s.alloc_mb_per_s, None);
        }
    }

    #[test]
    fn allocation_is_growth_between_events_of_one_run() {
        let events = vec![
            // 3072 KiB after the previous event.
            heap(1, 9000, 1024),
            heap(1, 4096, 2048),
            // The heap shrank: rounding, or a pause that grew it.
            heap(1, 1024, 1024),
            // Events without a heap do not break the chain.
            pause(1.0),
            // 5120 KiB.
            heap(1, 6144, 1024),
            // A new run: nothing to subtract from.
            heap(2, 50_000, 1024),
            // 2048 KiB.
            heap(2, 3072, 1024),
        ];
        let s = summarize(&log(Some(2.0), events));
        assert_eq!(s.alloc_mb_per_s, Some(5.0));
    }

    #[test]
    fn concurrent_events_with_a_heap_count_towards_allocation() {
        let middle = Event {
            kind: Kind::Concurrent,
            ..heap(1, 3072, 0)
        };
        let events = vec![heap(1, 0, 1024), middle, heap(1, 1024, 0)];
        let s = summarize(&log(Some(1.0), events));
        assert_eq!(s.alloc_mb_per_s, Some(3.0));
    }

    #[test]
    fn a_single_heap_value_per_run_gives_no_allocation_rate() {
        let events = vec![heap(1, 4096, 1024), heap(2, 4096, 1024), pause(1.0)];
        let s = summarize(&log(Some(1.0), events));
        assert_eq!(s.alloc_mb_per_s, None);
    }

    #[test]
    fn an_unchanged_heap_is_an_allocation_rate_of_zero() {
        let events = vec![heap(1, 4096, 1024), heap(1, 1024, 1024)];
        let s = summarize(&log(Some(1.0), events));
        assert_eq!(s.alloc_mb_per_s, Some(0.0));
    }

    #[test]
    fn concurrent_work_is_not_a_pause() {
        let events = vec![
            pause(10.0),
            Event {
                cause: Some("G1 Humongous Allocation".to_string()),
                ..concurrent(9000.0)
            },
        ];
        let s = summarize(&log(Some(1.0), events));
        assert_eq!(s.pauses.unwrap().count, 1);
        assert_eq!(s.throughput_pct, Some(99.0));
        assert_eq!(s.by_cause.len(), 1);
        assert_eq!(s.longest, vec![pause(10.0)]);
    }

    #[test]
    fn a_log_without_pauses_has_no_pause_figures() {
        for events in [Vec::new(), vec![concurrent(5.0)]] {
            let s = summarize(&log(Some(10.0), events));
            assert_eq!(s.pauses, None);
            assert_eq!(s.throughput_pct, None);
            assert_eq!(s.by_cause, Vec::new());
            assert_eq!(s.longest, Vec::new());
            assert_eq!(s.full_gcs, 0);
        }
    }

    #[test]
    fn only_full_pauses_are_full_gcs() {
        let full = Event {
            kind: Kind::Full,
            ..caused("System.gc()", 1.0)
        };
        let events = vec![full.clone(), caused("System.gc()", 1.0), full];
        assert_eq!(summarize(&log(None, events)).full_gcs, 2);
    }

    #[test]
    fn causes_are_ordered_by_total_time_then_by_name() {
        let events = vec![
            caused("B", 5.0),
            pause(1.0),
            caused("C", 4.0),
            caused("A", 2.0),
            caused("C", 4.0),
            caused("A", 3.0),
        ];
        let s = summarize(&log(None, events));
        let got: Vec<_> = s
            .by_cause
            .iter()
            .map(|(cause, stats)| (cause.as_str(), stats.count, stats.total_ms))
            .collect();
        assert_eq!(
            got,
            [
                ("C", 2, 8.0),
                ("A", 2, 5.0),
                ("B", 1, 5.0),
                ("(no cause)", 1, 1.0)
            ]
        );
    }

    #[test]
    fn the_five_longest_pauses_come_longest_first_with_ties_in_log_order() {
        let events: Vec<Event> = [1.0, 9.0, 3.0, 9.0, 2.0, 3.0, 3.0]
            .into_iter()
            .enumerate()
            .map(|(id, ms)| Event {
                gc_id: Some(id as u64),
                ..pause(ms)
            })
            .collect();
        let s = summarize(&log(None, events));
        let ids: Vec<_> = s.longest.iter().filter_map(|e| e.gc_id).collect();
        assert_eq!(ids, [1, 3, 2, 5, 6]);
    }

    #[test]
    fn safepoints_are_reported_apart_from_throughput() {
        let mut input = log(Some(10.0), vec![pause(100.0)]);
        input.safepoints = vec![
            Safepoint {
                time: None,
                reaching_ms: 0.5,
                total_ms: 2000.0,
            },
            Safepoint {
                time: None,
                reaching_ms: 0.25,
                total_ms: 1000.0,
            },
        ];
        let s = summarize(&input);
        assert_eq!(s.safepoint_total_ms, Some(3000.0));
        assert_eq!(s.max_time_to_safepoint_ms, Some(0.5));
        assert_eq!(s.throughput_pct, Some(99.0));
    }

    #[test]
    fn a_log_without_safepoint_lines_has_no_safepoint_figures() {
        let s = summarize(&log(Some(10.0), vec![pause(100.0)]));
        assert_eq!(s.safepoint_total_ms, None);
        assert_eq!(s.max_time_to_safepoint_ms, None);
    }

    #[test]
    fn what_the_parser_found_is_passed_on() {
        let mut input = log(Some(1.0), Vec::new());
        input.jdk = Some("17.0.7".to_string());
        input.runs = 3;
        input.unrecognized = 5;
        input.warnings = vec!["cut off".to_string()];
        input.max_heap_kb = vec![Some(1024), None, None];
        let s = summarize(&input);
        assert_eq!(s.collector, Collector::G1);
        assert_eq!(s.jdk.as_deref(), Some("17.0.7"));
        assert_eq!((s.runs, s.stalls, s.unrecognized), (Some(3), Some(0), 5));
        assert_eq!(s.warnings, ["cut off"]);
        assert_eq!(s.max_heap_kb, [Some(1024), None, None]);
    }
}
