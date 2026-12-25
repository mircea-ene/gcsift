use gcsift::findings::{Finding, Severity, find};
use gcsift::model::Collector;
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
    has(
        &f.advice,
        &[
            "-Xmx",
            "-XX:-G1UseAdaptiveIHOP",
            "-XX:InitiatingHeapOccupancyPercent",
        ],
    );
}

#[test]
fn a_full_gc_without_a_logged_cause_is_critical() {
    let f = only(findings(&["Pause Full 60M->6M(64M) 10.000ms"]));
    assert_eq!(f.severity, Severity::Critical);
    has(&f.title, &["1 full GC"]);
    has(&f.evidence, &["no cause"]);
}

#[test]
fn a_metaspace_full_gc_of_g1_means_that_the_limit_was_reached() {
    let full = "Pause Full (Metadata GC Threshold) 45M->20M(256M) 10.000ms";
    let last = "Pause Full (Metadata GC Clear Soft References) 45M->20M(256M) 10.000ms";
    for (messages, severity) in [
        (vec![full], Severity::Warning),
        (vec![full, full], Severity::Critical),
        (vec![last], Severity::Critical),
    ] {
        let f = only(findings(&messages));
        assert_eq!(f.severity, severity, "{messages:?}");
        has(&f.evidence, &["limit", "OutOfMemoryError: Metaspace"]);
        has(
            &f.advice,
            &[
                "-XX:MaxMetaspaceSize",
                "-XX:CompressedClassSpaceSize",
                "class loader leak",
            ],
        );
        assert!(!f.advice.contains("-XX:MetaspaceSize"), "{}", f.advice);
        assert!(!f.advice.contains("-Xmx"), "{}", f.advice);
    }
}

#[test]
fn periodic_full_gcs_are_a_note() {
    let f = only(findings(&[
        "Pause Full (G1 Periodic Collection) 60M->6M(64M) 10.000ms",
    ]));
    assert_eq!(f.severity, Severity::Info);
    has(&f.advice, &["G1PeriodicGCInterval"]);
    assert!(!f.advice.contains("-Xmx"), "{}", f.advice);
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
fn the_heap_limit_is_that_of_each_run() {
    let run = |max: &str, pause: &str| {
        format!(
            "[0.000s][info][gc] Using G1\n{max}[9.000s][info][gc] GC(0) Pause {pause} 1.000ms\n"
        )
    };
    let max = |size: &str| format!("[0.001s][info][gc,init] Heap Max Capacity: {size}\n");
    let large = "Young (Normal) (G1 Evacuation Pause) 1020M->100M(8192M)";
    let full = "Full (System.gc()) 1020M->1000M(1024M)";
    // With stated maximums, and with only the committed sizes.
    for (large_max, small_max, limit) in [
        (max("8G"), max("1G"), "maximum"),
        (String::new(), String::new(), "committed"),
    ] {
        let (a, b) = (run(&large_max, large), run(&small_max, full));
        for (text, number) in [(format!("{a}{b}"), 2), (format!("{b}{a}"), 1)] {
            let found = findings_of(&text);
            let f = found.iter().find(|f| f.title.contains("nearly full"));
            let f = f.unwrap_or_else(|| panic!("{found:#?}"));
            has(
                &f.evidence,
                &[
                    "1000 MB of 1 GB",
                    &format!("97.7% of the {limit} heap"),
                    &format!("in run {number}"),
                ],
            );
        }
    }
    // One run states its maximum, the other does not.
    let mixed = run(&max("8G"), full) + &run("", large);
    assert!(
        findings_of(&mixed)
            .iter()
            .all(|f| !f.title.contains("nearly full"))
    );
}

fn failed(reason: &str) -> String {
    format!(
        "Pause Young (Normal) (G1 Evacuation Pause) (Evacuation Failure: {reason}) \
         60M->6M(64M) 1.000ms"
    )
}

#[test]
fn evacuation_failures_for_lack_of_space_are_a_warning() {
    for reason in ["Allocation", "Allocation / Pinned"] {
        let failed = failed(reason);
        let f = only(findings(&[HEALTHY, &failed, &failed]));
        assert_eq!(f.severity, Severity::Warning);
        has(&f.evidence, &["2 of 3"]);
        has(&f.advice, &["-Xmx", "-XX:G1ReservePercent"]);
    }
    // JDK 17 gives no reason, on a line of its own.
    let f = only(findings_of(&format!(
        "[0.000s][info][gc] Using G1\n[1.000s][info][gc] GC(0) To-space exhausted\n\
         [1.000s][info][gc] GC(0) {HEALTHY}\n"
    )));
    assert_eq!(f.severity, Severity::Warning);
}

#[test]
fn pinned_regions_are_a_note_without_heap_advice() {
    let pinned = failed("Pinned");
    let f = only(findings(&[HEALTHY, &pinned, &pinned]));
    assert_eq!(f.severity, Severity::Info);
    has(&f.evidence, &["2 of 3", "native code"]);
    for flag in ["-Xmx", "-XX:"] {
        assert!(!f.advice.contains(flag), "{}", f.advice);
    }

    // Only the pauses that lacked space count for the warning.
    let found = findings(&[HEALTHY, &pinned, &pinned, &failed("Allocation")]);
    assert_eq!(found.len(), 2, "{found:#?}");
    assert_eq!(found[0].severity, Severity::Warning);
    has(&found[0].evidence, &["1 of 4"]);
    has(&found[1].evidence, &["2 of 4"]);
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

/// The advice about throughput for these pauses, `(name and cause, ms)`, in 1 s of run time.
fn throughput_advice(pauses: &[(&str, u32)]) -> String {
    let mut text = "[0.000s][info][gc] Using G1\n".to_string();
    for (id, (pause, ms)) in pauses.iter().enumerate() {
        let time = f64::from(id as u32 + 1) / pauses.len() as f64;
        text.push_str(&format!(
            "[{time:.3}s][info][gc] GC({id}) Pause {pause} 60M->6M(64M) {ms}.000ms\n"
        ));
    }
    let found = findings_of(&text);
    let f = found.iter().find(|f| f.title.contains("Throughput"));
    f.unwrap_or_else(|| panic!("{found:#?}")).advice.clone()
}

#[test]
fn throughput_advice_fits_the_main_cause() {
    let young = "Young (Normal) (G1 Evacuation Pause)";
    for (full, concurrent, name) in [
        (
            "Full (Metadata GC Threshold)",
            "Young (Concurrent Start) (Metadata GC Threshold)",
            "etaspace",
        ),
        (
            "Full (System.gc())",
            "Young (Concurrent Start) (System.gc())",
            "System.gc()",
        ),
        (
            "Full (Heap Dump Initiated GC)",
            "Young (Concurrent Start) (Diagnostic Command)",
            "requested from outside",
        ),
        (
            "Full (G1 Periodic Collection)",
            "Young (Concurrent Start) (G1 Periodic Collection)",
            "timer",
        ),
    ] {
        // Nothing shows what started the cycle of this Remark, so it does not count.
        let advice = throughput_advice(&[("Remark", 90), (young, 40), (full, 50)]);
        has(&advice, &[name, "See the finding"]);
        assert!(!advice.contains("-Xmx"), "{advice}");
        // Without a full GC there is no finding to point to.
        let advice = throughput_advice(&[(young, 40), (concurrent, 50)]);
        has(&advice, &[name]);
        assert!(!advice.contains("See the finding"), "{advice}");
        assert!(!advice.contains("-Xmx"), "{advice}");
        assert!(!advice.contains("-XX:MetaspaceSize"), "{advice}");

        has(&throughput_advice(&[(young, 60), (full, 50)]), &["-Xmx"]);
    }

    // Remark and Cleanup belong to the pause that started their cycle.
    let metaspace = "Young (Concurrent Start) (Metadata GC Threshold)";
    let cycle = [
        (young, 40),
        (metaspace, 10),
        (young, 1),
        ("Remark", 30),
        ("Cleanup", 5),
    ];
    has(
        &throughput_advice(&cycle),
        &["Metaspace", "including the marking pauses it triggers"],
    );
    // Without a cycle there are no marking pauses to speak of.
    let advice = throughput_advice(&[(young, 40), ("Full (Metadata GC Threshold)", 50)]);
    assert!(!advice.contains("marking"), "{advice}");

    // The heap size matters less than the region size here.
    let humongous = "Young (Concurrent Start) (G1 Humongous Allocation)";
    let advice = throughput_advice(&[(young, 40), (humongous, 50)]);
    has(&advice, &["large objects", "-XX:G1HeapRegionSize"]);
    assert!(!advice.contains("-Xmx"), "{advice}");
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
        "Pause Young (Normal) (Evacuation Failure: Allocation) (G1 Evacuation Pause) 60M->6M(64M) 1.0ms",
        "Pause Full (G1 Compaction Pause) 60M->60M(64M) 1.000ms",
    ]);
    let severities: Vec<_> = found.iter().map(|f| f.severity).collect();
    use Severity::*;
    assert_eq!(severities, [Critical, Critical, Warning, Info, Info]);
}

/// Parsers for other collectors come later, so their events are made here.
#[test]
fn advice_fits_the_collector() {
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

/// The findings of a Parallel log and of a Serial log with these lines, which must be the same.
fn generational_findings(max_heap: &str, pauses: &[(f64, &str)]) -> Vec<Finding> {
    let [parallel, serial] = ["Parallel", "Serial"].map(|name| {
        let mut text = format!("[0.000s][info][gc] Using {name}\n");
        text += &format!("[0.000s][info][gc,init] Heap Max Capacity: {max_heap}\n");
        for (id, (at, pause)) in pauses.iter().enumerate() {
            text += &format!("[{at:.3}s][info][gc] GC({id}) Pause {pause}\n");
        }
        findings_of(&text)
    });
    assert_eq!(parallel, serial);
    for f in &parallel {
        for text in [&f.title, &f.evidence, &f.advice] {
            assert!(!text.contains("G1"), "{text}");
        }
    }
    parallel
}

const OLD_FULL: &str = "Full (Ergonomics) 900M->300M(1000M)";

#[test]
fn rare_full_gcs_are_ordinary_for_parallel_and_serial() {
    // 1 s in 100 s, each under 1 s.
    let pauses = [1.0, 2.0, 100.0].map(|at| (at, format!("{OLD_FULL} 333.000ms")));
    let f = only(generational_findings(
        "1000M",
        &pauses.each_ref().map(|(at, text)| (*at, text.as_str())),
    ));
    assert_eq!(f.severity, Severity::Info);
    has(&f.title, &["3 full GCs"]);
    has(
        &f.evidence,
        &["999.000 ms", "1.0% of run time", "Ergonomics"],
    );
    has(&f.advice, &["Nothing to do"]);
}

#[test]
fn a_long_full_gc_of_parallel_or_serial_is_a_warning() {
    let text = format!("{OLD_FULL} 1000.000ms");
    let f = only(generational_findings("1000M", &[(100.0, &text)]));
    assert_eq!(f.severity, Severity::Warning);
    has(&f.title, &["1 full GC"]);
    has(&f.advice, &["-Xmx"]);
}

#[test]
fn frequent_full_gcs_of_parallel_or_serial_are_judged_by_their_share_of_time() {
    for (ms, severity, share) in [
        (50, Severity::Info, "5.0%"),
        (51, Severity::Warning, "5.1%"),
        (250, Severity::Warning, "25.0%"),
        (251, Severity::Critical, "25.1%"),
    ] {
        let text = format!("{OLD_FULL} {ms}.000ms");
        let pauses: Vec<_> = (1..=10).map(|at| (f64::from(at), text.as_str())).collect();
        let found = generational_findings("1000M", &pauses);
        let f = found.iter().find(|f| f.title.contains("full GC")).unwrap();
        assert_eq!(f.severity, severity, "{ms}");
        has(&f.evidence, &[share]);
    }
}

#[test]
fn full_gcs_that_pile_up_at_the_end_are_critical() {
    // Fine for a day, then nothing but full GCs for a second.
    let text = format!("{OLD_FULL} 160.000ms");
    let pauses: Vec<_> = (0..5)
        .map(|n| (86_400.0 + 0.2 * f64::from(n), text.as_str()))
        .collect();
    let f = only(generational_findings("1000M", &pauses));
    assert_eq!(f.severity, Severity::Critical);
    has(
        &f.evidence,
        &["5 in a row", "83.2%", "less than 0.1% of run time"],
    );
    // With as much time between them as they take, the application goes on.
    let pauses: Vec<_> = (0..5)
        .map(|n| (86_400.0 + 0.32 * f64::from(n), text.as_str()))
        .collect();
    assert_eq!(
        only(generational_findings("1000M", &pauses)).severity,
        Severity::Info
    );
}

#[test]
fn without_times_full_gcs_are_judged_by_their_number() {
    let young = "Pause Young (Allocation Failure) 60M->6M(64M) 1.000ms\n";
    let full = "Pause Full (Allocation Failure) 60M->6M(64M) 1.000ms\n";
    for (pauses, severity) in [
        ([young, young, full], Severity::Info),
        ([young, full, full], Severity::Warning),
    ] {
        let lines = (0..)
            .zip(pauses)
            .map(|(id, pause)| format!("[gc] GC({id}) {pause}"));
        let text = format!("[gc] Using Serial\n{}", lines.collect::<String>());
        assert_eq!(only(findings_of(&text)).severity, severity);
    }
}

const METASPACE: &str = "Full (Metadata GC Threshold) 9M->9M(1000M) 5.000ms";

#[test]
fn metaspace_growth_at_startup_is_normal_for_parallel_and_serial() {
    // A real start with 6000 classes has four in the first second.
    let mut pauses: Vec<_> = [0.2, 0.3, 0.4, 0.7].map(|at| (at, METASPACE)).to_vec();
    pauses.push((60.0, "Young (Allocation Failure) 60M->6M(1000M) 1.000ms"));
    let f = only(generational_findings("1000M", &pauses));
    assert_eq!(f.severity, Severity::Info);
    has(&f.title, &["4 full GCs", "metaspace"]);
    has(&f.advice, &["-XX:MetaspaceSize", "startup"]);
    assert!(!f.advice.contains("-Xmx"), "{}", f.advice);
}

#[test]
fn metaspace_full_gcs_are_counted_for_each_run() {
    let run = |ids: u32| -> String {
        let line = |id| format!("[{id}.500s][info][gc] GC({id}) Pause {METASPACE}\n");
        let lines: String = (0..ids).map(line).collect();
        format!("[0.000s][info][gc] Using Parallel\n{lines}")
    };
    // Eight runs with a normal start each.
    let f = only(findings_of(&run(4).repeat(8)));
    assert_eq!(f.severity, Severity::Info);
    let f = only(findings_of(&(run(4) + &run(8))));
    assert_eq!(f.severity, Severity::Warning);
}

#[test]
fn metaspace_full_gcs_that_go_on_are_a_warning_for_parallel_and_serial() {
    let pauses = |n: u32| {
        (1..=n)
            .map(|at| (f64::from(at) * 60.0, METASPACE))
            .collect::<Vec<_>>()
    };
    let f = only(generational_findings("1000M", &pauses(7)));
    assert_eq!(f.severity, Severity::Info);
    let f = only(generational_findings("1000M", &pauses(8)));
    assert_eq!(f.severity, Severity::Warning);
    has(&f.advice, &["class loader"]);
    assert!(!f.evidence.contains("limit was reached"), "{}", f.evidence);
}

#[test]
fn a_reached_metaspace_limit_is_critical_for_parallel_and_serial() {
    let last_resort = "Full (Metadata GC Clear Soft References) 9M->9M(1000M) 5.000ms";
    let f = only(generational_findings(
        "1000M",
        &[(59.0, METASPACE), (60.0, last_resort)],
    ));
    assert_eq!(f.severity, Severity::Critical);
    has(
        &f.evidence,
        &["limit was reached", "OutOfMemoryError: Metaspace"],
    );
    has(
        &f.advice,
        &[
            "-XX:MaxMetaspaceSize",
            "-XX:CompressedClassSpaceSize",
            "class loader leak",
        ],
    );
}
