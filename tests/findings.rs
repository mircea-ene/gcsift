use gcsift::findings::{Finding, Severity, find};
use gcsift::parse::parse;
use gcsift::stats::summarize;

/// The findings of a G1 log with these messages, one per second from uptime 1 s on.
fn findings(messages: &[&str]) -> Vec<Finding> {
    let mut text = "[0.000s][info][gc] Using G1\n".to_string();
    for (at, message) in (1..).zip(messages) {
        text.push_str(&format!("[{at}.000s][info][gc] GC({at}) {message}\n"));
    }
    findings_of(&text)
}

fn findings_of(text: &str) -> Vec<Finding> {
    let log = parse(text.as_bytes()).expect("log should parse");
    find(&log, &summarize(&log))
}

fn only(mut found: Vec<Finding>) -> Finding {
    assert_eq!(found.len(), 1, "{found:#?}");
    found.remove(0)
}

#[track_caller]
fn has(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "`{part}` is not in `{text}`");
    }
}

const HEALTHY: &str = "Pause Young (Normal) (G1 Evacuation Pause) 60M->6M(64M) 1.000ms";

#[test]
fn a_healthy_log_has_no_findings() {
    assert_eq!(findings(&[HEALTHY; 20]), []);
}

#[test]
fn full_gcs_for_lack_of_room_are_one_critical_finding() {
    let f = only(findings(&[
        "Pause Full (G1 Compaction Pause) 60M->6M(64M) 10.000ms",
        "Pause Full (G1 Compaction Pause) 60M->6M(64M) 30.000ms",
        "Pause Full (G1 Humongous Allocation) 60M->6M(64M) 20.000ms",
        HEALTHY,
        HEALTHY,
        HEALTHY,
        HEALTHY,
        HEALTHY,
        HEALTHY,
        HEALTHY,
        HEALTHY,
        HEALTHY,
    ]));
    assert_eq!(f.severity, Severity::Critical);
    has(&f.title, &["3 full GCs"]);
    has(
        &f.evidence,
        &[
            "60.000 ms",
            "30.000 ms",
            "G1 Compaction Pause (2)",
            "G1 Humongous Allocation (1)",
        ],
    );
    has(&f.advice, &["-Xmx", "-XX:InitiatingHeapOccupancyPercent"]);
}

#[test]
fn a_full_gc_without_a_logged_cause_is_critical() {
    let f = only(findings(&["Pause Full 60M->6M(64M) 10.000ms"]));
    assert_eq!(f.severity, Severity::Critical);
    has(&f.title, &["1 full GC"]);
    has(&f.evidence, &["no cause"]);
}

#[test]
fn one_metaspace_full_gc_is_a_note_without_heap_advice() {
    let f = only(findings(&[
        "Pause Full (Metadata GC Threshold) 45M->20M(256M) 10.000ms",
    ]));
    assert_eq!(f.severity, Severity::Info);
    has(&f.title, &["metaspace"]);
    has(&f.advice, &["-XX:MetaspaceSize", "-XX:MaxMetaspaceSize"]);
    assert!(!f.advice.contains("-Xmx"), "{}", f.advice);
}

#[test]
fn repeated_metaspace_full_gcs_are_critical_and_hint_at_a_leak() {
    for second in ["Metadata GC Threshold", "Metadata GC Clear Soft References"] {
        let f = only(findings(&[
            "Pause Full (Metadata GC Threshold) 45M->20M(256M) 10.000ms",
            &format!("Pause Full ({second}) 45M->20M(256M) 10.000ms"),
        ]));
        assert_eq!(f.severity, Severity::Critical, "{second}");
        has(&f.title, &["2 full GCs"]);
        has(&f.advice, &["class loader leak", "-XX:MaxMetaspaceSize"]);
        assert!(!f.advice.contains("-Xmx"), "{}", f.advice);
    }
}

#[test]
fn one_metaspace_full_gc_in_each_run_is_still_a_note() {
    let run = "\
[0.000s][info][gc] Using G1
[5.000s][info][gc] GC(0) Pause Full (Metadata GC Threshold) 45M->20M(256M) 10.000ms
";
    assert_eq!(only(findings_of(&run.repeat(2))).severity, Severity::Info);
}

#[test]
fn a_metaspace_full_gc_that_clears_soft_references_is_critical() {
    let f = only(findings(&[
        "Pause Full (Metadata GC Clear Soft References) 45M->20M(256M) 10.000ms",
    ]));
    assert_eq!(f.severity, Severity::Critical);
}

#[test]
fn full_gcs_requested_by_system_gc_are_a_note() {
    let f = only(findings(&[
        "Pause Full (System.gc()) 60M->6M(64M) 10.000ms",
        "Pause Full (System.gc()) 60M->6M(64M) 10.000ms",
    ]));
    assert_eq!(f.severity, Severity::Info);
    has(&f.title, &["2 full GCs", "System.gc()"]);
    has(&f.advice, &["caller", "-XX:+ExplicitGCInvokesConcurrent"]);
}

#[test]
fn full_gcs_requested_by_a_tool_are_a_note() {
    for cause in [
        "Diagnostic Command",
        "Heap Dump Initiated GC",
        "Heap Inspection Initiated GC",
        "JvmtiEnv ForceGarbageCollection",
    ] {
        let f = only(findings(&[&format!(
            "Pause Full ({cause}) 60M->6M(64M) 10.000ms"
        )]));
        assert_eq!(f.severity, Severity::Info, "{cause}");
        has(&f.title, &["requested from outside"]);
        has(&f.evidence, &[cause]);
    }
}

#[test]
fn full_gcs_with_different_reasons_are_told_apart() {
    let found = findings(&[
        "Pause Full (System.gc()) 60M->6M(64M) 10.000ms",
        "Pause Full (G1 Compaction Pause) 60M->6M(64M) 10.000ms",
        "Pause Full (Heap Dump Initiated GC) 60M->6M(64M) 10.000ms",
    ]);
    let severities: Vec<_> = found.iter().map(|f| f.severity).collect();
    assert_eq!(
        severities,
        [Severity::Critical, Severity::Info, Severity::Info]
    );
}

/// The finding about the heap, for a log that states `max` and has one requested full GC.
fn nearly_full(max: &str, heap: &str) -> Option<Finding> {
    let found = findings_of(&format!(
        "[0.000s][info][gc] Using G1\n{max}\
         [1.000s][info][gc] GC(0) Pause Full (System.gc()) {heap} 1.000ms\n\
         [2.000s][info][gc] GC(1) Pause Young (Normal) (G1 Evacuation Pause) 6M->6M(100M) 1.000ms\n"
    ));
    found.into_iter().find(|f| f.title.contains("nearly full"))
}

#[test]
fn a_heap_over_80_percent_full_after_a_full_gc_is_critical() {
    let f = nearly_full("", "100M->81M(100M)").unwrap();
    assert_eq!(f.severity, Severity::Critical);
    has(
        &f.evidence,
        &["81 MB", "100 MB", "81.0% of the committed heap"],
    );
    has(&f.advice, &["-Xmx", "leak", "heap dump"]);
    assert_eq!(nearly_full("", "100M->80M(100M)"), None);
}

#[test]
fn a_heap_that_can_still_grow_is_not_nearly_full() {
    // Nearly full of what is committed at that moment, but not of what was committed later.
    assert_eq!(nearly_full("", "61M->55M(61M)"), None);

    let max = |size: &str| format!("[0.001s][info][gc,init] Heap Max Capacity: {size}\n");
    assert_eq!(nearly_full(&max("4G"), "100M->99M(100M)"), None);
    assert_eq!(nearly_full(&max("100M"), "80M->80M(80M)"), None);
    let f = nearly_full(&max("100M"), "90M->81M(90M)").unwrap();
    has(&f.evidence, &["81.0% of the maximum heap"]);
}

#[test]
fn extreme_heap_sizes_do_no_harm() {
    assert_eq!(nearly_full("", "0K->0K(0K)"), None);
    let huge = "18446744073709551615K";
    let f = nearly_full("", &format!("{huge}->{huge}({huge})")).unwrap();
    has(&f.evidence, &["100.0% of the committed heap"]);
}

#[test]
fn evacuation_failures_are_a_warning() {
    let failed = "Pause Young (Normal) (Evacuation Failure: Allocation) (G1 Evacuation Pause) \
                  60M->6M(64M) 1.000ms";
    let f = only(findings(&[HEALTHY, failed, failed]));
    assert_eq!(f.severity, Severity::Warning);
    has(&f.evidence, &["2 of 3"]);
    has(&f.advice, &["-Xmx", "-XX:G1ReservePercent"]);
}

#[test]
fn humongous_collections_are_a_warning_from_a_tenth_of_all_collections() {
    let humongous = "Pause Young (Concurrent Start) (G1 Humongous Allocation) 60M->6M(64M) 1.000ms";
    let mut messages = vec![HEALTHY; 9];
    messages.push(humongous);
    // Not collections. Counting them would bring the share below a tenth.
    messages.push("Pause Remark 6M->6M(64M) 1.000ms");
    messages.push("Pause Cleanup 6M->6M(64M) 1.000ms");
    let f = only(findings(&messages));
    assert_eq!(f.severity, Severity::Warning);
    has(&f.evidence, &["1 of 10 collections (10.0%)"]);
    has(&f.advice, &["-XX:G1HeapRegionSize"]);

    messages.push(HEALTHY);
    assert_eq!(findings(&messages), []);
}

#[test]
fn throughput_below_95_percent_is_a_warning() {
    let log = |ms: &str| {
        format!(
            "[0.000s][info][gc] Using G1\n[10.000s][info][gc] GC(0) \
             Pause Young (Normal) (G1 Evacuation Pause) 60M->6M(64M) {ms}ms\n"
        )
    };
    let f = only(findings_of(&log("510.000")));
    assert_eq!(f.severity, Severity::Warning);
    has(&f.title, &["94.90%"]);
    has(&f.evidence, &["510.000 ms", "10.000 s"]);
    has(&f.advice, &["-Xmx", "allocat"]);
    assert_eq!(findings_of(&log("500.000")), []);
}

#[test]
fn a_long_time_to_safepoint_is_a_warning() {
    let log = |ns: &str| {
        format!(
            "[0.000s][info][gc] Using G1\n[1.000s][info][safepoint] Safepoint \"G1Collect\", \
             Time since last: 1 ns, Reaching safepoint: {ns} ns, At safepoint: 1 ns, Total: {ns} ns\n"
        )
    };
    let f = only(findings_of(&log("100000001")));
    assert_eq!(f.severity, Severity::Warning);
    has(&f.evidence, &["100.000 ms", "1 of 1"]);
    has(&f.advice, &["before GC starts", "GC tuning"]);
    assert_eq!(findings_of(&log("100000000")), []);
}

#[test]
fn unrecognized_lines_are_a_note() {
    let f = only(findings(&[HEALTHY, "Pause Strange 1.000ms"]));
    assert_eq!(f.severity, Severity::Info);
    has(&f.title, &["1 GC line"]);
    has(&f.advice, &["incomplete", "report"]);
}

#[test]
fn the_most_severe_findings_come_first() {
    let found = findings(&[
        "Pause Strange 1.000ms",
        "Pause Full (System.gc()) 60M->6M(64M) 1.000ms",
        "Pause Young (Normal) (Evacuation Failure: Pinned) (G1 Evacuation Pause) 60M->6M(64M) 1.0ms",
        "Pause Full (G1 Compaction Pause) 60M->60M(64M) 1.000ms",
    ]);
    let severities: Vec<_> = found.iter().map(|f| f.severity).collect();
    use Severity::*;
    assert_eq!(severities, [Critical, Critical, Warning, Info, Info]);
}

/// Parsers for other collectors come later, so their events are made here.
#[test]
fn advice_fits_the_collector() {
    use gcsift::model::Collector;
    let text = "\
[0.000s][info][gc] Using G1
[1.000s][info][gc] GC(0) Pause Full (Allocation Failure) 60M->60M(64M) 900.000ms
[2.000s][info][gc] GC(1) Pause Full (System.gc()) 60M->6M(64M) 1.000ms
[3.000s][info][gc] GC(2) Pause Young (Normal) (Evacuation Failure: Allocation) 60M->6M(64M) 1.0ms
";
    let mut log = parse(text.as_bytes()).unwrap();
    for collector in [
        Collector::Parallel,
        Collector::Serial,
        Collector::Zgc,
        Collector::Shenandoah,
    ] {
        log.collector = collector;
        let found = find(&log, &summarize(&log));
        assert_eq!(found.len(), 5, "{found:#?}");
        for f in &found {
            assert!(!f.advice.contains("G1"), "{collector}: {}", f.advice);
            assert!(
                !f.advice.contains("InitiatingHeap"),
                "{collector}: {}",
                f.advice
            );
        }
        let explicit = found
            .iter()
            .find(|f| f.title.contains("System.gc()"))
            .unwrap();
        assert_eq!(
            explicit.advice.contains("ExplicitGCInvokesConcurrent"),
            collector == Collector::Shenandoah,
            "{collector}"
        );
    }
}
