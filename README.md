# gcsift

**A modern, command-line replacement for [GCViewer](https://github.com/chewiebug/GCViewer), written in Rust.**

gcsift reads the garbage collection log of a JVM and says whether GC caused a problem, which events did it, and what to try. It can also fail a build when a log breaks your limits, and compare two logs from before and after a change. It is for Java developers who have a log from JDK 9 or later and want an answer in the terminal. It runs on your machine, needs no JVM, and does not use the network.

It reads a log of 319 MB in 1.25 s with 69 MB of memory. GCViewer needs 8.60 s and 1113 MB for the same log, see [Benchmark](#benchmark).

<img src="docs/report.png" width="720" alt="The HTML report of gcsift: findings with advice, sorted by severity, above a chart of all pauses over time">

The same log in the terminal:

```console
$ gcsift report before.log
GC needs attention: 2 critical problems, 3 warnings, 1 note. Longest pause 5.498 ms, P99 0.408 ms,
throughput 57.47%.

Findings
  CRITICAL  12 full GCs stopped the application
            They took 11.850 ms in total, the longest 1.165 ms. Cause: G1 Compaction Pause.
            Advice: Raise -Xmx, or start marking earlier with -XX:-G1UseAdaptiveIHOP and a lower
            -XX:InitiatingHeapOccupancyPercent (default 45).
  CRITICAL  The heap stays nearly full after a full GC
            13 of 13 full GCs left it over 80% full. At worst, 104 MB of 128 MB were still in use,
            81.2% of the maximum heap.
            Advice: Live data nearly fills the heap. Raise -Xmx, or look for a leak in a heap dump.
...
```

## Install

There is no release yet, so build it from source. You need [Rust](https://www.rust-lang.org/tools/install) 1.88 or later.

```sh
cargo install --locked --git https://github.com/mircea-ene/gcsift
```

This puts `gcsift` into `~/.cargo/bin`. `gcsift --help` and `gcsift check --help` describe all options.

## Log what gcsift needs

Start your application with this option. The quotes keep the shell from expanding the `*`.

```sh
java "-Xlog:gc*,safepoint:file=gc.log:time,uptime,level,tags" -jar app.jar
```

- `gc*` logs the details of each collection. With only `gc`, a ZGC log has no pauses at all.
- `safepoint` adds the stops that are not GC, and how long threads took to stop.
- `time,uptime` lets gcsift tell JVM restarts apart and put files in order.

The JVM starts a new file every 20 MB and keeps only the last five old ones. To keep more, add for example `:filecount=20,filesize=50M` at the end, or `:filecount=0` for a single file without a limit. If several JVMs run in one directory, give each its own file with `file=gc-%p.log`.

## Use

The two logs in these examples come from a small test program in this repository. It keeps about 100 MB of arrays in memory and allocates as fast as it can. The second run follows the advice of the first report: more heap and larger G1 regions. Your numbers will differ.

```sh
git clone https://github.com/mircea-ene/gcsift && cd gcsift
mkdir example && javac -d example tools/Churn.java && cd example
java -XX:+UseG1GC -Xmx128m \
  "-Xlog:gc*,safepoint:file=before.log:time,uptime,level,tags:filecount=0" \
  Churn 5000 21000 3000
java -XX:+UseG1GC -Xmx256m -XX:G1HeapRegionSize=8m \
  "-Xlog:gc*,safepoint:file=after.log:time,uptime,level,tags:filecount=0" \
  Churn 5000 21000 3000
```

### `gcsift report`: what is wrong

`gcsift report before.log` begins as shown at the top. After the findings come the figures:

```console
...
Summary
  Collector                  G1
  JDK                        17.0.7+7
  Maximum heap               128 MB
  JVM runs                   1
  Run time                   5.025 s
  Throughput                 57.47% of run time is outside GC pauses
  Allocation rate            14038.6 MB/s
  GC pauses, total           2.137 s in 10016 pauses
  Safepoint stops, total     2.748 s (GC pauses and all other stops)
  Longest time to safepoint  1.281 ms
  Full GCs                   13
  Pause length               min 0.022 ms, average 0.213 ms, max 5.498 ms
  Pause percentiles          P50 0.265 ms, P95 0.347 ms, P99 0.408 ms, P99.9 1.028 ms
...
```

The report ends with the pauses by cause and the five longest pauses. Two other formats:

```sh
gcsift report before.log --format html -o before.html   # one page with charts, works offline
gcsift report before.log --format json                  # for other programs
```

Pass all files of a rotated log together, plain or gzip: `gcsift report gc.log*`. gcsift puts them in order by their timestamps.

### `gcsift check`: fail a build

```console
$ gcsift check after.log --max-pause 50ms --p99 20ms --max-full-gcs 0 --min-throughput 50
PASS  max pause: 5.824 ms (limit 50.000 ms)
PASS  P99 pause: 2.016 ms (limit 20.000 ms)
FAIL  full GCs: 1 (limit 0)
PASS  throughput: 61.99% (limit at least 50%)
```

The exit code is 0 if all limits pass, 1 if one fails, and 2 if the command or the log cannot be read. A limit also fails if the log lacks the data to judge it, for example because the JVM was killed during a pause. For ZGC there is also `--max-stall`, for threads that had to wait for memory.

### `gcsift compare`: did the change help

```console
$ gcsift compare before.log after.log
gcsift: before.log: less than 1 minute of run time, too little for reliable rates
gcsift: after.log: less than 1 minute of run time, too little for reliable rates
Metric                           Before           After  Change
P50 pause                      0.265 ms        0.764 ms  +188.3%                 worse
P95 pause                      0.347 ms        1.664 ms  +379.5%                 worse
P99 pause                      0.408 ms        2.016 ms  +394.1%                 worse
max pause                      5.498 ms        5.824 ms  +5.9%                   worse
pause time per minute          25.518 s        22.803 s  -10.6%
throughput                       57.47%          61.99%  +7.9% (+4.52 points)
full GCs per hour               9313.43          716.28  -92.3%
allocation rate            14038.6 MB/s    18157.0 MB/s  +29.3%
```

Here the larger heap removed all full GCs except the one that the program asks for, and GC takes less time in total, but each pause is longer.

With `--fail-above 10`, the exit code is 1 if a figure got worse by more than 10%. `compare` takes one file for each side. Join a rotated log first, oldest file first: `cat $(ls -tr gc.log*) > joined.log`. Make sure that no file is missing, because gcsift cannot see that in a joined log.

## In CI

Run your load test with the option above, then check the log. As steps of a GitHub Actions job, whose runners have Rust:

```yaml
- run: cargo install --locked --git https://github.com/mircea-ene/gcsift
- run: java "-Xlog:gc*,safepoint:file=gc.log:time,uptime,level,tags:filecount=0" -jar load-test.jar
- run: gcsift check gc.log --max-pause 200ms --p99 50ms --max-full-gcs 0 --min-throughput 95
- run: gcsift report gc.log --format html -o gc.html
  if: always()
- uses: actions/upload-artifact@v4
  if: always()
  with:
    name: gc-report
    path: gc.html
```

Replace `load-test.jar` and the limits with your own.

## Coming from GCViewer

| In GCViewer | In gcsift |
|---|---|
| `java -jar gcviewer.jar gc.log summary.csv` | `gcsift report gc.log`, or `--format json` for programs |
| Chart, or `chart.png` on the command line | `--format html`: pauses over time, heap before and after each collection, pauses by length |
| Data panel: number, sum, average, shortest and longest pause | The same figures in the summary of the report |
| Event details | Pauses by cause, and the five longest pauses |
| Parser messages | "About the input" in the report |
| `gc.log.0;gc.log.1;gc.log.2` | `gcsift report gc.log*` |
| Freed memory per minute | Allocation rate, which is [measured differently](docs/numbers.md#differences-from-gcviewer) |

What GCViewer can do and gcsift cannot:

- Read logs of JDK 8 and older, and of IBM, HP-UX and JRockit JVMs. For these, keep using GCViewer.
- Read logs of CMS, which JDK 14 removed.
- Show the log in a window.
- Export CSV and other formats with one line for each event. The JSON report has the summary, with pauses by cause and the longest pauses, and the findings.
- Show the sizes of the young and old generation and of the metaspace, and how much was promoted.

gcsift is an independent project and is not affiliated with GCViewer.

## Supported collectors and JDKs

Tested with logs of Temurin 17.0.7 and 25.0.5:

| Collector | JDK 17 | JDK 25 |
|---|---|---|
| G1, Parallel, Serial | yes | yes |
| ZGC | yes | yes (generational, the only one there) |
| Shenandoah | yes | yes, also generational |

Other versions from JDK 9 on use the same log format with small differences. gcsift knows those of older versions, but was not tried on real logs of them. If it cannot read a GC line, it says so. Epsilon is not supported, because it never collects.

## Benchmark

gcsift against [GCViewer](https://github.com/chewiebug/GCViewer) and Microsoft's [GCToolKit](https://github.com/microsoft/gctoolkit), on the same G1 log of 319 MB with 2.9 million lines and 199,254 pauses:

| | Time | Peak memory | gcsift is |
|---|---|---|---|
| **`gcsift report`** | **1.25 s** | **69 MB** | |
| GCViewer, summary only | 8.60 s | 1113 MB | 6.9 times faster, with 1/16 of the memory |
| GCToolKit, pauses only | 23.10 s | 1243 MB | 18 times faster, with 1/18 of the memory |

`gcsift report --format html` took 1.27 s and 75 MB, `gcsift check` 1.24 s and 69 MB.

What to know about these numbers:

- Each is the median of 5 runs, after a first one that does not count. The time includes the start of the JVM. The log is one real run of 5 s, repeated about 20 times with rising times and GC ids, and was in the disk cache.
- Both Java programs ran with `-Xmx1g`. More memory does not make GCToolKit faster: with `-Xmx4g` it took 22.11 s and 2801 MB for a log of 313 MB. GCViewer also works with less: with `-Xmx512m` it took 9.06 s and 641 MB for a log of 321 MB.
- The programs do not do the same work. GCViewer also has a window, and can export one line for each event. GCToolKit is a library for writing your own analysis, so this measures [a small program](tools/GcToolKitPauses.java) that only counts and sums up the pauses, with its log messages turned off. gcsift does its full report, with findings and advice.
- GCToolKit found 161,766 pauses. In a smaller log of the same kind, the difference was exactly the `Pause Cleanup` lines, which it leaves out.
- Machine: Apple M2 Max, 96 GB of memory, macOS 27.2.1, Temurin 17.0.7. Versions: gcsift 0.1.0, GCViewer 1.38-SNAPSHOT built from commit `fe447ec`, and GCToolKit 3.7.0 with Vert.x 4.5.14.

To repeat this, with a directory that holds the jars of GCToolKit and of everything it needs:

```sh
GCVIEWER_CLASSES=/path/to/gcviewer/target/classes GCTOOLKIT_JARS=/path/to/jars tools/bench.sh
```

## How the numbers are defined

- **Pause:** a time in which GC stopped the whole application. Concurrent work is not a pause.
- **P99:** 99% of the pauses were this long or shorter. It is always the length of a real pause.
- **Throughput:** the share of run time outside GC pauses.
- **Full GC:** a pause that the JVM calls `Pause Full`. A collection that `System.gc()` starts while the application runs is not one.
- **Allocation rate:** how much the application allocated per second of run time.

[docs/numbers.md](docs/numbers.md) has the exact definitions, the differences from GCViewer, and every border that the findings, `check` and `compare` use.

## Limits

- Several JVMs that write to one file at the same time: gcsift often notices and says so, but run time and throughput are then unknown, and `check` can be wrong. Write one file for each JVM. A JVM that was restarted is fine.
- If the first or last file of a rotated log is missing, gcsift cannot know. If one in the middle is missing, it warns, and throughput looks better than it was. `check` fails if the log proves it. This works only for files that you pass one by one: in a file that you joined yourself, gcsift does not notice a missing part.
- Logs without `time` or `uptime` have no throughput and no rates, and files are read in the order in which you name them.
- With only `-Xlog:gc`, ZGC logs no pauses, and Shenandoah not how much it slowed down threads. A JVM that was killed during a pause then often leaves no trace of it.
- gcsift keeps every pause in memory, about 300 MB for one million, and refuses logs with more than 10 million.
- Advice comes from rules with fixed borders. They fit most services, not every one.

[docs/limits.md](docs/limits.md) has the whole list.

## Credits

Knowledge of the log formats was ported from Microsoft's [GCToolKit](https://github.com/microsoft/gctoolkit) (MIT, see [NOTICE](NOTICE)). gcsift is not affiliated with Microsoft, and contains no code of GCViewer.

## License

[MIT](LICENSE)
