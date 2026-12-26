//! Log files as they come from users: repeated, in shell order, compressed, saved by an editor.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use flate2::bufread::MultiGzDecoder;

use crate::line::{parse_digits, records, strip_escapes};
use crate::model::Error;
use crate::runs::{MAX_JITTER_S, Span};
use crate::units::count;

const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];
const ZIP_MAGICS: [&[u8]; 2] = [b"PK\x03\x04", b"PK\x05\x06"];
const UTF8_MARK: &[u8] = b"\xef\xbb\xbf";
const UTF16_MARKS: [&[u8]; 2] = [b"\xff\xfe", b"\xfe\xff"];

/// How much of a file's end is searched first for its last timestamp and GC ids.
const TAIL_BYTES: u64 = 64 * 1024;

/// Longest line that is read. The JVM's are a few hundred bytes; hostile or binary input has
/// lines of any length.
const MAX_LINE_BYTES: u64 = 64 * 1024;

/// How many different GC ids from each end of a file show where it belongs. One line may be of an
/// older concurrent cycle, but only one such cycle is open at a time.
const ENOUGH_IDS: usize = 2;

/// How many warnings of one kind are spelled out.
const SHOWN_WARNINGS: usize = 3;

/// Warnings of one kind, of which only the first few are kept.
#[derive(Default)]
pub(crate) struct Warnings {
    shown: Vec<String>,
    rest: u64,
}

impl Warnings {
    pub fn push(&mut self, warning: impl FnOnce() -> String) {
        if self.shown.len() < SHOWN_WARNINGS {
            self.shown.push(warning());
        } else {
            self.rest += 1;
        }
    }

    /// Adds them to `out`; `rest` says how many more there are.
    pub fn add_to(self, out: &mut Vec<String>, rest: impl FnOnce(u64) -> String) {
        out.extend(self.shown);
        if self.rest > 0 {
            out.push(rest(self.rest));
        }
    }
}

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
    let mut given_again = Warnings::default();
    for path in repeated {
        given_again.push(|| format!("{} was given more than once. It was read once.", name(path)));
    }
    given_again.add_to(warnings, |n| {
        let files = count(n, "more file");
        format!("Also {files} given more than once, each read once.")
    });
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
/// The given order stays where that does not tell.
fn in_time_order(files: Vec<Input>, warnings: &mut Vec<String>) -> Vec<Input> {
    // Reading a pipe to look at its times would use it up.
    let regular = |file: &Input| file.path.metadata().is_ok_and(|m| m.is_file());
    if files.len() < 2 || !files.iter().all(regular) {
        return files;
    }
    // A file without any text, such as one the JVM has only just opened, fits anywhere.
    let excerpts: Vec<Excerpt> = files
        .iter()
        .enumerate()
        .filter_map(|(at, file)| Excerpt::of(&file.path, at))
        .collect();
    let (order, one_jvm) = if excerpts.iter().all(|e| e.wall.is_some()) {
        (order_by_wall(&excerpts), true)
    } else if excerpts.iter().all(|e| e.uptime.is_some()) {
        order_by_uptime(&excerpts, rotation_numbers(&files).as_deref())
    } else {
        return files;
    };
    if order.is_sorted() {
        return files;
    }

    let mut files: Vec<Option<Input>> = files.into_iter().map(Some).collect();
    let ordered: Vec<Input> = order.iter().filter_map(|&at| files[at].take()).collect();
    let names: Vec<&str> = ordered.iter().map(|f| f.name.as_str()).collect();
    let how = if one_jvm {
        "The files were read in time order"
    } else {
        "The files come from several JVM runs and were read in this order"
    };
    warnings.push(format!("{how}: {}.", names.join(", ")));
    ordered
}

/// Positions in time order, or as given if the files overlap in time.
fn order_by_wall(excerpts: &[Excerpt]) -> Vec<usize> {
    let mut sorted: Vec<(&Excerpt, Span)> =
        excerpts.iter().filter_map(|e| Some((e, e.wall?))).collect();
    sorted.sort_by(|(e, a), (f, b)| {
        let uptime = |e: &Excerpt| e.uptime.map_or(0.0, |uptime| uptime.first);
        let by_wall = a.first.total_cmp(&b.first);
        // Files that start at the same time are of one JVM.
        by_wall
            .then(uptime(e).total_cmp(&uptime(f)))
            .then(a.last.total_cmp(&b.last))
    });
    let spans: Vec<(usize, Span)> = sorted.iter().map(|(e, span)| (e.at, *span)).collect();
    let is_backward = |s: &Span| s.last < s.first - MAX_JITTER_S;
    let overlap = |pair: &[(usize, Span)]| pair[1].1.first < pair[0].1.last - MAX_JITTER_S;
    if spans.iter().any(|(_, s)| is_backward(s)) || spans.windows(2).any(overlap) {
        return excerpts.iter().map(|e| e.at).collect();
    }
    spans.iter().map(|(at, _)| *at).collect()
}

/// Positions in order, and whether all files seem to be from one JVM.
///
/// Every JVM starts its uptime again, so files are first joined where both uptime and GC ids go
/// on without a gap. `numbers` are the files' places in a rotated set.
fn order_by_uptime(excerpts: &[Excerpt], numbers: Option<&[u64]>) -> (Vec<usize>, bool) {
    // A restarted JVM that does the same work fills files alike. Then the numbers decide.
    let is_next = |chain: &Chain, file: &Excerpt| {
        let last = chain.files.last();
        numbers.is_some_and(|n| last.is_some_and(|&at| n[at].checked_add(1) == Some(n[file.at])))
    };
    let mut sorted: Vec<(&Excerpt, Span)> = excerpts
        .iter()
        .filter_map(|e| Some((e, e.uptime?)))
        .collect();
    if sorted.iter().any(|(_, s)| s.last < s.first - MAX_JITTER_S) {
        return (excerpts.iter().map(|e| e.at).collect(), false);
    }
    sorted.sort_by(|(_, a), (_, b)| a.first.total_cmp(&b.first));

    let mut chains: Vec<Chain> = Vec::new();
    for (file, span) in sorted {
        let before = chains
            .iter_mut()
            .filter(|chain| chain.last - MAX_JITTER_S <= span.first)
            .filter_map(|chain| {
                let same_ids = file.ids_go_on_from(chain.newest_id);
                // Files without a GC fit any ids.
                let rank = (same_ids == Some(true), is_next(chain, file), chain.last);
                (same_ids != Some(false)).then_some((chain, rank))
            })
            .max_by(|(_, a), (_, b)| (a.0, a.1).cmp(&(b.0, b.1)).then(a.2.total_cmp(&b.2)));
        let chain = match before {
            Some((chain, _)) => chain,
            None => {
                chains.push(Chain {
                    files: Vec::new(),
                    first_id: None,
                    newest_id: None,
                    first: span.first,
                    last: span.last,
                });
                let at = chains.len() - 1;
                &mut chains[at]
            }
        };
        chain.files.push(file.at);
        chain.first_id = chain.first_id.or(file.first_ids.iter().copied().max());
        chain.newest_id = file.newest_id.or(chain.newest_id);
        chain.last = span.last;
    }

    let newest = numbers.and_then(|n| (0..n.len()).max_by_key(|&at| n[at]));
    let is_current = |chain: &Chain| newest.is_some() && chain.files.last().copied() == newest;
    // With gaps, files are missing or there are several JVMs. Only if the current file also comes
    // last can the gaps be one JVM's.
    let gap_fits = |pair: &[Chain]| {
        pair[0].last - MAX_JITTER_S <= pair[1].first && pair[1].first_id > pair[0].newest_id
    };
    let one_jvm = chains.len() < 2
        || (chains.last().is_some_and(is_current) && chains.windows(2).all(gap_fits));
    if !one_jvm {
        chains.sort_by_key(|chain| (is_current(chain), chain.files.iter().min().copied()));
    }
    let order = chains.into_iter().flat_map(|chain| chain.files).collect();
    (order, one_jvm)
}

/// Files that seem to be one JVM's, in order and without a gap.
struct Chain {
    /// Positions in the given order.
    files: Vec<usize>,
    /// `None` if none of the files has a GC.
    first_id: Option<u64>,
    newest_id: Option<u64>,
    first: f64,
    last: f64,
}

/// The numbers of a rotated set: `gc.log.<number>` and one `gc.log`, which the JVM is writing or
/// wrote last and which gets the highest number here. `None` if the names are not like that.
/// Any of the files may have been compressed since.
fn rotation_numbers(files: &[Input]) -> Option<Vec<u64>> {
    let names: Vec<String> = files
        .iter()
        .map(|f| Some(f.path.file_name()?.to_string_lossy().into_owned()))
        .collect::<Option<_>>()?;
    let names: Vec<&str> = names
        .iter()
        .map(|name| name.strip_suffix(".gz").unwrap_or(name))
        .collect();
    let base = *names.iter().min_by_key(|name| name.len())?;
    let numbers: Vec<Option<u64>> = names
        .iter()
        .map(|name| parse_digits(name.strip_prefix(base)?.strip_prefix('.')?))
        .collect();
    let next = numbers.iter().flatten().max()?.checked_add(1)?;
    // Exactly one file is the current one, and all others are numbered.
    let is_ring = numbers.iter().filter(|n| n.is_none()).count() == 1;
    is_ring.then(|| numbers.iter().map(|n| n.unwrap_or(next)).collect())
}

/// Whether the numbers of a rotated set show that one of its files is not there.
pub(crate) fn lacks_a_number(files: &[Input]) -> bool {
    rotation_numbers(files).is_some_and(|all| all.iter().any(|&n| n > 0 && !all.contains(&(n - 1))))
}

/// What a look at both ends of a file shows of its place among others.
struct Excerpt {
    /// Its position in the given order.
    at: usize,
    uptime: Option<Span>,
    wall: Option<Span>,
    /// Its first few different ids. Empty only if the file has no GC.
    first_ids: Vec<u64>,
    /// `None` only if the file has no GC.
    newest_id: Option<u64>,
}

impl Excerpt {
    /// `None` for an empty file. Errors are left to the real read, which reports them.
    fn of(path: &Path, at: usize) -> Option<Excerpt> {
        let mut file = BufReader::new(File::open(path).ok()?);
        let (is_empty, is_gzip) = {
            let start = file.fill_buf().ok()?;
            (start.is_empty(), start.starts_with(&GZIP_MAGIC))
        };
        if is_empty {
            return None;
        }
        if is_gzip {
            return Some(Self::scan(
                &mut BufReader::new(MultiGzDecoder::new(file)),
                at,
                false,
            ));
        }

        let mut excerpt = Self::scan(&mut file, at, true);
        let len = file.get_ref().metadata().ok()?.len();
        let mut tail_bytes = TAIL_BYTES;
        // An idle JVM may log no GC for megabytes.
        let tail = loop {
            file.seek(SeekFrom::Start(len.saturating_sub(tail_bytes)))
                .ok()?;
            let tail = Self::scan(&mut file, at, false);
            let is_enough = tail.has_clock() && tail.first_ids.len() >= excerpt.first_ids.len();
            if is_enough || tail_bytes >= len {
                break tail;
            }
            tail_bytes = tail_bytes.saturating_mul(8);
        };
        for (span, tail) in [
            (&mut excerpt.uptime, tail.uptime),
            (&mut excerpt.wall, tail.wall),
        ] {
            if let (Some(span), Some(tail)) = (span, tail) {
                span.last = tail.last;
            }
        }
        excerpt.newest_id = tail.newest_id;
        Some(excerpt)
    }

    fn has_clock(&self) -> bool {
        self.uptime.is_some() || self.wall.is_some()
    }

    /// Whether its GC ids go on after `newest`. One GC's lines may be in two files. `None` if
    /// either has no ids.
    fn ids_go_on_from(&self, newest: Option<u64>) -> Option<bool> {
        let newest = newest.filter(|_| !self.first_ids.is_empty())?;
        let ids = &mut self.first_ids.iter();
        Some(ids.any(|&id| id == newest || Some(id) == newest.checked_add(1)))
    }

    /// Notes times and ids of the lines that are surely the JVM's: of all, or of enough at the
    /// start to show when the file begins and with which ids.
    fn scan(r: &mut dyn BufRead, at: usize, only_start: bool) -> Excerpt {
        let mut excerpt = Excerpt {
            at,
            uptime: None,
            wall: None,
            first_ids: Vec::new(),
            newest_id: None,
        };
        let mut line = RawLine::default();
        while line.read(r).is_ok_and(|more| more) {
            if line.is_too_long {
                continue;
            }
            let text = String::from_utf8_lossy(&line.bytes);
            for (_, l) in records(&strip_escapes(&text)) {
                if l.gc_id.is_none() && !l.has_gc_tag() {
                    continue;
                }
                for (span, time) in [(&mut excerpt.uptime, l.uptime), (&mut excerpt.wall, l.wall)] {
                    if let Some(t) = time {
                        span.get_or_insert(Span { first: t, last: t }).last = t;
                    }
                }
                if let Some(id) = l.gc_id {
                    if excerpt.first_ids.len() < ENOUGH_IDS && !excerpt.first_ids.contains(&id) {
                        excerpt.first_ids.push(id);
                    }
                    excerpt.newest_id = excerpt.newest_id.max(Some(id));
                }
            }
            if only_start && excerpt.has_clock() && excerpt.first_ids.len() == ENOUGH_IDS {
                break;
            }
        }
        excerpt
    }
}

/// One line as read, up to a limit. The buffer is reused.
#[derive(Default)]
pub(crate) struct RawLine {
    /// The line, or its first part if it is too long.
    pub bytes: Vec<u8>,
    pub is_too_long: bool,
    /// Whether a line that is too long has a GC record anywhere.
    pub has_gc_record: bool,
}

impl RawLine {
    /// Reads the next line, and drops what exceeds the limit. Returns `false` at the end. After
    /// an error, `bytes` holds what was read before it.
    pub fn read(&mut self, r: &mut dyn BufRead) -> io::Result<bool> {
        self.bytes.clear();
        self.is_too_long = false;
        self.has_gc_record = false;
        let is_part =
            |bytes: &[u8]| bytes.len() as u64 >= MAX_LINE_BYTES && !bytes.ends_with(b"\n");
        r.take(MAX_LINE_BYTES).read_until(b'\n', &mut self.bytes)?;
        if !is_part(&self.bytes) {
            return Ok(!self.bytes.is_empty());
        }

        self.is_too_long = true;
        const RECORD: &[u8] = b"] GC(";
        let has_record = |bytes: &[u8]| bytes.windows(RECORD.len()).any(|w| w == RECORD);
        self.has_gc_record = has_record(&self.bytes);
        // Each part begins with the end of the one before, which may hold half of a record.
        let mut part = self.bytes.clone();
        while is_part(&part) {
            part.drain(..part.len() - (RECORD.len() - 1));
            r.take(MAX_LINE_BYTES).read_until(b'\n', &mut part)?;
            self.has_gc_record |= has_record(&part);
        }
        Ok(true)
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
