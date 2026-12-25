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
    newest_id: Option<u64>,
    /// The older id of the latest line, if that line did not have the newest id.
    older_id: Option<u64>,
    /// Lines after the last one that is surely of this run. Used only without uptime.
    unsettled: Option<Unsettled>,
    /// The latest of them that may be the next JVM's startup, which logs before its banner.
    startup: Option<Unsettled>,
    /// The current file, until its first new GC id shows that it continues this run.
    file: Option<FileStart>,
    /// Whether it began without a banner or other startup line.
    pub headless: bool,
}

/// The clocks on both sides of a file boundary. A JVM that is restarted may go on in the next
/// file of a rotated set, whose first line can have any uptime.
struct FileStart {
    name: String,
    before: Clocks,
    since: Clocks,
}

#[derive(Default)]
struct Clocks {
    uptime: Option<Span>,
    wall: Option<Span>,
}

/// GC ids that are missing between two files.
pub(crate) struct Gap {
    pub file: String,
    pub from: u64,
    pub to: u64,
}

/// Wall times that may belong to this run or, if the JVM has restarted, to the next one.
struct Unsettled {
    last: f64,
    /// The longest time without a line, where a restart is most likely.
    silence: Span,
}

impl Unsettled {
    /// Adds a line at `now`; `last` is the time of the line before it.
    fn add(unsettled: &mut Option<Unsettled>, last: f64, now: f64) {
        let silence = Span { first: last, last };
        let u = unsettled.get_or_insert(Unsettled { last, silence });
        if now - last > u.silence.last - u.silence.first {
            u.silence = Span {
                first: last,
                last: now,
            };
        }
        u.last = u.last.max(now);
    }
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

    pub fn start_file(&mut self, name: String) {
        // The last lines stay unsettled: a banner that starts this file may be about them.
        let mut wall = self.wall;
        Span::extend(&mut wall, self.unsettled.as_ref().map(|u| u.last));
        self.file = Some(FileStart {
            name,
            before: Clocks {
                uptime: self.uptime,
                wall,
            },
            since: Clocks::default(),
        });
    }

    pub fn uptime_went_back(&self, l: &Line) -> bool {
        matches!((l.uptime, self.uptime),
            (Some(now), Some(seen)) if now < seen.last - MAX_JITTER_S)
    }

    /// Recognizes a restart by its GC ids. Within a file that has uptime, uptime shows it.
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
        (self.file.is_some() || !self.has_uptime(l)) && (two_older || old_pause)
    }

    /// Notes a GC id. Ids rise by one, so a jump between two files means that lines are missing.
    pub fn note_id(&mut self, id: u64) -> Option<Gap> {
        if self.newest_id.is_some_and(|newest| id <= newest) {
            return None;
        }
        let from = self.newest_id.replace(id);
        let file = self.file.take()?.name;
        let from = from.filter(|newest| id > newest + 1)?;
        Some(Gap { file, from, to: id })
    }

    fn has_uptime(&self, l: &Line) -> bool {
        l.uptime.is_some() || self.uptime.is_some()
    }

    /// Adds the time of one of the JVM's lines.
    pub fn extend(&mut self, l: &Line) {
        if let Some(file) = &mut self.file {
            Span::extend(&mut file.since.uptime, l.uptime);
            Span::extend(&mut file.since.wall, l.wall);
        }
        Span::extend(&mut self.uptime, l.uptime);
        if self.has_uptime(l) {
            Span::extend(&mut self.wall, l.wall);
            return;
        }
        let (Some(now), Some(wall)) = (l.wall, self.wall) else {
            Span::extend(&mut self.wall, l.wall);
            return;
        };
        let is_exit = l.has_tag("exit") || l.msg == "Heap";
        // No JVM collects or stops at a safepoint before its banner.
        let may_be_startup = l.gc_id.is_none() && !l.has_tag("safepoint") && !is_exit;
        let is_settled = is_exit || (!may_be_startup && l.gc_id >= self.newest_id);
        if is_settled {
            self.settle();
            Span::extend(&mut self.wall, l.wall);
            return;
        }
        let last = self.unsettled.as_ref().map_or(wall.last, |u| u.last);
        Unsettled::add(&mut self.unsettled, last, now);
        if may_be_startup {
            Unsettled::add(&mut self.startup, last, now);
        } else {
            self.startup = None;
        }
    }

    /// Accepts all lines so far as this run's.
    pub fn settle(&mut self) {
        self.startup = None;
        let last = self.unsettled.take().map(|u| u.last);
        Span::extend(&mut self.wall, last);
    }

    /// Ends this run where the JVM that logs the banner `l` started, and returns the next run.
    /// The lines before a banner come at once, so without uptime the start is after the longest
    /// silence among them.
    pub fn split_at_banner(&mut self, l: &Line) -> Run {
        let mut next = Run::new(false);
        self.file = None;
        if !self.has_uptime(l) {
            self.extend(l);
            if let Some(Unsettled { silence, .. }) = self.startup.take() {
                self.unsettled = None;
                Span::extend(&mut self.wall, Some(silence.first));
                Span::extend(&mut next.wall, Some(silence.last));
            }
        }
        next
    }

    /// Ends this run where the next one, which it returns, must have started: at the start of the
    /// current file, or else at the longest recent silence.
    pub fn split(&mut self) -> Run {
        let mut next = Run::new(true);
        let unsettled = self.unsettled.take();
        if let Some(file) = self.file.take() {
            (self.uptime, self.wall) = (file.before.uptime, file.before.wall);
            (next.uptime, next.wall) = (file.since.uptime, file.since.wall);
        } else if let Some(Unsettled { silence, .. }) = unsettled {
            Span::extend(&mut self.wall, Some(silence.first));
            Span::extend(&mut next.wall, Some(silence.last));
        }
        next
    }

    /// Whether the latest lines may turn out to belong to the next run.
    pub fn is_in_doubt(&self) -> bool {
        self.unsettled.is_some() || self.file.is_some()
    }

    /// When it started, by the clock that events use.
    pub fn start(&self) -> Option<f64> {
        self.uptime.or(self.wall).map(|span| span.first)
    }

    pub fn finish(mut self) -> FinishedRun {
        self.settle();
        FinishedRun {
            span: self.uptime.or(self.wall),
            headless: self.headless,
        }
    }
}
