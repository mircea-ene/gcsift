# How gcsift gets its numbers

What each figure means, how it differs from GCViewer, and every border that decides what a finding, `check` or `compare` says. The borders are judgement values: they are chosen to fit most services, and no standard prescribes them.

## Definitions

- **Pause:** a time in which the collector stopped the whole application, as logged at its end with a length. Remark, Cleanup and the short steps of ZGC and Shenandoah count too. Concurrent work, stalls and pacing do not.
- **Serial:** it can start a full GC inside a young one. The application stops once for both, so they count as one full GC with the length of the outer pause.
- **Percentiles:** nearest rank. Of `n` sorted lengths, P99 is number `0.99 * n`, rounded up. So it is always the length of a real pause, and with less than 100 pauses it is the longest one.
- **JVM run:** one JVM from start to end. A new one begins at the line that names the collector (`Using G1`), or where uptime goes back by more than 0.1 s. Without uptime, GC ids that start again show it.
- **Run time:** from the first to the last timestamp of a run, added up over all runs. If a run begins with a pause, the time of that pause counts. The time between two runs does not count.
- **Throughput:** `100 * (1 - total pause time / run time)`. It is shown rounded down, so 99.999% appears as 99.99%. Other safepoint stops, stalls and pacing are not in it.
- **Full GC:** a pause that the JVM calls `Pause Full`, or a degenerated GC of Shenandoah that went on as a full GC. A `Pause Young (Concurrent Start) (System.gc())`, another degenerated GC and a `Major Collection` of ZGC are not full GCs.
- **Safepoint stops:** all stops of the application, GC or not. GC pauses are inside them, so do not add the two. **Time to safepoint** is how long the threads took to stop.
- **Allocation rate:** what the application allocated, divided by run time.
  - G1, Parallel and Serial: how much the heap grew between the end of one collection and the start of the next.
  - ZGC and Shenandoah: from the tables that `-Xlog:gc*` logs, because the application allocates during a collection too. It needs at least 10 collections, and is shown as "about".
- **Allocation stall, relocation stall (ZGC):** one thread had to wait for free memory, or for an object that ZGC was moving. The other threads went on.
- **Pacing (Shenandoah):** the collector slowed down threads that allocate. JDK 17 logs it for each thread, JDK 25 only as a sum over all threads.
- **Times** in the list of longest pauses are those of the log lines, so they are at the end of the pause.
- **Units:** 1 MB is 1024 KB and 1 GB is 1024 MB, as in the JVM's logs.

In the JSON report, `null` means that the log does not give the value. `schema` is 1. Look at these two fields of `summary` before you use the numbers:

- `incomplete`: why pauses or stalls may be missing from the numbers, as a sentence such as `the log ends inside Pause Full`, or `null`. If it is not `null`, every limit of `check` fails.
- `mixed`: `true` if several JVMs wrote to the log at the same time. The number of runs, run time, throughput and allocation rate are then `null`.

## Differences from GCViewer

Number, sum, average, shortest and longest pause agree with GCViewer 1.38-SNAPSHOT for our test logs of G1, Parallel, Serial and Shenandoah, apart from the first row below. These figures differ:

| | GCViewer | gcsift |
|---|---|---|
| G1 pauses with `(Evacuation Failure: ...)`, as in JDK 25 | Left out, with a warning about an unknown type | Counted |
| Percentiles in the summary file | In our logs, `pausePercentile99th` is what gcsift calls P95, and `pausePercentile99.5th` is P99 | Nearest rank |
| Run time | From the first to the last event | From the first to the last line of the log |
| Several JVM runs in one file | One timeline. Two runs of 5 s with the same uptimes last 5 s | Run times are added up, here 10 s |
| Throughput | From its run time, so slightly lower: 57.24% for `before.log` in the README | 57.47% |
| Freed memory per minute, allocation rate | What collections freed | What the application allocated |
| ZGC | Not reliable. In our JDK 17 test log it takes stalls for pauses: 49 pauses, the longest 6.366 ms | 63 pauses, the longest 0.004 ms, as in the lines of the log |
| Degenerated GCs of Shenandoah that became full GCs | Counted as degenerated | Counted as full GCs |

## Findings

A log can have several findings. The report begins with "GC needs attention" if one of them is critical or a warning. If numbers may be missing, it says that first, with the reason for which `check` fails.

### All collectors

| Finding | Critical | Warning | Note |
|---|---|---|---|
| Throughput | | under 95% | |
| Threads are slow to stop for a safepoint | | any stop that took over 100 ms to begin | |
| Full GCs that `System.gc()`, a tool or a timer asked for, and concurrent collections that `System.gc()` asked for | | | always |
| GC lines that gcsift does not understand | | | always |

If the log does not name the maximum heap, the largest size in the log takes its place.

### G1 and Shenandoah

| Finding | Critical | Warning | Note |
|---|---|---|---|
| Full GCs for lack of memory | always | | |
| Heap in use after a full GC | over 80% of the maximum heap | | |
| Full GCs to free metaspace | two or more in one JVM run, or one with the cause `Metadata GC Clear Soft References` | one | |

### G1

| Finding | Critical | Warning | Note |
|---|---|---|---|
| Evacuation failures for lack of memory | | always | |
| Evacuation failures because native code used an object (pinned regions) | | | always |
| Collections started by humongous objects | | from 10% of all collections | |

### Parallel and Serial

Full GCs are how these two clean the old generation, so what counts is their time. A **pile-up** is five full GCs in a row that took more than 75% of the time in which they came. It does not count if the heap grew meanwhile and has room again.

| Finding | Critical | Warning | Note |
|---|---|---|---|
| Full GCs for lack of memory | a pile-up, or at least five that took over 25% of a run time of 1 s or more | over 5% of run time, or one of 1 s or longer, or five in a row with no young GC between them that freed memory, if the last full GC leaves the old generation over 80% full or the log does not say | otherwise |
| The same, while the heap had less than three quarters of its maximum | a pile-up | over 5% of run time, or one of 1 s or longer | otherwise |
| Full GCs to free metaspace | as for full GCs for lack of memory, or one with the cause `Metadata GC Clear Soft References` | over 5% of run time, or one of 1 s or longer, or eight or more in one JVM run | otherwise |
| Heap in use after a full GC | over 80% of the maximum heap | | |
| Old generation in use after a full GC, if the heap is not that full | over 95% of what it can have | over 80% | |

- Five in a row are only a note if another finding already says that the heap or the old generation stays nearly full.
- Without a run time, two or more full GCs that are at least half of all collections count like five in a row.
- The old generation is judged only if at least half of the full GCs of a run, or the last one, left it that full. Its largest size is what the log proves. If the log does not, gcsift assumes that it can take all that the heap can still grow by, but at most the default of two thirds of the maximum heap (`-XX:NewRatio=2`) if its size stayed the same between two full GCs. If the log does not name the maximum heap either, this is never more than a warning.

### ZGC

| Finding | Critical | Warning | Note |
|---|---|---|---|
| OutOfMemoryError | always | | |
| Allocation stalls | always | | |
| Relocation stalls | | longest from 10 ms | shorter |
| Collections to free metaspace as a last resort | always | | |

### Shenandoah

| Finding | Critical | Warning | Note |
|---|---|---|---|
| Degenerated GCs | a pile-up, or at least five that took over 25% of a run time of 1 s or more | over 5% of run time, or from 10% of all collections, or one of 100 ms or longer | otherwise |
| Degenerated GCs in passive mode | the same | over 5% of run time, or one of 1 s or longer | otherwise |
| Pacing | | from 25% of run time for one thread | from 5% of run time for one thread, or as a sum over all threads if the log has only that |
| Collections to free metaspace as a last resort | always | | |

Without a run time, pacing is mentioned from 1 s.

## `check`

- A pause, a stall or a number of full GCs equal to the limit passes. So does a throughput equal to the limit.
- A limit fails if the log lacks the data to judge it: no pauses although there was GC, a pause that has no end, a pause or stall that cannot be read, a file that is surely missing from the middle, or a log that is cut off. For throughput, also if there is no run time.
- A log without any GC passes.
- An OutOfMemoryError in the log always fails. Only ZGC logs it.
- The longest stall of ZGC must keep `--max-stall`, or else `--max-pause`, or else `--p99`. Without any of these there is only a `NOTE`.
- Pacing of Shenandoah is a `NOTE` from 5% of run time and has no limit. `--max-stall` fails for Shenandoah, because its log does not have single waits.

## `compare`

A figure is worse if it moved in the wrong direction by at least this much:

| Figure | Least change |
|---|---|
| P50, P95, P99 and longest pause, longest stall | 0.1 ms |
| Pause time and stall time per minute | 6 ms |
| Throughput | 0.01 percentage points |
| Full GCs per hour, or their number if neither log has a run time | any |
| Number of allocation stalls | only from 0 to more |
| Number of OutOfMemoryErrors | any |
| Allocation rate, pacing | never worse |

- The table marks a figure as `worse` only from a change of 1% on, or if it rose from 0. More OutOfMemoryErrors are always marked.
- `--fail-above PCT` fails if a figure is worse and changed by more than `PCT` percent, or rose from 0. More OutOfMemoryErrors fail with any `PCT`.
- It also fails if only one log has a figure, other than the allocation rate and pacing, if neither log has pauses, or if a pause is known to be missing from one of them.
- A log with less than 30 pauses or less than 60 s of run time gets a remark that its figures are not reliable. There is also a remark if a log has no throughput, or if the collectors differ.
