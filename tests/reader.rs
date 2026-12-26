//! What the reader accepts besides one clean log: rotated files, restarts, prefixes, encodings.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gcsift::findings::find;
use gcsift::model::{Clock, Error, Log};
use gcsift::parse::{parse, parse_files};
use gcsift::stats::summarize;
use tempfile::TempDir;

const YOUNG: &str = "Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms";

fn log(text: &str) -> Log {
    parse(text.as_bytes()).expect("log should parse")
}

fn close(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
}

/// Writes `(name, content)` files and returns their paths in the same order.
fn write(dir: &TempDir, files: &[(&str, &[u8])]) -> Vec<PathBuf> {
    files
        .iter()
        .map(|(name, content)| {
            let path = dir.path().join(name);
            std::fs::write(&path, content).unwrap();
            path
        })
        .collect()
}

fn parse_texts(files: &[(&str, &str)]) -> Log {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<_> = files.iter().map(|(n, t)| (*n, t.as_bytes())).collect();
    parse_files(&write(&dir, &files)).unwrap()
}

/// Lines `[<time>s][gc] GC(<id>) <young pause>`.
fn uptime_lines(events: &[(f64, u64)]) -> String {
    events
        .iter()
        .map(|(time, id)| format!("[{time:.3}s][gc] GC({id}) {YOUNG}\n"))
        .collect()
}

/// The same with a wall clock only: `HH:MM:SS` on one day.
fn wall_lines(events: &[(&str, &str)]) -> String {
    events
        .iter()
        .map(|(time, msg)| format!("[2023-12-06T{time}.000+0000][gc] {msg}\n"))
        .collect()
}

fn ids(log: &Log) -> Vec<(u32, u64)> {
    log.events
        .iter()
        .map(|e| (e.run, e.gc_id.unwrap()))
        .collect()
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

// Rotated files

#[test]
fn rotated_files_are_read_in_time_order() {
    let oldest = format!(
        "[0.005s][gc] Using G1\n{}",
        uptime_lines(&[(1.0, 0), (9.0, 1)])
    );
    let middle = uptime_lines(&[(10.0, 2), (19.0, 3)]);
    // The first line is stamped just before the last one of the file it follows.
    let newest = uptime_lines(&[(18.999, 4), (28.005, 5)]);
    // What a shell makes of `gc.log*`, with the ring wrapped around.
    let shell = [
        ("gc.log", newest.as_str()),
        ("gc.log.0", middle.as_str()),
        ("gc.log.1", oldest.as_str()),
    ];
    let log = parse_texts(&shell);
    assert_eq!(log.runs, 1);
    assert_eq!(ids(&log), [(1, 0), (1, 1), (1, 2), (1, 3), (1, 4), (1, 5)]);
    close(log.wall_s.unwrap(), 28.0);
    assert_eq!(
        log.warnings,
        ["The files were read in time order: gc.log.1, gc.log.0, gc.log."]
    );

    let ordered = parse_texts(&[shell[2], shell[1], shell[0]]);
    assert_eq!(ordered.warnings, [""; 0]);
    assert_eq!(ordered.events, log.events);
}

#[test]
fn application_clocks_do_not_order_files() {
    let old = format!("[900s][http] GET /\n{}", uptime_lines(&[(1.0, 0)]));
    let new = format!("[1ms] GET /\n{}[2ms] GET /\n", uptime_lines(&[(2.0, 1)]));
    let log = parse_texts(&[("a", &new), ("b", &old)]);
    assert_eq!(ids(&log), [(1, 0), (1, 1)]);
}

#[test]
fn wall_time_orders_files_of_different_runs() {
    let line = |wall: &str, uptime: f64, id| {
        format!("[2023-12-06T{wall}.000+0000][{uptime:.3}s][gc] GC({id}) {YOUNG}\n")
    };
    let first = line("07:00:00", 1.0, 0) + &line("07:00:50", 51.0, 1);
    let second = line("08:00:00", 1.0, 0) + &line("08:00:40", 41.0, 1);
    let log = parse_texts(&[("gc.log", &second), ("gc.log.0", &first)]);
    assert_eq!(log.runs, 2);
    close(log.wall_s.unwrap(), 90.001);
    assert!(log.events[0].time < log.events[1].time);
    close(log.events[1].time.unwrap(), 51.0);
    assert_eq!(log.warnings.len(), 1);
}

#[test]
fn overlapping_files_keep_the_given_order() {
    let long = format!("[0.006s][gc] Using G1\n{}", uptime_lines(&[(90.0, 0)]));
    let short = format!("[0.005s][gc] Using G1\n{}", uptime_lines(&[(9.0, 0)]));
    let log = parse_texts(&[("a.log", &long), ("b.log", &short)]);
    close(log.events[0].time.unwrap(), 90.0);
    assert_eq!((log.runs, log.warnings.len()), (2, 0));
}

/// Pauses `ids`, evenly spread from `from` to `to` seconds of uptime.
fn pauses(from: f64, to: f64, ids: std::ops::RangeInclusive<u64>) -> String {
    let step = (to - from) / (ids.end() - ids.start()) as f64;
    let first = *ids.start();
    let events: Vec<_> = ids
        .map(|id| (from + (id - first) as f64 * step, id))
        .collect();
    uptime_lines(&events)
}

const BANNER: &str = "[0.010s][gc] Using G1\n";

#[test]
fn restarted_jvm_in_a_ring_of_files_with_uptime_only() {
    let new = BANNER.to_string() + &pauses(4.0, 400.0, 0..=100);
    let old_end = pauses(510.0, 1000.0, 51..=100);
    let old_start = BANNER.to_string() + &pauses(1.0, 500.0, 0..=50);
    let shell = [
        ("h.log", new.as_str()),
        ("h.log.0", old_end.as_str()),
        ("h.log.1", old_start.as_str()),
    ];
    let log = parse_texts(&shell);
    assert_eq!(log.runs, 2);
    close(log.wall_s.unwrap(), 1399.98);
    assert_eq!(ids(&log)[100..102], [(1, 100), (2, 0)]);
    assert_eq!(
        log.warnings,
        [
            "The files come from several JVM runs and were read in this order: \
          h.log.1, h.log.0, h.log."
        ]
    );
    let ordered = parse_texts(&[shell[2], shell[1], shell[0]]);
    assert_eq!((ordered.wall_s, ordered.warnings.len()), (log.wall_s, 0));

    // The file being written is the newest, so these ids do not make it the older JVM's start.
    let new = BANNER.to_string() + &pauses(4.0, 400.0, 0..=40);
    let log = parse_texts(&[("h.log", &new), ("h.log.0", &old_end)]);
    assert_eq!((log.runs, ids(&log)[0]), (2, (1, 51)));
    close(log.wall_s.unwrap(), 490.0005 + 399.99);
}

#[test]
fn equal_jvms_in_a_ring_are_told_apart_by_file_number() {
    // The same work after a restart fills files at the same uptimes and GC ids.
    let start = BANNER.to_string() + &pauses(1.0, 100.0, 0..=50);
    let middle = pauses(101.0, 200.0, 51..=100);
    let end = pauses(201.0, 300.0, 101..=150);
    let log = parse_texts(&[
        ("gc.log", &end),
        ("gc.log.0", &start),
        ("gc.log.1", &middle),
        ("gc.log.2", &end),
        ("gc.log.3", &start),
        ("gc.log.4", &middle),
    ]);
    assert_eq!(log.runs, 2);
    assert_eq!(
        log.warnings,
        [
            "The files come from several JVM runs and were read in this order: \
          gc.log.0, gc.log.1, gc.log.2, gc.log.3, gc.log.4, gc.log."
        ]
    );
}

#[test]
fn idle_jvm_in_a_ring_of_files_is_one_run() {
    // One safepoint a second and few GCs, so ids are far from the ends of a file or missing.
    for every in [300, 900, 3600, 7200] {
        let mut lines = vec![BANNER.to_string()];
        for t in 1..20_000 {
            lines.push(format!(
                "[{t}.000s][safepoint] Safepoint \"Cleanup\", Reaching safepoint: 1000 ns, \
                 At safepoint: 1000 ns, Total: 2000 ns\n"
            ));
            if t % every == 0 {
                let id = 2 * (t / every);
                lines.push(format!("[{t}.500s][gc] GC({id}) {YOUNG}\n"));
                // A cycle ends under its older id, and may do so long after the last pause.
                lines.push(format!("[{t}.600s][gc] GC({}) {YOUNG}\n", id + 1));
                lines.push(format!(
                    "[{t}.700s][gc] GC({id}) Concurrent Mark Cycle 5.0ms\n"
                ));
            }
        }
        let files: Vec<String> = lines.chunks(5100).map(|part| part.concat()).collect();
        let truth = log(&files.concat());
        assert_eq!(truth.runs, 1);
        let ring = ["gc.log.1", "gc.log.2", "gc.log.0", "gc.log"];
        let mut named: Vec<_> = ring
            .into_iter()
            .zip(files.iter().map(|f| f.as_str()))
            .collect();
        named.sort();
        let shell = parse_texts(&[named[0], named[1], named[2], named[3]]);
        assert_eq!((shell.runs, shell.wall_s), (1, truth.wall_s), "{every}");
        assert_eq!(shell.events, truth.events, "{every}");
        assert_eq!(
            shell.warnings,
            ["The files were read in time order: gc.log.1, gc.log.2, gc.log.0, gc.log."],
            "{every}"
        );
        // Without the current file.
        let numbered = parse_texts(&named[1..]);
        assert_eq!((numbered.runs, numbered.warnings.len()), (1, 1), "{every}");
    }
}

#[test]
fn files_of_two_jvms_are_not_sorted_into_one_run() {
    let old = pauses(510.0, 1000.0, 51..=100);
    for newest in [40, 100] {
        let new = BANNER.to_string() + &pauses(4.0, 400.0, 0..=newest);
        let log = parse_texts(&[("a.old", &old), ("n.log", &new)]);
        assert_eq!((log.runs, ids(&log)[0]), (2, (1, 51)), "{newest}");
        close(log.wall_s.unwrap(), 490.0005 + 399.99);
        assert_eq!(
            log.warnings,
            ["Run 1 begins at GC(51) without its startup lines. \
              Earlier collections are missing, or the files are out of order."]
        );
    }
}

#[test]
fn falling_ids_at_a_file_start_are_a_restart_even_if_uptime_rises() {
    let first = BANNER.to_string() + &pauses(1.0, 100.0, 0..=50);
    // Lines before the first pause belong to the new JVM too.
    let early = "[190.0s][safepoint] Safepoint \"X\", Reaching safepoint: 1 ns, Total: 2 ns\n\
                 [195.0s][gc] GC(4) Concurrent Mark Cycle 5.0ms\n";
    let second = early.to_string() + &pauses(200.0, 290.0, 5..=14);
    let log = parse_texts(&[("a", &first), ("b", &second)]);
    assert_eq!(log.runs, 2);
    assert_eq!(ids(&log)[50..53], [(1, 50), (2, 4), (2, 5)]);
    close(log.wall_s.unwrap(), 99.99 + 100.0);
    assert_eq!(log.warnings.len(), 1);
    // The same ids in the middle of a file are left to uptime.
    assert_eq!(parse((first + &second).as_bytes()).unwrap().runs, 1);
}

#[test]
fn a_just_rotated_empty_file_does_not_prevent_ordering() {
    let old = uptime_lines(&[(1.0, 0)]);
    let new = uptime_lines(&[(2.0, 1)]);
    let log = parse_texts(&[("gc.log", ""), ("gc.log.0", &new), ("gc.log.1", &old)]);
    assert_eq!(ids(&log), [(1, 0), (1, 1)]);

    let dir = tempfile::tempdir().unwrap();
    let empty = write(&dir, &[("a", b""), ("b", b"")]);
    assert!(matches!(parse_files(&empty), Err(Error::Empty)));
}

#[test]
fn missing_rotated_file_is_reported() {
    let first = uptime_lines(&[(1.0, 0), (2.0, 1)]);
    // A cycle may end under an older id at the start of a file.
    let end = "[9.0s][gc] GC(1) Concurrent Mark Cycle 5.0ms\n";
    let gap = parse_texts(&[
        ("gc.log.0", &first),
        ("gc.log", &(end.to_string() + &uptime_lines(&[(9.1, 4)]))),
    ]);
    assert_eq!(gap.runs, 1);
    assert_eq!(
        gap.warnings,
        ["GC ids jump from 1 to 4 at the start of gc.log. \
          A file is missing or from another JVM, so run time may be overstated."]
    );
    let whole = parse_texts(&[
        ("gc.log.0", &first),
        ("gc.log", &(end.to_string() + &uptime_lines(&[(9.1, 2)]))),
    ]);
    assert_eq!(whole.warnings, [""; 0]);
}

#[test]
fn a_file_that_is_surely_missing_fails_the_check() {
    // Files of three collections each. The JVM started `start` seconds after 11:00.
    let file = |clocks: &str, start: u64, ids: std::ops::Range<u64>| {
        let lines = ids.map(|id| {
            let (wall, uptime) = (start + id, id);
            let wall = format!("[2026-12-26T11:00:{wall:02}.000+0000]");
            let uptime = format!("[{uptime}.000s]");
            let decorators = match clocks {
                "both" => wall + &uptime,
                "time" => wall,
                "uptime" => uptime,
                _ => String::new(),
            };
            format!("{decorators}[info][gc] GC({id}) {YOUNG}\n")
        });
        lines.collect::<String>()
    };
    let missing = |files: &[(&str, String)]| {
        let files: Vec<(&str, &str)> = files.iter().map(|(n, t)| (*n, t.as_str())).collect();
        let got = parse_texts(&files);
        assert!(!got.mixed);
        let has_warning = got.warnings.iter().any(|w| w.contains("GC ids jump"));
        assert!(has_warning, "{:?}", got.warnings);
        summarize(&got).incomplete
    };
    let why = Some("a file of the log is missing".to_string());
    // Both clocks show that the JVM is the same.
    let [first, last] = [0..3, 6..9].map(|ids| file("both", 0, ids));
    assert_eq!(missing(&[("a", first.clone()), ("b", last)]), why);
    // Another one that started later, whose first files were overwritten.
    let other = file("both", 20, 6..9);
    assert_eq!(missing(&[("a", first), ("b", other)]), None);
    // The numbers of a rotated set.
    for clocks in ["uptime", "time", "none"] {
        let [first, second, last] = [0..3, 6..9, 9..12].map(|ids| file(clocks, 0, ids));
        let files = ["gc.log.0", "gc.log.2", "gc.log"];
        let set = [first, second, last];
        let named = |names: [&'static str; 3]| {
            let files: Vec<_> = names.into_iter().zip(set.clone()).collect();
            missing(&files)
        };
        assert_eq!(named(files), why, "{clocks}");
        // Without a hole in them, the ids may be those of another JVM.
        assert_eq!(named(["gc.log.0", "gc.log.1", "gc.log"]), None, "{clocks}");
        assert_eq!(named(["a.log", "b.log", "c.log"]), None, "{clocks}");
    }
    // It is not missing if it is in another place.
    let [first, second, last] = [0..3, 3..6, 6..9].map(|ids| file("none", 0, ids));
    for files in [[&first, &last, &second], [&second, &first, &last]] {
        let files = ["gc.log.0", "gc.log.2", "gc.log"].into_iter().zip(files);
        let files: Vec<_> = files.map(|(name, text)| (name, text.clone())).collect();
        assert_eq!(missing(&files), None);
    }
    // All that is left of the first file is the end of an old cycle. The collections up to GC(5)
    // may have ended before it.
    let [first, last] = [2..3, 6..9].map(|ids| file("both", 0, ids));
    assert_eq!(missing(&[("a", first), ("b", last)]), None);
}

#[test]
fn files_that_start_at_the_same_time_are_put_in_order() {
    let line = |second: u64, millis: u64, id: u64| {
        let wall = format!("2026-12-26T11:00:{second:02}+0000");
        format!("[{wall}][{second}.{millis:03}s][info][gc] GC({id}) {YOUNG}\n")
    };
    for (first, second) in [
        // The one that ends first comes first.
        (
            line(1, 0, 0) + &line(1, 0, 1),
            line(1, 0, 2) + &line(5, 0, 3),
        ),
        // The dates are the same, but not the uptimes.
        (
            line(1, 100, 0) + &line(1, 200, 1),
            line(1, 300, 2) + &line(1, 400, 3),
        ),
    ] {
        let got = parse_texts(&[("b", &second), ("a", &first)]);
        assert_eq!(got.runs, 1);
        assert_eq!(got.warnings, ["The files were read in time order: a, b."]);
    }
}

#[test]
fn repeated_path_is_read_once() {
    let dir = tempfile::tempdir().unwrap();
    let text = uptime_lines(&[(1.0, 0), (2.0, 1)]);
    let path = write(&dir, &[("gc.log", text.as_bytes())]).remove(0);
    // Another spelling of the same path.
    let again = dir.path().join(".").join("gc.log");
    let log = parse_files(&[path.clone(), again, path]).unwrap();
    assert_eq!((log.runs, log.events.len()), (1, 2));
    assert_eq!(
        log.warnings,
        ["gc.log was given more than once. It was read once."]
    );
}

// Encodings and archives

#[test]
fn truncated_gzip_keeps_what_was_read() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/g1.log");
    let plain = std::fs::read(fixture).unwrap();
    let packed = gzip(&plain);
    let dir = tempfile::tempdir().unwrap();
    let paths = write(&dir, &[("gc.log.gz", &packed[..packed.len() / 2])]);
    let log = parse_files(&paths).unwrap();
    let whole = parse(plain.as_slice()).unwrap();
    assert!(log.events.len() > 10 && log.events.len() < whole.events.len());
    assert_eq!(log.events, whole.events[..log.events.len()]);
    assert_eq!(log.unrecognized, 0);
    assert_eq!(
        log.warnings[0],
        "gc.log.gz is cut off. Everything before the cut was read."
    );
    // The cut may be inside a pause.
    assert_eq!(log.warnings.len(), 1 + log.unfinished.len());

    // Nothing readable at all is still an error.
    let paths = write(&dir, &[("gc.log.gz", &packed[..5])]);
    assert!(matches!(parse_files(&paths), Err(Error::Io(_))));
}

#[test]
fn utf8_byte_order_mark_is_dropped_from_each_file() {
    // Without a tag, only a line that starts with its decorators is read.
    let first = format!("\u{feff}[0.005s] Using G1\n[1.0s] GC(0) {YOUNG}\n");
    let second = format!("\u{feff}[2.005s] GC(1) {YOUNG}\n");
    let log = parse_texts(&[("a", &first), ("b", &second)]);
    assert_eq!(ids(&log), [(1, 0), (1, 1)]);
    close(log.wall_s.unwrap(), 2.0);
}

#[test]
fn utf16_and_zip_are_named_in_the_error() {
    let text = format!("[0.005s][gc] Using G1\n[1.0s][gc] GC(0) {YOUNG}\n");
    let little: Vec<u8> = "\u{feff}"
        .encode_utf16()
        .chain(text.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    let big: Vec<u8> = "\u{feff}"
        .encode_utf16()
        .chain(text.encode_utf16())
        .flat_map(u16::to_be_bytes)
        .collect();
    let dir = tempfile::tempdir().unwrap();
    for (content, hint) in [
        (little.clone(), "UTF-16"),
        (big, "UTF-16"),
        (gzip(&little), "UTF-16"),
        (b"PK\x03\x04\x14\x00\x00\x00gc.log".to_vec(), "unpack"),
    ] {
        let paths = write(&dir, &[("gc.bin", &content)]);
        let error = parse_files(&paths).unwrap_err();
        assert!(matches!(error, Error::Unreadable(_)), "{error:?}");
        let text = error.to_string();
        assert!(text.contains(hint) && text.contains("gc.bin"), "{text}");
    }
    assert!(matches!(
        parse(little.as_slice()),
        Err(Error::Unreadable(_))
    ));
}

// Text around the JVM's own

#[test]
fn prefixed_lines_are_read() {
    for (prefix, suffix) in [
        ("2025-01-01T10:00:00.123Z stdout F ", ""),
        ("app-1  | ", ""),
        ("[pod/app-1] ", ""),
        ("[web] ", ""),
        ("Jan  1 10:00:00 host java[4242]: ", ""),
        ("\u{1b}[32m", "\u{1b}[0m"),
        ("\u{1b}[36mapp-1  |\u{1b}[0m ", ""),
    ] {
        let text: String = [
            "[0.005s][info][gc] Using G1",
            &format!("[0.297s][info][gc] GC(0) {YOUNG}"),
            &format!("[1.005s][info][gc] GC(1) {YOUNG}"),
        ]
        .map(|line| format!("{prefix}{line}{suffix}\n"))
        .concat();
        let log = log(&text);
        assert_eq!(ids(&log), [(1, 0), (1, 1)], "{prefix:?}");
        close(log.wall_s.unwrap(), 1.0);
        assert_eq!((log.unrecognized, log.warnings.len()), (0, 0));
    }
}

#[test]
fn prefix_needs_a_level_or_gc_tag_after_it() {
    let log = log(&format!(
        "[0.005s][info][gc] Using G1\n[1.0s][info][gc] GC(0) {YOUNG}\n\
         replay: [0.3s] GC(7) {YOUNG}\nreplay: [0.3s][http] GC(7) {YOUNG}\n"
    ));
    assert_eq!((ids(&log), log.runs), (vec![(1, 0)], 1));
}

#[test]
fn second_record_on_a_line_is_read() {
    let log = log(&format!(
        "[0.005s][info][gc] Using G1\n\
         hello[0.3s][info][gc] GC(0) {YOUNG}\n\
         [0.4s][info][gc] GC(1) {YOUNG}[0.5s][info][gc] GC(2) {YOUNG}\n\
         [3ms][http] GET /[0.6s][info][gc] GC(3) {YOUNG}\n"
    ));
    assert_eq!(ids(&log), [(1, 0), (1, 1), (1, 2), (1, 3)]);
    assert_eq!((log.runs, log.unrecognized), (1, 0));
}

#[test]
fn hidden_record_without_tags_is_counted() {
    let log = log(&format!(
        "[0.005s] Using G1\n[0.2s] GC(0) {YOUNG}\nhello[0.3s] GC(1) {YOUNG}\n\
         [0.4s] GC(2) {YOUNG}[0.5s] GC(3) {YOUNG}\n"
    ));
    assert_eq!((log.events.len(), log.unrecognized), (1, 2));
}

// Fields

#[test]
fn older_safepoint_lines() {
    let log = log(&format!(
        "[0.005s][info][gc] Using G1\n[1.0s][info][gc] GC(0) {YOUNG}\n\
         [1.0s][info][safepoint] Total time for which application threads were stopped: \
         0.0006115 seconds, Stopping threads took: 0.0003832 seconds\n\
         [1.1s][info][safepoint] Total time for which application threads were stopped: 0.00\n"
    ));
    assert_eq!((log.events.len(), log.safepoints.len()), (1, 1));
    close(log.safepoints[0].time.unwrap(), 1.0);
    close(log.safepoints[0].total_ms, 0.6115);
    close(log.safepoints[0].reaching_ms, 0.3832);
}

#[test]
fn heap_sizes_in_bytes() {
    let log = log("[0.005s][gc] Using G1\n\
         [1.0s][gc] GC(0) Pause Full (System.gc()) 1536B->0B(8M) 9.598ms\n");
    let heap = log.events[0].heap.unwrap();
    assert_eq!(
        (heap.before_kb, heap.after_kb, heap.total_kb),
        (1, 0, Some(8192))
    );
}

#[test]
fn max_heap_of_each_run() {
    let run = |heap: &str| {
        format!(
            "[0.005s][info][gc] Using G1\n[0.005s][info][gc,init] Heap Max Capacity: {heap}\n\
             [1.0s][info][gc] GC(0) {YOUNG}\n"
        )
    };
    assert_eq!(
        log(&(run("128M") + &run("2G") + &run("?"))).max_heap_kb,
        [Some(128 << 10), Some(2 << 20), None]
    );
    let untagged = log("[0.005s] Using G1\n[0.005s] Heap Max Capacity: 128M\n");
    assert_eq!(untagged.max_heap_kb, [Some(128 << 10)]);
    assert_eq!(log("[0.005s][gc] Using G1\n").max_heap_kb, [None]);
}

// Runs and their clocks

#[test]
fn clock_starts_with_the_first_pause() {
    let text = "\
[100.0s][gc] GC(9) Pause Full (G1 Compaction Pause) 84M->59M(128M) 5000.0ms
[101.0s][gc] GC(10) Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) 10.0ms
";
    close(log(text).wall_s.unwrap(), 6.0);
    // The second run is measured the same way.
    let second = text.replace("[10", "[5");
    close(log(&(text.to_string() + &second)).wall_s.unwrap(), 12.0);
    // An earlier timestamp wins.
    let banner = format!("[90.0s][gc] Using G1\n{text}");
    close(log(&banner).wall_s.unwrap(), 11.0);
    // A cycle that began before the file covers time in which nothing else was logged.
    let cycle = "[5.0s][gc] GC(1) Concurrent Mark Cycle 4000.0ms\n[6.0s][gc] GC(2) Pause Remark 5M->5M(9M) 0.1ms\n";
    close(log(cycle).wall_s.unwrap(), 1.0);
}

#[test]
fn restart_with_wall_time_only() {
    let gc = |id: u64| format!("GC({id}) {YOUNG}");
    let safepoint = "Safepoint \"X\", Reaching safepoint: 1 ns, Total: 2 ns";
    let log = log(&wall_lines(&[
        ("07:00:10", &gc(7)),
        ("07:00:20", &gc(8)),
        ("07:00:21", safepoint),
        // Lines that fit either run belong to the one they are close to.
        ("08:59:58", safepoint),
        ("08:59:59", "GC(1) Concurrent Undo Cycle 1.0ms"),
        ("09:00:00", &gc(2)),
        ("09:00:10", &gc(3)),
    ]));
    assert_eq!(ids(&log), [(1, 7), (1, 8), (2, 1), (2, 2), (2, 3)]);
    close(log.wall_s.unwrap(), 11.0005 + 12.0);
    assert_eq!(
        log.warnings,
        [(1, 7), (2, 1)].map(|(run, id)| format!(
            "Run {run} begins at GC({id}) without its startup lines. \
             Earlier collections are missing."
        ))
    );
}

#[test]
fn restart_with_wall_time_only_and_no_whole_pause() {
    // No collector logs lines of two older GCs in a row, so this needs no pause.
    let log = log(&wall_lines(&[
        ("07:00:10", &format!("GC(7) {YOUNG}")),
        ("07:00:20", &format!("GC(8) {YOUNG}")),
        ("09:00:00", "GC(0) Concurrent Undo Cycle 1.0ms"),
        ("09:00:10", "GC(1) Concurrent Undo Cycle 1.0ms"),
    ]));
    assert_eq!(ids(&log), [(1, 7), (1, 8), (2, 0), (2, 1)]);
    close(log.wall_s.unwrap(), 20.0005);
}

#[test]
fn late_cycles_are_not_restarts() {
    // The largest real step was 14, but a long marking phase can span any number of pauses.
    let log = log(&wall_lines(&[
        ("07:00:00", "Using G1"),
        ("07:00:10", &format!("GC(500) {YOUNG}")),
        ("07:00:11", "GC(20) Pause Remark 5M->5M(9M) 0.1ms"),
        ("07:00:12", "GC(20) Concurrent Mark Cycle 5.0ms"),
        ("07:00:13", &format!("GC(501) {YOUNG}")),
        ("07:00:20", "GC(499) Concurrent Mark Cycle 5.0ms"),
    ]));
    assert_eq!((log.runs, log.events.len()), (1, 5));
    close(log.wall_s.unwrap(), 20.0);
}

#[test]
fn startup_and_exit_lines_bound_a_wall_time_run() {
    // JDK 25 logs a line before its banner. An idle JVM exits long after its last GC.
    let run = |hour: &str, exit: &str| {
        format!(
            "[2023-12-06T{hour}:00:00.000+0000][info][gc,init] CardTable entry size: 512\n\
             [2023-12-06T{hour}:00:00.000+0000][info][gc] Using G1\n\
             [2023-12-06T{hour}:00:10.000+0000][info][gc] GC(0) {YOUNG}\n\
             [2023-12-06T{exit}:00.000+0000][info][gc,heap,exit] Heap\n"
        )
    };
    let log = log(&(run("07", "08:30") + &run("09", "09:01")));
    assert_eq!(log.runs, 2);
    close(log.wall_s.unwrap(), 5400.0 + 60.0);
}

#[test]
fn startup_line_before_the_banner_starts_a_run() {
    // The first JVM never collected. JDK 25 logs `CardTable` first.
    let run = |hour: &str, exit: &str| {
        format!(
            "[2023-12-06T{hour}:00:00.000+0000][info][gc,init] CardTable entry size: 512\n\
             [2023-12-06T{hour}:00:00.000+0000][info][gc] Using G1\n\
             [2023-12-06T{hour}:00:00.000+0000][info][gc,init] Version: 25.0.1+8 (release)\n\
             [2023-12-06T{exit}:00.000+0000][info][gc,exit] Heap\n"
        )
    };
    let log = log(&(run("07", "07:05") + &run("09", "09:01") + &run("11", "11:01")));
    assert_eq!(log.runs, 3);
    close(log.wall_s.unwrap(), 420.0);
}

#[test]
fn lines_before_a_banner_belong_to_its_run() {
    let line = |time: &str, msg: &str| format!("[2023-12-06T{time}.000+0000]{msg}\n");
    let gc = format!("[gc] GC(0) {YOUNG}");
    // JDK 11, then JDK 17 with debug logging.
    for early in [
        "[gc,heap] Heap region size: 1M",
        "[gc,heap] Minimum heap 8388608  Initial heap 134217728  Maximum heap 134217728",
    ] {
        let start = |time: &str| line(time, early) + &line(time, "[gc] Using G1");
        let second = start("09:00:00") + &line("09:01:00", &gc);
        for (last, end) in [
            // Collected or not, and exited, killed or idle until it was killed.
            ("07:05:00", "[gc,heap,exit] Heap"),
            ("07:05:00", gc.as_str()),
            (
                "07:05:00",
                "[safepoint] Safepoint \"X\", Reaching safepoint: 1 ns, Total: 2 ns",
            ),
        ] {
            for collected in [false, true] {
                let mut first = start("07:00:00") + &line("07:00:00", "[gc,init] Version: 17");
                if collected {
                    first += &line("07:00:01", &gc);
                }
                first += &line(last, end);
                let joined = log(&(first.clone() + &second));
                assert_eq!(joined.runs, 2, "{early} {end} {collected}");
                close(joined.wall_s.unwrap(), 360.0);
                let files = parse_texts(&[("a", &first), ("b", &second)]);
                assert_eq!((files.runs, files.wall_s), (2, joined.wall_s));
                // The file may even change between those lines and the banner.
                let (early, banner) = second.split_once('\n').unwrap();
                let first = format!("{first}{early}\n");
                let files = parse_texts(&[("a", &first), ("b", banner)]);
                assert_eq!((files.runs, files.wall_s), (2, joined.wall_s));
            }
        }
    }
}

/// A JVM's log from `start` to `end`, in seconds of one day, with a pause each minute. `clocks` is
/// `wall`, `uptime` or `both`.
fn jvm_log(clocks: &str, startup: &[&str], start: u32, end: u32) -> String {
    let line_at = |at: u32, ms: usize, msg: &str| {
        let (h, m, s) = (at / 3600, at / 60 % 60, at % 60);
        let wall = format!("[2023-12-06T{h:02}:{m:02}:{s:02}.{ms:03}+0000]");
        let uptime = format!("[{}.{:03}s]", at - start, ms + 5);
        match clocks {
            "wall" => wall + msg + "\n",
            "uptime" => uptime + msg + "\n",
            _ => wall + &uptime + msg + "\n",
        }
    };
    let line = |at, msg: &str| line_at(at, 0, msg);
    // A few milliseconds apart, as the JVM logs them.
    let startup = (0..).step_by(3).zip(startup);
    let mut text: String = startup.map(|(ms, msg)| line_at(start, ms, msg)).collect();
    for (id, at) in (start + 60..end).step_by(60).enumerate() {
        text += &line(at, &format!("[gc] GC({id}) {YOUNG}"));
    }
    text + &line(end, "[gc,heap,exit] Heap")
}

#[test]
fn joined_logs_add_up_or_warn() {
    let jdks: [&[&str]; 4] = [
        &["[gc,heap] Heap region size: 1M", "[gc] Using G1"],
        &["[gc] Using G1", "[gc,init] Version: 17"],
        &[
            "[gc,heap] Minimum heap 8388608",
            "[gc] Using G1",
            "[gc,init] Version: 17",
        ],
        &[
            "[gc,init] CardTable entry size: 512",
            "[gc] Using G1",
            "[gc,init] Version: 25",
        ],
    ];
    let first = (25_200, 28_800);
    let seconds = [
        ("disjoint", (32_400, 33_000)),
        ("adjacent", (28_800, 29_400)),
        ("overlapping", (28_500, 32_400)),
        ("nested", (27_000, 27_600)),
        ("equal", first),
        ("no collection", (27_000, 27_030)),
    ];
    let mut wrong = Vec::new();
    for clocks in ["wall", "uptime", "both"] {
        for (jdk, startup) in jdks.iter().enumerate() {
            for (how, second) in seconds {
                let a = jvm_log(clocks, startup, first.0, first.1);
                let b = jvm_log(clocks, startup, second.0, second.1);
                let sum = log(&a).wall_s.unwrap() + log(&b).wall_s.unwrap();
                for (order, x, y) in [("earlier first", &a, &b), ("later first", &b, &a)] {
                    let one = log(&(x.clone() + y));
                    let two = parse_texts(&[("x.log", x), ("y.log", y)]);
                    for (files, joined) in [(1, one), (2, two)] {
                        let wall = joined.wall_s.unwrap();
                        // Startup lines at the end of the other JVM can be of either.
                        let tolerance = if how == "adjacent" { 0.01 } else { 1e-3 };
                        let adds_up = joined.runs == 2 && (wall - sum).abs() < tolerance;
                        if !adds_up && joined.warnings.is_empty() {
                            wrong.push(format!(
                                "{clocks}, JDK {jdk}, {how}, {order}, {files} files: {wall}, not {sum}"
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

#[test]
fn overlapping_jvm_without_startup_lines_starts_when_its_clock_goes_back() {
    let old = wall_lines(&[("07:00:00", "Using G1")])
        + &wall_lines(&[("08:00:00", &format!("GC(50) {YOUNG}"))])
        + &wall_lines(&[("09:00:00", &format!("GC(51) {YOUNG}"))]);
    let new = wall_lines(&[("08:00:00", &format!("GC(3) {YOUNG}"))])
        + &wall_lines(&[("08:30:00", &format!("GC(4) {YOUNG}"))]);
    let log = log(&(old + &new));
    assert_eq!(ids(&log), [(1, 50), (1, 51), (2, 3), (2, 4)]);
    close(log.wall_s.unwrap(), 7200.0 + 1800.0005);
}

#[test]
fn file_boundary_ends_a_killed_idle_jvm() {
    // Its last lines have no GC id, so in one file they could be the next JVM's startup.
    let idle = |time| wall_lines(&[(time, "Concurrent String Deduplication (1.0s)")]);
    let old = wall_lines(&[("07:00:00", "Using G1")])
        + &wall_lines(&[("07:05:00", &format!("GC(0) {YOUNG}"))])
        + &idle("07:06:40")
        + &idle("08:59:40");
    for startup in [&["Using G1"][..], &["Heap region size: 1M", "Using G1"]] {
        let lines: Vec<_> = startup.iter().map(|msg| ("09:00:00", *msg)).collect();
        let new = wall_lines(&lines) + &wall_lines(&[("09:01:00", &format!("GC(0) {YOUNG}"))]);
        let log = parse_texts(&[("a", &old), ("b", &new)]);
        assert_eq!((log.runs, log.warnings.len()), (2, 0));
        close(log.wall_s.unwrap(), 7180.0 + 60.0);
    }

    // A JVM that never collected, restarted twice, the last time within a file.
    let start = |time| wall_lines(&[(time, "Using G1"), (time, "Heap address: 0x0")]);
    let log = parse_texts(&[
        ("a", &(start("07:00:00") + &idle("07:10:00"))),
        (
            "b",
            &(start("08:00:00") + &start("09:00:00") + &idle("09:01:00")),
        ),
    ]);
    assert_eq!(log.runs, 3);
    close(log.wall_s.unwrap(), 600.0 + 60.0);
}

#[test]
fn restart_within_a_file_of_a_set_with_uptime_only_is_reported() {
    let safepoints = |from: u32, to: u32| -> String {
        (from..to)
            .map(|t| {
                format!(
                    "[{t}.500s][safepoint] Safepoint \"X\", Reaching safepoint: 1 ns, Total: 2 ns\n"
                )
            })
            .collect()
    };
    // The new JVM ends before or after the uptime at which its first file began.
    for end in [70, 200] {
        let files = [
            BANNER.to_string() + &safepoints(0, 50),
            safepoints(50, 100),
            safepoints(100, 120) + BANNER + &safepoints(0, 30),
            safepoints(30, end),
        ];
        let shell = parse_texts(&[
            ("gc.log", &files[3]),
            ("gc.log.0", &files[2]),
            ("gc.log.1", &files[0]),
            ("gc.log.2", &files[1]),
        ]);
        let told = shell.warnings.iter().filter(|w| w.contains("`time`"));
        assert_eq!(told.count(), 1, "{:?}", shell.warnings);
        // In one file, the order is certain.
        assert_eq!(log(&files.concat()).warnings, [""; 0]);
    }
}

#[test]
fn untagged_banner_needs_an_untagged_gc_line() {
    let tagged = |time: &str, id: u64| format!("[{time}][info][gc] GC({id}) {YOUNG}\n");
    let first = format!("[0.005s][info][gc] Using G1\n{}", tagged("10.005s", 0));
    for app in [
        "[3ms] Using G1",
        "[3ms][info] Using G1",
        "[3ms] Using Parallel",
        "[12.0s] Using G1",
        "Using Epsilon",
    ] {
        let next = tagged("20.005s", 1);
        for text in [
            format!("{first}{app}\n{next}"),
            // Nothing follows that could confirm it.
            format!("{first}{next}{app}\n"),
        ] {
            let log = log(&text);
            assert_eq!((log.runs, ids(&log)), (1, vec![(1, 0), (1, 1)]), "{text}");
            close(log.wall_s.unwrap(), 20.0);
        }
    }
    for (banner, gc) in [
        ("[0.005s] Using G1", "[0.105s] "),
        // The new JVM ran longer before its first GC than the old one in total.
        ("[0.005s] Using G1", "[30.005s] "),
        ("Using G1", ""),
    ] {
        let log = log(&format!("{first}{banner}\n{gc}GC(0) {YOUNG}\n"));
        assert_eq!(ids(&log), [(1, 0), (2, 0)], "{banner} {gc}");
    }
}

#[test]
fn tagged_banner_always_starts_a_run() {
    let log = log(&format!(
        "[0.005s][gc] Using G1\n[0.105s][gc] GC(0) {YOUNG}\n\
         [0.2s][gc] Using G1\n[0.3s][gc] GC(0) {YOUNG}\n"
    ));
    assert_eq!(ids(&log), [(1, 0), (2, 0)]);
    close(log.wall_s.unwrap(), 0.2);
}

#[test]
fn untagged_log_without_collections_has_wall_time() {
    let run = "[0.005s] Using G1\n[5.0s] Heap\n";
    close(log(run).wall_s.unwrap(), 4.995);
    let twice = log(&run.repeat(2));
    assert_eq!(twice.runs, 2);
    close(twice.wall_s.unwrap(), 9.99);
}

#[test]
fn jdk8_without_timestamps_is_named() {
    for text in [
        "[GC pause (G1 Evacuation Pause) (young), 0.0025 secs]",
        "[GC pause (G1 Humongous Allocation) (young) (initial-mark), 0.0025 secs]\n   [Parallel Time: 1.0 ms]",
        "#0: [GC (Allocation Failure)  512K->400K(2048K), 0.0012 secs]",
        "#0: [GC (Allocation Failure) [PSYoungGen: 5K->3K(9K)]",
        "2.1: #12: [GC pause (G1 Evacuation Pause) (young), 0.0025 secs]",
    ] {
        assert!(
            matches!(parse(text.as_bytes()), Err(Error::LegacyFormat)),
            "{text}"
        );
    }
}

// Hostile input

#[test]
fn the_largest_numbers_do_not_overflow() {
    let max = u64::MAX;
    let file = |at: u64, id| format!("[{at}.0s][gc] GC({id}) {YOUNG}\n");
    let last = format!("gc.log.{max}");
    let next_to_last = format!("gc.log.{}", max - 1);
    for names in [
        ["gc.log.0", "gc.log"],
        [&last, "gc.log"],
        [&next_to_last, "gc.log"],
    ] {
        // The current file first, so that another one follows it.
        for (first, second) in [(max, max), (max, 0), (0, max), (max - 1, max)] {
            let got = parse_texts(&[(names[0], &file(5, first)), (names[1], &file(1, second))]);
            assert_eq!(got.events.len(), 2);
        }
    }
}

/// Fails if reading 8 times as much takes about 64 times as long.
#[track_caller]
fn assert_linear(size: usize, text: impl Fn(usize) -> String, read: impl Fn(&str)) {
    let time = |size| {
        let text = text(size);
        let times = (0..3).map(|_| {
            let start = Instant::now();
            read(&text);
            start.elapsed()
        });
        // Other programs can only make it slower.
        times.min().unwrap()
    };
    let (small, large) = (time(size / 8), time(size));
    let limit = small * 24 + Duration::from_millis(20);
    assert!(large < limit, "{small:?}, then {large:?}");
}

#[test]
fn very_long_lines_take_linear_time() {
    for unit in ["[", "[a]", "[a", "[gc]GC(", "x"] {
        // Below the limit for one line, and far above it.
        for (size, lines) in [(60_000, 2), (1_000_000, 1)] {
            let text = |size: usize| {
                let line = unit.repeat(size / unit.len()) + &" ".repeat(size / 100) + "\n";
                line.repeat(lines) + &format!("[1.0s][gc] GC(0) {YOUNG}\n")
            };
            assert_linear(size, text, |text| {
                let log = log(text);
                assert_eq!(
                    (log.events.len(), log.unrecognized),
                    (1, 0),
                    "{unit} {size}"
                );
            });
        }
    }
}

#[test]
fn many_restarts_at_one_time_take_linear_time() {
    let pair = wall_lines(&[
        ("07:00:00", &format!("GC(5) {YOUNG}")),
        ("07:00:00", &format!("GC(0) {YOUNG}")),
    ]);
    assert_linear(
        40_000,
        |n| pair.repeat(n),
        |text| {
            let log = log(text);
            assert_eq!(log.runs as usize, log.events.len() / 2 + 1);
        },
    );
}

#[test]
fn many_causes_take_linear_time() {
    let gc = |i| format!("[{i}.0s][gc] GC({i}) Pause Full (Cause {i}) 60M->6M(64M) 1.0ms\n");
    assert_linear(
        20_000,
        |n| "[0.0s][gc] Using G1\n".to_string() + &(0..n).map(gc).collect::<String>(),
        |text| {
            let log = log(text);
            assert!(!find(&log, &summarize(&log)).is_empty());
        },
    );
}

#[test]
fn very_long_line_with_a_gc_record_is_counted() {
    let before = format!("[0.005s][gc] Using G1\n[1.0s][gc] GC(0) {YOUNG}\n");
    let record = format!("[2.0s][gc] GC(1) {YOUNG}");
    let filler = "x".repeat(2_000_000);
    for line in [
        format!("{record}{filler}"),
        format!("{filler}{record}"),
        // Cut at a duration: `1.0ms` must not be read out of a longer text.
        format!("[2.0s][gc] GC(1) {}{YOUNG}", " ".repeat(2_000_000)),
    ] {
        // Also as the last line, without a line end.
        for (after, events) in [
            (format!("\n[3.0s][gc] GC(2) {YOUNG}\n"), 2),
            (String::new(), 1),
        ] {
            let log = log(&format!("{before}{line}{after}"));
            assert_eq!((log.events.len(), log.unrecognized), (events, 1));
        }
    }
}

#[test]
fn very_long_lines_do_not_stop_files_from_being_ordered() {
    let filler = "[".repeat(2_000_000) + "\n";
    let old = filler.clone() + &uptime_lines(&[(1.0, 0)]) + &filler;
    let new = filler.clone() + &uptime_lines(&[(2.0, 1)]) + &filler;
    let log = parse_texts(&[("gc.log", &new), ("gc.log.0", &old)]);
    assert_eq!(ids(&log), [(1, 0), (1, 1)]);
}

#[test]
fn a_log_states_the_clock_of_its_events() {
    const UPTIME: &str = "[5.0s][gc] GC(1) Pause Full (G1 X) 9M->1M(9M) 1.0ms\n";
    const DATE: &str =
        "[2026-12-25T20:00:00.000+0000][gc] GC(2) Pause Full (G1 X) 9M->1M(9M) 1.0ms\n";
    const NONE: &str = "[gc] GC(1) Pause Full (G1 X) 9M->1M(9M) 1.0ms\n";
    assert_eq!(log(UPTIME).clock, Some(Clock::Uptime));
    assert_eq!(log(DATE).clock, Some(Clock::UnixTime));
    assert_eq!(log(NONE).clock, None);
    // A clock that was never set is no uptime.
    let unset = DATE.replace("2026-12-25", "1970-01-01");
    assert_eq!(log(&unset).clock, Some(Clock::UnixTime));

    // Two clocks: a date must not be taken for uptime.
    for text in [format!("{UPTIME}{DATE}"), format!("{DATE}{UPTIME}")] {
        let log = log(&text);
        assert_eq!(log.clock, Some(Clock::Uptime));
        let times: Vec<_> = log.events.iter().filter_map(|e| e.time).collect();
        assert_eq!(times, [5.0], "{text}");
        assert_eq!(log.events.len(), 2);
    }
}

const FULL_START: &str = "[5.000s][info][gc,start] GC(3) Pause Full (G1 Compaction Pause)\n";

fn unfinished(log: &Log) -> Vec<(u32, u64)> {
    log.unfinished.iter().map(|u| (u.run, u.count)).collect()
}

#[test]
fn a_jvm_killed_in_a_pause_and_restarted_has_one_unfinished_pause() {
    let end = |at: u32, id: u32| {
        format!("[{at}.000s][info][gc] GC({id}) Pause Young (Normal) 60M->6M(64M) 1.0ms\n")
    };
    let banner = "[0.010s][info][gc] Using G1\n";
    let before = format!("{banner}{}{FULL_START}", end(4, 2));
    // The next JVM's first pause has the same id, and no start line.
    let again = format!("{banner}{}", end(1, 3));
    let parsed = log(&format!("{before}{again}"));
    assert_eq!((parsed.runs, unfinished(&parsed)), (2, vec![(1, 1)]));
    // Without its banner: uptime goes back.
    let parsed = log(&format!("{before}{}", end(1, 0)));
    assert_eq!((parsed.runs, unfinished(&parsed)), (2, vec![(1, 1)]));
    // The kill cut the line, and the next JVM went on in it.
    let cut = format!("{before}[6.000s][info][gc] GC(3) Pause Full 60M->{again}");
    let parsed = log(&cut);
    assert_eq!((parsed.runs, unfinished(&parsed)), (2, vec![(1, 1)]));
}

#[test]
fn a_pause_can_end_in_the_next_file_of_a_rotated_set() {
    let first = format!("{BANNER}{}{FULL_START}", pauses(1.0, 3.0, 0..=2));
    let second = "[6.000s][info][gc] GC(3) Pause Full (G1 Compaction Pause) 60M->6M(64M) 900.0ms\n";
    let dir = tempfile::tempdir().unwrap();
    let paths = write(
        &dir,
        &[
            ("gc.log.0", first.as_bytes()),
            ("gc.log.1", second.as_bytes()),
        ],
    );
    for files in [[0, 1], [1, 0]] {
        let parsed = parse_files(&files.map(|at| paths[at].clone())).unwrap();
        assert_eq!((parsed.runs, unfinished(&parsed)), (1, vec![]));
    }
}

#[test]
fn gzip_cut_before_any_gc_may_have_had_gc() {
    let mut text = BANNER.to_string();
    for at in 0..2000 {
        text.push_str(&format!("[{at}.000s][info][gc,init] Line {at}\n"));
    }
    let packed = gzip(text.as_bytes());
    let dir = tempfile::tempdir().unwrap();
    let paths = write(&dir, &[("gc.log.gz", &packed[..packed.len() / 2])]);
    assert!(parse_files(&paths).unwrap().may_have_gc);
}

/// A start and an end line of one pause.
fn pause_lines(at: u32, id: u32, pause: &str) -> [String; 2] {
    [
        format!("[{at}.000s][info][gc,start] GC({id}) {pause}\n"),
        format!("[{at}.001s][info][gc] GC({id}) {pause} 60M->6M(64M) 1.0ms\n"),
    ]
}

#[test]
fn lines_of_several_jvms_are_told_by_a_late_end() {
    let [young_start, young_end] = pause_lines(1, 5, "Pause Young (Normal)");
    let [full_start, full_end] = pause_lines(1, 9, "Pause Full (System.gc())");
    // Both JVMs at the same GC: two starts, two ends.
    let [same_start, same_end] = pause_lines(1, 5, "Pause Young (Normal)");
    for text in [
        [&young_start, &full_start, &full_end, &young_end],
        [&young_start, &full_start, &young_end, &full_end],
        [&young_start, &same_start, &same_end, &young_end],
    ] {
        let lines: String = text.into_iter().map(String::as_str).collect();
        let got = log(&format!("{BANNER}{lines}"));
        assert!(got.mixed, "{lines}");
        assert_eq!(unfinished(&got), [], "{lines}");
        assert_eq!((got.runs, got.wall_s), (1, None), "{lines}");
        assert_eq!(got.warnings.len(), 1, "{:?}", got.warnings);
        assert!(got.events.iter().all(|e| e.run == 1));
    }
    // One JVM.
    let got = log(&format!(
        "{BANNER}{young_start}{young_end}{full_start}{full_end}"
    ));
    assert!(!got.mixed);
    // A pause that no end came for is still one in a mixed log.
    let text = format!("{BANNER}{young_start}{full_start}{young_end}{same_start}");
    let got = log(&(text + &pause_lines(3, 11, "Pause Young (Normal)").concat()));
    assert!(got.mixed);
    assert_eq!(unfinished(&got), [(1, 2)]);
}

/// `GC(<id>)` start and end lines of a file without any clock.
fn unclocked_pauses(ids: std::ops::RangeInclusive<u32>) -> String {
    ids.map(|id| {
        let pause = "Pause Young (Normal) (G1 Evacuation Pause)";
        format!(
            "[info][gc,start] GC({id}) {pause}\n[info][gc] GC({id}) {pause} 60M->6M(64M) 1.0ms\n"
        )
    })
    .collect()
}

#[test]
fn a_pause_split_over_files_in_the_wrong_order_is_not_a_mix() {
    let split = unclocked_pauses(20..=20);
    let (start, end) = split.split_once('\n').unwrap();
    let oldest = format!("{}{start}\n", unclocked_pauses(10..=19));
    let middle = format!("{end}{}", unclocked_pauses(21..=30));
    let newest = unclocked_pauses(41..=50);
    let got = parse_texts(&[
        ("gc.log.0", &oldest),
        ("gc.log", &newest),
        ("gc.log.1", &middle),
    ]);
    assert!(!got.mixed);
    // Nothing shows that the end is that of this pause.
    assert_eq!((got.runs, unfinished(&got)), (2, vec![(1, 1)]));
    let warns = |text: &str| got.warnings.iter().any(|w| w.contains(text));
    assert!(warns("GC ids jump from 20 to 41"), "{:?}", got.warnings);
    assert!(warns("files are out of order"), "{:?}", got.warnings);
    // With `gc*`, the CPU line does.
    let middle = middle.replacen("1.0ms\n", "1.0ms\n[info][gc,cpu] GC(20) User=0.00s\n", 1);
    let got = parse_texts(&[
        ("gc.log.0", &oldest),
        ("gc.log", &newest),
        ("gc.log.1", &middle),
    ]);
    assert_eq!((got.mixed, unfinished(&got)), (false, vec![]));
}

#[test]
fn a_mix_is_recognized_in_any_file_of_a_set() {
    let [young_start, young_end] = pause_lines(7, 5, "Pause Young (Normal)");
    let [full_start, full_end] = pause_lines(7, 9, "Pause Full (System.gc())");
    let mix = [young_start.as_str(), &full_start, &full_end, &young_end].concat();
    let clean = format!("{BANNER}{}", pauses(1.0, 3.0, 0..=2));
    // The pause that is open at the end of the first file has the name and id of a mixed one.
    let open = format!("{clean}{young_start}");
    for first in [&clean, &open] {
        assert!(parse_texts(&[("gc.log.0", first), ("gc.log", &mix)]).mixed);
    }
}

/// A line at `ms` milliseconds after 11:27:55, without uptime.
fn dated_line(ms: u32, id: u32, msg: &str) -> String {
    format!("[2026-12-26T11:27:55.{ms:03}+0200][info][gc] GC({id}) {msg}\n")
}

const DATED_BANNER: &str = "[2026-12-26T11:27:50.000+0200][info][gc] Using G1\n";

#[test]
fn a_pause_that_just_began_does_not_end_with_that_of_a_twin() {
    // Two older ids in a row look like a restart, as only uptime would show that it is none.
    let older = dated_line(669, 50, "Heap") + &dated_line(670, 51, "User=0.00s");
    for pause in ["Pause Full (G1 Compaction Pause)", "Pause Young (Normal)"] {
        let start = |ms: u32| dated_line(ms, 52, pause);
        let end = |ms: u32| dated_line(ms, 52, &format!("{pause} 73M->29M(92M) 22.400ms"));
        // Two equal JVMs in one file, whose collections with one id overlap. The second starts in
        // the millisecond in which the first ends.
        for older in ["", &older] {
            let text = [
                DATED_BANNER,
                &start(668),
                older,
                &start(690),
                &end(690),
                &end(712),
            ];
            let got = log(&text.concat());
            let seen = (got.mixed, unfinished(&got));
            assert_eq!(seen, (true, vec![]), "{pause}{older}");
        }
        // One of them started in the file before.
        let first = [DATED_BANNER, &start(668)].concat();
        let other = dated_line(691, 53, "Pause Young (Concurrent Start)");
        let mix = [start(690), other, end(691)].concat();
        assert!(parse_texts(&[("gc.log.0", &first), ("gc.log", &mix)]).mixed);
        // A single one, logged late, is the only pause that can end here.
        let got = log(&[DATED_BANNER, &start(668), &older, &end(740)].concat());
        assert_eq!(unfinished(&got), [], "{pause}");
    }
}

#[test]
fn a_restarted_jvm_ends_its_own_pause() {
    let end = |at: &str| {
        format!("[{at}s][info][gc] GC(3) Pause Full (G1 Compaction Pause) 60M->6M(64M) 9.0ms\n")
    };
    let killed = format!("{BANNER}{FULL_START}");
    // It logs no starts, and its collection with that id comes earlier in its life.
    let got = log(&format!("{killed}{BANNER}{}", end("2.000")));
    assert_eq!(unfinished(&got), [(1, 1)]);
    // Without a banner, its pause starts at the very same time.
    let early = "[1.000s][info][gc] GC(0) Pause Young (Normal) 60M->6M(64M) 1.0ms\n";
    let got = log(&format!("{killed}{early}{FULL_START}{}", end("5.009")));
    assert_eq!((got.runs, unfinished(&got)), (2, vec![(1, 1)]));
}

/// Two logs of JVMs that write to one stream, with their lines spread evenly.
fn interwoven(a: &[&str], b: &[&str]) -> String {
    let at = |n: usize, of: usize| (2 * n + 1) as f64 / (2 * of) as f64;
    let mut lines: Vec<_> = a
        .iter()
        .enumerate()
        .map(|(n, l)| (at(n, a.len()), l))
        .collect();
    lines.extend(b.iter().enumerate().map(|(n, l)| (at(n, b.len()), l)));
    lines.sort_by(|a, b| a.0.total_cmp(&b.0));
    lines.into_iter().map(|(_, l)| *l).collect()
}

#[test]
fn a_jvm_killed_in_a_pause_is_not_hidden_by_the_next_one() {
    let read = |name: &str| {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        std::fs::read_to_string(fixtures.join(name)).unwrap()
    };
    // The next one reaches the same GC ids at about the same uptimes, as in a crash loop, and it
    // logs no starts.
    for (killed, next) in [
        ("g1.log", "g1_basic.log"),
        ("parallel.log", "parallel.log"),
        ("serial.log", "serial.log"),
    ] {
        let (killed, next) = (read(killed), read(next));
        let killed: Vec<&str> = killed.split_inclusive('\n').collect();
        let next: Vec<&str> = next
            .split_inclusive('\n')
            .filter(|l| l.contains("[gc]") || l.contains("[gc  "))
            .map(|l| {
                l.strip_prefix("[2026")
                    .map_or(l, |l| &l[l.find('[').unwrap()..])
            })
            .collect();
        let is_g1 = next[0].contains("G1");
        let texts = |killed: &[&str]| {
            let after = killed.concat() + &next.concat();
            // Two equal JVMs that log only uptime cannot be told apart in one stream.
            let between = is_g1.then(|| interwoven(killed, &next));
            [Some(after), between].into_iter().flatten()
        };
        for text in texts(&killed) {
            assert_eq!(unfinished(&log(&text)), [], "{}", next[0]);
        }
        let starts = killed
            .iter()
            .enumerate()
            .filter(|(_, l)| l.contains("[gc,start") && l.contains(") Pause "));
        for (at, start) in starts {
            for text in texts(&killed[..=at]) {
                assert!(!unfinished(&log(&text)).is_empty(), "{start}");
            }
        }
    }
}

#[test]
fn a_restart_with_other_decorators_is_one_without_tags_too() {
    let [wall, later] = ["04", "44"].map(|second| format!("[2026-12-26T11:27:{second}.000+0200]"));
    let jvm = |clocks: &str, end: &str| {
        let pause = "Pause Young (Normal) 60M->6M(64M) 1.0ms";
        format!("{clocks} Using G1\n{clocks} GC(0) {pause}\n{clocks} GC(1) {end}")
    };
    let end = "Pause Young (Normal) 60M->6M(64M) 1.0ms\n";
    let uptime = "[4.000s]";
    let both = format!("{wall}{uptime}");
    for (first, next) in [(wall.as_str(), uptime), (uptime, &later), (&both, &later)] {
        let text = jvm(first, "Pause Young (Normal)\n") + &jvm(next, end);
        let got = log(&text);
        assert_eq!((got.runs, unfinished(&got)), (2, vec![(1, 1)]), "{text}");
    }
    // An application can print the same words.
    assert_eq!(log(&(jvm(uptime, end) + "Using G1\n")).runs, 1);
}

#[test]
fn the_cpu_line_tells_whose_pause_ended() {
    // Two JVMs whose lines show no order, or only whole seconds.
    let pause = "Pause Young (Normal) (G1 Evacuation Pause)";
    let lines = |second: &str, id: u32| {
        [
            format!("{second}[info][gc,start] GC({id}) {pause}\n"),
            format!("{second}[info][gc] GC({id}) {pause} 60M->6M(64M) 9.0ms\n"),
            format!("{second}[info][gc,cpu] GC({id}) User=0.01s Sys=0.00s Real=0.01s\n"),
        ]
    };
    let second = |s: u32| format!("[2026-12-26T11:27:{s:02}+0200]");
    for (first, last) in [(String::new(), String::new()), (second(4), second(5))] {
        let [start, _, _] = lines(&first, 7);
        let [_, end, cpu] = lines(&last, 7);
        // Lower ids of the other JVM look like a restart in between.
        let other = lines(&last, 2).concat() + &lines(&last, 3).concat();
        let text = format!("[info][gc] Using G1\n{start}{other}{end}");
        let got = log(&(text.clone() + &cpu));
        assert_eq!((got.mixed, unfinished(&got)), (true, vec![]), "{last}");
        // Without it, the end can be that of a JVM that logs no starts.
        assert_eq!(log(&text).unfinished.len(), 1, "{last}");
        // Another id says nothing.
        let [_, _, cpu] = lines(&last, 8);
        assert_eq!(log(&(text + &cpu)).unfinished.len(), 1, "{last}");
    }
    // The clocks rule it out: that pause began a minute later.
    let [start, _, _] = lines(&second(4), 7);
    let [_, end, cpu] = lines(&second(59), 7);
    let other = lines(&second(50), 2).concat() + &lines(&second(51), 3).concat();
    let got = log(&format!("[info][gc] Using G1\n{start}{other}{end}{cpu}"));
    assert_eq!(got.unfinished.len(), 1);
}

#[test]
fn evacuation_failures_of_mixed_jvms_are_all_counted() {
    let exhausted = |id: u32| format!("[7.000s][info][gc] GC({id}) To-space exhausted\n");
    let failures = |text: String| {
        let events = log(&text).events;
        let failed = events.iter().filter(|e| e.evacuation_failure.is_some());
        failed.map(|e| e.gc_id.unwrap()).collect::<Vec<_>>()
    };
    let [start_5, end_5] = pause_lines(7, 5, "Pause Young (Normal)");
    let [start_9, end_9] = pause_lines(7, 9, "Pause Young (Normal)");
    let (failed_5, failed_9) = (exhausted(5), exhausted(9));
    for lines in [
        [&start_5, &failed_5, &start_9, &failed_9, &end_9, &end_5],
        [&start_5, &start_9, &failed_5, &failed_9, &end_5, &end_9],
        [&start_9, &failed_9, &start_5, &failed_5, &end_9, &end_5],
    ] {
        let mut ids = failures(format!("{BANNER}{}", lines.map(String::as_str).concat()));
        ids.sort_unstable();
        assert_eq!(ids, [5, 9], "{lines:?}");
    }
    // The line of one of two pauses with one id is not counted for both of them.
    let line = |ms: u32, msg: &str| format!("[7.{ms:03}s][info][gc] GC(5) {msg}\n");
    let start = |ms: u32| line(ms, "Pause Young (Normal)");
    let end = |ms: u32| line(ms, "Pause Young (Normal) 60M->6M(64M) 16.0ms");
    let failed = |ms: u32| line(ms, "To-space exhausted");
    for (first, second, expected) in [
        (failed(5), String::new(), 1),
        (String::new(), failed(15), 1),
        (failed(5), failed(15), 2),
    ] {
        let text = [
            BANNER,
            &start(0),
            &first,
            &start(10),
            &second,
            &end(16),
            &end(26),
        ]
        .concat();
        assert_eq!(failures(text), vec![5; expected], "{first}{second}");
    }
    // A JVM killed in such a pause leaves no failure to the next one's collection of that id.
    let killed = format!("{BANNER}{start_5}{failed_5}");
    assert!(failures(format!("{killed}{BANNER}{start_5}{end_5}")).is_empty());
}

#[test]
fn warnings_of_one_kind_are_cut_short() {
    let killed = format!("{BANNER}{FULL_START}");
    let got = log(&killed.repeat(1000));
    assert_eq!(unfinished(&got).len(), 1000);
    assert!(got.warnings.len() <= 4, "{}", got.warnings.len());
    assert!(
        got.warnings.iter().any(|w| w.contains("997 more")),
        "{:?}",
        got.warnings
    );
}

/// `-Xlog:gc` output of JVMs that write to one stream: the JVM number `n` starts `starts[n]`
/// seconds after 10:00 and then collects every 300 ms. `clocks` is `uptime`, `time` or `both`.
fn interleaved(clocks: &str, starts: &[f64], pauses: u32) -> String {
    let mut lines = Vec::new();
    for &start in starts {
        for id in 0..pauses {
            let uptime = 0.1 + 0.3 * f64::from(id);
            let at = start + uptime;
            let wall = format!("[2026-12-25T10:00:{at:06.3}+0000]");
            let up = format!("[{uptime:.3}s]");
            let decorators = match clocks {
                "uptime" => up,
                "time" => wall,
                _ => wall + &up,
            };
            lines.push((at, format!("{decorators}[info][gc] GC({id}) {YOUNG}\n")));
        }
    }
    lines.sort_by(|a, b| a.0.total_cmp(&b.0));
    lines.into_iter().map(|(_, line)| line).collect()
}

#[test]
fn interleaved_jvms_are_recognized_without_start_lines() {
    for clocks in ["uptime", "time", "both"] {
        for starts in [&[0.0, 2.05][..], &[0.0, 2.05, 4.1]] {
            let text = interleaved(clocks, starts, 30);
            let got = log(&format!("{BANNER}{text}"));
            let case = format!("{clocks}, {} JVMs", starts.len());
            assert!(got.mixed, "{case}");
            assert_eq!((got.runs, got.wall_s), (1, None), "{case}");
            assert_eq!(got.events.len(), 30 * starts.len(), "{case}");
            assert_eq!(got.warnings.len(), 1, "{case}: {:?}", got.warnings);
        }
    }
}

#[test]
fn a_crash_loop_is_not_a_mix() {
    // Short and long runs, so that the next run's clock and ids can be behind or ahead.
    let text: String = (0..30)
        .map(|run| {
            let pauses = 1 + run % 4;
            let lines = interleaved("uptime", &[0.0], pauses);
            format!("{BANNER}{lines}")
        })
        .collect();
    let got = log(&text);
    assert!(!got.mixed && !got.times_unclear);
    assert_eq!(got.runs, 30);
    assert!(got.wall_s.is_some());
}

#[test]
fn separate_files_are_not_a_mix() {
    let jvm = |start: f64| interleaved("both", &[start], 30);
    let dir = tempfile::tempdir().unwrap();
    // Two pods that ran at the same time.
    let pods = write(
        &dir,
        &[
            ("a.log", format!("{BANNER}{}", jvm(0.0)).as_bytes()),
            ("b.log", format!("{BANNER}{}", jvm(2.05)).as_bytes()),
        ],
    );
    let got = parse_files(&pods).unwrap();
    assert!(!got.mixed && !got.times_unclear, "{:?}", got.warnings);
    assert!(got.wall_s.is_some());
    // Rotated files of one JVM without any clock, in the wrong order.
    let part = |ids: std::ops::Range<u32>| -> String {
        ids.map(|id| format!("[info][gc] GC({id}) {YOUNG}\n"))
            .collect()
    };
    let (first, second, third) = (part(0..10), part(10..20), part(20..30));
    let rotated = write(
        &dir,
        &[
            ("gc.log.0", first.as_bytes()),
            ("gc.log.1", second.as_bytes()),
            ("gc.log.2", third.as_bytes()),
        ],
    );
    for order in [[1, 0, 2], [0, 2, 1], [2, 1, 0]] {
        let got = parse_files(&order.map(|at| rotated[at].clone())).unwrap();
        assert!(
            !got.mixed && !got.times_unclear,
            "{order:?}: {:?}",
            got.warnings
        );
    }
}

#[test]
fn a_file_cut_in_the_middle_is_not_a_mix() {
    let all = interleaved("both", &[0.0], 90);
    let lines: Vec<&str> = all.split_inclusive('\n').collect();
    let text = [&lines[..30], &lines[60..]].concat().concat();
    let got = log(&format!("{BANNER}{text}"));
    assert!(!got.mixed && !got.times_unclear);
    assert!(got.wall_s.is_some());
}

#[test]
fn one_return_to_an_earlier_run_leaves_the_run_time_unknown() {
    // One JVM, and another whose whole output lies in the middle of it.
    let first = interleaved("uptime", &[0.0], 20);
    let lines: Vec<&str> = first.split_inclusive('\n').collect();
    let second = interleaved("uptime", &[0.0], 3);
    let text = [lines[..10].concat(), second, lines[10..].concat()].concat();
    let got = log(&format!("{BANNER}{text}"));
    assert!(!got.mixed);
    assert!(got.times_unclear);
    assert_eq!(got.wall_s, None);
    assert!(
        got.warnings
            .iter()
            .any(|w| w.contains("run time is not known")),
        "{:?}",
        got.warnings
    );
}

#[test]
fn wall_time_and_uptime_together_tell_two_jvms_with_the_same_ids_apart() {
    // The second JVM starts 3 s later and ends after two collections, so that the ids of the
    // first one seem to go on from it.
    let line = |wall: f64, uptime: f64, id: u32| {
        format!("[2026-12-25T10:00:{wall:06.3}+0000][{uptime:.3}s][info][gc] GC({id}) {YOUNG}\n")
    };
    let text = [
        line(0.5, 0.5, 0),
        line(1.4, 1.4, 1),
        line(3.5, 0.5, 0),
        line(4.4, 1.4, 1),
        line(7.0, 7.0, 2),
        line(13.0, 13.0, 3),
    ]
    .concat();
    let got = log(&format!("{BANNER}{text}"));
    assert!(got.times_unclear && !got.mixed);
    assert_eq!(got.wall_s, None);
}

#[test]
fn only_so_many_pauses_wait_for_their_end() {
    let start = |id| format!("[1.000s][gc,start] GC({id}) Pause Young (Normal)\n");
    let end = "[1.001s][gc] GC(0) Pause Young (Normal) 9M->3M(64M) 1.0ms\n";
    for (starts, without_end) in [(17, 16), (18, 18)] {
        let starts: String = (0..starts).map(start).collect();
        let got = log(&format!("[0.001s][gc] Using G1\n{starts}{end}"));
        let count: u64 = got.unfinished.iter().map(|u| u.count).sum();
        assert_eq!(count, without_end);
    }
}
