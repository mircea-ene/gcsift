use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use assert_cmd::Command;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn gcsift() -> Command {
    Command::new(env!("CARGO_BIN_EXE_gcsift"))
}

/// Exit code, stdout and stderr of `gcsift report ARGS`.
fn report<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> (i32, String, String) {
    let output = gcsift().arg("report").args(args).output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (
        output.status.code().expect("no signal"),
        text(output.stdout),
        text(output.stderr),
    )
}

#[test]
fn report_prints_text_by_default() {
    let (code, out, err) = report(&[fixture("g1.log")]);
    assert_eq!((code, err.as_str()), (0, ""));
    assert!(out.contains("P99"), "{out}");
}

#[test]
fn report_prints_json() {
    let (code, out, _) = report(&[fixture("g1.log").to_str().unwrap(), "--format", "json"]);
    assert_eq!(code, 0);
    let json: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(json["schema"], 1);
}

#[test]
fn report_writes_html_to_stdout_or_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.html");
    let log = fixture("g1.log");
    let format = [log.as_path(), Path::new("--format"), Path::new("html")];
    let (code, page, err) = report(&format);
    assert_eq!((code, err.as_str()), (0, ""));
    assert!(page.starts_with("<!DOCTYPE html>"), "{page}");
    assert!(page.trim_end().ends_with("</html>"), "{page}");
    let to_file = [&format[..], &[Path::new("-o"), &path]].concat();
    let (code, out, err) = report(&to_file);
    assert_eq!((code, out.as_str(), err.as_str()), (0, "", ""));
    assert_eq!(fs::read_to_string(&path).unwrap(), page);
}

#[test]
fn output_goes_to_a_file_and_replaces_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.txt");
    fs::write(&path, "old").unwrap();
    let log = fixture("g1.log");
    let (code, out, err) = report(&[log.as_path(), Path::new("-o"), &path]);
    assert_eq!((code, out.as_str(), err.as_str()), (0, "", ""));
    assert_eq!(fs::read_to_string(&path).unwrap(), report(&[&log]).1);
}

#[test]
fn output_never_replaces_an_input() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("gc.log");
    fs::copy(fixture("g1.log"), &log).unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    let same = dir.path().join("sub/../gc.log");
    let other = fixture("g1_basic.log");
    for output in [&log, &same] {
        let (code, out, err) = report(&[other.as_path(), &log, Path::new("-o"), output]);
        assert_eq!((code, out.as_str()), (2, ""));
        assert!(err.contains("gc.log"), "{err}");
    }
    assert_eq!(
        fs::read(&log).unwrap(),
        fs::read(fixture("g1.log")).unwrap()
    );
}

#[cfg(unix)]
#[test]
fn output_never_replaces_a_hard_link_of_an_input() {
    let dir = tempfile::tempdir().unwrap();
    let (log, link) = (dir.path().join("gc.log"), dir.path().join("link.log"));
    fs::copy(fixture("g1.log"), &log).unwrap();
    fs::hard_link(&log, &link).unwrap();
    let (code, _, err) = report(&[log.as_path(), Path::new("-o"), &link]);
    assert_eq!(code, 2);
    assert!(err.contains("link.log"), "{err}");
    assert_eq!(
        fs::read(&log).unwrap(),
        fs::read(fixture("g1.log")).unwrap()
    );
}

#[test]
fn an_output_that_cannot_be_written_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing/report.txt");
    let (code, _, err) = report(&[fixture("g1.log").as_path(), Path::new("-o"), &path]);
    assert_eq!(code, 2);
    assert!(err.contains("missing/report.txt"), "{err}");
}

#[test]
fn a_missing_file_is_named() {
    let (code, out, err) = report(&["no-such\u{1b}[31m.log"]);
    assert_eq!((code, out.as_str()), (2, ""));
    assert!(err.contains("no-such"), "{err}");
    assert!(!err.contains('\u{1b}'), "{err:?}");
}

#[test]
fn usage_errors_have_no_control_characters() {
    for args in [
        &["report", "--bad\r\u{1b}[31m\u{9b}2J"][..],
        &["report", "a.log", "--format", "x\u{9b}2J\r\u{7}"],
        &["bad\r\u{9b}"],
    ] {
        let output = gcsift().args(args).output().unwrap();
        let err = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(
            err.contains("error:") && err.contains("Usage:") || err.contains("--help"),
            "{err}"
        );
        let bad: Vec<char> = err
            .chars()
            .filter(|c| c.is_control() && *c != '\n')
            .collect();
        assert_eq!(bad, [], "{err:?}");
    }
}

#[test]
fn a_jdk8_log_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("gc.log");
    fs::write(
        &log,
        "2.1: [GC pause (G1 Evacuation Pause) (young), 0.0123 secs]\n",
    )
    .unwrap();
    let (code, out, err) = report(&[&log]);
    assert_eq!((code, out.as_str()), (2, ""));
    assert!(err.contains("JDK 9+"), "{err}");
}

#[test]
fn usage_errors_exit_with_2() {
    assert_eq!(report::<&str>(&[]).0, 2);
    assert_eq!(report(&["a.log", "--format", "xml"]).0, 2);
}

#[test]
fn a_closed_pipe_ends_quietly() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_gcsift"))
        .arg("report")
        .arg(fixture("g1.log"))
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
        .wait_with_output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    assert_eq!(output.status.code(), Some(0));
}

#[test]
fn help_says_what_works_today() {
    for args in [
        &["--help"][..],
        &["report", "--help"],
        &["check", "--help"],
        &["compare", "--help"],
    ] {
        let output = gcsift().args(args).output().unwrap();
        assert!(output.status.success());
        let help = String::from_utf8(output.stdout).unwrap().to_lowercase();
        for present in ["jdk 9", "jdk 8", "g1"] {
            assert!(help.contains(present), "{help}");
        }
    }
    let output = gcsift().arg("--help").output().unwrap();
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("replacement for GCViewer"), "{help}");
    let output = gcsift().args(["report", "--help"]).output().unwrap();
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("html"), "{help}");
}

/// A G1 log in a temporary directory: one young pause per duration, `gap_s` apart.
fn pauses_log(dir: &Path, name: &str, gap_s: u32, durations_ms: &[f64]) -> PathBuf {
    let mut text = "[0.000s][info][gc] Using G1\n".to_string();
    for (id, ms) in durations_ms.iter().enumerate() {
        let at = (id as u32 + 1) * gap_s;
        text.push_str(&format!(
            "[{at}.000s][info][gc] GC({id}) Pause Young (Normal) (G1 Evacuation Pause) 60M->6M(64M) {ms:.3}ms\n"
        ));
    }
    write_log(dir, name, &text)
}

fn write_log(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, text).unwrap();
    path
}

/// Exit code, stdout and stderr of `gcsift COMMAND FILES ARGS`.
fn run(command: &str, files: &[&Path], args: &[&str]) -> (i32, String, String) {
    let output = gcsift()
        .arg(command)
        .args(files)
        .args(args)
        .output()
        .unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (
        output.status.code().expect("no signal"),
        text(output.stdout),
        text(output.stderr),
    )
}

#[test]
fn check_reads_durations_in_ms_and_s() {
    let dir = tempfile::tempdir().unwrap();
    let log = pauses_log(dir.path(), "gc.log", 10, &[200.0]);
    for limit in ["200ms", "0.2s", "200", "200.0"] {
        let (code, out, err) = run("check", &[&log], &["--max-pause", limit]);
        assert_eq!((code, err.as_str()), (0, ""), "{limit}: {out}");
        assert_eq!(out, "PASS  max pause: 200.000 ms (limit 200.000 ms)\n");
    }
    // 0.0123 * 1000 is below 12.3 in binary floating point.
    let log = pauses_log(dir.path(), "short.log", 10, &[12.3]);
    assert_eq!(run("check", &[&log], &["--max-pause", "0.0123s"]).0, 0);
}

#[test]
fn check_prints_one_line_for_each_limit_and_fails_with_1() {
    let dir = tempfile::tempdir().unwrap();
    let log = pauses_log(dir.path(), "gc.log", 10, &[100.0, 300.0]);
    let limits = [
        "--max-pause",
        "200ms",
        "--p99",
        "1s",
        "--max-full-gcs",
        "0",
        "--min-throughput",
        "99",
    ];
    let (code, out, err) = run("check", &[&log], &limits);
    assert_eq!((code, err.as_str()), (1, ""));
    assert_eq!(
        out,
        "FAIL  max pause: 300.000 ms (limit 200.000 ms)\n\
         PASS  P99 pause: 300.000 ms (limit 1.000 s)\n\
         PASS  full GCs: 0 (limit 0)\n\
         FAIL  throughput: 98.00% (limit at least 99%)\n"
    );
}

#[test]
fn check_shows_the_digits_that_made_it_fail() {
    let dir = tempfile::tempdir().unwrap();
    let log = pauses_log(dir.path(), "gc.log", 10, &[200.001]);
    let (code, out, _) = run("check", &[&log], &["--max-pause", "200.0009"]);
    assert_eq!(code, 1);
    assert_eq!(out, "FAIL  max pause: 200.001 ms (limit 200.0009 ms)\n");
    // 100 ms of 9.001 s is 98.8889...%, which rounds down to below a limit that it passes.
    let log = write_log(
        dir.path(),
        "close.log",
        "[1.000s][info][gc] Using G1\n\
         [10.001s][info][gc] GC(0) Pause Young (Normal) 60M->6M(64M) 100.000ms\n",
    );
    let (code, out, _) = run("check", &[&log], &["--min-throughput", "98.888"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.starts_with("PASS  throughput: 98.889012"), "{out}");
    let (code, out, _) = run("check", &[&log], &["--min-throughput", "98.89"]);
    assert_eq!(code, 1);
    assert_eq!(out, "FAIL  throughput: 98.88% (limit at least 98.89%)\n");
}

#[test]
fn check_refuses_limits_that_make_no_sense() {
    let log = fixture("g1.log");
    for args in [
        &[][..],
        &["--max-pause=-1"],
        &["--max-pause", "NaN"],
        &["--max-pause", "inf"],
        &["--max-pause", "1m"],
        &["--max-pause", "1e3"],
        &["--max-pause", ""],
        &["--p99", "ms"],
        &["--max-full-gcs=-1"],
        &["--min-throughput", "101"],
        &["--min-throughput=-1"],
        &["--min-throughput", "NaN"],
    ] {
        let (code, out, err) = run("check", &[&log], args);
        assert_eq!((code, out.as_str()), (2, ""), "{args:?}: {err}");
    }
    let (code, _, err) = run("check", &[Path::new("no-such.log")], &["--p99", "1s"]);
    assert_eq!(code, 2);
    assert!(err.contains("no-such.log"), "{err}");
}

#[test]
fn check_says_on_stderr_that_numbers_may_be_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let log = write_log(
        dir.path(),
        "gc.log",
        "[0.000s][info][gc] Using G1\n\
         [1.000s][info][gc] GC(0) Pause Young (Normal) 60M->6M(64M) 1.000ms\n\
         [2.000s][info][gc] GC(1) Concurrent Mystery\u{1b}[31m 9000.000ms\n",
    );
    let (code, out, err) = run("check", &[&log], &["--max-pause", "200"]);
    assert_eq!(code, 0, "{out}");
    assert!(err.contains("1 GC line was not recognized"), "{err}");
    assert!(!err.contains('\u{1b}'), "{err:?}");
}

#[test]
fn check_keeps_its_exit_code_when_the_pipe_is_closed() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_gcsift"))
        .arg("check")
        .arg(fixture("g1_basic.log"))
        .args(["--max-pause", "0"])
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
        .wait_with_output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    assert_eq!(output.status.code(), Some(1));
}

/// Exit code, stdout and stderr of `gcsift compare BEFORE AFTER ARGS`.
fn compare(before: &Path, after: &Path, args: &[&str]) -> (i32, String, String) {
    run("compare", &[before, after], args)
}

/// The words of the table row of a metric.
#[track_caller]
fn row(out: &str, metric: &str) -> String {
    let line = out
        .lines()
        .find(|line| line.starts_with(metric))
        .unwrap_or_else(|| panic!("no `{metric}` in:\n{out}"));
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn compare_shows_both_logs_and_the_change() {
    let dir = tempfile::tempdir().unwrap();
    let before = pauses_log(dir.path(), "before.log", 1, &[10.0; 100]);
    let after = pauses_log(dir.path(), "after.log", 1, &[12.0; 100]);
    let (code, out, err) = compare(&before, &after, &[]);
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert_eq!(
        row(&out, "P99 pause"),
        "P99 pause 10.000 ms 12.000 ms +20.0% worse"
    );
    // Less than 1% of throughput is not marked.
    assert!(row(&out, "throughput").ends_with("(-0.20 points)"), "{out}");
    assert_eq!(
        row(&out, "full GCs per hour"),
        "full GCs per hour 0.00 0.00 0.0%"
    );
    assert!(out.lines().all(|line| line.len() <= 100), "{out}");
}

#[test]
fn compare_fails_only_past_the_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let log = |name, ms| pauses_log(dir.path(), name, 1, &[ms; 100]);
    let before = log("before.log", 1.0);
    // In binary floating point, 1.1 is more than 10% above 1.0.
    for (after, pct, expected) in [
        (1.1, "10", 0),
        (1.2, "10", 1),
        (1.2, "20", 0),
        (0.5, "0", 0),
        (1.0, "0", 0),
    ] {
        let after = log("after.log", after);
        let (code, out, _) = compare(&before, &after, &["--fail-above", pct]);
        assert_eq!(code, expected, "{pct}: {out}");
    }
    let after = log("after.log", 1.2);
    let (_, out, _) = compare(&before, &after, &["--fail-above", "10"]);
    assert!(
        out.contains("FAIL  P99 pause is worse by 20.0%, more than 10%"),
        "{out}"
    );
}

#[test]
fn compare_fails_when_full_gcs_appear() {
    let dir = tempfile::tempdir().unwrap();
    let before = pauses_log(dir.path(), "before.log", 1, &[1.0; 100]);
    let text = fs::read_to_string(&before).unwrap();
    let full = text.replacen("Pause Young (Normal)", "Pause Full", 1);
    let after = write_log(dir.path(), "after.log", &full);
    let (code, out, _) = compare(&before, &after, &["--fail-above", "1000"]);
    assert_eq!(code, 1);
    assert!(out.contains("FAIL  full GCs per hour rose from 0"), "{out}");
}

#[test]
fn compare_does_not_pass_what_it_cannot_compare() {
    let dir = tempfile::tempdir().unwrap();
    let pauses = pauses_log(dir.path(), "pauses.log", 1, &[1.0; 100]);
    let none = write_log(
        dir.path(),
        "none.log",
        "[0.000s][info][gc] Using G1\n[90.000s][info][gc] GC(0) Concurrent Mark Cycle 5.000ms\n",
    );
    let (code, out, _) = compare(&pauses, &none, &["--fail-above", "10"]);
    assert_eq!(code, 1);
    assert_eq!(row(&out, "P50 pause"), "P50 pause 1.000 ms not available");
    assert!(
        out.contains("FAIL  P50 pause is not available after"),
        "{out}"
    );
    let (code, out, _) = compare(&none, &pauses, &["--fail-above", "10"]);
    assert_eq!(code, 1);
    assert!(
        out.contains("FAIL  P50 pause is not available before"),
        "{out}"
    );
    let (code, out, _) = compare(&none, &none, &["--fail-above", "10"]);
    assert_eq!(code, 1);
    assert!(out.contains("FAIL  no pause figures to compare"), "{out}");
    assert_eq!(compare(&pauses, &none, &[]).0, 0);
}

#[test]
fn compare_warns_about_each_file() {
    let dir = tempfile::tempdir().unwrap();
    let few = pauses_log(dir.path(), "few.log", 1, &[1.0; 29]);
    let enough = pauses_log(dir.path(), "enough.log", 3, &[1.0; 30]);
    let text = fs::read_to_string(&enough).unwrap();
    let odd = write_log(
        dir.path(),
        "odd.log",
        &format!("{text}[99.000s][info][gc] GC(30) Pause Mystery 1.000ms\n"),
    );
    let (_, _, err) = compare(&few, &odd, &[]);
    let about = |file: &str| {
        err.lines()
            .filter(|line| line.contains(file))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(about("few.log").contains("29 pauses"), "{err}");
    assert!(about("few.log").contains("1 minute"), "{err}");
    assert!(about("odd.log").contains("not recognized"), "{err}");
    assert!(!about("odd.log").contains("pauses"), "{err}");
    assert!(!about("odd.log").contains("minute"), "{err}");
}

#[test]
fn compare_names_the_file_it_cannot_read() {
    let dir = tempfile::tempdir().unwrap();
    let good = fixture("g1.log");
    // Windows allows no control characters in names, but others that can garble a terminal.
    let unprintable = if cfg!(windows) { '\u{202e}' } else { '\u{1b}' };
    let bad = write_log(dir.path(), &format!("bad{unprintable}.log"), "hello\n");
    let (code, out, err) = compare(&good, &bad, &[]);
    assert_eq!((code, out.as_str()), (2, ""));
    assert!(err.contains("bad") && !err.contains(unprintable), "{err:?}");
    let (code, _, err) = compare(Path::new("no-such.log"), &good, &[]);
    assert_eq!(code, 2);
    assert_eq!(err.matches("no-such.log").count(), 1, "{err}");
    for pct in ["-1", "NaN", "inf", "ten"] {
        let arg = format!("--fail-above={pct}");
        assert_eq!(compare(&good, &good, &[&arg]).0, 2, "{pct}");
    }
}

#[test]
fn compare_keeps_its_exit_code_when_the_pipe_is_closed() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_gcsift"))
        .arg("compare")
        .args([fixture("g1.log"), fixture("g1_basic.log")])
        .args(["--fail-above", "0"])
        .stdout(writer)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
        .wait_with_output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&output.stderr).contains("standard output"));
    assert_eq!(output.status.code(), Some(1));
}

const BANNER: &str = "[0.000s][info][gc] Using G1\n";
const YOUNG_DONE: &str =
    "[10.000s][info][gc] GC(0) Pause Young (Normal) (G1 Evacuation Pause) 60M->6M(64M) 1.000ms\n";
const FULL_STARTED: &str = "[100.000s][info][gc,start] GC(1) Pause Full (G1 Compaction Pause)\n";
const LIMITS: [&str; 8] = [
    "--max-pause",
    "200ms",
    "--p99",
    "200ms",
    "--max-full-gcs",
    "9",
    "--min-throughput",
    "0",
];

/// Exit code and output of `check` with limits that any healthy log here passes.
fn check_generous(log: &Path) -> (i32, String, String) {
    run("check", &[log], &LIMITS)
}

#[test]
fn check_shows_a_difference_above_a_second() {
    let dir = tempfile::tempdir().unwrap();
    let log = pauses_log(dir.path(), "gc.log", 10, &[1000.001]);
    let (code, out, _) = run("check", &[&log], &["--max-pause", "1s"]);
    assert_eq!(code, 1);
    assert_eq!(out, "FAIL  max pause: 1000.001 ms (limit 1000 ms)\n");
}

#[test]
fn check_fails_on_a_pause_that_never_finished() {
    let dir = tempfile::tempdir().unwrap();
    let cut = "[100.000s][info][gc] GC(1) Pause Full (G1 Compaction Pause) 60M->6M(64M) 90";
    for (name, text) in [
        ("only", format!("{BANNER}{FULL_STARTED}")),
        ("after", format!("{BANNER}{YOUNG_DONE}{FULL_STARTED}")),
        ("cut", format!("{BANNER}{YOUNG_DONE}{cut}")),
        ("cut-only", format!("{BANNER}{cut}")),
        (
            "cut-early",
            format!("{BANNER}{YOUNG_DONE}[100.000s][info][gc] GC(1) Pa"),
        ),
    ] {
        let log = write_log(dir.path(), name, &text);
        let (code, out, err) = check_generous(&log);
        assert_eq!(code, 1, "{name}: {out}");
        assert!(out.lines().all(|l| l.starts_with("FAIL")), "{name}: {out}");
        let pause = if name == "cut-early" {
            "a pause"
        } else {
            "Pause Full"
        };
        assert!(
            out.contains(&format!("the log ends inside {pause}")),
            "{name}: {out}"
        );
        assert!(!out.contains("no GC"), "{name}: {out}");
        assert!(err.contains("has no end"), "{name}: {err}");
        if name == "after" {
            assert!(out.contains("throughput: 99.99%, but"), "{out}");
        }
        assert!(report(&[&log]).1.contains("has no end"), "{name}");
    }
}

#[test]
fn check_fails_on_logs_that_lost_their_pauses() {
    let dir = tempfile::tempdir().unwrap();
    // Only the summaries, which are the lines with pause lengths, were filtered out.
    let filtered = write_log(
        dir.path(),
        "filtered.log",
        &format!("{BANNER}[1.000s][info][gc,heap] GC(0) Eden regions: 1->0(2)\n"),
    );
    // Compressed, and cut off before the first pause.
    let mut text = BANNER.to_string();
    for at in 0..2000 {
        text.push_str(&format!("[{at}.000s][info][gc,init] Line {at}\n"));
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut encoder, text.as_bytes()).unwrap();
    let packed = encoder.finish().unwrap();
    let cut = dir.path().join("cut.gz");
    fs::write(&cut, &packed[..packed.len() / 2]).unwrap();
    for (log, why) in [(filtered, "no pause data"), (cut, "cut off")] {
        let (code, out, _) = check_generous(&log);
        assert_eq!(code, 1, "{out}");
        assert_eq!(out.matches(why).count(), 4, "{out}");
    }
}

#[test]
fn unread_pauses_fail_and_unread_concurrent_work_only_warns() {
    let dir = tempfile::tempdir().unwrap();
    let before = pauses_log(dir.path(), "before.log", 10, &[1.0]);
    let base = fs::read_to_string(&before).unwrap();
    let long = format!("[20.000s][info][gc] GC(1) {}", "x".repeat(70_000));
    for (line, fails) in [
        (
            "[20.000s][info][gc] GC(1) Pause Mystery 60M->6M(64M) 9000.000ms",
            true,
        ),
        ("[20.000s][info][gc] GC(1) Pause Full 9000,x ms", true),
        (long.as_str(), true),
        (
            "[20.000s][info][gc] GC(1) Concurrent Mystery 9000.000ms",
            false,
        ),
    ] {
        let after = write_log(dir.path(), "after.log", &format!("{base}{line}\n"));
        let (code, out, err) = check_generous(&after);
        assert_eq!(code, i32::from(fails), "{out}");
        assert_eq!(out.contains("could not be read"), fails, "{out}");
        assert!(err.contains("not recognized"), "{err}");
        for files in [[&before, &after], [&after, &before]] {
            let (code, out, _) = compare(files[0], files[1], &["--fail-above", "1000000"]);
            assert_eq!(code, i32::from(fails), "{out}");
            assert_eq!(out.contains("could not be read"), fails, "{out}");
        }
    }
}

#[test]
fn check_fails_full_gcs_without_pause_data() {
    let dir = tempfile::tempdir().unwrap();
    let text = format!("{BANNER}[9.000s][info][gc] GC(0) Concurrent Mark Cycle 5.000ms\n");
    let log = write_log(dir.path(), "gc.log", &text);
    let (code, out, _) = run("check", &[&log], &["--max-full-gcs", "0"]);
    assert_eq!(code, 1, "{out}");
}

#[test]
fn compare_counts_full_gcs_when_there_is_no_run_time() {
    let dir = tempfile::tempdir().unwrap();
    let young = "[gc] GC(0) Pause Young (Normal) 60M->6M(64M) 5.000ms\n";
    let full = "[gc] GC(1) Pause Full 60M->6M(64M) 5.000ms\n";
    let before = write_log(dir.path(), "a.log", &format!("[gc] Using G1\n{young}"));
    let text = format!("[gc] Using G1\n{young}{}", full.repeat(10));
    let after = write_log(dir.path(), "b.log", &text);
    let (code, out, err) = compare(&before, &after, &["--fail-above", "10"]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(row(&out, "full GCs"), "full GCs 0 10 from 0 worse");
    assert!(out.contains("FAIL  full GCs rose from 0"), "{out}");
    assert!(
        err.contains("a.log: ") && err.contains("-Xlog:gc*"),
        "{err}"
    );
    let (code, out, _) = compare(&before, &before, &["--fail-above", "10"]);
    assert_eq!(code, 0, "{out}");
    let passed = out.lines().find(|l| l.starts_with("PASS")).unwrap();
    assert!(
        passed.contains("not compared: pause time per minute, throughput, allocation rate"),
        "{out}"
    );
}

#[test]
fn compare_never_fails_for_the_allocation_rate() {
    let dir = tempfile::tempdir().unwrap();
    let before = pauses_log(dir.path(), "before.log", 1, &[1.0; 100]);
    let text = fs::read_to_string(&before)
        .unwrap()
        .replace(" 60M->6M(64M)", "");
    let after = write_log(dir.path(), "after.log", &text);
    let (code, out, _) = compare(&before, &after, &["--fail-above", "10"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("not compared: allocation rate"), "{out}");
}

#[test]
fn compare_marks_changes_from_1_percent() {
    let dir = tempfile::tempdir().unwrap();
    let before = pauses_log(dir.path(), "before.log", 1, &[100.0; 100]);
    for (ms, marked) in [(100.9, false), (101.0, true)] {
        let after = pauses_log(dir.path(), "after.log", 1, &[ms; 100]);
        let (_, out, _) = compare(&before, &after, &[]);
        assert_eq!(row(&out, "P99 pause").ends_with("worse"), marked, "{out}");
        // The threshold still sees the exact change.
        assert_eq!(compare(&before, &after, &["--fail-above", "0.5"]).0, 1);
    }
}

#[test]
fn compare_takes_thresholds_up_to_a_million() {
    let log = fixture("g1_basic.log");
    for pct in ["1000001", "1e308"] {
        assert_eq!(compare(&log, &log, &["--fail-above", pct]).0, 2, "{pct}");
    }
    let (code, out, _) = compare(&log, &log, &["--fail-above=-0"]);
    assert_eq!(code, 0);
    assert!(out.contains("more than 0%"), "{out}");
}

/// Two JVMs writing to one stream: a pause of one lies inside a pause of the other.
fn mixed_text() -> String {
    let young = "Pause Young (Normal) (G1 Evacuation Pause)";
    let full = "Pause Full (G1 Compaction Pause)";
    format!(
        "{BANNER}\
         [1.000s][info][gc,start] GC(5) {young}\n\
         [1.001s][info][gc,start] GC(9) {full}\n\
         [1.002s][info][gc] GC(9) {full} 60M->6M(64M) 2.000ms\n\
         [1.003s][info][gc] GC(5) {young} 60M->6M(64M) 3.000ms\n\
         [8.000s][info][gc,start] GC(6) {young}\n\
         [8.001s][info][gc] GC(6) {young} 60M->6M(64M) 1.000ms\n"
    )
}

#[test]
fn a_mixed_log_keeps_its_pauses_and_loses_its_times() {
    let dir = tempfile::tempdir().unwrap();
    let log = write_log(dir.path(), "mixed.log", &mixed_text());
    let limits = ["--max-pause", "200", "--p99", "200", "--max-full-gcs", "1"];
    let (code, out, err) = run("check", &[&log], &limits);
    assert_eq!(code, 0, "{out}");
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.contains("several JVMs") && err.contains("%p"), "{err}");
    let (code, out, _) = run("check", &[&log], &["--min-throughput", "0"]);
    assert_eq!(code, 1);
    assert!(
        out.contains("not available, lines of several JVMs"),
        "{out}"
    );

    let (_, text, _) = report(&[&log]);
    let row = |label: &str| {
        let start = format!("  {label}");
        let line = text.lines().find(|l| l.starts_with(&start));
        line.unwrap_or_else(|| panic!("no `{label}` in:\n{text}"))
    };
    assert!(row("JVM runs").ends_with("several"), "{text}");
    assert!(row("Throughput").contains("several JVMs"), "{text}");
    assert!(!text.contains("has no end"), "{text}");
    let (_, json, _) = report(&[log.as_path(), Path::new("--format"), Path::new("json")]);
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    for absent in ["runs", "wall_s", "throughput_pct", "alloc_mb_per_s"] {
        assert!(json["summary"][absent].is_null(), "{absent}: {json}");
    }
    assert_eq!(json["summary"]["pauses"]["count"], 3);

    let (code, out, _) = compare(&log, &log, &["--fail-above", "0"]);
    assert_eq!(code, 0, "{out}");
}

#[test]
fn a_pause_that_really_never_finished_fails_in_a_mixed_log_too() {
    let dir = tempfile::tempdir().unwrap();
    let text = mixed_text() + "[9.000s][info][gc,start] GC(7) Pause Full (System.gc())\n";
    let log = write_log(dir.path(), "mixed.log", &text);
    let (code, out, err) = check_generous(&log);
    assert_eq!(code, 1);
    assert!(out.contains("the log ends inside Pause Full"), "{out}");
    assert_eq!(err.matches("has no end").count(), 1, "{err}");
    assert!(!err.contains("in JVM run"), "{err}");
}

#[test]
fn repeated_warnings_are_cut_short() {
    let dir = tempfile::tempdir().unwrap();
    // Ten JVMs, each killed in a full GC and restarted.
    let killed = format!("{BANNER}{YOUNG_DONE}{FULL_STARTED}");
    let log = write_log(dir.path(), "gc.log", &killed.repeat(10));
    let (code, _, err) = check_generous(&log);
    assert_eq!(code, 1);
    assert_eq!(err.matches("Pause Full started").count(), 3, "{err}");
    assert!(err.contains("7 more JVM runs"), "{err}");
    assert!(err.lines().count() <= 6, "{err}");
    let (_, text, _) = report(&[&log]);
    assert_eq!(text.matches("Pause Full started").count(), 3, "{text}");
    let (_, _, err) = compare(&log, &log, &[]);
    assert_eq!(err.matches("Pause Full started").count(), 6, "{err}");
}

#[test]
fn a_compressed_log_that_is_cut_off_fails() {
    let dir = tempfile::tempdir().unwrap();
    let whole = pauses_log(dir.path(), "whole.log", 1, &[1.0; 2000]);
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut encoder, &fs::read(&whole).unwrap()).unwrap();
    let packed = encoder.finish().unwrap();
    let cut = dir.path().join("cut.gz");
    // Only the checksum at the end is missing, or half of the log.
    for keep in [packed.len() - 4, packed.len() / 2] {
        fs::write(&cut, &packed[..keep]).unwrap();
        let (code, out, _) = check_generous(&cut);
        assert_eq!(code, 1, "{out}");
        assert_eq!(out.matches("cut off").count(), 4, "{out}");
        for files in [[&whole, &cut], [&cut, &whole]] {
            let (code, out, _) = compare(files[0], files[1], &["--fail-above", "1000000"]);
            assert_eq!(code, 1, "{out}");
            assert!(out.contains("cut off"), "{out}");
        }
    }
}

#[test]
fn check_fails_on_pauses_lost_under_the_same_id_or_cut_before_their_name() {
    let dir = tempfile::tempdir().unwrap();
    let young = "Pause Young (Concurrent Start) (G1 Humongous Allocation)";
    let same_id = format!(
        "{BANNER}{YOUNG_DONE}\
         [20.000s][info][gc,start] GC(1) {young}\n\
         [30.000s][info][gc,start] GC(1) Pause Remark\n\
         [30.001s][info][gc] GC(1) Pause Remark 60M->60M(64M) 1.000ms\n"
    );
    let mut cases = vec![(same_id, "Pause Young")];
    for end in ["", "G", "GC(", "GC(1", "GC(1)", "GC(1) ", "GC(1) P"] {
        let text = format!("{BANNER}{YOUNG_DONE}[20.000s][info][gc,start    ] {end}");
        cases.push((text, "a pause"));
    }
    for (text, pause) in cases {
        let log = write_log(dir.path(), "gc.log", &text);
        let (code, out, _) = check_generous(&log);
        assert_eq!(code, 1, "{text}: {out}");
        assert!(out.contains(pause), "{text}: {out}");
    }
}

#[test]
fn check_ignores_refinement_statistics() {
    let dir = tempfile::tempdir().unwrap();
    let stats = "[20.000s][debug][gc,ergo,refine] GC(0) Concurrent refinement times: Logged \
                 Cards Scan time goal: 10.00ms Logged Cards Scan time: 0.21ms HCC time: 0.00ms\n";
    let log = write_log(
        dir.path(),
        "gc.log",
        &format!("{BANNER}{YOUNG_DONE}{stats}"),
    );
    let (code, _, err) = check_generous(&log);
    assert_eq!((code, err.as_str()), (0, ""));
}

#[test]
fn check_does_not_pass_a_throughput_computed_from_a_mix() {
    let dir = tempfile::tempdir().unwrap();
    let mut text = BANNER.to_string();
    for id in 0..30 {
        for uptime in [100 + id, id + 1] {
            let gc = uptime % 100;
            text.push_str(&format!(
                "[{uptime}.000s][info][gc] GC({gc}) Pause Young (Normal) 60M->6M(64M) 1.000ms\n"
            ));
        }
    }
    let log = write_log(dir.path(), "gc.log", &text);
    let (code, out, err) = run("check", &[&log], &["--min-throughput", "95"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("several JVMs"), "{out}");
    assert_eq!(err.lines().count(), 1, "{err}");
}

#[test]
fn every_command_reads_parallel_and_serial_logs() {
    let run = |args: &[&str]| {
        let output = gcsift().args(args).output().unwrap();
        let out = String::from_utf8(output.stdout).unwrap();
        (output.status.code().unwrap(), out)
    };
    for (name, jdk25) in [
        ("parallel.log", "parallel_jdk25.log"),
        ("serial.log", "serial_jdk25.log"),
    ] {
        let [path, other] = [name, jdk25].map(|name| fixture(name).display().to_string());
        assert_eq!(run(&["check", &path, "--max-pause", "1s"]).0, 0);
        let (code, out) = run(&["check", &path, "--max-full-gcs", "0"]);
        assert_eq!(code, 1);
        assert!(out.starts_with("FAIL  full GCs: "), "{out}");
        let (code, out) = run(&["compare", &path, &other]);
        assert_eq!(code, 0);
        assert!(out.contains("P99"), "{out}");
        let (code, out) = run(&["report", &path, "--format", "html"]);
        assert_eq!(code, 0);
        assert!(!out.contains("G1"), "{name}");
    }
}

#[test]
fn help_names_the_supported_collectors() {
    for args in [
        &["--help"][..],
        &["report", "--help"],
        &["check", "--help"],
        &["compare", "--help"],
    ] {
        let output = gcsift().args(args).output().unwrap();
        let help = String::from_utf8(output.stdout).unwrap();
        for collector in ["G1", "Parallel", "Serial", "ZGC"] {
            assert!(help.contains(collector), "{args:?}: {help}");
        }
    }
}

#[test]
fn a_jvm_killed_in_a_nested_serial_pause_fails_the_check() {
    let dir = tempfile::tempdir().unwrap();
    let text = "\
[0.005s][info][gc] Using Serial
[12.188s][info][gc,start] GC(112) Pause Young (Allocation Failure)
[12.188s][info][gc,start] GC(113) Pause Full (Allocation Failure)
";
    let path = write_log(dir.path(), "gc.log", text);
    let output = gcsift()
        .arg("check")
        .arg(path)
        .args(["--max-pause", "1s"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let out = String::from_utf8(output.stdout).unwrap();
    assert!(out.contains("the log ends inside Pause Full"), "{out}");
}

#[test]
fn zgc_stalls_show_in_every_command() {
    let run = |args: &[&str]| {
        let output = gcsift().args(args).output().unwrap();
        let out = String::from_utf8(output.stdout).unwrap();
        (output.status.code().unwrap(), out)
    };
    let [path, other] =
        ["zgc.log", "zgc_generational.log"].map(|n| fixture(n).display().to_string());
    let (code, out) = run(&["check", &path, "--max-pause", "200ms"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("PASS  longest stall: "), "{out}");
    let (code, out) = run(&["check", &path, "--max-pause", "200ms", "--max-stall", "1ms"]);
    assert_eq!(code, 1);
    assert!(out.contains("FAIL  longest stall: "), "{out}");
    let (code, out) = run(&["check", &path, "--max-full-gcs", "0"]);
    assert_eq!(code, 0);
    assert!(out.contains("NOTE  longest stall: "), "{out}");
    let (code, out) = run(&["compare", &other, &path, "--fail-above", "1000"]);
    assert_eq!(code, 1);
    assert!(out.contains("FAIL  max stall is worse"), "{out}");
    let help = run(&["compare", "--help"]).1.replace('\n', " ");
    for part in [
        "stall times that differ by less than 6 ms per minute",
        "0.01 percentage points",
        "first allocation stalls",
    ] {
        assert!(help.contains(part), "{help}");
    }
    let help = run(&["check", "--help"]).1;
    for part in ["--max-stall <DURATION>", "NOTE", "OutOfMemoryError"] {
        assert!(help.contains(part), "{help}");
    }
}

#[test]
fn running_out_of_memory_is_said_on_standard_error() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("gc.log");
    let text = "[0.1s][info][gc] Using The Z Garbage Collector\n\
                [1.0s][info][gc,phases] GC(0) Pause Mark Start 0.010ms\n\
                [1.1s][info][gc] GC(0) Garbage Collection (Warmup) 9M(9%)->8M(8%)\n\
                [1.2s][info][gc] Out Of Memory (main)\n";
    std::fs::write(&log, text).unwrap();
    let output = gcsift()
        .args(["check", "--max-pause", "1ms"])
        .arg(&log)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = String::from_utf8(output.stderr).unwrap();
    assert!(err.contains("ran out of memory"), "{err}");
}

#[test]
fn check_fails_on_a_last_line_cut_before_its_text() {
    let dir = tempfile::tempdir().unwrap();
    let pause = "Pause Young (Normal) (G1 Evacuation Pause) 60M->6M(64M) 1.000ms";
    let logs = [
        ("[19.000s][info][gc] ", format!("{BANNER}{YOUNG_DONE}")),
        (
            "[19.000s] ",
            format!("[0.000s] Using G1\n[8.000s] GC(0) {pause}\n"),
        ),
    ];
    for (decorators, log) in &logs {
        for end in ["", "G", "GC(", "GC(4", "GC(4)", "GC(4) "] {
            let path = write_log(dir.path(), "gc.log", &format!("{log}{decorators}{end}"));
            let (code, out, err) = check_generous(&path);
            assert_eq!(code, 1, "{decorators}{end}: {out}");
            assert_eq!(out.matches("the log is cut off").count(), 4, "{out}");
            assert!(err.contains("gc.log has a line that is cut off"), "{err}");
        }
        for at in 1..decorators.trim_end().len() {
            let cut = &decorators[..at];
            let path = write_log(dir.path(), "gc.log", &format!("{log}{cut}"));
            assert_eq!(check_generous(&path).0, 1, "{cut}");
        }
        // What is whole is not cut off, though its line has no end.
        let whole = [
            &format!("{decorators}GC(1) {pause}"),
            "Server stopped",
            "[2026-12-26 11:00:00] Server stopped",
        ];
        for last in whole {
            let path = write_log(dir.path(), "gc.log", &format!("{log}{last}"));
            let (code, out, err) = check_generous(&path);
            assert_eq!((code, err.as_str()), (0, ""), "{last}: {out}");
        }
    }
    // The next JVM went on in the line of the killed one.
    let text = format!("{BANNER}{YOUNG_DONE}[19.000s][info][gc] GC(1) {BANNER}{YOUNG_DONE}");
    let (code, out, _) = check_generous(&write_log(dir.path(), "gc.log", &text));
    assert_eq!(code, 1, "{out}");
    // ZGC stops the application only in steps that have other tags.
    let zgc = fs::read_to_string(fixture("zgc.log")).unwrap();
    let path = write_log(
        dir.path(),
        "gc.log",
        &format!("{zgc}[19.000s][info][gc] GC(900) "),
    );
    assert_eq!(check_generous(&path).0, 0);
}
