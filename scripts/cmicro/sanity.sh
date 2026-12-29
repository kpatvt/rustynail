#!/usr/bin/env bash
# Section 134C: the 25-program sanity in user-mode instructions (exact), binary A against binary B (give paths of equal length).
#   scripts/cmicro/sanity.sh BIN_A BIN_B [LIST]     prints program, instructions A, B (M) and the change
#   CYC=1: cycles instead (quiet machine only; `N` runs each, interleaved, minimum; default 9)
set -uo pipefail
a=$(realpath "$1")
b=$(realpath "$2")
here=$(cd "$(dirname "$0")" && pwd)
list=${3:-$here/sanity25.txt}
root=$(cd "$here/../.." && pwd)
ev=instructions:u
n=1
if [ -n "${CYC:-}" ]; then ev=cycles:u; n=${N:-9}; fi
tmp=$(mktemp)
run() {
    (cd "$root/$(dirname "$2")" && RUSTYNAIL_SEED=0 systemd-run --user --scope -q -p MemoryMax=4G -p MemorySwapMax=0 timeout 300 \
        perf stat -x, -e "$ev" -o "$tmp" setarch -R "$1" "$(basename "$2")" </dev/null >/dev/null 2>&1)
    grep -v '^#' "$tmp" | grep -m1 "$ev" | cut -d, -f1
}
while read -r p; do
    [ -z "$p" ] && continue
    ma=0
    mb=0
    for _ in $(seq "$n"); do
        x=$(run "$a" "$p")
        y=$(run "$b" "$p")
        [ "$ma" = 0 ] || [ "${x:-0}" -lt "$ma" ] && ma=${x:-0}
        [ "$mb" = 0 ] || [ "${y:-0}" -lt "$mb" ] && mb=${y:-0}
    done
    awk -v p="$p" -v x="$ma" -v y="$mb" 'BEGIN { printf "%-44s %9.2f %9.2f %+6.2f%%\n", p, x/1e6, y/1e6, (x > 0 ? (y-x)*100/x : 0) }'
done <"$list"
rm -f "$tmp"
