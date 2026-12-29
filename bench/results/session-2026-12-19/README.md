# Benchmark session 2026-12-19 (HEAD 7a4da09, Wave 4 freshly rebuilt PGO)

Columns: puc (Lua 5.5.1), lj (LuaJIT 2.1), rnpgo (PGO). Cycles:u, min of 5, CPUs 4-6.
`session.json`: scripts/bench_session.py, 323 programs (apps awfy corpus corpus2 jit-oracle jit-trace lib lib_const micro po programs real startup train).
`clx/`: bench/clx/run.py (23 programs, CPU 4, 0 mismatches).
Geomeans (cycles): rnpgo/puc 0.118, rnpgo/lj 0.696 (303 programs with a LuaJIT run).
clx: pgo/lj 0.614, pgo/puc 0.136.
Correctness: 0 issues across all 323 session programs and all 23 clx programs.
