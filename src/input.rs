//! Log files as they come from users: repeated, in shell order, compressed, saved by an editor.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use flate2::bufread::MultiGzDecoder;

use crate::line::{records, strip_escapes};
use crate::model::Error;
use crate::runs::{MAX_JITTER_S, Span};

const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
const ZIP_MAGICS: [&[u8]; 2] = [b"PK\x03\x04", b"PK\x05\x06"];
const UTF8_MARK: &[u8] = b"\xef\xbb\xbf";
const UTF16_MARKS: [&[u8]; 2] = [b"\xff\xfe", b"\xfe\xff"];

/// How much of a file's end is searched for its last timestamp before all of it is read.
const TAIL_BYTES: u64 = 64 * 1024;

pub(crate) struct Input {
    pub path: PathBuf,
    /// What warnings call it.
    pub name: String,
}

/// Drops repeated paths and puts rotated files in time order. Each change adds a warning.
pub(crate) fn prepare(paths: &[PathBuf], warnings: &mut Vec<String>) -> Vec<Input> {
    let mut unique: Vec<&PathBuf> = Vec::new();
    let mut seen = Vec::new();
    let mut repeated: Vec<&PathBuf> = Vec::new();
    for path in paths {
        // A path that does not resolve fails when it is opened.
        let real = path.canonicalize().unwrap_or_else(|_| path.clone());
        match seen.iter().position(|known| *known == real) {
            Some(at) if !repeated.contains(&unique[at]) => repeated.push(unique[at]),
            Some(_) => {}
            None => {
                seen.push(real);
                unique.push(path);
            }
        }
    }

    let file_name = |path: &Path| path.file_name().map(|n| n.to_string_lossy().into_owned());
    let names: Vec<_> = unique.iter().map(|path| file_name(path)).collect();
    let ambiguous = (1..names.len()).any(|i| names[..i].contains(&names[i]));
    let name = |path: &Path| match file_name(path) {
        Some(name) if !ambiguous => name,
        _ => path.display().to_string(),
    };
    for path in repeated {
        let name = name(path);
        warnings.push(format!(
            "{name} was given more than once. It was read once."
        ));
    }
    let given: Vec<Input> = unique
        .iter()
        .map(|path| Input {
            path: path.to_path_buf(),
            name: name(path),
        })
        .collect();
    in_time_order(given, warnings)
}

/// The JVM reuses the numbers of rotated files, so only their content shows which is oldest.
/// Files that overlap in time come from different JVMs, and then the given order stays.
fn in_time_order(files: Vec<Input>, warnings: &mut Vec<String>) -> Vec<Input> {
    // Reading a pipe to look at its times would use it up.
    let regular = |file: &Input| file.path.metadata().is_ok_and(|m| m.is_file());
    if files.len() < 2 || !files.iter().all(regular) {
        return files;
    }
    let clocks: Vec<Option<Clocks>> = files.iter().map(|f| Clocks::of(&f.path)).collect();
    // A file without any text, such as one the JVM has only just opened, fits anywhere.
    let spans = |clock: fn(&Clocks) -> Option<Span>| {
        let timed = clocks.iter().enumerate();
        timed
            .filter_map(|(at, clocks)| Some((at, clocks.as_ref()?)))
            .map(|(at, clocks)| Some((at, clock(clocks)?)))
            .collect::<Option<Vec<(usize, Span)>>>()
    };
    let Some(mut spans) = spans(|c| c.wall).or_else(|| spans(|c| c.uptime)) else {
        return files;
    };
    if spans.is_sorted_by(|(_, a), (_, b)| a.first <= b.first) {
        return files;
    }
    spans.sort_by(|(_, a), (_, b)| a.first.total_cmp(&b.first));
    let restarts_inside = |s: &Span| s.last < s.first - MAX_JITTER_S;
    let overlap = |pair: &[(usize, Span)]| pair[1].1.first < pair[0].1.last - MAX_JITTER_S;
    if spans.iter().any(|(_, s)| restarts_inside(s)) || spans.windows(2).any(overlap) {
        return files;
    }

    let mut files: Vec<Option<Input>> = files.into_iter().map(Some).collect();
    let ordered: Vec<Input> = spans
        .iter()
        .filter_map(|(at, _)| files[*at].take())
        .collect();
    let names: Vec<&str> = ordered.iter().map(|f| f.name.as_str()).collect();
    warnings.push(format!(
        "The files were read in time order: {}.",
        names.join(", ")
    ));
    ordered
}

/// The first and last time in a file, for each clock that the JVM's lines carry.
#[derive(Default)]
struct Clocks {
    uptime: Option<Span>,
    wall: Option<Span>,
}

impl Clocks {
    /// `None` for an empty file. Errors are left to the real read, which reports them.
    fn of(path: &Path) -> Option<Clocks> {
        let mut clocks = Clocks::default();
        let mut file = BufReader::new(File::open(path).ok()?);
        let (is_empty, is_gzip) = {
            let start = file.fill_buf().ok()?;
            (start.is_empty(), start.starts_with(&GZIP_MAGIC))
        };
        if is_empty {
            return None;
        }
        if is_gzip {
            clocks.scan(&mut BufReader::new(MultiGzDecoder::new(file)), false);
            return Some(clocks);
        }

        clocks.scan(&mut file, true);
        let mut tail = Clocks::default();
        let tail_at = file
            .get_ref()
            .metadata()
            .map_or(0, |m| m.len().saturating_sub(TAIL_BYTES));
        if file.seek(SeekFrom::Start(tail_at)).is_ok() {
            tail.scan(&mut file, false);
        }
        if tail.is_empty() && tail_at > 0 && file.rewind().is_ok() {
            tail.scan(&mut file.take(tail_at), false);
        }
        for (span, tail) in [
            (&mut clocks.uptime, tail.uptime),
            (&mut clocks.wall, tail.wall),
        ] {
            if let (Some(span), Some(tail)) = (span, tail) {
                span.last = tail.last;
            }
        }
        Some(clocks)
    }

    fn is_empty(&self) -> bool {
        self.uptime.is_none() && self.wall.is_none()
    }

    /// Notes the time of every line that is surely the JVM's, or only of the first such line.
    fn scan(&mut self, r: &mut dyn BufRead, only_first: bool) {
        let mut buffer = Vec::new();
        while r.read_until(b'\n', &mut buffer).is_ok_and(|n| n > 0) {
            let text = String::from_utf8_lossy(&buffer);
            for (_, l) in records(&strip_escapes(&text)) {
                if l.gc_id.is_some() || l.has_gc_tag() {
                    for (span, time) in [(&mut self.uptime, l.uptime), (&mut self.wall, l.wall)] {
                        if let Some(t) = time {
                            span.get_or_insert(Span { first: t, last: t }).last = t;
                        }
                    }
                }
            }
            if only_first && !self.is_empty() {
                return;
            }
            buffer.clear();
        }
    }
}

/// Opens a log. Gzip is recognized by content, not by name.
pub(crate) fn open(path: &Path) -> io::Result<Box<dyn BufRead>> {
    let mut file = BufReader::new(File::open(path)?);
    if file.fill_buf()?.starts_with(&GZIP_MAGIC) {
        Ok(Box::new(BufReader::new(MultiGzDecoder::new(file))))
    } else {
        Ok(Box::new(file))
    }
}

/// Checks the first line of a file for formats that are not plain text, and returns it without
/// a UTF-8 byte order mark.
pub(crate) fn text_start(line: &[u8]) -> Result<&[u8], Error> {
    if ZIP_MAGICS.iter().any(|magic| line.starts_with(magic)) {
        let message = "this is a zip archive; unpack it first and pass the log files inside";
        return Err(Error::Unreadable(message.to_string()));
    }
    if UTF16_MARKS.iter().any(|mark| line.starts_with(mark)) {
        let message = "the text is encoded as UTF-16; save it as UTF-8 first";
        return Err(Error::Unreadable(message.to_string()));
    }
    Ok(line.strip_prefix(UTF8_MARK).unwrap_or(line))
}
