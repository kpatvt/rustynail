#!/usr/bin/env bash
# Section 137K: whole-program compile phases (RUSTYNAIL_JIT_PHASECTR=1, exact user instructions) of one or more binaries, one line per program
# and binary: recorder (rec_step M / steps, per step), rec_start, pipeline (M, per IR instruction), front, ra, exits, asm, x86, tier 1, lazy
# stubs, the IR size and the whole run's instructions (perf stat). Give binaries under paths of equal length (trace formation depends on it).
#   scripts/cmicro/phases.sh BIN [BIN...]       programs: PROGS (default the seven of 137K: raytrace cd towers deltablue json richards havlak)
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
progs=${PROGS:-"bench/apps/raytrace.lua bench/awfy/cd.lua bench/awfy/towers.lua bench/awfy/deltablue.lua bench/awfy/json.lua bench/awfy/richards.lua bench/awfy/havlak.lua"}
tmp=$(mktemp -d)
printf '%-10s %-4s %8s %6s %6s %6s %8s %6s %6s %6s %6s %6s %6s %6s %6s %6s %9s\n' prog bin rec_M steps /step start pipe_M IR /IR front ra exits asm x86 tier1 stubs run_M
for p in $progs; do
    n=0
    for b in "$@"; do
        n=$((n + 1))
        (cd "$root/$(dirname "$p")" && RUSTYNAIL_SEED=0 RUSTYNAIL_JIT_PHASECTR=1 systemd-run --user --scope -q -p MemoryMax=4G -p MemorySwapMax=0 \
            timeout 300 perf stat -x, -e instructions:u -o "$tmp/stat" setarch -R "$(realpath "$b")" "$(basename "$p")" </dev/null >/dev/null 2>"$tmp/err")
        run=$(grep -v '^#' "$tmp/stat" | grep -m1 instructions | cut -d, -f1)
        line=$(grep -m1 '^\[trace\] phases' "$tmp/err")
        python3 - "$p" "$n" "${run:-0}" "$line" <<'EOF'
import re, sys
p, n, run, line = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4]
ph = {k: (float(a), int(c)) for k, a, c in re.findall(r'(\w+) ([0-9.]+)/([0-9]+)', line)}
ins = int((re.search(r'sizes ins (\d+)', line) or [0, 0])[1])
g = lambda k: ph.get(k, (0.0, 0))[0]
rec, steps = ph.get('rec_step', (0.0, 0))
name = p.split('/')[-1][:-4]
print('%-10s b%-3s %8.2f %6d %6.0f %6.2f %8.2f %6d %6.0f %6.2f %6.2f %6.2f %6.2f %6.2f %6.2f %6.2f %9.2f' % (
    name, n, rec, steps, rec * 1e6 / max(steps, 1), g('rec_start'), g('pipeline'), ins, g('pipeline') * 1e6 / max(ins, 1), g('front'), g('ra'),
    g('exits'), g('asm'), g('x86'), g('tier1'), g('lazystub'), run / 1e6))
EOF
    done
done
rm -rf "$tmp"
