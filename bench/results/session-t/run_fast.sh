#!/bin/bash
cd /home/user/Projects/rustynail
J=bench/results/session-t; V=$HOME/.cache/rnnb
export PATH="$HOME/.cargo/bin:$PATH"; export CARGO_BUILD_JOBS=8
for t in $(seq 40); do
  FORCE_STALE=1 PREV_COMMIT=5a064d7 scripts/bench-fast.sh --matrix 55plain,55pgo,54plain,54pgo --bindir $V/bin-t --out $PWD/$J/fast_all.json > $J/fast.log 2>&1 </dev/null
  grep -q "busy CPUs" $J/fast.log || break
  sleep 20
done
echo fast-done2 >> $J/status.txt
