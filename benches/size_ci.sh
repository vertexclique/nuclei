#!/usr/bin/env bash
# The code a nuclei tree adds to an application of four crates: three libraries that each run
# every row of the tree's ci/op_count/rows.rs with future types of their own, and a program over
# them, built in the release profile with lto off and 16 codegen units. Prints the program's
# size, its text, the text and count of the symbols that name nuclei, the time of the first
# build, and the median time to build the four crates again with nuclei built.
# Usage: benches/size_ci.sh <name> <tree>
# Knobs: REBUILDS OUT
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
name=$1
tree=$(cd "$2" && pwd)
rebuilds=${REBUILDS:-3}
out=${OUT:-$root/size_ci.tsv}
work=$root/work/size_$name
export CARGO_TARGET_DIR=$work/target

mkdir -p "$work/app/src"
cat >"$work/Cargo.toml" <<EOF
[workspace]
resolver = "3"
members = ["a", "b", "c", "app"]

[workspace.dependencies]
nuclei = { path = "$tree" }
libc = "0.2"

[profile.release]
lto = "off"
codegen-units = 16
EOF
for lib in a b c; do
    mkdir -p "$work/$lib/src"
    cat >"$work/$lib/Cargo.toml" <<EOF
[package]
name = "$lib"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
nuclei.workspace = true
libc.workspace = true
EOF
    cat >"$work/$lib/src/lib.rs" <<EOF
//! One of three libraries that each use the same nuclei API with future types of their own.
#[path = "$tree/ci/op_count/rows.rs"]
mod rows;

pub use rows::{ROWS, backend, run, runtime};
EOF
done
cat >"$work/app/Cargo.toml" <<EOF
[package]
name = "app"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
a = { path = "../a" }
b = { path = "../b" }
c = { path = "../c" }
EOF
cat >"$work/app/src/main.rs" <<'EOF'
//! Runs a few iterations of every row through each of the three libraries.
fn main() {
    let n: u64 = std::env::args().nth(1).and_then(|n| n.parse().ok()).unwrap_or(2);
    let mut ops = 0;
    for row in a::ROWS {
        ops += a::run(&a::runtime(row), row, n).unwrap_or(0);
        ops += b::run(&b::runtime(row), row, n).unwrap_or(0);
        ops += c::run(&c::runtime(row), row, n).unwrap_or(0);
    }
    println!("{:?} ops={ops}", a::backend(&a::runtime("block_on")));
}
EOF

cd "$work"
cargo fetch
seconds() { awk -v a="$1" -v b="$(date +%s%N)" 'BEGIN { printf "%.2f", (b - a) / 1e9 }'; }
start=$(date +%s%N)
cargo build --release
first=$(seconds "$start")
again=()
for ((i = 0; i < rebuilds; i++)); do
    touch a/src/lib.rs b/src/lib.rs c/src/lib.rs app/src/main.rs
    start=$(date +%s%N)
    cargo build --release
    again+=("$(seconds "$start")")
done
rebuilt=$(printf '%s\n' "${again[@]}" | sort -n | awk '{ v[NR] = $1 } END { print v[int((NR + 1) / 2)] }')

app=$CARGO_TARGET_DIR/release/app
"$app" 2
text=$(size -A "$app" | awk '$1 == ".text" { print $2 }')
# Sized text symbols, sizes in decimal: all of them, then those whose name mentions nuclei.
read -r symbols nuclei_text nuclei_symbols < <(nm -S -C -t d --defined-only "$app" |
    awk '$3 ~ /^[tT]$/ { n++; if ($0 ~ /nuclei/) { bytes += $2; m++ } } END { print n, bytes, m }')
[ -s "$out" ] || printf 'tree\tfile-bytes\ttext-bytes\tnuclei-text-bytes\ttext-symbols\tnuclei-symbols\tfirst-build-s\trebuild-s\n' >"$out"
printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$name" "$(stat -c %s "$app")" "$text" "$nuclei_text" \
    "$symbols" "$nuclei_symbols" "$first" "$rebuilt" | tee -a "$out"
