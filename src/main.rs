use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use gcsift::findings::find;
use gcsift::parse::parse_files;
use gcsift::report;
use gcsift::stats::summarize;

/// Says what is wrong in a JVM garbage collection log, and what to try.
///
/// A replacement for GCViewer on the command line. Reads the unified logs of JDK 9 and later.
/// Does not support JDK 8 logs. G1 is the only collector supported so far.
#[derive(Parser)]
#[command(version, verbatim_doc_comment)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Report(ReportArgs),
}

/// Explain a log: problems, what to try, and pause statistics
///
/// Reads unified logs of JDK 9 and later, written by G1. Does not support JDK 8 logs. To get all
/// figures, log with
///
///   -Xlog:gc*,safepoint:file=gc.log:time,uptime,level,tags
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

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Text,
    Json,
    /// Accepted, so that the answer is better than "invalid value".
    #[value(hide = true)]
    Html,
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) if e.use_stderr() => return fail(&e.to_string()),
        // Help or version.
        Err(e) => e.exit(),
    };
    let Command::Report(args) = cli.command;
    match run_report(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => fail(&format!("gcsift: {}", message.replace('\n', " "))),
    }
}

/// Prints an error, which can quote file names and arguments.
fn fail(message: &str) -> ExitCode {
    let mut err = io::stderr().lock();
    for line in message.lines() {
        // Nothing is left to do if standard error is closed too.
        let _ = writeln!(err, "{}", report::printable(line));
    }
    ExitCode::from(2)
}

fn run_report(args: &ReportArgs) -> Result<(), String> {
    let render = match args.format {
        Format::Text => report::text,
        Format::Json => report::json,
        Format::Html => return Err("HTML output is not available yet".to_string()),
    };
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
    let text = render(&summary, &findings);
    match &args.output {
        Some(path) => fs::write(path, text).map_err(|e| format!("{}: {e}", path.display())),
        None => print(&text).map_err(|e| format!("standard output: {e}")),
    }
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
