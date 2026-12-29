#!/usr/bin/env bash
# Section 134C.0: the compile microbenchmark (scripts/cmicro/cmicro.lua), ours against LuaJIT. One line per side and kernel:
# traces, IR, compile instructions, compile instructions per IR instruction / per trace.
#   scripts/cmicro.sh BIN [KERNEL...]        kernels: dot hit voxel arith (default all)
# Env: REPS (default 2000), LJ (a LuaJIT `src` directory with the static `luajit` built with symbols; empty = ours only),
#      NR (perf record runs of LuaJIT, default 4), OUT (keep logs here; default a temp dir), HOT (our RUSTYNAIL_JIT_TRACE_HOT, 8),
#      LIMITS (RUSTYNAIL_JIT_TRACE_LIMITS for ours), PERF_OURS=1 (also perf record ours: OUT/ours_KERNEL.data).
set -uo pipefail
bin=$(realpath "$1")
shift
ks=("$@")
[ ${#ks[@]} -eq 0 ] && ks=(dot hit voxel arith)
here=$(cd "$(dirname "$0")" && pwd)
reps=${REPS:-2000}
out=${OUT:-$(mktemp -d)}
mkdir -p "$out"
CAP="systemd-run --user --scope -q -p MemoryMax=4G -p MemorySwapMax=0"
cd "$here/cmicro"
for k in "${ks[@]}"; do
    RUSTYNAIL_SEED=0 RUSTYNAIL_JIT_TRACE_HOT=${HOT:-8} RUSTYNAIL_JIT_PHASECTR=1 RUSTYNAIL_JIT_VERBOSE=1 \
        RUSTYNAIL_JIT_TRACE_LIMITS="${LIMITS:-}" $CAP timeout 300 setarch -R "$bin" cmicro.lua "$k" "$reps" </dev/null >"$out/ours_$k.log" 2>&1
    printf '%-6s ' "$k"
    python3 cmicro.py ours "$out/ours_$k.log"
    if [ -n "${PERF_OURS:-}" ]; then
        RUSTYNAIL_SEED=0 RUSTYNAIL_JIT_TRACE_HOT=${HOT:-8} RUSTYNAIL_JIT_TRACE_LIMITS="${LIMITS:-}" $CAP timeout 300 \
            perf record -q -e instructions:u -c 20011 -o "$out/ours_$k.data" setarch -R "$bin" cmicro.lua "$k" "$reps" </dev/null >/dev/null 2>&1
    fi
    if [ -n "${LJ:-}" ]; then
        ljb=$LJ/luajit
        sf=$out/ljsym.txt
        [ -s "$sf" ] || nm -l --defined-only "$ljb" | awk '{n=split($NF,a,"/"); f=a[n]; sub(/:.*/,"",f); print $3, f}' >"$sf"
        LUA_PATH="$LJ/?.lua;;" $CAP timeout 300 "$ljb" -O3 -e 'jit.opt.start("hotloop=8")' -jdump=bi,"$out/lj_$k.dump" cmicro.lua "$k" "$reps" </dev/null >/dev/null
        $CAP timeout 300 perf stat -x, -e instructions:u -o "$out/lj_$k.stat" "$ljb" -O3 -e 'jit.opt.start("hotloop=8")' cmicro.lua "$k" "$reps" </dev/null >/dev/null
        rm -f "$out/lj_$k.grp"
        for i in $(seq "${NR:-4}"); do
            $CAP timeout 300 perf record -q -e instructions:u -c 20011 -o "$out/lj_$k.$i.data" "$ljb" -O3 -e 'jit.opt.start("hotloop=8")' \
                cmicro.lua "$k" "$reps" </dev/null >/dev/null 2>&1
            python3 cmicro.py ljgrp "$out/lj_$k.$i.data" "$sf" >>"$out/lj_$k.grp"
            [ "$i" -gt 1 ] && rm -f "$out/lj_$k.$i.data"
        done
        printf '%-6s ' "$k"
        python3 cmicro.py lj "$out/lj_$k.dump" "$out/lj_$k.stat" "$out/lj_$k.grp" "$sf"
    fi
done
[ -z "${OUT:-}" ] && rm -rf "$out"
exit 0
