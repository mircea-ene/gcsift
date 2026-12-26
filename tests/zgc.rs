use std::fs;
use std::path::{Path, PathBuf};

use gcsift::check::{Limits, Verdict, check, lines};
use gcsift::compare::{Delta, compare, failures};
use gcsift::findings::{Finding, Severity, find};
use gcsift::model::{Collector, Event, Heap, Kind, Log};
use gcsift::parse::{parse, parse_files};
use gcsift::report;
use gcsift::stats::{Summary, summarize};

const BANNER: &str = "[0.006s][info][gc] Using The Z Garbage Collector\n";

const FIXTURES: [&str; 2] = ["zgc.log", "zgc_generational.log"];

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn log(text: &str) -> Log {
    parse(text.as_bytes()).expect("log should parse")
}

fn zgc(text: &str) -> Log {
    log(&format!("{BANNER}{text}"))
}

fn summary(text: &str) -> Summary {
    summarize(&zgc(text))
}

fn findings(text: &str) -> Vec<Finding> {
    let log = zgc(text);
    find(&log, &summarize(&log))
}

fn text_report(text: &str) -> String {
    let log = zgc(text);
    let s = summarize(&log);
    report::text(&s, &find(&log, &s))
}

/// The value of a row of the summary, on one line.
fn row(report: &str, label: &str) -> String {
    let mut lines = report.lines().skip_while(|l| !l.contains(label));
    let first = lines.next().unwrap_or_else(|| panic!("{label}: {report}"));
    let mut value = first.replacen(label, "", 1).trim().to_string();
    for more in lines.take_while(|l| l.starts_with(&" ".repeat(20))) {
        value = format!("{value} {}", more.trim());
    }
    value
}

fn pauses(log: &Log) -> Vec<(u64, &str, f64)> {
    let pauses = log.events.iter().filter(|e| e.is_pause());
    pauses
        .map(|e| (e.gc_id.unwrap(), e.name.as_str(), e.duration_ms))
        .collect()
}

#[track_caller]
fn close(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
}

#[test]
fn pauses_of_all_generations_are_events() {
    let log = zgc("\
[0.100s][info][gc,phases] GC(0) Pause Mark Start 0.008ms
[0.200s][info][gc,phases] GC(1) Y: Pause Mark Start 0.009ms
[0.300s][info][gc,phases] GC(1) Y: Pause Mark Start (Major) 0.021ms
[0.400s][info][gc,phases] GC(2) y: Pause Mark End 0.012ms
[0.500s][info][gc,phases] GC(1) O: Pause Relocate Start 0.005ms
");
    assert_eq!(log.collector, Collector::Zgc);
    assert_eq!(
        pauses(&log),
        [
            (0, "Pause Mark Start", 0.008),
            (1, "Pause Mark Start", 0.009),
            (1, "Pause Mark Start (Major)", 0.021),
            (2, "Pause Mark End", 0.012),
            (1, "Pause Relocate Start", 0.005),
        ]
    );
    for e in &log.events {
        assert_eq!((e.kind, &e.cause, e.heap), (Kind::OtherPause, &None, None));
    }
    assert_eq!(log.events[0].time, Some(0.1));
    assert_eq!((log.runs, log.unrecognized), (1, 0));
    assert!(log.unfinished.is_empty());
}

#[test]
fn collections_run_beside_the_application() {
    let log = zgc("\
[0.100s][info][gc,start] GC(0) Garbage Collection (Allocation Stall)
[0.110s][info][gc] GC(0) Garbage Collection (Allocation Stall) 256M(100%)->90M(35%)
[0.200s][info][gc] GC(1) Minor Collection (Allocation Rate)
[0.202s][info][gc] GC(1) Minor Collection (Allocation Rate) 132M(52%)->0M(0%) 0.002s
[0.300s][info][gc] GC(2) Major Collection (System.gc())
[0.301s][info][gc,phases] GC(2) O: Old Generation 140M(55%)->162M(63%) 0.004s
[0.301s][info][gc] GC(2) Major Collection (System.gc()) 3G(88%)->4M(2%) 1.001s
");
    let of = |e: &Event| {
        assert_eq!(e.kind, Kind::Concurrent);
        let heap = e.heap.unwrap();
        assert_eq!(heap.total_kb, None);
        (
            e.name.clone(),
            e.cause.clone().unwrap(),
            heap.before_kb >> 10,
            heap.after_kb >> 10,
            e.duration_ms.round(),
        )
    };
    let cycle = |name: &str, cause: &str, before, after, ms| {
        (name.to_string(), cause.to_string(), before, after, ms)
    };
    let got: Vec<_> = log.events.iter().map(of).collect();
    assert_eq!(
        got,
        [
            cycle("Garbage Collection", "Allocation Stall", 256, 90, 0.0),
            cycle("Minor Collection", "Allocation Rate", 132, 0, 2.0),
            cycle("Major Collection", "System.gc()", 3072, 4, 1001.0),
        ]
    );
    let s = summarize(&log);
    assert_eq!((s.pauses, s.full_gcs), (None, 0));
    assert_eq!(s.throughput_pct, None);
    assert_eq!(log.unrecognized, 0);
}

#[test]
fn stalls_of_application_threads_are_counted_apart_from_pauses() {
    let text = "\
[1.000s][info][gc,phases] GC(0) Pause Mark Start 0.010ms
[1.100s][info][gc          ] Allocation Stall (main) 10.921ms
[1.200s][info][gc          ] Allocation Stall (pool (3) x) 2000.000ms
[1.300s][info][gc          ] Relocation Stall (main) 0.200ms
[1.300s][info][gc          ] Relocation Stall (VM Thread) 7000.200ms
[1.400s][info][gc          ] GC(0) y: Relocation Stall (ZWorkerYoung#0) 9000.006ms
[1.400s][info][gc          ] GC(0) Relocation Stall (ZWorker#0) 9000.006ms
[1.400s][info][gc,alloc    ] GC(0) y: Allocation Stalls:          0                1                0                0
[1.400s][info][gc,stats    ]      Critical: Allocation Stall              0 / 0         0 / 0         ops/s
[1.400s][info][app         ] Allocation Stall (main) 9999.000ms
Allocation Stall (main) 9999.000ms
[2.000s][info][gc] GC(0) Garbage Collection (Warmup) 9M(1%)->2M(1%)
";
    let log = zgc(text);
    assert_eq!(log.stalls.count(), 3);
    assert_eq!(log.stalls.allocation.count, 2);
    close(log.stalls.allocation.total_ms, 2010.921);
    close(log.stalls.allocation.max_ms, 2000.0);
    assert_eq!(log.stalls.relocation.count, 1);
    close(log.stalls.relocation.max_ms, 0.2);
    assert_eq!((log.stalls.unread, log.unrecognized), (0, 0));
    let s = summarize(&log);
    assert_eq!(s.pauses.unwrap().count, 1);
    assert!(s.throughput_pct.unwrap() > 99.99);
    assert_eq!(s.stalls, Some(3));
}

#[test]
fn stalls_of_logs_without_tags_count_too() {
    for decorators in ["[1.0s] ", ""] {
        let log = log(&format!(
            "{decorators}Using The Z Garbage Collector\n\
             {decorators}GC(0) Pause Mark Start 0.010ms\n\
             {decorators}Allocation Stall (main) 10.000ms\n"
        ));
        assert_eq!(log.stalls.count(), 1, "{decorators:?}");
    }
    // Before any line that names the collector.
    let log = log("[1.0s] Allocation Stall (main) 10.000ms\n[1.1s] GC(7) Pause Mark End 0.010ms\n");
    assert_eq!(log.stalls.count(), 1);
}

#[test]
fn a_stall_that_cannot_be_read_fails_limits() {
    let start = "[1.000s][info][gc,phases] GC(0) Pause Mark Start 0.010ms\n";
    let limits = Limits {
        max_pause_ms: Some(1e9),
        ..Limits::default()
    };
    for stall in [
        "[1.1s][info][gc] Alloc",
        "[1.1s][info][gc] Relocation Stall (ma",
        "[1.1s][info][gc] Allocation Stall (main) 10.9",
        "[1.1s][info][gc] Allocation Stall (main) many ms\n",
    ] {
        let s = summary(&format!("{start}{stall}"));
        assert_eq!((s.unread_stalls, s.unrecognized), (1, 1), "{stall}");
        let verdicts = check(&s, &limits);
        assert!(verdicts.iter().any(|v| !v.pass), "{stall}");
        assert!(lines(&verdicts).contains("a stall that could not be read"));
    }
}

#[test]
fn details_and_statistics_are_not_events() {
    let log = zgc("\
[0.100s][debug][gc,phases,start] GC(0) Y: Pause Mark Start (Major)
[0.100s][info ][gc,phases] GC(0) Y: Pause Mark Start (Major) 0.021ms
[0.101s][debug][gc,phases,start] GC(0) Y: Concurrent Mark
[0.101s][trace][gc,phases] GC(0) Y: Concurrent Mark Root Uncolored (ZWorkerYoung#1) 9.021ms
[0.101s][info ][gc,phases] GC(0) Y: Concurrent Something New 9.021ms
[0.101s][debug][gc,phases] GC(0) O: Trigger cleanups 1.021ms
[0.101s][info ][gc,phases] GC(0) Concurrent Process Non-Strong References 1.021ms
[0.102s][debug][gc,remset] GC(0) y: Remset forwarding retained: 0.000ms count: 0 ZWorkerYoung#1
[0.102s][info ][gc,marking] GC(0) Mark Stack Usage: 32M
[0.102s][info ][gc,stats]       Young Pause: Pause Mark Start (Major)    0.019 / 0.022    ms
[0.102s][info ][gc] GC(0) Major Collection (Warmup) Aborted
");
    assert_eq!(pauses(&log), [(0, "Pause Mark Start (Major)", 0.021)]);
    assert_eq!((log.events.len(), log.unrecognized), (1, 0));
    assert!(log.unfinished.is_empty());
    assert_eq!(log.stalls.count(), 0);
}

#[test]
fn unknown_pauses_are_unread() {
    for pause in ["Pause Mystery 1.000ms", "y: Pause Mark Start 1.x00ms"] {
        let log = zgc(&format!("[0.1s][info][gc,phases] GC(0) {pause}\n"));
        assert_eq!((log.unrecognized, log.unread_pauses), (1, 1), "{pause}");
    }
}

#[test]
fn a_jvm_killed_in_a_logged_pause_has_an_unfinished_one() {
    let cases = [
        (
            "[0.1s][debug][gc,phases,start] GC(0) y: Pause Mark End\n",
            true,
        ),
        ("[0.1s][info][gc,phases] GC(0) y: Pause Mark End 0.0", true),
        ("[0.1s][info][gc,phases   ] GC(0) y: Pa", true),
        // What follows may have been a pause, which has no start line at this level.
        ("[0.1s][info][gc,phases   ] GC(0) y:", true),
        ("[0.1s][info][gc,phases   ] GC(0)", true),
        ("[0.1s][info][gc,phases   ] GC(", true),
        ("[0.1s][info][gc,phases   ] GC(0) y: Concurrent Ma", false),
        (
            "[0.1s][info][gc,phases   ] GC(0) y: Concurrent Mark 0.1ms\n",
            false,
        ),
        ("[0.1s][info][gc,heap     ] GC(0) y: ", false),
    ];
    for (line, is_unfinished) in cases {
        let log = zgc(line);
        let expected = u64::from(is_unfinished);
        let count: u64 = log.unfinished.iter().map(|u| u.count).sum();
        assert_eq!(count, expected, "{line}");
    }
    let open = zgc(cases[0].0);
    assert!(open.warnings[0].starts_with("Pause Mark End started"));
}

#[test]
fn the_collector_is_recognized_without_its_banner() {
    for line in [
        "GC(7) Garbage Collection (Warmup) 26M(10%)->20M(8%)",
        "GC(7) Minor Collection (Allocation Rate)",
        "GC(7) Major Collection (Warmup)",
        "GC(7) Pause Relocate Start 0.005ms",
        "GC(7) O: Concurrent Mark 1.005ms",
        "Allocation Stall (main) 1.005ms",
    ] {
        let log = log(&format!("[7.0s][info][gc,phases] {line}\n"));
        assert_eq!(log.collector, Collector::Zgc, "{line}");
    }
    let quoted = "[7.0s][info][gc] Using G1\nAllocation Stall (main) 1.0ms\n";
    assert_eq!(log(quoted).collector, Collector::G1);
    assert_eq!(log(quoted).stalls.count(), 0);
}

#[test]
fn the_maximum_heap_is_that_of_each_run() {
    let init = |at: u32, max: &str| {
        format!(
            "[2026-12-26T10:00:{at:02}.000+0000][info][gc,init] Max Capacity: {max}\n\
             [2026-12-26T10:00:{at:02}.000+0000][info][gc,init] Soft Max Capacity: 1M\n\
             [2026-12-26T10:00:{at:02}.000+0000][info][gc] Using The Z Garbage Collector\n"
        )
    };
    let cycle = |at: u32, max: &str| {
        format!(
            "[2026-12-26T10:00:{at:02}.000+0000][info][gc,heap] GC(0) Max Capacity: {max}(100%)\n\
             [2026-12-26T10:00:{at:02}.000+0000][info][gc] GC(0) Garbage Collection (Warmup) 26M(10%)->20M(8%)\n"
        )
    };
    let text = [
        init(1, "256M"),
        cycle(2, "256M"),
        init(20, "1G"),
        cycle(21, "1G"),
    ]
    .concat();
    let log = log(&text);
    assert_eq!(log.runs, 2);
    assert_eq!(log.max_heap_kb, [Some(256 << 10), Some(1 << 20)]);
}

/// The tables of a cycle on JDK 17.
fn tables(at: u32, start: u32, allocated: u32, end: u32) -> String {
    let id = at - 1;
    let heap = format!("[{at}.000s][info][gc,heap     ] GC({id})");
    format!(
        "{heap}                Mark Start          Mark End        Relocate Start      Relocate End           High               Low\n\
         {heap}      Used:      {start}M (100%)        256M (100%)        256M (100%)         {end}M (38%)         256M (100%)         98M (38%)\n\
         {heap} Allocated:         -                 0M (0%)            2M (1%)           {allocated}M (14%)            -                  -\n\
         [{at}.000s][info][gc,phases] GC({id}) Pause Relocate Start 0.010ms\n\
         [{at}.000s][info][gc] GC({id}) Garbage Collection (Warmup) {start}M(9%)->{end}M(9%)\n"
    )
}

#[test]
fn allocation_during_a_cycle_counts() {
    // 36 MB in the first cycle, 102 MB to the second one and 40 MB in it.
    let s = summary(&(tables(1, 200, 36, 98) + &tables(2, 200, 40, 90)));
    let wall_s = s.wall_s.unwrap();
    close(s.alloc_mb_per_s.unwrap(), (36.0 + 102.0 + 40.0) / wall_s);
}

#[test]
fn there_is_no_allocation_rate_without_all_tables() {
    let basic = "[3.000s][info][gc] GC(2) Garbage Collection (Warmup) 200M(9%)->98M(9%)\n";
    let one = tables(1, 200, 36, 98);
    let two = one.clone() + &tables(2, 200, 40, 90);
    for text in [one, two + basic] {
        let s = summary(&text);
        assert!(s.throughput_pct.is_some());
        assert_eq!(s.alloc_mb_per_s, None);
    }
    let basic = "\
[1.000s][info][gc] GC(0) Garbage Collection (Warmup) 200M(9%)->98M(9%)
[2.000s][info][gc] GC(1) Garbage Collection (Warmup) 200M(9%)->98M(9%)
";
    assert_eq!(summary(basic).alloc_mb_per_s, None);
    let with_pauses = format!("{basic}[2.0s][info][gc,phases] GC(1) Pause Mark Start 0.010ms\n");
    let rate = row(&text_report(&with_pauses), "Allocation rate");
    assert!(
        rate.starts_with("not available") && rate.contains("-Xlog:gc*"),
        "{rate}"
    );
}

#[test]
fn allocation_is_that_of_the_young_generation() {
    let young = |at: u32, id: u32, part: &str, start: u32, allocated: u32, end: u32| {
        let heap = format!("[{at}.000s][info][gc,heap     ] GC({id}) {part}:");
        format!(
            "{heap} Heap Statistics:\n\
             {heap}      Used:       999M (90%)         999M (92%)         999M (92%)         999M (92%)         999M (92%)         999M (87%)\n\
             {heap} Young Generation Statistics:\n\
             {heap}      Used:       {start}M (90%)         236M (92%)         236M (92%)         {end}M (92%)\n\
             {heap} Allocated:         -                 0M (0%)            2M (1%)           {allocated}M (14%)\n"
        )
    };
    let old = "\
[3.000s][info][gc,heap     ] GC(1) O: Old Generation Statistics:
[3.000s][info][gc,heap     ] GC(1) O:      Used:       7M (90%)         7M (92%)         7M (92%)         7M (92%)
[3.000s][info][gc,heap     ] GC(1) O: Allocated:         -                 0M (0%)            2M (1%)           800M (14%)
";
    let text = [
        young(1, 0, "y", 60, 5, 20),
        "[1.000s][info][gc] GC(0) Minor Collection (Warmup) 260M(9%)->98M(9%) 0.001s\n".into(),
        // The young part of a major collection, and a minor one that ends before it does.
        young(2, 1, "Y", 50, 7, 10),
        young(3, 2, "y", 30, 3, 10),
        "[3.000s][info][gc] GC(2) Minor Collection (Warmup) 260M(9%)->98M(9%) 0.001s\n".into(),
        old.into(),
        "[4.000s][info][gc] GC(1) Major Collection (Warmup) 260M(9%)->98M(9%) 0.001s\n".into(),
        "[4.006s][info][gc,phases] GC(1) O: Pause Relocate Start 0.001ms\n".into(),
    ]
    .concat();
    let s = summary(&text);
    // 4 seconds from the banner on.
    close(s.wall_s.unwrap(), 4.0);
    close(
        s.alloc_mb_per_s.unwrap(),
        (5.0 + 30.0 + 7.0 + 20.0 + 3.0) / 4.0,
    );
}

#[test]
fn fixtures_match_independent_count() {
    for name in FIXTURES {
        let raw = fs::read_to_string(fixture(name)).unwrap();
        assert!(raw.len() <= 122_880, "{name}");
        let ms = |line: &str| -> f64 {
            let (_, number) = line.strip_suffix("ms").unwrap().rsplit_once(' ').unwrap();
            number.parse().unwrap()
        };
        // The statistics at exit have a space before the unit.
        let lengths = |of: &str| -> Vec<f64> {
            let timed = raw
                .lines()
                .filter(|l| l.ends_with("ms") && !l.ends_with(" ms") && l.contains(of));
            timed.map(ms).collect()
        };
        let expected = lengths(" Pause ");
        let log = parse_files(&[fixture(name)]).unwrap();
        let s = summarize(&log);
        let stats = s.pauses.unwrap();
        assert!(expected.len() >= 30, "{name}: {}", expected.len());
        assert_eq!(stats.count, expected.len(), "{name}");
        close(stats.total_ms, expected.iter().sum());
        close(stats.max_ms, expected.iter().copied().fold(0.0, f64::max));

        let stalls = lengths("] Allocation Stall (");
        assert!(!stalls.is_empty(), "{name}");
        assert_eq!(log.stalls.allocation.count, stalls.len() as u64, "{name}");
        close(log.stalls.allocation.total_ms, stalls.iter().sum());
        let relocation = lengths("] Relocation Stall (");
        assert_eq!(log.stalls.relocation.count, relocation.len() as u64);

        let cycles = raw
            .lines()
            .filter(|l| l.contains("Collection (") && l.contains("%)->"));
        let events = log.events.iter().filter(|e| !e.is_pause());
        assert_eq!(events.count(), cycles.count(), "{name}");
        assert_eq!((log.collector, log.runs), (Collector::Zgc, 1), "{name}");
        assert_eq!((log.unrecognized, log.unfinished.len()), (0, 0), "{name}");
        assert_eq!(log.warnings, Vec::<String>::new(), "{name}");
        assert_eq!(log.max_heap_kb, [Some(128 << 10)], "{name}");
        assert!(s.alloc_mb_per_s.is_some(), "{name}");
        let safepoints = raw.matches("Reaching safepoint: ").count();
        assert_eq!(log.safepoints.len(), safepoints, "{name}");
        // The cut in the middle leaves whole cycles.
        let starts = raw
            .lines()
            .filter(|l| l.contains("Collection (") && !l.contains("->"));
        assert_eq!(
            starts.count(),
            log.events.iter().filter(|e| !e.is_pause()).count(),
            "{name}"
        );
    }
}

/// Without its decorators from the first up to `tail`.
fn strip(raw: &str, keep: &[usize]) -> String {
    let mut out = String::new();
    for l in raw.lines() {
        let fields: Vec<&str> = l.splitn(5, ']').collect();
        for &at in keep {
            out.push_str(fields[at]);
            out.push(']');
        }
        out.push_str(fields[4]);
        out.push('\n');
    }
    out
}

#[test]
fn overlapping_cycles_are_one_run_with_any_decorators() {
    for name in FIXTURES {
        let raw = fs::read_to_string(fixture(name)).unwrap();
        let whole = log(&raw);
        // Time, uptime, level and tags.
        for keep in [
            &[0, 1, 2, 3][..],
            &[1, 2, 3],
            &[0, 2, 3],
            &[2, 3],
            &[1],
            &[0],
            &[],
        ] {
            let log = log(&strip(&raw, keep));
            assert_eq!((log.runs, log.mixed), (1, false), "{name} {keep:?}");
            assert!(!log.times_unclear, "{name} {keep:?}");
            assert_eq!(log.warnings, Vec::<String>::new(), "{name} {keep:?}");
            assert_eq!(log.events.len(), whole.events.len(), "{name} {keep:?}");
            assert_eq!(log.stalls, whole.stalls, "{name} {keep:?}");
        }
        for keep in [&[0, 1, 2, 3][..], &[1, 2, 3], &[0, 2, 3]] {
            let twice = strip(&raw, keep).repeat(2);
            assert_eq!(log(&twice).runs, 2, "{name} {keep:?}");
        }
    }
}

#[test]
fn a_file_boundary_anywhere_keeps_one_run() {
    let dir = tempfile::tempdir().unwrap();
    let raw = fs::read_to_string(fixture("zgc_generational.log")).unwrap();
    let whole = log(&raw);
    let lines: Vec<&str> = raw.split_inclusive('\n').collect();
    let [first, second] = ["gc.log.0", "gc.log"].map(|name| dir.path().join(name));
    for at in (30..lines.len()).step_by(17) {
        fs::write(&first, lines[..at].concat()).unwrap();
        fs::write(&second, lines[at..].concat()).unwrap();
        let log = parse_files(&[second.clone(), first.clone()]).unwrap();
        assert_eq!((log.runs, log.mixed), (1, false), "{at}");
        assert_eq!(log.events.len(), whole.events.len(), "{at}");
        // The files were sorted, and the fixture lacks its middle.
        let expected = |w: &&String| w.contains("time order") || w.contains("ids jump from 4 ");
        assert!(log.warnings.iter().all(|w| expected(&w)), "{at}");
        assert!(!log.times_unclear, "{at}");
    }
}

/// The lines of a JVM that started at `start`, each with its time of day in seconds.
fn jvm(start: f64, cycles: u32, is_generational: bool, clocks: &str) -> Vec<(f64, String)> {
    let mut lines = Vec::new();
    let mut add = |up: f64, message: String| {
        let at = start + up;
        let stamp = match clocks {
            "uptime" => format!("[{up:.3}s]"),
            "wall" => format!("[2026-12-26T10:00:{at:06.3}+0000]"),
            _ => String::new(),
        };
        lines.push((at, format!("{stamp}[info][gc] {message}\n")));
    };
    add(0.006, "Using The Z Garbage Collector".into());
    for id in 0..cycles {
        let up = 0.1 + f64::from(id);
        if is_generational {
            add(up, format!("GC({id}) Minor Collection (Allocation Rate)"));
        }
        add(up + 0.01, format!("GC({id}) Pause Mark Start 0.010ms"));
        let end = if is_generational {
            "Minor Collection (Allocation Rate) 132M(52%)->64M(25%) 0.002s"
        } else {
            "Garbage Collection (Allocation Rate) 132M(52%)->64M(25%)"
        };
        add(up + 0.02, format!("GC({id}) {end}"));
    }
    lines
}

#[test]
fn interleaved_jvms_are_a_mix() {
    for is_generational in [false, true] {
        for clocks in ["uptime", "wall", ""] {
            let mut lines = jvm(0.0, 12, is_generational, clocks);
            lines.extend(jvm(3.5, 12, is_generational, clocks));
            lines.sort_by(|a, b| a.0.total_cmp(&b.0));
            let text: String = lines.into_iter().map(|(_, line)| line).collect();
            let log = log(&text);
            assert!(log.mixed, "{is_generational} {clocks}");
            assert_eq!(pauses(&log).len(), 24);
            assert_eq!(summarize(&log).throughput_pct, None);
            // A restarted JVM is none.
            let one: String = jvm(0.0, 12, is_generational, clocks)
                .into_iter()
                .chain(jvm(20.0, 12, is_generational, clocks))
                .map(|(_, line)| line)
                .collect();
            let log = self::log(&one);
            assert_eq!(
                (log.runs, log.mixed),
                (2, false),
                "{is_generational} {clocks}"
            );
            assert_eq!(log.warnings, Vec::<String>::new());
        }
    }
}

const STALLS: &str = "\
[1.000s][info][gc,phases] GC(0) Pause Mark Start 0.005ms
[2.000s][info][gc] Allocation Stall (main) 10000.000ms
[2.000s][info][gc] Allocation Stall (worker) 2000.000ms
[60.000s][info][gc,phases] GC(1) Pause Mark Start 0.005ms
[60.000s][info][gc] GC(1) Garbage Collection (Allocation Stall) 256M(100%)->90M(35%)
";

#[test]
fn allocation_stalls_are_critical() {
    let found = findings(STALLS);
    assert_eq!(found.len(), 1, "{found:?}");
    let f = &found[0];
    assert_eq!(f.severity, Severity::Critical);
    assert_eq!(f.title, "2 allocation stalls, the longest 10.000 s");
    for part in ["12.000 s in total", "one thread, not the whole application"] {
        assert!(f.evidence.contains(part), "{}", f.evidence);
    }
    for part in ["-Xmx", "-XX:ConcGCThreads"] {
        assert!(f.advice.contains(part), "{}", f.advice);
    }
}

fn relocation_stall(ms: f64) -> Finding {
    let found = findings(&format!(
        "[1.0s][info][gc] GC(0) Garbage Collection (Warmup) 9M(1%)->2M(1%)\n\
         [1.1s][info][gc] Relocation Stall (main) {ms:.3}ms\n"
    ));
    assert_eq!(found.len(), 1, "{found:?}");
    found.into_iter().next().unwrap()
}

#[test]
fn relocation_stalls_are_judged_by_their_length() {
    let short = relocation_stall(9.999);
    assert_eq!(short.severity, Severity::Info);
    assert_eq!(short.title, "1 relocation stall of 9.999 ms");
    assert!(
        short.advice.starts_with("Nothing to do"),
        "{}",
        short.advice
    );
    let long = relocation_stall(10.0);
    assert_eq!(long.severity, Severity::Warning);
    assert!(long.advice.contains("-Xmx") && !long.advice.contains("Nothing"));
}

#[test]
fn running_out_of_memory_is_critical() {
    let found = findings(
        "[1.0s][info][gc] Allocation Stall (main) 1.000ms\n\
         [1.0s][info][gc] Out Of Memory (main)\n\
         [1.0s][info][gc] Out Of Memory (worker (1))\n\
         [1.0s][info][gc,stats]    Memory: Out Of Memory        0 / 0       ops/s\n",
    );
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().all(|f| f.severity == Severity::Critical));
    assert_eq!(found[0].title, "The application ran out of memory");
    assert!(found[0].evidence.starts_with("2 allocations failed"));
}

#[test]
fn a_requested_collection_did_not_stop_the_application() {
    let found =
        findings("[1.0s][info][gc] GC(0) Major Collection (System.gc()) 90M(9%)->2M(1%) 5.000s\n");
    assert_eq!(found.len(), 1, "{found:?}");
    let f = &found[0];
    assert_eq!(f.severity, Severity::Info);
    assert_eq!(f.title, "1 collection requested by System.gc()");
    assert!(
        f.evidence.contains("while the application"),
        "{}",
        f.evidence
    );
    assert!(!f.evidence.contains("5.000 s"), "{}", f.evidence);
}

#[test]
fn low_throughput_gets_advice_that_fits() {
    let found = findings(
        "[1.0s][info][gc,phases] GC(0) Pause Mark Start 100.000ms\n\
         [1.2s][info][gc,phases] GC(0) Pause Mark End 100.000ms\n",
    );
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].title.starts_with("Throughput is only"));
    assert!(found[0].advice.contains("CPU"), "{}", found[0].advice);
}

#[test]
fn findings_of_fixtures_fit_zgc() {
    for name in FIXTURES {
        let log = parse_files(&[fixture(name)]).unwrap();
        for f in find(&log, &summarize(&log)) {
            let text = format!("{} {} {}", f.title, f.evidence, f.advice);
            for foreign in ["G1", "full GC", "old generation", "young", "evacuation"] {
                assert!(!text.contains(foreign), "{name}: {text}");
            }
        }
    }
}

#[test]
fn stalls_show_in_every_part_of_the_report() {
    let report = text_report(STALLS);
    let first = report.lines().next().unwrap();
    assert!(first.starts_with("GC needs attention: 1 critical problem. Longest stall 10.000 s"));
    assert_eq!(
        row(&report, "Allocation stalls"),
        "2 waits of single threads, 12.000 s in total, the longest 10.000 s"
    );
    assert_eq!(row(&report, "Relocation stalls"), "none");
    assert!(row(&report, "Throughput").contains("stalls not counted"));
    assert_eq!(
        row(&report, "Collections"),
        "1 while the application ran: Allocation Stall (1)"
    );

    let log = zgc(STALLS);
    let s = summarize(&log);
    let json: serde_json::Value = serde_json::from_str(&report::json(&s, &find(&log, &s))).unwrap();
    let stalls = &json["summary"]["stall_times"]["allocation"];
    assert_eq!(
        (&json["summary"]["stalls"], &stalls["count"]),
        (&2.into(), &2.into())
    );
    assert_eq!(stalls["max_ms"], 10000.0);
    let page = report::html(&log, &s, &find(&log, &s));
    let (_, chart) = page.split_once("<figure id=\"pauses\">").unwrap();
    let (chart, _) = chart.split_once("</figure>").unwrap();
    assert!(chart.contains("2 stalls of single threads are not in this chart"));
}

#[test]
fn a_basic_log_says_that_pauses_are_missing() {
    let text =
        "[1.0s][info][gc] GC(0) Minor Collection (Allocation Rate) 132M(52%)->64M(25%) 0.002s\n";
    let report = text_report(text);
    let first = report.split("\n\n").next().unwrap().replace('\n', " ");
    assert!(
        first.contains("no pauses") && first.contains("-Xlog:gc*"),
        "{first}"
    );
    assert!(!first.contains("No GC problems"), "{first}");
    assert!(row(&report, "GC pauses, total").contains("-Xlog:gc*"));
    assert_eq!(row(&report, "Allocation stalls"), "none");
    let limits = Limits {
        max_pause_ms: Some(1e9),
        p99_ms: Some(1e9),
        max_full_gcs: Some(99),
        min_throughput_pct: Some(0.0),
        max_stall_ms: Some(1.0),
    };
    let verdicts = check(&summary(text), &limits);
    let passed: Vec<_> = verdicts.iter().map(|v| (v.name, v.pass)).collect();
    assert_eq!(
        passed,
        [
            ("max pause", false),
            ("P99 pause", false),
            ("longest stall", true),
            ("full GCs", false),
            ("throughput", false),
        ]
    );
    assert!(lines(&verdicts).contains("-Xlog:gc* adds it"));
}

fn stall_verdict(text: &str, limits: &Limits) -> Option<Verdict> {
    let verdicts = check(&summary(text), limits);
    verdicts.into_iter().find(|v| v.name == "longest stall")
}

#[test]
fn check_never_ignores_stalls() {
    let none = Limits::default();
    let max_pause = |ms| Limits {
        max_pause_ms: Some(ms),
        ..none
    };
    // Without a limit of their own, stalls must keep the one for pauses.
    assert!(!stall_verdict(STALLS, &max_pause(200.0)).unwrap().pass);
    assert!(stall_verdict(STALLS, &max_pause(10_000.0)).unwrap().pass);
    let own = Limits {
        max_stall_ms: Some(10_000.0),
        ..max_pause(1.0)
    };
    assert!(stall_verdict(STALLS, &own).unwrap().pass);
    let own = Limits {
        max_stall_ms: Some(9_999.0),
        ..max_pause(1e9)
    };
    assert!(!stall_verdict(STALLS, &own).unwrap().pass);
    // No limit fits them.
    let other = Limits {
        min_throughput_pct: Some(90.0),
        ..none
    };
    let verdict = stall_verdict(STALLS, &other).unwrap();
    assert!(!verdict.pass);
    assert!(lines(&[verdict]).contains("--max-stall-ms"));
    // Without stalls there is nothing to say, unless there is a limit.
    let calm = "[1.0s][info][gc] GC(0) Garbage Collection (Warmup) 9M(1%)->2M(1%)\n";
    assert_eq!(stall_verdict(calm, &max_pause(1.0)), None);
    let own = Limits {
        max_stall_ms: Some(0.0),
        ..none
    };
    assert!(stall_verdict(calm, &own).unwrap().pass);
    // The lines of whole collections and of stalls come from the same option.
    let phases = "[1.0s][info][gc,phases] GC(0) Pause Mark Start 0.005ms\n";
    assert_eq!(summary(phases).stalls, None);
    assert!(row(&text_report(phases), "Allocation stalls").starts_with("not available"));
    let verdict = stall_verdict(phases, &own).unwrap();
    assert!(!verdict.pass);
    assert!(lines(&[verdict]).contains("-Xlog:gc*"));
}

#[test]
fn a_stall_limit_holds_for_collectors_without_stalls() {
    let text =
        "[0.0s][info][gc] Using G1\n[1.0s][info][gc] GC(0) Pause Remark 6M->6M(64M) 0.250ms\n";
    let limits = Limits {
        max_stall_ms: Some(1.0),
        ..Limits::default()
    };
    let verdicts = check(&summarize(&log(text)), &limits);
    assert_eq!(verdicts.len(), 1);
    assert!(verdicts[0].pass);
}

#[test]
fn compare_lists_stalls() {
    let calm = "\
[1.000s][info][gc,phases] GC(0) Pause Mark Start 0.005ms
[60.000s][info][gc] GC(1) Garbage Collection (Warmup) 256M(100%)->90M(35%)
";
    let deltas = compare(&summary(calm), &summary(STALLS));
    let delta = |deltas: &[Delta], name: &str| {
        let found = deltas.iter().find(|d| d.metric == name).cloned();
        found.unwrap_or_else(|| panic!("no {name}"))
    };
    let max = delta(&deltas, "max stall");
    assert_eq!((max.before, max.after), (Some(0.0), Some(10_000.0)));
    assert!(max.worse);
    let time = delta(&deltas, "stall time per minute");
    assert_eq!(time.before, Some(0.0));
    assert!(time.after.unwrap() > 11_000.0);
    let failed = failures(&deltas, 50.0).join("\n");
    assert!(failed.contains("max stall rose from 0"), "{failed}");

    let g1 = "[0.0s][info][gc] Using G1\n[1.0s][info][gc] GC(0) Pause Remark 6M->6M(64M) 0.250ms\n";
    let g1 = summarize(&log(g1));
    assert!(
        compare(&g1, &g1)
            .iter()
            .all(|d| !d.metric.contains("stall"))
    );
    assert_eq!(
        delta(&compare(&g1, &summary(STALLS)), "max stall").before,
        Some(0.0)
    );
}

#[test]
fn very_short_pauses_are_told_apart_in_the_charts() {
    let mut text = String::new();
    for (id, us) in [1, 1, 2, 3, 3, 4, 5, 5, 6, 8].into_iter().enumerate() {
        text += &format!("[{id}.500s][info][gc,phases] GC({id}) Pause Mark Start 0.{us:03}ms\n");
    }
    text += "[9.900s][info][gc] GC(9) Garbage Collection (Warmup) 256M(100%)->90M(35%)\n";
    let log = zgc(&text);
    let s = summarize(&log);
    let page = report::html(&log, &s, &find(&log, &s));
    let (_, lengths) = page.split_once("<figure id=\"lengths\">").unwrap();
    for label in ["0.001 to 0.002 ms", "0.002 to 0.005 ms", "0.005 to 0.01 ms"] {
        assert!(lengths.contains(label), "{label}");
    }
    let (_, heap) = page.split_once("<figure id=\"heap\">").unwrap();
    assert!(heap.contains("256 MB before, 90 MB after"));
    // Every pause has the same missing cause, so a table by cause says nothing.
    assert!(!page.contains("(no cause)"));
}

#[test]
fn heap_sizes_of_a_cycle_are_read() {
    let log =
        zgc("[1.0s][info][gc] GC(0) Garbage Collection (Allocation Stall) 256M(100%)->90M(35%)\n");
    let heap = Heap {
        before_kb: 256 << 10,
        after_kb: 90 << 10,
        total_kb: None,
    };
    assert_eq!(log.events[0].heap, Some(heap));
}
