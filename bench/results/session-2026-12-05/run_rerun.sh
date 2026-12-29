#!/bin/bash
cd /home/user/Projects/rustynail
J=bench/results/session-2026-12-05
V=$HOME/.cache/rnnb
export BASE="lj:lj23=/usr/bin/luajit;ljoff:ljoff23=/usr/bin/luajit -joff;prev_plain:p55-5a064d7;prev_pgo:g55-5a064d7;prev_p54:p54-5a064d7;prev_g54:g54-5a064d7;puc:puc55=/home/user/Projects/rustynail/ref/55/build-seed0/lua;b1p:b1p-108b935;b1g:b1g-108b935;puc54:puc54=/home/user/Projects/rustynail/ref/54/build-seed0/lua;"
for t in $(seq 60); do
  FORCE_STALE=1 PREV_COMMIT=5a064d7 scripts/bench-fast.sh --matrix 55plain,55pgo,54plain,54pgo --bindir $V/bin-q --only awfy/havlak,programs/binary_trees,programs/gc_churn,programs/heapsort,lib/co_yield,lib/concat_op,lib/concat_op_str,lib/error_tbl,lib/gsub_str,lib/gsub_tbl,lib/it_ipairs,lib/it_next,lib/load_small,lib/sel_loop,apps/lru_cache,lib/m_abs,awfy/richards,lib/fmt_s,real/game_loop,corpus2/dev/iter_pipeline,awfy/cd,apps/raytrace,awfy/towers,jit-trace/type_entry --runs 7 --all-full --out $PWD/$J/fast_rerun.json > $J/rerun.log 2>&1 </dev/null
  grep -q "busy CPUs" $J/rerun.log || break
  sleep 30
done
echo rerun-done >> $J/status.txt
