//! Splits one unified logging (JEP 158) line into decorators, GC id and message.

use std::borrow::Cow;

/// Values this large are epoch wall time, not uptime (10^11 ms).
pub(crate) const EPOCH_MIN_SECS: f64 = 1e8;

/// `time`, `utctime`, `uptime`, `timemillis`, `uptimemillis`, `timenanos`, `uptimenanos`,
/// `hostname`, `pid`, `tid`, `level` and `tags`. The JVM prints each at most once.
const MAX_DECORATORS: usize = 12;

/// One log line. Text fields borrow from the input.
#[derive(Debug)]
pub struct Line<'a> {
    /// Seconds since JVM start.
    pub uptime: Option<f64>,
    /// Unix time in seconds.
    pub wall: Option<f64>,
    pub level: Option<&'a str>,
    pub tags: Option<&'a str>,
    pub gc_id: Option<u64>,
    /// `y`, `Y` or `O` for a minor collection and the young and old part of a major one. ZGC with
    /// two generations logs it behind the GC id.
    pub generation: Option<char>,
    /// Text after the decorators, `GC(n)` and the generation, trimmed.
    pub msg: &'a str,
}

impl Line<'_> {
    pub(crate) fn has_tag(&self, tag: &str) -> bool {
        self.tags
            .is_some_and(|tags| tags.split(',').any(|t| t == tag))
    }

    /// Application output can have brackets too, such as `[3ms][http]`.
    pub(crate) fn has_gc_tag(&self) -> bool {
        self.has_tag("gc") || self.has_tag("safepoint")
    }

    pub(crate) fn has_clock(&self) -> bool {
        self.uptime.is_some() || self.wall.is_some()
    }
}

/// Never fails: whatever is not recognised stays in `msg`.
pub fn parse_line(raw: &str) -> Line<'_> {
    split_decorators(raw).0
}

/// Splits a line into the JVM's records, each with its parsed form. Container runtimes put text
/// before each record, and application output without a line end puts a record behind other text.
///
/// Text before the first record is left out. A line without records is returned whole.
pub(crate) fn records(raw: &str) -> impl Iterator<Item = (&str, Line<'_>)> {
    // Otherwise the end would be trimmed again for every record.
    let raw = raw.trim_end();
    let (l, decorators) = split_decorators(raw);
    let is_record = l.level.is_some() || l.has_gc_tag() || l.has_clock() || l.gc_id.is_some();
    // An application can quote a GC line, so a level or GC tag is required after other text.
    let start = if is_record {
        None
    } else {
        find_record(raw, decorators, |l| l.level.is_some() || l.has_gc_tag())
    };
    // Every line of a log comes through here, so what is parsed already is not parsed again.
    let mut rest = Some(match start {
        Some(at) => (&raw[at..], split_decorators(&raw[at..])),
        None => (raw, (l, decorators)),
    });
    std::iter::from_fn(move || {
        let (text, (l, decorators)) = rest.take()?;
        let Some(next) = find_record(text, decorators, |l| l.has_gc_tag()) else {
            return Some((text, l));
        };
        let (record, after) = text.split_at(next);
        rest = Some((after, split_decorators(after)));
        Some((record, parse_line(record)))
    })
}

/// Finds the first decorators in `text` from byte `from` on that `accept` approves of, which must
/// look only at level and tags. Takes linear time, because logs can hold any text.
fn find_record(text: &str, from: usize, accept: impl Fn(&Line) -> bool) -> Option<usize> {
    let mut at = from;
    loop {
        at += text[at..].find('[')?;
        let (l, len, count) = decorators(&text[at..]);
        if accept(&l) {
            return Some(at);
        }
        // What a whole group of decorators lacks, its later part lacks too.
        let is_whole = (1..MAX_DECORATORS).contains(&count);
        at += if is_whole { len } else { 1 };
    }
}

/// Removes terminal escape sequences such as `ESC[32m`.
pub(crate) fn strip_escapes(text: &str) -> Cow<'_, str> {
    if !text.contains('\u{1b}') {
        return Cow::Borrowed(text);
    }
    let mut parts = text.split('\u{1b}');
    let mut plain = parts.next().unwrap_or_default().to_string();
    for part in parts {
        // Parameters, then one letter that ends the sequence.
        let after = part.strip_prefix('[').and_then(|sequence| {
            let end = sequence.find(|c: char| !matches!(c, ' '..='?'))?;
            sequence[end..].strip_prefix(|c: char| c.is_ascii_alphabetic())
        });
        plain.push_str(after.unwrap_or(part));
    }
    Cow::Owned(plain)
}

/// Parses a line and also returns the length of its decorators.
fn split_decorators(raw: &str) -> (Line<'_>, usize) {
    let (mut line, len, _) = decorators(raw);
    line.msg = raw[len..].trim();
    if let Some(rest) = line.msg.strip_prefix("GC(")
        && let Some(end) = rest.find(|c: char| !c.is_ascii_digit())
        && let Some(msg) = rest[end..].strip_prefix(')')
        && let Some(id) = parse_digits(&rest[..end])
    {
        line.gc_id = Some(id);
        (line.generation, line.msg) = split_generation(msg.trim_start());
    }
    (line, len)
}

/// Takes the `y: ` off `y: Pause Mark Start`. The line may be cut behind any of it.
pub(crate) fn split_generation(msg: &str) -> (Option<char>, &str) {
    let generation = msg.chars().next().filter(|c| matches!(c, 'y' | 'Y' | 'O'));
    match (generation, msg.get(1..)) {
        (Some(_), Some("" | ":")) => (generation, ""),
        (Some(_), Some(rest)) if rest.starts_with(": ") => (generation, rest[2..].trim_start()),
        _ => (None, msg),
    }
}

/// Reads the decorators that `raw` starts with. Returns their length and number too.
fn decorators(raw: &str) -> (Line<'_>, usize, usize) {
    let mut line = Line {
        uptime: None,
        wall: None,
        level: None,
        tags: None,
        gc_id: None,
        generation: None,
        msg: "",
    };
    let mut uptime_rank = 0;
    let mut rest = raw;
    let mut count = 0;

    // Decorators are adjacent; the first space ends them, so a message may start with `[`.
    while count < MAX_DECORATORS
        && let Some((value, after)) = split_decorator(rest)
    {
        count += 1;
        rest = after;
        if let Some((secs, rank)) = parse_clock(value) {
            if secs >= EPOCH_MIN_SECS {
                line.wall = line.wall.or(Some(secs));
            } else if rank >= uptime_rank {
                // `uptime` beats millis beats nanos; within a unit the JVM prints uptime last.
                line.uptime = Some(secs);
                uptime_rank = rank;
            }
        } else if let Some(wall) = parse_iso8601(value) {
            line.wall = line.wall.or(Some(wall));
        } else if matches!(
            value,
            "trace" | "debug" | "info" | "warning" | "error" | "off"
        ) {
            line.level = Some(value);
            // Tags follow the level, so anything taken for tags so far was a hostname.
            line.tags = None;
        } else if is_tag_set(value) {
            // Tags come last, so a later tag set replaces a hostname.
            line.tags = Some(value);
        }
    }

    (line, raw.len() - rest.len(), count)
}

fn is_decorator_byte(b: u8) -> bool {
    // As one pattern. With `is_ascii_alphanumeric`, a whole report took 10% longer.
    matches!(b, b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'.' | b'_' | b',' | b':' | b'+' | b'-' | b' ')
}

/// Whether the text stops inside its decorators, as `[9.000s][info][gc` does.
pub(crate) fn ends_in_decorators(text: &str) -> bool {
    let (_, len, _) = decorators(text);
    let value = text[len..].strip_prefix('[').map(str::trim_end);
    value.is_some_and(|value| value.bytes().all(|b| b != b' ' && is_decorator_byte(b)))
}

/// Takes `[value]` off `text`. Reads no further than the first byte that no decorator has.
fn split_decorator(text: &str) -> Option<(&str, &str)> {
    let inner = text.strip_prefix('[')?;
    let end = inner.bytes().position(|b| !is_decorator_byte(b))?;
    let after = inner[end..].strip_prefix(']')?;
    let value = inner[..end].trim();
    (!value.is_empty() && !value.contains(' ')).then_some((value, after))
}

/// Excludes pids, tids and most hostnames.
fn is_tag_set(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b',')
        && value.bytes().any(|b| b.is_ascii_lowercase())
}

pub(crate) fn parse_digits(s: &str) -> Option<u64> {
    if s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse().ok()
    } else {
        None
    }
}

/// `1.5s`, `1500ms` or `1500000000ns` as seconds, with the unit's precedence.
fn parse_clock(value: &str) -> Option<(f64, u8)> {
    let (number, per_second, rank) = if let Some(n) = value.strip_suffix("ms") {
        (n, 1e3, 1)
    } else if let Some(n) = value.strip_suffix("ns") {
        (n, 1e9, 0)
    } else {
        (value.strip_suffix('s')?, 1.0, 2)
    };
    Some((parse_decimal(number)? / per_second, rank))
}

/// Unsigned digits with an optional fraction; some locales print a decimal comma.
pub(crate) fn parse_decimal(number: &str) -> Option<f64> {
    Some(match number.split_once(['.', ',']) {
        Some((int, frac)) => {
            let scale = 10f64.powi(frac.len() as i32);
            parse_digits(int)? as f64 + parse_digits(frac)? as f64 / scale
        }
        None => parse_digits(number)? as f64,
    })
}

/// `YYYY-MM-DDTHH:MM:SS.mmm` followed by `Z`, `+HHMM` or `+HH:MM`, as Unix seconds.
fn parse_iso8601(value: &str) -> Option<f64> {
    let field = |from: usize, to: usize| value.get(from..to).and_then(parse_digits);
    let sep = |at: usize, byte: u8| value.as_bytes().get(at) == Some(&byte);
    if !(sep(4, b'-') && sep(7, b'-') && sep(10, b'T') && sep(13, b':') && sep(16, b':')) {
        return None;
    }
    let (year, month, day) = (field(0, 4)?, field(5, 7)?, field(8, 10)?);
    let (hour, minute, second) = (field(11, 13)?, field(14, 16)?, field(17, 19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }

    let zone_at = 19 + value.get(19..)?.find(['Z', '+', '-'])?;
    let (time_end, zone) = value.split_at(zone_at);
    let fraction = match &time_end[19..] {
        "" => 0.0,
        f => {
            let digits = f.strip_prefix(['.', ','])?;
            parse_digits(digits)? as f64 / 10f64.powi(digits.len() as i32)
        }
    };
    let offset = if zone == "Z" {
        0
    } else {
        let digits = &zone[1..];
        let (h, m) = match digits.len() {
            4 => (digits.get(..2)?, digits.get(2..)?),
            5 => (digits.get(..2)?, digits.get(2..)?.strip_prefix(':')?),
            _ => return None,
        };
        let secs = (parse_digits(h)? * 3600 + parse_digits(m)? * 60) as i64;
        if zone.starts_with('-') { -secs } else { secs }
    };

    let secs = days_from_epoch(year as i64, month as i64, day as i64) * 86_400
        + (hour * 3600 + minute * 60 + second) as i64
        - offset;
    Some(secs as f64 + fraction)
}

/// Days since 1970-01-01 in the proleptic Gregorian calendar.
fn days_from_epoch(year: i64, month: i64, day: i64) -> i64 {
    // Counting years from March puts the leap day last.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Unix seconds as `YYYY-MM-DD HH:MM:SS.mmm` in UTC.
pub(crate) fn format_utc(secs: f64) -> String {
    let millis = (secs * 1000.0).round() as i64;
    let (days, millis) = (millis.div_euclid(86_400_000), millis.rem_euclid(86_400_000));
    let (year, month, day) = date_from_days(days);
    let (secs, millis) = (millis / 1000, millis % 1000);
    let (hour, minute, second) = (secs / 3600, secs / 60 % 60, secs % 60);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{millis:03}")
}

/// The inverse of `days_from_epoch`.
fn date_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    // Months from March on.
    let month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = era * 400 + year_of_era + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: Option<f64>, expected: f64) {
        let actual = actual.expect("value missing");
        assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
    }

    #[test]
    fn all_common_decorators_with_padded_tags() {
        let l = parse_line(
            "[2026-12-25T20:56:58.635+0200][0.036s][info][gc          ] GC(0) Pause Young (Normal) (G1 Evacuation Pause) 23M->3M(128M) 0.975ms",
        );
        close(l.uptime, 0.036);
        close(l.wall, 1798225018.635);
        assert_eq!(l.level, Some("info"));
        assert_eq!(l.tags, Some("gc"));
        assert_eq!(l.gc_id, Some(0));
        assert_eq!(
            l.msg,
            "Pause Young (Normal) (G1 Evacuation Pause) 23M->3M(128M) 0.975ms"
        );
    }

    #[test]
    fn generations_of_zgc() {
        for (raw, generation, msg) in [
            ("GC(1) y: Pause Mark End", Some('y'), "Pause Mark End"),
            ("GC(1) Y:      Used:   1M", Some('Y'), "Used:   1M"),
            ("GC(1) O:", Some('O'), ""),
            ("GC(1) O", Some('O'), ""),
            ("GC(1) Old: 1M", None, "Old: 1M"),
            ("GC(1) x: 1M", None, "x: 1M"),
            ("y: 1M", None, "y: 1M"),
        ] {
            let l = parse_line(raw);
            assert_eq!((l.generation, l.msg), (generation, msg), "{raw}");
        }
    }

    #[test]
    fn records_of_a_line() {
        for (raw, expected) in [
            ("hello", vec!["hello"]),
            ("[0.1s] GC(0) X", vec!["[0.1s] GC(0) X"]),
            ("F [0.1s][info][gc] X", vec!["[0.1s][info][gc] X"]),
            ("a [b] [0.1s][info] X", vec!["[0.1s][info] X"]),
            ("a [0.1s] GC(0) X", vec!["a [0.1s] GC(0) X"]),
            (
                "[0.1s][gc] X[0.2s][gc] Y",
                vec!["[0.1s][gc] X", "[0.2s][gc] Y"],
            ),
            ("[0.1s][gc] X [info] Y", vec!["[0.1s][gc] X [info] Y"]),
            ("[a [b][c]x[[gc] X", vec!["[gc] X"]),
            // Too many brackets for one record.
            (
                "[a][a][a][a][a][a][a][a][a][a][a][a][a][gc] X",
                vec!["[a][gc] X"],
            ),
        ] {
            let found: Vec<_> = records(raw).map(|(record, _)| record).collect();
            assert_eq!(found, expected, "{raw}");
        }
    }

    #[test]
    fn utc_dates() {
        for (secs, date) in [
            (0.0, "1970-01-01 00:00:00.000"),
            (1798225018.635, "2026-12-25 18:56:58.635"),
            // Rounding carries into the next year.
            (1798761599.9996, "2027-01-01 00:00:00.000"),
            (951782400.0, "2000-02-29 00:00:00.000"),
            (4107542399.0, "2100-02-28 23:59:59.000"),
            (4107542400.0, "2100-03-01 00:00:00.000"),
            (-0.5, "1969-12-31 23:59:59.500"),
        ] {
            assert_eq!(format_utc(secs), date);
        }
        // Whatever number a log holds.
        format_utc(u64::MAX as f64);
    }

    #[test]
    fn escape_sequences() {
        for (raw, plain) in [
            ("no escape", "no escape"),
            ("\u{1b}[1;32m[0.1s]\u{1b}[0m X\u{1b}[K", "[0.1s] X"),
            ("\u{1b}[", "["),
            ("\u{1b}é", "é"),
        ] {
            assert_eq!(strip_escapes(raw), plain);
        }
    }

    #[test]
    fn uptime_without_wall_time() {
        let l = parse_line("[0.035s][info][gc] GC(0) Pause Remark 5M->5M(9M) 0.1ms");
        close(l.uptime, 0.035);
        assert_eq!(l.wall, None);
        assert_eq!(l.gc_id, Some(0));
    }

    #[test]
    fn uptime_in_millis_and_nanos() {
        for raw in ["[5030ms][gc] GC(7) X", "[5030000000ns] GC(7) X"] {
            let l = parse_line(raw);
            close(l.uptime, 5.030);
            assert_eq!(l.wall, None);
            assert_eq!(l.gc_id, Some(7));
            assert_eq!(l.msg, "X");
        }
    }

    #[test]
    fn uptime_only() {
        let l = parse_line("[0.035s] GC(0) X");
        assert_eq!((l.level, l.tags, l.gc_id), (None, None, Some(0)));
    }

    #[test]
    fn no_decorators() {
        let l = parse_line("GC(3) Pause Full (System.gc()) 84M->59M(128M) 1.912ms");
        assert_eq!((l.uptime, l.wall), (None, None));
        assert_eq!((l.level, l.tags, l.gc_id), (None, None, Some(3)));
        assert_eq!(l.msg, "Pause Full (System.gc()) 84M->59M(128M) 1.912ms");
    }

    #[test]
    fn indented_message_with_tag_set() {
        let l = parse_line("[0.036s][info][gc,phases   ] GC(0)   Other: 0.2ms");
        assert_eq!(l.tags, Some("gc,phases"));
        assert_eq!(l.msg, "Other: 0.2ms");
    }

    #[test]
    fn truncated_and_foreign_lines() {
        for raw in [
            "",
            "[",
            "[0.03",
            "hello [world]",
            "[]",
            "]",
            "GC(",
            "GC(x) y",
        ] {
            let l = parse_line(raw);
            assert_eq!((l.uptime, l.wall, l.gc_id), (None, None, None), "{raw:?}");
            assert_eq!(l.msg, raw);
        }
    }

    #[test]
    fn malformed_times_are_ignored() {
        for raw in [
            "[2026-13-25T20:56:58.635+0200] X",
            "[2026-12-25T20:5é:58.635+0200] X",
            "[2026-12-25T20:56:58.635] X",
            "[2026-12-25T20:56:58.+0200] X",
            "[99999999999999999999999s] X",
            "[1.2.3s] X",
        ] {
            let l = parse_line(raw);
            assert_eq!((l.uptime, l.wall), (None, None), "{raw:?}");
        }
    }

    #[test]
    fn utc_and_offset_spellings_of_wall_time() {
        for raw in [
            "[2026-12-25T18:56:58.635+0000] X",
            "[2026-12-25T18:56:58.635Z] X",
            "[2026-12-25T13:26:58,635-05:30] X",
        ] {
            close(parse_line(raw).wall, 1798225018.635);
        }
    }

    #[test]
    fn comma_decimal_uptime() {
        close(parse_line("[0,036s] X").uptime, 0.036);
    }

    #[test]
    fn epoch_millis_and_nanos_are_wall_time() {
        for raw in ["[1798225018635ms] X", "[1798225018635000000ns] X"] {
            let l = parse_line(raw);
            close(l.wall, 1798225018.635);
            assert_eq!(l.uptime, None);
        }
    }

    #[test]
    fn wall_and_uptime_threshold() {
        assert_eq!(parse_line("[99999999999ms] X").wall, None);
        close(parse_line("[100000000000ms] X").wall, 1e8);
    }

    #[test]
    fn best_uptime_wins() {
        // JVM order: uptime, timemillis, uptimemillis, timenanos, uptimenanos.
        close(parse_line("[1.500s][1501ms][9000000000ns] X").uptime, 1.5);
        close(parse_line("[9000000000ns][2000000000ns] X").uptime, 2.0);
    }

    #[test]
    fn pid_tid_and_hostname_are_ignored() {
        let l = parse_line("[0.1s][build-7.local][4242][4243][info ][gc] GC(1) X");
        assert_eq!(
            (l.level, l.tags, l.gc_id),
            (Some("info"), Some("gc"), Some(1))
        );
        assert_eq!(l.msg, "X");
    }

    #[test]
    fn plain_hostname_is_not_tags() {
        let tagged = parse_line("[0.1s][buildbox][4242][gc,heap] X");
        assert_eq!(tagged.tags, Some("gc,heap"));
        let untagged = parse_line("[0.1s][buildbox][info] X");
        assert_eq!(untagged.tags, None);
        assert_eq!(parse_line("[0.1s][4242] X").tags, None);
        assert_eq!(parse_line("[0.1s][Build-7] X").tags, None);
    }

    #[test]
    fn bracketed_message_is_kept() {
        assert_eq!(
            parse_line("[Times: user=0.01 sys=0.00]").msg,
            "[Times: user=0.01 sys=0.00]"
        );
        let l = parse_line("[0.1s][gc] [eden] 1M");
        assert_eq!((l.tags, l.msg), (Some("gc"), "[eden] 1M"));
    }

    #[test]
    fn non_ascii_message() {
        let l = parse_line("[0.1s][info][gc] GC(2) Größe→\u{fffd} 日本 ");
        assert_eq!((l.gc_id, l.msg), (Some(2), "Größe→\u{fffd} 日本"));
        let l = parse_line("[é][gc] ü");
        assert_eq!((l.tags, l.msg), (None, "[é][gc] ü"));
    }

    #[test]
    fn surrounding_whitespace_and_line_ending() {
        assert_eq!(parse_line("[0.1s][gc] GC(2)  X  \r\n").msg, "X");
    }
}
