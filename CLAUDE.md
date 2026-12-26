# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

gcsift is a command-line analyzer for JVM garbage collection logs (JDK 9+ unified logging) and a replacement for GCViewer. It has three commands: `report` (text, JSON, HTML), `check` (limits for CI) and `compare` (before and after a change).

## Commands

```sh
cargo build --release
cargo test
cargo test --test g1                              # one file in tests/
cargo test --test g1 parses_g1_pauses             # one test
cargo test --lib stats::                          # unit tests of one module
cargo clippy --all-targets -- -D warnings
cargo fmt --check
cargo run -- report tests/fixtures/g1.log
```

There is no CI, so run tests, clippy and the format check before each push. The oldest supported Rust is 1.88 (`rust-version` in `Cargo.toml`), and the code must also build on Windows.

The scripts in `tools/` need a JDK. Each one describes its options at the top:

- `tools/make-fixtures.sh [name.log...]` makes the logs in `tests/fixtures` from real JVM runs. It needs JDK 17 as `java`, and JDK 25 at `$JAVA25`.
- `GCVIEWER_CLASSES=<dir> tools/oracle.sh <log>...` compares pause statistics with GCViewer. It names the errors of GCViewer that are known.
- `tools/bench.sh [G1|Z|Shenandoah]` measures time and memory. It can measure GCViewer and GCToolKit too.

## Architecture

Data goes one way: files → `input` → `line` → `parse` → `Log` → `stats::summarize` → `Summary` → `findings::find` → `report`. `check` and `compare` use only the `Summary`. `main.rs` holds the command line and the exit codes.

- **`input.rs`** puts rotated files in order, removes repeated ones, opens gzip, and rejects zip and UTF-16.
- **`line.rs`** splits one line into decorators, GC id and message. All decorators are optional, so any of time, uptime and tags can be missing.
- **`parse.rs`** is the core. Its `Reader` handles everything that does not depend on the collector: which collector it is, where a new JVM run begins, pauses that start and never end, output of several JVMs in one stream, safepoints, and missing files. Lines are held back until one gives the collector away.
- **`runs.rs`** has the clocks and GC ids of one JVM run. GC ids and uptime start again after a restart, so an event is identified by run and GC id together.
- **`collector/`** has one `CollectorParser` for each log format: `g1`, `generational` (Parallel and Serial), `zgc`, `shenandoah`. They turn lines into the collector-neutral `Event`s of `model.rs`. `collector/mod.rs` also answers what a collector can do (`can_stall`, `has_full_gcs`, `hides_allocation`). Prefer that to matching on `Collector` elsewhere. The exception is advice in `findings.rs`, which names flags of one collector.
- **`report/content.rs`** has the wording that text and HTML share. `report/chart.rs` draws inline SVG, and the HTML page has no script and loads nothing.

Only the command line and the JSON report are stable. `Summary` and `Finding` are serialized as they are, so a new public field shows up in the JSON unless it has `#[serde(skip)]`. Raise `SCHEMA` in `report/json.rs` when a field changes its meaning or goes away.

## Rules that the code depends on

- **`check` must never pass on a log whose pauses were missed, unfinished or not read.** This is the worst possible bug. A false failure is the second worst. `Summary::incomplete` holds the reason, and `check`, `compare --fail-above` and the headline of the report all use it.
- A value that the log does not give is `None`, shown as `null` or "not available". Never use 0 or a guess for it.
- A limit fails if the log lacks the data to judge it. Nothing fails because of a limit that the user did not set, except for lost data and an `OutOfMemoryError`.
- GC lines that no rule matches are counted in `unrecognized`, and possible pauses among them also in `unread_pauses`. Do not drop them silently.
- Exit codes: 0 is success, 1 is a broken limit or a regression, 2 is a usage or input error.
- Durations are `f64` milliseconds, times are `f64` seconds, sizes are `u64` KB of 1024 bytes. Percentiles use nearest rank.
- Text from a log or a file name can contain control characters. Terminal output goes through `printable`, and HTML and JSON escape with `is_unprintable` (`report/content.rs`).
- Parsing must stay linear in the size of the log, and memory bounded. A 300 MB log takes about 1.2 s.
- No `unsafe` code and no network access.

## Tests

- Files in `tests/` go through the public API, or through the binary (`cli.rs`). Most tests write a few log lines inline. The fixtures are logs of real JVMs, so do not edit them by hand. Keep each one under 200 KB. Those from JDK 25 are named `*_jdk25.log`, or belong to a mode that JDK 17 does not have.
- For a change in parsing, also test logs with only `-Xlog:gc`, without tags, with only one clock, cut off in the middle of a line, and of a JVM that was killed and restarted in the same file. Most earlier bugs were in these cases.

## Sources and licenses

- Before fixing how a log line is read, look at how [GCToolKit](https://github.com/microsoft/gctoolkit) and [GCViewer](https://github.com/chewiebug/GCViewer) handle it. They already know many special cases.
- GCToolKit is MIT licensed. Line formats were ported from its commit `55f1e2a`, see `NOTICE`. It has no Shenandoah parser, so those formats come from real logs.
- GCViewer is LGPL. Never copy or translate its code or its test logs into this repository. Run it as a black box with `tools/oracle.sh`.
- Present gcsift as a replacement for GCViewer, but never as affiliated with it or with Microsoft.

## Documentation to keep in step

- `docs/numbers.md` lists every definition and every threshold of the findings, `check` and `compare`. Change it together with the code.
- `docs/limits.md` lists the cases in which gcsift is wrong or cannot know. Add an entry when you accept such a case.
- The help texts in `main.rs` and the examples in `README.md` show real behaviour and output.
