#!/usr/bin/env bash
# Regenerates tests/fixtures from real JVM runs. Needs JDK 17 as `java` and JDK 25 at $JAVA25.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
out="$root/tests/fixtures"
java25=${JAVA25:-$HOME/.sdkman/candidates/java/25.0.5.1+2-tem/bin/java}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

mkdir -p "$out"
javac --release 17 -d "$tmp" "$root/tools/Churn.java"

# Keeps the first and last 60 KB, cut at line boundaries.
trim() {
    awk -v max=60000 '
        { line[NR] = $0; size[NR] = length($0) + 1 }
        END {
            for (head = 1; head <= NR && used + size[head] <= max; head++) used += size[head]
            used = 0
            for (tail = NR; tail >= head && used + size[tail] <= max; tail--) used += size[tail]
            for (i = 1; i < head; i++) print line[i]
            for (i = tail + 1; i <= NR; i++) print line[i]
        }' "$1"
}

# fixture NAME JAVA XLOG LIVE HUMONGOUS_EVERY REQUIRED_TEXT
# Where a rare event lands varies between runs, so retry until the trimmed log has it.
fixture() {
    local name=$1 java=$2 xlog=$3 live=$4 humongous=$5 required=$6 attempt
    for attempt in {1..20}; do
        rm -f "$tmp/$name"
        "$java" -Xmx128m -XX:+UseG1GC "-Xlog:$xlog:file=$tmp/$name:${decorators:-}:filecount=0" \
            -cp "$tmp" Churn 5000 "$live" "$humongous"
        trim "$tmp/$name" >"$tmp/$name.trimmed"
        if grep -qF -- "$required" "$tmp/$name.trimmed"; then
            mv "$tmp/$name.trimmed" "$out/$name"
            echo "$name: attempt $attempt"
            return
        fi
    done
    echo "$name: no '$required' after $attempt attempts" >&2
    return 1
}

all=time,uptime,level,tags
decorators=$all fixture g1.log java 'gc*,safepoint' 12000 0 'Pause Full (System.gc())'
fixture g1_basic.log java gc 12000 0 'Pause Full (System.gc())'
decorators=$all fixture g1_stress.log java 'gc*,safepoint' 21000 3000 'To-space exhausted'
decorators=$all fixture g1_jdk25.log "$java25" 'gc*,safepoint' 12000 0 'Pause Full (System.gc())'
decorators=$all fixture g1_stress_jdk25.log "$java25" 'gc*,safepoint' 21000 3000 '(Evacuation Failure: '
