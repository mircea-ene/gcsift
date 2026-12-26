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

const OLD_FULL: &str = "Full (Allocation Failure) 900M->300M(1000M)";
const YOUNG: &str = "Young (Allocation Failure) 900M->300M(1000M) 0.000ms";

/// These pauses, each with a young GC 1 ms after it.
fn with_young<'a>(full_gcs: &[(f64, &'a str)]) -> Vec<(f64, &'a str)> {
    let pairs = full_gcs
        .iter()
        .map(|&(at, full)| [(at, full), (at + 0.001, YOUNG)]);
    pairs.flatten().collect()
}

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
        &["999.000 ms", "1.0% of run time", "Allocation Failure"],
    );
    has(&f.advice, &["Nothing to do"]);
}

#[test]
fn a_long_full_gc_of_parallel_or_serial_is_a_warning() {
    let text = format!("{OLD_FULL} 1000.000ms");
    let f = only(generational_findings("1000M", &[(100.0, &text)]));
    assert_eq!(f.severity, Severity::Warning);
    assert_eq!(f.title, "1 full GC took 1.000 s");
    has(&f.advice, &["-Xmx"]);
    for text in [&f.title, &f.evidence, &f.advice] {
        assert!(
            !text.contains("longest") && !text.contains("they"),
            "{text}"
        );
    }
    let f = only(generational_findings(
        "1000M",
        &[(100.0, &text), (200.0, &text)],
    ));
    has(&f.title, &["2 full GCs, the longest 1.000 s"]);
    has(&f.advice, &["less often"]);
}

#[test]
fn one_full_gc_is_not_described_as_many() {
    // Ordinary, too much of the run time, and while the heap could grow.
    for (at, max) in [
        (100.0, "1000M"),
        (1.0, "1000M"),
        (100.0, "9000M"),
        (1.0, "9000M"),
    ] {
        let text = format!("{OLD_FULL} 100.000ms");
        let found = generational_findings(max, &[(at, &text)]);
        let f = found.iter().find(|f| f.title.contains("full GC")).unwrap();
        for text in [&f.title, &f.evidence, &f.advice] {
            for many in ["longest", "they ", "these", "at most"] {
                assert!(!text.to_lowercase().contains(many), "{text}");
            }
        }
    }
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
        // The run ends at 10 s.
        let pauses: Vec<_> = (1..=10)
            .map(|at| (f64::from(at) - 0.001, text.as_str()))
            .collect();
        let found = generational_findings("1000M", &with_young(&pauses));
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
        only(generational_findings("1000M", &with_young(&pauses))).severity,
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

#[test]
fn metaspace_full_gcs_are_also_judged_by_their_time() {
    let found = |pauses: &[(f64, &str)]| {
        let found = generational_findings("1000M", pauses);
        found
            .into_iter()
            .find(|f| f.title.contains("metaspace"))
            .unwrap()
    };
    let long = "Full (Metadata GC Threshold) 900M->900M(1000M) 5000.000ms";
    let f = found(&[(9000.0, long)]);
    assert_eq!(f.severity, Severity::Warning);
    has(&f.advice, &["-XX:MetaspaceSize", "-XX:MaxMetaspaceSize"]);
    assert!(!f.advice.contains("normal"), "{}", f.advice);

    // Seven that leave no time between.
    let row: Vec<_> = (0..7)
        .map(|n| (100.0 + 0.006 * f64::from(n), METASPACE))
        .collect();
    let f = found(&row);
    assert_eq!(f.severity, Severity::Critical);
    has(&f.evidence, &["5 in a row"]);
    assert!(!f.advice.contains("normal"), "{}", f.advice);

    let often = "Full (Metadata GC Threshold) 9M->9M(1000M) 100.000ms";
    let f = found(&[(1.0, often), (2.0, often), (3.0, often)]);
    assert_eq!(f.severity, Severity::Warning);
    has(&f.evidence, &["10.0% of run time"]);
}

/// A full GC every 100 s that leaves this much of an old generation of this capacity, in kilobytes,
/// in a heap of 300 MB with a young generation of 100 MB, 10 MB of it for each survivor space.
fn old_generation_findings(max_heap: Option<&str>, left: &[(u32, u32)]) -> Vec<Finding> {
    let [parallel, old_jdk, serial] = [
        ("Parallel", "PSYoungGen", "ParOldGen", "(1K)"),
        // Until JDK 12 the capacity was only logged once.
        ("Parallel", "PSYoungGen", "ParOldGen", ""),
        ("Serial", "DefNew", "Tenured", "(1K)"),
    ]
    .map(|(name, young, old, before)| {
        let mut text = format!("[0.000s][info][gc] Using {name}\n");
        if let Some(max) = max_heap {
            text += &format!("[0.000s][info][gc,init] Heap Max Capacity: {max}\n");
        }
        for (id, (after, capacity)) in left.iter().enumerate() {
            let at = (id + 1) * 100;
            let total = (capacity >> 10) + 90;
            let after_mb = after >> 10;
            text += &format!(
                "[{at}.000s][info][gc,heap] GC({id}) {young}: 9K{before}->0K(92160K) Eden: \
                 9K(81920K)->0K(81920K) From: 0K(10240K)->0K(10240K)\n\
                 [{at}.000s][info][gc,heap] GC({id}) {old}: 9K{before}->{after}K({capacity}K)\n\
                 [{at}.000s][info][gc] GC({id}) Pause Full (Allocation Failure) \
                 290M->{after_mb}M({total}M) 9.000ms\n"
            );
        }
        findings_of(&text)
    });
    assert_eq!(parallel, old_jdk);
    assert_eq!(parallel, serial);
    parallel
}

const FULL_OLD: &str = "The old generation stays nearly full after a full GC";

fn full_old(found: &[Finding]) -> Option<&Finding> {
    found.iter().find(|f| f.title == FULL_OLD)
}

#[test]
fn an_old_generation_that_cannot_grow_and_stays_full_is_reported() {
    const MB: u32 = 1024;
    let capacity = 200 * MB;
    for (left, severity) in [
        (160 * MB, None),
        (161 * MB, Some(Severity::Warning)),
        (190 * MB, Some(Severity::Warning)),
        (191 * MB, Some(Severity::Critical)),
    ] {
        // With the maximum, one full GC is enough. Without it, a second one that found the same
        // size makes it likely that the old generation cannot grow, but does not prove it.
        for (max, full_gcs) in [(Some("300M"), 1), (None, 2)] {
            let found = old_generation_findings(max, &vec![(left, capacity); full_gcs]);
            let f = full_old(&found);
            let severity = match max {
                Some(_) => severity,
                None => severity.map(|_| Severity::Warning),
            };
            assert_eq!(f.map(|f| f.severity), severity, "{left} {max:?}");
            if let Some(f) = f {
                let limit = if max.is_some() {
                    "of what it can have"
                } else {
                    "of 200 MB, its largest size in this log"
                };
                has(&f.evidence, &["about", limit]);
                has(&f.advice, &["-Xmx", "leak"]);
                let texts = found.iter().map(|f| f.advice.as_str()).collect::<String>();
                assert!(!texts.contains("Nothing to do"), "{texts}");
            }
        }
    }
    let f = old_generation_findings(None, &[(191 * MB, capacity)]);
    assert_eq!(full_old(&f), None);
}

#[test]
fn an_old_generation_that_can_grow_is_not_full() {
    const MB: u32 = 1024;
    // The JVM shrinks and grows the capacity with what is in use.
    let growing = [(28 * MB, 30 * MB), (28 * MB, 30 * MB), (58 * MB, 60 * MB)];
    for max in [Some("300M"), None] {
        let found = old_generation_findings(max, &growing);
        assert_eq!(full_old(&found), None, "{max:?}");
    }
    // A peak that the next full GCs clean up.
    let peak = [195, 50, 50, 50].map(|left| (left * MB, 200 * MB));
    assert_eq!(
        full_old(&old_generation_findings(Some("300M"), &peak)),
        None
    );
}

#[test]
fn collections_that_are_all_full_gcs_are_a_warning() {
    let full = "Full (Allocation Failure) 274M->198M(291M) 30.000ms";
    let failed = "Young (Allocation Failure) 274M->274M(291M) 0.100ms";
    let freed = "Young (Allocation Failure) 274M->240M(291M) 1.000ms";
    // Serial tries a young GC before each full GC.
    for (cycle, severity) in [
        (vec![full], Severity::Warning),
        (vec![failed, full], Severity::Warning),
        (vec![freed, full], Severity::Info),
    ] {
        let pauses: Vec<_> = (1..=10)
            .map(f64::from)
            .zip(cycle.iter().copied().cycle())
            .collect();
        let f = only(generational_findings("304M", &pauses));
        assert_eq!(f.severity, severity, "{cycle:?}");
        if severity == Severity::Warning {
            has(&f.evidence, &["in a row"]);
            has(&f.advice, &["-Xmx", "leak"]);
        }
    }
}

#[test]
fn advice_to_do_nothing_does_not_contradict_another_finding() {
    // The heap finding.
    let found = generational_findings(
        "1000M",
        &[(
            1000.0,
            "Full (Allocation Failure) 950M->850M(1000M) 300.000ms",
        )],
    );
    assert_eq!(found.len(), 2, "{found:#?}");
    assert_eq!(found[0].severity, Severity::Critical);
    has(&found[1].advice, &["See the other findings"]);
    // The throughput finding, for pauses that are mostly young GCs.
    let young = "Young (Allocation Failure) 900M->300M(1000M) 100.000ms";
    let full = format!("{OLD_FULL} 10.000ms");
    let found = generational_findings("1000M", &[(1.0, young), (2.0, &full)]);
    assert_eq!(found.len(), 2, "{found:#?}");
    has(&found[0].title, &["Throughput"]);
    has(&found[1].advice, &["See the other findings"]);
}

#[test]
fn full_gcs_of_a_heap_that_can_grow_ask_for_a_larger_start() {
    // From a real run with -Xms16m -Xmx1g.
    let pauses = [
        (0.037, "Full (Allocation Failure) 13M->13M(31M) 2.163ms"),
        (0.045, "Full (Allocation Failure) 24M->24M(56M) 3.516ms"),
        (0.060, "Full (Allocation Failure) 43M->43M(100M) 8.087ms"),
        (0.093, "Full (Allocation Failure) 77M->76M(178M) 20.069ms"),
        (0.167, "Full (Allocation Failure) 138M->138M(320M) 42.264ms"),
        (0.300, "Full (Allocation Failure) 247M->247M(571M) 79.342ms"),
    ];
    let found = generational_findings("1G", &pauses);
    assert_eq!(found.len(), 2, "{found:#?}");
    for f in &found {
        assert_eq!(f.severity, Severity::Warning, "{f:#?}");
        has(
            &f.advice,
            &["still grow", "-Xms"][usize::from(!f.title.contains("Throughput"))..],
        );
        for text in ["too small", "leak", "Raise -Xmx"] {
            assert!(!f.advice.contains(text), "{}", f.advice);
        }
    }
    let f = found
        .iter()
        .find(|f| f.title.contains("6 full GCs"))
        .unwrap();
    has(&f.title, &["could still grow"]);
    has(&f.evidence, &["at most 320 MB", "maximum of 1 GB"]);

    // Later, the same is no more than a note.
    let later = pauses.map(|(at, text)| (at * 100.0, text));
    let f = only(generational_findings("1G", &later));
    assert_eq!(f.severity, Severity::Info);
    has(&f.advice, &["normal", "-Xms"]);

    // Without the maximum, the size that the heap reached tells the same.
    let lines = (0..)
        .zip(later)
        .map(|(id, (at, text))| format!("[{at:.3}s][info][gc] GC({id}) Pause {text}\n"));
    let text = format!(
        "[0.000s][info][gc] Using Serial\n{}",
        lines.collect::<String>()
    );
    let f = only(findings_of(&text));
    assert_eq!(f.severity, Severity::Info);
    has(&f.evidence, &["320 MB", "571 MB at another time"]);
}

#[test]
fn a_leak_that_fills_a_grown_heap_stays_critical() {
    let small = "Full (Allocation Failure) 90M->80M(100M) 10.000ms";
    let grown = "Full (Allocation Failure) 990M->700M(1000M) 100.000ms";
    let mut pauses = vec![
        (1.0, small),
        (2.0, "Young (Allocation Failure) 95M->85M(1000M) 1.000ms"),
    ];
    pauses.extend((0..10).map(|n| (100.0 + 0.11 * f64::from(n), grown)));
    let found = generational_findings("1000M", &pauses);
    assert_eq!(found.len(), 2, "{found:#?}");
    assert_eq!(found[0].severity, Severity::Critical);
    has(&found[0].title, &["10 full GCs"]);
    has(&found[0].advice, &["-Xmx", "leak"]);
    assert_eq!(found[1].severity, Severity::Info);
    has(&found[1].title, &["1 full GC while"]);
}

#[test]
fn little_evidence_is_not_critical() {
    // One full GC, and a run of less than a second.
    let full = format!("{OLD_FULL} 140.000ms");
    let short: Vec<_> = (0..4)
        .map(|n| (0.2 + 0.2 * f64::from(n), full.as_str()))
        .collect();
    for pauses in [vec![(0.5, full.as_str())], with_young(&short)] {
        for f in generational_findings("1000M", &pauses) {
            assert_eq!(f.severity, Severity::Warning, "{f:#?}");
        }
    }
}

/// A Parallel log with a full GC every 100 s: its cause, what it leaves in the old generation and
/// the capacity of that, in kilobytes. The young generation has 31 MB and 8 MB for each survivor
/// space.
fn full_gcs_of_parallel(max_heap: Option<&str>, full_gcs: &[(&str, u32, u32)]) -> Vec<Finding> {
    let mut text = "[0.000s][info][gc] Using Parallel\n".to_string();
    if let Some(max) = max_heap {
        text += &format!("[0.000s][info][gc,init] Heap Max Capacity: {max}\n");
    }
    for (id, (cause, after, capacity)) in full_gcs.iter().enumerate() {
        let at = (id + 1) * 100;
        let (after_mb, total) = ((after + 1023) >> 10, (capacity >> 10) + 31);
        text += &format!(
            "[{at}.000s][info][gc,heap] GC({id}) PSYoungGen: 9K(31744K)->0K(31744K) Eden: \
             9K(23040K)->0K(23040K) From: 0K(8704K)->0K(8704K)\n\
             [{at}.000s][info][gc,heap] GC({id}) ParOldGen: 9K({capacity}K)->{after}K({capacity}K)\n\
             [{at}.000s][info][gc] GC({id}) Pause Full ({cause}) \
             {total}M->{after_mb}M({total}M) 9.000ms\n"
        );
    }
    findings_of(&text)
}

const NO_ROOM: &str = "Allocation Failure";

#[test]
fn an_old_generation_that_did_not_grow_for_a_full_gc_has_its_limit() {
    // From a leak with -Xmx200m, where the young generation had shrunk. What the heap can still
    // grow by is only for that.
    let found = full_gcs_of_parallel(Some("200M"), &[(NO_ROOM, 136_694, 136_704); 5]);
    let f = full_old(&found).expect("a finding");
    assert_eq!(f.severity, Severity::Critical);
    has(&f.evidence, &["133.5 MB of its 133.5 MB", "100.0%"]);
    assert!(!f.evidence.contains("161"), "{}", f.evidence);
}

#[test]
fn an_old_generation_that_nothing_asked_to_grow_is_not_full() {
    // From JDK 25 with -Xms64m -Xmx1g: the size is what happened to be in use at a System.gc().
    for cause in ["System.gc()", "Metadata GC Threshold", "Diagnostic Command"] {
        for max in [Some("1G"), None] {
            let requested = (cause, 61_439, 61_440);
            assert_eq!(
                full_old(&full_gcs_of_parallel(max, &[requested; 5])),
                None,
                "{cause}"
            );
            let mixed = [requested, (NO_ROOM, 61_439, 61_440), requested];
            assert_eq!(
                full_old(&full_gcs_of_parallel(max, &mixed)),
                None,
                "{cause}"
            );
        }
    }
    // One that did grow in the end.
    let grown = [
        (NO_ROOM, 61_439, 61_440),
        (NO_ROOM, 61_439, 61_440),
        (NO_ROOM, 61_439, 122_880),
    ];
    assert_eq!(full_old(&full_gcs_of_parallel(Some("1G"), &grown)), None);
}

#[test]
fn an_equal_capacity_is_no_limit_while_the_heap_is_small() {
    // JDK 17 with -Xmx800m: one with -XX:-UseAdaptiveSizePolicy, one with a low
    // -XX:MinHeapFreeRatio. Neither grew between two full GCs, and both could.
    for (cause, after, capacity) in [
        ("Ergonomics", 190_891, 190_976),
        (NO_ROOM, 206_287, 242_672),
    ] {
        let found = full_gcs_of_parallel(Some("800M"), &[(cause, after, capacity); 6]);
        assert_eq!(full_old(&found), None);
        assert!(found.iter().all(|f| f.severity != Severity::Critical));
    }
    // The border is the one below which a heap counts as small: here 150 MB of 200 MB. Below it,
    // an old generation that did not grow is judged by the two thirds that it gets by default.
    for (capacity, severity, share) in [
        (119 << 10, Severity::Critical, "of its 119 MB"),
        (
            118 << 10,
            Severity::Warning,
            "about 88.4% of what it can have",
        ),
    ] {
        let found = full_gcs_of_parallel(Some("200M"), &[(NO_ROOM, capacity - 100, capacity); 6]);
        let f = full_old(&found).expect("a finding");
        assert_eq!(f.severity, severity);
        has(&f.evidence, &[share]);
        let is_small = found.iter().any(|f| f.title.contains("could still grow"));
        assert_eq!(is_small, capacity == 118 << 10);
    }
}

#[test]
fn an_old_generation_with_its_default_part_is_full_in_a_heap_below_its_maximum() {
    // JDK 25 with -Xms128m -Xmx800m -XX:-UseAdaptiveSizePolicy: the young generation stays at
    // 38 MB, so the heap never gets near its maximum. The old generation stopped 1 MB below
    // two thirds of it.
    let found = full_gcs_of_parallel(Some("800M"), &[(NO_ROOM, 545_274, 545_280); 6]);
    let f = full_old(&found).expect("a finding");
    assert_eq!(f.severity, Severity::Critical);
    has(
        &f.evidence,
        &["5 of 6", "532.5 MB", "about 99.8% of what it can have"],
    );
    // One full GC does not show that it stays as it is.
    let found = full_gcs_of_parallel(Some("800M"), &[(NO_ROOM, 545_274, 545_280)]);
    assert_eq!(full_old(&found), None);
}

#[test]
fn an_estimated_limit_is_not_stated_as_a_size() {
    let found = full_gcs_of_parallel(Some("200M"), &[(NO_ROOM, 136_694, 136_704)]);
    let f = full_old(&found).expect("a finding");
    has(
        &f.evidence,
        &["133.5 MB", "about 82.9% of what it can have"],
    );
    assert!(!f.evidence.contains("MB of"), "{}", f.evidence);
}

#[test]
fn full_gcs_of_an_old_generation_with_room_are_a_note() {
    // From a healthy service with -Xms300m -Xmx300m on JDK 25.
    let full = (NO_ROOM, 134_548, 207_872);
    for max in [Some("304M"), None] {
        let f = only(full_gcs_of_parallel(max, &[full; 22]));
        assert_eq!(f.severity, Severity::Info);
        has(&f.title, &["22 full GCs in 22 collections"]);
        has(&f.evidence, &["64.7% full", "22 came in a row"]);
        has(
            &f.advice,
            &[
                "next young GC",
                "too large for the young one",
                "-Xmx",
                "Nothing to do",
            ],
        );
        for guess in ["probably", "leak"] {
            assert!(!f.advice.contains(guess), "{}", f.advice);
        }
    }
}

#[test]
fn time_limits_still_hold_for_an_old_generation_with_room() {
    let line = |id: u32, ms: u32| {
        format!(
            "[{id}00.000s][info][gc,heap] GC({id}) ParOldGen: 9K(200K)->130K(200K)\n\
             [{id}00.000s][info][gc] GC({id}) Pause Full (Allocation Failure) \
             1M->1M(9M) {ms}.000ms\n"
        )
    };
    for (ms, severity, title) in [
        (900, Severity::Info, "in 6 collections"),
        (1000, Severity::Warning, "the longest 1.000 s"),
        (6000, Severity::Warning, "much time"),
    ] {
        let lines: String = (1..=6).map(|id| line(id, ms)).collect();
        let found = findings_of(&format!("[0.000s][info][gc] Using Parallel\n{lines}"));
        let f = found.iter().find(|f| f.title.contains("full GC")).unwrap();
        assert_eq!(f.severity, severity, "{ms}");
        has(&f.title, &[title]);
    }
}

#[test]
fn without_the_old_generation_all_reasons_for_full_gcs_in_a_row_are_named() {
    let full = "Full (Allocation Failure) 207M->131M(291M) 10.000ms";
    let pauses: Vec<_> = (1..=22).map(|at| (f64::from(at), full)).collect();
    let f = only(generational_findings("304M", &pauses));
    assert_eq!(f.severity, Severity::Warning);
    has(
        &f.advice,
        &[
            "is full",
            "too large for the young one",
            "next young GC",
            "-Xmx",
            "leak",
        ],
    );
}

/// Full GCs back to back from this time on, each with this heap line and length.
fn back_to_back(from: f64, full_gcs: &[(&str, f64)]) -> Vec<(f64, String)> {
    let mut at = from;
    let pauses = full_gcs.iter().map(|&(heap, ms)| {
        at += ms / 1000.0 + 0.001;
        (at, format!("Full (Allocation Failure) {heap} {ms:.3}ms"))
    });
    pauses.collect()
}

fn borrowed(pauses: &[(f64, String)]) -> Vec<(f64, &str)> {
    pauses
        .iter()
        .map(|(at, text)| (*at, text.as_str()))
        .collect()
}

#[test]
fn full_gcs_that_pile_up_in_a_heap_that_does_not_grow_are_critical_whatever_its_size() {
    // Leaks with -Xmx800m and -XX:-UseAdaptiveSizePolicy. On JDK 25 the old generation was at its
    // maximum and the young one never grew. On JDK 17 the JVM hardly grew the heap at all.
    for (heap, size) in [
        ("565M->565M(571M)", "571 MB"),
        ("142M->142M(148M)", "148 MB"),
    ] {
        let pauses = back_to_back(17.5, &[(heap, 9.0); 6]);
        let f = only(generational_findings("800M", &borrowed(&pauses)));
        assert_eq!(f.severity, Severity::Critical, "{heap}");
        has(&f.title, &["6 full GCs", "little time to run"]);
        has(
            &f.evidence,
            &["5 in a row", size, "maximum of 800 MB", "did not make room"],
        );
        // The log does not show whether the heap could grow, so neither is ruled out.
        has(&f.advice, &["-Xms", "-Xmx", "leak"]);
        for text in [&f.title, &f.advice] {
            assert!(!text.contains("could still grow"), "{text}");
            assert!(!text.contains("does not help"), "{text}");
        }
    }
    // Steps too small to make room are no way out either.
    let steps = [571, 572, 573, 574, 575].map(|total| format!("{0}M->{0}M({total}M)", total - 6));
    let pauses = back_to_back(17.5, &steps.each_ref().map(|heap| (heap.as_str(), 9.0)));
    let f = only(generational_findings("800M", &borrowed(&pauses)));
    assert_eq!(f.severity, Severity::Critical);
}

#[test]
fn full_gcs_in_a_row_of_a_heap_that_grows_do_not_pile_up() {
    // From a healthy service on JDK 17 with -Xms16m -Xmx800m, after its live data had shrunk.
    let growing = [
        ("366M->57M(165M)", 24.043),
        ("104M->103M(183M)", 8.983),
        ("118M->118M(206M)", 3.339),
        ("137M->137M(235M)", 3.977),
        ("160M->160M(270M)", 8.428),
        ("188M->188M(314M)", 4.400),
    ];
    let pauses = back_to_back(6.05, &growing);
    let f = only(generational_findings("800M", &borrowed(&pauses)));
    assert_eq!(f.severity, Severity::Info);
    has(&f.title, &["could still grow"]);
    assert!(!f.evidence.contains("in a row"), "{}", f.evidence);
    // Much time in a growing heap is still no more than a warning.
    let long = growing.map(|(heap, ms)| (heap, ms * 100.0));
    let found = generational_findings("800M", &borrowed(&back_to_back(6.05, &long)));
    assert_eq!(found.len(), 2, "{found:#?}");
    assert!(found.iter().all(|f| f.severity == Severity::Warning));
}

#[test]
fn a_pile_up_in_a_small_heap_is_judged_by_the_old_generation() {
    // The end of two leaks with -Xmx800m and -XX:-UseAdaptiveSizePolicy. JDK 25 had grown the old
    // generation to its two thirds, JDK 17 had hardly grown it.
    let found = |after: u32, capacity: u32, from: f64| {
        let mut text = "[0.000s][info][gc] Using Parallel\n\
                        [0.000s][info][gc,init] Heap Max Capacity: 800M\n"
            .to_string();
        let (used, total) = ((after >> 10) + 20, (capacity >> 10) + 31);
        for id in 0..6 {
            let at = from + 0.01 * f64::from(id);
            text += &format!(
                "[{at:.3}s][info][gc,heap] GC({id}) ParOldGen: \
                 {after}K({capacity}K)->{after}K({capacity}K)\n\
                 [{at:.3}s][info][gc] GC({id}) Pause Full (Allocation Failure) \
                 {used}M->{used}M({total}M) 9.000ms\n"
            );
        }
        findings_of(&text)
    };
    // Full, so a larger start would not help.
    let full = found(546_290, 546_304, 17.5);
    assert_eq!(full.len(), 2, "{full:#?}");
    for f in &full {
        assert_eq!(f.severity, Severity::Critical);
        has(&f.advice, &["Raise -Xmx", "leak"]);
        assert!(!f.advice.contains("-Xms"), "{}", f.advice);
    }
    has(
        &full[0].title,
        &["6 full GCs left the application little time"],
    );
    has(
        &full_old(&full).expect("a finding").evidence,
        &["533.5 MB", "about 100.0% of what it can have"],
    );
    // Not known to be full: the log does not tell whether the JVM could grow it, so the numbers
    // and both ways out are given.
    // The advice on throughput agrees.
    let slow = found(546_290, 546_304, 0.01);
    let f = slow.iter().find(|f| f.title.contains("Throughput"));
    let advice = &f.expect("a finding").advice;
    has(advice, &["-Xmx"]);
    assert!(!advice.contains("-Xms"), "{advice}");
    let f = only(found(113_785, 114_176, 17.5));
    assert_eq!(f.severity, Severity::Critical);
    has(
        &f.evidence,
        &[
            "maximum of 800 MB",
            "left 111.1 MB in an old generation of 111.5 MB",
        ],
    );
    has(
        &f.advice,
        &["-Xms", "If full GCs still pile up", "-Xmx", "leak"],
    );
}

#[test]
fn advice_for_a_growing_heap_does_not_rule_out_a_larger_maximum() {
    // Nothing in a log shows that more -Xmx would not have helped.
    let full = "Full (Allocation Failure) 140M->139M(148M) 900.000ms";
    let pauses: Vec<_> = (1..=6).map(|n| (10.0 * f64::from(n), full)).collect();
    let found = generational_findings("800M", &pauses);
    let f = found.iter().find(|f| f.title.contains("full GC")).unwrap();
    assert_eq!(f.severity, Severity::Warning);
    has(&f.title, &["could still grow"]);
    has(&f.advice, &["-Xms"]);
    assert!(!f.advice.contains("does not help"), "{}", f.advice);
}
