#!/usr/bin/env bash
# Section 137K: the external oracle of the trace compiler (it replaces the in-process `ccheck` and the `cspeed=0` old paths). Runs the previous
# binary (kept at target/oracle/prev/rnlua) and the new one (copied to target/oracle/next/rnlua: paths of equal length, trace formation depends on
# the path) on the 25-program sanity corpus and the four compile-microbenchmark kernels, and compares per program
#   - every recording (RUSTYNAIL_JIT_RECDUMP, addresses normalised), and the program's output;
#   - per compile the IR instructions, snapshots, snapshot entries, micro-ops and code bytes (RUSTYNAIL_JIT_PIPELOG, sizes only: the code contains
#     absolute helper addresses, which differ between two binaries).
# Any difference must be explained (an address-dependent formation: `astar_jumper`, 114C.2) or is a bug. One line per program; exit 1 on a difference.
#   scripts/ext-oracle.sh [NEW_BIN]          NEW_BIN: default target/release/rnlua
#   scripts/ext-oracle.sh --save [NEW_BIN]   make NEW_BIN the previous binary (after a clean comparison, or to start)
# Env: ORACLE_LIST (program list, default scripts/cmicro/sanity25.txt), ORACLE_SHOW (diff lines shown, default 6), ORACLE_TIMEOUT (300), REPS (kernels, 2000).
set -uo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
save=0
if [ "${1:-}" = "--save" ]; then save=1; shift; fi
new=$(realpath "${1:-$root/target/release/rnlua}")
prev=$root/target/oracle/prev/rnlua
next=$root/target/oracle/next/rnlua
mkdir -p "$(dirname "$prev")" "$(dirname "$next")"
if [ $save = 1 ]; then
    cp "$new" "$prev"
    echo "saved $new as $prev"
    exit 0
fi
[ -x "$prev" ] || { echo "no previous binary: run scripts/ext-oracle.sh --save <bin> first" >&2; exit 2; }
cp "$new" "$next"
list=${ORACLE_LIST:-$root/scripts/cmicro/sanity25.txt}
tmp=$(mktemp -d)
bad=0
CAP=(systemd-run --user --scope -q -p MemoryMax=8G -p MemorySwapMax=0 timeout "${ORACLE_TIMEOUT:-300}")
# run <bin> <tag> <dir> <hot> <args...>
run() {
    local b=$1 v=$2 d=$3 hot=$4
    shift 4
    rm -f "$tmp/$v.rec"
    (cd "$d" && RUSTYNAIL_SEED=0 RUSTYNAIL_JIT_RECDUMP="$tmp/$v.rec" RUSTYNAIL_JIT_PHASECTR=1 RUSTYNAIL_JIT_PIPELOG=1 RUSTYNAIL_JIT_TRACE_HOT=${hot:-${RUSTYNAIL_JIT_TRACE_HOT:-}} \
        "${CAP[@]}" setarch -R "$b" "$@" </dev/null >"$tmp/$v.out" 2>"$tmp/$v.err")
    echo "exit $?" >>"$tmp/$v.out"
    touch "$tmp/$v.rec"
    sed -E -i 's/0x[0-9a-f]+/0xA/g' "$tmp/$v.rec" "$tmp/$v.out"
    # side, then the five sizes (IR, snapshots, entries, micro-ops, bytes) of every compile
    grep '^\[pipelog\]' "$tmp/$v.err" | awk '{print $2, $11, $12, $13, $14, $15}' >"$tmp/$v.pipe"
}
compare() {
    local name=$1
    local n
    n=$(grep -c '^== ' "$tmp/0.rec")
    if cmp -s "$tmp/0.rec" "$tmp/1.rec" && cmp -s "$tmp/0.out" "$tmp/1.out" && cmp -s "$tmp/0.pipe" "$tmp/1.pipe"; then
        echo "SAME $name ($n recordings, $(wc -l <"$tmp/0.pipe") compiles)"
    else
        bad=1
        echo "DIFF $name ($n recordings): recordings $(diff "$tmp/0.rec" "$tmp/1.rec" | grep -c '^[<>]') lines, compiles $(diff "$tmp/0.pipe" "$tmp/1.pipe" | grep -c '^[<>]') lines, output $(cmp -s "$tmp/0.out" "$tmp/1.out" && echo same || echo differs)"
        { diff "$tmp/0.rec" "$tmp/1.rec"; diff "$tmp/0.pipe" "$tmp/1.pipe"; } | head -"${ORACLE_SHOW:-6}"
    fi
}
while read -r p; do
    [ -z "$p" ] && continue
    run "$prev" 0 "$root/$(dirname "$p")" "" "$(basename "$p")"
    run "$next" 1 "$root/$(dirname "$p")" "" "$(basename "$p")"
    compare "$p"
done <"$list"
for k in dot hit voxel arith; do
    run "$prev" 0 "$root/scripts/cmicro" 8 cmicro.lua "$k" "${REPS:-2000}"
    run "$next" 1 "$root/scripts/cmicro" 8 cmicro.lua "$k" "${REPS:-2000}"
    compare "cmicro:$k"
done
rm -rf "$tmp"
exit $bad
