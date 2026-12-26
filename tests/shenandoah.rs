use std::fs;
use std::path::{Path, PathBuf};

use gcsift::check::{Limits, check, lines};
use gcsift::compare::{compare, failures};
use gcsift::findings::{Finding, Severity, find};
use gcsift::model::{Collector, Event, Kind, Log};
use gcsift::parse::{parse, parse_files};
use gcsift::report;
use gcsift::stats::{Summary, summarize};

const BANNER: &str = "[0.006s][info][gc] Using Shenandoah\n";

const FIXTURES: [&str; 2] = ["shenandoah.log", "shenandoah_generational.log"];

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn log(text: &str) -> Log {
    parse(text.as_bytes()).expect("log should parse")
}

fn shenandoah(text: &str) -> Log {
    log(&format!("{BANNER}{text}"))
}

fn summary(text: &str) -> Summary {
    summarize(&shenandoah(text))
}

fn findings(text: &str) -> Vec<Finding> {
    let log = shenandoah(text);
    find(&log, &summarize(&log))
}

#[track_caller]
fn finding(text: &str, title: &str) -> Finding {
    let all = findings(text);
    let found = all.iter().find(|f| f.title.contains(title));
    found
        .unwrap_or_else(|| panic!("no '{title}' in {all:#?}"))
        .clone()
}

fn text_report(text: &str) -> String {
    let log = shenandoah(text);
    let s = summarize(&log);
    report::text(&s, &find(&log, &s))
}

fn pauses(log: &Log) -> Vec<&Event> {
    log.events.iter().filter(|e| e.is_pause()).collect()
}

fn no_full_gcs() -> Limits {
    Limits {
        max_full_gcs: Some(0),
        ..Limits::default()
    }
}

fn verdicts(text: &str, limits: &Limits) -> String {
    lines(&check(&summary(text), limits))
}

/// A healthy cycle of 10 ms that starts at `at`, frees 40 MB and moves 5 MB.
fn cycle(id: u64, at: f64) -> String {
    let line = |ms: f64, tags: &str, msg: &str| {
        format!("[{:.3}s][info][{tags}] GC({id}) {msg}\n", at + ms / 1000.0)
    };
    [
        format!("[{at:.3}s][info][gc] Trigger: Free (24M) is below minimum threshold (25M)\n"),
        line(0.0, "gc,start", "Pause Init Mark (unload classes)"),
        line(1.0, "gc", "Pause Init Mark (unload classes) 0.100ms"),
        line(
            3.0,
            "gc,ergo",
            "Collectable Garbage: 40M (90%), Immediate: 10M (20%), CSet: 30M (70%)",
        ),
        line(3.0, "gc", "Pause Final Mark (unload classes) 0.200ms"),
        line(4.0, "gc", "Concurrent cleanup 100M->90M(256M) 0.020ms"),
        line(6.0, "gc", "Pause Init Update Refs 0.030ms"),
        line(8.0, "gc", "Pause Final Update Refs 0.050ms"),
        line(9.0, "gc", "Concurrent cleanup 97M->62M(256M) 0.020ms"),
    ]
    .concat()
}

fn healthy(cycles: u64) -> String {
    (0..cycles).map(|id| cycle(id, 1.0 + id as f64)).collect()
}

/// A line for a completed pause with its trigger, as JDK 17 and 25 log them.
fn caused(id: u64, at: f64, trigger: &str, pause: &str) -> String {
    let name = pause
        .split(|c: char| c.is_ascii_digit())
        .next()
        .unwrap()
        .trim_end();
    format!(
        "[{at:.3}s][info][gc] Trigger: {trigger}\n\
         [{at:.3}s][info][gc,start] GC({id}) {name}\n\
         [{at:.3}s][info][gc] GC({id}) {pause}\n"
    )
}

#[test]
fn shenandoah_pauses_are_events() {
    let log = shenandoah(
        "\
[0.100s][info][gc] GC(0) Pause Init Mark (unload classes) 0.1ms
[0.200s][info][gc] GC(0) Pause Final Mark (process weakrefs) (unload classes) 0.2ms
[0.300s][info][gc] GC(1) Pause Final Mark (Old) 0.3ms
[0.400s][info][gc] GC(1) Pause Init Update Refs 0.04ms
[0.500s][info][gc] GC(1) Pause Final Update Refs 0.05ms
[0.600s][info][gc] GC(2) Pause Final Roots (Young) 0.06ms
[0.700s][info][gc] GC(3) Pause Degenerated GC (Mark) 100M->50M(256M) 9.0ms
[0.800s][info][gc] GC(4) Pause Degenerated GC (Young) (Outside of Cycle) 199M->197M(256M) 0.781ms
[0.900s][info][gc] GC(5) Pause Full 232M->197M(256M) 6.856ms
",
    );
    assert_eq!(log.collector, Collector::Shenandoah);
    let seen: Vec<_> = pauses(&log)
        .iter()
        .map(|e| {
            (
                e.kind,
                e.name.as_str(),
                e.duration_ms,
                e.heap.map(|h| h.after_kb >> 10),
            )
        })
        .collect();
    use Kind::{Degenerated, Full, OtherPause};
    assert_eq!(
        seen,
        [
            (OtherPause, "Pause Init Mark (unload classes)", 0.1, None),
            (
                OtherPause,
                "Pause Final Mark (process weakrefs) (unload classes)",
                0.2,
                None
            ),
            (OtherPause, "Pause Final Mark (Old)", 0.3, None),
            (OtherPause, "Pause Init Update Refs", 0.04, None),
            (OtherPause, "Pause Final Update Refs", 0.05, None),
            (OtherPause, "Pause Final Roots (Young)", 0.06, None),
            (Degenerated, "Pause Degenerated GC (Mark)", 9.0, Some(50)),
            (
                Degenerated,
                "Pause Degenerated GC (Young) (Outside of Cycle)",
                0.781,
                Some(197)
            ),
            (Full, "Pause Full", 6.856, Some(197)),
        ]
    );
    // The group of a degenerated GC says where it began, not why.
    assert!(log.events.iter().all(|e| e.cause.is_none()));
    let s = summarize(&log);
    assert_eq!(
        (s.full_gcs, s.degenerated_gcs, s.unrecognized),
        (1, Some(2), 0)
    );
    assert!(log.unfinished.is_empty());
}

#[test]
fn an_unknown_pause_is_counted_as_unread() {
    let log = shenandoah("[1.000s][info][gc] GC(0) Pause Something New 1.5ms\n");
    assert_eq!((log.unrecognized, log.unread_pauses), (1, 1));
    let report = verdicts(
        "[1.000s][info][gc] GC(0) Pause Something New 1.5ms\n",
        &no_full_gcs(),
    );
    assert!(report.starts_with("FAIL"), "{report}");
}

#[test]
fn shenandoah_tables_are_no_events() {
    let log = shenandoah(
        "\
[0.100s][info][gc,stats] Pause Init Mark (G)                  62 us
[0.100s][info][gc,stats] Concurrent Cleanup                   21 us
[0.100s][info][gc,stats] Pause Degenerated GC (N) = 0.5 s (a = 120 us) (n = 259) (lvls, us = 1, 2)
[0.100s][info][gc,stats]     0 Degenerated GCs
[0.100s][info][gc] GC(3) Phase 1: Mark live objects 1.5ms
[0.100s][info][gc] GC(3) Coalescing and filling (Old) 1.5ms
",
    );
    assert_eq!((log.events.len(), log.unrecognized), (0, 0));
}

#[test]
fn concurrent_phases_need_no_list() {
    let log = shenandoah(
        "\
[0.100s][info][gc] GC(0) Concurrent reset after collect (unload classes) 0.1ms
[0.100s][info][gc] GC(0) Concurrent Init Update Refs (Young) 0.01ms
[0.100s][info][gc] GC(0) Concurrent Final Roots (Global) (unload classes) 0.02ms
[0.100s][info][gc] GC(0) Concurrent remembered set scanning 0.3ms
[0.100s][info][gc] GC(0) Concurrent cleanup (Young) 232M->197M(256M) 0.05ms
",
    );
    assert_eq!((log.events.len(), log.unrecognized), (1, 0));
    let event = &log.events[0];
    assert_eq!(
        (event.kind, event.heap.unwrap().before_kb),
        (Kind::Concurrent, 232 << 10)
    );
}

#[test]
fn a_cycle_is_counted_once_with_what_started_it() {
    let text = [
        healthy(3),
        "[9.000s][info][gc] Trigger: Explicit GC request (System.gc())\n".to_string(),
        cycle(3, 9.0).split_once('\n').unwrap().1.to_string(),
    ]
    .concat();
    let s = summary(&text);
    assert_eq!(
        s.cycles,
        [
            ("Low free memory".to_string(), 3),
            ("System.gc()".to_string(), 1)
        ]
    );
    assert_eq!(s.pauses.unwrap().count, 16);
    let requested = finding(&text, "requested by System.gc()");
    assert_eq!(requested.severity, Severity::Info);
    assert!(requested.evidence.contains("Shenandoah"), "{requested:?}");
    assert!(!requested.evidence.contains("ZGC"));
}

#[test]
fn healthy_cycles_have_no_findings() {
    assert_eq!(findings(&healthy(40)), []);
}

#[test]
fn a_full_gc_has_the_cause_of_its_own_trigger_only() {
    let causes = |text: &str| -> Vec<Option<String>> {
        let log = shenandoah(text);
        let full = log.events.iter().filter(|e| e.kind == Kind::Full);
        full.map(|e| e.cause.clone()).collect()
    };
    let full = "Pause Full 232M->197M(256M) 6.856ms";
    for (trigger, cause) in [
        ("Explicit GC request (System.gc())", "System.gc()"),
        ("GC request (System.gc())", "System.gc()"),
        ("Handle Allocation Failure", "Allocation Failure"),
        (
            "Implicit GC request (Metadata GC Clear Soft References)",
            "Metadata GC Clear Soft References",
        ),
        ("Metadata GC Threshold", "Metadata GC Threshold"),
    ] {
        assert_eq!(
            causes(&caused(7, 1.0, trigger, full)),
            [Some(cause.to_string())]
        );
    }
    // The trigger is that of the collection before.
    let stale = [
        caused(7, 1.0, "Explicit GC request (System.gc())", full),
        format!("[2.000s][info][gc] GC(8) {full}\n"),
    ];
    assert_eq!(
        causes(&stale.concat()),
        [Some("System.gc()".to_string()), None]
    );
    let of_a_cycle = [
        "[1.000s][info][gc] Trigger: Explicit GC request (System.gc())\n",
        "[1.001s][info][gc] GC(3) Concurrent reset 0.1ms\n",
        "[1.002s][info][gc] GC(4) Pause Full 232M->197M(256M) 6.856ms\n",
    ];
    assert_eq!(causes(&of_a_cycle.concat()), [None]);
    // A forecast starts cycles. The application only has to stop for more than that.
    let forecast = "Free (17167K) is below minimum threshold (26214K)";
    assert_eq!(causes(&caused(7, 1.0, forecast, full)), [None]);
    let degenerated = "Pause Degenerated GC (Mark) 250M->50M(256M) 9.0ms";
    let log = shenandoah(&caused(7, 1.0, forecast, degenerated));
    assert_eq!(log.events[0].cause, None);
    // An application can print the same.
    let quoted = "[1.000s][info][app] Trigger: Explicit GC request (System.gc())\n\
                  [1.002s][info][gc] GC(4) Pause Full 232M->197M(256M) 6.856ms\n";
    assert_eq!(causes(quoted), [None]);
}

#[test]
fn full_gcs_are_critical_unless_they_were_asked_for() {
    let failed = [
        healthy(20),
        caused(
            20,
            30.0,
            "Handle Allocation Failure",
            "Pause Full 232M->97M(256M) 60.0ms",
        ),
    ]
    .concat();
    let f = finding(&failed, "1 full GC stopped the application");
    assert_eq!(f.severity, Severity::Critical);
    assert!(f.advice.contains("-XX:ConcGCThreads"), "{}", f.advice);
    let requested = [
        healthy(20),
        caused(
            20,
            30.0,
            "GC request (System.gc())",
            "Pause Full 232M->97M(256M) 60.0ms",
        ),
    ]
    .concat();
    let f = finding(&requested, "1 full GC requested by System.gc()");
    assert_eq!(f.severity, Severity::Info);
    assert!(f.advice.contains("passive mode"), "{}", f.advice);
}

#[test]
fn a_degenerated_gc_that_becomes_a_full_gc_is_one() {
    for upgrade in [
        "Cannot finish degeneration, upgrading to Full GC",
        "Cancelling GC: Upgrade To Full GC",
        "Degenerated GC upgrading to Full GC",
        // If a log has two of the lines, the next degenerated GC is still none.
        "Cannot finish degeneration, upgrading to Full GC\n\
         [30.001s][info][gc] GC(20) Cancelling GC: Upgrade To Full GC",
    ] {
        let text = format!(
            "{}\
[30.000s][info][gc] Trigger: Handle Allocation Failure
[30.001s][info][gc] GC(20) {upgrade}
[30.009s][info][gc] GC(20) Pause Degenerated GC (Mark) 250M->50M(256M) 9.0ms
[30.109s][info][gc] GC(21) Pause Degenerated GC (Mark) 250M->50M(256M) 9.0ms
",
            healthy(20)
        );
        let s = summary(&text);
        assert_eq!((s.full_gcs, s.degenerated_gcs), (1, Some(1)), "{upgrade}");
        let log = shenandoah(&text);
        let full = log.events.iter().find(|e| e.kind == Kind::Full).unwrap();
        assert_eq!(
            full.name,
            "Pause Degenerated GC (Mark) (Upgraded to Full GC)"
        );
        assert_eq!(full.cause.as_deref(), Some("Allocation Failure"));
        let report = verdicts(&text, &no_full_gcs());
        assert!(report.starts_with("FAIL  full GCs: 1"), "{report}");
    }
}

#[test]
fn an_upgrade_counts_only_for_its_own_gc() {
    let start = "[1.000s][info][gc] Trigger: Handle Allocation Failure\n";
    let end = "[1.009s][info][gc] GC(0) Pause Degenerated GC (Mark) 250M->50M(256M) 9.0ms\n";
    let upgraded = "[1.001s][info][gc] GC(0) Cannot finish degeneration, upgrading to Full GC\n\
                    [1.002s][info][gc] GC(0) Cancelling GC: Upgrade To Full GC\n";
    let s = summary(&[start, upgraded, end, BANNER, start, end].concat());
    assert_eq!(
        (s.runs, s.full_gcs, s.degenerated_gcs),
        (Some(2), 1, Some(1))
    );
}

#[test]
fn an_upgrade_is_found_with_lines_of_another_jvm_in_between() {
    let text = "\
[90.000s][info][gc] GC(20) Degenerated GC upgrading to Full GC
[5.000s][info][gc] GC(3) Pause Init Mark (unload classes) 0.1ms
[90.009s][info][gc] GC(20) Pause Degenerated GC (Mark) 250M->50M(256M) 9.0ms
";
    // Also when nothing before told the collector.
    for text in [text.to_string(), format!("{BANNER}{text}")] {
        assert_eq!(summarize(&log(&text)).full_gcs, 1, "{text}");
    }
}

fn degenerated(id: u64, at: f64, ms: f64) -> String {
    caused(
        id,
        at,
        "Handle Allocation Failure",
        &format!("Pause Degenerated GC (Evacuation) 250M->50M(256M) {ms:.3}ms"),
    )
}

#[test]
fn degenerated_gcs_are_judged_by_number_and_length() {
    let severity = |text: &str| finding(text, "degenerated GC").severity;
    // One, in a log that has nothing else.
    let one = "[0.700s][info][gc] GC(3) Pause Degenerated GC (Mark) 100M->50M(256M) 9.0ms\n";
    assert_eq!(severity(one), Severity::Warning);
    let after = |text: String| [healthy(40), text].concat();
    let few: String = after(degenerated(40, 50.0, 2.0) + &degenerated(41, 60.0, 3.0));
    assert_eq!(severity(&few), Severity::Info);
    assert_eq!(
        severity(&after(degenerated(40, 50.0, 150.0))),
        Severity::Warning
    );
    // From a tenth of all collections on.
    let of_40 = |healthy_cycles: u64| {
        let ids = healthy_cycles..healthy_cycles + 4;
        let all: String = ids
            .map(|id| degenerated(id, id as f64 + 1.5, 2.0))
            .collect();
        severity(&(healthy(healthy_cycles) + &all))
    };
    assert_eq!((of_40(37), of_40(36)), (Severity::Info, Severity::Warning));
    let many: String = (40..46).map(|id| degenerated(id, id as f64, 2.0)).collect();
    assert_eq!(severity(&after(many)), Severity::Warning);
    // One after the other, with nearly no time between.
    let piled_up: String = (40..50)
        .map(|id| degenerated(id, 50.0 + (id - 39) as f64 * 0.1, 95.0))
        .collect();
    assert_eq!(severity(&after(piled_up)), Severity::Critical);
}

#[test]
fn a_degenerated_gc_is_explained() {
    let text = [
        healthy(8),
        degenerated(8, 9.5, 12.0),
        degenerated(9, 10.5, 14.0),
    ]
    .concat();
    let f = finding(&text, "2 degenerated GCs");
    assert!(f.evidence.contains("2 of 10 collections"), "{}", f.evidence);
    assert!(
        f.evidence.contains("the longest 14.000 ms"),
        "{}",
        f.evidence
    );
    for flag in [
        "-Xmx",
        "-XX:ConcGCThreads",
        "-XX:ShenandoahMinFreeThreshold",
        "-XX:+UnlockExperimentalVMOptions",
    ] {
        assert!(f.advice.contains(flag), "{flag}: {}", f.advice);
    }
    // They are no full GCs.
    assert!(verdicts(&text, &no_full_gcs()).starts_with("PASS"));
}

#[test]
fn passive_mode_always_stops_the_application() {
    let pause = "Pause Degenerated GC (Outside of Cycle) 250M->50M(256M) 8.000ms";
    let text: String = (0..20)
        .map(|id| caused(id, 1.0 + id as f64, "Handle Allocation Failure", pause))
        .collect();
    let f = finding(&text, "stopped the application");
    assert_eq!(f.severity, Severity::Info);
    assert!(f.evidence.contains("passive"), "{}", f.evidence);
    assert!(f.advice.contains("-XX:ShenandoahGCMode"), "{}", f.advice);
    assert!(!f.advice.contains("ConcGCThreads"), "{}", f.advice);
    let slow: String = (0..20)
        .map(|id| {
            caused(
                id,
                1.0 + id as f64 / 100.0,
                "Handle Allocation Failure",
                pause,
            )
        })
        .collect();
    assert_eq!(
        finding(&slow, "stopped the application").severity,
        Severity::Critical
    );
    // A concurrent cycle was running, so this is another mode.
    let one = "[0.700s][info][gc] GC(3) Pause Degenerated GC (Mark) 100M->50M(256M) 9.0ms\n";
    assert!(!finding(one, "degenerated").evidence.contains("passive"));
}

fn pacing_row(at: f64, us: u64) -> String {
    format!("[{at:.3}s][info][gc,stats] Pacing                         {us} us\n")
}

/// JDK 17 logs how long threads waited in the latest cycle, with a table of the threads.
fn paced_17(rows: &[(f64, u64)]) -> String {
    let rows = rows.iter().enumerate().map(|(id, &(at, us))| {
        format!(
            "[{at:.3}s][info][gc] GC({id}) Pause Init Mark (unload classes) 0.1ms\n{}\
             [{at:.3}s][info][gc,stats] Allocation pacing accrued:\n\
             [{at:.3}s][info][gc,stats]     110 of   151 ms ( 73.1%): main\n",
            pacing_row(at, us)
        )
    });
    rows.collect()
}

/// JDK 25 logs how long they waited since the JVM started.
fn paced_25(first_id: usize, rows: &[(f64, u64)]) -> String {
    let rows = rows.iter().enumerate().map(|(i, &(at, us))| {
        let id = first_id + i;
        format!(
            "[{at:.3}s][info][gc] GC({id}) Pause Init Mark (unload classes) 0.1ms\n{}",
            pacing_row(at, us)
        )
    });
    rows.collect()
}

#[test]
fn pacing_is_added_up_as_each_jdk_logs_it() {
    let paced = |text: &str| summary(text).pacing_ms;
    let end = "[9.0s][info][gc,stats] Pacing      =    4.860 s (a =   167575 us) (n =    29) (lvls, us = 1)\n";
    let rows = [(1.0, 300_000), (2.0, 500_000), (3.0, 400_000)];
    assert_eq!(paced(&(paced_17(&rows) + end)), Some(1200.0));
    let growing = [(1.0, 300_000), (2.0, 500_000), (3.0, 900_000)];
    assert_eq!(paced(&(paced_25(0, &growing) + end)), Some(900.0));
    // Threads that ended take their time with them.
    assert_eq!(paced(&paced_25(0, &rows)), Some(500.0));
    // What was before the log is not of its time.
    assert_eq!(paced(&paced_25(8, &growing)), Some(600.0));
    // The table of JDK 17 shows that even the first row is only that of one cycle.
    let late = paced_17(&rows).replace("GC(", "GC(1");
    assert_eq!(paced(&late), Some(1200.0));
    // Each JVM counts anew.
    let restarted = [
        paced_25(0, &growing),
        BANNER.to_string(),
        paced_25(0, &growing),
    ]
    .concat();
    assert_eq!(paced(&restarted), Some(1800.0));
    // Without rows, nothing is known.
    assert_eq!(paced(&healthy(3)), None);
    assert_eq!(paced(end), None);
    // Not the JVM's.
    assert_eq!(paced("[1.0s][info][app] Pacing    300000 us\n"), None);
}

#[test]
fn pacing_that_takes_a_large_share_is_told_apart_from_pauses() {
    let text = paced_17(&[(1.0, 900_000), (2.0, 900_000), (3.0, 900_000)]);
    let s = summary(&text);
    close(s.pauses.as_ref().unwrap().total_ms, 0.3);
    assert!(s.throughput_pct.unwrap() > 99.9);
    let f = finding(&text, "Pacing");
    assert_eq!(f.severity, Severity::Warning);
    assert!(f.evidence.contains("2.700 s"), "{}", f.evidence);
    let report = text_report(&text);
    let first = report
        .lines()
        .find(|l| l.contains("GC needs attention"))
        .unwrap_or_else(|| panic!("{report}"));
    assert!(first.contains("acing"), "{first}");
    assert!(report.contains("pacing not counted"), "{report}");

    let limits = Limits {
        max_pause_ms: Some(10.0),
        ..Limits::default()
    };
    let checked = verdicts(&text, &limits);
    assert!(checked.contains("PASS  max pause: 0.100 ms"), "{checked}");
    assert!(checked.contains("NOTE  pacing: 2.700 s"), "{checked}");
    assert!(!checked.contains("FAIL"), "{checked}");
}

#[test]
fn a_little_pacing_is_no_problem() {
    let little = paced_17(&[(1.0, 1000), (2.0, 1000), (3.0, 1000)]);
    assert_eq!(findings(&little), []);
    let limits = Limits {
        max_pause_ms: Some(10.0),
        ..Limits::default()
    };
    assert!(!verdicts(&little, &limits).contains("NOTE"));
    assert!(text_report(&little).contains("Pacing"));
    // From here on it is worth a note.
    let some = paced_17(&[(1.0, 100_000), (2.0, 100_000), (3.0, 100_000)]);
    assert_eq!(finding(&some, "Pacing").severity, Severity::Info);
    assert!(verdicts(&some, &limits).contains("NOTE  pacing"));
    assert!(!text_report(&some).contains("No GC problems found"));
    // No rows, no word.
    assert!(!text_report(&healthy(3)).contains("acing"));
}

#[test]
fn pacing_is_judged_by_its_share_of_the_run_time() {
    let run_time_s = summary(&paced_17(&[(1.0, 1), (4.0, 1)])).wall_s.unwrap();
    let severity = |share_pct: f64| {
        let us = (run_time_s * share_pct * 1e4) as u64;
        let found = findings(&paced_17(&[(1.0, 0), (4.0, us)]));
        found.first().map(|f| f.severity)
    };
    assert_eq!(severity(4.9), None);
    assert_eq!(severity(5.1), Some(Severity::Info));
    assert_eq!(severity(49.0), Some(Severity::Info));
    assert_eq!(severity(51.0), Some(Severity::Warning));
    // Without times there is no share.
    let untimed = |us: u64| {
        let text = paced_17(&[(1.0, us)]).replace("[1.000s]", "");
        findings(&(BANNER.replace("[0.006s]", "") + &text)).len()
    };
    assert_eq!((untimed(999_000), untimed(1_001_000)), (0, 1));
}

#[test]
fn pacing_of_mixed_jvms_is_unknown() {
    let mut text = String::new();
    for i in 0..8 {
        text += &format!(
            "[{}.0s][info][gc] GC({i}) Pause Init Mark (unload classes) 0.1ms\n",
            100 + i
        );
        text += &pacing_row(100.0 + i as f64, 900_000);
        text += &format!(
            "[{}.0s][info][gc] GC({}) Pause Init Mark (unload classes) 0.1ms\n",
            5 + i,
            50 + i
        );
        text += &pacing_row(5.0 + i as f64, 100_000);
    }
    let log = shenandoah(&text);
    assert!(log.mixed);
    assert_eq!(summarize(&log).pacing_ms, None);
}

#[test]
fn waits_of_single_threads_are_not_claimed() {
    let s = summary(&healthy(20));
    assert_eq!(s.stalls, None);
    let limits = Limits {
        max_stall_ms: Some(10.0),
        ..Limits::default()
    };
    let checked = verdicts(&healthy(20), &limits);
    assert!(
        checked.starts_with("FAIL  longest stall: not available, "),
        "{checked}"
    );
    // Nobody asked for it.
    let limits = Limits {
        max_pause_ms: Some(10.0),
        ..Limits::default()
    };
    assert!(!verdicts(&healthy(20), &limits).contains("stall"));
}

#[test]
fn allocation_leaves_out_what_the_collector_copied() {
    // Each cycle after the first: 38 MB before it, and 7 MB during it, of which 5 MB are copies.
    let s = summary(&healthy(20));
    let expected = (19.0 * 38.0 + 20.0 * 2.0) / s.wall_s.unwrap();
    close(s.alloc_mb_per_s.unwrap(), expected);

    // -Xlog:gc does not say how much of it was garbage.
    let basic: String = healthy(20)
        .lines()
        .filter(|l| l.contains("[gc]"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_eq!(summary(&basic).alloc_mb_per_s, None);
    let report = text_report(&basic);
    assert!(report.contains("-Xlog:gc*"), "{report}");
    assert_eq!(summary(&healthy(9)).alloc_mb_per_s, None);
}

#[test]
fn young_collections_free_memory_of_the_old_generation_too() {
    let old = "Old-gen piggyback evac (2 regions, evacuating 137K, reclaiming: 5M)";
    let text: String = healthy(20)
        .lines()
        .map(|l| match l.split_once("Collectable") {
            Some((start, _)) => format!("{l}\n{start}{old}\n"),
            None => format!("{}\n", l.replace("97M->62M", "97M->57M")),
        })
        .collect();
    let s = summary(&text);
    let expected = (19.0 * 43.0 + 20.0 * 2.0) / s.wall_s.unwrap();
    close(s.alloc_mb_per_s.unwrap(), expected);
}

#[test]
fn copies_are_left_out_once() {
    // JDK 25 can log three cleanups. The last one frees 2 MB more, and 7 MB came before it.
    let text: String = (0..20)
        .map(|id| {
            let at = 1.0 + id as f64;
            let third = "Concurrent cleanup 69M->67M(256M) 0.020ms";
            format!(
                "{}[{:.3}s][info][gc] GC({id}) {third}\n",
                cycle(id, at),
                at + 0.01
            )
        })
        .collect();
    let s = summary(&text);
    let expected = (19.0 * 33.0 + 20.0 * (2.0 + 5.0)) / s.wall_s.unwrap();
    close(s.alloc_mb_per_s.unwrap(), expected);
}

#[test]
fn little_allocation_is_only_told_if_the_log_can() {
    // Later cycles free 17 MB, of which 5 MB are copies, and 10 MB are allocated between them.
    let little = cycle(0, 1.0)
        + &(1..12)
            .map(|id| cycle(id, 1.0 + id as f64))
            .collect::<String>()
            .replace("Garbage: 40M", "Garbage: 12M")
            .replace("100M->90M", "72M->72M")
            .replace("97M->62M", "79M->62M");
    let s = summary(&little);
    let expected = (11.0 * 10.0 + 12.0 * 2.0) / s.wall_s.unwrap();
    close(s.alloc_mb_per_s.unwrap(), expected);
    // With one cycle in each run, most of the time is not covered.
    let runs = (cycle(5, 1.0) + BANNER).repeat(12);
    assert_eq!(summary(&runs).alloc_mb_per_s, None);
}

#[test]
fn passive_allocation_needs_no_details() {
    let pause = "Pause Degenerated GC (Outside of Cycle) 250M->50M(256M) 8.000ms";
    let text: String = (0..20)
        .map(|id| caused(id, 1.0 + id as f64, "Handle Allocation Failure", pause))
        .collect();
    let s = summary(&text);
    close(s.alloc_mb_per_s.unwrap(), 19.0 * 200.0 / s.wall_s.unwrap());
}

#[test]
fn shenandoah_is_found_without_its_banner() {
    for line in [
        "GC(5) Pause Init Mark (unload classes) 0.1ms",
        "GC(5) Pause Init Update Refs 0.1ms",
        "GC(5) Pause Final Update Refs 0.1ms",
        "GC(5) Pause Degenerated GC (Mark) 100M->50M(256M) 9.0ms",
        "GC(5) Concurrent cleanup (Young) 100M->50M(256M) 0.1ms",
        "Trigger: Handle Allocation Failure",
        "Trigger (Young): GC request (System.gc())",
    ] {
        let found = log(&format!("[7.000s][info][gc] {line}\n"));
        assert_eq!(found.collector, Collector::Shenandoah, "{line}");
    }
    // Without a tag, an application may have printed it.
    assert!(parse("[7.000s] Trigger: Handle Allocation Failure\n".as_bytes()).is_err());
    // A full GC that the file begins with keeps the cause of its trigger.
    let text = caused(
        9,
        7.0,
        "Explicit GC request (System.gc())",
        "Pause Full 232M->97M(256M) 60.0ms",
    );
    assert_eq!(log(&text).events[0].cause.as_deref(), Some("System.gc()"));
}

#[test]
fn the_first_trigger_of_an_untagged_log_is_kept() {
    for time in ["", "[0.5s] "] {
        let start = "Using Shenandoah\nTrigger: Explicit GC request (System.gc())\n";
        let run = format!("{start}GC(0) Pause Full 2M->1M(256M) 6.000ms\n")
            .lines()
            .map(|l| format!("{time}{l}\n"))
            .collect::<String>();
        let log = log(&(run.clone() + &run));
        assert_eq!(log.events.len(), 2);
        for e in &log.events {
            assert_eq!(e.cause.as_deref(), Some("System.gc()"), "{time}");
        }
    }
}

#[test]
fn cancelled_cycles_are_not_unfinished_pauses() {
    let text = format!(
        "\
[1.000s][info][gc,start] GC(0) Concurrent marking (unload classes)
[1.100s][info][gc] Cancelling GC: Allocation Failure
[1.100s][info][gc] GC(0) Cancel marking: Old
{}{}",
        degenerated(1, 1.2, 9.0),
        cycle(2, 3.0)
    );
    let log = shenandoah(&text);
    assert!(
        log.unfinished.is_empty() && log.warnings.is_empty(),
        "{:?}",
        log.warnings
    );
    assert!(verdicts(&text, &no_full_gcs()).starts_with("PASS"));
}

#[test]
fn a_jvm_killed_in_a_pause_fails() {
    for name in [
        "Pause Init Mark (unload classes)",
        "Pause Final Mark (Young)",
        "Pause Final Roots",
        "Pause Init Update Refs",
        "Pause Final Update Refs",
        "Pause Degenerated GC (Mark)",
        "Pause Full",
    ] {
        let text = format!("{}[60.000s][info][gc,start] GC(20) {name}\n", healthy(20));
        let log = shenandoah(&text);
        assert_eq!(log.unfinished.len(), 1, "{name}");
        assert!(name.starts_with(log.unfinished[0].name), "{name}");
        let limits = Limits {
            max_pause_ms: Some(1e6),
            ..Limits::default()
        };
        let checked = verdicts(&text, &limits);
        assert!(checked.starts_with("FAIL"), "{checked}");
    }
}

#[test]
fn a_restart_is_found_without_uptime() {
    let strip = |text: String| -> String {
        text.lines()
            .map(|l| format!("{}\n", l.split_once("s]").unwrap().1))
            .collect()
    };
    let twice = strip(healthy(5)) + &strip(healthy(5));
    let log = parse(twice.as_bytes()).unwrap();
    assert_eq!((log.runs, pauses(&log).len()), (2, 40));
    // Passive mode has only this pause.
    let passive: String = (0..5).map(|id| degenerated(id, id as f64, 2.0)).collect();
    let log = parse(strip(passive).repeat(2).as_bytes()).unwrap();
    assert_eq!((log.runs, pauses(&log).len()), (2, 10));
}

#[test]
fn an_old_cycle_goes_on_while_young_ones_run() {
    // No uptime, so that only GC ids can show a restart.
    let text = "\
[info][gc] Using Shenandoah
[info][gc] GC(5) Pause Init Mark (Young) 0.1ms
[info][gc] GC(6) Concurrent marking (Old) 9.0ms
[info][gc] GC(7) Pause Init Mark (Young) 0.1ms
[info][gc] GC(8) Pause Init Mark (Young) 0.1ms
[info][gc] GC(9) Pause Init Mark (Young) 0.1ms
[info][gc] GC(6) Pause Final Mark (Old) 0.1ms
[info][gc] GC(6) Concurrent cleanup (Old) 100M->90M(256M) 0.1ms
[info][gc] GC(10) Pause Init Mark (Young) 0.1ms
";
    let read = log(text);
    let seen = (read.runs, read.mixed, read.warnings.len());
    assert_eq!(seen, (1, false, 0));
    // The cause stays that of its own trigger.
    let start = "[info][gc] GC(6) Concurrent marking (Old)";
    let trigger =
        "[info][gc] Trigger (Old): Old has overgrown, live at end of previous OLD marking";
    let text = text.replace(start, &format!("{trigger}\n{start}"));
    let read = log(&text);
    let old = read.events.iter().filter(|e| e.gc_id == Some(6));
    let causes: Vec<_> = old.map(|e| e.cause.as_deref()).collect();
    assert_eq!(causes, [Some("Old generation growth"); 2]);
}

#[test]
fn two_jvms_in_one_stream_are_mixed() {
    let mut a = healthy(20);
    let b: Vec<String> = healthy(20).lines().map(|l| l.replace("[", "[9")).collect();
    a = a
        .lines()
        .zip(&b)
        .map(|(a, b)| format!("{a}\n{}\n", b.replace("[9info][9gc", "[info][gc")))
        .collect();
    let log = shenandoah(&a);
    assert!(log.mixed, "{:?}", log.warnings);
    assert_eq!(pauses(&log).len(), 160);
    assert_eq!(log.runs, 1);

    // Passive mode has only this pause.
    let passive: String = (0..20)
        .map(|i| degenerated(i, 100.0 + i as f64, 2.0) + &degenerated(50 + i, 5.0 + i as f64, 2.0))
        .collect();
    let log = shenandoah(&passive);
    assert!(log.mixed, "{:?}", log.warnings);
    assert_eq!(pauses(&log).len(), 40);
}

#[test]
fn a_comparison_shows_pacing_and_does_not_judge_it() {
    let before = summary(&paced_17(&[(1.0, 1000), (2.0, 1000), (3.0, 1000)]));
    let after = summary(&paced_17(&[(1.0, 900_000), (2.0, 900_000), (3.0, 900_000)]));
    let deltas = compare(&before, &after);
    let pacing = deltas
        .iter()
        .find(|d| d.metric == "pacing per minute")
        .unwrap();
    assert!(pacing.after > pacing.before);
    assert_eq!(failures(&deltas, 5.0), [""; 0]);
    let healthy = summary(&healthy(20));
    assert!(
        compare(&healthy, &healthy)
            .iter()
            .all(|d| !d.metric.contains("pacing"))
    );
}

#[test]
fn a_comparison_does_not_claim_that_nothing_waited() {
    let path = fixture("zgc.log");
    let zgc = summarize(&gcsift::parse::parse_files(&[path]).unwrap());
    let deltas = compare(&zgc, &summary(&healthy(20)));
    let stalls: Vec<_> = deltas
        .iter()
        .filter(|d| d.metric.contains("stall"))
        .collect();
    assert!(!stalls.is_empty());
    assert!(stalls.iter().all(|d| d.after.is_none()), "{stalls:?}");
}

/// A cycle logs the heap twice, each time that it frees memory.
#[test]
fn the_heap_chart_counts_a_cycle_once() {
    let page = |cycles| {
        let log = shenandoah(&healthy(cycles));
        report::html(&log, &summarize(&log), &[])
    };
    let small = page(7);
    assert!(small.contains(">7 collections. The highest use was "));
    let passive = shenandoah(&(degenerated(0, 1.0, 9.0) + &degenerated(1, 2.0, 9.0)));
    let passive = report::html(&passive, &summarize(&passive), &[]);
    assert!(passive.contains(">2 collections. The highest use was 250 MB before "));
    let large = page(3000);
    let (before, _) = large.split_once(" of 3,000 collections: ").unwrap();
    let shown = before.rsplit(' ').next().unwrap().replace(',', "");
    assert!(shown.parse::<usize>().unwrap() < 3000, "{shown}");
}

#[test]
fn shenandoah_reports_name_no_other_collector() {
    let texts = [
        healthy(40),
        healthy(8) + &degenerated(8, 9.5, 12.0),
        paced_17(&[(1.0, 900_000), (2.0, 900_000), (3.0, 900_000)]),
        caused(
            9,
            7.0,
            "Explicit GC request (System.gc())",
            "Pause Full 232M->227M(256M) 60.0ms",
        ),
        caused(
            9,
            7.0,
            "Handle Allocation Failure",
            "Pause Full 232M->227M(256M) 60.0ms",
        ),
    ];
    for text in texts {
        let log = shenandoah(&text);
        let s = summarize(&log);
        let f = find(&log, &s);
        for report in [report::text(&s, &f), report::html(&log, &s, &f)] {
            for other in ["ZGC", "G1", "Serial", "Parallel"] {
                assert!(!report.contains(other), "{other}: {report}");
            }
        }
    }
}

/// Counts pauses in the raw text, apart from the parser.
fn raw_pauses(raw: &str) -> Vec<(&str, f64)> {
    raw.lines()
        .filter_map(|l| {
            let (id, msg) = l.split_once("] GC(")?.1.split_once(") ")?;
            let (name, ms) = msg.strip_suffix("ms")?.rsplit_once(' ')?;
            let is_pause = id.bytes().all(|b| b.is_ascii_digit()) && name.starts_with("Pause ");
            is_pause.then(|| (name, ms.parse().unwrap()))
        })
        .collect()
}

#[test]
fn shenandoah_fixtures_match_independent_count() {
    for name in FIXTURES {
        let raw = fs::read_to_string(fixture(name)).unwrap();
        assert!(raw.len() < 122_000, "{name}");
        let expected = raw_pauses(&raw);
        let log = parse(raw.as_bytes()).unwrap();
        let s = summarize(&log);
        let stats = s.pauses.as_ref().unwrap();
        assert_eq!(stats.count, expected.len(), "{name}");
        close(stats.total_ms, expected.iter().map(|(_, ms)| ms).sum());
        close(
            stats.max_ms,
            expected.iter().map(|(_, ms)| *ms).fold(0.0, f64::max),
        );
        let number = |start: &str| {
            expected
                .iter()
                .filter(|(p, _)| p.starts_with(start))
                .count()
        };
        let upgraded = raw.matches("upgrading to Full GC").count()
            + raw.matches(") Cancelling GC: Upgrade To Full GC").count();
        let degenerated = number("Pause Degenerated GC");
        assert!(degenerated > upgraded, "{name}");
        assert_eq!(s.degenerated_gcs, Some(degenerated - upgraded), "{name}");
        assert_eq!(s.full_gcs, number("Pause Full") + upgraded, "{name}");
        assert_eq!((log.runs, log.unrecognized), (1, 0), "{name}");
        assert!(log.unfinished.is_empty() && !log.mixed, "{name}");
        assert_eq!(
            log.safepoints.len(),
            raw.matches("Reaching safepoint: ").count()
        );
        assert_eq!(log.max_heap_kb, [Some(128 << 10)], "{name}");
        // Files of a rotated log, cut anywhere between two lines.
        let dir = tempfile::tempdir().unwrap();
        let half = raw[..raw.len() / 2].rfind('\n').unwrap() + 1;
        let paths = [&raw[..half], &raw[half..]]
            .into_iter()
            .enumerate()
            .map(|(i, part)| {
                let path = dir.path().join(format!("gc.log.{i}"));
                fs::write(&path, part).unwrap();
                path
            });
        let rotated = parse_files(&paths.collect::<Vec<_>>()).unwrap();
        assert_eq!(summarize(&rotated).pauses, s.pauses, "{name}");
        assert_eq!(rotated.runs, 1, "{name}");
    }
}

#[track_caller]
fn close(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
}
