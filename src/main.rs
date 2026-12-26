use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
use gcsift::check::{Limits, check, lines};
use gcsift::compare::{compare, doubts, failures, not_compared, table};
use gcsift::findings::find;
use gcsift::parse::parse_files;
use gcsift::report;
use gcsift::stats::{Summary, summarize};

/// Says what is wrong in a JVM garbage collection log, and what to try.
///
/// A replacement for GCViewer on the command line. Reads the unified logs of JDK 9 and later.
/// Supports all collectors of the JDK that free memory: G1, Parallel, Serial, ZGC and Shenandoah.
/// Does not support CMS, which JDK 14 removed, or JDK 8 logs.
#[derive(Parser)]
#[command(version, verbatim_doc_comment)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Report(ReportArgs),
    Check(CheckArgs),
    Compare(CompareArgs),
}

/// Explain a log: problems, what to try, and pause statistics
///
/// Reads unified logs of JDK 9 and later, written by G1, Parallel, Serial, ZGC or Shenandoah. Does
/// not support JDK 8 logs. To get all figures, log with
///
///   -Xlog:gc*,safepoint:file=gc.log:time,uptime,level,tags
///
/// A log of ZGC with only -Xlog:gc has no pauses and no allocation rate, but it has stalls. One of
/// Shenandoah has the pauses, but no pacing, and an allocation rate only in passive mode.
#[derive(Args)]
#[command(verbatim_doc_comment)]
struct ReportArgs {
    /// Log files, plain or gzip. Several files are read as one rotated log
    #[arg(required = true, value_name = "FILES")]
    files: Vec<PathBuf>,
    /// Output format
    #[arg(long, value_enum, default_value_t = Format::Text)]
    format: Format,
    /// Write to this file, replacing it, instead of standard output
    #[arg(short, long, value_name = "PATH")]
    output: Option<PathBuf>,
}

/// Fail a build when a log breaks your limits
///
/// Prints PASS or FAIL for each limit. Exit code 0: all pass. 1: a limit fails, also when the log
/// lacks the data to judge it, or the log shows an OutOfMemoryError, which only ZGC logs. 2: the
/// command or the log cannot be read.
///
/// ZGC makes single threads wait (stalls) when it has no memory for them. The longest stall must
/// keep --max-stall, or else --max-pause, or else --p99. Without any of them, a line that begins
/// with NOTE tells of stalls and does not change the exit code. ZGC has no full GCs, so
/// --max-full-gcs always passes for it, unless a part of the log cannot be read.
///
/// Shenandoah slows down threads that allocate (pacing), which is not in the pauses or the
/// throughput. A line that begins with NOTE tells of it if it is large, for the thread that waited
/// longest, or for all threads together if the log has only that, as with JDK 25. No limit covers
/// it, and --max-stall fails, because the log does not have single waits.
/// Its degenerated GCs count as pauses, and as full GCs only if they became one.
///
/// Reads unified logs of JDK 9 and later, written by G1, Parallel, Serial, ZGC or Shenandoah. Does
/// not support JDK 8 logs. To get all figures, log with
///
///   -Xlog:gc*,safepoint:file=gc.log:time,uptime,level,tags
///
/// A log of ZGC with only -Xlog:gc has no pauses and no allocation rate, but it has stalls. One of
/// Shenandoah has the pauses, but no pacing, and an allocation rate only in passive mode.
#[derive(Args)]
#[command(verbatim_doc_comment)]
#[command(group(ArgGroup::new("limits").required(true).multiple(true)))]
struct CheckArgs {
    /// Log files, plain or gzip. Several files are read as one rotated log
    #[arg(required = true, value_name = "FILES")]
    files: Vec<PathBuf>,
    /// Longest pause allowed, such as 200ms, 0.2s or 200 (milliseconds)
    #[arg(long, value_name = "DURATION", value_parser = duration_ms, group = "limits")]
    max_pause: Option<f64>,
    /// Longest P99 pause allowed
    #[arg(long, value_name = "DURATION", value_parser = duration_ms, group = "limits")]
    p99: Option<f64>,
    /// Longest wait of a single thread for ZGC (stall) allowed. Without it, --max-pause is the
    /// limit for that too, or else --p99
    #[arg(long, value_name = "DURATION", value_parser = duration_ms, group = "limits")]
    max_stall: Option<f64>,
    /// Most full GCs allowed
    #[arg(long, value_name = "N", group = "limits")]
    max_full_gcs: Option<usize>,
    /// Smallest share of run time outside GC pauses allowed, from 0 to 100
    #[arg(long, value_name = "PCT", value_parser = percentage, group = "limits")]
    min_throughput: Option<f64>,
}

/// Compare two logs, such as before and after a tuning change
///
/// Prints pause, throughput, full GC and allocation figures of both logs and how they changed, for
/// ZGC also those of stalls, and for Shenandoah pacing, which is never judged. Lengths that differ
/// by less than 0.1 ms, pause or stall times that differ by less than 6 ms per minute, and
/// throughput that differs by less than 0.01 percentage points do not count as worse. The first
/// allocation stalls always do, because they mean that ZGC found no room.
/// Exit code 0: compared. 1: --fail-above is given and something is worse or cannot be compared.
/// 2: the command or a log cannot be read.
///
/// Reads unified logs of JDK 9 and later, written by G1, Parallel, Serial, ZGC or Shenandoah. Does
/// not support JDK 8 logs. A log of ZGC with only -Xlog:gc has no pauses and no allocation rate.
#[derive(Args)]
#[command(verbatim_doc_comment)]
struct CompareArgs {
    /// The log from before the change, plain or gzip
    before: PathBuf,
    /// The log from after the change
    after: PathBuf,
    /// Exit with 1 if a figure is worse by more than this many percent, or rose from 0, or if the
    /// second log has more OutOfMemoryErrors
    #[arg(long, value_name = "PCT", value_parser = threshold)]
    fail_above: Option<f64>,
}

/// Above this, a percentage no longer reads as one.
const MAX_THRESHOLD: f64 = 1e6;

fn threshold(value: &str) -> Result<f64, String> {
    value
        .parse()
        .ok()
        .filter(|pct| (0.0..=MAX_THRESHOLD).contains(pct))
        // -0 would be printed with its sign.
        .map(f64::abs)
        .ok_or_else(|| format!("expected a number from 0 to {MAX_THRESHOLD}"))
}

/// Milliseconds from `200`, `200ms` or `0.2s`.
fn duration_ms(value: &str) -> Result<f64, String> {
    let (number, exponent) = if let Some(number) = value.strip_suffix("ms") {
        (number, "")
    } else if let Some(number) = value.strip_suffix('s') {
        // Moves the decimal point exactly, which multiplying by 1000 does not.
        (number, "e3")
    } else {
        (value, "")
    };
    let is_plain = number.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    format!("{number}{exponent}")
        .parse()
        .ok()
        .filter(|ms: &f64| is_plain && ms.is_finite())
        .ok_or_else(|| "expected a number with an optional ms or s".to_string())
}

fn percentage(value: &str) -> Result<f64, String> {
    value
        .parse()
        .ok()
        .filter(|pct| (0.0..=100.0).contains(pct))
        .ok_or_else(|| "expected a number from 0 to 100".to_string())
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    /// For the terminal
    Text,
    /// For other programs
    Json,
    /// One page with charts that opens offline, such as to attach to a ticket
    Html,
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) if e.use_stderr() => return fail(&e.to_string()),
        // Help or version.
        Err(e) => e.exit(),
    };
    let result = match cli.command {
        Command::Report(args) => run_report(&args),
        Command::Check(args) => run_check(&args),
        Command::Compare(args) => run_compare(&args),
    };
    result.unwrap_or_else(|message| fail(&format!("gcsift: {}", message.replace('\n', " "))))
}

/// Prints an error, which can quote file names and arguments.
fn fail(message: &str) -> ExitCode {
    say(message);
    ExitCode::from(2)
}

/// Writes to standard error, without the control characters that quoted text may have.
fn say(message: &str) {
    let mut err = io::stderr().lock();
    for line in message.lines() {
        // Nothing is left to do if standard error is closed too.
        let _ = writeln!(err, "{}", report::printable(line));
    }
}

/// Says why the numbers of a log may be incomplete. `file` begins each line, if not empty.
fn warn_about_data(file: &str, s: &Summary) {
    let mut warnings = s.warnings.clone();
    if s.unrecognized > 0 {
        let what = match s.unrecognized {
            1 => "1 GC line was".to_string(),
            n => format!("{n} GC lines were"),
        };
        warnings.push(format!(
            "{what} not recognized, so numbers may be incomplete."
        ));
    }
    if s.out_of_memory > 0 {
        warnings.push("The application ran out of memory. See the report.".to_string());
    }
    for warning in warnings {
        say(&format!("gcsift: {file}{}", warning.replace('\n', " ")));
    }
}

fn run_check(args: &CheckArgs) -> Result<ExitCode, String> {
    let log = parse_files(&args.files).map_err(|e| e.to_string())?;
    let summary = summarize(&log);
    warn_about_data("", &summary);
    let limits = Limits {
        max_pause_ms: args.max_pause,
        p99_ms: args.p99,
        max_full_gcs: args.max_full_gcs,
        min_throughput_pct: args.min_throughput,
        max_stall_ms: args.max_stall,
    };
    let verdicts = check(&summary, &limits);
    print(&lines(&verdicts)).map_err(|e| format!("standard output: {e}"))?;
    Ok(if verdicts.iter().all(|v| v.pass) {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

fn run_compare(args: &CompareArgs) -> Result<ExitCode, String> {
    let paths = [&args.before, &args.after];
    let names = paths.map(|path| path.display().to_string());
    let read = |side: usize| {
        let log = parse_files(std::slice::from_ref(paths[side])).map_err(|e| {
            // Not every error says which file it is about.
            let (message, name) = (e.to_string(), &names[side]);
            if message.starts_with(name.as_str()) {
                message
            } else {
                format!("{name}: {message}")
            }
        })?;
        let summary = summarize(&log);
        warn_about_data(&format!("{}: ", names[side]), &summary);
        Ok::<_, String>(summary)
    };
    let (before, after) = (read(0)?, read(1)?);
    for doubt in doubts(&before, &after, [&names[0], &names[1]]) {
        say(&format!("gcsift: {}", doubt.replace('\n', " ")));
    }
    let deltas = compare(&before, &after);
    let mut text = table(&deltas);
    let mut code = ExitCode::SUCCESS;
    if let Some(max_pct) = args.fail_above {
        let mut failures = failures(&deltas, max_pct);
        for (side, s) in [("before", &before), ("after", &after)] {
            if let Some(why) = s.missing_pauses() {
                failures.push(format!("{side} the change, {why}"));
            }
        }
        text.push('\n');
        if failures.is_empty() {
            let skipped = match not_compared(&deltas).join(", ") {
                none if none.is_empty() => none,
                names => format!("; not compared: {names}"),
            };
            text.push_str(&format!(
                "PASS  nothing is worse by more than {max_pct}%{skipped}\n"
            ));
        } else {
            code = ExitCode::from(1);
            for failure in failures {
                text.push_str(&format!("FAIL  {failure}\n"));
            }
        }
    }
    print(&text).map_err(|e| format!("standard output: {e}"))?;
    Ok(code)
}

fn run_report(args: &ReportArgs) -> Result<ExitCode, String> {
    if let Some(output) = &args.output
        && is_one_of(output, &args.files)
    {
        return Err(format!(
            "{} is one of the logs to read. Choose another output file.",
            output.display()
        ));
    }
    let log = parse_files(&args.files).map_err(|e| e.to_string())?;
    let summary = summarize(&log);
    let findings = find(&log, &summary);
    let text = match args.format {
        Format::Text => report::text(&summary, &findings),
        Format::Json => report::json(&summary, &findings),
        Format::Html => report::html(&log, &summary, &findings),
    };
    match &args.output {
        Some(path) => fs::write(path, text).map_err(|e| format!("{}: {e}", path.display())),
        None => print(&text).map_err(|e| format!("standard output: {e}")),
    }?;
    Ok(ExitCode::SUCCESS)
}

/// Whether `path` is the same file as one of `files`, however it is written.
fn is_one_of(path: &Path, files: &[PathBuf]) -> bool {
    // A file that does not exist yet cannot be one of them.
    identity(path).is_ok_and(|id| {
        files
            .iter()
            .any(|file| identity(file).is_ok_and(|other| other == id))
    })
}

/// Device and inode, which hard links share.
#[cfg(unix)]
fn identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).map(|file| (file.dev(), file.ino()))
}

#[cfg(not(unix))]
fn identity(path: &Path) -> io::Result<PathBuf> {
    path.canonicalize()
}

fn print(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        // The reader, such as `head`, has seen enough.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}
