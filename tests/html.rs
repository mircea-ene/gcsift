use std::path::Path;

use gcsift::findings::find;
use gcsift::model::{Clock, Collector, EvacuationFailure, Event, Heap, Kind, Log, Stalls};
use gcsift::parse::{parse, parse_files};
use gcsift::report;
use gcsift::stats::summarize;

const MAX_BYTES: usize = 2_000_000;
const MAX_POINTS: usize = 4000;

/// The page for a log, after checks that every page must pass.
#[track_caller]
fn page_of(log: &Log) -> String {
    let s = summarize(log);
    let page = report::html(log, &s, &find(log, &s));
    assert_well_formed(&page);
    assert!(page.len() < MAX_BYTES, "{} bytes", page.len());
    for bad in ["NaN", "=\"inf", "-inf", "<script", "<link", "url("] {
        assert!(!page.contains(bad), "`{bad}` in the page");
    }
    page
}

#[track_caller]
fn page(log: &str) -> String {
    page_of(&parse(log.as_bytes()).expect("log should parse"))
}

/// Every element is closed, in the right order.
#[track_caller]
fn assert_well_formed(page: &str) {
    let mut open: Vec<&str> = Vec::new();
    for tag in page.split('<').skip(1) {
        let (tag, _) = tag.split_once('>').expect("a tag ends");
        if tag.starts_with('!') || tag.ends_with('/') || tag.starts_with("meta") {
            continue;
        }
        if let Some(name) = tag.strip_prefix('/') {
            assert_eq!(open.pop(), Some(name), "wrong end tag");
        } else {
            open.push(tag.split_whitespace().next().unwrap());
        }
    }
    assert_eq!(open, [""; 0], "not closed");
}

/// The part of the page with one chart: `pauses`, `heap` or `lengths`.
#[track_caller]
fn chart<'a>(page: &'a str, id: &str) -> &'a str {
    let start = page
        .find(&format!("<figure id=\"{id}\">"))
        .unwrap_or_else(|| panic!("no chart `{id}`"));
    let len = page[start..].find("</figure>").unwrap();
    &page[start..start + len]
}

/// What a reader sees, with single spaces. Leaves out charts.
fn visible(page: &str) -> String {
    let body = page.split_once("<body>").unwrap().1;
    let mut text = String::new();
    for (i, part) in body.split('<').enumerate() {
        let shown = if i == 0 {
            part
        } else {
            part.split_once('>').unwrap().1
        };
        text.push_str(shown);
        text.push(' ');
    }
    for (entity, plain) in [
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&amp;", "&"),
    ] {
        text = text.replace(entity, plain);
    }
    words(&text)
}

fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// x in percent and y of the marks of one kind in the chart of pauses.
fn marks(page: &str, kind: &str) -> Vec<(f64, f64)> {
    let number = |tag: &str, name: &str| -> f64 {
        let value = tag.split_once(&format!(" {name}=\"")).unwrap().1;
        value
            .split(['%', '"'])
            .next()
            .unwrap()
            .parse()
            .expect("a number")
    };
    chart(page, "pauses")
        .split(&format!("<use href=\"#{kind}\""))
        .skip(1)
        .map(|tag| (number(tag, "x"), number(tag, "y")))
        .collect()
}

fn event(i: usize, ms: f64) -> Event {
    Event {
        run: 1,
        gc_id: Some(i as u64),
        time: Some(i as f64 + 1.0),
        kind: Kind::Young,
        name: "Pause Young (Normal)".to_string(),
        cause: Some("G1 Evacuation Pause".to_string()),
        duration_ms: ms,
        heap: Some(Heap {
            before_kb: 60 << 10,
            after_kb: 6 << 10,
            total_kb: Some(64 << 10),
        }),
        old_generation: None,
        evacuation_failure: None,
        allocated_kb: None,
        large_object: None,
    }
}

fn log_of(events: Vec<Event>) -> Log {
    let runs = events.iter().map(|e| e.run).max().unwrap_or(1);
    Log {
        collector: Collector::G1,
        jdk: None,
        runs,
        wall_s: Some(events.len() as f64 + 1.0),
        clock: Some(Clock::Uptime),
        events,
        stalls: Stalls::default(),
        pacing_ms: None,
        worst_pacing: Vec::new(),
        safepoints: Vec::new(),
        unrecognized: 0,
        unread_pauses: 0,
        unfinished: Vec::new(),
        mixed: false,
        times_unclear: false,
        cut_off: false,
        missing_file: false,
        may_have_gc: true,
        warnings: Vec::new(),
        max_heap_kb: vec![Some(64 << 10); runs as usize],
    }
}

const START: &str = "\
[0.000s][info][gc] Using G1
[0.001s][info][gc,init] Version: 17.0.7+7 (release)
[0.002s][info][gc,init] Heap Max Capacity: 64M
";
const FULL: &str = "\
[1.000s][info][gc] GC(0) Pause Young (Normal) (G1 Evacuation Pause) 60M->6M(64M) 1.500ms
[2.000s][info][gc] GC(1) Pause Full (G1 Compaction Pause) 60M->7M(64M) 20.250ms
[10.000s][info][gc] GC(2) Pause Remark 6M->6M(64M) 0.250ms
";

#[test]
fn nothing_is_loaded_from_elsewhere() {
    let page = page(&format!("{START}{FULL}"));
    for bad in ["http://", "https://", "src=", "@import"] {
        assert!(!page.contains(bad), "`{bad}` in the page");
    }
    assert!(page.contains(
        "<meta http-equiv=\"Content-Security-Policy\" \
         content=\"default-src 'none'; style-src 'unsafe-inline'\">"
    ));
}

#[test]
fn everything_in_the_text_report_is_in_the_page() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut logs: Vec<Log> = std::fs::read_dir(fixtures)
        .unwrap()
        .map(|entry| parse_files(&[entry.unwrap().path()]).unwrap())
        .collect();
    assert!(logs.len() >= 5);
    let warned =
        format!("{START}{FULL}[10.1s][gc] Using G1\n[0.1s][gc] GC(9) Pause Remark 0.1ms\n");
    let no_clock = "[gc] Using G1\n[gc] GC(0) Pause Full (System.gc()) 60M->6M(64M) 1.0ms\n";
    let no_pause = "[0.0s][gc] Using G1\n[9.0s][gc] GC(0) Concurrent Mark Cycle 1.0ms\n";
    for log in [&warned, no_clock, no_pause] {
        logs.push(parse(log.as_bytes()).unwrap());
    }
    for log in logs {
        let s = summarize(&log);
        let text = report::text(&s, &find(&log, &s)).replace("\n  - ", "\n ");
        let page = visible(&page_of(&log));
        // The charts come between the findings and the summary.
        let (before, after) = text.split_once("\nSummary\n").unwrap();
        let before = words(before);
        let after = format!("Summary {}", words(after));
        assert!(page.contains(&before), "no\n{before}\nin\n{page}");
        assert!(page.contains(&after), "no\n{after}\nin\n{page}");
    }
}

#[test]
fn text_from_the_log_cannot_become_markup() {
    let evil = "<script>alert('1')</script>\"&\u{7}\u{202e}<img src=x>";
    let mut e = event(0, 5.0);
    e.kind = Kind::Full;
    e.name = evil.to_string();
    e.cause = Some(evil.to_string());
    let mut log = log_of(vec![e]);
    log.jdk = Some(evil.to_string());
    log.warnings = vec![format!("{evil}.log is\ncut off.")];
    let page = page_of(&log);
    let escaped = "&lt;script&gt;alert(&#39;1&#39;)&lt;/script&gt;&quot;&amp;\u{fffd}\u{fffd}&lt;img src=x&gt;";
    // Warning, finding, JDK, cause and longest pause.
    assert!(page.matches(escaped).count() >= 5, "{page}");
    assert!(chart(&page, "pauses").contains("&lt;script&gt;"));
    assert!(!page.contains("<img"));
    assert!(page.contains(".log is cut off."), "{page}");
    assert!(
        !page.contains(|c: char| c.is_control() && c != '\n'),
        "{page}"
    );
}

#[test]
fn a_huge_log_stays_small_and_keeps_what_matters() {
    let mut events: Vec<Event> = (0..200_000)
        .map(|i| event(i, 1.0 + (i % 7) as f64))
        .collect();
    events[77_777].duration_ms = 123.456;
    // Shorter than the young pauses around it.
    events[100_003].kind = Kind::Full;
    events[100_003].duration_ms = 0.777;
    for i in 0..500 {
        events[150_000 + i].evacuation_failure = Some(EvacuationFailure::Space);
        events[150_000 + i].duration_ms = 0.5;
    }
    let page = page_of(&log_of(events));
    let pauses = chart(&page, "pauses");
    assert!(pauses.contains("123.456 ms"));
    assert!(pauses.contains("0.777 ms"));
    assert_eq!(marks(&page, "full").len(), 1);
    assert_eq!(marks(&page, "failure").len(), 500);
    assert!(pauses.contains("All evacuation failures are shown"));
    let drawn = marks(&page, "young").len() + 1;
    assert!((1000..=MAX_POINTS).contains(&drawn), "{drawn}");
    assert!(pauses.contains("of 200,000 pauses"), "{pauses}");
    // Two points for each collection.
    let heap = chart(&page, "heap");
    assert!(heap.matches("<rect").count() <= MAX_POINTS / 2);
    assert!(heap.contains("of 200,000 collections"));
}

#[test]
fn a_small_log_is_drawn_completely() {
    let page = page_of(&log_of((0..4000).map(|i| event(i, 1.0)).collect()));
    assert_eq!(marks(&page, "young").len(), 4000);
    assert!(!chart(&page, "pauses").contains("of 4,000 pauses"));
}

#[test]
fn close_marks_have_no_outlines_that_would_cover_others() {
    let is_outlined = |n: usize| {
        let page = page_of(&log_of((0..n).map(|i| event(i, 1.0)).collect()));
        chart(&page, "pauses").contains("outlined")
    };
    assert!(is_outlined(50));
    assert!(!is_outlined(1000));
}

#[test]
fn thousands_of_runs_with_failures_everywhere_stay_small() {
    let events: Vec<Event> = (0..300_000)
        .map(|i| {
            let mut e = event(i % 50, 1.0 + (i % 11) as f64);
            e.run = (i / 50) as u32 + 1;
            e.kind = [Kind::Young, Kind::Mixed, Kind::Full, Kind::Remark][i % 4];
            e.cause = Some(format!("\"\"\"\"\"\"{}", "<&>".repeat(200)));
            e.evacuation_failure = Some(EvacuationFailure::Both);
            e
        })
        .collect();
    let mut log = log_of(events);
    for (run, max) in log.max_heap_kb.iter_mut().enumerate() {
        *max = Some((64 << 10) + run as u64);
    }
    let page = page_of(&log);
    let kinds = ["young", "mixed", "full", "other"];
    let drawn: usize = kinds.iter().map(|kind| marks(&page, kind).len()).sum();
    assert!((1000..=MAX_POINTS).contains(&drawn), "{drawn}");
    let failures = marks(&page, "failure").len();
    assert!(
        chart(&page, "pauses").contains("of 300,000 evacuation failures"),
        "{failures}"
    );
}

#[test]
fn many_different_causes_stay_small() {
    let events = (0..50_000)
        .map(|i| Event {
            cause: Some(format!("cause {i} {}", "long ".repeat(20))),
            ..event(i, 1.0)
        })
        .collect();
    let page = page_of(&log_of(events));
    assert!(page.contains("49,900 more causes"), "{page}");
}

#[test]
fn pauses_are_placed_by_time_and_length() {
    let page = page(&format!("{START}{FULL}"));
    assert_eq!(marks(&page, "young").len(), 1);
    assert_eq!(marks(&page, "other").len(), 1);
    let (young, full) = (marks(&page, "young")[0], marks(&page, "full")[0]);
    assert!((young.0 - 10.0).abs() < 0.1, "{young:?}");
    assert!((full.0 - 20.0).abs() < 0.1, "{full:?}");
    assert!(full.1 < young.1, "longer is higher: {full:?} {young:?}");
    let pauses = chart(&page, "pauses");
    for part in [
        "JVM uptime",
        "20.250 ms",
        "Pause Full, G1 Compaction Pause",
        "GC 1",
    ] {
        assert!(pauses.contains(part), "no `{part}` in {pauses}");
    }
    assert!(!pauses.contains("Run 1"), "{pauses}");
}

#[test]
fn runs_come_one_after_the_other() {
    let run = format!("{START}{FULL}");
    let page = page(&run.repeat(3));
    let full: Vec<f64> = marks(&page, "full").iter().map(|m| m.0).collect();
    for (x, expected) in full.iter().zip([6.67, 40.0, 73.33]) {
        assert!((x - expected).abs() < 0.1, "{full:?}");
    }
    for id in ["pauses", "heap"] {
        let chart = chart(&page, id);
        for label in ["Run 1", "Run 2", "Run 3"] {
            assert!(chart.contains(label), "{chart}");
        }
        assert_eq!(chart.matches("class=\"divider\"").count(), 2);
        assert!(chart.contains("one after the other"), "{chart}");
        assert!(chart.contains("uptime within its run"), "{chart}");
    }
    // A line of its own for each run.
    let heap = chart(&page, "heap");
    let before = heap.split_once("class=\"before\" d=\"").unwrap().1;
    let before = before.split_once('"').unwrap().0;
    assert_eq!(before.matches('M').count(), 3, "{before}");
}

#[test]
fn without_times_the_axis_counts_events() {
    let log = "[gc] Using G1\n\
        [gc] GC(0) Pause Young (Normal) (G1 Evacuation Pause) 60M->6M(64M) 1.0ms\n\
        [gc] GC(1) Pause Young (Normal) (G1 Evacuation Pause) 60M->6M(64M) 2.0ms\n";
    let page = page(log);
    let x: Vec<f64> = marks(&page, "young").iter().map(|m| m.0).collect();
    assert_eq!(x, [25.0, 75.0]);
    assert!(!page.contains("over time"), "{page}");
    for id in ["pauses", "heap"] {
        let chart = chart(&page, id);
        assert!(chart.contains("event number"), "{chart}");
        assert!(chart.contains("no times in this log"), "{chart}");
    }
}

#[test]
fn mixed_logs_count_events_and_join_no_points() {
    let mut log = log_of((0..10).map(|i| event(i, 1.0)).collect());
    log.mixed = true;
    let page = page_of(&log);
    let heap = chart(&page, "heap");
    assert!(heap.contains("event number"), "{heap}");
    assert!(heap.contains("several JVMs are mixed"), "{heap}");
    assert_eq!(heap.matches("<circle class=\"after\"").count(), 10);
    assert!(heap.contains("class=\"after\" d=\"\""), "{heap}");
}

#[test]
fn unix_times_are_shown_in_utc() {
    let line = |time: &str, id| {
        format!(
            "[2026-12-25T{time}+0200][gc] GC({id}) Pause Young (Normal) (G1 Evacuation Pause) \
             60M->6M(64M) 1.0ms\n"
        )
    };
    let page = page(&format!(
        "[2026-12-25T20:00:00.000+0200][gc] Using G1\n{}{}",
        line("20:00:00.500", 0),
        line("20:40:00.000", 1)
    ));
    let pauses = chart(&page, "pauses");
    assert!(pauses.contains("time in UTC"), "{pauses}");
    assert!(pauses.contains(">18:10<"), "{pauses}");
    assert!(pauses.contains("2026-12-25 18:40:00.000 UTC"), "{pauses}");
}

#[test]
fn short_and_very_long_pauses_are_readable_together() {
    let mut events: Vec<Event> = (0..100).map(|i| event(i, 0.02)).collect();
    events.push(event(100, 20_000.0));
    let page = page_of(&log_of(events));
    assert!(chart(&page, "pauses").contains("log scale"));
    let lengths = chart(&page, "lengths");
    for label in ["0.02 to 0.05 ms", "500 ms to 1 s", "20 to 50 s"] {
        assert!(lengths.contains(label), "no `{label}` in {lengths}");
    }
    assert!(!lengths.contains("0.01 to 0.02 ms"), "{lengths}");
    // Lengths that are alike need no log scale.
    let page = page_of(&log_of((1..9).map(|i| event(i, i as f64)).collect()));
    assert!(!chart(&page, "pauses").contains("log scale"));
}

#[test]
fn a_lone_pause_and_pauses_of_no_length_are_drawn() {
    for ms in [[0.0].as_slice(), &[5.0], &[0.0, 0.0], &[0.0, 0.001, 900.0]] {
        for clock in [None, Some(Clock::Uptime), Some(Clock::UnixTime)] {
            let mut events: Vec<Event> =
                ms.iter().enumerate().map(|(i, &ms)| event(i, ms)).collect();
            for e in &mut events {
                e.time = clock.map(|_| 1.8e9);
            }
            let mut log = log_of(events);
            log.clock = clock;
            assert_eq!(marks(&page_of(&log), "young").len(), ms.len());
        }
    }
}

#[test]
fn runs_that_take_no_time_are_not_drawn_over_each_other() {
    let events = (0..3)
        .map(|i| Event {
            run: i + 1,
            time: Some(1.8e9 + f64::from(i)),
            ..event(0, 0.0)
        })
        .collect();
    let mut log = log_of(events);
    log.clock = Some(Clock::UnixTime);
    let x: Vec<f64> = marks(&page_of(&log), "young").iter().map(|m| m.0).collect();
    assert!(x[0] < x[1] && x[1] < x[2], "{x:?}");
}

#[test]
fn missing_charts_say_why() {
    let no_pause = page("[0.0s][gc] Using G1\n[9.0s][gc] GC(0) Concurrent Mark Cycle 1.0ms\n");
    for id in ["pauses", "lengths"] {
        let chart = chart(&no_pause, id);
        assert!(chart.contains("not available"), "{chart}");
        assert!(chart.contains("no pauses in this log"), "{chart}");
        assert!(!chart.contains("<svg"), "{chart}");
    }
    assert!(chart(&no_pause, "heap").contains("not available"));
    let events = vec![Event {
        heap: None,
        ..event(0, 1.0)
    }];
    let page = page_of(&log_of(events));
    assert!(chart(&page, "heap").contains("no heap sizes"));
    assert!(chart(&page, "pauses").contains("<svg"));
}

#[test]
fn charts_have_a_title_and_a_description() {
    let page = page(&format!("{START}{FULL}"));
    for id in ["pauses", "heap", "lengths"] {
        let chart = chart(&page, id);
        let label = format!("aria-labelledby=\"{id}-title {id}-desc\"");
        assert!(chart.contains(&label), "{chart}");
        for part in [
            format!("<title id=\"{id}-title\">"),
            format!("<desc id=\"{id}-desc\">"),
        ] {
            assert_eq!(page.matches(&part).count(), 1, "{part}");
        }
    }
}

#[test]
fn the_maximum_heap_is_drawn_if_it_is_known_and_near() {
    let at = |max: Option<u64>| {
        let mut log = log_of(vec![event(0, 1.0), event(1, 1.0)]);
        log.max_heap_kb = vec![max];
        let page = page_of(&log);
        chart(&page, "heap").to_string()
    };
    let near = at(Some(100 << 10));
    assert!(near.contains("class=\"limit\""), "{near}");
    assert!(near.contains("Maximum heap 100 MB"), "{near}");
    let far = at(Some(64 << 20));
    assert!(!far.contains("class=\"limit\""), "{far}");
    assert!(far.contains("64 GB"), "{far}");
    let unknown = at(None);
    assert!(!unknown.contains("class=\"limit\""), "{unknown}");
    assert!(
        unknown.contains("maximum heap is not in this log"),
        "{unknown}"
    );
}

/// JVM runs with a full GC every `length / 4` seconds, the last at `length`.
fn runs_of(lengths: &[f64]) -> Log {
    let mut events = Vec::new();
    for (run, length) in lengths.iter().enumerate() {
        for quarter in 1..=4 {
            events.push(Event {
                run: run as u32 + 1,
                kind: Kind::Full,
                time: Some(length * f64::from(quarter) / 4.0),
                ..event(quarter as usize, 0.0)
            });
        }
    }
    let mut log = log_of(events);
    log.wall_s = Some(lengths.iter().sum());
    log
}

/// A run number over the chart of pauses.
struct RunLabel {
    run: usize,
    text: String,
    /// In percent.
    x: f64,
    /// The least width of the chart, in pixels, at which it is shown, and the one from which it is
    /// not shown any more.
    from: f64,
    below: Option<f64>,
}

fn run_labels(page: &str) -> Vec<RunLabel> {
    let labels = chart(page, "pauses")
        .split("<text class=\"run from-")
        .skip(1);
    labels
        .map(|label| {
            let (widths, rest) = label.split_once("\" x=\"").unwrap();
            let (x, rest) = rest.split_once('%').unwrap();
            let text = rest.split_once('>').unwrap().1.split_once('<').unwrap().0;
            let (from, below) = match widths.split_once(" below-") {
                Some((from, below)) => (from, Some(below.parse().unwrap())),
                None => (widths, None),
            };
            RunLabel {
                run: text.trim_start_matches("Run ").parse().unwrap(),
                text: text.to_string(),
                x: x.parse().unwrap(),
                from: from.parse().unwrap(),
                below,
            }
        })
        .collect()
}

/// What a chart of this width shows of HTML with `from-` and `below-` classes.
fn shown_at(html: &str, width: f64) -> String {
    let is_hidden = |tag: &str| {
        let class = tag.split('"').nth(1).unwrap_or_default();
        class.split(' ').any(|c| {
            let bound = |prefix| c.strip_prefix(prefix).map(|n| n.parse::<f64>().unwrap());
            bound("from-").is_some_and(|n| width < n) || bound("below-").is_some_and(|n| width >= n)
        })
    };
    let (mut text, mut open) = (String::new(), Vec::new());
    for part in html.split('<') {
        let (tag, after) = part.split_once('>').unwrap_or(("", part));
        if tag.starts_with("span") {
            open.push(is_hidden(tag));
        } else if tag == "/span" {
            open.pop().unwrap();
        }
        if !open.contains(&true) {
            text.push_str(after);
        }
    }
    text
}

#[test]
fn the_caption_says_which_run_numbers_the_chart_shows() {
    let mixed: Vec<f64> = (0..50).map(|i| f64::from(i % 7 + 1) * 100.0).collect();
    for lengths in [
        vec![100.0; 2],
        vec![3600.0, 3.0, 7200.0],
        vec![100.0; 8],
        vec![100.0; 20],
        vec![100.0; 50],
        vec![100.0; 60],
        mixed,
    ] {
        let page = page_of(&runs_of(&lengths));
        let labels = run_labels(&page);
        for width in (200..1100).step_by(4).map(f64::from) {
            let is_shown =
                |l: &&RunLabel| width >= l.from && l.below.is_none_or(|below| width < below);
            let count = labels.iter().filter(is_shown).count();
            let says = match count {
                0 => " JVM runs are too narrow for their numbers.",
                n if n < lengths.len() => {
                    " JVM runs are numbered at the top, except those too narrow for it."
                }
                _ => " JVM runs are numbered at the top.",
            };
            for id in ["pauses", "heap"] {
                let caption = shown_at(&caption(&page, id), width);
                assert!(caption.ends_with(says), "{count} at {width} px: {caption}");
                assert_eq!(caption.matches("JVM runs are").count(), 1, "{caption}");
            }
        }
    }
    // A phone with 320 pixels leaves 288 for the chart.
    let page = page_of(&runs_of(&[100.0; 2]));
    assert!(run_labels(&page).iter().all(|l| l.from <= 288.0));
}

#[test]
fn a_run_number_stands_only_over_its_own_run() {
    let fifty: Vec<f64> = (0..50)
        .map(|i| if i % 10 == 9 { 900.0 } else { 9.0 })
        .collect();
    for (lengths, labelled) in [
        (vec![3600.0, 3.0, 7200.0], vec![1, 3]),
        (vec![3600.0, 0.0, 7200.0], vec![1, 3]),
        (vec![3.0, 3600.0, 3.0], vec![2]),
        (fifty, vec![10, 20, 30, 40, 50]),
        // Only numbers with one digit fit.
        (vec![100.0; 50], (1..=9).collect()),
        (vec![100.0; 60], vec![]),
        (vec![100.0; 3], vec![1, 2, 3]),
    ] {
        let page = page_of(&runs_of(&lengths));
        let labels = run_labels(&page);
        let mut runs: Vec<usize> = labels.iter().map(|l| l.run).collect();
        runs.dedup();
        assert_eq!(runs, labelled, "{lengths:?}");
        let total: f64 = lengths.iter().sum();
        for RunLabel {
            run, text, x, from, ..
        } in labels
        {
            let before: f64 = lengths[..run - 1].iter().sum();
            assert!((x - before * 100.0 / total).abs() < 0.01, "run {run}: {x}");
            // The plot is less wide than the chart, and a letter takes about 6.5 pixels.
            let beside = if from < 580.0 { 76.0 } else { 92.0 };
            let room = lengths[run - 1] / total * (from - beside);
            assert!(room >= 6.5 * text.len() as f64 + 6.0, "{text}: {room} px");
        }
    }
}

#[test]
fn run_numbers_follow_the_width_of_the_chart() {
    // Only the number at first, then the whole label.
    let page = page_of(&runs_of(&[100.0; 8]));
    let labels = run_labels(&page);
    assert_eq!(labels.len(), 16);
    for pair in labels.chunks(2) {
        assert_eq!(pair[1].text, format!("Run {}", pair[0].text));
        assert_eq!(pair[0].below, Some(pair[1].from));
    }
}

/// The text below a chart.
#[track_caller]
fn caption(page: &str, id: &str) -> String {
    let notes = chart(page, id).split_once("<p class=\"notes\">").unwrap().1;
    notes.strip_suffix("</p>").unwrap().to_string()
}

#[test]
fn captions_of_a_plain_log_are_short() {
    let page = page(&format!("{START}{FULL}"));
    assert_eq!(
        caption(&page, "pauses"),
        "Horizontal axis: JVM uptime at the end of each pause."
    );
    assert_eq!(
        caption(&page, "heap"),
        "Horizontal axis: JVM uptime at the end of each collection."
    );
}

#[test]
fn captions_say_what_time_and_which_runs_are_not_shown() {
    let mut log = log_of((0..20).map(|i| event(i, 1.0)).collect());
    log.wall_s = Some(86_400.0);
    let shown =
        "It leaves out time without GC events: they span 19.001 s of 1 d 0 h 0 min run time.";
    for id in ["pauses", "heap"] {
        let caption = caption(&page_of(&log), id);
        assert!(caption.contains(shown), "{caption}");
    }

    // The axis begins with the JVM, but this log begins later.
    let rotated = page(
        "[500.000s][info][gc] GC(7) Pause Young (Normal) (G1 Evacuation Pause) 60M->6M(64M) 0.000ms
[1500.000s][info][gc] GC(8) Pause Young (Normal) (G1 Evacuation Pause) 60M->6M(64M) 0.000ms
[2500.000s][info][safepoint] The end
",
    );
    let caption_of_rotated = caption(&rotated, "pauses");
    assert!(
        caption_of_rotated.contains("they span 16 min 40 s of 33 min 20 s run time."),
        "{caption_of_rotated}"
    );

    let mut log = runs_of(&[100.0; 9]);
    let caption_without = |log: &mut Log, runs: &[u32]| {
        log.events.retain(|e| !runs.contains(&e.run));
        caption(&page_of(log), "pauses")
    };
    assert!(!caption_without(&mut log, &[]).contains("not shown"));
    let one = caption_without(&mut log, &[2]);
    assert!(
        one.contains("Run 2 has no GC events and is not shown."),
        "{one}"
    );
    let two = caption_without(&mut log, &[9]);
    assert!(
        two.contains("Runs 2 and 9 have no GC events and are not shown."),
        "{two}"
    );
    let many = caption_without(&mut log, &[1, 3, 4, 5, 6, 7]);
    assert!(
        many.contains("Runs 1, 2, 3 and 5 more have no GC events and are not shown."),
        "{many}"
    );
    // The only run that is left is still named.
    assert!(chart(&page_of(&log), "pauses").contains(", run 8,"));
}

#[test]
fn the_heap_chart_uses_the_points_it_may_have() {
    let page = page_of(&log_of((0..200_000).map(|i| event(i, 1.0)).collect()));
    let shown = chart(&page, "heap").matches("<rect").count();
    assert!((1500..=MAX_POINTS / 2).contains(&shown), "{shown}");
}

#[test]
fn each_maximum_heap_has_its_size_where_it_fits() {
    let mut log = runs_of(&[3600.0, 3.0, 7200.0]);
    log.max_heap_kb = vec![Some(100 << 10), Some(110 << 10), Some(120 << 10)];
    let page = page_of(&log);
    let heap = chart(&page, "heap");
    for (size, is_shown) in [("100 MB", true), ("110 MB", false), ("120 MB", true)] {
        let count = heap
            .matches(&format!("dx=\"-4\" dy=\"-6\">{size}<"))
            .count();
        assert_eq!(count, usize::from(is_shown), "{size} in {heap}");
    }
}
