#!/usr/bin/env bash
# Checks gcsift's pause statistics against GCViewer, run as a black box. GCViewer misreads ZGC, so
# logs of ZGC are checked against a sum of their raw lines instead. Those of Shenandoah are checked
# against both, because GCViewer does not tell which degenerated GCs became full GCs.
#
# Usage: GCVIEWER_CLASSES=<dir> tools/oracle.sh <log>...
# Exits 1 if any metric differs or a log cannot be read, 2 on a usage error.
#
# Not compared: percentiles, whose labels GCViewer shifts, and total time and throughput, where
# it takes all JVM runs in a file for one timeline.
set -uo pipefail

if [ $# -eq 0 ] || [ ! -d "${GCVIEWER_CLASSES:-}" ]; then
    echo "usage: GCVIEWER_CLASSES=<compiled GCViewer classes> $0 <log>..." >&2
    exit 2
fi
if ! command -v jq >/dev/null; then
    echo "$0 needs jq" >&2
    exit 2
fi
root=$(cd "$(dirname "$0")/.." && pwd) || exit 2
tmp=$(mktemp -d) || exit 2
trap 'rm -rf "$tmp"' EXIT

# known_error LOG PATTERN TEXT
# Prints a GCViewer error and how many lines of the log it concerns, if there are any.
known_error() {
    local lines
    lines=$(grep -cE "$2" "$1")
    if [ "$lines" -gt 0 ]; then
        echo "  known GCViewer error, $lines lines in this log: $3"
        explained=1
    fi
}

# Why GCViewer is known to be wrong about this log, if it is.
known_errors() {
    explained=0
    if ! grep -qF '[gc,' "$1"; then
        known_error "$1" 'To-space exhausted' \
            "in a -Xlog:gc G1 log it adds a pause of 0 ms for each 'To-space exhausted', so pauseCount is too high and minPause is 0"
    fi
    known_error "$1" 'Pause Young .*\(Evacuation Failure: .*ms$' \
        "it drops young pauses that JDK 25 marks '(Evacuation Failure: ...)', so pauseCount and the total are too low"
    known_error "$1" 'Total time for which application threads were stopped' \
        "before JDK 13 it adds every safepoint stop to the pauses"
    local nested
    # The full GC ends first and has the next id.
    nested=$(awk 'match($0, /GC\([0-9]+\) Pause (Young|Full) .*ms$/) {
        id = substr($0, RSTART + 3) + 0
        if ($0 ~ /Pause Young/ && full == id + 1) n++
        full = $0 ~ /Pause Full/ ? id : -1
    } END { print n + 0 }' "$1")
    if [ "$nested" -gt 0 ]; then
        echo "  known GCViewer error, $nested pairs in this log: it counts a full GC nested in a young GC twice"
        explained=1
    fi
    if [ "$explained" = 1 ]; then
        echo "  any difference beyond those lines is unexplained"
    else
        echo "  this difference is unexplained"
    fi
}

# What GCViewer itself complained about, shortened to the first few lines.
gcviewer_messages() {
    local total
    total=$(grep -cE 'SEVERE|WARNING|Exception' "$1")
    if [ "$total" -gt 0 ]; then
        echo "  GCViewer logged $total errors and warnings, the first of them:"
        grep -E 'SEVERE|WARNING|Exception' "$1" | head -5 | cut -c 1-200 | sed 's/^/    /'
    fi
}

# compare LOG_SUMMARY GCVIEWER_CSV
# GCViewer prints seconds: the total with 2 decimals and the others with 6, without trailing
# zeros. A value matches if it rounds to what is printed.
compare() {
    awk -v ours="$1" '
        BEGIN { FS = "; "; split(ours, o, " ") }
        { v = $2; gsub(/,/, "", v); theirs[$1] = v }
        function check(name, label, mine, value, tolerance,    ok, diff) {
            ok = value ~ /^[0-9]+(\.[0-9]+)?$/
            if (ok) {
                diff = mine - value
                ok = (diff < 0 ? -diff : diff) <= tolerance + 1e-9
            }
            if (!ok) failed = 1
            printf "  %-8s %-22s gcsift=%s gcviewer=%s\n", ok ? "ok" : "MISMATCH", name, label, \
                (value == "" ? "(missing)" : value)
        }
        function seconds(name, ms, tolerance) {
            check(name, sprintf("%.9g", ms / 1000), ms / 1000, theirs[name], tolerance)
        }
        END {
            # GCViewer leaves out the count of a log that has no pauses.
            count = "pauseCount" in theirs ? theirs["pauseCount"] : 0
            check("pauseCount", o[1], o[1], count, 0)
            if (o[1] > 0) {
                seconds("accumPause", o[2], 0.005)
                # accumPause is too coarse to show a small error, so also total the average.
                check("pauseCount*avgPause", sprintf("%.9g", o[2] / 1000), o[2] / 1000, \
                    sprintf("%.6f", count * theirs["avgPause"]), count * 0.0000005)
                seconds("minPause", o[3], 0.0000005)
                seconds("maxPause", o[4], 0.0000005)
                seconds("avgPause", o[5], 0.0000005)
            }
            exit failed
        }' "$2"
}

# compare_raw LOG_SUMMARY LOG PAUSES
# Adds up the lines that end with a pause in the pattern PAUSES and its length.
compare_raw() {
    awk -v ours="$1" -v pauses="GC\\\\([0-9]+\\\\) ([yYO]: )?Pause $3 [0-9.]+ms\\r?$" '
        BEGIN { split(ours, o, " ") }
        match($0, /GC\([0-9]+\) (Cannot finish degeneration, upgrading to|Degenerated GC upgrading to|Cancelling GC: Upgrade To) Full GC\r?$/) {
            upgraded++
        }
        $0 ~ pauses {
            sub(/ms\r?$/, "")
            count++
            total += $NF
            if ($NF + 0 > max) max = $NF + 0
            full += / Pause Full /
            degenerated += / Pause Degenerated GC /
        }
        function check(name, mine, value,    ok, diff) {
            diff = mine - value
            ok = (diff < 0 ? -diff : diff) < 0.0005
            if (!ok) failed = 1
            printf "  %-8s %-22s gcsift=%s raw=%s\n", ok ? "ok" : "MISMATCH", name, mine, value
        }
        END {
            check("pauseCount", o[1], count + 0)
            check("total ms", o[2], total + 0)
            check("max ms", o[4] + 0, max + 0)
            if (o[7] != "-") {
                check("full GCs", o[6], full + upgraded)
                check("degenerated GCs", o[7], degenerated - upgraded)
            }
            exit failed
        }' "$2"
}

status=0
for log in "$@"; do
    echo "$log"
    if ! ours=$(PATH="$PATH:$HOME/.cargo/bin" cargo run --quiet --release \
        --manifest-path "$root/Cargo.toml" -- report --format json "$log" |
        jq -r '.summary | (.pauses | if . then "\(.count) \(.total_ms) \(.min_ms) \(.max_ms) \(.avg_ms)"
            else "0 0 - - -" end) + " \(.full_gcs) \(.degenerated_gcs // "-")"'); then
        echo "  FAILED: gcsift could not read it"
        status=1
        continue
    fi
    if grep -qE 'Using The Z Garbage Collector|(Garbage|Minor|Major) Collection \(' "$log"; then
        echo "  ZGC: not compared with GCViewer, which misreads ZGC pauses, but with the raw lines"
        compare_raw "$ours" "$log" '(Mark Start|Mark End|Relocate Start)( [(]Major[)])?' || status=1
        continue
    fi
    if [ "${ours##* }" != - ]; then
        compare_raw "$ours" "$log" '.*' || status=1
    fi
    rm -f "$tmp/out.csv"
    if ! java -Djava.awt.headless=true -Duser.language=en -Duser.country=US \
        -cp "$GCVIEWER_CLASSES" com.tagtraum.perf.gcviewer.GCViewer \
        "$log" "$tmp/out.csv" -t SUMMARY >"$tmp/gcviewer.out" 2>&1 || [ ! -s "$tmp/out.csv" ]; then
        echo "  FAILED: GCViewer could not read it"
        gcviewer_messages "$tmp/gcviewer.out"
        status=1
        continue
    fi
    if ! compare "$ours" "$tmp/out.csv"; then
        known_errors "$log"
        gcviewer_messages "$tmp/gcviewer.out"
        status=1
    fi
done
exit $status
