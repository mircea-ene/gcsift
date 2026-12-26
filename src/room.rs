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
    /// The size that the old generation can have.
    pub(crate) limit_kb: u64,
    pub(crate) basis: Basis,
}

/// Where the limit of an old generation comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Basis {
    /// It did not grow when it lacked room, in a heap close to its maximum.
    Proven,
    /// What the maximum heap allows: all that the heap can still grow by, or the default part
    /// of an old generation that stayed as it was. The real limit can differ.
    Maximum,
    /// It did not grow when it lacked room, but the log does not name the maximum heap, so the real
    /// limit can be higher.
    Seen,
}

/// What the full GCs left in old generations that could not grow any more, by run. A share of the
/// capacity alone says little, because the JVM keeps the capacity close to what is in use.
/// `is_for_room` tells full GCs for lack of room from those that something asked for, which leave
/// the capacity as it is even if it could grow.
pub(crate) fn old_generations(
    log: &Log,
    is_for_room: impl Fn(&Event) -> bool,
) -> Vec<Vec<OldRemainder>> {
    let mut small_heaps = small_heaps(log).into_iter();
    let runs = log.events.chunk_by(|a, b| a.run == b.run);
    runs.map(|events| {
        let maximum_kb = maximum_kb(log, events);
        let sizes = events.iter().filter_map(|e| e.old_generation);
        let largest_kb = sizes.map(|old| old.capacity_kb).max().unwrap_or(0);
        // The capacity after the full GC before, if that was for lack of room.
        let mut before = None;
        let with_heaps = events.iter().zip(small_heaps.by_ref());
        let full_gcs = with_heaps.filter(|(e, _)| e.kind == Kind::Full);
        let left = full_gcs.filter_map(|(e, small_heap)| {
            let old = e.old_generation?;
            let capacity = is_for_room(e).then_some(old.capacity_kb);
            let had_same_size = std::mem::replace(&mut before, capacity) == capacity;
            // Two in a row lacked room, and it did not grow between them.
            let stayed = had_same_size && capacity.is_some() && !log.mixed;
            // It never had more. In a small heap that proves nothing: some flags keep the JVM
            // from using all of -Xmx.
            let did_not_grow = stayed && capacity == Some(largest_kb) && small_heap.is_none();
            let (limit_kb, basis) = match maximum_kb {
                Some(_) if did_not_grow => (old.capacity_kb, Basis::Proven),
                Some(maximum_kb) => {
                    // At most, it gets all that the heap can still grow by.
                    let all_kb = maximum_kb.saturating_sub(old.committed_kb);
                    // One that stayed as it was is not waiting for the young generation to
                    // grow, so it gets no more than its default part, two thirds of the maximum.
                    let by_default_kb = if stayed {
                        old.capacity_kb.max(maximum_kb - maximum_kb / 3)
                    } else {
                        u64::MAX
                    };
                    let limit_kb = old.capacity_kb.saturating_add(all_kb);
                    (limit_kb.min(by_default_kb), Basis::Maximum)
                }
                None if did_not_grow => (old.capacity_kb, Basis::Seen),
                None => return None,
            };
            Some(OldRemainder {
                run: e.run,
                after_kb: old.after_kb,
                limit_kb,
                basis,
            })
        });
        left.collect()
    })
    .collect()
}
