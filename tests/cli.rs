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
        let (code, out, err) = report(&[&other, &log, Path::new("-o"), output]);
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
    let (code, _, err) = report(&[&log, Path::new("-o"), &link]);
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
    let (code, out, err) = report(&[fixture("g1.log").to_str().unwrap(), "--format", "html"]);
    assert_eq!((code, out.as_str()), (2, ""));
    assert!(err.contains("not available yet"), "{err}");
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
        assert!(!help.contains("html"), "{help}");
        for present in ["jdk 9", "jdk 8", "g1"] {
            assert!(help.contains(present), "{help}");
        }
    }
    let output = gcsift().arg("--help").output().unwrap();
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("replacement for GCViewer"), "{help}");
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
         [2.000s][info][gc] GC(1) Pause Mystery\u{1b}[31m 9000.000ms\n",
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
        .arg(fixture("g1.log"))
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
    assert!(row(&out, "throughput").contains("points) worse"), "{out}");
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
    let bad = write_log(dir.path(), "bad\u{1b}.log", "hello\n");
    let (code, out, err) = compare(&good, &bad, &[]);
    assert_eq!((code, out.as_str()), (2, ""));
    assert!(err.contains("bad") && !err.contains('\u{1b}'), "{err:?}");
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
