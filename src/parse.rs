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
    /// Whether this JVM prints a level or tags. `None` until its first certain line.
    decorated: Option<bool>,
    saw_text: bool,
    saw_legacy: bool,
}

/// What has been seen of the current JVM lifetime.
#[derive(Default)]
struct Run {
    uptime: Option<Span>,
    wall: Option<Span>,
    /// A collector banner or a line with a GC id.
    started: bool,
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
            decorated: None,
            saw_text: false,
            saw_legacy: false,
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
        let banner = collector::from_banner(l.msg).transpose()?;
        self.track_run(l, banner.is_some());
        if let Some(found) = banner {
            return self.found_collector(found);
        }
        if self.log.jdk.is_none() {
            self.log.jdk = parse_version(l.msg);
        }
        if let Some(safepoint) = parse_safepoint(l) {
            self.log.safepoints.push(safepoint);
            return Ok(());
        }

        if self.collector.is_none() {
            let Some(found) = collector::from_event(l) else {
                self.saw_legacy |= l.msg.contains("[GC ") || l.msg.contains("[Full GC");
                if l.gc_id.is_some() && collector::split_timed(l.msg).is_some() {
                    self.held.push((self.log.runs, raw.to_string()));
                }
                return Ok(());
            };
            self.found_collector(found)?;
        }
        self.event_line(l)
    }

    /// Starts a new run if this line shows that the JVM restarted, then notes its time.
    fn track_run(&mut self, l: &Line, banner: bool) {
        let tagged = l.level.is_some() || l.tags.is_some();
        let from_gc = banner || l.gc_id.is_some();
        if from_gc && self.decorated.is_none() {
            self.decorated = Some(tagged);
        }
        // Application output such as `[3ms] GET /` must not pass for JVM uptime.
        if !tagged && self.decorated != Some(false) {
            return;
        }

        let stepped_back = matches!((l.uptime, self.run.uptime),
            (Some(now), Some(seen)) if now < seen.last - MAX_JITTER_S);
        if stepped_back || (banner && self.run.started) {
            self.end_run();
            self.log.runs += 1;
        }
        Span::extend(&mut self.run.uptime, l.uptime);
        Span::extend(&mut self.run.wall, l.wall);
        self.run.started |= from_gc;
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
            None if self.saw_legacy => Err(Error::LegacyFormat),
            None => Err(Error::NotGcLog),
        }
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
