use std::io::Write;
use std::path::{Path, PathBuf};

use gcsift::model::{Collector, Error, EvacuationFailure, Event, Heap, Kind, Log};
use gcsift::parse::{parse, parse_files};

const FIXTURES: [&str; 5] = [
    "g1.log",
    "g1_basic.log",
    "g1_stress.log",
    "g1_jdk25.log",
    "g1_stress_jdk25.log",
];

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn log(text: &str) -> Log {
    parse(text.as_bytes()).expect("log should parse")
}

/// Parses one message as GC 5 of a G1 log.
fn event(msg: &str) -> Event {
    let mut log = log(&format!(
        "[0.001s][gc] Using G1\n[0.100s][gc] GC(5) {msg}\n"
    ));
    assert_eq!(log.events.len(), 1, "{msg}");
    assert_eq!(log.unrecognized, 0, "{msg}");
    log.events.remove(0)
}

fn close(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
}

#[test]
fn parses_g1_pauses() {
    let log = log("\
[0.005s][info][gc] Using G1
[0.005s][info][gc,init] Version: 17.0.7+7 (release)
[0.036s][info][gc] GC(0) Pause Young (Normal) (G1 Evacuation Pause) 23M->3M(128M) 0.975ms
[0.039s][info][gc] GC(1) Pause Young (Normal) (G1 Evacuation Pause) 36M->7M(128M) 1.241ms
[0.045s][info][gc] GC(2) Pause Young (Normal) (G1 Evacuation Pause) 75M->15M(128M) 1.205ms
[5.005s][info][gc] GC(3) Pause Full (System.gc()) 84M->59M(128M) 1.912ms
");
    assert_eq!(log.collector, Collector::G1);
    assert_eq!(log.jdk.as_deref(), Some("17.0.7+7"));
    assert_eq!((log.runs, log.unrecognized), (1, 0));
    close(log.wall_s.unwrap(), 5.0);
    assert_eq!(log.events.len(), 4);
    assert!(log.events.iter().all(Event::is_pause));
    close(log.events.iter().map(|e| e.duration_ms).sum(), 5.333);

    let last = &log.events[3];
    assert_eq!(last.kind, Kind::Full);
    assert_eq!(last.name, "Pause Full");
    assert_eq!(last.cause.as_deref(), Some("System.gc()"));
    assert_eq!(last.gc_id, Some(3));
    close(last.time.unwrap(), 5.005);
    assert_eq!(
        last.heap,
        Some(Heap {
            before_kb: 86016,
            after_kb: 60416,
            total_kb: Some(131_072)
        })
    );
}

#[test]
fn start_lines_are_not_events() {
    let log = log("\
[0.005s][gc] Using G1
[0.036s][gc,start] GC(0) Pause Young (Normal) (G1 Evacuation Pause)
[0.036s][gc,start] GC(1) Pause Remark
[0.036s][gc] GC(1) Concurrent Mark Cycle
");
    assert_eq!((log.events.len(), log.unrecognized), (0, 0));
}

#[test]
fn kinds() {
    for (msg, kind, name) in [
        (
            "Pause Young (Mixed) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms",
            Kind::Mixed,
            "Pause Young (Mixed)",
        ),
        (
            "Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms",
            Kind::Young,
            "Pause Young (Normal)",
        ),
        (
            "Pause Young (Concurrent Start) (G1 Humongous Allocation) 9M->3M(64M) 0.5ms",
            Kind::Young,
            "Pause Young (Concurrent Start)",
        ),
        (
            "Pause Young (Prepare Mixed) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms",
            Kind::Young,
            "Pause Young (Prepare Mixed)",
        ),
        // Older JDKs name the type first.
        (
            "Pause Mixed (G1 Evacuation Pause) 9M->3M(64M) 0.5ms",
            Kind::Mixed,
            "Pause Mixed",
        ),
        (
            "Pause Initial Mark (G1 Humongous Allocation) 9M->3M(64M) 0.5ms",
            Kind::Young,
            "Pause Initial Mark",
        ),
        (
            "Pause Remark 5M->5M(9M) 0.1ms",
            Kind::Remark,
            "Pause Remark",
        ),
        (
            "Pause Cleanup 5M->5M(9M) 0.1ms",
            Kind::Cleanup,
            "Pause Cleanup",
        ),
        (
            "Concurrent Mark Cycle 5.1ms",
            Kind::Concurrent,
            "Concurrent Mark Cycle",
        ),
        (
            "Concurrent Undo Cycle 5.1ms",
            Kind::Concurrent,
            "Concurrent Undo Cycle",
        ),
    ] {
        let event = event(msg);
        assert_eq!((event.kind, event.name.as_str()), (kind, name), "{msg}");
        assert_eq!(event.is_pause(), kind != Kind::Concurrent);
    }
}

#[test]
fn concurrent_phases_are_part_of_their_cycle() {
    let log = log("\
[0.005s][gc] Using G1
[0.1s][gc,marking] GC(1) Concurrent Mark (0.100s, 0.101s) 1.0ms
[0.1s][gc,marking] GC(1) Concurrent Rebuild Remembered Sets and Scrub Regions 1.0ms
[0.1s][gc,marking] GC(1) Concurrent Cleanup for Next Mark 1.0ms
[0.1s][gc] GC(1) Concurrent Mark Cycle 5.1ms
");
    assert_eq!((log.events.len(), log.unrecognized), (1, 0));
}

#[test]
fn unknown_timed_lines_are_counted() {
    let log = log("\
[0.005s][gc] Using G1
[0.1s][gc] GC(1) Pause Quantum 1.0ms
[0.1s][gc] GC(1) Pause Remark 5M->5M 1.0ms
[0.1s][gc] GC(1) Concurrent Daydreaming 1.0ms
[0.1s][gc] GC(1) Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) -0.5ms
[0.1s][gc] GC(1) Finalize Marking 1.0ms
");
    assert_eq!((log.events.len(), log.unrecognized), (0, 4));
}

#[test]
fn evacuation_failure() {
    let old = log("\
[0.005s][gc] Using G1
[0.1s][gc] GC(4) Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms
[0.2s][gc] GC(5) To-space exhausted
[0.2s][gc] GC(5) Pause Young (Concurrent Start) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms
[0.2s][gc] GC(5) Pause Remark 5M->5M(9M) 0.1ms
[0.3s][gc] GC(6) Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms
");
    let failed: Vec<_> = old.events.iter().map(|e| e.evacuation_failure).collect();
    assert_eq!(failed, [None, Some(EvacuationFailure::Space), None, None]);

    for (reason, failure) in [
        ("Evacuation Failure: Allocation", EvacuationFailure::Space),
        ("Evacuation Failure: Pinned", EvacuationFailure::Pinned),
        (
            "Evacuation Failure: Allocation / Pinned",
            EvacuationFailure::Both,
        ),
        ("Evacuation Failure", EvacuationFailure::Space),
    ] {
        let new = event(&format!(
            "Pause Young (Normal) (G1 Evacuation Pause) ({reason}) 9M->3M(64M) 0.5ms"
        ));
        assert_eq!(new.evacuation_failure, Some(failure));
        assert_eq!(new.name, "Pause Young (Normal)");
        assert_eq!(new.cause.as_deref(), Some("G1 Evacuation Pause"));
    }
}

#[test]
fn evacuation_failure_stays_in_its_run() {
    let log = log("\
[0.005s][gc] Using G1
[9.2s][gc] GC(5) To-space exhausted
[0.005s][gc] Using G1
[0.2s][gc] GC(5) Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms
");
    assert_eq!(log.runs, 2);
    assert_eq!(log.events[0].evacuation_failure, None);
}

#[test]
fn safepoint() {
    // JDK 17, then the JDK 25 form with an extra field and suffix.
    let log = log("\
[0.005s][gc] Using G1
[0.1s][safepoint] Safepoint \"G1CollectFull\", Time since last: 5 ns, Reaching safepoint: 21708 ns, At safepoint: 1024667 ns, Total: 1046375 ns
[0.2s][safepoint] Safepoint \"ICBufferFull\", Time since last: 5 ns, Reaching safepoint: 2000 ns, At safepoint: 1271166 ns, Leaving safepoint: 2917 ns, Total: 1276083 ns, Threads: 0 runnable, 10 total
[0.3s][safepoint] Safepoint \"Cut\", Time since last: 5 ns, Reaching safepoint: 20
");
    assert_eq!(log.safepoints.len(), 2);
    close(log.safepoints[0].time.unwrap(), 0.1);
    close(log.safepoints[0].reaching_ms, 0.021708);
    close(log.safepoints[0].total_ms, 1.046375);
    close(log.safepoints[1].reaching_ms, 0.002);
    close(log.safepoints[1].total_ms, 1.276083);
}

#[test]
fn truncated_last_line() {
    let complete = "[0.005s][gc] Using G1\n\
        [0.1s][gc] GC(0) Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms\n";
    let last = "[0.2s][gc] GC(1) Pause Young (Normal) (G1 Evacuation Pause) 8M->3M(64M) 0.5ms";
    for end in 0..last.len() {
        let log = log(&format!("{complete}{}", &last[..end]));
        assert_eq!((log.events.len(), log.unrecognized), (1, 0), "cut at {end}");
    }
    assert_eq!(log(&format!("{complete}{last}")).events.len(), 2);
}

#[test]
fn restarted_jvm_is_second_run() {
    let run = "\
[0.005s][info][gc] Using G1
[0.036s][info][gc] GC(0) Pause Young (Normal) (G1 Evacuation Pause) 23M->3M(128M) 0.975ms
[2.005s][info][gc] GC(1) Pause Young (Normal) (G1 Evacuation Pause) 36M->7M(128M) 1.241ms
";
    let log = log(&run.repeat(2));
    assert_eq!(log.runs, 2);
    let ids: Vec<_> = log.events.iter().map(|e| (e.run, e.gc_id)).collect();
    assert_eq!(
        ids,
        [(1, Some(0)), (1, Some(1)), (2, Some(0)), (2, Some(1))]
    );
    close(log.wall_s.unwrap(), 4.0);
}

#[test]
fn restart_is_found_without_uptime_or_banner() {
    let pause = "GC(0) Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms\n";
    assert_eq!(log(&format!("Using G1\n{pause}").repeat(2)).runs, 2);
    // A rotated file that lost the banner still restarts its uptime.
    assert_eq!(
        log(&format!("[7.0s][gc] {pause}[0.1s][gc] {pause}")).runs,
        2
    );
}

#[test]
fn slightly_out_of_order_lines_stay_in_one_run() {
    let log = log("\
[0.005s][gc] Using G1
[5.002s][gc] GC(1) Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms
[5.001s][gc] GC(0) Concurrent Mark Cycle 5.1ms
");
    assert_eq!(log.runs, 1);
    close(log.wall_s.unwrap(), 4.997);
}

#[test]
fn wall_time_needs_a_clock() {
    let pause = "GC(0) Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms\n";
    let none = log(&format!("Using G1\n{pause}"));
    assert_eq!((none.wall_s, none.events[0].time), (None, None));
    let wall = log(&format!(
        "[2026-12-25T20:56:58.000+0200][gc] Using G1\n[2026-12-25T20:57:08.500+0200][gc] {pause}"
    ));
    close(wall.wall_s.unwrap(), 10.5);
    close(wall.events[0].time.unwrap(), 1_798_225_028.5);
}

#[test]
fn skips_noise_and_invalid_utf8() {
    let mut raw = b"starting\n[main] starting\n[7ms] GET /\n\xff\xfe\x00 junk\n\n".to_vec();
    raw.extend_from_slice(b"[1.005s][info][gc] Using G1\n[9000s] slow request\n");
    raw.extend_from_slice(b"\xc3\x28 [\n[3ms] GET /\nPause for breath\n");
    raw.extend_from_slice(
        b"[1.036s][info][gc] GC(0) Pause Young (Normal) (G1 Evacuation Pause) 23M->3M(128M) 0.975ms\r\n",
    );
    let log = parse(raw.as_slice()).unwrap();
    assert_eq!((log.events.len(), log.runs, log.unrecognized), (1, 1, 0));
}

/// A tagged run with pauses at 10 s and 20 s and `line` between them.
fn tagged_with(line: &str) -> Log {
    log(&format!(
        "\
[0.005s][info][gc] Using G1
[10.0s][info][gc] GC(0) Pause Full (System.gc()) 84M->59M(128M) 1.0ms
{line}
[20.0s][info][gc] GC(1) Pause Full (System.gc()) 84M->59M(128M) 1.0ms
"
    ))
}

#[test]
fn application_lines_do_not_touch_runs_or_events() {
    for line in [
        "[3ms][http] GET /",
        "[9000s][http] GET /",
        "[3ms][info] GET /",
        "[9000s][info][http] GET /",
        "[3ms] GET /",
        "Pause Full 900ms",
        "[12.0s] Pause Full 900ms",
        "Concurrent requests took 5ms",
        "Using Parallel",
        "Using Epsilon",
        "[12.0s] Using Parallel",
        "[12.0s][info] Using G1",
        "[12.0s][http] Using Serial",
        "[GC monitor] 3 checks in [5 secs]",
        "[GC (manual) finished in 3 secs]",
        "cache: [GC (Allocation Failure) 9K->3K(64K), 0.01 secs]",
    ] {
        let log = tagged_with(line);
        assert_eq!(
            (log.runs, log.events.len(), log.unrecognized),
            (1, 2, 0),
            "{line}"
        );
        close(log.wall_s.unwrap(), 19.995);
    }
}

#[test]
fn application_clock_is_ignored_without_decorators_too() {
    for line in ["[3ms] GET /", "[9000s] GET /", "[12.0s] Using Parallel"] {
        let log = log(&format!(
            "\
[0.005s] Using G1
[10.0s] GC(0) Pause Full (System.gc()) 84M->59M(128M) 1.0ms
{line}
[20.0s] GC(1) Pause Full (System.gc()) 84M->59M(128M) 1.0ms
[25.005s] Heap
"
        ));
        assert_eq!((log.runs, log.events.len()), (1, 2), "{line}");
        close(log.wall_s.unwrap(), 25.0);
    }
}

#[test]
fn application_banner_before_the_log_is_ignored() {
    let gc = "[0.1s][gc] GC(0) Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms\n";
    for rest in [format!("[0.005s][gc] Using G1\n{gc}"), gc.to_string()] {
        for line in ["Using Parallel", "Using Epsilon", "[3.0s] Using Serial"] {
            let log = log(&format!("{line}\n{rest}"));
            assert_eq!((log.collector, log.runs), (Collector::G1, 1), "{line}");
        }
    }
    let untagged =
        log("Using Parallel\n[0.005s] Using G1\n[0.105s] GC(0) Pause Remark 5M->5M(9M) 0.1ms\n");
    assert_eq!(untagged.collector, Collector::G1);
    close(untagged.wall_s.unwrap(), 0.1);
}

#[test]
fn restart_with_other_decorators() {
    let first = "\
[0.005s][info][gc] Using G1
[10.0s][info][gc] GC(0) Pause Full (System.gc()) 84M->59M(128M) 1.0ms
[10.0s][info][gc] GC(1) To-space exhausted
";
    let second = "\
[0.2s] GC(0) Pause Full (System.gc()) 84M->59M(128M) 1.0ms
[0.3s] GC(1) Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms
";
    for (banner, wall) in [("[0.005s] Using G1\n", 10.29), ("", 10.096)] {
        let log = log(&format!("{first}{banner}{second}"));
        let runs: Vec<_> = log.events.iter().map(|e| e.run).collect();
        assert_eq!((log.runs, runs.as_slice()), (2, [1, 2, 2].as_slice()));
        assert!(log.events.iter().all(|e| e.evacuation_failure.is_none()));
        close(log.wall_s.unwrap(), wall);
    }
}

#[test]
fn short_runs_are_split_by_their_banner() {
    // Steps back by less than the tolerance; JDK 25 logs a line before the banner.
    let run = "\
[0.006s][info][gc,init] CardTable entry size: 512
[0.006s][info][gc] Using G1
[0.036s][info][gc] GC(0) Pause Young (Normal) (G1 Evacuation Pause) 23M->3M(128M) 0.975ms
";
    assert_eq!(log(&run.repeat(3)).runs, 3);
}

#[test]
fn unparsed_duration_before_the_collector_is_known() {
    let log = log("\
[0.1s][gc] GC(1) Pause Full (System.gc()) 9M->3M(64M) -0.5ms
[0.2s][gc] GC(2) Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms
");
    assert_eq!((log.events.len(), log.unrecognized), (1, 1));
}

#[test]
fn jdk8_output_before_or_after_a_g1_run_is_rejected() {
    let g1 = "\
[0.005s][info][gc] Using G1
[0.1s][info][gc] GC(0) Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms
";
    for legacy in [
        "2.1: [GC pause (G1 Evacuation Pause) (young), 0.01 secs]",
        "2.1: [GC pause (G1 Evacuation Pause) (young) 2.1: [G1Ergonomics (CSet Construction) start",
        "2026-12-25T20:56:58.605+0200: 2.1: [Full GC (System.gc()) 10M->5M(20M), 0.01 secs]",
        "[GC (Allocation Failure)  512K->400K(2048K), 0.0012 secs]",
        "2.1: [GC (Allocation Failure) [PSYoungGen: 5K->3K(9K)] 5K->3K(9K), 0.01 secs] [Times: user=0.01 sys=0.00, real=0.00 secs] ",
    ] {
        for text in [format!("{legacy}\n{g1}"), format!("{g1}{legacy}\n")] {
            assert!(
                matches!(parse(text.as_bytes()), Err(Error::LegacyFormat)),
                "{text}"
            );
        }
    }
}

#[test]
fn rotated_file_without_banner() {
    let log = log("\
[7.0s][gc] GC(8) Pause Full (System.gc()) 84M->59M(128M) 1.912ms
[7.1s][gc] GC(9) Pause Remark 5M->5M(9M) 0.1ms
[7.2s][gc] GC(10) Pause Young (Normal) (G1 Evacuation Pause) 9M->3M(64M) 0.5ms
");
    assert_eq!(log.collector, Collector::G1);
    let ids: Vec<_> = log.events.iter().map(|e| e.gc_id).collect();
    assert_eq!(ids, [Some(8), Some(9), Some(10)]);
}

#[test]
fn rejects() {
    let fail = |text: &str| parse(text.as_bytes()).unwrap_err();
    assert!(matches!(fail(""), Error::Empty));
    assert!(matches!(fail("\n \n"), Error::Empty));
    assert!(matches!(
        fail("2.1: [GC pause (G1 Evacuation Pause) (young), 0.01 secs]"),
        Error::LegacyFormat
    ));
    assert!(matches!(
        fail("2.1: [Full GC (System.gc()) 10M->5M(20M), 0.01 secs]"),
        Error::LegacyFormat
    ));
    assert!(matches!(fail("hello"), Error::NotGcLog));
    let epsilon = fail("[0.005s][info][gc] Using Epsilon");
    assert!(matches!(epsilon, Error::UnsupportedCollector(_)));
    assert_eq!(
        epsilon.to_string(),
        "unsupported collector: Epsilon, which never collects, so there is nothing to analyze"
    );
    let cms = fail("[0.005s][info][gc] Using Concurrent Mark Sweep");
    assert_eq!(
        cms.to_string(),
        "unsupported collector: Concurrent Mark Sweep"
    );
    // Real pauses, but nothing says which collector made them.
    assert!(matches!(
        fail("[7.0s][gc] GC(8) Pause Full (System.gc()) 84M->59M(128M) 1.912ms"),
        Error::UnknownCollector
    ));
    // Restarted with another collector: reading on would mix the two.
    assert!(matches!(
        fail("[0.1s][gc] Using G1\n[0.1s][gc] Using Serial"),
        Error::UnsupportedCollector(_)
    ));
}

#[test]
fn fixtures_match_independent_count() {
    for name in FIXTURES {
        let raw = std::fs::read_to_string(fixture(name)).unwrap();
        let expected = raw
            .lines()
            .filter(|l| l.ends_with("ms"))
            .filter(|l| {
                l.split_once("] GC(")
                    .and_then(|(_, rest)| rest.split_once(") "))
                    .is_some_and(|(id, msg)| {
                        id.bytes().all(|b| b.is_ascii_digit()) && msg.starts_with("Pause ")
                    })
            })
            .count();
        let failures = raw.matches("To-space exhausted").count()
            + raw.matches("(Evacuation Failure: ").count();
        let log = parse(raw.as_bytes()).unwrap();
        assert!(expected > 50, "{name}");
        assert_eq!(
            log.events.iter().filter(|e| e.is_pause()).count(),
            expected,
            "{name}"
        );
        assert_eq!(
            log.events
                .iter()
                .filter(|e| e.evacuation_failure.is_some())
                .count(),
            failures,
            "{name}"
        );
        // Counted in the files with grep.
        let known = match name {
            "g1.log" | "g1_basic.log" => 0,
            "g1_stress.log" | "g1_jdk25.log" => 2,
            "g1_stress_jdk25.log" => 10,
            _ => panic!("count the evacuation failures of {name}"),
        };
        assert_eq!(failures, known, "{name}");
        assert_eq!((log.runs, log.unrecognized), (1, 0), "{name}");
        assert_eq!(
            log.safepoints.len(),
            raw.matches("Reaching safepoint: ").count(),
            "{name}"
        );
    }
}

#[test]
fn gzip_equals_plain() {
    let dir = tempfile::tempdir().unwrap();
    // The name does not give it away: only the content counts.
    let gz = dir.path().join("gc.log.0");
    let mut file = std::fs::File::create(&gz).unwrap();
    let plain = std::fs::read(fixture("g1.log")).unwrap();
    // Two gzip members, as `cat a.gz b.gz` makes.
    for part in [&plain[..50_000], &plain[50_000..]] {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(part).unwrap();
        file.write_all(&encoder.finish().unwrap()).unwrap();
    }
    assert_eq!(
        parse_files(&[gz]).unwrap(),
        parse_files(&[fixture("g1.log")]).unwrap()
    );
}

#[test]
fn rotated_files_are_one_log() {
    let dir = tempfile::tempdir().unwrap();
    let whole = std::fs::read_to_string(fixture("g1.log")).unwrap();
    // Not in the middle, where the fixture itself leaves out lines.
    let cut = whole[..whole.len() / 3].rfind('\n').unwrap() + 1;
    let paths = [dir.path().join("gc.log.0"), dir.path().join("gc.log")];
    std::fs::write(&paths[0], &whole[..cut]).unwrap();
    std::fs::write(&paths[1], &whole[cut..]).unwrap();
    assert_eq!(parse_files(&paths).unwrap(), log(&whole));
}

#[test]
fn missing_file_is_named() {
    let error = parse_files(&[PathBuf::from("no/such.log")]).unwrap_err();
    assert!(matches!(error, Error::Io(_)));
    assert!(error.to_string().contains("such.log"), "{error}");
}

/// `make-fixtures.sh` joins the head and the tail of a run, and cuts only between collections.
#[test]
fn fixtures_have_whole_pauses() {
    for name in FIXTURES {
        let log = parse_files(&[fixture(name)]).unwrap();
        assert_eq!(
            (&log.unfinished[..], log.unread_pauses),
            (&[][..], 0),
            "{name}"
        );
    }
}

/// The run, number, name and place of the pauses that started and have no end.
fn unfinished(log: &Log) -> Vec<(u32, u64, &str, bool)> {
    log.unfinished
        .iter()
        .map(|u| (u.run, u.count, u.name, u.at_end))
        .collect()
}

#[test]
fn a_start_without_an_end_is_an_unfinished_pause() {
    let start = |id: u64, pause: &str| format!("[{id}.000s][info][gc,start] GC({id}) {pause}\n");
    let end = |id: u64, pause: &str| {
        format!("[{id}.500s][info][gc] GC({id}) {pause} 60M->6M(64M) 1.0ms\n")
    };
    let full = "Pause Full (G1 Compaction Pause)";
    let young = "Pause Young (Normal) (G1 Evacuation Pause)";
    let parsed =
        |lines: &[String]| log(&format!("[0.000s][info][gc] Using G1\n{}", lines.concat()));

    let got = parsed(&[start(1, young), end(1, young), start(2, full)]);
    assert_eq!(unfinished(&got), [(1, 1, "Pause Full", true)]);
    // Two that never ended, one of them in the middle.
    let got = parsed(&[start(1, full), end(2, young), start(3, young)]);
    assert_eq!(unfinished(&got), [(1, 2, "Pause Young", true)]);
    let got = parsed(&[start(1, full), end(2, young)]);
    assert_eq!(unfinished(&got), [(1, 1, "Pause Full", false)]);
    // An end without a start is normal: a rotated file, or `-Xlog:gc`.
    let got = parsed(&[end(1, young), end(2, full)]);
    assert_eq!(unfinished(&got), []);
    // A line that is cut before it tells which pause.
    let got = parsed(&[end(1, young), "[2.000s][info][gc] GC(2) Pau".to_string()]);
    assert_eq!(unfinished(&got), [(1, 1, "a pause", true)]);
    let got = parsed(&[
        end(1, young),
        "[2.000s][info][gc] GC(2) Concurrent Ma".to_string(),
    ]);
    assert_eq!(unfinished(&got), []);
}

#[test]
fn unread_pauses_are_told_from_other_unread_lines() {
    let text = "\
[0.000s][gc] Using G1
[1.000s][gc] GC(0) Pause Mystery 9.0ms
[2.000s][gc] GC(1) Pause Full 9,0x ms
[3.000s][gc] GC(2) Concurrent Mystery 9.0ms
";
    let log = log(text);
    assert_eq!((log.unrecognized, log.unread_pauses), (3, 2));
    assert_eq!(unfinished(&log), []);
}

#[test]
fn a_log_knows_whether_it_may_have_had_gc() {
    let may_have_gc = |line| log(&format!("[0.000s][gc] Using G1\n{line}")).may_have_gc;
    assert!(!may_have_gc("[0.001s][gc,init] Version: 17\n"));
    assert!(may_have_gc(
        "[1.000s][gc,heap] GC(0) Eden regions: 1->0(2)\n"
    ));
    assert!(may_have_gc("[1.000s][gc] GC(0"));
}

#[test]
fn a_pause_with_the_same_id_and_another_name_does_not_end_one() {
    let start = "[1.000s][gc,start] GC(1) Pause Young (Concurrent Start) (G1 Humongous Allocation)";
    let remark = "[2.000s][gc] GC(1) Pause Remark 60M->60M(64M) 1.0ms";
    let remark_start = "[2.000s][gc,start] GC(1) Pause Remark";
    for lines in [vec![start, remark_start, remark], vec![start, remark]] {
        let got = log(&format!("[0.000s][gc] Using G1\n{}\n", lines.join("\n")));
        assert_eq!(
            unfinished(&got),
            [(1, 1, "Pause Young", false)],
            "{lines:?}"
        );
    }
}

#[test]
fn a_start_line_cut_before_the_name_is_an_unfinished_pause() {
    for end in ["", "G", "GC", "GC(", "GC(12", "GC(12)", "GC(12) Pau"] {
        let got = log(&format!(
            "[0.000s][gc] Using G1\n[1.000s][info][gc,start   ] {end}"
        ));
        assert_eq!(unfinished(&got), [(1, 1, "a pause", true)], "{end:?}");
        assert!(got.may_have_gc);
    }
    // With its line end, or without the start tag, nothing says that a pause began.
    for line in [
        "[1.000s][gc,start] \n",
        "[1.000s][gc,heap] GC(1",
        "[1.000s][gc,start] Hello",
    ] {
        let got = log(&format!("[0.000s][gc] Using G1\n{line}"));
        assert_eq!(unfinished(&got), [], "{line:?}");
    }
}

#[test]
fn refinement_statistics_are_not_unread_work() {
    let got = log(
        "[0.000s][gc] Using G1\n[1.000s][debug][gc,ergo,refine] GC(0) Concurrent \
                   refinement times: Logged Cards Scan time goal: 10.00ms HCC time: 0.00ms\n",
    );
    assert_eq!((got.unrecognized, got.unread_pauses), (0, 0));
}
