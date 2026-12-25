//! How much room the heap and the old generation had when Parallel or Serial collected.

use crate::model::{Event, Kind, Log};

/// A heap that was still well below the size it could have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SmallHeap {
    pub(crate) kb: u64,
    pub(crate) limit: Limit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Limit {
    /// `-Xmx`, or the default for it.
    Maximum(u64),
    /// The log does not name the maximum, but the heap had this size at some time.
    Seen(u64),
}

/// For each event, the heap it found if that could still grow by a third or more. A collection is
/// often due to that size, and more of `-Xmx` would not have prevented it.
pub(crate) fn small_heaps(log: &Log) -> Vec<Option<SmallHeap>> {
    if log.mixed {
        // The event before can be from another JVM.
        return vec![None; log.events.len()];
    }
    let mut small = Vec::with_capacity(log.events.len());
    for events in log.events.chunk_by(|a, b| a.run == b.run) {
        let sizes = || events.iter().map(|e| e.heap?.total_kb);
        let largest_kb = sizes().flatten().max().unwrap_or(0);
        let limit = maximum_kb(log, events).map_or(Limit::Seen(largest_kb), Limit::Maximum);
        let (Limit::Maximum(limit_kb) | Limit::Seen(limit_kb)) = limit;
        // The JVM logs the size that the heap has after the collection, when it may have grown.
        let mut before = sizes().next().flatten();
        for size in sizes() {
            let found = before.filter(|&kb| u128::from(kb) * 4 < u128::from(limit_kb) * 3);
            small.push(found.map(|kb| SmallHeap { kb, limit }));
            before = size.or(before);
        }
    }
    small
}

fn maximum_kb(log: &Log, events: &[Event]) -> Option<u64> {
    let run = events.first()?.run as usize;
    log.max_heap_kb.get(run - 1).copied().flatten()
}

/// What a full GC left in the old generation.
pub(crate) struct OldRemainder {
    pub(crate) run: u32,
    pub(crate) after_kb: u64,
    /// The most that the old generation can hold.
    pub(crate) limit_kb: u64,
}

/// What the full GCs left in old generations that could not grow any more, by run. A share of the
/// capacity alone says little, because the JVM keeps the capacity close to what is in use.
pub(crate) fn old_generations(log: &Log) -> Vec<Vec<OldRemainder>> {
    let runs = log.events.chunk_by(|a, b| a.run == b.run);
    runs.map(|events| {
        let maximum_kb = maximum_kb(log, events);
        let sizes = events.iter().filter_map(|e| e.old_generation);
        let largest_kb = sizes.map(|old| old.capacity_kb).max().unwrap_or(0);
        let mut before = None;
        let full_gcs = events.iter().filter(|e| e.kind == Kind::Full);
        let left = full_gcs.filter_map(|e| {
            let old = e.old_generation?;
            let had_same_size = before.replace(old.capacity_kb) == Some(old.capacity_kb);
            let limit_kb = match maximum_kb {
                // At most, it gets all that the heap can still grow by.
                Some(maximum_kb) => old
                    .capacity_kb
                    .saturating_add(maximum_kb.saturating_sub(old.committed_kb)),
                // It would have grown between two full GCs if it could.
                None if had_same_size && old.capacity_kb == largest_kb && !log.mixed => {
                    old.capacity_kb
                }
                None => return None,
            };
            Some(OldRemainder {
                run: e.run,
                after_kb: old.after_kb,
                limit_kb,
            })
        });
        left.collect()
    })
    .collect()
}
