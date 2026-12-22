#!/usr/bin/env bash
# Where each of two nuclei trees spends its instructions on one row of its ci/op_count: the
# row's cost per operation at two iteration counts, then cachegrind's count per function at the
# larger. The gate profile is ci/op_counts.sh's (one codegen unit); default is the plain
# release profile.
# Usage: benches/attribute_ci.sh <gate|default> <backend> <row> <n1> <n2> [lines]
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
profile=$1 backend=$2 row=$3 n1=$4 n2=$5 lines=${6:-90}
case $profile in
    gate) export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1 ;;
    default) ;;
    *) echo "no profile $profile: gate or default" >&2; exit 2 ;;
esac
mkdir -p "$root/work"
for tree in base head; do
    target=$root/work/attr-$tree
    (cd "$root/trees/$tree" && CARGO_TARGET_DIR=$target cargo build --release -p nuclei --example op_count)
    bin=$target/release/examples/op_count
    "$bin" "$row" "$n2" >/dev/null
    refs=()
    for n in "$n1" "$n2"; do
        file=$root/work/cg.$tree.$n
        text=$(NUCLEI_BACKEND=$backend valgrind --tool=cachegrind --cache-sim=no \
            --cachegrind-out-file="$file" "$bin" "$row" "$n" 2>&1)
        refs+=("$(sed -n 's/^==[0-9]*== I *refs: *//p' <<<"$text" | tr -d ',') $(sed -n 's/.*ops=//p' <<<"$text")")
    done
    read -r i1 o1 <<<"${refs[0]}"
    read -r i2 o2 <<<"${refs[1]}"
    echo "== $profile $tree $row $backend: $(awk -v a="$i1" -v b="$i2" -v c="$o1" -v d="$o2" 'BEGIN { printf "%.1f", (b - a) / (d - c) }') instructions per operation ($i2 at $o2 operations)"
    # The per-function list of the program's own object, without a reader that leaves early.
    cg_annotate --threshold=0.02 "$root/work/cg.$tree.$n2" >"$root/work/annotated.$tree"
    awk -v lines="$lines" '/^-- Function:file summary/ { exit } /^-- File:function summary/ { on = 1 }
        on && shown < lines { print substr($0, 1, 230); shown++ }' "$root/work/annotated.$tree"
done
