//! Reads logs line by line: finds the collector, splits JVM runs, collects events.

use std::io::{self, BufRead};
use std::path::PathBuf;

use crate::collector::{self, CollectorParser};
use crate::input;
use crate::line::{Line, parse_decimal, parse_line, records, strip_escapes};
use crate::model::{Collector, Error, Log, Safepoint};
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
        reader.file_start = Some(file.name.clone());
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
    /// An untagged `Using G1` that waits for the next GC line to show whose it is.
    held_banner: Option<String>,
    /// The name of the current file until its first new GC id.
    file_start: Option<String>,
    saw_text: bool,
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
                events: Vec::new(),
                stalls: 0,
                safepoints: Vec::new(),
                unrecognized: 0,
                warnings: Vec::new(),
                max_heap_kb: None,
            },
            collector: None,
            parser: None,
            held: Vec::new(),
            run: Run::new(true),
            finished: Vec::new(),
            held_banner: None,
            file_start: None,
            saw_text: false,
        }
    }

    /// Reads one file; `name` is what warnings call it.
    fn read(&mut self, r: &mut dyn BufRead, name: &str) -> Result<(), Error> {
        let mut buffer = Vec::new();
        let mut is_first = true;
        loop {
            let result = r.read_until(b'\n', &mut buffer);
            let is_cut = match result {
                Ok(0) => return Ok(()),
                Ok(_) => false,
                // Only a decoder reports this, for compressed data that stops too early.
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    if is_first && buffer.is_empty() {
                        return Err(Error::Io(e));
                    }
                    true
                }
                Err(e) => return Err(Error::Io(e)),
            };
            let bytes = if is_first {
                input::text_start(&buffer)?
            } else {
                &buffer
            };
            let text = String::from_utf8_lossy(bytes);
            for (record, l) in records(&strip_escapes(&text)) {
                self.line(record, &l)?;
            }
            if is_cut {
                self.log.warnings.push(format!(
                    "{name} is cut off. Everything before the cut was read."
                ));
                return Ok(());
            }
            is_first = false;
            buffer.clear();
        }
    }

    fn line(&mut self, raw: &str, l: &Line) -> Result<(), Error> {
        self.saw_text |= !l.msg.is_empty();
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
        } else if self.run.tagged == Some(false) && hides_event(l.msg) {
            self.log.unrecognized += 1;
        }
        if self.log.jdk.is_none() {
            self.log.jdk = parse_version(l.msg);
        }
        if let Some(size) = l.msg.strip_prefix("Heap Max Capacity: ") {
            self.log.max_heap_kb = self.log.max_heap_kb.max(collector::parse_kb(size));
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
        self.event_line(l)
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
            self.next_run(false);
        }
        self.track_run(l);
        self.run.headless = false;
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
            self.next_run(true);
        } else if l.has_tag("init") && self.run.newest_id.is_some() {
            self.next_run(false);
        } else if self.run.ids_went_back(l) {
            self.run.extend(l);
            self.restart_at_silence();
        }
        if let Some(id) = l.gc_id {
            self.check_file_gap(id);
            self.run.newest_id = self.run.newest_id.max(Some(id));
        }
        self.run.extend(l);
    }

    /// Starts a new run where the log was last silent for long, and moves the events since.
    fn restart_at_silence(&mut self) {
        let ended = self.log.runs;
        let start = self.run.split_at_silence();
        self.next_run(true);
        let Some(start) = start else { return };
        self.run.start_wall_at(start);
        let events = self.log.events.iter_mut().rev();
        for event in events.take_while(|e| e.run == ended && e.time >= Some(start)) {
            event.run = self.log.runs;
        }
    }

    /// GC ids rise by one, so a jump between two files means that one is missing.
    fn check_file_gap(&mut self, id: u64) {
        let Some(newest) = self.run.newest_id else {
            self.file_start = None;
            return;
        };
        if id > newest
            && let Some(name) = self.file_start.take()
            && id > newest + 1
        {
            self.log.warnings.push(format!(
                "GC ids jump from {newest} to {id} at the start of {name}. A file may be missing."
            ));
        }
    }

    /// `headless` means that nothing from the new JVM's startup was seen.
    fn next_run(&mut self, headless: bool) {
        let ended = std::mem::replace(&mut self.run, Run::new(headless));
        self.finished.push(ended.finish());
        self.parser = None;
        self.log.runs += 1;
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
            parser.line(l, &mut self.log);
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
        let last = std::mem::replace(&mut self.run, Run::new(true));
        self.finished.push(last.finish());
        self.measure_runs();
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

    /// Adds up the time of all runs. Lines are stamped when an event ends, so a run that begins
    /// with a pause starts before its first timestamp. A concurrent cycle does not count: the
    /// pauses during it are missing too if it began before the log.
    fn measure_runs(&mut self) {
        let mut events = self.log.events.iter().peekable();
        for (number, run) in (1..).zip(&self.finished) {
            let first = events.peek().filter(|e| e.run == number);
            // On its own, a file from the middle of a rotated set is no surprise.
            if run.headless
                && self.finished.len() > 1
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
}

/// Whether a completed event sits behind other text: `hello[0.3s] GC(2) Pause ... 0.5ms`.
fn hides_event(msg: &str) -> bool {
    msg.rsplit_once("] GC(")
        .and_then(|(_, rest)| rest.split_once(") "))
        .is_some_and(|(_, event)| collector::looks_timed(event))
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
