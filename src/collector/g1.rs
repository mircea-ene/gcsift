//! G1. Line formats ported from GCToolKit's `UnifiedG1GCPatterns`.

use super::{CollectorParser, looks_timed, split_group, split_heap, split_timed};
use crate::line::Line;
use crate::model::{EvacuationFailure, Event, Heap, Kind, Log};

pub(super) const TO_SPACE_EXHAUSTED: &str = "To-space exhausted";

const YOUNG_SUBTYPES: [&str; 4] = ["Normal", "Concurrent Start", "Prepare Mixed", "Mixed"];

/// Whole concurrent cycles. Older JDKs say `Concurrent Cycle`.
const CYCLES: [&str; 3] = ["Mark Cycle", "Undo Cycle", "Cycle"];

/// Steps inside a cycle. Known, but not events: their time is already in the cycle's.
const CYCLE_PHASES: [&str; 10] = [
    "Clear Claimed Marks",
    "Scan Root Regions",
    "Mark",
    "Mark From Roots",
    "Preclean",
    "Rebuild Remembered Sets",
    "Rebuild Remembered Sets and Scrub Regions",
    "Create Live Data",
    "Complete Cleanup",
    "Cleanup for Next Mark",
];

/// Text that only G1 logs.
pub(super) fn is_g1_only(msg: &str) -> bool {
    if let Some(rest) = msg.strip_prefix("Pause ") {
        return rest.contains("(G1 ")
            || rest.starts_with("Cleanup")
            || rest
                .strip_prefix("Young ")
                .and_then(split_group)
                .is_some_and(|(group, _)| YOUNG_SUBTYPES.contains(&group));
    }
    msg == TO_SPACE_EXHAUSTED
        || msg.starts_with("Concurrent Mark Cycle")
        || msg.starts_with("Concurrent Undo Cycle")
        || msg.starts_with("Eden regions: ")
}

#[derive(Default)]
pub(super) struct G1Parser {
    /// GC whose evacuation failed. JDK 17 logs this before the completed pause.
    failed_gc: Option<u64>,
}

impl CollectorParser for G1Parser {
    fn line(&mut self, l: &Line, out: &mut Log) {
        // The JVM puts an id on every event; without one it is application output.
        if l.gc_id.is_none() {
            return;
        }
        if l.msg == TO_SPACE_EXHAUSTED {
            self.failed_gc = l.gc_id;
            return;
        }
        // Statistics at debug level, which end in a time too.
        if l.msg.starts_with("Concurrent refinement times:") {
            return;
        }
        let Some((text, duration_ms)) = split_timed(l.msg) else {
            if looks_timed(l.msg) {
                count_unread(out, l.msg);
            }
            return;
        };
        if is_cycle_phase(text) {
            return;
        }
        let Some(rule) = classify(text) else {
            count_unread(out, text);
            return;
        };
        // A Remark shares the id of the Concurrent Start pause before it.
        let exhausted = matches!(rule.kind, Kind::Young | Kind::Mixed) && self.failed_gc == l.gc_id;
        if exhausted {
            self.failed_gc = None;
        }
        out.events.push(Event {
            run: out.runs,
            gc_id: l.gc_id,
            time: l.uptime.or(l.wall),
            kind: rule.kind,
            name: rule.name,
            cause: rule.cause,
            duration_ms,
            heap: rule.heap,
            evacuation_failure: if exhausted {
                Some(EvacuationFailure::Space)
            } else {
                rule.evacuation_failure
            },
        });
    }
}

/// Counts a line that looks like a completed event and matches no rule.
fn count_unread(out: &mut Log, msg: &str) {
    out.unrecognized += 1;
    out.unread_pauses += u64::from(msg.starts_with("Pause"));
}

fn is_cycle_phase(text: &str) -> bool {
    let Some(phase) = text.strip_prefix("Concurrent ") else {
        return false;
    };
    // `Mark` adds its start and end times: `Mark (0.100s, 0.101s)`.
    let phase = phase.split_once(" (").map_or(phase, |(name, _)| name);
    CYCLE_PHASES.contains(&phase)
}

/// Reads what follows `Evacuation Failure`: `: Allocation`, `: Pinned`, `: Allocation / Pinned`
/// or nothing.
fn evacuation_failure(reason: &str) -> EvacuationFailure {
    match (reason.contains("Allocation"), reason.contains("Pinned")) {
        (false, true) => EvacuationFailure::Pinned,
        (true, true) => EvacuationFailure::Both,
        (_, false) => EvacuationFailure::Space,
    }
}

/// What the text of a completed event says.
struct Description {
    kind: Kind,
    name: String,
    cause: Option<String>,
    heap: Option<Heap>,
    evacuation_failure: Option<EvacuationFailure>,
}

fn classify(text: &str) -> Option<Description> {
    let mut description = Description {
        kind: Kind::Concurrent,
        name: text.to_string(),
        cause: None,
        heap: None,
        evacuation_failure: None,
    };
    if let Some(cycle) = text.strip_prefix("Concurrent ") {
        return CYCLES.contains(&cycle).then_some(description);
    }

    let (text, heap) = split_heap(text);
    description.heap = heap;
    let (label, mut groups) = match text.find('(') {
        Some(at) => (text[..at].trim_end(), &text[at..]),
        None => (text, ""),
    };
    description.name = label.to_string();
    description.kind = match label {
        "Pause Young" | "Pause Initial Mark" => Kind::Young,
        "Pause Mixed" => Kind::Mixed,
        "Pause Full" => Kind::Full,
        "Pause Remark" => Kind::Remark,
        "Pause Cleanup" => Kind::Cleanup,
        _ => return None,
    };
    while let Some((group, rest)) = split_group(groups) {
        groups = rest;
        if label == "Pause Young" && YOUNG_SUBTYPES.contains(&group) {
            description.name = format!("{label} ({group})");
            if group == "Mixed" {
                description.kind = Kind::Mixed;
            }
        } else if let Some(reason) = group.strip_prefix("Evacuation Failure") {
            description.evacuation_failure = Some(evacuation_failure(reason));
        } else {
            description.cause = Some(group.to_string());
        }
    }
    // Leftover text means a format this does not know.
    groups.trim().is_empty().then_some(description)
}
