#!/usr/bin/env bash
# Measures how long gcsift takes for a large log, and how much memory it needs.
#
# Usage: [GCVIEWER_CLASSES=<dir>] [GCTOOLKIT_JARS=<dir>] tools/bench.sh [G1|Z|Shenandoah]
#
# Needs cargo and a JDK, as `java` and `javac`. On Linux also GNU time, as /usr/bin/time. Takes some
# minutes and about 1 GB of disk space in a temporary directory, which it removes. Apart from that,
# cargo can download the crates that it needs.
#
# The log is one real JVM run of 5 s, repeated with rising times and GC ids until it is large enough.
# Each command runs once before those that count, because the first run can also wait for the disk,
# or for the system to check a new program.
#
# Set these to change what it does:
#   SIZE_MB           size of the log, default 300
#   RUNS              how many runs of each command count, default 5
#   GCVIEWER_CLASSES  directory with compiled GCViewer classes, to measure GCViewer too
#   GCTOOLKIT_JARS    directory with the jars of GCToolKit (api, parser, vertx) and of all that they
#                     need, to measure GCToolKit too, with GcToolKitPauses.java and only for G1
#   JAVA_HEAP         -Xmx for GCViewer and GCToolKit, default 1g
set -euo pipefail
export LC_ALL=C

root=$(cd "$(dirname "$0")/.." && pwd)
collector=${1:-G1}
size_mb=${SIZE_MB:-300}
runs=${RUNS:-5}
heap=${JAVA_HEAP:-1g}
case $collector in
G1) churn=(5000 21000 3000) ;;
Z) churn=(5000 9000 0) ;;
Shenandoah) churn=(5000 17000 300) ;;
*)
    echo "usage: [GCVIEWER_CLASSES=<dir>] [GCTOOLKIT_JARS=<dir>] $0 [G1|Z|Shenandoah]" >&2
    exit 2
    ;;
esac
if [ -n "${GCVIEWER_CLASSES:-}" ] && [ ! -d "$GCVIEWER_CLASSES/com/tagtraum" ]; then
    echo "$0: no compiled GCViewer classes in $GCVIEWER_CLASSES" >&2
    exit 2
fi
if [ -n "${GCTOOLKIT_JARS:-}" ]; then
    if [ "$collector" != G1 ] || ! ls "$GCTOOLKIT_JARS"/gctoolkit-api-*.jar >/dev/null 2>&1; then
        echo "$0: GCToolKit needs G1, and its jars in $GCTOOLKIT_JARS" >&2
        exit 2
    fi
fi
if [ ! -x /usr/bin/time ]; then
    echo "$0 needs /usr/bin/time" >&2
    exit 2
fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

cargo build --release --locked --quiet --manifest-path "$root/Cargo.toml" --target-dir "$tmp/target"
gcsift=$tmp/target/release/gcsift

javac -d "$tmp" "$root/tools/Churn.java"
java -Xmx128m "-XX:+Use${collector}GC" \
    "-Xlog:gc*,safepoint:file=$tmp/one.log:time,uptime,level,tags:filecount=0" \
    -cp "$tmp" Churn "${churn[@]}"

# Repeats the log COPIES times as if one JVM had gone on: `[date][uptime][level][tags] GC(id) ...`.
# Only the first copy keeps the lines before the first GC, and only the last one those at the exit.
repeat() {
    local copies=$1 last_uptime last_id files=() i
    read -r last_uptime last_id < <(awk '
        { split($0, part, /[][]+/); uptime = part[3] + 0 }
        match($0, /\] GC\([0-9]+/) { id = substr($0, RSTART + 5, RLENGTH - 5) + 0; if (id > max) max = id }
        END { printf "%.3f %d\n", uptime, max }' "$tmp/one.log")
    for ((i = 0; i < copies; i++)); do files+=("$tmp/one.log"); done
    awk -v copies="$copies" -v run_s="$last_uptime" -v ids="$((last_id + 1))" '
        BEGIN { split("31 28 31 30 31 30 31 31 30 31 30 31", month_days, " ") }
        function next_day(date,    y, m, d) {
            y = substr(date, 1, 4) + 0; m = substr(date, 6, 2) + 0; d = substr(date, 9, 2) + 1
            if (d > month_days[m] + (m == 2 && y % 4 == 0)) { d = 1; m++ }
            if (m > 12) { m = 1; y++ }
            return sprintf("%04d-%02d-%02d", y, m, d)
        }
        FNR == 1 { copy++; has_begun = copy == 1; shift_s = (copy - 1) * run_s; shift_id = (copy - 1) * ids }
        !has_begun && !/\] GC\([0-9]+\)/ { next }
        { has_begun = 1 }
        copy < copies && /\[gc,heap,exit/ { next }
        {
            # [2026-01-31T23:59:59.999+0100][12.345s][info][gc] GC(6) Pause ...
            date = substr($0, 2, 10)
            seconds = substr($0, 13, 2) * 3600 + substr($0, 16, 2) * 60 + substr($0, 19, 6) + shift_s
            millis = int(seconds * 1000 + 0.5)
            while (millis >= 86400000) { millis -= 86400000; date = next_day(date) }
            zone = substr($0, 25, index($0, "]") - 25)
            rest = substr($0, index($0, "]") + 2)
            uptime = rest + shift_s
            rest = substr(rest, index(rest, "]"))
            if (match(rest, /\] GC\([0-9]+/)) {
                id = substr(rest, RSTART + 5, RLENGTH - 5) + shift_id
                rest = substr(rest, 1, RSTART + 4) id substr(rest, RSTART + RLENGTH)
            }
            printf "[%sT%02d:%02d:%02d.%03d%s][%.3fs%s\n", date, int(millis / 3600000), \
                int(millis / 60000) % 60, int(millis / 1000) % 60, millis % 1000, zone, uptime, rest
        }' "${files[@]}"
}
one_bytes=$(wc -c <"$tmp/one.log")
repeat $((size_mb * 1048576 / one_bytes + 1)) >"$tmp/gc.log"

# A warning would mean that the log is not what gcsift takes for one healthy JVM run.
if ! "$gcsift" check "$tmp/gc.log" --max-pause 3600s >/dev/null 2>"$tmp/warnings.txt" ||
    [ -s "$tmp/warnings.txt" ]; then
    cat "$tmp/warnings.txt" >&2
    echo "$0: the log is not valid" >&2
    exit 1
fi

# Runs a command and prints its seconds and its peak memory in MB (of 1024 KB).
timed() {
    if [ "$(uname)" = Darwin ]; then
        /usr/bin/time -l -o "$tmp/time.txt" "$@" >/dev/null 2>"$tmp/err.txt" || return
        awk '/ real /{ s = $1 } /maximum resident set size/{ mb = $1 / 1048576 }
            END { printf "%.2f %.0f\n", s, mb }' "$tmp/time.txt"
    else
        /usr/bin/time -f '%e %M' -o "$tmp/time.txt" "$@" >/dev/null 2>"$tmp/err.txt" || return
        awk '{ printf "%.2f %.0f\n", $1, $2 / 1024 }' "$tmp/time.txt"
    fi
}

# measure NAME COMMAND...
measure() {
    local name=$1 first result i
    shift
    if ! first=$(timed "$@"); then
        echo "$name failed:" >&2
        head -20 "$tmp/err.txt" >&2
        return 1
    fi
    : >"$tmp/runs.txt"
    for ((i = 0; i < runs; i++)); do
        result=$(timed "$@")
        echo "$result" >>"$tmp/runs.txt"
    done
    # The middle one of the sorted values, or the lower of the two in the middle.
    median() { cut -d ' ' -f "$1" "$tmp/runs.txt" | sort -n | sed -n "$(((runs + 1) / 2))p"; }
    printf '%-24s median %6s s %6s MB   first %s s   runs:%s\n' "$name" "$(median 1)" "$(median 2)" \
        "${first% *}" "$(awk '{ printf " %s s/%s MB", $1, $2 }' "$tmp/runs.txt")"
}

echo "System:  $(uname -srm)"
echo "Java:    $(java -version 2>&1 | sed -n 2p)"
echo "gcsift:  $("$gcsift" --version), commit $(git -C "$root" rev-parse --short HEAD 2>/dev/null || echo unknown)"
echo "Log:     $collector, $(($(wc -c <"$tmp/gc.log") / 1048576)) MB, $(($(wc -l <"$tmp/gc.log"))) lines"
"$gcsift" report "$tmp/gc.log" | grep -E '^  (Run time|GC pauses, total) ' | sed 's/^  /         /'
echo
measure "gcsift report" "$gcsift" report "$tmp/gc.log"
measure "gcsift report, HTML" "$gcsift" report "$tmp/gc.log" --format html
measure "gcsift check" "$gcsift" check "$tmp/gc.log" --max-pause 3600s
if [ -n "${GCVIEWER_CLASSES:-}" ]; then
    # Its summary as a file, without its window and without a chart.
    measure "GCViewer, -Xmx$heap" java "-Xmx$heap" -Djava.awt.headless=true -cp "$GCVIEWER_CLASSES" \
        com.tagtraum.perf.gcviewer.GCViewer "$tmp/gc.log" "$tmp/summary.csv" -t SUMMARY
    if [ ! -s "$tmp/summary.csv" ]; then
        echo "GCViewer wrote no summary" >&2
        exit 1
    fi
fi
if [ -n "${GCTOOLKIT_JARS:-}" ]; then
    # It is a library, so this measures a small program that only sums up the pauses.
    javac -p "$GCTOOLKIT_JARS" --add-modules com.microsoft.gctoolkit.api -d "$tmp" "$root/tools/GcToolKitPauses.java"
    gctoolkit=(java "-Xmx$heap" -p "$GCTOOLKIT_JARS" --add-modules ALL-MODULE-PATH -cp "$tmp" GcToolKitPauses "$tmp/gc.log")
    measure "GCToolKit, -Xmx$heap" "${gctoolkit[@]}"
    echo "GCToolKit found: $("${gctoolkit[@]}" 2>/dev/null)"
fi
