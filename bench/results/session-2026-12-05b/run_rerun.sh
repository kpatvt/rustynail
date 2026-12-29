#!/bin/bash
cd /home/user/Projects/rustynail
J=bench/results/session-2026-12-05b
V=$HOME/.cache/rnnb
export BASE="lj:lj23=/usr/bin/luajit;ljoff:ljoff23=/usr/bin/luajit -joff;prev_plain:p55-5a064d7;prev_pgo:g55-5a064d7;prev_p54:p54-5a064d7;prev_g54:g54-5a064d7;puc:puc55=/home/user/Projects/rustynail/ref/55/build-seed0/lua;b1p:b1p-108b935;b1g:b1g-108b935;puc54:puc54=/home/user/Projects/rustynail/ref/54/build-seed0/lua;"
for t in $(seq 60); do
  FORCE_STALE=1 PREV_COMMIT=5a064d7 scripts/bench-fast.sh --matrix 55plain,55pgo --only corpus/json_rxi,corpus/lua_lexer,corpus/markdown_conv,corpus/msgpack_pure,corpus/parser_combinator,corpus/penlight_mix,corpus/serpent_ser,corpus/sha2_base64,corpus2/dev/coro_generators,corpus2/dev/csv_report,corpus2/dev/expr_compiler,corpus2/dev/iter_pipeline,corpus2/dev/memo_cache,corpus2/dev/oop_mixins,corpus2/dev/wordfreq_wrap,corpus2/heldout/dijkstra_routes,corpus2/heldout/log_analyzer,corpus2/heldout/markov_text,corpus2/heldout/prototype_objects,corpus2/heldout/real_dis_ppc,corpus2/heldout/roguelike_turns,corpus2/heldout/scheme_interp,awfy/cd,awfy/deltablue,awfy/havlak,programs/gc_churn,programs/heapsort,programs/matmul,programs/metamethods,programs/sieve,programs/spectral_norm,programs/string_ops,programs/table_hash,jit-trace/field_method,lib/lower,lib/str_eq_long,apps/raytrace,awfy/towers,jit-trace/type_entry,corpus/astar_jumper,lib/fmt_s,lib/find_plain,programs/binary_trees,lib/str_lt_short,lib/byte_multi,awfy/richards --runs 7 --all-full --bindir $V/bin-9 --out $PWD/$J/fast_rerun.json > $J/rerun.log 2>&1 </dev/null
  grep -q "busy CPUs" $J/rerun.log || break
  sleep 30
done
echo rerun-done >> $J/status.txt
