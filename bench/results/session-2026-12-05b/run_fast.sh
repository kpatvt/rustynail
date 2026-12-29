#!/bin/bash
cd /home/user/Projects/rustynail
J=bench/results/session-2026-12-05b
V=$HOME/.cache/rnnb
export BASE="lj:lj23=/usr/bin/luajit;ljoff:ljoff23=/usr/bin/luajit -joff;prev_plain:p55-5a064d7;prev_pgo:g55-5a064d7;prev_p54:p54-5a064d7;prev_g54:g54-5a064d7;puc:puc55=/home/user/Projects/rustynail/ref/55/build-seed0/lua;b1p:b1p-108b935;b1g:b1g-108b935;puc54:puc54=/home/user/Projects/rustynail/ref/54/build-seed0/lua;"
for t in $(seq 60); do
  FORCE_STALE=1 PREV_COMMIT=5a064d7 scripts/bench-fast.sh --matrix 55plain,55pgo,54plain,54pgo --bindir $V/bin-9 --out $PWD/$J/fast_all.json > $J/fast.log 2>&1 </dev/null
  grep -q "busy CPUs" $J/fast.log || break
  sleep 30
done
echo fast-done >> $J/status.txt
