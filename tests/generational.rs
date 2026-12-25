use std::path::{Path, PathBuf};

use gcsift::check::{Limits, check};
use gcsift::findings::find;
use gcsift::model::{Collector, Error, Event, Heap, Kind, Log};
use gcsift::parse::{parse, parse_files};
use gcsift::stats::summarize;

const SERIAL: &str = "[0.005s][info][gc] Using Serial\n";
const PARALLEL: &str = "[0.005s][info][gc] Using Parallel\n";

const FIXTURES: [(&str, Collector); 4] = [
    ("parallel.log", Collector::Parallel),
    ("serial.log", Collector::Serial),
    ("parallel_jdk25.log", Collector::Parallel),
    ("serial_jdk25.log", Collector::Serial),
];

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn log(text: &str) -> Log {
    parse(text.as_bytes()).expect("log should parse")
}

/// GC id, kind and length of each event.
fn events(log: &Log) -> Vec<(u64, Kind, f64)> {
    let of = |e: &Event| (e.gc_id.unwrap(), e.kind, e.duration_ms);
    log.events.iter().map(of).collect()
}

fn unfinished(log: &Log) -> Vec<(u32, u64, &str)> {
    let unfinished = log.unfinished.iter();
    unfinished.map(|u| (u.run, u.count, u.name)).collect()
}

fn passes_max_pause(log: &Log) -> bool {
    let limits = Limits {
        max_pause_ms: Some(1000.0),
        ..Limits::default()
    };
    check(&summarize(log), &limits)[0].pass
}

#[test]
fn parses_pauses_of_both_collectors() {
    let pauses = "\
[0.100s][info][gc] GC(0) Pause Young (Allocation Failure) 40M->20M(123M) 0.5ms
[0.200s][info][gc] GC(1) Pause Full (Allocation Failure) 85M->59M(120M) 4.430ms
[0.300s][info][gc] GC(2) Pause Young (GCLocker Initiated GC) 9210M->7586M(12157M) 34.814ms
[0.400s][info][gc] GC(3) Pause Full (System.gc()) 85M->59M(120M) 4.430ms
[0.500s][info][gc] GC(4) Pause Full 85M->59M(120M) 4.430ms
";
    for (banner, collector) in [(PARALLEL, Collector::Parallel), (SERIAL, Collector::Serial)] {
        let log = log(&format!("{banner}{pauses}"));
        assert_eq!(log.collector, collector);
        assert_eq!((log.runs, log.unrecognized), (1, 0));
        let causes: Vec<_> = log.events.iter().map(|e| e.cause.as_deref()).collect();
        let expected = [
            Some("Allocation Failure"),
            Some("Allocation Failure"),
            Some("GCLocker Initiated GC"),
            Some("System.gc()"),
            None,
        ];
        assert_eq!(causes, expected);
        let first = &log.events[0];
        assert_eq!(
            (first.kind, first.name.as_str()),
            (Kind::Young, "Pause Young")
        );
        assert_eq!((first.gc_id, first.time), (Some(0), Some(0.1)));
        assert_eq!(first.duration_ms, 0.5);
        let heap = Heap {
            before_kb: 40 << 10,
            after_kb: 20 << 10,
            total_kb: Some(123 << 10),
        };
        assert_eq!(first.heap, Some(heap));
        let full = &log.events[1];
        assert_eq!((full.kind, full.name.as_str()), (Kind::Full, "Pause Full"));
    }
}

#[test]
fn unknown_pauses_are_counted_as_unread() {
    for pause in [
        "Pause Young (Allocation Failure) (Odd) 4M->2M(9M) 0.5ms",
        "Pause Young (Allocation Failure) odd 4M->2M(9M) 0.5ms",
        "Pause Remark 4M->2M(9M) 0.5ms",
        "Pause Full (Ergonomics) 4M->2M(9M) -0.5ms",
    ] {
        let log = log(&format!("{PARALLEL}[0.1s][info][gc] GC(0) {pause}\n"));
        assert_eq!((log.unrecognized, log.unread_pauses), (1, 1), "{pause}");
        assert!(!passes_max_pause(&log), "{pause}");
    }
}

#[test]
fn details_of_a_pause_are_not_events() {
    let log = log("\
[0.005s][info][gc] Using Parallel
[0.100s][debug][gc,phases] GC(0) Pre Compact 0.022ms
[0.100s][info][gc,start] GC(0) Pause Full (Ergonomics)
[0.101s][info][gc,phases,start] GC(0) Marking Phase
[0.101s][debug][gc,phases] GC(0) Reference Processing 0.110ms
[0.102s][info][gc,phases] GC(0) Marking Phase 1.181ms
[0.102s][info][gc,phases] GC(0) Phase 1: Mark live objects 1.326ms
[0.103s][info][gc,phases] GC(0) Post Compact 0.075ms
[0.103s][debug][gc,ergo] GC(0) Adaptive Heap Sizing: something User=0.01s Sys=0.00s Real=9.00s
[0.103s][info][gc] GC(0) Promotion failed
[0.103s][info][gc] GC(0) Pause Full (Ergonomics) 85M->59M(120M) 4.430ms
[0.103s][info][gc,cpu] GC(0) User=0.04s Sys=0.00s Real=9.00s
");
    assert_eq!(events(&log), [(0, Kind::Full, 4.43)]);
    assert_eq!((log.unrecognized, unfinished(&log).len()), (0, 0));
}

const YOUNG: &str = "Pause Young (Allocation Failure)";
const FULL: &str = "Pause Full (Allocation Failure)";

/// A full GC inside a young GC, as older JDKs log it. `at` is the second it ends in.
fn nested(at: u32, young_id: u32, starts: bool, stamp: &dyn Fn(f64) -> String) -> String {
    let full_id = young_id + 1;
    let start = stamp(f64::from(at) + 0.188);
    let end = stamp(f64::from(at) + 0.199);
    let mut text = String::new();
    if starts {
        text += &format!("{start}[info][gc,start     ] GC({young_id}) {YOUNG}\n");
        text += &format!("{start}[info][gc,start     ] GC({full_id}) {FULL}\n");
        text +=
            &format!("{start}[info][gc,phases,start] GC({full_id}) Phase 1: Mark live objects\n");
    }
    text += &format!("{end}[info][gc           ] GC({full_id}) {FULL} 61M->6M(61M) 10.749ms\n");
    if starts {
        text += &format!("{end}[info][gc,heap      ] GC({young_id}) DefNew: 19131K->0K(19648K)\n");
    }
    text += &format!("{end}[info][gc           ] GC({young_id}) {YOUNG} 61M->6M(61M) 10.878ms\n");
    if starts {
        text +=
            &format!("{end}[info][gc,cpu       ] GC({young_id}) User=0.02s Sys=0.00s Real=0.01s\n");
    }
    text
}

fn uptime(secs: f64) -> String {
    format!("[{secs:.3}s]")
}

fn wall(secs: f64) -> String {
    format!("[2026-12-25T10:00:{secs:06.3}+0000]")
}

#[test]
fn a_full_gc_nested_in_a_young_gc_is_one_pause() {
    let no_clock = |_: f64| String::new();
    let clocks: [&dyn Fn(f64) -> String; 3] = [&uptime, &wall, &no_clock];
    for (starts, stamp) in [true, false]
        .into_iter()
        .flat_map(|s| clocks.map(|c| (s, c)))
    {
        // Several in a row, with other pauses between, must not look like two JVMs.
        let mut text = format!("{}[info][gc] Using Serial\n", stamp(0.005));
        for n in 0..12 {
            text += &nested(n * 2 + 1, n * 3, starts, stamp);
            let (at, id) = (stamp(f64::from(n * 2 + 2)), n * 3 + 2);
            text += &format!("{at}[info][gc] GC({id}) {YOUNG} 25M->6M(61M) 0.500ms\n");
        }
        let log = log(&text);
        let case = format!("starts {starts}, {}", stamp(1.0));
        let expected: Vec<_> = (0..12)
            .flat_map(|n| {
                [
                    (n * 3 + 1, Kind::Full, 10.878),
                    (n * 3 + 2, Kind::Young, 0.5),
                ]
            })
            .collect();
        assert_eq!(events(&log), expected, "{case}");
        assert_eq!((log.runs, log.mixed), (1, false), "{case}");
        assert!(!log.times_unclear, "{case}");
        assert_eq!(unfinished(&log), [], "{case}");
        assert_eq!(log.warnings, Vec::<String>::new(), "{case}");
        assert!(passes_max_pause(&log), "{case}");
    }
}

#[test]
fn a_young_gc_can_free_memory_before_the_full_gc_nested_in_it() {
    let pair = |n: u32| {
        let (at, young, full, before) = (n * 10 + 5, n * 2, n * 2 + 1, n + 33);
        format!(
            "[{at}.020s][info][gc] GC({full}) {FULL} 25M->13M(34M) 15.000ms\n\
             [{at}.020s][info][gc] GC({young}) {YOUNG} {before}M->13M(34M) 19.200ms\n"
        )
    };
    let log = log(&format!("{SERIAL}{}", (0..5).map(pair).collect::<String>()));
    let expected: Vec<_> = (0..5).map(|n| (n * 2 + 1, Kind::Full, 19.2)).collect();
    assert_eq!(events(&log), expected);
    assert_eq!((log.runs, log.mixed, log.times_unclear), (1, false, false));
    let heap = log.events[0].heap.unwrap();
    assert_eq!((heap.before_kb, heap.after_kb), (33 << 10, 13 << 10));
}

#[test]
fn restarted_jvms_with_nested_pauses_are_not_a_mix() {
    let run: String = (0..4)
        .map(|n| nested(n + 1, n * 2, false, &uptime))
        .collect();
    let log = log(&format!("{SERIAL}{run}").repeat(8));
    assert_eq!((log.runs, log.mixed, log.times_unclear), (8, false, false));
    assert_eq!(log.events.len(), 32);
}

#[test]
fn a_crash_loop_with_nested_pauses_first_is_not_a_mix() {
    // The first full GC of a run has id 1, which could go on from the id 0 of an earlier run.
    let young = |id: u32| format!("[0.{id}50s][info][gc] GC({id}) {YOUNG} 25M->6M(61M) 0.500ms\n");
    let runs = [young(0), young(0) + &young(1), nested(1, 0, false, &uptime)];
    let log = log(&runs.map(|run| format!("{SERIAL}{run}")).concat().repeat(5));
    assert_eq!((log.runs, log.mixed, log.times_unclear), (15, false, false));
}

#[test]
fn a_nested_pause_is_joined_before_the_collector_is_known() {
    for starts in [true, false] {
        let first: String = (0..5)
            .map(|n| nested(n + 1, n * 2, starts, &uptime))
            .collect();
        // A file without its first lines, then the restarted JVM.
        let log = log(&format!("{first}{SERIAL}"));
        assert_eq!(log.events.len(), 5, "{starts}");
        assert!(log.events.iter().all(|e| e.duration_ms == 10.878));
        assert_eq!((log.runs, log.mixed, log.times_unclear), (2, false, false));
        assert_eq!(unfinished(&log), []);
    }
}

#[test]
fn a_nested_pause_can_span_two_files() {
    let text = format!("{SERIAL}{}", nested(12, 112, true, &uptime));
    let dir = tempfile::tempdir().unwrap();
    let paths = ["gc.log.0", "gc.log.1"].map(|name| dir.path().join(name));
    for (cut, _) in text.match_indices('\n') {
        std::fs::write(&paths[0], &text[..=cut]).unwrap();
        std::fs::write(&paths[1], &text[cut + 1..]).unwrap();
        let log = parse_files(&paths).unwrap();
        assert_eq!(events(&log), [(113, Kind::Full, 10.878)], "{cut}");
        assert_eq!((log.runs, log.mixed), (1, false), "{cut}");
        assert_eq!(unfinished(&log), [], "{cut}");
    }
}

#[test]
fn a_young_gc_before_a_full_gc_is_a_pause_of_its_own() {
    for starts in [true, false] {
        let mut text = SERIAL.to_string();
        for id in 0..20 {
            let (name, heap, ms) = match id % 2 {
                0 => (YOUNG, "119M->119M(123M)", "0.050"),
                _ => (FULL, "119M->59M(123M)", "7.735"),
            };
            if starts {
                text += &format!("[{id}.100s][info][gc,start] GC({id}) {name}\n");
            }
            text += &format!("[{id}.200s][info][gc] GC({id}) {name} {heap} {ms}ms\n");
        }
        let log = log(&text);
        assert_eq!(log.events.len(), 20);
        assert_eq!((log.runs, log.mixed), (1, false));
        assert_eq!(unfinished(&log), []);
    }
}

#[test]
fn pauses_that_only_resemble_a_nested_pair_all_count() {
    let full = "[1.000s][info][gc] GC(9) Pause Full (System.gc()) 61M->6M(61M) 10.749ms\n";
    let young =
        |at: &str, id: u32, rest: &str| format!("[{at}s][info][gc] GC({id}) {YOUNG} {rest}ms\n");
    for (what, second) in [
        ("other id", young("1.000", 7, "61M->6M(61M) 10.878")),
        ("shorter", young("1.000", 8, "61M->6M(61M) 10.748")),
        ("other heap", young("1.000", 8, "61M->7M(61M) 10.878")),
        ("smaller before", young("1.000", 8, "60M->6M(61M) 10.878")),
        ("other size", young("1.000", 8, "61M->6M(62M) 10.878")),
        ("much later", young("1.900", 8, "61M->6M(61M) 10.878")),
    ] {
        let log = log(&format!("{SERIAL}{full}{second}"));
        assert_eq!(log.events.len(), 2, "{what}");
    }
    // Parallel never nests them.
    let log = log(&format!(
        "{PARALLEL}{full}{}",
        young("1.000", 8, "61M->6M(61M) 10.878")
    ));
    assert_eq!(log.events.len(), 2);
}

#[test]
fn a_jvm_killed_in_a_nested_pause_has_one_unfinished_pause() {
    let text = nested(12, 112, true, &uptime);
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let young_end = lines.iter().position(|l| l.contains("10.878ms")).unwrap();
    for kept in 1..=young_end {
        let killed = format!("{SERIAL}{}", lines[..kept].concat());
        let next = format!("{SERIAL}[1.000s][info][gc] GC(0) {YOUNG} 25M->6M(61M) 0.500ms\n");
        for text in [killed.clone(), format!("{killed}{next}")] {
            let log = log(&text);
            let found: Vec<_> = log.unfinished.iter().map(|u| (u.run, u.count)).collect();
            assert_eq!(found, [(1, 1)], "{text}");
            assert!(!log.mixed, "{text}");
            assert!(!passes_max_pause(&log), "{text}");
        }
    }
    // Cut inside the last line, wherever that is.
    let whole = format!("{SERIAL}{}", lines[..=young_end].concat());
    let message = whole.rfind(YOUNG).unwrap();
    for cut in message + 5..whole.len() - 3 {
        let log = log(&whole[..cut]);
        let found: Vec<_> = log.unfinished.iter().map(|u| (u.run, u.count)).collect();
        assert_eq!(found, [(1, 1)], "{}", &whole[message..cut]);
    }
}

#[test]
fn a_killed_jvm_is_not_hidden_by_a_full_gc_that_ends_late() {
    let killed = format!("[5.000s][info][gc,start] GC(4) {YOUNG}\n");
    let others = format!(
        "[5.100s][info][gc,start] GC(5) {FULL}\n\
         [5.200s][info][gc,start] GC(9) {YOUNG}\n\
         [5.300s][info][gc] GC(5) {FULL} 9M->1M(20M) 200.000ms\n\
         [5.400s][info][gc] GC(9) {YOUNG} 9M->1M(20M) 200.000ms\n"
    );
    let whole = log(&format!("{SERIAL}{others}"));
    assert_eq!(unfinished(&whole), []);
    let log = log(&format!("{SERIAL}{killed}{others}"));
    assert_eq!(unfinished(&log), [(1, 1, "Pause Young")]);
    assert!(!passes_max_pause(&log));
}

#[test]
fn a_file_of_another_collector_without_a_banner_is_rejected() {
    let young = "[1.000s][info][gc] GC(0) Pause Young (Allocation Failure) 30M->20M(99M) 1.000ms\n";
    let g1 = "[info][gc] GC(1) Pause Full (G1 Compaction Pause) 30M->20M(99M) 1.000ms";
    let basic = "[info][gc] GC(1) Pause Full (Ergonomics) 30M->20M(99M) 1.000ms";
    let parallel = "[info][gc,heap] GC(1) PSYoungGen: 10K->0K(20K)";
    let serial = "[info][gc,heap] GC(1) Tenured: 10K->0K(20K)";
    let banner = |name: &str| format!("[0.005s][info][gc] Using {name}\n");
    for (first, second) in [
        ("Serial", parallel),
        ("Serial", basic),
        ("Serial", g1),
        ("Parallel", serial),
        ("Parallel", g1),
        ("G1", parallel),
        ("G1", basic),
        ("G1", serial),
    ] {
        let text = format!("{}{young}[1.500s]{second}\n", banner(first));
        let result = parse(text.as_bytes());
        assert!(
            matches!(result, Err(Error::UnsupportedCollector(_))),
            "{first}, {second}: {result:?}"
        );
        // An application can quote such a line.
        let quoted = second.replace("[gc", "[app");
        let text = format!("{}{young}[1.500s]{quoted}\n", banner(first));
        assert!(parse(text.as_bytes()).is_ok(), "{first}, {quoted}");
    }
}

#[test]
fn a_cause_that_only_parallel_has_gives_it_away() {
    let log = log("[7.0s][info][gc] GC(8) Pause Full (Ergonomics) 84M->59M(128M) 1.912ms\n");
    assert_eq!(log.collector, Collector::Parallel);
}

#[test]
fn two_serial_jvms_in_one_stream_are_a_mix() {
    // One is in a young GC while the other does a full GC with the next id.
    let text = format!(
        "{SERIAL}\
[1.000s][info][gc,start] GC(4) {YOUNG}
[2.000s][info][gc,start] GC(5) {FULL}
[2.010s][info][gc] GC(5) {FULL} 61M->6M(61M) 9.000ms
[1.050s][info][gc] GC(4) {YOUNG} 40M->20M(61M) 50.000ms
"
    );
    let log = log(&text);
    assert!(log.mixed);
    assert_eq!(log.events.len(), 2);
}

#[test]
fn the_collector_is_recognized_by_its_generations() {
    let pause = format!("[7.000s][info][gc] GC(8) {FULL} 84M->59M(128M) 1.912ms\n");
    for (line, collector) in [
        ("PSYoungGen: 13467K->0K(16896K)", Collector::Parallel),
        ("ParOldGen: 42920K->7823K(26624K)", Collector::Parallel),
        ("DefNew: 19131K->0K(19648K)", Collector::Serial),
        ("Tenured: 43531K->6759K(43712K)", Collector::Serial),
    ] {
        let heap = format!("[8.000s][info][gc,heap] GC(9) {line}\n");
        let next = format!("[8.000s][info][gc] GC(9) {YOUNG} 84M->59M(128M) 1.000ms\n");
        let log = log(&format!("{pause}{heap}{next}"));
        assert_eq!(log.collector, collector);
        assert_eq!(
            events(&log),
            [(8, Kind::Full, 1.912), (9, Kind::Young, 1.0)]
        );
    }
    // An application can print the same text, without a GC id.
    assert!(matches!(
        parse(&b"[1.0s][info][app] DefNew: 1\n"[..]),
        Err(Error::NotGcLog)
    ));
}

#[test]
fn without_a_banner_basic_logs_ask_for_the_first_file() {
    let text = format!("[7.0s][info][gc] GC(8) {FULL} 84M->59M(128M) 1.912ms\n");
    let error = parse(text.as_bytes()).unwrap_err();
    assert!(matches!(error, Error::UnknownCollector), "{error:?}");
    let message = error.to_string();
    for part in ["which collector", "first file", "-Xlog:gc*"] {
        assert!(message.contains(part), "{message}");
    }
}

#[test]
fn pauses_that_were_not_kept_before_the_banner_fail_limits() {
    // Far more text than is worth keeping for a log that may never name its collector.
    let odd = "x".repeat(60_000);
    let mut text = String::new();
    for id in 0..1000 {
        text += &format!("[{id}.000s][info][gc] GC({id}) Pause Full ({odd}) 9M->3M(64M) 1.000ms\n");
    }
    let log = log(&format!("{text}{SERIAL}"));
    let kept = log.events.len() as u64;
    assert!((100..600).contains(&kept), "{kept}");
    assert_eq!(
        (log.unread_pauses, log.unrecognized),
        (1000 - kept, 1000 - kept)
    );
    assert!(
        log.warnings.iter().any(|w| w.contains("before")),
        "{:?}",
        log.warnings
    );
    assert!(!passes_max_pause(&log));
}

#[test]
fn fixtures_match_independent_count() {
    for (name, collector) in FIXTURES {
        let raw = std::fs::read_to_string(fixture(name)).unwrap();
        assert!(raw.len() <= 200_000, "{name}");
        let count = |pause: &str| {
            let lines = raw.lines().filter(|l| l.ends_with("ms"));
            lines
                .filter(|l| l.contains(&format!(") {pause} (")))
                .count()
        };
        let (young, full) = (count("Pause Young"), count("Pause Full"));
        let log = parse_files(&[fixture(name)]).unwrap();
        let events = |kind| log.events.iter().filter(|e| e.kind == kind).count();
        assert!(young > 20 && full > 5, "{name}: {young}, {full}");
        assert_eq!(
            (events(Kind::Young), events(Kind::Full)),
            (young, full),
            "{name}"
        );
        assert_eq!(log.events.len(), young + full, "{name}");
        assert_eq!((log.collector, log.runs), (collector, 1), "{name}");
        assert_eq!((log.unrecognized, unfinished(&log).len()), (0, 0), "{name}");
        let safepoints = raw.matches("Reaching safepoint: ").count();
        assert_eq!(log.safepoints.len(), safepoints, "{name}");
        assert_eq!(log.warnings, Vec::<String>::new(), "{name}");
        // The cut in the middle leaves no pause without its start line.
        for l in raw
            .lines()
            .filter(|l| l.contains("] GC(") && l.ends_with("ms") && l.contains(") Pause "))
        {
            let (_, event) = l.split_once("] GC(").unwrap();
            let (event, _) = event.split_once("M->").unwrap();
            let (event, _) = event.rsplit_once(' ').unwrap();
            assert!(raw.contains(&format!("] GC({event}\n")), "{name}: {event}");
        }
    }
}

#[test]
fn findings_do_not_mention_g1() {
    for (name, _) in FIXTURES {
        let log = parse_files(&[fixture(name)]).unwrap();
        let found = find(&log, &summarize(&log));
        assert!(!found.is_empty(), "{name}");
        for f in found {
            for text in [&f.title, &f.evidence, &f.advice] {
                assert!(!text.contains("G1"), "{name}: {text}");
            }
        }
    }
}
