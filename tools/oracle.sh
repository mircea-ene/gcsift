#!/usr/bin/env bash
# Checks gcsift's pause statistics against GCViewer, run as a black box.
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
root=$(cd "$(dirname "$0")/.." && pwd) || exit 2
tmp=$(mktemp -d) || exit 2
trap 'rm -rf "$tmp"' EXIT

# Why GCViewer is known to be wrong about this log, if it is.
known_errors() {
    if grep -qF 'To-space exhausted' "$1" && ! grep -qF '[gc,' "$1"; then
        echo "  known GCViewer error: in a -Xlog:gc G1 log it adds a pause of 0 ms for" \
            "'To-space exhausted', so pauseCount is too high and minPause is 0"
    fi
    if grep -qE 'Pause Young .*\(Evacuation Failure: ' "$1"; then
        echo "  known GCViewer error: it drops young pauses that JDK 25 marks" \
            "'(Evacuation Failure: ...)', so pauseCount and the total are too low"
    fi
    if grep -qF 'Total time for which application threads were stopped' "$1"; then
        echo "  known GCViewer error: before JDK 13 it adds every safepoint stop to the pauses"
    fi
    if grep -qF 'Using The Z Garbage Collector' "$1"; then
        echo "  known GCViewer error: it misreads ZGC pauses"
    fi
    if grep -qF 'Using Serial' "$1"; then
        echo "  known GCViewer error: on older JDKs it counts a full GC nested in a young GC twice"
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

status=0
for log in "$@"; do
    echo "$log"
    if ! ours=$(PATH="$PATH:$HOME/.cargo/bin" cargo run --quiet --release \
        --manifest-path "$root/Cargo.toml" --example summary -- "$log"); then
        echo "  FAILED: gcsift could not read it"
        status=1
        continue
    fi
    rm -f "$tmp/out.csv"
    if ! java -Djava.awt.headless=true -Duser.language=en -Duser.country=US \
        -cp "$GCVIEWER_CLASSES" com.tagtraum.perf.gcviewer.GCViewer \
        "$log" "$tmp/out.csv" -t SUMMARY >"$tmp/gcviewer.out" 2>&1 || [ ! -s "$tmp/out.csv" ]; then
        echo "  FAILED: GCViewer could not read it"
        grep -E 'SEVERE|Exception' "$tmp/gcviewer.out" | head -5
        status=1
        continue
    fi
    if ! compare "$ours" "$tmp/out.csv"; then
        known_errors "$log"
        status=1
    fi
done
exit $status
