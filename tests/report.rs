use std::path::Path;

use gcsift::findings::find;
use gcsift::parse::{parse, parse_files};
use gcsift::report;
use gcsift::stats::summarize;
use serde_json::Value;

fn text_of(log: &str) -> String {
    let log = parse(log.as_bytes()).expect("log should parse");
    let s = summarize(&log);
    report::text(&s, &find(&log, &s))
}

fn json_of(log: &str) -> Value {
    let log = parse(log.as_bytes()).expect("log should parse");
    let s = summarize(&log);
    serde_json::from_str(&report::json(&s, &find(&log, &s))).expect("valid JSON")
}

/// The first line that contains `label`.
#[track_caller]
fn line<'a>(text: &'a str, label: &str) -> &'a str {
    text.lines()
        .find(|l| l.contains(label))
        .unwrap_or_else(|| panic!("no `{label}` in:\n{text}"))
}

#[track_caller]
fn in_order(text: &str, parts: &[&str]) {
    let mut at = 0;
    for part in parts {
        at += text[at..]
            .find(part)
            .unwrap_or_else(|| panic!("no `{part}` after byte {at} in:\n{text}"));
    }
}

const FULL: &str = "\
[0.000s][info][gc] Using G1
[0.001s][info][gc,init] Version: 17.0.7+7 (release)
[0.002s][info][gc,init] Heap Max Capacity: 64M
[1.000s][info][gc] GC(0) Pause Young (Normal) (G1 Evacuation Pause) 60M->6M(64M) 1.500ms
[2.000s][info][gc] GC(1) Pause Full (G1 Compaction Pause) 60M->6M(64M) 20.250ms
[2.500s][info][safepoint] Safepoint \"X\", Reaching safepoint: 250000 ns, Total: 30000000 ns
[10.000s][info][gc] GC(2) Pause Remark 6M->6M(64M) 0.250ms
";

#[test]
fn text_comes_in_the_order_that_answers_the_user() {
    let text = text_of(&format!(
        "{FULL}[10.100s][gc] Using G1\n[0.1s][gc] GC(9) Pause Remark 6M->6M(64M) 0.1ms\n"
    ));
    assert!(
        text.starts_with("GC needs attention: 1 critical problem"),
        "{text}"
    );
    in_order(
        &text,
        &[
            "begins at GC(9)",
            "CRITICAL",
            "1 full GC",
            "Advice:",
            "Summary",
            "Pauses by cause",
            "Longest pauses",
        ],
    );
}

#[test]
fn text_shows_all_figures() {
    let text = text_of(FULL);
    for (label, value) in [
        ("Collector", "G1"),
        ("JDK", "17.0.7+7"),
        ("Run time", "10.000 s"),
        ("Throughput", "99.78%"),
        ("GC pauses, total", "22.000 ms"),
        ("Safepoint stops, total", "30.000 ms"),
        ("time to safepoint", "0.250 ms"),
        ("P99", "20.250 ms"),
        ("Full GCs", "1"),
        ("Maximum heap", "64 MB"),
        // 54 MB twice, or none before the first.
        ("Allocation rate", "5.4 MB/s"),
    ] {
        let line = line(&text, label);
        assert!(line.contains(value), "`{value}` is not in `{line}`");
    }
    let longest = text.split("Longest pauses").nth(1).unwrap();
    assert!(longest.contains("uptime"), "{longest}");
    assert!(longest.contains("end of the pause"), "{longest}");
    let rows: Vec<&str> = longest.lines().skip(2).collect();
    assert_eq!(rows.len(), 3, "{longest}");
    for part in ["2.000", "20.250", "Pause Full", "G1 Compaction Pause"] {
        assert!(rows[0].contains(part), "{}", rows[0]);
    }
    assert!(!longest.contains("Run"), "{longest}");
}

#[test]
fn safepoint_lines_for_only_part_of_the_log_are_pointed_out() {
    // Every GC pause is a safepoint stop, so the stops cannot take less time.
    let part = FULL.replace("Total: 30000000 ns", "Total: 3000000 ns");
    let text = text_of(&part);
    let line = line(&text, "Safepoint stops, total");
    assert!(line.contains("3.000 ms (incomplete"), "{line}");
}

#[test]
fn pauses_of_several_runs_carry_the_run_number() {
    let text = text_of(&FULL.repeat(2));
    let longest = text.split("Longest pauses").nth(1).unwrap();
    let rows: Vec<Vec<&str>> = longest
        .lines()
        .skip(1)
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(rows[0][0], "Run");
    assert_eq!((rows[1][0], rows[2][0]), ("1", "2"));
}

#[test]
fn unix_times_are_shown_as_utc_dates() {
    let log = "\
[2026-12-25T20:56:58.000+0200][gc] Using G1
[2026-12-25T20:56:58.635+0200][gc] GC(0) Pause Young (Normal) (G1 Evacuation Pause) 60M->6M(64M) 1.0ms
";
    let text = text_of(log);
    let longest = text.split("Longest pauses").nth(1).unwrap();
    assert!(longest.contains("UTC"), "{longest}");
    assert!(longest.contains("2026-12-25 18:56:58.635"), "{longest}");
    let json = json_of(log);
    assert_eq!(json["summary"]["clock"], "unix_time");
    assert_eq!(json["summary"]["longest"][0]["time"], 1798225018.635);
    assert_eq!(json_of(FULL)["summary"]["clock"], "uptime");
}

#[test]
fn missing_values_are_not_shown_as_zero() {
    let no_clock =
        "[gc] Using G1\n[gc] GC(0) Pause Young (Normal) (G1 Evacuation Pause) 60M->6M(64M) 1.0ms\n";
    let text = text_of(no_clock);
    for (label, option) in [
        ("Run time", "uptime"),
        ("Throughput", "uptime"),
        ("Allocation rate", "uptime"),
        ("Safepoint stops, total", "-Xlog:gc*,safepoint"),
        ("time to safepoint", "-Xlog:gc*,safepoint"),
        ("JDK", "-Xlog:gc*"),
        ("Maximum heap", "-Xlog:gc*"),
    ] {
        let line = line(&text, label);
        assert!(line.contains("not available"), "{line}");
        assert!(line.contains(option), "{line}");
    }
    let summary = &json_of(no_clock)["summary"];
    for field in [
        "jdk",
        "wall_s",
        "clock",
        "throughput_pct",
        "alloc_mb_per_s",
        "safepoint_total_ms",
        "max_time_to_safepoint_ms",
    ] {
        assert_eq!(summary.get(field), Some(&Value::Null), "{field}");
    }
    assert_eq!(summary["max_heap_kb"], serde_json::json!([null]));
}

#[test]
fn a_log_with_only_one_pause_has_no_rates() {
    let end = "[100.000s][gc] GC(9) Pause Full (G1 Compaction Pause) 60M->6M(64M) 5.0ms\n";
    let start = "[99.994s][gc,start] GC(9) Pause Full (G1 Compaction Pause)\n";
    let restarted = "[7.000s][gc] GC(0) Pause Full (G1 Compaction Pause) 60M->6M(64M) 9.0ms\n";
    for log in [
        end.to_string(),
        format!("{start}{end}"),
        format!("{end}{restarted}"),
    ] {
        let text = text_of(&log);
        for label in ["Throughput", "Allocation rate"] {
            let line = line(&text, label);
            assert!(line.contains("not available"), "{line}");
        }
        assert!(!text.contains("0.00%"), "{text}");
        let summary = &json_of(&log)["summary"];
        assert_eq!(summary["throughput_pct"], Value::Null, "{log}");
        assert_eq!(summary["alloc_mb_per_s"], Value::Null, "{log}");
    }
    // Two pauses in a row do fill the time.
    let next = "[100.005s][gc] GC(10) Pause Full (G1 Compaction Pause) 60M->6M(64M) 5.0ms\n";
    assert!(json_of(&format!("{end}{next}"))["summary"]["throughput_pct"].is_number());
}

#[test]
fn different_maximum_heaps_are_all_shown() {
    let run = |max: &str| {
        let max = match max {
            "" => String::new(),
            max => format!("[0.001s][gc,init] Heap Max Capacity: {max}\n"),
        };
        format!(
            "[0.000s][gc] Using G1\n{max}\
             [9.000s][gc] GC(0) Pause Young (Normal) (G1 Evacuation Pause) 60M->6M(64M) 1.0ms\n"
        )
    };
    for (runs, shown) in [
        (vec!["1G"], "1 GB"),
        (vec!["1G", "1G"], "1 GB"),
        // Different sizes that read the same.
        (vec!["1024M", "1025M"], "1 GB"),
        (
            vec!["8G", "1G", "2G"],
            "1 GB to 8 GB, depending on the JVM run",
        ),
        (vec!["1G", "", "1G"], "1 GB (not logged in 1 of 3 JVM runs)"),
    ] {
        let log: String = runs.iter().map(|max| run(max)).collect();
        let text = text_of(&log);
        assert_eq!(
            line(&text, "Maximum heap")
                .trim_start_matches("  Maximum heap")
                .trim(),
            shown
        );
    }
    let json = json_of(&(run("8G") + &run("")));
    assert_eq!(
        json["summary"]["max_heap_kb"],
        serde_json::json!([8 << 20, null])
    );
}

#[test]
fn a_log_without_pauses_is_not_called_healthy() {
    let log = "[0.0s][gc] Using G1\n[9.0s][gc] GC(0) Concurrent Mark Cycle 1.0ms\n";
    let text = text_of(log);
    assert!(text.starts_with("No GC pauses in this log"), "{text}");
    for label in ["GC pauses, total", "Throughput"] {
        let line = line(&text, label);
        assert!(
            line.contains("not available") && line.contains("-Xlog:gc*"),
            "{line}"
        );
    }
    assert!(!text.contains("Longest pauses"), "{text}");
    assert_eq!(json_of(log)["summary"]["pauses"], Value::Null);
}

#[test]
fn the_verdict_follows_the_worst_finding() {
    let pause = |rest: &str| {
        text_of(&format!(
            "[0.0s][gc] Using G1\n[9.0s][gc] GC(0) Pause {rest} 60M->6M(64M) 1.0ms\n"
        ))
    };
    let healthy = pause("Young (Normal) (G1 Evacuation Pause)");
    assert!(
        healthy.starts_with("No GC problems found. Longest pause 1.000 ms"),
        "{healthy}"
    );
    assert!(!healthy.contains("Findings"), "{healthy}");
    let warning = pause("Young (Normal) (Evacuation Failure: Allocation)");
    assert!(
        warning.starts_with("GC needs attention: 1 warning."),
        "{warning}"
    );
    let note = pause("Full (System.gc())");
    assert!(note.starts_with("No GC problems found. 1 note."), "{note}");
}

#[test]
fn a_report_without_all_pauses_says_so() {
    let full = "[8.0s][gc] GC(0) Pause Full (System.gc()) 60M->6M(64M) 1.0ms\n";
    let failed = "[8.0s][gc] GC(0) Pause Young (Normal) (Evacuation Failure: Allocation) \
                  60M->6M(64M) 1.0ms\n";
    let start = "[9.0s][gc,start] GC(1) Pause Full (G1 Compaction Pause)\n";
    let unread = "[9.0s][gc] GC(1) Pause Mystery 9000.000ms\n";
    let ends = "the log ends inside Pause Full";
    for (pause, end, why, headline) in [
        (full, start, ends, " 1 note. Longest pause 1.000 ms"),
        (
            failed,
            start,
            ends,
            " GC needs attention: 1 warning. Longest",
        ),
        ("", start, ends, ""),
        (
            full,
            unread,
            "the log has a pause that could not be read",
            " 2 notes. Longest",
        ),
    ] {
        let log = format!("[0.0s][gc] Using G1\n{pause}{end}");
        let text = text_of(&log).replace('\n', " ");
        let start = format!("The numbers may be incomplete: {why}.{headline}");
        assert!(text.starts_with(&start), "{text}");
        assert_eq!(json_of(&log)["summary"]["incomplete"], why);
    }
    assert_eq!(json_of(FULL)["summary"]["incomplete"], Value::Null);
}

#[test]
fn json_tells_a_mixed_log() {
    assert_eq!(json_of(FULL)["summary"]["mixed"], false);
    let jvm = |at: f64, id: u32| {
        format!("[{at:.3}s][gc] GC({id}) Pause Full (System.gc()) 60M->6M(64M) 1.0ms\n")
    };
    let mixed: String = (0..20)
        .map(|i| jvm(1.0 + f64::from(i), i) + &jvm(100.0 + f64::from(i), 50 + i))
        .collect();
    let json = json_of(&format!("[0.0s][gc] Using G1\n{mixed}"));
    assert_eq!(json["summary"]["mixed"], true);
    assert_eq!(json["summary"]["runs"], Value::Null);
}

#[test]
fn control_characters_from_the_input_do_not_reach_the_terminal() {
    let log = "\
[0.0s][gc] Using G1
[0.0s][gc] Version: 17\u{7}\u{9b}2J (release)
[1.0s][gc] GC(0) Pause Full (Evil\u{8}\u{0}\u{9d}cause) 60M->6M(64M) 1.0ms
";
    let mut log = parse(log.as_bytes()).unwrap();
    // The last two reverse the text after them.
    log.warnings = vec!["a\nb\u{1b}[31m.log is cut off.\u{202e}\u{2067}".to_string()];
    let s = summarize(&log);
    let found = find(&log, &s);
    let text = report::text(&s, &found);
    let json = report::json(&s, &found);
    for output in [&text, &json] {
        let is_bad = |c: &char| c.is_control() && *c != '\n' || "\u{202e}\u{2067}".contains(*c);
        let bad: Vec<char> = output.chars().filter(is_bad).collect();
        assert_eq!(bad, [], "{output}");
    }
    assert!(
        text.contains("Evil") && text.contains("[31m.log is cut off."),
        "{text}"
    );
    let parsed: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["summary"]["warnings"][0], log.warnings[0].as_str());
}

#[test]
fn json_has_the_agreed_shape() {
    let json = json_of(FULL);
    let pause = json["summary"]["longest"][0].as_object().unwrap();
    let mut fields: Vec<_> = pause.keys().map(String::as_str).collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "cause",
            "duration_ms",
            "evacuation_failure",
            "gc_id",
            "heap",
            "kind",
            "name",
            "run",
            "time",
        ]
    );
    assert_eq!(json["schema"], 1);
    let summary = &json["summary"];
    assert_eq!(summary["collector"], "g1");
    assert_eq!(summary["pauses"]["count"], 3);
    assert_eq!(summary["pauses"]["p99_ms"], 20.25);
    assert_eq!(summary["by_cause"][0]["cause"], "G1 Compaction Pause");
    assert_eq!(summary["by_cause"][0]["total_ms"], 20.25);
    assert_eq!(summary["longest"][0]["kind"], "full");
    assert_eq!(summary["warnings"], serde_json::json!([]));
    let finding = &json["findings"][0];
    assert_eq!(finding["severity"], "critical");
    for field in ["title", "evidence", "advice"] {
        assert!(finding[field].is_string(), "{field}");
    }
}

#[test]
fn text_fits_in_100_columns() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut reports: Vec<String> = std::fs::read_dir(fixtures)
        .unwrap()
        .map(|entry| {
            let log = parse_files(&[entry.unwrap().path()]).unwrap();
            let s = summarize(&log);
            report::text(&s, &find(&log, &s))
        })
        .collect();
    assert!(reports.len() >= 5);
    let long = "long cause ".repeat(30);
    // Dates and run numbers take the most room.
    let run = format!(
        "[2026-12-25T20:56:58.000+0200][gc] Using G1\n[2026-12-25T20:56:59.000+0200][gc] GC(123456) \
         Pause Young (Concurrent Start) (G1 Humongous Allocation) 60M->6M(64M) 1.0ms\n\
         [2026-12-25T20:57:59.000+0200][gc] GC(123457) Pause Full ({long}) 60M->6M(64M) 12345.678ms\n"
    );
    reports.push(text_of(&run.repeat(2)));
    for text in reports {
        for line in text.lines() {
            assert!(line.chars().count() <= 100, "{line}");
            assert_eq!(line, line.trim_end());
        }
    }
}

#[test]
fn absurd_heap_sizes_do_not_overflow() {
    let gc = |i| {
        let max = u64::MAX;
        format!("[{i}.0s][gc] GC({i}) Pause Full (System.gc()) {max}K->0K({max}K) 1.0ms\n")
    };
    let log = "[0.0s][gc] Using G1\n".to_string() + &(1..5).map(gc).collect::<String>();
    let rate = &json_of(&log)["summary"]["alloc_mb_per_s"];
    assert!(rate.as_f64().unwrap() > 1e15, "{rate}");
}
