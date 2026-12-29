# Benchmark session 2026-12-16 (HEAD 0e18c2ce, plain + freshly rebuilt PGO)

Columns: puc (Lua 5.5.1), lj (LuaJIT 2.1), rnoff (RUSTYNAIL_JIT=off), rnjit (plain), rnpgo (PGO). Cycles:u, min of 5, CPUs 4-6.
`session.json`: scripts/bench_session.py, 323 programs (apps awfy corpus corpus2 jit-oracle jit-trace lib lib_const micro po programs real startup train).
`clx/`: bench/clx/run.py (23 programs).
Geomeans (cycles): rnjit/puc 0.156, rnpgo/puc 0.147, rnoff/puc 0.766; rnjit/lj 0.915, rnpgo/lj 0.858 (303 programs with a LuaJIT run), rnoff/lj 4.53.
clx: plain/lj 0.65, pgo/lj 0.62, pgo/puc 0.14, off/lj 3.72.
