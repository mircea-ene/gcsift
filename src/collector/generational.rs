//! Parallel and Serial, which log the same lines. Formats ported from GCToolKit's
//! `UnifiedGenerationalPatterns`.

use super::{CollectorParser, read_timed, split_group, split_heap, split_timed};
use crate::line::Line;
use crate::model::{Event, Kind, Log};
use crate::runs::MAX_JITTER_S;

/// The generations of Parallel, as in `PSYoungGen: 13467K->0K(16896K)`.
pub(super) const PARALLEL_GENERATIONS: [&str; 2] = ["PSYoungGen: ", "ParOldGen: "];
pub(super) const SERIAL_GENERATIONS: [&str; 2] = ["DefNew: ", "Tenured: "];

pub(super) struct GenerationalParser;

impl CollectorParser for GenerationalParser {
    fn line(&mut self, l: &Line, out: &mut Log) {
        let Some((text, duration_ms)) = read_timed(l, out) else {
            return;
        };
        match event(l, text, duration_ms, out.runs) {
            Some(event) => out.events.push(event),
            None => super::count_unread(out, text),
        }
    }
}

/// Serial on older JDKs logs a young GC that turns into a full GC as one pause around another:
/// the full GC ends first, under the next id, and the young GC's time includes it. If the last two
/// events are such a pair, makes them one full GC with the time of the whole pause.
///
/// `is_open_around` says that the start lines show the full GC inside the young one. Without them
/// only equal heaps tell; with them the outer pause may have freed something before.
pub(crate) fn join_nested(events: &mut Vec<Event>, is_open_around: bool) -> bool {
    let [.., full, young] = events.as_mut_slice() else {
        return false;
    };
    if !is_nested(full, young, is_open_around) {
        return false;
    }
    (full.time, full.duration_ms, full.heap) = (young.time, young.duration_ms, young.heap);
    events.pop();
    true
}

/// `join_nested` for two lines.
pub(crate) fn are_nested(full: &Line, young: &Line, is_open_around: bool) -> bool {
    let read = |l: &Line| {
        let (text, duration_ms) = split_timed(l.msg)?;
        event(l, text, duration_ms, 0)
    };
    read(full)
        .zip(read(young))
        .is_some_and(|(full, young)| is_nested(&full, &young, is_open_around))
}

fn is_nested(full: &Event, young: &Event, is_open_around: bool) -> bool {
    let longer_ms = young.duration_ms - full.duration_ms;
    let is_around = longer_ms >= 0.0
        && full.time.zip(young.time).is_none_or(|(full, young)| {
            // The rest of the young GC is all that comes between the two ends.
            (young - full - longer_ms / 1000.0).abs() < MAX_JITTER_S
        });
    let has_same_heap = match (full.heap, young.heap) {
        (Some(full), Some(young)) if is_open_around => full.after_kb == young.after_kb,
        (full, young) => full.is_some() && full == young,
    };
    (full.kind, young.kind) == (Kind::Full, Kind::Young)
        && full.run == young.run
        && full
            .gc_id
            .is_some_and(|id| id.checked_sub(1) == young.gc_id)
        && is_around
        && has_same_heap
}

/// Reads `Pause Young (Allocation Failure) 40M->20M(123M)`, with any cause or none.
fn event(l: &Line, text: &str, duration_ms: f64, run: u32) -> Option<Event> {
    let (text, heap) = split_heap(text);
    let (name, cause) = match text.find('(') {
        Some(at) => (text[..at].trim_end(), Some(split_group(&text[at..])?)),
        None => (text, None),
    };
    let kind = match name {
        "Pause Young" => Kind::Young,
        "Pause Full" => Kind::Full,
        _ => return None,
    };
    if cause.is_some_and(|(_, rest)| !rest.is_empty()) {
        return None;
    }
    Some(Event {
        run,
        gc_id: l.gc_id,
        time: l.uptime.or(l.wall),
        kind,
        name: name.to_string(),
        cause: cause.map(|(cause, _)| cause.to_string()),
        duration_ms,
        heap,
        evacuation_failure: None,
    })
}
