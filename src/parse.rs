//! Reads logs line by line: finds the collector, splits JVM runs, collects events.

use std::io::{self, BufRead};
use std::path::PathBuf;

use crate::collector::{self, CollectorParser};
use crate::input::{self, RawLine};
use crate::line::{EPOCH_MIN_SECS, Line, parse_decimal, parse_line, records, strip_escapes};
use crate::model::{Clock, Collector, Error, Log, Safepoint, Unfinished};
use crate::runs::{FinishedRun, Run};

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
    for file in input::prepare(paths, &mut reader.log.warnings) {
        reader.run.start_file(file.name.clone());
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
    /// Completed pauses from before the collector was known, with their run.
    held: Vec<(u32, String)>,
    run: Run,
    finished: Vec<FinishedRun>,
    /// How many events were there at the last line that surely belonged to the current run.
    settled_events: usize,
    /// An untagged `Using G1` that waits for the next GC line to show whose it is.
    held_banner: Option<String>,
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
}

struct OpenPause {
    run: u32,
    gc_id: u64,
    name: &'static str,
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
                stalls: 0,
                safepoints: Vec::new(),
                unrecognized: 0,
                unread_pauses: 0,
                unfinished: Vec::new(),
                may_have_gc: false,
                warnings: Vec::new(),
                max_heap_kb: vec![None],
            },
            collector: None,
            parser: None,
            held: Vec::new(),
            run: Run::new(true),
            finished: Vec::new(),
            settled_events: 0,
            held_banner: None,
            saw_text: false,
            events_have_uptime: false,
            events_have_date: false,
            files: 0,
            is_file_start: true,
            runs_share_file: false,
            open_pause: None,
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
            for (record, l) in records(&strip_escapes(&text)) {
                self.line(record, &l, is_partial)?;
            }
            if is_cut {
                self.log.may_have_gc = true;
                self.log.warnings.push(format!(
                    "{name} is cut off. Everything before the cut was read."
                ));
                return Ok(());
            }
            is_first = false;
        }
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
        if let Some(gc_id) = l.gc_id {
            self.track_pause(gc_id, l.msg, is_partial);
        }
        if self.log.jdk.is_none() {
            self.log.jdk = parse_version(l.msg);
        }
        if let Some(size) = l.msg.strip_prefix("Heap Max Capacity: ") {
            // One entry for each run so far.
            if let Some(max_kb) = self.log.max_heap_kb.last_mut() {
                *max_kb = collector::parse_kb(size).max(*max_kb);
            }
        }
        if let Some(safepoint) = safepoint {
            self.log.safepoints.push(safepoint);
            return Ok(());
        }

        if self.collector.is_none() {
            let Some(found) = collector::from_event(l) else {
                if l.gc_id.is_some() && collector::looks_timed(l.msg) {
                    self.held.push((self.log.runs, raw.to_string()));
                }
                return Ok(());
            };
            self.found_collector(found)?;
        }
        self.event_line(l)?;
        self.note_settled_events();
        Ok(())
    }

    /// Follows pauses from their `gc,start` line to the line with their length.
    fn track_pause(&mut self, gc_id: u64, msg: &str, is_partial: bool) {
        // A cut line may not even have the whole word.
        let is_pause =
            msg.starts_with("Pause") || (is_partial && !msg.is_empty() && "Pause".starts_with(msg));
        if !is_pause {
            return;
        }
        // Lines of one pause have its id. Any other pause shows that the open one never ended.
        if self.open_pause.as_ref().is_some_and(|p| p.gc_id != gc_id) {
            self.end_open_pause(false);
        }
        self.open_pause = (!collector::looks_timed(msg)).then(|| OpenPause {
            run: self.log.runs,
            gc_id,
            name: pause_name(msg),
        });
    }

    /// Records the open pause, if there is one, as never finished.
    fn end_open_pause(&mut self, at_end: bool) {
        let Some(OpenPause { run, name, .. }) = self.open_pause.take() else {
            return;
        };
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

    fn note_settled_events(&mut self) {
        if !self.run.is_in_doubt() {
            self.settled_events = self.log.events.len();
        }
    }

    /// Whether the line is the JVM's, so that its clock counts. Without tags, only GC ids,
    /// safepoints and the `Heap` line at exit can be told from application output.
    fn is_jvm_line(&self, l: &Line, is_safepoint: bool) -> bool {
        let untagged = self.run.tagged == Some(false)
            || (self.held_banner.is_some() && l.tags.is_none() && l.has_clock());
        l.gc_id.is_some() || l.has_gc_tag() || (untagged && (is_safepoint || l.msg == "Heap"))
    }

    /// Handles a line reading `Using G1`, which an application may print too.
    fn maybe_banner(&mut self, raw: &str, l: &Line) -> Result<(), Error> {
        if l.has_gc_tag() {
            self.held_banner = None;
            return self.banner(l);
        }
        if self.run.tagged == Some(false) {
            // Only a restarted JVM logs it again, and then uptime has gone back.
            let restarted = match (l.uptime, self.run.uptime) {
                (Some(now), Some(seen)) => now < seen.last,
                (None, None) => true,
                _ => false,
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
        match self.held_banner.take() {
            Some(raw) if !l.has_gc_tag() => self.banner(&parse_line(&raw)),
            _ => Ok(()),
        }
    }

    fn banner(&mut self, l: &Line) -> Result<(), Error> {
        // Every JVM logs one before its first GC.
        if self.run.tagged.is_some() {
            self.runs_share_file |= !self.is_file_start;
            self.end_open_pause(false);
            let next = self.run.split_at_banner(l);
            self.next_run(next);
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
            self.end_open_pause(false);
            self.next_run(Run::new(true));
        } else if self.run.ids_went_back(l) {
            self.run.extend(l);
            self.restart_before_this_line();
        }
        if let Some(gap) = l.gc_id.and_then(|id| self.run.note_id(id)) {
            self.log.warnings.push(format!(
                "GC ids jump from {} to {} at the start of {}. A file is missing or from another \
                 JVM, so run time may be overstated.",
                gap.from, gap.to, gap.file
            ));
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
        self.parser = Some(collector::parser_for(found)?);

        let current = self.log.runs;
        for (run, raw) in std::mem::take(&mut self.held) {
            if run != self.log.runs {
                self.parser = None;
                self.log.runs = run;
            }
            self.event_line(&parse_line(&raw))?;
        }
        if self.log.runs != current {
            self.parser = None;
            self.log.runs = current;
        }
        Ok(())
    }

    fn event_line(&mut self, l: &Line) -> Result<(), Error> {
        if self.parser.is_none()
            && let Some(collector) = self.collector
        {
            self.parser = Some(collector::parser_for(collector)?);
        }
        if let Some(parser) = &mut self.parser {
            let known = self.log.events.len();
            parser.line(l, &mut self.log);
            if self.log.events.len() > known {
                self.events_have_uptime |= l.uptime.is_some();
                self.events_have_date |= l.uptime.is_none() && l.wall.is_some();
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Log, Error> {
        // After a tagged run, nothing confirms it.
        if let Some(raw) = self.held_banner.take()
            && self.run.tagged.is_none()
        {
            self.banner(&parse_line(&raw))?;
        }
        self.end_open_pause(true);
        self.warn_about_unfinished();
        let last = std::mem::replace(&mut self.run, Run::new(true));
        self.finished.push(last.finish());
        self.measure_runs();
        self.settle_clock();
        match self.collector {
            Some(collector) => Ok(Log {
                collector,
                ..self.log
            }),
            None if !self.saw_text => Err(Error::Empty),
            None if !self.held.is_empty() => {
                Err(Error::UnsupportedCollector("not identified".to_string()))
            }
            None => Err(Error::NotGcLog),
        }
    }

    fn warn_about_unfinished(&mut self) {
        for unfinished in &self.log.unfinished {
            let what = match unfinished.count {
                1 => unfinished.name.to_string(),
                n => format!("{n} pauses, the last {},", unfinished.name),
            };
            let place = if self.log.runs > 1 {
                format!(" in JVM run {}", unfinished.run)
            } else {
                String::new()
            };
            self.log.warnings.push(format!(
                "{what} started{place} and has no end in the log, so the numbers lack that time. \
                 The log is incomplete, or the JVM was stopped during a pause."
            ));
        }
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
                self.log.warnings.push(format!(
                    "Run {number} begins at GC({id}) without its startup lines. \
                     Earlier collections are missing, or the files are out of order."
                ));
            }
            let mut start = f64::INFINITY;
            while let Some(event) = events.next_if(|e| e.run == number) {
                if let Some(end) = event.time.filter(|_| event.is_pause()) {
                    start = start.min(end - event.duration_ms / 1000.0);
                }
            }
            if let Some(span) = run.span {
                let first = span.first.min(start.max(0.0));
                *self.log.wall_s.get_or_insert(0.0) += span.last - first;
            }
        }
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
    let (_, event) = rest.split_once(") ")?;
    collector::looks_timed(event).then_some(event)
}

/// What to call a pause by its first words. Fixed texts, because they are printed.
fn pause_name(msg: &str) -> &'static str {
    const NAMES: [&str; 6] = [
        "Pause Young",
        "Pause Full",
        "Pause Mixed",
        "Pause Remark",
        "Pause Cleanup",
        "Pause Initial Mark",
    ];
    NAMES
        .into_iter()
        .find(|name| msg.starts_with(name))
        .unwrap_or("a pause")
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
