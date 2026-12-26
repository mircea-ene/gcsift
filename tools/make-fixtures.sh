#!/usr/bin/env bash
# Regenerates tests/fixtures from real JVM runs: all of them, or those named as arguments.
# Needs JDK 17 as `java` and JDK 25 at $JAVA25.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
out="$root/tests/fixtures"
java25=${JAVA25:-$HOME/.sdkman/candidates/java/25.0.5.1+2-tem/bin/java}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

mkdir -p "$out"
javac --release 17 -d "$tmp" "$root/tools/Churn.java"

# Keeps about the first and last 60 KB, cut only between collections: where no pause is open and,
# if the log has safepoint lines, right after the one that ends a stop. Cycles of ZGC overlap and
# log their tables at the end, so its logs are cut only where one starts while none is running.
# Shenandoah logs why it starts a collection, after the tables of the one before. Its tables are so
# long that few collections fit, so the start is shorter, and the first degenerated GC after it and
# what follows are kept too.
trim() {
    awk -v max=60000 '
        { line[NR] = $0; size[NR] = length($0) + 1; between[NR] = !is_open }
        /\[gc,start *\] GC\([0-9]+\) Pause / { is_open = 1; next }
        /\] GC\([0-9]+\) Pause .*ms$/ { is_open = 0 }
        / Safepoint "/ { has_safepoints = 1; after_stop[NR + 1] = 1 }
        /\] GC\([0-9]+\) (Garbage|Minor|Major) Collection \(/ {
            is_zgc = 1
            if (/M\([0-9]+%\)->/) running--
            else if (running++ == 0) starts_alone[NR] = 1
        }
        /\] GC\([0-9]+\) Pause Degenerated GC .*ms$/ { degenerated[NR] = 1 }
        !is_open && /\] Trigger( \([A-Za-z]+\))?: / { is_shenandoah = 1; at_trigger[NR] = 1 }
        function can_cut(i) {
            if (is_shenandoah) return at_trigger[i]
            if (is_zgc) return starts_alone[i]
            return between[i] && (!has_safepoints || after_stop[i])
        }
        END {
            if (is_shenandoah) max = 33000
            for (i = 1; i <= NR && used + size[i] <= max; i++) {
                used += size[i]
                if (can_cut(i + 1)) head = i
            }
            used = 0
            if (is_shenandoah) {
                for (i = head + 1; i <= NR && !degenerated[i]; i++) if (can_cut(i)) from = i
                for (i = from; i <= NR && used + size[i] <= max; i++) {
                    used += size[i]
                    if (can_cut(i + 1)) to = i
                }
                used = 0
                max = 54000
            }
            tail = NR + 1
            for (i = NR; i > head && i > to && used + size[i] <= max; i--) {
                used += size[i]
                if (can_cut(i)) tail = i
            }
            for (i = 1; i <= head; i++) print line[i]
            for (i = from; to > 0 && i <= to; i++) print line[i]
            for (i = tail; i <= NR; i++) print line[i]
        }' "$1"
}

wanted=("$@")

# fixture NAME JAVA COLLECTOR XLOG LIVE HUMONGOUS_EVERY REQUIRED_TEXT
# The variables `decorators` and `options` have its decorators and more JVM options.
# Where a rare event lands varies between runs, so retry until the trimmed log has it.
fixture() {
    local name=$1 java=$2 collector=$3 xlog=$4 live=$5 humongous=$6 required=$7 attempt
    if [ ${#wanted[@]} -gt 0 ] && [[ " ${wanted[*]} " != *" $name "* ]]; then
        return
    fi
    for attempt in {1..20}; do
        rm -f "$tmp/$name"
        "$java" -Xmx128m "-XX:+Use${collector}GC" ${options:-} \
            "-Xlog:$xlog:file=$tmp/$name:${decorators:-}:filecount=0" \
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
decorators=$all fixture g1.log java G1 'gc*,safepoint' 12000 0 'Pause Full (System.gc())'
fixture g1_basic.log java G1 gc 12000 0 'Pause Full (System.gc())'
decorators=$all fixture g1_stress.log java G1 'gc*,safepoint' 21000 3000 'To-space exhausted'
decorators=$all fixture g1_jdk25.log "$java25" G1 'gc*,safepoint' 12000 0 'Pause Full (System.gc())'
decorators=$all fixture g1_stress_jdk25.log "$java25" G1 'gc*,safepoint' 21000 3000 '(Evacuation Failure: '
system='Pause Full (System.gc())'
decorators=$all fixture parallel.log java Parallel 'gc*,safepoint' 12000 0 "$system"
decorators=$all fixture serial.log java Serial 'gc*,safepoint' 12000 0 "$system"
decorators=$all fixture parallel_jdk25.log "$java25" Parallel 'gc*,safepoint' 12000 0 "$system"
decorators=$all fixture serial_jdk25.log "$java25" Serial 'gc*,safepoint' 12000 0 "$system"
# JDK 25 has only the generational ZGC, and JDK 17 only the other one.
stall='Allocation Stall (main)'
decorators=$all fixture zgc.log java Z 'gc*,safepoint' 9000 0 "$stall"
decorators=$all fixture zgc_generational.log "$java25" Z 'gc*,safepoint' 13000 0 "$stall"
# The tables name degenerated GCs too, so look for a line of one that ran.
degenerated='workers for stw degenerated gc'
decorators=$all fixture shenandoah.log java Shenandoah 'gc*,safepoint' 17000 300 "$degenerated"
decorators=$all options=-XX:ShenandoahGCMode=generational \
    fixture shenandoah_generational.log "$java25" Shenandoah 'gc*,safepoint' 17000 0 "$degenerated"
