# `bench/clx` Benchmark Results: Rustynail vs LuaJIT vs Standard Lua 5.5

- **Date**: 2026-12-16 21:17
- **Commit**: `0e18c2ce`
- **CPU**: x86-64 CPU (pinned to CPU 4 via `sched_setaffinity`)
- **Method**: min of 5 interleaved runs per program (column order rotated per run), `perf stat -e cycles:u,instructions:u` for hardware counters + separate direct wall-clock pass (no `perf` wrapper overhead, `stdout`/`stderr` to `/dev/null`), `RUSTYNAIL_SEED=0`, equal-length binary/env padding for Rustynail columns, 8 GiB `RLIMIT_AS` cap.
- **Engines**:
  - `rnlua`: rnlua 0.0.2 (Lua 5.5 compatible; JIT: on) Copyright (c) 2026 Kiran Pashikanti <kpatvt@gmail.com> (`target/release/rnlua`)
  - `rnlua_pgo`: rnlua 0.0.2 (Lua 5.5 compatible; JIT: on) Copyright (c) 2026 Kiran Pashikanti <kpatvt@gmail.com> (`target/pgo-jit/pgo/release/rnlua`)
  - `rnlua_int`: rnlua 0.0.2 (Lua 5.5 compatible; JIT: off) Copyright (c) 2026 Kiran Pashikanti <kpatvt@gmail.com> (`target/release/rnlua`)
  - `luajit`: LuaJIT 2.1.1795877850 -- Copyright (C) 2005-2026 Mike Pall. https://luajit.org/ (`/usr/bin/luajit`)
  - `lua55`: Lua 5.5.1  Copyright (C) 1994-2026 Lua.org, PUC-Rio (`ref/55/build-seed0/lua`)
- **Programs**: 23 standalone benchmarks in `bench/clx/` (`warmup.lua` is reported separately as startup; `dkjson.lua`, `run_load_shim.lua`, and `canada.json` are library/helper/data files). LuaJIT uses the provided `*_luajit.lua` variants for `binarytrees`, `fasta`, and `mandelbrot` (marked `*`), since LuaJIT 2.1 lacks Lua 5.3+ `<<`, `|`, and `//` operators. `fasta-output-20000.txt` is generated via `fasta.lua` (`N=20000`) for `knucleotide` and `regexdna`.

## Headline Summary (23 programs, geometric mean)

Ratios are **engine / baseline** (below `1.00x` means the row engine is faster; e.g., `0.25x` = 4x faster).

| Engine | vs LuaJIT 2.1 (cycles) | vs LuaJIT 2.1 (wall) | vs Lua 5.5 (cycles) | vs Lua 5.5 (wall) | vs Lua 5.5 (instr) |
|---|---:|---:|---:|---:|---:|
| Rustynail 5.5 (plain, JIT on) | 0.65x | 0.69x | 0.14x | 0.17x | 0.11x |
| Rustynail 5.5 (PGO, JIT on) | 0.62x | 0.66x | 0.14x | 0.16x | 0.11x |
| Rustynail 5.5 (JIT off / interpreter) | 3.72x | 3.45x | 0.82x | 0.83x | 0.89x |
| LuaJIT 2.1 (JIT on) | 1.00x | 1.00x | 0.22x | 0.24x | 0.16x |
| Standard Lua 5.5.1 (PUC) | 4.53x | 4.13x | 1.00x | 1.00x | 1.00x |

- **Rustynail (plain) vs Standard Lua 5.5**: **7.02x faster** (geomean `0.143` cycles; faster on 23/23 programs).
- **Rustynail (PGO) vs Standard Lua 5.5**: **7.34x faster** (geomean `0.136` cycles; faster on 23/23 programs).
- **Rustynail vs LuaJIT 2.1**: plain `0.645` cycles, PGO `0.617` cycles (PGO faster than LuaJIT on 22/23 programs).
- **Rustynail JIT speedup** (`rnlua` vs `RUSTYNAIL_JIT=off`): **5.76x faster** (geomean `0.174` cycles).

## Per-Program Results: CPU Cycles (`cycles:u`, min of 5 runs)

Lower is better. Ratios `< 1.00x` mean Rustynail is faster. `*` = LuaJIT uses `*_luajit.lua` variant.

| Program | rnlua plain (Mcyc) | rnlua PGO (Mcyc) | LuaJIT (Mcyc) | Lua 5.5 (Mcyc) | plain / LuaJIT | PGO / LuaJIT | PGO / Lua 5.5 | Notes |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `3ddist` | 87.4 | 87.3 | 131.1 | 1091.9 | 0.67x | 0.67x | 0.08x | 8M math.sqrt loop, modulo coords |
| `ackermann` | 65.7 | 65.2 | 105.3 | 481.0 | 0.62x | 0.62x | 0.14x | deep recursion ackermann(3, 9) |
| `arraysum` | 71.3 | 67.0 | 90.1 | 496.9 | 0.79x | 0.74x | 0.13x | 15M integer array fill + sum |
| `binarytrees`* | 314.7 | 278.9 | 387.5 | 1043.3 | 0.81x | 0.72x | 0.27x | GC allocation tree stress (N=14) |
| `bubble` | 10.4 | 10.1 | 22.4 | 776.1 | 0.46x | 0.45x | 0.01x | O(N^2) bubble sort of 5,000 ints |
| `canada` | 170.6 | 152.0 | 232.0 | 570.5 | 0.74x | 0.66x | 0.27x | dkjson decode 2.25 MB GeoJSON + walk |
| `coro` | 328.9 | 329.3 | 383.6 | 1685.0 | 0.86x | 0.86x | 0.20x | 5M coroutine yield/resume |
| `fannkuchredux` | 1117.7 | 1115.7 | 1622.4 | 6236.5 | 0.69x | 0.69x | 0.18x | permutation flips (N=10) |
| `fasta`* | 187.5 | 186.9 | 199.1 | 741.4 | 0.94x | 0.94x | 0.25x | DNA sequence generator (N=200k) |
| `fib` | 85.9 | 85.7 | 110.0 | 977.1 | 0.78x | 0.78x | 0.09x | recursive fib(34) |
| `hashtable` | 736.0 | 671.3 | 780.8 | 2253.5 | 0.94x | 0.86x | 0.30x | 500k string-key insert + lookup |
| `json` | 535.3 | 528.5 | 1747.7 | 540.3 | 0.31x | 0.30x | 0.98x | recursive string-concat JSON encode (11k) |
| `knucleotide` | 146.2 | 142.8 | 150.1 | 261.4 | 0.97x | 0.95x | 0.55x | substring frequency hash + sort |
| `life` | 62.7 | 58.9 | 71.2 | 906.2 | 0.88x | 0.83x | 0.07x | Game of Life 40x20, 1200 gens |
| `mandelbrot`* | 28.0 | 27.5 | 89.0 | 586.0 | 0.32x | 0.31x | 0.05x | Mandelbrot 600x600 float + bitwise |
| `nbody` | 29.7 | 29.0 | 40.4 | 537.7 | 0.74x | 0.72x | 0.05x | N-body physics (N=100k) |
| `pi` | 42.6 | 42.4 | 450.7 | 1080.5 | 0.09x | 0.09x | 0.04x | 4M Monte Carlo Pi (math.fmod) |
| `ray` | 61.0 | 59.7 | 54.0 | 1196.3 | 1.13x | 1.11x | 0.05x | recursive sphere raytracer (256x256) |
| `realworld` | 948.5 | 856.7 | 980.6 | 2101.4 | 0.97x | 0.87x | 0.41x | mixed tokenizer/AST/GC/table/string suite |
| `regexdna` | 66.7 | 55.8 | 138.2 | 161.0 | 0.48x | 0.40x | 0.35x | Lua pattern match/gmatch/gsub |
| `sieve` | 86.0 | 85.2 | 212.4 | 680.6 | 0.41x | 0.40x | 0.13x | Sieve of Eratosthenes up to 8M |
| `skynet` | 430.5 | 382.1 | 450.9 | 1140.9 | 0.95x | 0.85x | 0.33x | 1M coroutine spawn tree |
| `spectralnorm` | 41.6 | 40.9 | 43.8 | 1060.2 | 0.95x | 0.93x | 0.04x | dense matrix-vector multiply (N=500) |
| **Geomean (23)** | — | — | — | — | **0.65x** | **0.62x** | **0.14x** | |

## Per-Program Results: Wall-Clock Time (ms, min of 5 runs)

| Program | rnlua plain (ms) | rnlua PGO (ms) | rnlua JIT off (ms) | LuaJIT (ms) | Lua 5.5 (ms) | PGO / LuaJIT | PGO / Lua 5.5 |
|---|---:|---:|---:|---:|---:|---:|---:|
| `3ddist` | 20.8 | 19.6 | 201.0 | 27.4 | 219.8 | 0.72x | 0.09x |
| `ackermann` | 15.4 | 15.7 | 116.0 | 22.6 | 98.3 | 0.69x | 0.16x |
| `arraysum` | 21.6 | 21.8 | 101.5 | 24.5 | 108.4 | 0.89x | 0.20x |
| `binarytrees`* | 67.6 | 60.8 | 129.8 | 81.6 | 216.3 | 0.75x | 0.28x |
| `bubble` | 3.7 | 3.5 | 154.9 | 6.5 | 156.3 | 0.54x | 0.02x |
| `canada` | 38.6 | 34.5 | 94.7 | 50.2 | 118.0 | 0.69x | 0.29x |
| `coro` | 69.0 | 69.2 | 156.1 | 79.5 | 340.7 | 0.87x | 0.20x |
| `fannkuchredux` | 225.7 | 225.6 | 1258.8 | 319.5 | 1245.3 | 0.71x | 0.18x |
| `fasta`* | 40.7 | 40.7 | 144.2 | 41.9 | 148.5 | 0.97x | 0.27x |
| `fib` | 19.9 | 19.9 | 204.0 | 24.1 | 193.1 | 0.83x | 0.10x |
| `hashtable` | 153.2 | 144.1 | 165.0 | 159.2 | 457.1 | 0.91x | 0.32x |
| `json` | 166.2 | 164.7 | 176.9 | 777.2 | 154.3 | 0.21x | 1.07x |
| `knucleotide` | 33.9 | 32.7 | 53.6 | 34.3 | 55.9 | 0.95x | 0.59x |
| `life` | 15.0 | 14.0 | 183.3 | 16.4 | 182.5 | 0.85x | 0.08x |
| `mandelbrot`* | 7.3 | 8.0 | 126.2 | 18.7 | 118.5 | 0.43x | 0.07x |
| `nbody` | 7.4 | 7.3 | 108.9 | 9.4 | 109.2 | 0.77x | 0.07x |
| `pi` | 11.7 | 10.5 | 188.1 | 91.7 | 217.6 | 0.11x | 0.05x |
| `ray` | 13.9 | 14.6 | 260.2 | 12.2 | 239.9 | 1.20x | 0.06x |
| `realworld` | 195.1 | 175.1 | 347.5 | 203.4 | 425.3 | 0.86x | 0.41x |
| `regexdna` | 16.0 | 13.6 | 14.5 | 28.5 | 33.4 | 0.48x | 0.41x |
| `sieve` | 22.8 | 22.6 | 153.8 | 46.5 | 142.3 | 0.49x | 0.16x |
| `skynet` | 89.3 | 80.1 | 88.1 | 92.6 | 227.0 | 0.87x | 0.35x |
| `spectralnorm` | 10.2 | 10.0 | 239.9 | 10.1 | 212.5 | 0.99x | 0.05x |
| **Geomean (23)** | — | — | — | — | — | **0.66x** | **0.16x** |

## Startup Baseline (`warmup.lua`: `local x = 5`)

| Engine | cycles:u (kcyc, min) | instructions:u (kins, min) | wall (ms, min) |
|---|---:|---:|---:|
| Rustynail 5.5 (plain, JIT on) | 1084.1 | 922.5 | 1.22 |
| Rustynail 5.5 (PGO, JIT on) | 1095.2 | 842.6 | 1.30 |
| Rustynail 5.5 (JIT off / interpreter) | 1108.0 | 912.7 | 1.19 |
| LuaJIT 2.1 (JIT on) | 643.7 | 633.2 | 0.94 |
| Standard Lua 5.5.1 (PUC) | 535.0 | 484.1 | 0.89 |

## Largest Wins and Gaps (Rustynail PGO vs LuaJIT 2.1, cycles)

- **Faster than LuaJIT**: `pi` (0.09x), `json` (0.30x), `mandelbrot` (0.31x), `sieve` (0.40x), `regexdna` (0.40x), `bubble` (0.45x), `ackermann` (0.62x), `canada` (0.66x)
- **Slower than LuaJIT**: `ray` (1.11x)

## Output Verification

- **Rustynail vs Standard Lua 5.5**: byte-for-byte identical stdout on **23/23** programs.
- **LuaJIT 2.1 vs Standard Lua 5.5**: exact stdout match on 20/23, numerically equivalent (Lua 5.1 double vs Lua 5.5 int/float `tostring` formatting) on 3/23 (`3ddist`, `arraysum`, `skynet`).

## Reproduce

```sh
python3 bench/clx/run.py --runs 5 --cpu 4
```
