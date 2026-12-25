//! Prints `count total min max avg` of a log's GC pauses, in milliseconds, for `tools/oracle.sh`.

use std::path::PathBuf;
use std::process::ExitCode;

use gcsift::{parse::parse_files, stats::summarize};

fn main() -> ExitCode {
    let Some(path) = std::env::args_os().nth(1).map(PathBuf::from) else {
        eprintln!("usage: summary <log>");
        return ExitCode::from(2);
    };
    let log = match parse_files(&[path]) {
        Ok(log) => log,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    match summarize(&log).pauses {
        Some(p) => println!(
            "{} {:.3} {:.3} {:.3} {:.6}",
            p.count, p.total_ms, p.min_ms, p.max_ms, p.avg_ms
        ),
        None => println!("0 0.000 - - -"),
    }
    ExitCode::SUCCESS
}
