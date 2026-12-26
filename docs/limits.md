# Limits

What gcsift cannot do or gets wrong, most likely first within each part. If something here is in your way, or you find a case that is missing, please [open an issue](https://github.com/mircea-ene/gcsift/issues).

The best protection from most of them is one log file for each JVM, written with

```sh
java "-Xlog:gc*,safepoint:file=gc-%p.log:time,uptime,level,tags" -jar app.jar
```

## What it does not read

- Logs of JDK 8 and older. gcsift says so and exits with 2.
- Logs of CMS and Epsilon, and of JVMs that are not based on HotSpot, such as OpenJ9.
- Zip archives and UTF-16 text. Unpack or convert them first. Plain text and gzip work.
- Logs with more than 10 million pauses and concurrent cycles, safepoints or JVM runs. gcsift keeps all of them in memory, about 300 MB for one million pauses, and exits with 2 beyond the limit. Pass fewer files or a shorter period. For a gzip file, the unpacked size decides how long it takes.
- Lines longer than 64 KB. If one has a GC id, `check` fails, because a pause may be missing.
- Versions other than JDK 17 and 25 are untested on real logs. Lines that look like GC and are not understood are counted, and the report says how many there are.

## Rotated logs

- Pass all files of a set to `report` or `check`. The JVM uses the numbers of the files again and again, so `gc.log.0` is not always the oldest. gcsift sorts by the timestamps, and says so if the order changed.
- On Windows, the usual shells do not expand `gc.log*`, so name each file.
- **The oldest or newest files are missing:** nothing in the log shows it, so there is no warning. With the oldest file, the names of the JDK and the maximum heap are also gone. For Parallel and Serial with only `-Xlog:gc`, gcsift can then be unable to tell the collector, and refuses the log.
- **A file in the middle is missing:** gcsift warns that GC ids jump. The run time includes the missing part but the pauses do not, so throughput looks too high and the rates too low. `check` fails if the log proves it: the timestamps have both `time` and `uptime` and belong to one JVM, or the names of the files have a gap, such as `gc.log.0`, `gc.log.2` and `gc.log`. Otherwise the ids may be those of another JVM, and `check` can pass. All this holds only for files that you pass one by one, see the last point.
- **No `time` and no `uptime`:** the files are read in the order in which you name them. In a wrong order, a pause can seem to have no end or a file to be missing, and `check` fails.
- **Only `uptime`, and the JVM was restarted:** the order of the files can be uncertain, and the run time wrong by the length of a file. If a pause goes on from one file to the next, `check` can then fail although the pause has an end. There is a warning, except for tiny files with hardly more than the startup lines.
- `compare` takes one file for each side. Join a set first, oldest file first:

  ```sh
  cat $(ls -tr gc.log*) > joined.log
  ```

  `ls -tr` sorts by the time of the last change, which copying can alter. Check first that `gcsift report gc.log*` does not warn about a missing file: in the joined file, gcsift does not notice one, and `check` and `compare` can then pass with wrong figures. If logs are joined in the wrong order and the result is then split again, the run time can be wrong without a warning.

## Several JVMs in one file

A JVM that was restarted and wrote to the same file is fine: gcsift tells the runs apart. This part is about JVMs that ran at the same time, for example two processes with one standard output.

- gcsift usually notices, and says that the lines are mixed. Pause lengths and the number of full GCs are still right. Run time, throughput, allocation rate, pacing and the number of runs are then unknown, so `--min-throughput` fails.
- `check` can fail although no limit is broken, because the start of one JVM's pause cannot always be matched with its end. This is most likely without `time` and `uptime`, and for Shenandoah.
- `check` can pass although one JVM was killed during a pause. This happens if another one ends a pause of the same kind, with the same GC id, within 20 ms, or at any time if the lines have no timestamps. It can also happen if two Shenandoah JVMs write to it and only one of them logs tags.
- The number of evacuation failures can be slightly wrong.
- If the second JVM did only one or two collections, the log can look like that of one JVM that was restarted. The run time is then too long.
- Two logs with only `uptime`, joined into one file, can look like one JVM if the second one begins at a later uptime and lacks its startup lines.

## Clocks

- **Only `time`, no `uptime`:** if the system clock was changed while the JVM ran, the change counts as run time, without a warning. If a JVM was idle before it was killed and then restarted, its idle time is missing from the run time or the downtime is in it, because the log does not show when it died. A restart can also go unnoticed if the first lines of the new JVM are missing. With `uptime`, all of this is right.
- **Neither:** no run time, throughput, or rates. Pauses are still right. A restart is noticed only by its startup lines, or by lines with tags after lines without.
- Times in the list of longest pauses are the end of the pause, not its start.

## Incomplete logs

- A gzip file that is cut off is read up to the cut. The report says so, and `check` fails, because pauses may be missing.
- If the log ends inside a pause, or in the middle of a line that may have been about one, `check` fails: the JVM may have been killed there. This also happens if you copy the log of a running JVM at that moment.
- If a log names its collector very late, gcsift keeps at most 16 MB of lines until then. More are dropped, with a warning, and `check` fails if there were pauses among them.

## What the log does not have

- With only `-Xlog:gc`, ZGC logs no pauses and no allocation rate, but its stalls. Shenandoah logs its pauses, but no pacing, and an allocation rate only in passive mode. The JDK version and the maximum heap are missing for all collectors, and before JDK 17 often also with `gc*`.
- With only `-Xlog:gc`, the JVM does not log when a pause starts. If it was killed in one, nothing shows it, and `check` can pass. Only Shenandoah announces its long stops there too.
- Without `safepoint` there are no safepoint stops. JDK 9 to 12 log them in an older form. gcsift reads it, but was tested only with lines written by hand.
- Shenandoah does not log waits of single threads. JDK 25 logs pacing only as a sum over all threads, which can be more than the run time without any harm. gcsift never warns about such a sum, so trouble with pacing is easy to miss there.
- Only ZGC logs an OutOfMemoryError. For the other collectors, gcsift cannot know of it.

## Numbers that are less exact

- **Allocation rate** is an estimate for all collectors, because the JVM rounds heap sizes, and what was allocated before the first and after the last collection is missing.
- For ZGC, the rate of a log of a second or two can be a third too low. It can be up to 43% too high if the application allocates many arrays just over 4 MB.
- **Percentiles** of few pauses say little. With less than 100 pauses, P99 is the longest one.

## Findings and advice

- The borders are judgement values, see [numbers.md](numbers.md#findings). A finding is a hint where to look, not a proof. Two findings can have the same cause.
- **Parallel and Serial:** the log does not say how large the old generation can become. gcsift assumes the default, two thirds of the heap. With `-Xmn` or `-XX:NewRatio`, it can recommend `-Xmx` where `-Xms` would help.
- **A rotated log without its first file** does not have the maximum heap. gcsift then compares with the largest heap in the log, and can call a heap nearly full that could still grow.
- **Parallel and Serial with a limited metaspace:** the log does not state the limit, so the first full GCs for it look like those of a normal start. They are critical only once the JVM is at its last resort.

## The HTML report

- Long logs have more pauses than a chart can show. The chart then has the longest ones in every part of the time axis, and says how many are left out. Time without any collection at the start or the end of a run can be missing from the axis.
- The table of causes has at most 100 rows, with a note about the others.
