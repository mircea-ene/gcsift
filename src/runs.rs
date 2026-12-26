//! One JVM lifetime within a log: its clocks, its GC ids, and where the next one begins.

use crate::collector::{is_cycle_in_order, is_stall, looks_timed};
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

/// How far the GC id of a whole collection is above the one before it: a concurrent cycle takes
/// an id in between.
const MAX_NEXT_PAUSE_ID_STEP: u64 = 2;

/// How many recent sequences of GC ids are kept, which is one for each JVM in a mixed stream.
const MAX_SEQUENCES: usize = 8;

/// How far the start time of one JVM, wall time less uptime, may seem to move between two lines.
const MAX_START_STEP_S: f64 = 1.0;

/// How soon after the last line of one file the next file goes on if it was changed in the middle
/// of a JVM's startup, which takes a few milliseconds.
const MAX_STARTUP_STEP_S: f64 = 1.0;

/// Pauses that are a whole collection, not a step of a concurrent cycle, and those at the start of
/// a cycle, which always have the newest id.
const WHOLE_PAUSES: [&str; 6] = [
    "Pause Young",
    "Pause Full",
    "Pause Mixed",
    "Pause Initial Mark",
    "Pause Init Mark",
    "Pause Degenerated GC",
];

/// Whether this is the one line of each whole collection that comes in the order of the GC ids: the
/// one with the length of the pause, or that of a cycle of ZGC.
pub(crate) fn is_in_order(msg: &str) -> bool {
    (looks_timed(msg) && WHOLE_PAUSES.iter().any(|pause| msg.starts_with(pause)))
        || is_cycle_in_order(msg)
}

/// Sequences of rising GC ids within a file, the latest first. One JVM makes one, and once
/// another has begun, never takes up an old one again. Lines of several JVMs do.
#[derive(Default)]
pub(crate) struct Sequences(Vec<Sequence>);

struct Sequence {
    id: u64,
    uptime: Option<f64>,
    wall: Option<f64>,
}

impl Sequence {
    fn goes_on_with(&self, next: &Sequence) -> bool {
        let is_later = |before: Option<f64>, now: Option<f64>| match (before, now) {
            (Some(before), Some(now)) => now >= before - MAX_JITTER_S,
            _ => true,
        };
        // A JVM's collections never share an id, so an equal one is another JVM's.
        next.id > self.id
            && next.id - self.id <= MAX_NEXT_PAUSE_ID_STEP
            && is_later(self.uptime, next.uptime)
            && is_later(self.wall, next.wall)
            && match (self.started(), next.started()) {
                (Some(before), Some(now)) => (now - before).abs() < MAX_START_STEP_S,
                _ => true,
            }
    }

    /// When its JVM started, which both clocks together tell.
    fn started(&self) -> Option<f64> {
        Some(self.wall? - self.uptime?)
    }
}

impl Sequences {
    /// Adds a whole collection. Says whether it takes up a sequence again that another one had
    /// followed.
    pub fn add(&mut self, id: u64, l: &Line) -> bool {
        let next = Sequence {
            id,
            uptime: l.uptime,
            wall: l.wall,
        };
        let known = self.0.iter().position(|s| s.goes_on_with(&next));
        match known {
            Some(at) => drop(self.0.remove(at)),
            None => self.0.truncate(MAX_SEQUENCES - 1),
        }
        self.0.insert(0, next);
        // A JVM's first collection continues nothing: in a crash loop every run has one.
        id > 0 && known.is_some_and(|at| at > 0)
    }
}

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
    /// Whether it had several ids. A single one may be that of an old cycle.
    has_several_ids: bool,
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
    /// Whether all its lines so far may be a JVM's startup.
    is_startup: bool,
}

impl FileStart {
    /// Whether a JVM whose banner has just been read has logged nothing before this file.
    fn is_new_jvm(&self) -> bool {
        let (Some(before), Some(since)) = (self.before.wall, self.since.wall) else {
            return false;
        };
        let goes_on = (0.0..MAX_STARTUP_STEP_S).contains(&(since.first - before.last));
        self.is_startup && !goes_on
    }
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
    /// Whether the clocks show that the same JVM wrote both.
    pub is_one_jvm: bool,
}

/// Wall times that may belong to this run or, if the JVM has restarted, to the next one.
struct Unsettled {
    last: f64,
    /// The time of the latest line, which is before `last` if the clock went back.
    latest: f64,
    /// The last line of this run and the first of the next one, if there was a restart.
    restart: (f64, f64),
}

impl Unsettled {
    /// Adds a line at `now`; `last` is the time of the line before it.
    ///
    /// The restart is where the clock went back, because the JVMs ran at the same time or their
    /// logs were joined in the wrong order. Otherwise it is at the longest time without a line.
    fn add(unsettled: &mut Option<Unsettled>, last: f64, now: f64) {
        let u = unsettled.get_or_insert(Unsettled {
            last,
            latest: last,
            restart: (last, last),
        });
        let (end, start) = u.restart;
        let went_back = start < end;
        if now < u.latest - MAX_JITTER_S || (!went_back && now - u.last > start - end) {
            u.restart = (u.last, now);
        }
        u.latest = now;
        u.last = u.last.max(now);
    }
}

/// A run that has ended.
pub(crate) struct FinishedRun {
    pub span: Option<Span>,
    pub has_wall: bool,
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
            is_startup: true,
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
    pub fn note_id(&mut self, id: u64, l: &Line) -> Option<Gap> {
        if self.newest_id.is_some_and(|newest| id <= newest) {
            return None;
        }
        let from = self.newest_id.replace(id);
        let is_newest_known = !self.headless || self.has_several_ids;
        self.has_several_ids |= from.is_some();
        let FileStart { name, before, .. } = self.file.take()?;
        let from = from.filter(|newest| id - newest > 1)?;
        let start = |wall: Option<f64>, uptime: Option<f64>| Some(wall? - uptime?);
        let last = |span: Option<Span>| span.map(|span| span.last);
        let starts = start(last(before.wall), last(before.uptime)).zip(start(l.wall, l.uptime));
        Some(Gap {
            file: name,
            from,
            to: id,
            is_one_jvm: is_newest_known
                && starts.is_some_and(|(a, b)| (a - b).abs() < MAX_START_STEP_S),
        })
    }

    fn has_uptime(&self, l: &Line) -> bool {
        l.uptime.is_some() || self.uptime.is_some()
    }

    /// Adds the time of one of the JVM's lines.
    pub fn extend(&mut self, l: &Line) {
        let is_exit = l.has_tag("exit") || l.msg == "Heap";
        // No JVM collects or stops at a safepoint before its banner.
        let may_be_startup =
            l.gc_id.is_none() && !l.has_tag("safepoint") && !is_exit && !is_stall(l.msg);
        if let Some(file) = &mut self.file {
            Span::extend(&mut file.since.uptime, l.uptime);
            Span::extend(&mut file.since.wall, l.wall);
            file.is_startup &= may_be_startup;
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
    /// Without uptime, that is at the start of the file if the JVM has its own, or else at the
    /// most likely place among the lines before the banner, which come at once.
    pub fn split_at_banner(&mut self, l: &Line) -> Run {
        if self.has_uptime(l) {
            return Run::new(false);
        }
        self.extend(l);
        self.unsettled = self.startup.take();
        self.file = self.file.take().filter(FileStart::is_new_jvm);
        Run {
            headless: false,
            ..self.split()
        }
    }

    /// Ends this run where the next one, which it returns, must have started: at the start of the
    /// current file, or else at the most likely place among the recent lines.
    pub fn split(&mut self) -> Run {
        let mut next = Run::new(true);
        let unsettled = self.unsettled.take();
        if let Some(file) = self.file.take() {
            (self.uptime, self.wall) = (file.before.uptime, file.before.wall);
            (next.uptime, next.wall) = (file.since.uptime, file.since.wall);
        } else if let Some(Unsettled { restart, .. }) = unsettled {
            Span::extend(&mut self.wall, Some(restart.0));
            Span::extend(&mut next.wall, Some(restart.1));
        }
        next
    }

    /// Notes the JVM's banner. The run surely started in this file, so the file's start is no
    /// longer where it may turn out to end.
    pub fn starts_here(&mut self) {
        self.settle();
        self.file = None;
        self.headless = false;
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
            has_wall: self.wall.is_some(),
            headless: self.headless,
        }
    }
}
