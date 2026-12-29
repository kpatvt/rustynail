# Formation-lottery census and replay prototype (docs/JIT_TRACE.md 218CA, docs/COMPILE_CORE.md section 11)

Binary: jit-knobs release build of main fb135b82 (+ the `formlog` hooks for the replay runs). 223 programs of the nine
`bench_session.py` sets, `RUSTYNAIL_SEED=0`, `setarch -R`, 2026-12-07.

- `census-perturbations.tsv`: `scripts/jit-formation-census.py` per program and perturbation against the base manifests (columns: dir,
  program, level = same set / same set* / set differs, base traces, added, removed, d_ir, d_exits). Perturbations: base2, pad3000,
  pad60000, longpath (script directory +119 characters), hog, compilerep1, gcinc (RUSTYNAIL_GC_MODE=inc), seed1, fastemit0,
  peelshare0, recfast0, snaplive0, sinkside1, peelabort0, sideins1000, aslr (no setarch), lazystub0.
- `census-pinned.tsv`: the unpinned perturbations next to the count-replay runs (`c2-*`, `rp-seed1`).
- `census-outcome-replay.tsv`: the outcome-forcing replay (`r2-*`), which fails base against base.
- `instr-perturbations.tsv`: instructions:u (dir, program, rep, count, rc), 2 reps, base / longpath / seed1 / sinkside1 / gcinc / snaplive0.
- `instr-replay.tsv`: instructions:u of 14 programs: base, the formlog binary, count replay, outcome replay, path change unpinned and
  pinned.

Cycles of the path change (cpu 4, cpu 12 idle, `setarch -R`, interleaved, min of 15, pads 16/80/144; LuaJIT canary 35.11 M -> 35.07 M,
drift -0.09 %), long / base: stream_closures 0.918 / 0.916 / 0.917, parser_combinator 1.031 / 1.032 / 1.023, json 1.026 / 1.031 / 1.024,
raytrace 0.961 / 0.960 / 0.964, havlak 0.947 / 0.948 / 0.945, lua_parser 1.029 / 1.030 / 1.035.
