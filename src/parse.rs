//! Reads logs line by line: finds the collector, splits JVM runs, collects events.

use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use flate2::bufread::MultiGzDecoder;

use crate::collector::{self, CollectorParser};
use crate::line::{Line, parse_decimal, parse_line};
use crate::model::{Collector, Error, Log, Safepoint};

const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// How far uptime may step back within one run. Threads stamp a line before they get to write
/// it; JDK 25 logs showed steps of up to 0.02 ms, and a busy machine can stretch that.
/// A restart steps back by nearly the whole previous run.
const MAX_JITTER_S: f64 = 0.1;

/// Parses one uncompressed log.
pub fn parse<R: BufRead>(mut r: R) -> Result<Log, Error> {
    let mut reader = Reader::new();
    reader.read(&mut r)?;
    reader.finish()
}

/// Parses rotated files as one continuous log, oldest first. Gzip is recognized by content.
pub fn parse_files(paths: &[PathBuf]) -> Result<Log, Error> {
    let mut reader = Reader::new();
    for path in paths {
        reader.read_file(path).map_err(|e| match e {
            Error::Io(e) => Error::Io(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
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
    /// An untagged `Using G1` from before the first line with a GC id.
    early_banner: Option<String>,
    saw_text: bool,
}

/// What has been seen of the current JVM lifetime.
#[derive(Default)]
struct Run {
    uptime: Option<Span>,
    wall: Option<Span>,
    /// Whether this JVM prints GC tags. `None` until its banner or first line with a GC id.
    tagged: Option<bool>,
}

#[derive(Clone, Copy)]
struct Span {
    first: f64,
    last: f64,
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
            },
            collector: None,
            parser: None,
            held: Vec::new(),
            run: Run::default(),
            early_banner: None,
            saw_text: false,
        }
    }

    fn read_file(&mut self, path: &Path) -> Result<(), Error> {
        let mut file = BufReader::new(File::open(path)?);
        if file.fill_buf()?.starts_with(&GZIP_MAGIC) {
            self.read(&mut BufReader::new(MultiGzDecoder::new(file)))
        } else {
            self.read(&mut file)
        }
    }

    fn read(&mut self, r: &mut dyn BufRead) -> Result<(), Error> {
        let mut buffer = Vec::new();
        while r.read_until(b'\n', &mut buffer)? > 0 {
            self.line(&String::from_utf8_lossy(&buffer))?;
            buffer.clear();
        }
        Ok(())
    }

    fn line(&mut self, raw: &str) -> Result<(), Error> {
        let l = &parse_line(raw);
        self.saw_text |= !l.msg.is_empty();
        if is_jdk8_record(l) {
            return Err(Error::LegacyFormat);
        }
        if collector::from_banner(l.msg).is_some() {
            return self.maybe_banner(raw, l);
        }
        let safepoint = parse_safepoint(l);
        if l.gc_id.is_some() {
            self.settle_early_banner(l)?;
            self.track_run(l);
            self.run.tagged.get_or_insert(has_gc_tag(l));
        } else if has_gc_tag(l)
            || (self.run.tagged == Some(false) && (safepoint.is_some() || l.msg == "Heap"))
        {
            self.track_run(l);
        }
        if self.log.jdk.is_none() {
            self.log.jdk = parse_version(l.msg);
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

    /// Handles a line reading `Using G1`, which an application may print too.
    fn maybe_banner(&mut self, raw: &str, l: &Line) -> Result<(), Error> {
        if has_gc_tag(l) {
            self.early_banner = None;
            return self.banner(l);
        }
        let Some(tagged) = self.run.tagged else {
            // Too early to know whether this JVM prints tags. Prefer a line with a clock.
            let better = match &self.early_banner {
                Some(seen) => !has_clock(&parse_line(seen)) && has_clock(l),
                None => true,
            };
            if better {
                self.early_banner = Some(raw.to_string());
            }
            return Ok(());
        };
        // Mid-run only a restarted JVM logs it, and then uptime has gone back.
        let restarted = match (l.uptime, self.run.uptime) {
            (Some(now), Some(seen)) => now < seen.last,
            (None, None) => !tagged,
            _ => false,
        };
        if restarted { self.banner(l) } else { Ok(()) }
    }

    /// The first line with a GC id shows whether an untagged banner came from the JVM.
    fn settle_early_banner(&mut self, l: &Line) -> Result<(), Error> {
        match self.early_banner.take() {
            Some(raw) if !has_gc_tag(l) => self.banner(&parse_line(&raw)),
            _ => Ok(()),
        }
    }

    fn banner(&mut self, l: &Line) -> Result<(), Error> {
        let went_on = matches!((l.uptime, self.run.uptime),
            (Some(now), Some(seen)) if now >= seen.last);
        if self.run.tagged.is_some() && !went_on {
            self.next_run();
        }
        self.track_run(l);
        self.run.tagged.get_or_insert(has_gc_tag(l));
        match collector::from_banner(l.msg) {
            Some(found) => self.found_collector(found?),
            None => Ok(()),
        }
    }

    /// Notes the time of a line known to be the JVM's, and starts a new run if uptime went back.
    fn track_run(&mut self, l: &Line) {
        let stepped_back = matches!((l.uptime, self.run.uptime),
            (Some(now), Some(seen)) if now < seen.last - MAX_JITTER_S);
        if stepped_back {
            self.next_run();
        }
        Span::extend(&mut self.run.uptime, l.uptime);
        Span::extend(&mut self.run.wall, l.wall);
    }

    fn next_run(&mut self) {
        self.end_run();
        self.log.runs += 1;
    }

    fn end_run(&mut self) {
        let run = std::mem::take(&mut self.run);
        if let Some(span) = run.uptime.or(run.wall) {
            *self.log.wall_s.get_or_insert(0.0) += span.last - span.first;
        }
        self.parser = None;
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
        if let Some(raw) = self.early_banner.take() {
            self.banner(&parse_line(&raw))?;
        }
        self.end_run();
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
}

fn has_clock(l: &Line) -> bool {
    l.uptime.is_some() || l.wall.is_some()
}

/// Application output can have brackets too, such as `[3ms][http]`.
fn has_gc_tag(l: &Line) -> bool {
    l.tags
        .is_some_and(|tags| tags.split(',').any(|t| t == "gc" || t == "safepoint"))
}

/// `2.1: [GC pause (G1 Evacuation Pause) (young), 0.01 secs]`, optionally with a date first or
/// no time at all. Strict, because one such line rejects the whole input.
fn is_jdk8_record(l: &Line) -> bool {
    if l.gc_id.is_some() || l.tags.is_some() || l.level.is_some() || has_clock(l) {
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
        && stamp.starts_with(|c: char| c.is_ascii_digit())
        && stamp
            .bytes()
            .all(|b| b.is_ascii_digit() || b" .,:T+-Z".contains(&b));
    if is_stamp {
        rest.starts_with(['(', '[']) || rest.starts_with("pause (")
    } else {
        stamp.is_empty() && rest.contains("->") && rest.ends_with(" secs]")
    }
}

/// `Version: 17.0.7+7 (release)`
fn parse_version(msg: &str) -> Option<String> {
    let (version, build) = msg.strip_prefix("Version: ")?.split_once(" (")?;
    build.ends_with(')').then(|| version.to_string())
}

/// `Safepoint "X", ..., Reaching safepoint: 21708 ns, ..., Total: 1046375 ns`, as JDK 17 and 25 log it.
fn parse_safepoint(l: &Line) -> Option<Safepoint> {
    let fields = l.msg.strip_prefix("Safepoint \"")?;
    let millis = |label: &str| {
        let (_, rest) = fields.split_once(label)?;
        let (nanos, _) = rest.split_once(" ns")?;
        Some(parse_decimal(nanos)? / 1e6)
    };
    Some(Safepoint {
        time: l.uptime.or(l.wall),
        reaching_ms: millis(", Reaching safepoint: ")?,
        total_ms: millis(", Total: ")?,
    })
}
