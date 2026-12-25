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
    for args in [&["--help"][..], &["report", "--help"]] {
        let output = gcsift().args(args).output().unwrap();
        assert!(output.status.success());
        let help = String::from_utf8(output.stdout).unwrap().to_lowercase();
        for missing in ["html", "check", "compare"] {
            assert!(!help.contains(missing), "{help}");
        }
        for present in ["jdk 9", "jdk 8", "g1"] {
            assert!(help.contains(present), "{help}");
        }
    }
    let output = gcsift().arg("--help").output().unwrap();
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("replacement for GCViewer"), "{help}");
}
