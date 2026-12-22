#!/usr/bin/env bash
# User instructions per operation of the vs_tokio_count modes for two nuclei trees and their
# rivals, counted under cachegrind (a hosted runner exposes no hardware counters), all in one
# job so every side runs on one machine. Each tree is built into the program as a dependency of
# a crate of its own, as an application gets it. Then the wall time of each, native, as the
# least of a few runs: a shared runner's clock, so indicative only.
# Usage: benches/vs_tokio_ci.sh <default|fat> <mode ...>
# Knobs: BASE HEAD (the trees' directories) RUNS RIVAL_RUNS WALL_RUNS OUT
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
profile=$1
shift
modes=("$@")
base=$(cd "${BASE:-$root/trees/base}" && pwd)
head=$(cd "${HEAD:-$root/trees/head}" && pwd)
runs=${RUNS:-3}
rival_runs=${RIVAL_RUNS:-1}
wall_runs=${WALL_RUNS:-5}
out=${OUT:-$root/vs_tokio_ci.tsv}
work=$root/work
export CARGO_TARGET_DIR=$work/target
case $profile in
    default) ;;
    fat) export CARGO_PROFILE_RELEASE_LTO=fat CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 ;;
    *) echo "no profile $profile: default or fat" >&2; exit 2 ;;
esac

# crate <name> <tree>: a crate depending on the nuclei of <tree>, with the counting program and
# a program that prints the backend its runtime runs on.
crate() {
    mkdir -p "$work/$1"
    cat >"$work/$1/Cargo.toml" <<EOF
[package]
name = "vs"
version = "0.0.0"
edition = "2024"
publish = false

[[bin]]
name = "count_$1"
path = "$root/benches/vs_tokio_count.rs"

[[bin]]
name = "backend_$1"
path = "$root/benches/backend.rs"

[dependencies]
nuclei = { path = "$2" }
tokio = { version = "1", features = ["rt", "rt-multi-thread", "net", "time", "sync", "fs", "io-util", "macros"] }
libc = "0.2"
monoio = { version = "0.2", features = ["sync", "poll-io"] }
local-sync = "0.1"

[workspace]
EOF
}
crate base "$base"
crate head "$head"
# One resolution for both: every crate but nuclei is the same version in the two programs.
(cd "$work/base" && cargo generate-lockfile)
cp "$work/base/Cargo.lock" "$work/head/Cargo.lock"
(cd "$work/base" && cargo build --release)
(cd "$work/head" && cargo build --release)
cmp "$work/base/Cargo.lock" "$work/head/Cargo.lock" || {
    echo "the two trees resolved to different dependencies" >&2
    exit 1
}
bin=$CARGO_TARGET_DIR/release
counted=(timeout 300 valgrind --tool=cachegrind --cache-sim=no --cachegrind-out-file=/dev/null)

# The backend each nuclei side runs on under cachegrind is the one asked for, or the counts
# would be of another.
for tree in base head; do
    for backend in io_uring epoll; do
        want=$(sed 's/io_uring/IoUring/;s/epoll/Epoll/' <<<"$backend")
        got=$(NUCLEI_BACKEND=$backend "${counted[@]}" "$bin/backend_$tree" 2>/dev/null)
        [ "$got" = "$want" ] || { echo "$tree asked for $backend and runs on '$got'" >&2; exit 1; }
    done
done

median() { sort -n | awk '{ v[NR] = $1 } END { print v[int((NR + 1) / 2)] }'; }

# measure <program> <side> <mode> <runs>: prints "instructions/op wall-ns/op", the median of the
# counted runs and the least of the timed ones; "failed failed" when a counted run fails.
measure() {
    local program=$1 name=$2 mode=$3 n=$4 i text iters refs start
    local -a env=() counts=() walls=()
    case $2 in
        nuclei) env=(NUCLEI_BACKEND=io_uring) ;;
        nuclei-epoll) name=nuclei env=(NUCLEI_BACKEND=epoll) ;;
    esac
    for ((i = 0; i < n; i++)); do
        text=$(env "${env[@]}" "${counted[@]}" "$program" "$name" "$mode" 2>&1) || {
            echo "$2 $mode failed under cachegrind:" >&2
            tail -n 8 <<<"$text" >&2
            echo "failed failed"
            return
        }
        iters=$(sed -n 's/.*iterations=\([0-9]*\).*/\1/p' <<<"$text")
        refs=$(sed -n 's/^==[0-9]*== I *refs: *//p' <<<"$text" | tr -d ',')
        case "$iters:$refs" in
            *[!0-9:]* | :* | *:)
                echo "$2 $mode: no count in the output" >&2
                echo "failed failed"
                return
                ;;
        esac
        counts+=("$(awk -v r="$refs" -v it="$iters" 'BEGIN { printf "%.1f", r / it }')")
    done
    for ((i = 0; i < wall_runs; i++)); do
        start=$(date +%s%N)
        env "${env[@]}" timeout 300 "$program" "$name" "$mode" >/dev/null 2>&1 || { walls=(failed); break; }
        walls+=("$(awk -v a="$start" -v b="$(date +%s%N)" -v it="$iters" 'BEGIN { printf "%.1f", (b - a) / it }')")
    done
    echo "$(printf '%s\n' "${counts[@]}" | median) $(printf '%s\n' "${walls[@]}" | sort -n | head -n 1)"
}

printf 'profile\tmode\tside\tinstructions/op\twall-ns/op\n' >"$out"
declare -A gone=()
# row <label> <program> <side> <mode> <runs>: one line of the results. A monoio side that failed
# once is not run again: each failure may cost its whole time limit.
row() {
    local -a m=(skipped skipped)
    [ -n "${gone[$1]:-}" ] || read -r -a m <<<"$(measure "$2" "$3" "$4" "$5")"
    [ "${m[0]}" != failed ] || gone[$1]=1
    printf '%s\t%s\t%s\t%s\t%s\n' "$profile" "$4" "$1" "${m[0]}" "${m[1]}" | tee -a "$out"
}
for mode in "${modes[@]}"; do
    # Once natively first, so what a mode makes before it runs (the file row's file) is there.
    "$bin/count_base" nuclei "$mode" >/dev/null
    "$bin/count_head" nuclei "$mode" >/dev/null
    row tokio "$bin/count_base" tokio "$mode" "$runs"
    for tree in base head; do
        row "$tree" "$bin/count_$tree" nuclei "$mode" "$runs"
        row "$tree-epoll" "$bin/count_$tree" nuclei-epoll "$mode" "$runs"
    done
    row monoio "$bin/count_base" monoio "$mode" "$rival_runs"
    row monoio-legacy "$bin/count_base" monoio-legacy "$mode" "$rival_runs"
done

# table <column>: head over base (above 1.000 the change costs more), and each over tokio (below
# 1.000 nuclei is ahead).
table() {
    awk -F'\t' -v col="$1" '
        NR == 1 { next }
        { x[$2, $3] = $col; if (!($2 in seen)) { seen[$2] = 1; order[++n] = $2 } }
        function ratio(a, b) { return (a + 0 > 0 && b + 0 > 0) ? sprintf("%.3f", a / b) : "-" }
        END {
            print "| mode | tokio | base | head | head/base | base/tokio | head/tokio | base epoll | head epoll | head/base | head/tokio | monoio | monoio-legacy |"
            print "|---|---|---|---|---|---|---|---|---|---|---|---|---|"
            for (k = 1; k <= n; k++) {
                m = order[k]
                printf "| %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |\n", m,
                    x[m, "tokio"], x[m, "base"], x[m, "head"], ratio(x[m, "head"], x[m, "base"]),
                    ratio(x[m, "base"], x[m, "tokio"]), ratio(x[m, "head"], x[m, "tokio"]),
                    x[m, "base-epoll"], x[m, "head-epoll"], ratio(x[m, "head-epoll"], x[m, "base-epoll"]),
                    ratio(x[m, "head-epoll"], x[m, "tokio"]), x[m, "monoio"], x[m, "monoio-legacy"]
            }
        }' "$out"
}
{
    echo "### $profile profile: user instructions per operation (cachegrind, median of $runs)"
    echo
    table 4
    echo
    echo "### $profile profile: wall nanoseconds per operation (shared runner, least of $wall_runs: indicative only)"
    echo
    table 5
    echo
    echo "$(lscpu | sed -n 's/^Model name: *//p'), $(rustc -V), $(valgrind --version)"
} | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"

# A nuclei or tokio side that could not be measured fails the job; a monoio one is reported.
if awk -F'\t' 'NR > 1 && $3 !~ /^monoio/ && ($4 == "failed" || $5 == "failed") { bad = 1 } END { exit !bad }' "$out"; then
    echo "a nuclei or tokio side could not be measured" >&2
    exit 1
fi
