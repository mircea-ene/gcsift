//! Charts as inline SVG that needs no script. Widths are in percent, so that the page can be
//! narrow without shrinking the text.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;

use super::content::{NEEDS_PAUSES, max_heap, name_and_cause};
use super::html::{escape_short, prose};
use crate::line::format_utc;
use crate::model::{Clock, Event, Kind, Log};
use crate::stats::Summary;
use crate::units::{millis, size, span};

/// How many points one chart shows at most.
const MAX_POINTS: usize = 4000;
/// With more marks than this, outlines in the color of the page would cover the marks beside them.
const MAX_OUTLINED: usize = 300;
/// How many bytes a point can quote from the log.
const MAX_NAME: usize = 100;
/// With more JVM runs than this, dividers would cover the points.
const MAX_DIVIDERS: usize = 60;

/// Heights in pixels: above the plot for the run numbers, and the plot itself.
const TOP: f64 = 20.0;
const HEIGHT: f64 = 260.0;
const BOTTOM: f64 = TOP + HEIGHT;
/// Width of the coordinate system of lines, which is stretched to the plot.
const LINE_WIDTH: f64 = 10_000.0;

/// Widths in pixels of a chart from which labels show, each with a width its plot has at least.
/// The style sheet has `from-` and `below-` classes for the same widths.
/// The first one is that of a phone with 320 pixels.
const WIDTHS: [(u32, f64); 5] = [
    (288, 212.0),
    (340, 264.0),
    (580, 488.0),
    (720, 628.0),
    (960, 868.0),
];

/// The horizontal axis, which the charts share.
pub(super) struct Timeline {
    /// Only runs with events.
    runs: BTreeMap<u32, Stretch>,
    /// How many runs the log has.
    all_runs: u32,
    /// All runs together, in seconds.
    wall_s: Option<f64>,
    is_uptime: bool,
    /// From the first to the last event of each run, summed, in seconds. The axis can begin earlier.
    events_s: f64,
    total: f64,
    scale: Scale,
}

/// The part of the axis that shows one JVM run.
struct Stretch {
    start: f64,
    end: f64,
    offset: f64,
}

#[derive(Clone, Copy)]
enum Scale {
    Uptime,
    Utc,
    /// Seconds in the log, counted on from run to run.
    Elapsed,
    /// The number of the event, with the reason why it is not time.
    Number(&'static str),
}

impl Timeline {
    pub(super) fn new(log: &Log, s: &Summary) -> Self {
        let why_no_time = s.why_no_run_time().or(match log.clock {
            None => Some("there are no times in this log"),
            Some(_) if log.events.iter().any(|e| e.time.is_none()) => {
                Some("some events in this log have no time")
            }
            Some(_) => None,
        });
        if let Some(why) = why_no_time {
            return Self::by_number(log, why);
        }
        let is_uptime = log.clock == Some(Clock::Uptime);
        let mut runs = stretches(log, |_, e| {
            let end = e.time.unwrap_or_default();
            (end - e.duration_ms / 1000.0, end)
        });
        let events_s = runs.values().map(|run| run.end - run.start).sum();
        for run in runs.values_mut() {
            // Shows the time before the first event too, unless the log begins much later.
            if is_uptime && (run.start < 0.0 || run.start <= (run.end - run.start).max(60.0)) {
                run.start = 0.0;
            }
        }
        if runs.len() == 1
            && let Some(only) = runs.values_mut().next()
        {
            // Room for the labels.
            only.start = only.start.min(only.end - 1.0);
            if is_uptime {
                only.start = only.start.max(0.0);
                only.end = only.end.max(only.start + 1.0);
            }
        }
        let scale = match (runs.len(), is_uptime) {
            (2.., _) => Scale::Elapsed,
            (_, true) => Scale::Uptime,
            (_, false) => Scale::Utc,
        };
        let timeline = Self {
            events_s,
            ..Self::of(log, runs, scale)
        };
        if timeline.total > 0.0 {
            timeline
        } else {
            Self::by_number(log, "the JVM runs are too short to show their time")
        }
    }

    fn by_number(log: &Log, why: &'static str) -> Self {
        let runs = stretches(log, |i, _| (i as f64 + 0.5, i as f64 + 1.5));
        Self::of(log, runs, Scale::Number(why))
    }

    fn of(log: &Log, mut runs: BTreeMap<u32, Stretch>, scale: Scale) -> Self {
        let mut total = 0.0;
        for run in runs.values_mut() {
            run.offset = total;
            total += run.end - run.start;
        }
        Self {
            runs,
            all_runs: log.runs,
            wall_s: log.wall_s,
            is_uptime: log.clock == Some(Clock::Uptime),
            events_s: total,
            total,
            scale,
        }
    }

    /// The part of the axis for a run, from 0 to 1.
    fn section(&self, run: &Stretch) -> (f64, f64) {
        let end = run.offset + run.end - run.start;
        (run.offset / self.total, end / self.total)
    }

    fn has_dividers(&self) -> bool {
        (2..=MAX_DIVIDERS).contains(&self.runs.len())
    }

    /// Where an event is, from 0 to 1.
    fn at(&self, i: usize, e: &Event) -> f64 {
        self.position(e.run, self.end(i, e))
    }

    /// Where an event began, from 0 to 1. The same as its end if the axis does not show time.
    fn start_of(&self, i: usize, e: &Event) -> f64 {
        let length = match self.scale {
            Scale::Number(_) => 0.0,
            _ => e.duration_ms / 1000.0,
        };
        self.position(e.run, self.end(i, e) - length)
    }

    fn end(&self, i: usize, e: &Event) -> f64 {
        match self.scale {
            Scale::Number(_) => i as f64 + 1.0,
            _ => e.time.unwrap_or_default(),
        }
    }

    fn position(&self, run: u32, value: f64) -> f64 {
        let run = &self.runs[&run];
        ((run.offset + value - run.start) / self.total).clamp(0.0, 1.0)
    }

    /// Positions from 0 to 1 with their labels.
    fn ticks(&self) -> Vec<(f64, String)> {
        // The numbers of the first run go on in the others. So do elapsed seconds.
        let first = self.runs.values().next().map_or(0.0, |run| run.start);
        let from = match self.scale {
            Scale::Elapsed => 0.0,
            _ => first,
        };
        let (step, label): (f64, Box<dyn Fn(f64) -> String>) = match self.scale {
            Scale::Number(_) => {
                let step = round_step(self.total / 6.0).max(1.0);
                (step, Box::new(|v| grouped(v as u64)))
            }
            Scale::Utc => {
                let step = utc_step(self.total / 6.0);
                (step, Box::new(move |v| utc_label(v, step)))
            }
            Scale::Uptime | Scale::Elapsed => {
                let (unit_s, unit) = match self.total {
                    ..180.0 => (1.0, "s"),
                    ..10_800.0 => (60.0, "min"),
                    ..259_200.0 => (3600.0, "h"),
                    _ => (86_400.0, "d"),
                };
                let step = round_step(self.total / unit_s / 6.0) * unit_s;
                (
                    step,
                    Box::new(move |v| format!("{} {unit}", short(v / unit_s))),
                )
            }
        };
        let first = (from / step).ceil();
        (0..)
            .map(|n| (first + f64::from(n)) * step)
            .take_while(|v| *v <= from + self.total * (1.0 + 1e-9))
            .map(|v| (((v - from) / self.total).clamp(0.0, 1.0), label(v)))
            .collect()
    }

    /// What the axis shows and what it leaves out, as HTML. `noun` is what the chart shows.
    fn explanation(&self, noun: &str) -> String {
        let mut text = match self.scale {
            Scale::Uptime => format!("Horizontal axis: JVM uptime at the end of each {noun}."),
            Scale::Utc => format!(
                "Horizontal axis: time in UTC at the end of each {noun}. It begins at {}.",
                format_utc(self.runs.values().next().map_or(0.0, |run| run.start))
            ),
            Scale::Elapsed => format!(
                "Horizontal axis: run time, with the JVM runs one after the other and no gaps \
                 between them. Each {noun} is at its end, and its tooltip has the {}.",
                if self.is_uptime {
                    "uptime within its run"
                } else {
                    "time in UTC"
                }
            ),
            Scale::Number(why) => format!("Horizontal axis: event number, because {why}."),
        };
        /// Less than this share of the run time is not worth a sentence.
        const LEAST_LEFT_OUT: f64 = 0.01;
        if let Some(wall_s) = self.wall_s
            && !matches!(self.scale, Scale::Number(_))
            && wall_s - self.total > wall_s * LEAST_LEFT_OUT
        {
            let _ = write!(
                text,
                " It leaves out time without GC events: they span {} of {} run time.",
                span(self.events_s),
                span(wall_s)
            );
        }
        text.push_str(&self.runs_without_events());
        if self.runs.len() > MAX_DIVIDERS {
            let runs = grouped(self.runs.len() as u64);
            let _ = write!(text, " The {runs} JVM runs are too many to mark.");
        } else if self.has_dividers() {
            text.push_str(&self.which_are_numbered());
        }
        text
    }

    /// Which runs have a number, as HTML that changes with the width of the chart as the numbers do.
    fn which_are_numbered(&self) -> String {
        const NONE: &str = " JVM runs are too narrow for their numbers.";
        let runs = self.runs.iter();
        let widths: Vec<Option<u32>> = runs
            .map(|(run, stretch)| width_for(&run.to_string(), self.section(stretch)))
            .collect();
        let Some(some_from) = widths.iter().flatten().min() else {
            return NONE.to_string();
        };
        // `None` if a number never fits.
        let all_from = widths.iter().copied().collect::<Option<Vec<u32>>>();
        let all_from = all_from.and_then(|widths| widths.into_iter().max());
        let class = match all_from {
            Some(width) if width == *some_from => None,
            Some(width) => Some(format!(" class=\"below-{width}\"")),
            None => Some(String::new()),
        };
        let except = class.map_or(String::new(), |class| {
            format!("<span{class}>, except those too narrow for it</span>")
        });
        format!(
            "<span class=\"below-{some_from}\">{NONE}</span><span class=\"from-{some_from}\"> JVM \
             runs are numbered at the top{except}.</span>"
        )
    }

    /// Names them in a sentence, if there are any.
    fn runs_without_events(&self) -> String {
        const NAMED: usize = 3;
        let mut missing = (1..=self.all_runs).filter(|run| !self.runs.contains_key(run));
        let named: Vec<String> = missing
            .by_ref()
            .take(NAMED)
            .map(|r| r.to_string())
            .collect();
        let more = missing.count();
        let list = match &named[..] {
            [] => return String::new(),
            [only] => return format!(" Run {only} has no GC events and is not shown."),
            _ if more > 0 => format!("{} and {} more", named.join(", "), grouped(more as u64)),
            [first @ .., last] => format!("{} and {last}", first.join(", ")),
        };
        format!(" Runs {list} have no GC events and are not shown.")
    }

    fn draw_ticks(&self, out: &mut String) {
        let ticks = self.ticks();
        // A narrow screen has room for about four.
        let is_crowded = ticks.len() > 4;
        for (n, (at, label)) in ticks.into_iter().enumerate() {
            let x = percent(at);
            let class = if is_crowded && n % 2 == 1 {
                "tick wide"
            } else {
                "tick"
            };
            let _ = write!(
                out,
                "<text class=\"{class}\" x=\"{x}\" y=\"{}\">{label}</text>",
                BOTTOM + 20.0
            );
        }
    }

    /// Lines between runs, and the number of each run where it fits over the run's own section.
    fn draw_dividers(&self, out: &mut String) {
        if !self.has_dividers() {
            return;
        }
        for (n, (&run, stretch)) in self.runs.iter().enumerate() {
            let x = percent(self.section(stretch).0);
            if n > 0 {
                let _ = write!(
                    out,
                    "<line class=\"divider\" x1=\"{x}\" x2=\"{x}\" y1=\"4\" y2=\"{BOTTOM}\"/>"
                );
            }
            let mut draw = |label: &str, class: String| {
                let _ = write!(
                    out,
                    "<text class=\"run {class}\" x=\"{x}\" y=\"14\" dx=\"4\">{label}</text>"
                );
            };
            let (number, label) = (run.to_string(), format!("Run {run}"));
            let section = self.section(stretch);
            match (width_for(&number, section), width_for(&label, section)) {
                (Some(short), Some(long)) => {
                    if short < long {
                        draw(&number, format!("from-{short} below-{long}"));
                    }
                    draw(&label, format!("from-{long}"));
                }
                (Some(short), None) => draw(&number, format!("from-{short}")),
                (None, _) => {}
            }
        }
    }

    /// When an event was, for its tooltip.
    fn when(&self, log: &Log, i: usize, e: &Event) -> String {
        let mut text = match (e.time, log.clock) {
            (Some(t), Some(Clock::Uptime)) => format!("at {t:.3} s"),
            (Some(t), Some(Clock::UnixTime)) => format!("{} UTC", format_utc(t)),
            _ => format!("event {}", grouped(i as u64 + 1)),
        };
        if self.all_runs > 1 {
            let _ = write!(text, ", run {}", e.run);
        }
        if let Some(id) = e.gc_id {
            let _ = write!(text, ", GC {id}");
        }
        text
    }
}

/// The least width of the chart at which a label fits into a section of the axis, with some space
/// around it.
fn width_for(label: &str, (from, to): (f64, f64)) -> Option<u32> {
    /// In pixels, more than most letters take.
    const LETTER: f64 = 7.0;
    let needed = label.len() as f64 * LETTER + 8.0;
    let mut widths = WIDTHS.iter();
    let enough = widths.find(|(_, plot)| (to - from) * plot >= needed)?;
    Some(enough.0)
}

/// The least start and the greatest end in each run.
fn stretches(log: &Log, of: impl Fn(usize, &Event) -> (f64, f64)) -> BTreeMap<u32, Stretch> {
    let mut runs: BTreeMap<u32, Stretch> = BTreeMap::new();
    for (i, e) in log.events.iter().enumerate() {
        let (start, end) = of(i, e);
        let run = runs.entry(e.run).or_insert(Stretch {
            start,
            end,
            offset: 0.0,
        });
        run.start = run.start.min(start);
        run.end = run.end.max(end);
    }
    runs
}

/// What the chart of pauses tells apart, in drawing order: the last lies on top.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Mark {
    Other,
    Young,
    Mixed,
    Full,
}

impl Mark {
    const ALL: [Mark; 4] = [Mark::Young, Mark::Mixed, Mark::Full, Mark::Other];

    fn of(kind: Kind) -> Self {
        match kind {
            Kind::Young => Mark::Young,
            Kind::Mixed => Mark::Mixed,
            Kind::Full => Mark::Full,
            Kind::Remark
            | Kind::Cleanup
            | Kind::Degenerated
            | Kind::OtherPause
            | Kind::Concurrent => Mark::Other,
        }
    }

    /// Names the shape and its color.
    fn id(self) -> &'static str {
        match self {
            Mark::Other => "other",
            Mark::Young => "young",
            Mark::Mixed => "mixed",
            Mark::Full => "full",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Mark::Other => "Other pause",
            Mark::Young => "Young",
            Mark::Mixed => "Mixed",
            Mark::Full => "Full GC",
        }
    }
}

/// The shortest time that log lines tell from 0, which have three decimals.
const LEAST_MS: f64 = 0.001;

/// The vertical axis of the pause lengths.
struct Lengths {
    low: f64,
    high: f64,
    is_log: bool,
}

impl Lengths {
    fn new(max_ms: f64, median_ms: f64, min_ms: f64) -> Self {
        /// From here on, half of the pauses would lie in the lowest twentieth of the chart.
        const NEEDS_LOG: f64 = 20.0;
        /// Leaves room for the label above the longest pause.
        const HEADROOM: f64 = 0.1;
        if max_ms >= NEEDS_LOG * median_ms.max(LEAST_MS) {
            let low = 10f64.powf(min_ms.max(LEAST_MS).log10().floor());
            Self {
                low,
                high: max_ms * (max_ms / low).powf(HEADROOM),
                is_log: true,
            }
        } else {
            Self {
                low: 0.0,
                high: if max_ms > 0.0 {
                    max_ms * (1.0 + HEADROOM)
                } else {
                    1.0
                },
                is_log: false,
            }
        }
    }

    fn y(&self, ms: f64) -> f64 {
        let share = if self.is_log {
            (ms.max(self.low) / self.low).ln() / (self.high / self.low).ln()
        } else {
            ms / self.high
        };
        BOTTOM - share * HEIGHT
    }

    fn ticks(&self) -> Vec<f64> {
        if self.is_log {
            let first = self.low.log10().round() as i32;
            let powers = (first..).map(|power| 10f64.powi(power));
            powers.take_while(|ms| *ms <= self.high).collect()
        } else {
            // Log lines have three decimals, and so have the labels.
            steps(self.high, LEAST_MS)
        }
    }
}

pub(super) fn pauses(log: &Log, s: &Summary, timeline: &Timeline) -> String {
    let title = match timeline.scale {
        Scale::Number(_) => "Pauses in log order",
        _ => "Pauses over time",
    };
    let Some(stats) = &s.pauses else {
        return missing("pauses", title, NEEDS_PAUSES);
    };
    let axis = Lengths::new(stats.max_ms, stats.p50_ms, stats.min_ms);
    let scale = if axis.is_log { ", log scale" } else { "" };
    let shown = pick_pauses(log, timeline);
    let is_failure = |e: &Event| e.is_pause() && e.evacuation_failure.is_some();
    let failures = log.events.iter().filter(|e| is_failure(e)).count();

    let mut out = begin("pauses", title, &format!("Length of each pause{scale}"));
    out.push_str("<ul class=\"legend\">");
    for mark in Mark::ALL {
        let of_mark = |e: &&Event| e.is_pause() && Mark::of(e.kind) == mark;
        if log.events.iter().any(|e| of_mark(&e)) {
            // ZGC has no other kinds.
            let is_only_kind = mark == Mark::Other && !s.cycles.is_empty();
            let label = if is_only_kind { "Pause" } else { mark.label() };
            let id = mark.id();
            let _ = write!(out, "<li><span class=\"key {id}\"></span>{label}</li>");
        }
    }
    if failures > 0 {
        out.push_str("<li><span class=\"key failure\"></span>Evacuation failure</li>");
    }
    out.push_str("</ul>");

    let description = format!(
        "{} pauses, the longest {}, half of them up to {}. {} full GCs. {} evacuation failures. \
         The tables below have the figures.",
        grouped(stats.count as u64),
        millis(stats.max_ms),
        millis(stats.p50_ms),
        grouped(s.full_gcs as u64),
        grouped(failures as u64)
    );
    begin_plot(&mut out, "pauses", title, &description);
    out.push_str(
        "<defs><circle id=\"young\" r=\"3.5\"/>\
         <rect id=\"mixed\" x=\"-3.5\" y=\"-3.5\" width=\"7\" height=\"7\"/>\
         <path id=\"full\" d=\"M0 -7L7 0L0 7L-7 0Z\"/>\
         <circle id=\"other\" r=\"2.5\"/><circle id=\"failure\" r=\"6.5\"/></defs>",
    );
    for ms in axis.ticks() {
        draw_level(&mut out, axis.y(ms), &short_millis(ms));
    }
    timeline.draw_ticks(&mut out);
    timeline.draw_dividers(&mut out);
    let class = if shown.len() > MAX_OUTLINED {
        "marks"
    } else {
        "marks outlined"
    };
    let _ = write!(out, "<g class=\"{class}\">");
    for &i in &shown {
        let e = &log.events[i];
        let (x, y) = (percent(timeline.at(i, e)), axis.y(e.duration_ms));
        let failed = e.evacuation_failure.is_some();
        out.push_str("<g>");
        if failed {
            let _ = write!(out, "<use href=\"#failure\" x=\"{x}\" y=\"{y:.1}\"/>");
        }
        let _ = write!(
            out,
            "<use href=\"#{}\" x=\"{x}\" y=\"{y:.1}\"/><title>{}\n{}{}\n{}</title></g>",
            Mark::of(e.kind).id(),
            millis(e.duration_ms),
            escape_short(&name_and_cause(e), MAX_NAME),
            if failed { "\nEvacuation failure" } else { "" },
            timeline.when(log, i, e)
        );
    }
    out.push_str("</g>");
    if let Some((i, longest)) = longest_pause(log) {
        let at = timeline.at(i, longest);
        // Above the mark, where no other can be, and towards the side with more room.
        let class = if at < 0.5 { "mark" } else { "mark end" };
        let _ = write!(
            out,
            "<text class=\"{class}\" x=\"{}\" y=\"{:.1}\" dy=\"-12\">Longest {}</text>",
            percent(at),
            axis.y(longest.duration_ms),
            millis(longest.duration_ms)
        );
    }
    out.push_str("</svg></div>");

    let mut notes = timeline.explanation("pause");
    if let Some(stalls) = s.stalls.filter(|stalls| *stalls > 0) {
        let stalls = count_of(stalls, "stall");
        let _ = write!(notes, " {stalls} of single threads are not in this chart.");
    }
    if shown.len() < stats.count {
        let _ = write!(
            notes,
            " Shows {} of {} pauses: the longest of each kind in every small part of the axis. \
             Shorter pauses beside them are left out.",
            grouped(shown.len() as u64),
            grouped(stats.count as u64)
        );
        if failures > 0 {
            let drawn = shown.iter().filter(|&&i| is_failure(&log.events[i]));
            let drawn = grouped(drawn.count() as u64);
            let all = grouped(failures as u64);
            let _ = if drawn == all {
                write!(notes, " All evacuation failures are shown.")
            } else {
                write!(notes, " Shows {drawn} of {all} evacuation failures.")
            };
        }
    }
    end(&mut out, &notes);
    out
}

/// The first of the longest pauses.
fn longest_pause(log: &Log) -> Option<(usize, &Event)> {
    let pauses = log.events.iter().enumerate().filter(|(_, e)| e.is_pause());
    pauses.reduce(|a, b| {
        if b.1.duration_ms > a.1.duration_ms {
            b
        } else {
            a
        }
    })
}

/// The pauses to draw, in drawing order. If there are too many, the longest of each kind in each
/// slice of the axis, and evacuation failures: all of them, or the longest in each slice.
fn pick_pauses(log: &Log, timeline: &Timeline) -> Vec<usize> {
    const MARKS: usize = Mark::ALL.len();
    /// With this many slices, one pause of each kind and one failure always fit.
    const FEWEST_SLICES: usize = MAX_POINTS / (MARKS + 1);
    let pauses = || log.events.iter().enumerate().filter(|(_, e)| e.is_pause());
    let failures = pauses().filter(|(_, e)| e.evacuation_failure.is_some());
    let failures: Vec<usize> = failures.map(|(i, _)| i).collect();
    let keeps_failures = failures.len() <= FEWEST_SLICES;

    let mut shown: Vec<usize> = if pauses().nth(MAX_POINTS).is_none() {
        pauses().map(|(i, _)| i).collect()
    } else {
        let mut slices = FEWEST_SLICES * 4;
        loop {
            // One place for each kind, and one for failures.
            let mut longest = vec![[None; MARKS + 1]; slices];
            for (i, e) in pauses() {
                let slice = &mut longest[slice_at(timeline.at(i, e), slices)];
                keep_greater(&mut slice[Mark::of(e.kind) as usize], i, e.duration_ms);
                if e.evacuation_failure.is_some() && !keeps_failures {
                    keep_greater(&mut slice[MARKS], i, e.duration_ms);
                }
            }
            let longest = longest.into_iter().flatten().flatten().map(|(i, _)| i);
            let mut picked: Vec<usize> = longest.collect();
            if keeps_failures {
                picked.extend(&failures);
            }
            picked.sort_unstable();
            picked.dedup();
            if picked.len() <= MAX_POINTS || slices == FEWEST_SLICES {
                break picked;
            }
            slices /= 2;
        }
    };
    shown.sort_by_key(|&i| {
        let e = &log.events[i];
        (Mark::of(e.kind), e.evacuation_failure.is_some())
    });
    shown
}

fn slice_at(at: f64, slices: usize) -> usize {
    ((at * slices as f64) as usize).min(slices - 1)
}

/// Keeps the first of equal values.
fn keep_greater(place: &mut Option<(usize, f64)>, i: usize, value: f64) {
    if place.is_none_or(|(_, greatest)| value > greatest) {
        *place = Some((i, value));
    }
}

pub(super) fn heap(log: &Log, s: &Summary, timeline: &Timeline) -> String {
    let title = "Heap before and after each collection";
    let collections: Vec<Collection> = log
        .events
        .iter()
        .enumerate()
        // Remark and Cleanup collect nothing, or little.
        .filter(|(_, e)| {
            matches!(
                e.kind,
                Kind::Young | Kind::Mixed | Kind::Full | Kind::Degenerated | Kind::Concurrent
            )
        })
        .filter_map(|(i, e)| {
            let heap = e.heap?;
            Some(Collection {
                event: i,
                at: timeline.at(i, e),
                // Pauses are too short to show it. The heap can change much during a cycle.
                before_at: if e.is_pause() {
                    timeline.at(i, e)
                } else {
                    timeline.start_of(i, e)
                },
                before_kb: heap.before_kb,
                after_kb: heap.after_kb,
            })
        })
        .collect();
    if collections.is_empty() {
        let why = "no heap sizes of collections in this log, -Xlog:gc* logs them";
        return missing("heap", title, why);
    }
    let has_cycles_without_length = collections
        .iter()
        .map(|c| &log.events[c.event])
        .any(|e| !e.is_pause() && e.duration_ms == 0.0);
    let most_before = collections
        .iter()
        .map(|c| c.before_kb)
        .max()
        .unwrap_or_default();
    let most_after = collections
        .iter()
        .map(|c| c.after_kb)
        .max()
        .unwrap_or_default();
    let most_used = most_before.max(most_after).max(1);
    let limits = limits(log, timeline);
    let is_near = |kb: u64| kb as f64 <= most_used as f64 * 5.0;
    let near = limits.iter().map(|l| l.2).filter(|&kb| is_near(kb)).max();
    let top = near.unwrap_or(0).max(most_used) as f64 * 1.08;
    let y = |kb: f64| BOTTOM - kb / top * HEIGHT;
    let shown = pick_collections(&collections);
    let run_of = |c: &Collection| log.events[c.event].run;

    let mut out = begin("heap", title, "Used heap");
    out.push_str(
        "<ul class=\"legend\"><li><span class=\"key before\"></span>Before</li>\
         <li><span class=\"key after\"></span>After</li>",
    );
    if near.is_some() {
        out.push_str("<li><span class=\"key limit\"></span>Maximum heap</li>");
    }
    out.push_str("</ul>");
    let description = format!(
        "{} collections. The highest use was {} before and {} after a collection.",
        grouped(number_of(&collections, log)),
        size(most_before),
        size(most_after)
    );
    begin_plot(&mut out, "heap", title, &description);
    let (unit_kb, unit) = match top {
        ..1024.0 => (1.0, "KB"),
        ..1_048_576.0 => (1024.0, "MB"),
        _ => (1_048_576.0, "GB"),
    };
    for value in steps(top / unit_kb, 0.0) {
        let label = format!("{} {unit}", short(value));
        draw_level(&mut out, y(value * unit_kb), &label);
    }
    timeline.draw_ticks(&mut out);
    timeline.draw_dividers(&mut out);

    let _ = write!(
        out,
        "<svg class=\"lines\" y=\"{TOP}\" width=\"100%\" height=\"{HEIGHT}\" \
         viewBox=\"0 0 {LINE_WIDTH} {HEIGHT}\" preserveAspectRatio=\"none\">"
    );
    let line_x = |at: f64| at * LINE_WIDTH;
    let line_y = |kb: u64| y(kb as f64) - TOP;
    if near.is_some() {
        out.push_str("<path class=\"limit\" d=\"");
        for &(from, to, kb) in limits.iter().filter(|l| is_near(l.2)) {
            let (from, to) = (line_x(from), line_x(to));
            let _ = write!(out, "M{from:.0} {:.1}H{to:.0}", line_y(kb));
        }
        out.push_str("\"/>");
    }
    // Neighbors in a mixed log can come from different JVMs.
    let is_joined = |a: &Collection, b: &Collection| !s.mixed && run_of(a) == run_of(b);
    // Minor collections of ZGC can begin and end within a major one.
    let mut by_start = shown.clone();
    by_start.sort_by(|a, b| a.before_at.total_cmp(&b.before_at));
    // Use before a collection is higher, so it is drawn last to stay visible.
    let used: [(&str, &[Collection], Used); 2] = [
        ("after", &shown, |c| (c.at, c.after_kb)),
        ("before", &by_start, |c| (c.before_at, c.before_kb)),
    ];
    for (class, collections, used) in used {
        let _ = write!(out, "<path class=\"{class}\" d=\"");
        let lines = collections.chunk_by(is_joined);
        for line in lines.filter(|line| line.len() > 1) {
            for (n, c) in line.iter().enumerate() {
                let command = if n == 0 { 'M' } else { 'L' };
                let (at, kb) = used(c);
                let _ = write!(out, "{command}{:.0} {:.1}", line_x(at), line_y(kb));
            }
        }
        out.push_str("\"/>");
    }
    // Everything nearer to a collection than to its neighbors shows its tooltip.
    let mut from = 0.0;
    for (n, c) in shown.iter().enumerate() {
        let to = shown.get(n + 1).map_or(1.0, |next| (c.at + next.at) / 2.0);
        let e = &log.events[c.event];
        let _ = write!(
            out,
            "<rect x=\"{:.0}\" width=\"{:.0}\" height=\"{HEIGHT}\">\
             <title>{} before, {} after\n{}\n{}</title></rect>",
            line_x(from),
            line_x(to - from).max(1.0),
            size(c.before_kb),
            size(c.after_kb),
            escape_short(&name_and_cause(e), MAX_NAME),
            timeline.when(log, c.event, e)
        );
        from = to;
    }
    out.push_str("</svg>");
    // A single point makes no line.
    for (class, collections, used) in used {
        let lines = collections.chunk_by(is_joined);
        for line in lines.filter(|line| line.len() == 1) {
            let (at, kb) = used(&line[0]);
            let (x, y) = (percent(at), y(kb as f64));
            let _ = write!(
                out,
                "<circle class=\"{class}\" cx=\"{x}\" cy=\"{y:.1}\" r=\"3\"/>"
            );
        }
    }
    if let [(from, to, kb)] = limits[..]
        && near.is_some()
        && to - from > 0.999
    {
        let _ = write!(
            out,
            "<text class=\"mark end\" x=\"100%\" y=\"{:.1}\" dy=\"-6\">Maximum heap {}</text>",
            y(kb as f64),
            size(kb)
        );
    } else {
        for &(from, to, kb) in limits.iter().filter(|l| is_near(l.2)) {
            let label = size(kb);
            if let Some(width) = width_for(&label, (from, to)) {
                let _ = write!(
                    out,
                    "<text class=\"mark end from-{width}\" x=\"{}\" y=\"{:.1}\" dx=\"-4\" \
                     dy=\"-6\">{label}</text>",
                    percent(to),
                    y(kb as f64)
                );
            }
        }
    }
    out.push_str("</svg></div>");

    let mut notes = timeline.explanation("collection");
    if s.mixed {
        notes.push_str(" Points are not joined, because neighbors can come from different JVMs.");
    }
    if collections.iter().any(|c| c.before_at < c.at) {
        notes.push_str(" The use before a collection is drawn at its start.");
    } else if has_cycles_without_length {
        notes.push_str(
            " The use before a collection is drawn at its end too, because this log shows no \
             length for it.",
        );
    }
    match max_heap(&s.max_heap_kb) {
        None => notes.push_str(" The maximum heap is not in this log."),
        Some(max) if near.is_none() => {
            let _ = write!(
                notes,
                " The maximum heap, {}, is too far above to be drawn.",
                prose(&max)
            );
        }
        Some(_) if !limits.iter().all(|l| is_near(l.2)) => {
            notes.push_str(" The maximum heap of some JVM runs is too far above to be drawn.");
        }
        Some(_) => {}
    }
    if shown.len() < collections.len() {
        let _ = write!(
            notes,
            " Shows {} of {} collections: those with the highest use before and after in every \
             small part of the axis.",
            grouped(number_of(&shown, log)),
            grouped(number_of(&collections, log))
        );
    }
    end(&mut out, &notes);
    out
}

#[derive(Clone, Copy)]
struct Collection {
    /// Its place in `Log::events`.
    event: usize,
    /// Where it is on the axis, from 0 to 1.
    at: f64,
    /// Where the size before it is drawn.
    before_at: f64,
    before_kb: u64,
    after_kb: u64,
}

/// How many collections these are. Shenandoah frees memory twice in a cycle, and only the first of
/// these has the cause. That one can be missing if not all are drawn.
fn number_of(collections: &[Collection], log: &Log) -> u64 {
    let events = || collections.iter().map(|c| &log.events[c.event]);
    let is_second = |e: &Event| e.kind == Kind::Concurrent && e.cause.is_none();
    let id = |e: &Event| (e.run, e.gc_id);
    let seconds: HashSet<_> = events().filter(|e| is_second(e)).map(id).collect();
    let both: HashSet<_> = events()
        .filter(|e| e.kind == Kind::Concurrent && !is_second(e) && seconds.contains(&id(e)))
        .map(id)
        .collect();
    let others = events().filter(|e| !is_second(e)).count();
    (others + seconds.len() - both.len()) as u64
}

/// Takes one of the sizes of a collection, and where it is on the axis.
type Used = fn(&Collection) -> (f64, u64);

/// The maximum heap of each run that logged it, with the part of the axis it is for.
fn limits(log: &Log, timeline: &Timeline) -> Vec<(f64, f64, u64)> {
    if log.mixed {
        // Several sizes belong to JVMs that cannot be told apart.
        return match log.max_heap_kb[..] {
            [Some(kb)] => vec![(0.0, 1.0, kb)],
            _ => Vec::new(),
        };
    }
    let runs = timeline.runs.iter().filter_map(|(&run, stretch)| {
        let kb = (*log.max_heap_kb.get(run as usize - 1)?)?;
        let (from, to) = timeline.section(stretch);
        Some((from, to, kb))
    });
    let mut limits: Vec<(f64, f64, u64)> = Vec::new();
    for (from, to, kb) in runs {
        match limits.last_mut() {
            Some(last) if last.2 == kb && (from - last.1).abs() < 1e-9 => last.1 = to,
            _ => limits.push((from, to, kb)),
        }
    }
    limits
}

/// The collections to draw, from left to right. If there are too many, those with the highest use
/// before and after in each slice of the axis.
fn pick_collections(all: &[Collection]) -> Vec<Collection> {
    /// Each collection is a point on two lines.
    const MOST: usize = MAX_POINTS / 2;
    /// With this many slices, two collections of each always fit.
    const FEWEST_SLICES: usize = MOST / 2;
    let mut shown = if all.len() <= MOST {
        all.to_vec()
    } else {
        let mut slices = FEWEST_SLICES * 8;
        loop {
            let mut greatest = vec![[None; 2]; slices];
            for (i, c) in all.iter().enumerate() {
                let slice = &mut greatest[slice_at(c.at, slices)];
                keep_greater(&mut slice[0], i, c.before_kb as f64);
                keep_greater(&mut slice[1], i, c.after_kb as f64);
            }
            let greatest = greatest.into_iter().flatten().flatten().map(|(i, _)| i);
            let mut picked: Vec<usize> = greatest.collect();
            picked.sort_unstable();
            picked.dedup();
            if picked.len() <= MOST || slices == FEWEST_SLICES {
                break picked.into_iter().map(|i| all[i]).collect();
            }
            slices /= 2;
        }
    };
    shown.sort_by(|a, b| a.at.total_cmp(&b.at));
    shown
}

/// How many pauses are how long. The steps grow with the length, so that very short and very long
/// pauses both have rows of their own.
pub(super) fn lengths(log: &Log, s: &Summary) -> String {
    const ALL_EDGES_MS: [f64; 25] = [
        0.001, 0.002, 0.005, 0.01, 0.02, 0.05, 0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0,
        100.0, 200.0, 500.0, 1e3, 2e3, 5e3, 1e4, 2e4, 5e4, 1e5,
    ];
    const ROW: usize = 24;
    let title = "Pauses by length";
    let Some(stats) = &s.pauses else {
        return missing("lengths", title, NEEDS_PAUSES);
    };
    // Pauses of ZGC can be so short that most would be in one row.
    let edges_ms = if stats.p50_ms < 0.01 {
        &ALL_EDGES_MS[..]
    } else {
        &ALL_EDGES_MS[3..]
    };
    let row_of = |ms: f64| edges_ms.partition_point(|edge| *edge <= ms);
    let mut counts = vec![0_u64; edges_ms.len() + 1];
    for e in log.events.iter().filter(|e| e.is_pause()) {
        counts[row_of(e.duration_ms)] += 1;
    }
    let rows = row_of(stats.min_ms)..=row_of(stats.max_ms);
    let most = counts.iter().copied().max().unwrap_or_default().max(1);

    let mut out = begin("lengths", title, "Number of pauses of each length");
    let description = format!(
        "{} pauses in {} rows by length, from {} to {}.",
        grouped(stats.count as u64),
        rows.clone().count(),
        millis(stats.min_ms),
        millis(stats.max_ms)
    );
    let height = rows.clone().count() * ROW;
    begin_svg(&mut out, "lengths", title, &description, height as f64);
    for (n, row) in rows.enumerate() {
        let label = match (row.checked_sub(1).map(|i| edges_ms[i]), edges_ms.get(row)) {
            (None, _) => format!("under {}", short_millis(edges_ms[0])),
            (Some(from), None) => format!("{} or more", short_millis(from)),
            (Some(from), Some(&to)) if (from < 1e3) == (to < 1e3) => {
                let unit = if from < 1e3 { 1.0 } else { 1e3 };
                format!("{} to {}", short(from / unit), short_millis(to))
            }
            (Some(from), Some(&to)) => format!("{} to {}", short_millis(from), short_millis(to)),
        };
        let count = counts[row];
        // Leaves room for the number.
        let width = count as f64 / most as f64 * 80.0;
        let top = n * ROW;
        let middle = top + ROW / 2 + 4;
        let share = count as f64 * 100.0 / stats.count as f64;
        let _ = write!(
            out,
            "<text class=\"level\" x=\"-10\" y=\"{middle}\">{label}</text>"
        );
        // The inner svg cuts off the round corners at the base line. Any pause shows a little.
        if count > 0 {
            let _ = write!(
                out,
                "<g><title>{} of {label}, {share:.2}% of all</title>\
                 <svg class=\"bar\" y=\"{}\" width=\"100%\" height=\"16\">\
                 <rect x=\"-4\" height=\"16\" rx=\"4\" \
                 style=\"width:calc(max({width:.2}%,2px) + 4px)\"/></svg></g>",
                count_of(count, "pause"),
                top + 4
            );
        }
        let _ = write!(
            out,
            "<text class=\"count\" x=\"{width:.2}%\" y=\"{middle}\" dx=\"8\">{}</text>",
            grouped(count)
        );
    }
    let _ = write!(
        out,
        "<line class=\"base\" x1=\"0\" x2=\"0\" y1=\"0\" y2=\"{height}\"/></svg></div>"
    );
    end(
        &mut out,
        "Each row includes its lower length, but not its upper one.",
    );
    out
}

/// `1 pause`, `1,234 pauses`
fn count_of(n: u64, noun: &str) -> String {
    format!("{} {noun}{}", grouped(n), if n == 1 { "" } else { "s" })
}

fn begin(id: &str, title: &str, shows: &str) -> String {
    format!("<figure id=\"{id}\"><h2>{title}</h2><figcaption>{shows}</figcaption>")
}

/// `notes` is text for people, already escaped.
fn end(out: &mut String, notes: &str) {
    let _ = writeln!(out, "<p class=\"notes\">{notes}</p></figure>");
}

fn missing(id: &str, title: &str, why: &str) -> String {
    format!(
        "<figure id=\"{id}\"><h2>{title}</h2><p>not available ({})</p></figure>\n",
        prose(why)
    )
}

fn begin_plot(out: &mut String, id: &str, title: &str, description: &str) {
    begin_svg(out, id, title, description, BOTTOM + 28.0);
}

fn begin_svg(out: &mut String, id: &str, title: &str, description: &str, height: f64) {
    let _ = write!(
        out,
        "<div class=\"plot\"><svg role=\"img\" width=\"100%\" height=\"{height}\" \
         aria-labelledby=\"{id}-title {id}-desc\"><title id=\"{id}-title\">{title}</title>\
         <desc id=\"{id}-desc\">{description}</desc>"
    );
}

/// A line across the plot with its label.
fn draw_level(out: &mut String, y: f64, label: &str) {
    let class = if y >= BOTTOM { "base" } else { "grid" };
    let _ = write!(
        out,
        "<line class=\"{class}\" x1=\"0\" x2=\"100%\" y1=\"{y:.1}\" y2=\"{y:.1}\"/>\
         <text class=\"level\" x=\"-10\" y=\"{y:.1}\" dy=\"4\">{label}</text>"
    );
}

fn percent(at: f64) -> String {
    format!("{:.2}%", at * 100.0)
}

/// Round values from 0 up to `high`, about five, and at least `least` apart.
fn steps(high: f64, least: f64) -> Vec<f64> {
    let step = round_step((high / 5.0).max(least));
    (0..)
        .map(|n| f64::from(n) * step)
        .take_while(|v| *v <= high)
        .collect()
}

/// 1, 2 or 5 times a power of ten, not below `least`.
fn round_step(least: f64) -> f64 {
    let power = 10f64.powf(least.log10().floor());
    let factors = [1.0, 2.0, 5.0].into_iter();
    // Allows for the rounding error of the division.
    let mut enough = factors.filter(|factor| factor * power >= least * (1.0 - 1e-9));
    enough.next().unwrap_or(10.0) * power
}

/// Seconds between labels with times of day, not below `least`.
fn utc_step(least: f64) -> f64 {
    const MINUTE: f64 = 60.0;
    const HOUR: f64 = 60.0 * MINUTE;
    const DAY: f64 = 24.0 * HOUR;
    let steps = [
        1.0,
        2.0,
        5.0,
        10.0,
        15.0,
        30.0,
        MINUTE,
        2.0 * MINUTE,
        5.0 * MINUTE,
        10.0 * MINUTE,
        15.0 * MINUTE,
        30.0 * MINUTE,
        HOUR,
        2.0 * HOUR,
        3.0 * HOUR,
        6.0 * HOUR,
        12.0 * HOUR,
        DAY,
    ];
    if least < 1.0 {
        round_step(least)
    } else {
        let mut enough = steps.into_iter().filter(|step| *step >= least);
        enough
            .next()
            .unwrap_or_else(|| round_step(least / DAY).ceil() * DAY)
    }
}

/// As much of the date and time as labels `step` seconds apart need.
fn utc_label(secs: f64, step: f64) -> String {
    let text = format_utc(secs);
    let (date, time) = text.split_once(' ').unwrap_or((&text, ""));
    // Midnight begins a new date.
    let label = if step >= 86_400.0 || (step >= 60.0 && time.starts_with("00:00")) {
        date
    } else if step >= 60.0 {
        &time[..5]
    } else if step >= 1.0 {
        &time[..8]
    } else {
        time
    };
    label.to_string()
}

/// Without zeros at the end: `0.5`, `20`.
fn short(value: f64) -> String {
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn short_millis(ms: f64) -> String {
    if ms < 1000.0 {
        format!("{} ms", short(ms))
    } else {
        format!("{} s", short(ms / 1000.0))
    }
}

/// `1,234,567`
pub(super) fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_numbers() {
        for (least, step) in [
            (0.2, 0.2),
            (0.21, 0.5),
            (3.0, 5.0),
            (7.0, 10.0),
            (10.0, 10.0),
        ] {
            assert!((round_step(least) - step).abs() < 1e-12, "{least}");
        }
        assert_eq!(utc_step(400.0), 600.0);
        assert_eq!(utc_step(100_000.0), 172_800.0);
        assert_eq!(short(0.1 + 0.2), "0.3");
        assert_eq!(short(20.0), "20");
        assert_eq!(short_millis(20_000.0), "20 s");
        for (n, text) in [
            (0, "0"),
            (999, "999"),
            (1000, "1,000"),
            (1_234_567, "1,234,567"),
        ] {
            assert_eq!(grouped(n), text);
        }
    }

    #[test]
    fn utc_labels_show_what_changes() {
        // 2026-12-25 18:56:58.635
        let secs = 1_798_225_018.635;
        assert_eq!(utc_label(secs, 0.2), "18:56:58.635");
        assert_eq!(utc_label(secs, 5.0), "18:56:58");
        assert_eq!(utc_label(secs, 600.0), "18:56");
        assert_eq!(utc_label(secs, 86_400.0), "2026-12-25");
        assert_eq!(utc_label(1_798_243_200.0, 600.0), "2026-12-26");
    }
}
