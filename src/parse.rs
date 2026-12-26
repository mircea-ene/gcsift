//! Reads logs line by line: finds the collector, splits JVM runs, collects events.

use std::collections::VecDeque;
use std::io::{self, BufRead};
use std::path::PathBuf;

use crate::collector::{self, CollectorParser};
use crate::input::{self, RawLine, Warnings};
use crate::line::{
    EPOCH_MIN_SECS, Line, ends_in_decorators, parse_decimal, parse_line, records, split_generation,
    strip_escapes,
};
use crate::model::{
    Clock, Collector, Error, EvacuationFailure, Log, Safepoint, Stalls, Unfinished,
};
use crate::runs::{FinishedRun, Run, Sequences, is_in_order};
use crate::units::count;

/// What to call a pause whose line does not tell.
const UNNAMED_PAUSE: &str = "a pause";

/// A stop that a log without start lines shows before its end, and before it says of what kind.
const ANNOUNCED_STOP: &str = "a degenerated or full GC";

/// How many pauses that seemed to never end can still get their end, which is one for each other
/// JVM that writes to the same stream.
const MAX_ABANDONED: usize = 16;

/// Between a trigger and the pause it starts, in seconds. In logs it was at most 0.01.
const MAX_TRIGGER_S: f64 = 0.02;

/// How far apart two times can seem in a log that shows whole seconds only.
const WHOLE_SECOND_S: f64 = 1.0;

/// The only pause that can go on as another one.
const DEGENERATED_GC: &str = "Pause Degenerated GC";

/// How much text is kept until a line gives the collector away. Enough for 100,000 pauses of a
/// rotated log that lost its first file and has the banner of a later JVM.
const MAX_HELD_BYTES: usize = 16 << 20;

/// How many events, safepoints and JVM runs are read, each. All are kept in memory.
const MAX_ENTRIES: usize = if cfg!(test) { 1000 } else { 10_000_000 };

/// How often an earlier sequence of GC ids must go on before the log counts as mixed. JVMs that
/// write to one stream take turns all the time; fewer can come from logs joined by hand.
const MIN_RETURNS_OF_A_MIX: u32 = 3;

/// Parses one uncompressed log.
pub fn parse<R: BufRead>(mut r: R) -> Result<Log, Error> {
    let mut reader = Reader::new();
    reader.read(&mut r, "The input")?;
    reader.finish()
}

/// Parses rotated files as one continuous log. Gzip is recognized by content.
///
/// Files are read in the order of their timestamps, or as given where those do not tell.
pub fn parse_files(paths: &[PathBuf]) -> Result<Log, Error> {
    let mut reader = Reader::new();
    let files = input::prepare(paths, &mut reader.log.warnings);
    reader.lacks_a_number = input::lacks_a_number(&files);
    for file in files {
        reader.run.start_file(file.name.clone());
        // Each file can be its own JVM, so only what goes on within one counts.
        reader.sequences = Sequences::default();
        reader.files += 1;
        reader.is_file_start = true;
        input::open(&file.path)
            .map_err(Error::Io)
            .and_then(|mut r| reader.read(&mut *r, &file.name))
            .map_err(|e| match e {
                Error::Io(e) => {
                    let message = format!("{}: {e}", file.path.display());
                    Error::Io(io::Error::new(e.kind(), message))
                }
                Error::Unreadable(why) => {
                    Error::Unreadable(format!("{}: {why}", file.path.display()))
                }
                other => other,
            })?;
    }
    reader.finish()
}

struct Reader {
    log: Log,
    /// `None` until a line gives the collector away.
    collector: Option<Collector>,
    /// `None` until the current run has an event line for it.
    parser: Option<Box<dyn CollectorParser>>,
    /// Completed events from before the collector was known.
    held: VecDeque<HeldLine>,
    held_bytes: usize,
    /// How many were too many to keep, and how many of these are pauses.
    dropped: u64,
    dropped_pauses: u64,
    run: Run,
    finished: Vec<FinishedRun>,
    /// How many events were there at the last line that surely belonged to the current run.
    settled_events: usize,
    /// An untagged `Using G1` that waits for the next GC line to show whose it is.
    held_banner: Option<String>,
    /// The untagged line after it that says why the first collection starts. Never one that
    /// announces a stop, which shows at once that the banner is the JVM's.
    held_trigger: Option<String>,
    saw_text: bool,
    /// Whether an event has uptime, and whether one has only a date.
    events_have_uptime: bool,
    events_have_date: bool,
    files: usize,
    /// Whether the current file had none of the JVM's lines yet.
    is_file_start: bool,
    /// Whether a file has the end of one run and the start of the next.
    runs_share_file: bool,
    /// The pause that has started and not ended. A JVM has at most one, as it stops everything.
    open_pause: Option<OpenPause>,
    /// Pauses that another pause or JVM run followed before their end, oldest first.
    abandoned: VecDeque<OpenPause>,
    cut_warnings: Warnings,
    gap_warnings: Warnings,
    /// Whether the numbers of the files show that one is not there.
    lacks_a_number: bool,
    /// Between which GC ids files seem to be missing, and whether that is sure for one of them,
    /// unless it is in another place.
    gaps: Vec<(u64, u64)>,
    lacks_a_file: bool,
    sequences: Sequences,
    /// How often an earlier sequence of GC ids went on.
    returns: u32,
    /// Whether the latest collection did that.
    has_just_returned: bool,
}

struct HeldLine {
    run: u32,
    raw: String,
    /// Whether the line ends a pause that had started before the event before it.
    is_open_around: bool,
}

struct OpenPause {
    run: u32,
    /// The number of the file it started in.
    file: usize,
    gc_id: u64,
    name: &'static str,
    /// The clocks of the line that showed it.
    uptime: Option<f64>,
    wall: Option<f64>,
    /// Whether a banner came since. The same uptime can then be that of another JVM.
    is_before_banner: bool,
    /// Whether the JVM that writes here started a collection that somebody asked for, which it does
    /// not do while it waits for this pause.
    is_passed: bool,
    evacuation_failed: bool,
    /// Whether it is a degenerated GC that went on as a full GC.
    upgraded: bool,
    /// The run in which a line gave this name and GC id a length, but nothing shows that it is this
    /// pause that ended there. The CPU line after it does.
    maybe_ended_in: Option<u32>,
}

impl OpenPause {
    fn is(&self, gc_id: u64, name: &str) -> bool {
        self.gc_id == gc_id && self.name == name
    }

    /// Whether the clocks show that the pause of this line had begun when this one was logged. In a
    /// mixed log, lines of another JVM can look like a restart in between. After a real one, the
    /// same GC id is that of another pause.
    fn is_within(&self, l: &Line) -> bool {
        let has_uptime = self.uptime.and(l.uptime).is_some() && !self.is_before_banner;
        (has_uptime || self.wall.and(l.wall).is_some()) && self.can_end_at(l, MAX_TRIGGER_S)
    }

    /// Whether no clock shows that this line ends a pause that began at another time, which can be
    /// logged up to `slack_s` before it began.
    fn can_end_at(&self, l: &Line, slack_s: f64) -> bool {
        let ms = collector::pause_ms(l.msg).unwrap_or(0.0);
        self.shared_clocks(l)
            .all(|(at, end)| at <= end && at >= end - ms / 1000.0 - slack_s)
    }

    /// How far this was logged from the start of the pause of this line.
    fn distance_s(&self, l: &Line) -> f64 {
        let ms = collector::pause_ms(l.msg).unwrap_or(0.0);
        self.shared_clocks(l)
            .map(|(at, end)| (end - ms / 1000.0 - at).abs())
            .fold(0.0, f64::max)
    }

    /// The times of this pause and of the line, for each clock that both have.
    fn shared_clocks(&self, l: &Line) -> impl Iterator<Item = (f64, f64)> {
        let clocks = [(self.uptime, l.uptime), (self.wall, l.wall)];
        clocks.into_iter().filter_map(|(a, b)| a.zip(b))
    }

    /// Whether this can be the pause that goes on as a full GC at this line, which does not tell when
    /// it began. The uptime of a pause before a restart is higher, or by chance the same.
    fn can_go_on_at(&self, l: &Line, run: u32) -> bool {
        const MAX_S: f64 = 1.0;
        const MAX_DIFFERENCE_S: f64 = 0.05;
        let between = |from: Option<f64>, to: Option<f64>| Some(to? - from?);
        let uptime = self.uptime.filter(|_| !self.is_before_banner);
        let Some(uptime_s) = between(uptime, l.uptime) else {
            return self.run == run;
        };
        // In another JVM, the two clocks are apart by something else.
        let is_same_jvm = between(self.wall, l.wall)
            .is_none_or(|wall_s| (wall_s - uptime_s).abs() <= MAX_DIFFERENCE_S);
        self.run == run || ((0.0..=MAX_S).contains(&uptime_s) && is_same_jvm)
    }

    /// Which of several pauses this line most likely ends, or shows the start of: of those within
    /// which the clocks put it, the nearest, and the latest of equals. `None` if there are none.
    fn best_fit<'a>(
        pauses: impl Iterator<Item = (usize, &'a OpenPause)>,
        l: &Line,
    ) -> Option<usize> {
        pauses
            .filter(|(_, p)| p.is_within(l))
            .map(|(at, p)| (at, p.distance_s(l)))
            .reduce(|best, next| if next.1 <= best.1 { next } else { best })
            .map(|(at, _)| at)
    }

    fn end(self, is_late: bool) -> EndedPause {
        EndedPause {
            file: self.file,
            evacuation_failed: self.evacuation_failed,
            upgraded: self.upgraded,
            is_late,
        }
    }
}

struct EndedPause {
    /// The number of the file it started in.
    file: usize,
    evacuation_failed: bool,
    upgraded: bool,
    /// Whether another pause started after it.
    is_late: bool,
}

impl Reader {
    fn new() -> Self {
        Reader {
            log: Log {
                // Replaced in `finish`, which fails if no collector was found.
                collector: Collector::G1,
                jdk: None,
                runs: 1,
                wall_s: None,
                clock: None,
                events: Vec::new(),
                stalls: Stalls::default(),
                pacing_ms: None,
                worst_pacing: Vec::new(),
                safepoints: Vec::new(),
                unrecognized: 0,
                unread_pauses: 0,
                unfinished: Vec::new(),
                may_have_gc: false,
                mixed: false,
                times_unclear: false,
                cut_off: false,
                missing_file: false,
                warnings: Vec::new(),
                max_heap_kb: vec![None],
            },
            collector: None,
            parser: None,
            held: VecDeque::new(),
            held_bytes: 0,
            dropped: 0,
            dropped_pauses: 0,
            run: Run::new(true),
            finished: Vec::new(),
            settled_events: 0,
            held_banner: None,
            held_trigger: None,
            saw_text: false,
            events_have_uptime: false,
            events_have_date: false,
            files: 0,
            is_file_start: true,
            runs_share_file: false,
            open_pause: None,
            abandoned: VecDeque::new(),
            cut_warnings: Warnings::default(),
            gap_warnings: Warnings::default(),
            lacks_a_number: false,
            gaps: Vec::new(),
            lacks_a_file: false,
            sequences: Sequences::default(),
            returns: 0,
            has_just_returned: false,
        }
    }

    /// Reads one file; `name` is what warnings call it.
    fn read(&mut self, r: &mut dyn BufRead, name: &str) -> Result<(), Error> {
        let mut line = RawLine::default();
        let mut is_first = true;
        loop {
            let is_cut = match line.read(r) {
                Ok(false) => return Ok(()),
                Ok(true) => false,
                // Only a decoder reports this, for compressed data that stops too early.
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    if is_first && line.bytes.is_empty() {
                        return Err(Error::Io(e));
                    }
                    true
                }
                Err(e) => return Err(Error::Io(e)),
            };
            let mut bytes = line.bytes.as_slice();
            if is_first {
                bytes = input::text_start(bytes)?;
            }
            if line.is_too_long {
                // Its start alone could give a wrong number.
                self.saw_text = true;
                self.log.unrecognized += u64::from(line.has_gc_record);
                self.log.unread_pauses += u64::from(line.has_gc_record);
                bytes = &[];
            }
            // The last line of a file that is cut, or still being written.
            let is_partial = is_cut || !line.bytes.ends_with(b"\n");
            let text = String::from_utf8_lossy(bytes);
            let text = strip_escapes(&text);
            let mut records = records(&text).peekable();
            while let Some((record, l)) = records.next() {
                // What another record follows was cut short too.
                let is_cut_short = is_partial || records.peek().is_some();
                self.line(record, &l, is_cut_short)?;
                if is_cut_short && !is_cut && self.is_cut_before_text(record, &l) {
                    self.log.may_have_gc = true;
                    self.log.cut_off = true;
                    self.cut_warnings.push(|| {
                        format!("{name} has a line that is cut off, so a pause may be missing.")
                    });
                }
            }
            if is_cut {
                self.log.may_have_gc = true;
                self.log.cut_off = true;
                self.cut_warnings
                    .push(|| format!("{name} is cut off. Everything before the cut was read."));
                return Ok(());
            }
            let entries = [
                self.log.events.len(),
                self.log.safepoints.len(),
                self.finished.len(),
            ];
            if entries.iter().any(|&n| n > MAX_ENTRIES) {
                return Err(Error::TooLong);
            }
            is_first = false;
        }
    }

    /// Whether a line that is cut may have been about a pause that ended, but does not say so.
    fn is_cut_before_text(&self, raw: &str, l: &Line) -> bool {
        // Until then, nothing shows that the text is that of a JVM.
        if self.collector.is_none() {
            return false;
        }
        let has_no_text = match l.gc_id {
            Some(_) => l.msg.is_empty(),
            None => may_become_gc_id(l.msg) && (l.has_clock() || !l.msg.is_empty()),
        };
        let may_be_an_end = match l.tags {
            Some(_) => collector::is_for_ends(self.collector, l),
            // The tags of this line may be missing too.
            None => self.run.tagged == Some(false) || (l.has_clock() && l.msg.is_empty()),
        };
        ends_in_decorators(raw) || (has_no_text && may_be_an_end)
    }

    fn line(&mut self, raw: &str, l: &Line, is_partial: bool) -> Result<(), Error> {
        self.saw_text |= !l.msg.is_empty();
        self.log.may_have_gc |= l.gc_id.is_some() || (is_partial && l.msg.starts_with("GC("));
        if is_jdk8_record(l) {
            return Err(Error::LegacyFormat);
        }
        if collector::from_banner(l.msg).is_some() {
            return self.maybe_banner(raw, l);
        }
        if self.held_banner.is_some()
            && l.tags.is_none()
            && collector::is_trigger(l.msg)
            && !collector::announces_stop(l.msg)
        {
            self.held_trigger = Some(raw.to_string());
        }
        let safepoint = parse_safepoint(l);
        if self.is_jvm_line(l, safepoint.is_some()) {
            self.settle_banner(l)?;
            self.track_run(l);
            if l.gc_id.is_some() {
                self.run.tagged.get_or_insert(l.has_gc_tag());
            }
        } else if self.run.tagged == Some(false)
            && let Some(event) = hidden_event(l.msg)
        {
            self.log.unrecognized += 1;
            self.log.unread_pauses += u64::from(event.starts_with("Pause"));
        }
        if is_partial
            && l.has_gc_tag()
            && l.gc_id.is_none()
            && self.collector.is_some_and(collector::can_stall)
            && collector::may_become_stall(l.msg)
        {
            self.log.may_have_gc = true;
            self.log.unrecognized += 1;
            self.log.stalls.unread += 1;
        }
        let mut ended = None;
        // A start line that is cut before it says what starts.
        if is_partial
            && collector::is_for_pauses(self.collector, l)
            && l.gc_id
                .map_or_else(|| may_become_gc_id(l.msg), |_| "Pause".starts_with(l.msg))
        {
            self.log.may_have_gc = true;
            self.start_pause(l, l.gc_id.unwrap_or(u64::MAX), UNNAMED_PAUSE, true);
        } else if let Some(gc_id) = l.gc_id {
            ended = self.track_pause(gc_id, l, is_partial);
        }
        if self.log.jdk.is_none() {
            self.log.jdk = parse_version(l.msg);
        }
        let max_heap_kb = collector::max_heap_kb(l, self.run.tagged.is_none());
        // One entry for each run so far.
        if let Some(max_kb) = self.log.max_heap_kb.last_mut() {
            *max_kb = max_heap_kb.max(*max_kb);
        }
        if let Some(safepoint) = safepoint {
            self.log.safepoints.push(safepoint);
            return Ok(());
        }

        let is_nested = self.event_or_held_line(raw, l, ended.as_ref())?;
        if let Some(pause) = ended.filter(|p| p.is_late && !is_nested) {
            // A JVM stops for a pause, so within a file only another JVM's lines can come between
            // its two. Files in the wrong order can put any lines there.
            self.log.mixed |= pause.file == self.files;
        }
        // Application output can quote a GC line.
        let is_quoted = !l.has_gc_tag() && self.run.tagged != Some(false);
        if let Some(gc_id) = l.gc_id
            && !is_quoted
            && is_in_order(l.msg)
        {
            if !is_nested {
                self.has_just_returned = self.sequences.add(gc_id, l);
                self.returns += u32::from(self.has_just_returned);
            } else if gc_id == 0 && self.has_just_returned {
                // The ids of a nested pair are not in order, so this one is not added, and shows
                // that the one before it was its JVM's first collection. That continues nothing.
                self.has_just_returned = false;
                self.returns -= 1;
            }
        }
        Ok(())
    }

    /// Reads an event, or keeps its line until the collector is known. `ended` is the pause that
    /// ends here. Says whether another one was nested in it, which makes them one.
    fn event_or_held_line(
        &mut self,
        raw: &str,
        l: &Line,
        ended: Option<&EndedPause>,
    ) -> Result<bool, Error> {
        let is_open_around = ended.is_some_and(|p| p.is_late);
        // Application output can quote a GC line. If the collector is known already, this finds
        // files of another JVM that lost their first lines.
        let is_jvms = l.has_gc_tag() || (l.tags.is_none() && self.run.tagged != Some(true));
        if let Some(found) = collector::from_event(l).filter(|_| is_jvms) {
            self.found_collector(found)?;
        }
        // Stalls and triggers have no GC id, so an application can print something like them.
        if l.gc_id.is_some() || is_jvms {
            self.track_stop(l);
        }
        if self.collector.is_none() {
            let is_event = if l.gc_id.is_some() {
                collector::looks_timed(l.msg)
            } else {
                is_jvms && collector::is_stall(l.msg)
            };
            return Ok(is_event && self.hold(raw, l, is_open_around));
        }
        if l.gc_id.is_none() && !is_jvms {
            return Ok(false);
        }
        let known = self.log.events.len();
        let is_nested = self.event_line(l, is_open_around);
        if ended.is_some_and(|p| p.upgraded)
            && let Some(event) = self.log.events.get_mut(known)
        {
            collector::upgrade(event);
        }
        if ended.is_some_and(|p| p.evacuation_failed)
            && let Some(event) = self.log.events.get_mut(known)
        {
            event
                .evacuation_failure
                .get_or_insert(EvacuationFailure::Space);
        }
        self.note_settled_events();
        Ok(is_nested)
    }

    /// Keeps the line of an event until the collector is known. Says whether the event before it
    /// was nested in this one.
    fn hold(&mut self, raw: &str, l: &Line, is_open_around: bool) -> bool {
        let run = self.log.runs;
        let is_nested = self.held.back().is_some_and(|before| {
            before.run == run && collector::are_nested(&parse_line(&before.raw), l, is_open_around)
        });
        self.held_bytes += raw.len() + size_of::<HeldLine>();
        self.held.push_back(HeldLine {
            run,
            raw: raw.to_string(),
            is_open_around,
        });
        while self.held_bytes > MAX_HELD_BYTES
            && let Some(oldest) = self.held.pop_front()
        {
            self.held_bytes -= oldest.raw.len() + size_of::<HeldLine>();
            self.dropped += 1;
            self.dropped_pauses += u64::from(parse_line(&oldest.raw).msg.starts_with("Pause"));
        }
        is_nested
    }

    /// Opens a pause at other lines than its start that only come when the application stops, so
    /// that a JVM that was killed then is noticed with `-Xlog:gc` too, which has no start lines.
    fn track_stop(&mut self, l: &Line) {
        if let Some(gc_id) = l.gc_id {
            if collector::is_upgrade(l.msg) {
                self.upgrade_pause(gc_id, l);
            }
        } else if collector::announces_stop(l.msg) {
            self.log.may_have_gc = true;
            // A JVM logs one, and then its pause comes. So a second one is that of another JVM, even
            // if it is logged at the same time.
            self.start_pause(l, u64::MAX, ANNOUNCED_STOP, false);
        } else if collector::is_request(l.msg) {
            for pause in self.abandoned.iter_mut().chain(&mut self.open_pause) {
                pause.is_passed = true;
            }
        }
    }

    /// Notes that a degenerated GC goes on as a full GC. Like a failed evacuation, the parser of a
    /// mixed log may not know.
    fn upgrade_pause(&mut self, gc_id: u64, l: &Line) {
        self.identify_announced(gc_id, DEGENERATED_GC, l);
        let run = self.log.runs;
        let mut started = self.abandoned.iter_mut().chain(&mut self.open_pause).rev();
        let known = started.find(|p| p.is(gc_id, DEGENERATED_GC) && p.can_go_on_at(l, run));
        if let Some(pause) = known {
            pause.upgraded = true;
            return;
        }
        self.start_pause(l, gc_id, DEGENERATED_GC, false);
        if let Some(pause) = &mut self.open_pause {
            pause.upgraded = true;
        }
    }

    /// Tells which pause a trigger announced, now that a line has its GC id. Says whether one was.
    fn identify_announced(&mut self, gc_id: u64, name: &'static str, l: &Line) -> bool {
        if !collector::can_announce_stops(self.collector)
            || (name != DEGENERATED_GC && name != "Pause Full")
        {
            return false;
        }
        let run = self.log.runs;
        let mut known = self.abandoned.iter().chain(&self.open_pause);
        // In a mixed log, the trigger can be that of another JVM.
        if known.any(|p| p.is(gc_id, name) && (p.run == run || p.is_within(l))) {
            return false;
        }
        let mut announced: Vec<&mut OpenPause> = self
            .abandoned
            .iter_mut()
            .chain(&mut self.open_pause)
            .filter(|p| p.name == ANNOUNCED_STOP)
            .collect();
        let known = announced.iter().map(|p| &**p).enumerate();
        let found = OpenPause::best_fit(known, l)
            .or_else(|| announced.iter().rposition(|p| p.run == run && !p.is_passed));
        let Some(pause) = found.and_then(|at| announced.get_mut(at)) else {
            return false;
        };
        (pause.gc_id, pause.name) = (gc_id, name);
        true
    }

    /// Follows pauses from their `gc,start` line to the line with their length. Returns the pause
    /// that ends here, if its start was seen. Whether its evacuation failed is noted because the
    /// parser of a mixed log does not know: it is replaced when another JVM's lines come between.
    fn track_pause(&mut self, gc_id: u64, l: &Line, is_partial: bool) -> Option<EndedPause> {
        let msg = l.msg;
        if collector::is_evacuation_failure(msg) {
            let mut started = self.abandoned.iter_mut().chain(&mut self.open_pause).rev();
            if let Some(pause) = started.find(|p| p.gc_id == gc_id && p.name != "Pause Full") {
                pause.evacuation_failed = true;
            }
            return None;
        }
        // Only a JVM that also logs starts writes this, right after the length of each pause.
        if msg.starts_with("User=") {
            let run = self.log.runs;
            let mut waiting = self.abandoned.iter();
            let ended = waiting.rposition(|p| p.gc_id == gc_id && p.maybe_ended_in == Some(run));
            if let Some(pause) = ended.and_then(|at| self.abandoned.remove(at)) {
                self.log.mixed |= pause.file == self.files;
            }
            return None;
        }
        // A cut line may not even have the whole word.
        let is_pause =
            msg.starts_with("Pause") || (is_partial && !msg.is_empty() && "Pause".starts_with(msg));
        if !is_pause {
            return None;
        }
        let name = pause_name(msg);
        let was_announced = self.identify_announced(gc_id, name, l);
        if !collector::looks_timed(msg) {
            if !was_announced {
                self.start_pause(l, gc_id, name, is_partial);
            }
            return None;
        }
        let run = self.log.runs;
        let open_at = self.abandoned.len();
        let has_open = self.open_pause.is_some();
        // The open one is among them until it is clear which one ends.
        self.abandoned.extend(self.open_pause.take());
        let waiting = &mut self.abandoned;
        // After a restart, a JVM that logs no starts can end a pause with the same GC id, so
        // without a clock another run does not end this one.
        let can_end = |(at, p): &(usize, &OpenPause)| {
            p.is(gc_id, name) && (*at == open_at || p.run == run || p.is_within(l))
        };
        let last = waiting.iter().enumerate().rfind(can_end);
        let ended = last.map(|(at, _)| at).and_then(|last| {
            // Two JVMs that log to one file can pause under the same id. The clocks tell them
            // apart. The other one takes the place of the one that ends, and its file: whether
            // lines of several JVMs are mixed shows in the places alone.
            let known = waiting.iter().enumerate().filter(can_end);
            if let Some(best) = OpenPause::best_fit(known, l) {
                let files = (waiting[best].file, waiting[last].file);
                waiting.swap(best, last);
                (waiting[best].file, waiting[last].file) = files;
                // A failed evacuation is logged just before the end, so if this one has none noted,
                // that of the latest is most likely its own.
                let failed = std::mem::take(&mut waiting[best].evacuation_failed);
                let other = if waiting[last].evacuation_failed {
                    best
                } else {
                    last
                };
                waiting[other].evacuation_failed = failed;
            }
            waiting.remove(last).map(|p| p.end(last < open_at))
        });
        if has_open && ended.as_ref().is_none_or(|p| p.is_late) {
            self.open_pause = self.abandoned.pop_back();
        }
        if ended.is_none() {
            self.abandon_open_pause();
            let mut waiting = self.abandoned.iter_mut().rev();
            if let Some(pause) = waiting.find(|p| {
                p.is(gc_id, name)
                    && p.maybe_ended_in != Some(run)
                    && p.can_end_at(l, WHOLE_SECOND_S)
            }) {
                pause.maybe_ended_in = Some(run);
            }
        }
        ended
    }

    fn start_pause(&mut self, l: &Line, gc_id: u64, name: &'static str, is_partial: bool) {
        // The end of a pause, cut off, is not a new pause.
        let is_its_end = is_partial
            && self
                .open_pause
                .as_ref()
                .or(self.outer_pause())
                .is_some_and(|p| p.gc_id == gc_id && (p.name == name || name == UNNAMED_PAUSE));
        if !is_its_end {
            self.abandon_open_pause();
            self.open_pause = Some(OpenPause {
                run: self.log.runs,
                file: self.files,
                gc_id,
                name,
                uptime: l.uptime,
                wall: l.wall,
                is_before_banner: false,
                is_passed: false,
                evacuation_failed: false,
                upgraded: false,
                maybe_ended_in: None,
            });
        }
    }

    /// The latest pause that may have had another one nested in it.
    fn outer_pause(&self) -> Option<&OpenPause> {
        let last = self.abandoned.back()?;
        (collector::nests_full_gcs(self.collector) && last.name == "Pause Young").then_some(last)
    }

    /// Whether `inner`, which started next, can be nested in `outer`, so that both are one stop.
    fn is_around(&self, outer: &OpenPause, inner: Option<&OpenPause>) -> bool {
        collector::nests_full_gcs(self.collector)
            && outer.name == "Pause Young"
            && inner.is_some_and(|inner| {
                inner.name == "Pause Full"
                    && outer.run == inner.run
                    && outer.gc_id.checked_add(1) == Some(inner.gc_id)
            })
    }

    /// Gives up waiting for the end of the open pause, if there is one. It may still come.
    fn abandon_open_pause(&mut self) {
        let Some(pause) = self.open_pause.take() else {
            return;
        };
        self.abandoned.push_back(pause);
        if self.abandoned.len() > MAX_ABANDONED
            && let Some(oldest) = self.abandoned.pop_front()
            && !self.is_around(&oldest, self.abandoned.front())
        {
            self.record_unfinished(&oldest, false);
        }
    }

    fn record_unfinished(&mut self, pause: &OpenPause, at_end: bool) {
        let OpenPause { run, name, .. } = *pause;
        match self.log.unfinished.last_mut() {
            Some(known) if known.run == run => {
                known.count += 1;
                (known.name, known.at_end) = (name, at_end);
            }
            _ => self.log.unfinished.push(Unfinished {
                run,
                count: 1,
                name,
                at_end,
            }),
        }
    }

    /// Records all pauses that are still waiting for their end, at the end of the input.
    fn record_waiting_pauses(&mut self) {
        let is_last_open = self.open_pause.is_some();
        let mut waiting = std::mem::take(&mut self.abandoned);
        waiting.extend(self.open_pause.take());
        while let Some(pause) = waiting.pop_front() {
            if !self.is_around(&pause, waiting.front()) {
                self.record_unfinished(&pause, is_last_open && waiting.is_empty());
            }
        }
    }

    /// The runs of a mixed log are pieces of several JVMs, so nothing is kept per run.
    fn merge_mixed_runs(&mut self) {
        self.log.runs = 1;
        // The rows of one JVM do not tell where those of another come between them.
        self.log.pacing_ms = None;
        self.log.worst_pacing.clear();
        for event in &mut self.log.events {
            event.run = 1;
        }
        let mut heaps: Vec<u64> = self.log.max_heap_kb.iter().flatten().copied().collect();
        heaps.sort_unstable_by(|a, b| b.cmp(a));
        heaps.dedup();
        self.log.max_heap_kb = heaps.into_iter().map(Some).collect();
        if self.log.max_heap_kb.is_empty() {
            self.log.max_heap_kb.push(None);
        }
        let pauses = self.log.unfinished.iter().map(|u| u.count).sum();
        if let Some(mut last) = self.log.unfinished.pop() {
            (last.run, last.count) = (1, pauses);
            self.log.unfinished = vec![last];
        }
    }

    fn note_settled_events(&mut self) {
        if !self.run.is_in_doubt() {
            self.settled_events = self.log.events.len();
        }
    }

    /// Whether the line is the JVM's, so that its clock counts. Without tags, only GC ids,
    /// safepoints, stalls, the `Heap` line at exit and the trigger of a stop right after the banner can
    /// be told from application output.
    fn is_jvm_line(&self, l: &Line, is_safepoint: bool) -> bool {
        let untagged = self.run.tagged == Some(false)
            || (self.held_banner.is_some() && l.tags.is_none() && l.has_clock());
        let is_known = is_safepoint || l.msg == "Heap" || collector::is_stall(l.msg);
        l.gc_id.is_some()
            || l.has_gc_tag()
            || (untagged && is_known)
            // After a banner, the two prove each other.
            || (self.held_banner.is_some()
                && l.tags.is_none()
                && collector::announces_stop(l.msg))
    }

    /// Handles a line reading `Using G1`, which an application may print too.
    fn maybe_banner(&mut self, raw: &str, l: &Line) -> Result<(), Error> {
        if l.has_gc_tag() {
            self.held_banner = None;
            return self.banner(l);
        }
        if self.run.tagged == Some(false) {
            // Only a restarted JVM logs it again, and then uptime has gone back or, with other
            // options, the clocks are not the same.
            let restarted = match (l.uptime, self.run.uptime) {
                (Some(now), Some(seen)) => now < seen.last,
                (None, Some(_)) => l.wall.is_some(),
                (_, None) => true,
            };
            return if restarted { self.banner(l) } else { Ok(()) };
        }
        // Too early to know whether this JVM prints tags, or whether one that did was restarted
        // without them. Prefer a line with a clock.
        let held = self.held_banner.as_deref().map(parse_line);
        if l.has_clock() || !held.is_some_and(|held| held.has_clock()) {
            self.held_banner = Some(raw.to_string());
        }
        Ok(())
    }

    /// A GC line shows whether the untagged banner before it came from the JVM.
    fn settle_banner(&mut self, l: &Line) -> Result<(), Error> {
        let trigger = self.held_trigger.take();
        if let Some(raw) = self.held_banner.take()
            && !l.has_gc_tag()
        {
            self.banner(&parse_line(&raw))?;
            if let Some(raw) = trigger {
                self.trigger_line(&parse_line(&raw));
            }
        }
        Ok(())
    }

    fn trigger_line(&mut self, l: &Line) {
        self.track_stop(l);
        self.event_line(l, false);
    }

    fn banner(&mut self, l: &Line) -> Result<(), Error> {
        // Every JVM logs one before its first GC.
        if self.run.tagged.is_some() {
            self.runs_share_file |= !self.is_file_start;
            self.abandon_open_pause();
            let next = self.run.split_at_banner(l);
            self.next_run(next);
        }
        // The uptime of this JVM can be the same by chance, above all if it fails like the last.
        for pause in &mut self.abandoned {
            pause.is_before_banner = true;
        }
        self.track_run(l);
        self.run.starts_here();
        self.run.tagged.get_or_insert(l.has_gc_tag());
        match collector::from_banner(l.msg) {
            Some(found) => self.found_collector(found?),
            None => Ok(()),
        }
    }

    /// Notes the time and GC id of a line known to be the JVM's, and starts a new run if they
    /// show a restart.
    fn track_run(&mut self, l: &Line) {
        if self.run.uptime_went_back(l) {
            self.runs_share_file |= !self.is_file_start;
            self.abandon_open_pause();
            self.next_run(Run::new(true));
        } else if self.run.ids_went_back(l) {
            self.run.extend(l);
            self.restart_before_this_line();
        }
        if let Some(gap) = l.gc_id.and_then(|id| self.run.note_id(id, l)) {
            self.gaps.push((gap.from, gap.to));
            self.lacks_a_file |= gap.is_one_jvm || self.lacks_a_number;
            self.gap_warnings.push(|| {
                format!(
                    "GC ids jump from {} to {} at the start of {}. A file is missing or from \
                     another JVM, so run time may be overstated.",
                    gap.from, gap.to, gap.file
                )
            });
        }
        self.run.extend(l);
        self.is_file_start = false;
        self.note_settled_events();
    }

    /// Starts a new run that began some lines ago, and moves the events since then to it.
    fn restart_before_this_line(&mut self) {
        let ended = self.log.runs;
        let next = self.run.split();
        self.next_run(next);
        let Some(start) = self.run.start() else {
            return;
        };
        let doubtful = self.log.events[self.settled_events..].iter_mut();
        for event in doubtful.filter(|e| e.run == ended && e.time >= Some(start)) {
            event.run = self.log.runs;
        }
    }

    fn next_run(&mut self, next: Run) {
        let ended = std::mem::replace(&mut self.run, next);
        self.finished.push(ended.finish());
        self.parser = None;
        self.log.runs += 1;
        self.log.max_heap_kb.push(None);
    }

    fn found_collector(&mut self, found: Collector) -> Result<(), Error> {
        if let Some(known) = self.collector {
            if known == found {
                return Ok(());
            }
            let both = format!("{known} and {found} in one log");
            return Err(Error::UnsupportedCollector(both));
        }
        self.collector = Some(found);
        self.parser = Some(collector::parser_for(found));
        // What announced a stop before was text of an application.
        if !collector::can_announce_stops(self.collector) {
            self.abandoned.retain(|p| p.name != ANNOUNCED_STOP);
            self.open_pause.take_if(|p| p.name == ANNOUNCED_STOP);
        }

        let current = self.log.runs;
        for held in std::mem::take(&mut self.held) {
            if held.run != self.log.runs {
                self.parser = None;
                self.log.runs = held.run;
            }
            self.event_line(&parse_line(&held.raw), held.is_open_around);
        }
        if self.dropped > 0 {
            self.log.unrecognized += self.dropped;
            self.log.unread_pauses += self.dropped_pauses;
            self.log.warnings.push(format!(
                "The log names its collector so late that {} before that could not be kept, so \
                 the numbers lack them. Add the first file of the log.",
                count(self.dropped, "GC line")
            ));
        }
        if self.log.runs != current {
            self.parser = None;
            self.log.runs = current;
        }
        Ok(())
    }

    /// Says whether the event before this one was nested in it, which makes them one.
    fn event_line(&mut self, l: &Line, is_open_around: bool) -> bool {
        if self.parser.is_none()
            && let Some(collector) = self.collector
        {
            self.parser = Some(collector::parser_for(collector));
        }
        if let Some(parser) = &mut self.parser {
            let known = self.log.events.len();
            parser.line(l, &mut self.log);
            if self.log.events.len() > known {
                self.events_have_uptime |= l.uptime.is_some();
                self.events_have_date |= l.uptime.is_none() && l.wall.is_some();
                return collector::nests_full_gcs(self.collector)
                    && collector::join_nested(&mut self.log.events, is_open_around);
            }
        }
        false
    }

    fn finish(mut self) -> Result<Log, Error> {
        // After a tagged run, nothing confirms it.
        if let Some(raw) = self.held_banner.take()
            && self.run.tagged.is_none()
        {
            self.banner(&parse_line(&raw))?;
            if let Some(raw) = self.held_trigger.take() {
                self.trigger_line(&parse_line(&raw));
            }
        }
        self.record_waiting_pauses();
        let last = std::mem::replace(&mut self.run, Run::new(true));
        self.finished.push(last.finish());
        std::mem::take(&mut self.cut_warnings).add_to(&mut self.log.warnings, |n| {
            format!("Also {} cut off.", count(n, "more place"))
        });
        self.log.mixed |= self.returns >= MIN_RETURNS_OF_A_MIX;
        if self.log.mixed {
            self.merge_mixed_runs();
            self.log.warnings.push(
                "Lines of several JVMs are mixed in this log, so run time, throughput, \
                 allocation rate and the number of JVM runs are unknown. Write a log file for \
                 each process, as in -Xlog:gc*:file=gc-%p.log:time,uptime,level,tags"
                    .to_string(),
            );
        } else {
            std::mem::take(&mut self.gap_warnings).add_to(&mut self.log.warnings, |n| {
                format!(
                    "Also {} where GC ids jump between files.",
                    count(n, "more place")
                )
            });
            self.measure_runs();
            if self.returns > 0 {
                self.log.times_unclear = true;
                self.log.wall_s = None;
                for worst in &mut self.log.worst_pacing {
                    worst.run_s = None;
                }
                self.log.warnings.push(
                    "A collection goes on where an earlier JVM run stopped, so the order of the \
                     runs is not clear and run time is not known. Several JVMs may write to this \
                     log."
                        .to_string(),
                );
            } else {
                self.log.missing_file = self.lacks_a_file && !self.has_file_for_a_gap();
            }
        }
        self.warn_about_unfinished();
        self.settle_clock();
        match self.collector {
            Some(collector) => Ok(Log {
                collector,
                ..self.log
            }),
            None if !self.saw_text => Err(Error::Empty),
            None if !self.held.is_empty() => Err(Error::UnknownCollector),
            None => Err(Error::NotGcLog),
        }
    }

    /// Whether a run without its startup lines begins where GC ids jump. Then the files are in the
    /// wrong order.
    fn has_file_for_a_gap(&self) -> bool {
        let events = &self.log.events;
        (1..).zip(&self.finished).any(|(number, run)| {
            let first = events.get(events.partition_point(|e| e.run < number));
            let first = first.filter(|e| run.headless && e.run == number);
            first.and_then(|e| e.gc_id).is_some_and(|id| {
                let is_in = |&(from, to): &(u64, u64)| from < id && id < to;
                self.gaps.iter().any(is_in)
            })
        })
    }

    fn warn_about_unfinished(&mut self) {
        let mut warnings = Warnings::default();
        for unfinished in &self.log.unfinished {
            warnings.push(|| {
                let what = match unfinished.count {
                    1 => unfinished.name.to_string(),
                    n => format!("{n} pauses, the last {},", unfinished.name),
                };
                let place = if self.log.runs > 1 {
                    format!(" in JVM run {}", unfinished.run)
                } else {
                    String::new()
                };
                format!(
                    "{what} started{place} and has no end in the log, so the numbers lack that \
                     time. The log is incomplete, or the JVM was stopped during a pause."
                )
            });
        }
        warnings.add_to(&mut self.log.warnings, |n| {
            let runs = count(n, "more JVM run");
            format!("Also {runs} with pauses that have no end in the log.")
        });
    }

    /// Adds up the time of all runs. Lines are stamped when an event ends, so a run that begins
    /// with a pause starts before its first timestamp. A concurrent cycle does not count: the
    /// pauses during it are missing too if it began before the log.
    fn measure_runs(&mut self) {
        // Such a file fits before and after others, and uptime alone does not show where.
        let is_order_unknown =
            self.files > 1 && self.runs_share_file && self.finished.iter().all(|run| !run.has_wall);
        if is_order_unknown {
            self.log.warnings.push(
                "A file has the end of one JVM run and the start of another, so the order of the \
                 files is not certain and run time may be wrong. Logging wall time too avoids \
                 this: add the `time` decorator, as in `-Xlog:gc*:file=gc.log:time,uptime,level,tags`."
                    .to_string(),
            );
        }
        let mut headless = Warnings::default();
        let mut events = self.log.events.iter().peekable();
        for (number, run) in (1..).zip(&self.finished) {
            let first = events.peek().filter(|e| e.run == number);
            // On its own, a file from the middle of a rotated set is no surprise.
            if run.headless
                && self.finished.len() > 1
                && !is_order_unknown
                && let Some(id) = first.and_then(|e| e.gc_id)
                && id > 0
            {
                headless.push(|| {
                    let or = match self.files {
                        0 | 1 => "",
                        _ => ", or the files are out of order",
                    };
                    format!(
                        "Run {number} begins at GC({id}) without its startup lines. \
                         Earlier collections are missing{or}."
                    )
                });
            }
            let mut start = f64::INFINITY;
            while let Some(event) = events.next_if(|e| e.run == number) {
                if let Some(end) = event.time.filter(|_| event.is_pause()) {
                    start = start.min(end - event.duration_ms / 1000.0);
                }
            }
            if let Some(span) = run.span {
                let run_s = span.last - span.first.min(start.max(0.0));
                *self.log.wall_s.get_or_insert(0.0) += run_s;
                let mut worst = self.log.worst_pacing.iter_mut();
                if let Some(worst) = worst.find(|worst| worst.run == number) {
                    worst.run_s = Some(run_s);
                }
            }
        }
        headless.add_to(&mut self.log.warnings, |n| {
            let runs = count(n, "more JVM run");
            format!("Also {runs} without startup lines.")
        });
    }

    /// States what event times mean. In a log with both clocks, uptime is kept, and events that
    /// have only a date lose it, because one number cannot say which of the two it is.
    fn settle_clock(&mut self) {
        self.log.clock = match (self.events_have_uptime, self.events_have_date) {
            (true, _) => Some(Clock::Uptime),
            (false, true) => Some(Clock::UnixTime),
            (false, false) => None,
        };
        if self.events_have_uptime && self.events_have_date {
            for event in &mut self.log.events {
                event.time = event.time.filter(|&t| t < EPOCH_MIN_SECS);
            }
        }
    }
}

/// A completed event behind other text: `hello[0.3s] GC(2) Pause ... 0.5ms`.
fn hidden_event(msg: &str) -> Option<&str> {
    let (_, rest) = msg.rsplit_once("] GC(")?;
    let (_, event) = split_generation(rest.split_once(") ")?.1);
    collector::looks_timed(event).then_some(event)
}

/// Whether a line that is cut here may have gone on with a GC id.
fn may_become_gc_id(text: &str) -> bool {
    "GC(".starts_with(text)
        || text
            .strip_prefix("GC(")
            .is_some_and(|id| id.bytes().all(|b| b.is_ascii_digit()))
}

/// What to call a pause by its first words. Fixed texts, because they are printed.
fn pause_name(msg: &str) -> &'static str {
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

/// `2.1: [GC pause (G1 Evacuation Pause) (young), 0.01 secs]`, optionally with a date first or
/// no time at all, and with `#0: ` if GC ids are on. Strict, because one such line rejects the
/// whole input.
fn is_jdk8_record(l: &Line) -> bool {
    if l.gc_id.is_some() || l.tags.is_some() || l.level.is_some() || l.has_clock() {
        return false;
    }
    let Some(at) = l.msg.find('[') else {
        return false;
    };
    let (stamp, record) = l.msg.split_at(at);
    let Some(rest) = record
        .strip_prefix("[GC ")
        .or_else(|| record.strip_prefix("[Full GC "))
    else {
        return false;
    };
    let is_stamp = stamp.ends_with(": ")
        && stamp.starts_with(|c: char| c.is_ascii_digit() || c == '#')
        && stamp
            .bytes()
            .all(|b| b.is_ascii_digit() || b" .,:T+-Z#".contains(&b));
    if is_stamp {
        rest.starts_with(['(', '[']) || rest.starts_with("pause (")
    } else {
        stamp.is_empty()
            && (rest.contains("->") || rest.starts_with("pause ("))
            && rest.ends_with(" secs]")
    }
}

/// `Version: 17.0.7+7 (release)`
fn parse_version(msg: &str) -> Option<String> {
    let (version, build) = msg.strip_prefix("Version: ")?.split_once(" (")?;
    build.ends_with(')').then(|| version.to_string())
}

/// `Safepoint "X", ..., Reaching safepoint: 21708 ns, ..., Total: 1046375 ns`, as JDK 17 and 25
/// log it, or the older `Total time for which application threads were stopped: 0.0006115 seconds,
/// Stopping threads took: 0.0003832 seconds`.
fn parse_safepoint(l: &Line) -> Option<Safepoint> {
    let (reaching_ms, total_ms) = if let Some(fields) = l.msg.strip_prefix("Safepoint \"") {
        let millis = |label: &str| {
            let (_, rest) = fields.split_once(label)?;
            let (nanos, _) = rest.split_once(" ns")?;
            Some(parse_decimal(nanos)? / 1e6)
        };
        (millis(", Reaching safepoint: ")?, millis(", Total: ")?)
    } else {
        let (total, reaching) = l
            .msg
            .strip_prefix("Total time for which application threads were stopped: ")?
            .strip_suffix(" seconds")?
            .split_once(" seconds, Stopping threads took: ")?;
        (parse_decimal(reaching)? * 1e3, parse_decimal(total)? * 1e3)
    };
    Some(Safepoint {
        time: l.uptime.or(l.wall),
        reaching_ms,
        total_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_with_too_many_entries_is_refused() {
        let event = "[1.0s][gc] GC(0) Pause Full (System.gc()) 60M->6M(64M) 1.0ms\n";
        let safepoint = "[1.0s][safepoint] Safepoint \"Cleanup\", Time since last: 1 ns, \
                         Reaching safepoint: 2 ns, At safepoint: 3 ns, Total: 5 ns\n";
        for (line, more) in [(event, 1), (safepoint, 1), ("[0.0s][gc] Using G1\n", 2)] {
            let text = |n: usize| format!("[0.0s][gc] Using G1\n{event}{}", line.repeat(n));
            assert!(parse(text(MAX_ENTRIES - 2).as_bytes()).is_ok(), "{line}");
            let got = parse(text(MAX_ENTRIES + more).as_bytes());
            assert!(matches!(got, Err(Error::TooLong)), "{line}");
        }
    }
}
