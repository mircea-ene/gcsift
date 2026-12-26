//! One parser per collector, and how to tell collectors apart.

mod g1;
mod generational;
mod shenandoah;
mod zgc;

pub(crate) use generational::{are_nested, join_nested};
pub(crate) use shenandoah::{announces_stop, is_request, is_trigger, is_upgrade, upgrade};
pub(crate) use zgc::{is_cycle_in_order, is_stall, may_become_stall};

use crate::line::{Line, parse_decimal, parse_digits};
use crate::model::{Collector, Error, Heap, Log};

/// Turns the lines of one JVM run into events. A new run gets a new parser.
pub(crate) trait CollectorParser {
    /// `out.runs` is the number of the current run.
    fn line(&mut self, l: &Line, out: &mut Log);
}

pub(crate) fn parser_for(collector: Collector) -> Box<dyn CollectorParser> {
    match collector {
        Collector::G1 => Box::new(g1::G1Parser::default()),
        Collector::Parallel | Collector::Serial => {
            Box::<generational::GenerationalParser>::default()
        }
        Collector::Zgc => Box::<zgc::ZgcParser>::default(),
        Collector::Shenandoah => Box::<shenandoah::ShenandoahParser>::default(),
    }
}

const BANNERS: [(&str, Option<Collector>); 7] = [
    ("G1", Some(Collector::G1)),
    ("Parallel", Some(Collector::Parallel)),
    ("Serial", Some(Collector::Serial)),
    ("The Z Garbage Collector", Some(Collector::Zgc)),
    ("Shenandoah", Some(Collector::Shenandoah)),
    ("Epsilon", None),
    ("Concurrent Mark Sweep", None),
];

/// Reads the `Using G1` line that every JVM logs once, at startup. `None` for any other line.
pub(crate) fn from_banner(msg: &str) -> Option<Result<Collector, Error>> {
    let name = msg.strip_prefix("Using ")?;
    let (_, collector) = BANNERS.iter().find(|(known, _)| *known == name)?;
    Some(collector.ok_or_else(|| {
        let why = if name == "Epsilon" {
            ", which never collects, so there is nothing to analyze"
        } else {
            ""
        };
        Error::UnsupportedCollector(format!("{name}{why}"))
    }))
}

/// Recognizes a collector by text no other collector logs, for files that lost their first lines
/// and for those of another JVM.
pub(crate) fn from_event(l: &Line) -> Option<Collector> {
    if l.gc_id.is_none() {
        // Without a tag, an application may have printed it.
        if !l.has_gc_tag() {
            return None;
        }
        return if is_stall(l.msg) {
            Some(Collector::Zgc)
        } else {
            shenandoah::is_trigger(l.msg).then_some(Collector::Shenandoah)
        };
    }
    let is_any = |starts: [&str; 2]| starts.iter().any(|start| l.msg.starts_with(start));
    if g1::is_g1_only(l.msg) {
        Some(Collector::G1)
    } else if is_any(generational::PARALLEL_GENERATIONS)
        || l.msg.starts_with(generational::PARALLEL_FULL_GC)
    {
        Some(Collector::Parallel)
    } else if is_any(generational::SERIAL_GENERATIONS) {
        Some(Collector::Serial)
    } else if l.generation.is_some()
        || zgc::is_cycle(l.msg)
        || zgc::PAUSES.iter().any(|pause| l.msg.starts_with(pause))
    {
        Some(Collector::Zgc)
    } else if shenandoah::is_own_event(l.msg) {
        Some(Collector::Shenandoah)
    } else {
        None
    }
}

/// Whether the collector can log a full GC inside a young GC. The application stops once for both.
/// Without a collector, whether the log may be from one that can.
pub(crate) fn nests_full_gcs(collector: Option<Collector>) -> bool {
    collector.is_none_or(|collector| collector == Collector::Serial)
}

/// Whether the collector logs that the application stops before it says for which GC. Without a
/// collector, whether the log may be from one that does.
pub(crate) fn can_announce_stops(collector: Option<Collector>) -> bool {
    collector.is_none_or(|collector| collector == Collector::Shenandoah)
}

/// Whether single threads can have to wait for the collector while the others go on.
pub(crate) fn can_stall(collector: Collector) -> bool {
    collector == Collector::Zgc
}

/// Whether single threads can have to wait for the collector although its log does not say how long
/// each of them did. Shenandoah logs at most how long it slowed down all of them together.
pub(crate) fn hides_stalls(collector: Collector) -> bool {
    collector == Collector::Shenandoah
}

/// Whether the collector can stop the application for a collection of the whole heap.
pub(crate) fn has_full_gcs(collector: Collector) -> bool {
    collector != Collector::Zgc
}

/// Whether the application allocates so much while the collector works, and the collector itself so
/// much to move objects, that the heaps before and after collections do not show how much. The
/// parser then finds `Event::allocated_kb`.
pub(crate) fn hides_allocation(collector: Collector) -> bool {
    matches!(collector, Collector::Zgc | Collector::Shenandoah)
}

/// The only pause that can go on as another one.
pub(crate) const DEGENERATED_GC: &str = "Pause Degenerated GC";

/// What to call a pause whose line does not tell.
pub(crate) const UNNAMED_PAUSE: &str = "a pause";

/// Pauses that are a whole collection, not a step of a concurrent cycle, and those at the start of
/// a cycle, which always have the newest id.
pub(crate) const WHOLE_PAUSES: [&str; 6] = [
    "Pause Young",
    "Pause Full",
    "Pause Mixed",
    "Pause Initial Mark",
    "Pause Init Mark",
    "Pause Degenerated GC",
];

/// What to call a pause by its first words. Fixed texts, because they are printed.
pub(crate) fn pause_name(msg: &str) -> &'static str {
    const NAMES: [&str; 15] = [
        "Pause Young",
        "Pause Full",
        "Pause Mixed",
        "Pause Remark",
        "Pause Cleanup",
        "Pause Initial Mark",
        "Pause Mark Start",
        "Pause Mark End",
        "Pause Relocate Start",
        "Pause Init Mark",
        "Pause Final Mark",
        "Pause Init Update Refs",
        "Pause Final Update Refs",
        "Pause Final Roots",
        DEGENERATED_GC,
    ];
    NAMES
        .into_iter()
        .find(|name| msg.starts_with(name))
        .unwrap_or(UNNAMED_PAUSE)
}

/// Whether a line with these tags that is cut before its text may be about a pause.
pub(crate) fn is_for_pauses(collector: Option<Collector>, l: &Line) -> bool {
    if collector == Some(Collector::Zgc) {
        l.has_tag("phases")
    } else {
        l.has_tag("start")
    }
}

/// Whether a line with these tags that is cut before its text may have had the length of a pause or
/// of a stall.
pub(crate) fn is_for_ends(collector: Option<Collector>, l: &Line) -> bool {
    // Those of ZGC with a GC id are about whole cycles.
    l.tags == Some("gc") && (collector != Some(Collector::Zgc) || l.gc_id.is_none())
}

/// The maximum heap in KiB. ZGC logs it before its banner, and again in each cycle.
pub(crate) fn max_heap_kb(l: &Line, is_startup: bool) -> Option<u64> {
    let size = if let Some(size) = l.msg.strip_prefix("Heap Max Capacity: ") {
        size
    } else {
        let size = l.msg.strip_prefix("Max Capacity: ")?;
        if l.gc_id.is_none() && !(is_startup && l.has_gc_tag()) {
            return None;
        }
        size.split_once('(').map_or(size, |(size, _)| size)
    };
    parse_kb(size)
}

/// Whether this says, before the end of a pause, that its evacuation failed.
pub(crate) fn is_evacuation_failure(msg: &str) -> bool {
    msg == g1::TO_SPACE_EXHAUSTED
}

/// Whether this claims to be a completed pause or concurrent phase.
pub(crate) fn looks_timed(msg: &str) -> bool {
    (msg.starts_with("Pause") || msg.starts_with("Concurrent")) && msg.ends_with("ms")
}

/// The text and duration of a completed event. Counts a line that only looks like one.
fn read_timed<'a>(l: &Line<'a>, out: &mut Log) -> Option<(&'a str, f64)> {
    // The JVM puts an id on every event; without one it is application output.
    l.gc_id?;
    let timed = split_timed(l.msg);
    if timed.is_none() && looks_timed(l.msg) {
        count_unread(out, l.msg);
    }
    timed
}

/// Counts a line that looks like a completed event and matches no rule.
fn count_unread(out: &mut Log, msg: &str) {
    out.unrecognized += 1;
    out.unread_pauses += u64::from(msg.starts_with("Pause"));
}

/// Splits a completed `Pause ... 0.5ms` or `Concurrent ... 5.1ms` message into text and duration.
fn split_timed(msg: &str) -> Option<(&str, f64)> {
    if !looks_timed(msg) {
        return None;
    }
    let (text, duration) = msg.strip_suffix("ms")?.trim_end().rsplit_once(' ')?;
    Some((text.trim_end(), parse_decimal(duration)?))
}

/// The length of a completed pause.
pub(crate) fn pause_ms(msg: &str) -> Option<f64> {
    split_timed(msg).map(|(_, ms)| ms)
}

/// Splits a trailing `23M->3M(128M)` off `text`.
fn split_heap(text: &str) -> (&str, Option<Heap>) {
    let (rest, last) = text.rsplit_once(' ').unwrap_or(("", text));
    match parse_heap(last) {
        Some(heap) => (rest.trim_end(), Some(heap)),
        None => (text, None),
    }
}

fn parse_heap(text: &str) -> Option<Heap> {
    let (before, rest) = text.split_once("->")?;
    let (after, total) = rest.strip_suffix(')')?.split_once('(')?;
    Some(Heap {
        before_kb: parse_kb(before)?,
        after_kb: parse_kb(after)?,
        total_kb: Some(parse_kb(total)?),
    })
}

/// `512K`, `23M` or `2G` in KiB; bytes such as `512B` are rounded down.
pub(crate) fn parse_kb(size: &str) -> Option<u64> {
    if let Some(bytes) = size.strip_suffix('B') {
        return Some(parse_digits(bytes)? / 1024);
    }
    let (number, kb) = if let Some(n) = size.strip_suffix('K') {
        (n, 1)
    } else if let Some(n) = size.strip_suffix('M') {
        (n, 1 << 10)
    } else {
        (size.strip_suffix('G')?, 1 << 20)
    };
    parse_digits(number)?.checked_mul(kb)
}

/// Takes one leading `(...)` group off `text`; causes such as `System.gc()` nest parentheses.
fn split_group(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if !text.starts_with('(') {
        return None;
    }
    let mut depth = 0;
    for (i, b) in text.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Some((&text[1..i], &text[i + 1..]));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_units() {
        let (rest, heap) = split_heap("Pause Full (X) 1G->512K(2048M)");
        let heap = heap.unwrap();
        assert_eq!(rest, "Pause Full (X)");
        assert_eq!(
            (heap.before_kb, heap.after_kb, heap.total_kb),
            (1_048_576, 512, Some(2_097_152))
        );
        let heap = split_heap("X 2047B->0B(1024B)").1.unwrap();
        assert_eq!(
            (heap.before_kb, heap.after_kb, heap.total_kb),
            (1, 0, Some(1))
        );
        for bad in ["1M->2M", "1M->2M(3M", "1->2(3)", "M->M(M)", "1M->+2M(3M)"] {
            assert_eq!(split_heap(bad), (bad, None));
        }
    }

    #[test]
    fn timed_messages() {
        assert_eq!(
            split_timed("Pause Remark 1.5ms"),
            Some(("Pause Remark", 1.5))
        );
        for bad in [
            "Pause Remark",
            "Pause 1.5",
            "Pause xms",
            "Pause NaNms",
            "Mark 1ms",
        ] {
            assert_eq!(split_timed(bad), None, "{bad}");
        }
    }

    #[test]
    fn nested_groups() {
        assert_eq!(
            split_group(" (System.gc()) (B)"),
            Some(("System.gc()", " (B)"))
        );
        assert_eq!(split_group("(open (x)"), None);
        assert_eq!(split_group("x (y)"), None);
    }
}
