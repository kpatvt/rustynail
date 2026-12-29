#!/usr/bin/env bash
# Section 138P S1 / S2: the v3 emitter and snapshot builder in isolation against LuaJIT's own (`lj_opt_fold`, `lj_snap_add`) on
# the `dot` kernel's IR sequence. Exact user-mode instruction counts; each figure = (run with N - run with N = 0) / units.
#   scripts/cmicro/tr3iso.sh            env LJ = LuaJIT `src` dir built with symbols (libluajit.a); empty = ours only
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
CAP="systemd-run --user --scope -q -p MemoryMax=2G -p MemorySwapMax=0"
N=100000
cnt() { $CAP timeout 120 perf stat -x, -e instructions:u "$@" </dev/null 2>&1 >/dev/null | awk -F, '/instructions/{print $1}'; }
(cd "$root" && systemd-run --user --scope -q -p MemoryMax=12G -p MemorySwapMax=0 timeout 900 \
    cargo build --release -q -p rn-jit --features trace --example tr3_bench) || exit 1
b=$root/target/release/examples/tr3_bench
report() {  # name, binary
    local z0 r e f s0 s
    z0=$(cnt "$2" 0 2); r=$(cnt "$2" $N 2); e=$(cnt "$2" $N 0); f=$(cnt "$2" $N 3)
    s0=$(cnt "$2" 1 1); s=$(cnt "$2" $((N + 1)) 1)
    python3 - "$1" "$z0" "$r" "$e" "$f" "$s0" "$s" "$N" <<'EOF'
import sys
name, z0, r, e, f, s0, s, n = sys.argv[1], *map(int, sys.argv[2:])
print(f"{name:8} reset {(r - z0) / n:7.1f}  per emission {(e - r) / n / 57:6.1f}  per forwarded load {(f - e) / n / 11:6.1f}"
      f"  per snapshot {(s - s0) / (n * 8):6.1f}")
EOF
}
report v3 "$b"
if [ -n "${LJ:-}" ]; then
    t=$(mktemp -d)
    gcc -O2 -fomit-frame-pointer -I"$LJ" "$here/ljemit.c" "$LJ/libluajit.a" -lm -ldl -o "$t/ljemit" || exit 1
    report luajit "$t/ljemit"
    rm -rf "$t"
fi
