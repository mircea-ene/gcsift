//! One JVM lifetime within a log: its clocks, its GC ids, and where the next one begins.

use crate::line::Line;

/// How far uptime may step back within one run. Threads stamp a line before they get to write
/// it; JDK 25 logs showed steps of up to 0.02 ms, and a busy machine can stretch that.
/// A restart steps back by nearly the whole previous run.
pub(crate) const MAX_JITTER_S: f64 = 0.1;

/// How far the GC id of a completed or starting whole pause may be below the newest one.
///
/// Concurrent cycles end under old ids: up to 7 below the newest in our G1 logs and 14 in ZGC
/// logs, and a long marking phase has no limit. Young and full pauses always had the newest id.
/// The one exception is Serial, which can nest a full GC inside a young one.
const MAX_PAUSE_ID_STEP: u64 = 1;

/// Pauses that are a whole collection, not a step of a concurrent cycle.
const WHOLE_PAUSES: [&str; 4] = [
    "Pause Young",
    "Pause Full",
    "Pause Mixed",
    "Pause Initial Mark",
];

#[derive(Clone, Copy)]
pub(crate) struct Span {
    pub first: f64,
    pub last: f64,
}

impl Span {
    fn extend(span: &mut Option<Span>, time: Option<f64>) {
        if let Some(t) = time {
            let s = span.get_or_insert(Span { first: t, last: t });
            s.first = s.first.min(t);
            s.last = s.last.max(t);
        }
    }
}

/// What has been seen of the current JVM lifetime.
#[derive(Default)]
pub(crate) struct Run {
    pub uptime: Option<Span>,
    wall: Option<Span>,
    /// Whether this JVM prints GC tags. `None` until its banner or first line with a GC id.
    pub tagged: Option<bool>,
    pub newest_id: Option<u64>,
    /// The older id of the latest line, if that line did not have the newest id.
    older_id: Option<u64>,
    /// Lines after the last one that is surely of this run. Used only without uptime.
    unsettled: Option<Unsettled>,
    /// Whether it began without a banner or other startup line.
    pub headless: bool,
}

/// Wall times that may belong to this run or, if the JVM has restarted, to the next one.
struct Unsettled {
    last: f64,
    /// The longest time without a line, where a restart is most likely.
    silence: Span,
}

/// A run that has ended.
pub(crate) struct FinishedRun {
    pub span: Option<Span>,
    pub headless: bool,
}

impl Run {
    pub fn new(headless: bool) -> Self {
        Run {
            headless,
            ..Run::default()
        }
    }

    pub fn uptime_went_back(&self, l: &Line) -> bool {
        matches!((l.uptime, self.uptime),
            (Some(now), Some(seen)) if now < seen.last - MAX_JITTER_S)
    }

    /// Recognizes a restart by its GC ids, for logs that have no uptime.
    pub fn ids_went_back(&mut self, l: &Line) -> bool {
        let (Some(id), Some(newest)) = (l.gc_id, self.newest_id) else {
            return false;
        };
        if id >= newest {
            self.older_id = None;
            return false;
        }
        // Only one old cycle is open at a time, so two older ids in a row are a new JVM's.
        let two_older = self.older_id.replace(id).is_some_and(|older| older != id);
        let old_pause = newest - id > MAX_PAUSE_ID_STEP
            && WHOLE_PAUSES.iter().any(|pause| l.msg.starts_with(pause));
        !self.has_uptime(l) && (two_older || old_pause)
    }

    fn has_uptime(&self, l: &Line) -> bool {
        l.uptime.is_some() || self.uptime.is_some()
    }

    /// Adds the time of one of the JVM's lines.
    pub fn extend(&mut self, l: &Line) {
        Span::extend(&mut self.uptime, l.uptime);
        let is_settled = self.has_uptime(l)
            || self.newest_id.is_none()
            || l.gc_id >= self.newest_id
            || l.has_tag("exit")
            || l.msg == "Heap";
        if is_settled {
            self.settle();
            Span::extend(&mut self.wall, l.wall);
        } else if let (Some(now), Some(wall)) = (l.wall, self.wall) {
            let unsettled = self.unsettled.get_or_insert(Unsettled {
                last: wall.last,
                silence: Span {
                    first: wall.last,
                    last: wall.last,
                },
            });
            let silence = &mut unsettled.silence;
            if now - unsettled.last > silence.last - silence.first {
                *silence = Span {
                    first: unsettled.last,
                    last: now,
                };
            }
            unsettled.last = unsettled.last.max(now);
        }
    }

    fn settle(&mut self) {
        let last = self.unsettled.take().map(|u| u.last);
        Span::extend(&mut self.wall, last);
    }

    /// Ends this run before its longest recent silence, and returns when the next one starts.
    pub fn split_at_silence(&mut self) -> Option<f64> {
        let silence = self.unsettled.take()?.silence;
        Span::extend(&mut self.wall, Some(silence.first));
        Some(silence.last)
    }

    pub fn start_wall_at(&mut self, time: f64) {
        Span::extend(&mut self.wall, Some(time));
    }

    pub fn finish(mut self) -> FinishedRun {
        self.settle();
        FinishedRun {
            span: self.uptime.or(self.wall),
            headless: self.headless,
        }
    }
}
