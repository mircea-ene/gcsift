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
fn a_full_metaspace_is_reported_whatever_mode_frees_it() {
    let of = |trigger: &str| {
        let forecast = "Free (24M) is below minimum threshold (25M)";
        healthy(20).replace(forecast, trigger)
    };
    for trigger in [
        "Implicit GC request (Metadata GC Clear Soft References)",
        "GC request (Metadata GC Clear Soft References)",
    ] {
        let f = finding(&of(trigger), "20 collections to free metaspace");
        assert_eq!(f.severity, Severity::Critical);
        assert!(f.evidence.contains("limit was reached"), "{}", f.evidence);
        assert!(f.advice.contains("-XX:MaxMetaspaceSize"), "{}", f.advice);
        // The log does not show that the application failed.
        assert!(verdicts(&of(trigger), &no_full_gcs()).starts_with("PASS"));
    }
    // Growth is normal.
    assert_eq!(findings(&of("Metadata GC Threshold")), []);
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

/// A degenerated or full GC after a failed allocation, as with `gc*`. `free` is what the log says
/// about free memory right after the failure.
fn after_failure(id: u64, request: &str, free: &str, pause: &str) -> String {
    let at = 30.0 + id as f64;
    let line = |tags: &str, text: &str| format!("[{at:.3}s][info][{tags}] {text}\n");
    let free = if free.is_empty() {
        String::new()
    } else {
        line("gc,free", free)
    };
    let start = pause.split(" 2").next().unwrap();
    [
        line("gc", &format!("Failed to allocate {request}")),
        line("gc", "Trigger: Handle Allocation Failure"),
        free,
        line("gc,start", &format!("GC({id}) {start}")),
        line(
            "gc,free",
            "Free: 200M, Max: 256K regular, 199M humongous, Frag: 1% external",
        ),
        line("gc", &format!("GC({id}) {pause}")),
    ]
    .concat()
}

#[test]
fn a_large_object_without_room_in_one_piece_is_named() {
    const DEGENERATED: &str = "Pause Degenerated GC (Outside of Cycle) 250M->50M(256M) 9.0ms";
    const FULL: &str = "Pause Full 250M->50M(256M) 9.0ms";
    let split = "Free: 48896K, Max: 256K regular, 3072K humongous, Frag: 94% external";
    let lacking = "Free: 4096K, Max: 256K regular, 3072K humongous, Frag: 94% external";
    let fits = "Free: 48896K, Max: 256K regular, 9216K humongous, Frag: 94% external";
    let found = |request: &str, free: &str, pause: &str| {
        let text = healthy(3) + &after_failure(3, request, free, pause);
        let title = if pause == FULL {
            "1 full GC"
        } else {
            "1 degenerated GC"
        };
        finding(&text, title)
    };
    for pause in [DEGENERATED, FULL] {
        let f = found("Shared, 5876K", split, pause);
        assert!(
            f.evidence.contains("large object of 5.7 MB"),
            "{}",
            f.evidence
        );
        assert!(f.evidence.contains("not in one piece"), "{}", f.evidence);
        assert!(!f.evidence.contains("ran out"), "{}", f.evidence);
        assert!(f.advice.contains("large objects"), "{}", f.advice);
        assert!(!f.advice.contains("ConcGCThreads"), "{}", f.advice);
        // Free memory in one piece came later, or the log does not have it: no such claim.
        for free in [fits, ""] {
            let f = found("Shared, 1876K", free, pause);
            assert!(
                f.evidence.contains("large object of 1.8 MB"),
                "{}",
                f.evidence
            );
            assert!(!f.evidence.contains("one piece"), "{}", f.evidence);
            assert!(f.advice.contains("large objects"), "{}", f.advice);
        }
        // Too little was free, or the object was a small one.
        let real = [
            found("Shared, 5876K", lacking, pause),
            found("Shared, 7876K", "", pause),
            found("Shared, 40B", split, pause),
            found("TLAB, 300K", split, pause),
        ];
        for f in real {
            assert!(!f.evidence.contains("large object"), "{}", f.evidence);
            assert!(f.advice.contains("ConcGCThreads"), "{}", f.advice);
        }
    }
    // Most of them decide.
    let mixed = |large: u64| {
        let one = |id: u64| {
            let request = if id < 3 + large {
                "Shared, 5876K"
            } else {
                "Shared, 40B"
            };
            after_failure(id, request, split, DEGENERATED)
        };
        let text = healthy(3) + &(3..8).map(one).collect::<String>();
        finding(&text, "5 degenerated GCs")
    };
    assert!(
        mixed(3).evidence.contains("3 of them"),
        "{}",
        mixed(3).evidence
    );
    assert!(
        mixed(2).evidence.contains("ran out"),
        "{}",
        mixed(2).evidence
    );
}

#[test]
fn a_cause_without_a_name_is_not_shown() {
    let split = "Free: 48896K, Max: 256K regular, 3072K humongous, Frag: 94% external";
    let first = after_failure(
        3,
        "Shared, 5876K",
        split,
        "Pause Degenerated GC (Outside of Cycle) 250M->50M(256M) 9.0ms",
    );
    let trigger = "GC request (unknown GCCause)";
    let full = caused(4, 34.0, trigger, "Pause Full 109M->53M(300M) 13.685ms");
    let text = healthy(3) + &first + &full;
    let report = text_report(&text);
    assert!(!report.contains("unknown GCCause"), "{report}");
    let f = finding(&text, "1 full GC");
    assert!(
        f.evidence.contains("large object of 5.7 MB"),
        "{}",
        f.evidence
    );
    // Another thread can log the failure right after the trigger.
    let failure = "[33.000s][info][gc] Failed to allocate Shared, 5876K\n";
    let stop = "[33.000s][info][gc] Trigger: Handle Allocation Failure\n";
    let swapped = text.replace(&format!("{failure}{stop}"), &format!("{stop}{failure}"));
    assert_ne!(swapped, text);
    let f = finding(&swapped, "1 full GC");
    assert!(
        f.evidence.contains("large object of 5.7 MB"),
        "{}",
        f.evidence
    );
    // Another collection in between makes it unknown again.
    let between = first.clone() + &cycle(4, 33.1) + &caused(5, 34.0, trigger, "Pause Full 1.0ms");
    let f = finding(&(healthy(3) + &between), "1 full GC");
    assert!(!f.evidence.contains("large object"), "{}", f.evidence);
    // Without a failure right before it, nothing is known.
    let f = finding(&(healthy(3) + &full), "1 full GC");
    assert!(f.evidence.contains("no cause logged"), "{}", f.evidence);
    assert!(!f.evidence.contains("large object"), "{}", f.evidence);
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
fn pacing_table(at: f64, threads: &[(&str, u64)]) -> String {
    let line = |text: &str| format!("[{at:.3}s][info][gc,stats] {text}\n");
    let all: u64 = threads.iter().map(|t| t.1).sum();
    let sums = [("<total>", all), ("<average total>", 0)];
    let rows: String = threads
        .iter()
        .chain(&sums)
        .map(|(name, ms)| (name, ms, *ms as f64 / 10.0))
        .map(|(name, ms, pct)| line(&format!("   {ms:>5} of  1000 ms ({pct:>5.1}%): {name}")))
        .collect();
    line("Allocation pacing accrued:") + &rows
}

/// Ten cycles of JDK 17 in 10 s. In each, all of `threads` waited, for these many milliseconds.
fn paced_threads(threads: &[(&str, u64)]) -> String {
    let all: u64 = threads.iter().map(|t| t.1).sum();
    let cycles = (0..10).map(|id| {
        let at = 1.0 + id as f64;
        let row = pacing_row(at, all * 1000);
        format!("{}{row}{}", cycle(id, at - 0.01), pacing_table(at, threads))
    });
    cycles.collect()
}

fn paced_17(rows: &[(f64, u64)]) -> String {
    let rows = rows.iter().enumerate().map(|(id, &(at, us))| {
        format!(
            "[{at:.3}s][info][gc] GC({id}) Pause Init Mark (unload classes) 0.1ms\n{}\
             {}",
            pacing_row(at, us),
            pacing_table(at, &[("main", us / 1000)])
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
fn pacing_is_judged_by_the_worst_thread() {
    let severity = |threads: &[(&str, u64)]| {
        let found = findings(&paced_threads(threads));
        found.first().map(|f| f.severity)
    };
    assert_eq!(severity(&[("main", 45), ("b", 10)]), None);
    assert_eq!(severity(&[("main", 55), ("b", 10)]), Some(Severity::Info));
    assert_eq!(severity(&[("main", 240)]), Some(Severity::Info));
    assert_eq!(severity(&[("main", 260)]), Some(Severity::Warning));
    // Many threads that each lost 1% are no problem, although the sum is 2 times the run time.
    let names: Vec<String> = (0..200).map(|n| format!("Thread-{n}")).collect();
    let many: Vec<(&str, u64)> = names.iter().map(|n| (n.as_str(), 10)).collect();
    let many = paced_threads(&many);
    assert_eq!(findings(&many), []);
    let limits = no_full_gcs();
    assert!(!verdicts(&many, &limits).contains("NOTE"));
    let report = text_report(&many);
    assert!(report.contains("No GC problems found."), "{report}");
    assert!(report.contains("Pacing "), "{report}");

    let text = paced_threads(&[("main", 600), ("b", 900)]);
    let f = finding(&text, "Pacing");
    assert!(
        f.evidence
            .contains("The thread that waited longest lost 90.0% of run time (9.000 s)"),
        "{}",
        f.evidence
    );
    assert!(f.evidence.contains("15.000 s"), "{}", f.evidence);
    let checked = verdicts(&text, &limits);
    assert!(
        checked.contains("NOTE  pacing: 9.000 s, for the thread"),
        "{checked}"
    );
}

#[test]
fn the_wait_of_a_thread_is_measured_against_the_run_time_of_its_jvm() {
    let limits = no_full_gcs();
    // JDK 17 logs the last table after the last cycle, however long the JVM goes on.
    let busy = |ms: u64| paced_threads(&[("main", ms)]);
    let idle = |until: f64| {
        format!(
            "[{until:.3}s][info][safepoint] Safepoint \"Cleanup\", Time since last: 1000 ns, Reaching safepoint: 1000 ns, At safepoint: 1000 ns, Total: 2000 ns\n"
        )
    };
    let text = busy(900) + &idle(300.0);
    let s = summary(&text);
    let share = s.worst_pacing_pct.unwrap();
    assert!((2.9..3.1).contains(&share), "{share}");
    assert_eq!(findings(&text), []);
    assert!(!verdicts(&text, &limits).contains("NOTE"));
    // All places name the same number.
    let text = busy(900) + &idle(50.0);
    let share = "18.0% of run time";
    let f = finding(&text, "Pacing");
    assert_eq!(f.severity, Severity::Info);
    assert!(f.evidence.contains(share), "{}", f.evidence);
    assert!(verdicts(&text, &limits).contains(share));
    assert!(text_report(&text).contains(share));
    // Other JVMs do not make it better, and the worst one decides.
    let runs = [
        &busy(900),
        BANNER,
        &busy(300),
        BANNER,
        &busy(900),
        &idle(300.0),
    ]
    .concat();
    let f = finding(&runs, "Pacing");
    assert_eq!(f.severity, Severity::Warning);
    let share = "90.0% of run time in run 1";
    assert!(f.evidence.contains(share), "{}", f.evidence);
    assert!(verdicts(&runs, &limits).contains(share));
    assert!(text_report(&runs).contains(share));
    // Of the second JVM, the run time counts, although a thread of the first one waited longer.
    let runs = [&busy(900), &idle(300.0), BANNER, &busy(300)].concat();
    let f = finding(&runs, "Pacing");
    let share = "30.0% of run time in run 2 (3.000 s)";
    assert!(f.evidence.contains(share), "{}", f.evidence);
    // Without times there is no share.
    let untimed = |ms: u64| {
        let text = [BANNER, &busy(ms), BANNER, &busy(1)].concat();
        let text: String = text
            .lines()
            .map(|l| format!("{}\n", l.split_once("s]").unwrap().1))
            .collect();
        let log = log(&text);
        let s = summarize(&log);
        assert_eq!(s.worst_pacing_pct, None);
        find(&log, &s)
    };
    assert_eq!(untimed(99), []);
    let found = untimed(900);
    assert_eq!(found[0].severity, Severity::Info);
    assert!(!found[0].evidence.contains('%'), "{}", found[0].evidence);
    assert!(
        found[0].evidence.contains("9.000 s"),
        "{}",
        found[0].evidence
    );
    // The same if it is not clear which run a time belongs to.
    let first = |id: u64, at: f64| format!("[{at:.3}s][info][gc] GC({id}) Pause Full 1.000ms\n");
    let text = busy(900) + &first(50, 5.0) + &first(10, 12.0) + &idle(20.0);
    let s = summary(&text);
    assert_eq!((s.wall_s, s.worst_pacing_pct), (None, None));
    assert_eq!(s.worst_pacing_ms, Some(9000.0));
}

#[test]
fn a_thread_is_followed_by_its_name() {
    let share = |text: &str| summary(text).worst_pacing_pct;
    // New threads in each cycle, more than are followed. One goes on.
    let mut text = String::new();
    for id in 0..40 {
        let at = 1.0 + id as f64;
        let names: Vec<String> = (0..1000).map(|n| format!("t{id}-{n}")).collect();
        let mut threads: Vec<(&str, u64)> = names.iter().map(|n| (n.as_str(), 5)).collect();
        threads.push(("main", 500));
        text += &(cycle(id, at - 0.01) + &pacing_row(at, 5_500_000) + &pacing_table(at, &threads));
    }
    close(share(&text).unwrap(), 50.0);
    // Two threads with one name: neither surely waited longer than the one that waited less.
    let twins = paced_threads(&[("pool", 300), ("pool", 20)]);
    close(share(&twins).unwrap(), 2.0);
    // Each JVM has threads of its own.
    let one = paced_threads(&[("main", 300)]);
    close(share(&(one.clone() + BANNER + &one)).unwrap(), 30.0);
    // Threads of the application are not in the lines of others.
    let quoted = one.replace("[gc,stats]", "[app]");
    assert_eq!(share(&quoted), None);
}

#[test]
fn a_sum_over_all_threads_is_no_warning() {
    let run_time_s = summary(&paced_25(0, &[(1.0, 1), (4.0, 1)])).wall_s.unwrap();
    let found = |share_pct: f64| {
        let us = (run_time_s * share_pct * 1e4) as u64;
        findings(&paced_25(0, &[(1.0, 0), (4.0, us)])).pop()
    };
    assert_eq!(found(4.9), None);
    for share_pct in [5.1, 51.0, 700.0] {
        let f = found(share_pct).unwrap();
        assert_eq!(f.severity, Severity::Info);
        assert!(f.evidence.contains("adds up all threads"), "{}", f.evidence);
        assert!(f.evidence.contains("does not say"), "{}", f.evidence);
    }
    // Without times there is no share.
    let untimed = |us: u64| {
        let text = paced_25(0, &[(1.0, us)]).replace("[1.000s]", "");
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
        text += &pacing_table(100.0 + i as f64, &[("main", 900)]);
        text += &format!(
            "[{}.0s][info][gc] GC({}) Pause Init Mark (unload classes) 0.1ms\n",
            5 + i,
            50 + i
        );
        text += &pacing_row(5.0 + i as f64, 100_000);
    }
    let log = shenandoah(&text);
    assert!(log.mixed);
    assert_eq!(log.worst_pacing, []);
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
    // JDK 17 does log how long each thread waited, all in all.
    assert!(checked.contains("does not log single waits"), "{checked}");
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

/// Lines of a stop that a log with only `-Xlog:gc` has before its end.
const STOPS: [&str; 5] = [
    "Trigger: Handle Allocation Failure\n",
    "Trigger (Young): Handle Allocation Failure\n",
    "GC(20) Cannot finish degeneration, upgrading to Full GC\n",
    "Trigger: Handle Allocation Failure\n[60.000s][info][gc] GC(20) Cancelling GC: Upgrade To Full GC\n",
    "Trigger (Young): Handle Allocation Failure\n[60.000s][info][gc] GC(20) Degenerated GC upgrading to Full GC\n",
];

#[test]
fn a_jvm_killed_in_a_stop_fails_without_start_lines() {
    let limits = Limits {
        max_pause_ms: Some(1e6),
        ..Limits::default()
    };
    for stop in STOPS {
        let killed = format!("{}[60.000s][info][gc] {stop}", healthy(20));
        let checked = verdicts(&killed, &limits);
        assert!(checked.starts_with("FAIL"), "{stop}{checked}");
        assert!(checked.contains("the log ends inside "), "{stop}{checked}");
        assert_eq!(shenandoah(&killed).unfinished[0].count, 1, "{stop}");
        // Another JVM goes on in the same file, with the same GC ids or later ones.
        let end = "GC(20) Pause Degenerated GC (Mark) 250M->50M(256M) 9.0ms\n";
        let next = |at: u32| {
            let stop = stop.replace("60.0", &format!("{at}.0"));
            format!(
                "{}[{at}.000s][info][gc] {stop}[{at}.009s][info][gc] {end}",
                healthy(20)
            )
        };
        // Without a banner, the time alone tells the two apart.
        for (banner, at) in [(BANNER, 60), ("", 62)] {
            let log = shenandoah(&(killed.clone() + banner + &next(at)));
            let unfinished: Vec<_> = log.unfinished.iter().map(|u| (u.run, u.count)).collect();
            assert_eq!(
                (log.runs, unfinished, log.mixed),
                (2, vec![(1, 1)], false),
                "{stop}"
            );
            assert!(!check(&summarize(&log), &limits)[0].pass, "{stop}");
        }
        // And the one that finished is no problem.
        assert!(shenandoah(&next(60)).unfinished.is_empty(), "{stop}");
        assert!(verdicts(&next(60), &limits).starts_with("PASS"), "{stop}");
    }
    // The first GC of a JVM without decorators.
    let first = "Using Shenandoah\nTrigger: Handle Allocation Failure\n";
    assert!(!check(&summarize(&log(first)), &limits)[0].pass);
}

/// Lines of a JVM that started `start_s` seconds after 08:00, with the decorators of `style`.
fn decorated(style: &str, start_s: f64, lines: &[(f64, &str)]) -> String {
    let lines = lines.iter().map(|&(at, msg)| {
        let wall = start_s + at;
        let (minute, second) = ((wall / 60.0) as u32, wall % 60.0);
        let wall = format!("[2026-12-26T08:{minute:02}:{second:06.3}+0200]");
        let decorators = match style {
            "none" => String::new(),
            "uptime" => format!("[{at:.3}s] "),
            "time" => format!("{wall} "),
            "both" => format!("{wall}[{at:.3}s] "),
            _ => format!("[{at:.3}s][info][gc] "),
        };
        format!("{decorators}{msg}\n")
    });
    lines.collect()
}

const STYLES: [&str; 5] = ["none", "uptime", "time", "both", "tags"];

const FIRST_STOP: [(f64, &str); 3] = [
    (0.006, "Using Shenandoah"),
    (0.062, "Cancelling GC: Allocation Failure"),
    (0.063, "Trigger: Handle Allocation Failure"),
];

const HEALTHY_START: [(f64, &str); 6] = [
    (0.005, "Using Shenandoah"),
    (
        1.0,
        "Trigger: Learning 1 of 5. Free (24M) is below initial threshold (25M)",
    ),
    (1.001, "GC(0) Concurrent reset 0.100ms"),
    (1.002, "GC(0) Pause Init Mark (unload classes) 0.100ms"),
    (1.005, "GC(0) Pause Final Mark (unload classes) 0.100ms"),
    (1.006, "GC(0) Concurrent cleanup 60M->20M(256M) 0.100ms"),
];

fn unfinished_pauses(log: &Log) -> u64 {
    log.unfinished.iter().map(|u| u.count).sum()
}

/// The same files one after another in one file, and each in its own.
#[track_caller]
fn unfinished_in(texts: &[String]) -> [u64; 2] {
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let number = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = format!("gcsift-first-{}-{number}", std::process::id());
    let dir = std::env::temp_dir().join(name);
    fs::create_dir_all(&dir).unwrap();
    let files: Vec<PathBuf> = (0..texts.len())
        .map(|n| dir.join(format!("{n}.log")))
        .collect();
    for (file, text) in files.iter().zip(texts) {
        fs::write(file, text).unwrap();
    }
    let apart = parse_files(&files).unwrap();
    fs::remove_dir_all(&dir).unwrap();
    [&log(&texts.concat()), &apart].map(unfinished_pauses)
}

#[test]
fn a_jvm_killed_in_its_first_gc_is_not_forgotten() {
    for style in STYLES {
        let killed = |start_s: f64| decorated(style, start_s, &FIRST_STOP);
        let healthy = |style: &str, start_s: f64| decorated(style, start_s, &HEALTHY_START);
        assert_eq!(unfinished_in(&[killed(0.0)]), [1, 1], "{style}");
        for next in STYLES {
            let texts = [killed(0.0), healthy(next, 30.0)];
            assert_eq!(unfinished_in(&texts), [1, 1], "{style}, then {next}");
            let texts = [healthy(next, 0.0), killed(30.0), healthy(next, 60.0)];
            assert_eq!(unfinished_in(&texts), [1, 1], "{style}, amid {next}");
            let texts = [healthy(next, 0.0), killed(30.0)];
            assert_eq!(unfinished_in(&texts), [1, 1], "{style}, after {next}");
        }
        // A crash loop.
        let texts = [
            killed(0.0),
            killed(10.0),
            killed(20.0),
            healthy(style, 30.0),
        ];
        assert_eq!(unfinished_in(&texts), [3, 3], "{style}");
        // The start of the next JVM took longer than the whole life of this one, and its first GC
        // has the same id.
        let slow = [
            (0.090, "Using Shenandoah"),
            (0.140, "Trigger: Handle Allocation Failure"),
            (
                0.150,
                "GC(0) Pause Degenerated GC (Outside of Cycle) 250M->50M(256M) 9.000ms",
            ),
        ];
        let texts = [killed(0.0), decorated(style, 10.0, &slow)];
        assert_eq!(unfinished_in(&texts), [1, 1], "{style}");
        // It ends with the only GC that it announced.
        let texts = [killed(0.0) + &decorated(style, 0.0, &slow[2..])];
        assert_eq!(unfinished_in(&texts), [0, 0], "{style}");
        // A forecast stops nothing.
        let texts = [
            decorated(style, 0.0, &HEALTHY_START[..2]),
            healthy(style, 30.0),
        ];
        assert_eq!(unfinished_in(&texts), [0, 0], "{style}");
    }
}

#[test]
fn a_jvm_killed_in_its_first_gc_does_not_hide_another_collector() {
    for style in STYLES {
        let next = decorated(
            style,
            30.0,
            &[
                (0.005, "Using G1"),
                (
                    1.0,
                    "GC(0) Pause Young (Normal) (G1 Evacuation Pause) 23M->3M(128M) 1.000ms",
                ),
            ],
        );
        let text = decorated(style, 0.0, &FIRST_STOP) + &next;
        let error = parse(text.as_bytes()).unwrap_err().to_string();
        assert!(error.contains("Shenandoah and G1"), "{style}: {error}");
    }
}

#[test]
fn a_stop_before_the_collector_is_known_is_counted() {
    // The end of a JVM whose first lines are gone, and another one.
    for style in STYLES {
        let end = [
            (100.0, "GC(40) Concurrent marking 3.000ms"),
            (100.001, "Trigger: Handle Allocation Failure"),
        ];
        let texts = [
            decorated(style, 0.0, &end),
            decorated(style, 200.0, &HEALTHY_START),
        ];
        assert_eq!(unfinished_in(&texts), [1, 1], "{style}");
    }
}

#[test]
fn a_second_trigger_is_a_second_stop() {
    let trigger = "Trigger: Handle Allocation Failure";
    let end = "GC(1) Pause Degenerated GC (Outside of Cycle) 250M->50M(256M) 9.000ms";
    let stops = [(2.0, trigger), (9.0, trigger), (9.009, end)];
    for style in STYLES {
        let text = |lines: &[(f64, &str)]| {
            decorated(style, 0.0, &HEALTHY_START) + &decorated(style, 0.0, lines)
        };
        assert_eq!(unfinished_pauses(&log(&text(&stops))), 1, "{style}");
        // At the same time, too: a JVM logs only one before its pause.
        let twice = text(&[(9.0, trigger), (9.001, trigger), (9.010, end)]);
        assert_eq!(unfinished_pauses(&log(&twice)), 1, "{style}");
    }
    // Two JVMs that had run for the same time.
    let text = decorated("both", 0.0, &HEALTHY_START)
        + &decorated("both", 0.0, &stops[1..2])
        + &decorated("both", 3.0, &stops[1..]);
    assert_eq!(unfinished_pauses(&log(&text)), 1);
}

#[test]
fn a_file_that_ends_in_a_stop_fails_when_another_follows() {
    let dir = std::env::temp_dir().join(format!("gcsift-stop-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let (first, second) = (dir.join("a.log"), dir.join("b.log"));
    for stop in STOPS {
        fs::write(
            &first,
            format!("{BANNER}{}[60.000s][info][gc] {stop}", healthy(20)),
        )
        .unwrap();
        fs::write(&second, format!("{BANNER}{}", healthy(30))).unwrap();
        let log = parse_files(&[first.clone(), second.clone()]).unwrap();
        assert_eq!((log.runs, log.unfinished.len()), (2, 1), "{stop}");
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn what_does_not_prove_a_stop_does_not_fail() {
    let text = healthy(20)
        + "[60.000s][info][gc] Failed to allocate TLAB, 22744B\n\
           [60.000s][info][gc] Cancelling GC: Allocation Failure\n\
           [60.001s][info][gc] GC(20) Failed to allocate 80B for evacuation\n\
           [60.001s][info][gc] Trigger: GC request (System.gc())\n\
           [60.001s][info][gc] Cancelling GC: Stopping VM\n";
    assert!(shenandoah(&text).unfinished.is_empty());
    let printed = "[60.000s][info][app] Trigger: Handle Allocation Failure\n";
    assert!(shenandoah(&(healthy(20) + printed)).unfinished.is_empty());
    // Without tags in a log with tags, it is an application's, and so is its clock.
    let log = shenandoah(&(healthy(20) + "[5.000s] Trigger: Handle Allocation Failure\n"));
    assert_eq!((log.runs, log.unfinished.len()), (1, 0));
}

#[test]
fn text_before_the_log_of_another_collector_announces_no_stop() {
    let trigger = "[0.001s] Trigger: Handle Allocation Failure\n";
    let zgc = fs::read_to_string(fixture("zgc.log")).unwrap();
    let start = "[1.000s] GC(0) Pause Full (System.gc())\n";
    let end = "[1.001s] GC(0) Pause Full (System.gc()) 60M->6M(64M) 1.0ms\n";
    let g1 = format!("[0.005s] Using G1\n{start}{end}");
    for text in [&zgc, &g1] {
        assert_eq!(unfinished_pauses(&log(&(trigger.to_string() + text))), 0);
    }
    // A Shenandoah JVM that was killed in a stop and then wrote to the same file as one with G1.
    // The full GC of that one does not end it.
    let stop = trigger.replace("0.001s", "0.999s");
    let text = format!("[0.005s] Using G1\n[0.900s] GC(9) To-space exhausted\n{stop}{start}{end}");
    assert_eq!(unfinished_pauses(&log(&text)), 1);
}

#[test]
fn a_stop_of_a_mixed_log_finds_its_end() {
    for stop in STOPS {
        let other = |at: f64, id: u64| {
            format!("[{at:.3}s][info][gc] GC({id}) Pause Init Mark (unload classes) 0.1ms\n")
        };
        let text = [
            healthy(20),
            format!("[60.000s][info][gc] {stop}"),
            other(5.0, 300),
            "[60.009s][info][gc] GC(20) Pause Degenerated GC (Mark) 250M->50M(256M) 9.5ms\n".into(),
            other(6.0, 301),
        ]
        .concat();
        let log = shenandoah(&text);
        assert_eq!((log.mixed, log.unfinished.len()), (true, 0), "{stop}");
        let full = usize::from(stop.contains("GC(20)"));
        assert_eq!(summarize(&log).full_gcs, full, "{stop}");
    }
}

#[test]
fn an_upgrade_ends_with_its_jvm() {
    // Killed after the line, so that this GC never ends.
    let upgraded = "[1.001s][info][gc] GC(3) Cannot finish degeneration, upgrading to Full GC\n";
    let next = "[1.109s][info][gc] GC(3) Pause Degenerated GC (Mark) 250M->50M(256M) 9.0ms\n";
    let start = "[1.100s][info][gc,start] GC(3) Pause Degenerated GC (Mark)\n";
    for start in ["", start] {
        let s = summary(&[upgraded, BANNER, start, next].concat());
        let counts = (s.runs, s.full_gcs, s.degenerated_gcs);
        assert_eq!(counts, (Some(2), 0, Some(1)));
        assert!(s.incomplete.is_some());
    }
}

#[test]
fn an_upgrade_belongs_to_the_pause_that_started_in_a_mixed_log() {
    let other = "[5.000s][info][gc] GC(300) Pause Init Mark (unload classes) 0.1ms\n";
    let text = [
        healthy(20).as_str(),
        "[60.000s][info][gc,start] GC(20) Pause Degenerated GC (Mark)\n",
        other,
        "[60.004s][info][gc] GC(20) Cancelling GC: Upgrade To Full GC\n",
        other,
        "[60.009s][info][gc] GC(20) Pause Degenerated GC (Mark) 250M->50M(256M) 9.0ms\n",
    ]
    .concat();
    let s = summary(&text);
    assert_eq!((s.full_gcs, s.degenerated_gcs), (1, Some(0)));
    assert_eq!(s.incomplete, None);
}

#[test]
fn a_trigger_of_another_jvm_is_not_taken_for_the_open_pause() {
    let s = summary(
        "\
[60.000s][info][gc] Trigger: Handle Allocation Failure
[60.000s][info][gc,start] GC(20) Pause Degenerated GC (Mark)
[5.000s][info][gc] Trigger: Handle Allocation Failure
[60.009s][info][gc] GC(20) Pause Degenerated GC (Mark) 250M->50M(256M) 9.0ms
[5.000s][info][gc,start] GC(3) Pause Degenerated GC (Mark)
[5.009s][info][gc] GC(3) Pause Degenerated GC (Mark) 250M->50M(256M) 9.0ms
",
    );
    assert_eq!((s.degenerated_gcs, s.incomplete), (Some(2), None));
    // Two stops at once, and the first trigger belongs to the later start.
    let s = summary(
        "\
[5.000s][info][gc] Trigger: Handle Allocation Failure
[60.000s][info][gc] Trigger: Handle Allocation Failure
[60.001s][info][gc,start] GC(20) Pause Degenerated GC (Mark)
[5.001s][info][gc,start] GC(3) Pause Degenerated GC (Mark)
[60.009s][info][gc] GC(20) Pause Degenerated GC (Mark) 250M->50M(256M) 8.0ms
[5.009s][info][gc] GC(3) Pause Degenerated GC (Mark) 250M->50M(256M) 8.0ms
",
    );
    assert_eq!((s.degenerated_gcs, s.incomplete), (Some(2), None));
    let s = summary(
        "\
[5.000s][info][gc] Trigger: Handle Allocation Failure
[60.000s][info][gc] Trigger: Handle Allocation Failure
[5.001s][info][gc,start] GC(3) Pause Degenerated GC (Mark)
[60.001s][info][gc,start] GC(20) Pause Degenerated GC (Mark)
[5.009s][info][gc] GC(3) Pause Degenerated GC (Mark) 250M->50M(256M) 8.0ms
[60.009s][info][gc] GC(20) Pause Degenerated GC (Mark) 250M->50M(256M) 8.0ms
",
    );
    assert_eq!((s.degenerated_gcs, s.incomplete), (Some(2), None));
}

#[test]
fn a_stop_is_only_ended_by_its_own_pause() {
    let trigger = "[1.001s][info][gc] Trigger: Handle Allocation Failure\n";
    let end = "[1.012s][info][gc] GC(3) Pause Degenerated GC (Mark) 250M->50M(256M) 9.0ms\n";
    let unfinished = |text: String| shenandoah(&text).unfinished.len();
    assert_eq!(unfinished([trigger, end].concat()), 0);
    // Each line twice, as from two copies of a log.
    assert_eq!(unfinished([trigger, trigger, end, end].concat()), 0);
    // A busy machine, on which it starts late.
    let late = end.replace("1.012s", "1.900s");
    assert_eq!(unfinished([trigger, &late].concat()), 0);
    // A full GC of the next JVM, much later.
    let full = "[5.000s][info][gc] GC(3) Pause Full 109M->53M(300M) 13.685ms\n";
    let early = "[0.500s][info][gc] GC(0) Pause Init Mark (unload classes) 0.1ms\n";
    assert_eq!(unfinished([trigger, early, full].concat()), 1);
}

#[test]
fn a_collection_that_was_asked_for_does_not_end_the_stop_of_another_jvm() {
    for style in STYLES {
        for request in [
            "Explicit GC request (System.gc())",
            "GC request (System.gc())",
        ] {
            let request = format!("Trigger: {request}");
            let lines = [
                (2.0, "Trigger: Handle Allocation Failure"),
                (9.0, &request),
                (9.020, "GC(1) Pause Full 109M->53M(300M) 13.685ms"),
            ];
            let text = |lines: &[(f64, &str)]| {
                decorated(style, 0.0, &HEALTHY_START) + &decorated(style, 0.0, lines)
            };
            assert_eq!(unfinished_pauses(&log(&text(&lines))), 1, "{style}");
            assert_eq!(unfinished_pauses(&log(&text(&lines[1..]))), 0, "{style}");
        }
        // A forecast comes from another thread of the same JVM, which stops for longer than usual.
        let lines = [
            (2.0, "Trigger (Young): Handle Allocation Failure"),
            (
                2.001,
                "Trigger (Young): Free (0B) is below minimum threshold (26214K)",
            ),
            (
                2.500,
                "GC(1) Pause Degenerated GC (Young) (Mark) 250M->50M(256M) 9.000ms",
            ),
        ];
        let text = decorated(style, 0.0, &HEALTHY_START) + &decorated(style, 0.0, &lines);
        assert_eq!(unfinished_pauses(&log(&text)), 0, "{style}");
    }
}

#[test]
fn a_restart_without_start_lines_does_not_end_the_pause_before_it() {
    let killed = [(0.005, "Using Shenandoah"), (2.0, "GC(0) Pause Full")];
    let next = [
        (0.005, "Using Shenandoah"),
        (2.5, "GC(0) Pause Full 109M->53M(300M) 13.685ms"),
    ];
    for style in STYLES {
        let texts = [
            decorated(style, 0.0, &killed),
            decorated(style, 30.0, &next),
        ];
        assert_eq!(unfinished_in(&texts), [1, 1], "{style}");
    }
    // The banner of another JVM in a mixed log changes nothing for the pause around it, if wall time
    // shows that it goes on. After a banner, uptime can be that of the other one.
    let end = [(2.014, "GC(0) Pause Full 109M->53M(300M) 13.685ms")];
    for (style, expected) in [("both", 0), ("tags", 1)] {
        let around = decorated(style, 0.0, &killed) + BANNER + &decorated(style, 0.0, &end);
        assert_eq!(unfinished_pauses(&log(&around)), expected, "{style}");
    }
}

#[test]
fn pauses_with_one_id_find_their_own_ends() {
    // Two JVMs in one file, where the pause that started last ends last.
    let first = [
        (2.942, "GC(3) Pause Full"),
        (2.955, "GC(3) Pause Full 52M->30M(494M) 13.000ms"),
    ];
    let second = [
        (0.682, "GC(3) Pause Full"),
        (0.695, "GC(3) Pause Full 97M->6M(494M) 13.000ms"),
    ];
    for style in ["both", "tags"] {
        let text = [
            decorated(style, 0.0, &HEALTHY_START),
            decorated(style, 0.0, &first[..1]),
            decorated(style, 2.264, &second[..1]),
            decorated(style, 0.0, &first[1..]),
            decorated(style, 2.264, &second[1..]),
        ];
        assert_eq!(unfinished_pauses(&log(&text.concat())), 0, "{style}");
    }
}

#[test]
fn stops_at_the_same_time_find_their_own_ends() {
    let text = decorated("time", 0.0, &HEALTHY_START)
        + &decorated(
            "time",
            0.0,
            &[
                (2.891, "Trigger: Handle Allocation Failure"),
                (2.914, "Trigger: Handle Allocation Failure"),
                (
                    2.915,
                    "GC(5) Pause Degenerated GC (Mark) 284M->193M(300M) 23.347ms",
                ),
                // Its lower id looks like a restart.
                (
                    2.931,
                    "GC(1) Pause Degenerated GC (Mark) 285M->175M(300M) 17.206ms",
                ),
            ],
        );
    assert_eq!(unfinished_pauses(&log(&text)), 0);
}

#[test]
fn a_large_object_found_room_only_after_memory_changed() {
    // The cycle freed memory after the failure, so its free memory is not what the thread saw.
    let text = healthy(3)
        + "[30.000s][info][gc] GC(3) Pause Init Mark (unload classes) 0.1ms\n\
           [30.001s][info][gc] Failed to allocate Shared, 5876K\n\
           [30.002s][info][gc] GC(3) Concurrent cleanup 250M->240M(256M) 0.1ms\n\
           [30.002s][info][gc,free] Free: 48896K, Max: 256K regular, 3072K humongous, Frag: 9%\n\
           [30.003s][info][gc] Trigger: Handle Allocation Failure\n\
           [30.013s][info][gc] GC(3) Pause Degenerated GC (Evacuation) 240M->50M(256M) 9.0ms\n";
    let f = finding(&text, "1 degenerated GC");
    assert!(f.evidence.contains("large object"), "{}", f.evidence);
    assert!(!f.evidence.contains("one piece"), "{}", f.evidence);
}

#[test]
fn a_jvm_that_fails_again_does_not_hide_the_first_time() {
    let stop = "[1.001s][info][gc] GC(3) Cannot finish degeneration, upgrading to Full GC\n";
    let end = "[1.005s][info][gc] GC(3) Pause Degenerated GC (Mark) 250M->50M(256M) 9.0ms\n";
    // Without a banner, the clocks tell the two apart.
    let early = "[0.500s][info][gc] GC(0) Pause Init Mark (unload classes) 0.1ms\n";
    let again = [stop, end].concat().replace("[1.00", "[30.00");
    let later = |lines: String, date: &str| {
        let lines = lines
            .lines()
            .map(|l| format!("[2026-12-26T{date}:00.000+0000]{l}\n"));
        lines.collect::<String>()
    };
    let dated = [stop, early, stop, end]
        .concat()
        .replacen("1.001s", "0.900s", 1);
    let dated = later(stop.replace("1.001s", "0.900s"), "10:00")
        + &later(dated[stop.len()..].to_string(), "10:05");
    for text in [[stop, early, &again].concat(), dated] {
        let s = summary(&text);
        assert_eq!(
            (s.runs, s.incomplete.is_some(), s.full_gcs),
            (Some(2), true, 1),
            "{text}"
        );
    }
    // JDK 25 logs this before the banner.
    let early = "[0.005s][info][gc] Heuristics ergonomically sets -XX:-ShenandoahPacing\n";
    for text in [
        [stop, BANNER, end].concat(),
        [stop, early, BANNER, end].concat(),
        [stop, early, BANNER, stop, end].concat(),
    ] {
        let s = summary(&text);
        assert_eq!((s.runs, s.incomplete.is_some()), (Some(2), true), "{text}");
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

#[test]
fn a_reminder_does_not_replace_the_reason_for_a_gc() {
    let full = caused(
        3,
        1.0,
        "GC request (System.gc())",
        "Pause Full 60M->6M(64M) 1.0ms",
    );
    let pending = "[1.000s][info][gc] Trigger (Young): GC start is already pending\n";
    let (trigger, rest) = full.split_once('\n').unwrap();
    let with_it = format!("{trigger}\n{pending}{rest}");
    assert_eq!(shenandoah(&with_it).events, shenandoah(&full).events);
    assert_eq!(
        shenandoah(&full).events[0].cause.as_deref(),
        Some("System.gc()")
    );
}
