//! Parallel and Serial, which log the same lines. Formats ported from GCToolKit's
//! `UnifiedGenerationalPatterns`.

use super::{CollectorParser, parse_kb, read_timed, split_group, split_heap, split_timed};
use crate::line::Line;
use crate::model::{Event, Kind, Log, OldGeneration};
use crate::runs::MAX_JITTER_S;

/// The generations of Parallel, as in `PSYoungGen: 13467K->0K(16896K)`.
pub(super) const PARALLEL_GENERATIONS: [&str; 2] = ["PSYoungGen: ", "ParOldGen: "];
pub(super) const SERIAL_GENERATIONS: [&str; 2] = ["DefNew: ", "Tenured: "];

const YOUNG_GENERATIONS: [&str; 2] = [PARALLEL_GENERATIONS[0], SERIAL_GENERATIONS[0]];
const OLD_GENERATIONS: [&str; 2] = [PARALLEL_GENERATIONS[1], SERIAL_GENERATIONS[1]];

/// Only the size policy of Parallel starts a GC with this cause.
pub(super) const PARALLEL_FULL_GC: &str = "Pause Full (Ergonomics)";

/// Reads pauses, and the sizes of the generations that come before the end of each.
#[derive(Default)]
pub(super) struct GenerationalParser {
    /// The GC that the sizes are from.
    gc_id: Option<u64>,
    survivor_kb: u64,
    /// Kilobytes in use and capacity.
    old: Option<(u64, u64)>,
}

impl GenerationalParser {
    /// Notes the sizes if the line has them.
    fn generation(&mut self, l: &Line) {
        let sizes = |names: [&str; 2]| names.iter().find_map(|name| l.msg.strip_prefix(name));
        let (sizes, is_old) = if let Some(sizes) = sizes(OLD_GENERATIONS) {
            (sizes, true)
        } else if let Some(sizes) = sizes(YOUNG_GENERATIONS) {
            (sizes, false)
        } else {
            return;
        };
        if l.gc_id.is_none() {
            return;
        }
        if self.gc_id != l.gc_id {
            *self = GenerationalParser {
                gc_id: l.gc_id,
                ..GenerationalParser::default()
            };
        }
        if is_old {
            self.old = after(sizes);
        } else if let Some((_, from)) = sizes.split_once(" From: ") {
            self.survivor_kb = after(from).map_or(0, |(_, capacity_kb)| capacity_kb);
        }
    }

    fn old_generation(&self, event: &Event) -> Option<OldGeneration> {
        let (after_kb, capacity_kb) = self.old.filter(|_| self.gc_id == event.gc_id)?;
        Some(OldGeneration {
            after_kb,
            capacity_kb,
            committed_kb: event.heap?.total_kb?.saturating_add(self.survivor_kb),
        })
    }
}

/// The kilobytes after a GC and the capacity then, from `196036K(207872K)->203595K(207872K)`. Older
/// JDKs leave out the first capacity.
fn after(sizes: &str) -> Option<(u64, u64)> {
    let (after, capacity) = sizes.split_once("->")?.1.split_once('(')?;
    Some((parse_kb(after)?, parse_kb(capacity.split_once(')')?.0)?))
}

impl CollectorParser for GenerationalParser {
    fn line(&mut self, l: &Line, out: &mut Log) {
        self.generation(l);
        let Some((text, duration_ms)) = read_timed(l, out) else {
            return;
        };
        match event(l, text, duration_ms, out.runs) {
            Some(mut event) => {
                event.old_generation = self.old_generation(&event);
                out.events.push(event);
            }
            None => super::count_unread(out, text),
        }
    }
}

/// Serial on older JDKs logs a young GC that turns into a full GC as one pause around another:
/// the full GC ends first, under the next id, and the young GC's time includes it. If the last two
/// events are such a pair, makes them one full GC with the time of the whole pause.
///
/// `is_open_around` says that the start lines show the full GC inside the young one. Without them
/// the heaps have to tell.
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
        // The young GC may have freed something before the full GC began.
        (Some(full), Some(young)) => {
            (full.after_kb, full.total_kb) == (young.after_kb, young.total_kb)
                && full.before_kb <= young.before_kb
        }
        _ => false,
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
        old_generation: None,
        evacuation_failure: None,
        allocated_kb: None,
        large_object: None,
    })
}
