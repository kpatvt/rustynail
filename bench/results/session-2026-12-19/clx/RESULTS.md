# `bench/clx` Benchmark Results: Rustynail vs LuaJIT vs Standard Lua 5.5

- **Date**: 2026-12-19 23:18
- **Commit**: `7a4da09b`
- **CPU**: x86-64 CPU (pinned to CPU 4 via `sched_setaffinity`)
- **Method**: min of 5 interleaved runs per program (column order rotated per run), `perf stat -e cycles:u,instructions:u` for hardware counters + separate direct wall-clock pass (no `perf` wrapper overhead, `stdout`/`stderr` to `/dev/null`), `RUSTYNAIL_SEED=0`, equal-length binary/env padding for Rustynail columns, 8 GiB `RLIMIT_AS` cap.
- **Engines**:
  - `rnlua`: rnlua 0.0.2 (Lua 5.5 compatible; JIT: on) Copyright (c) 2026 Kiran Pashikanti <kpatvt@gmail.com> (`target/release/rnlua`)
  - `rnlua_pgo`: rnlua 0.0.2 (Lua 5.5 compatible; JIT: on) Copyright (c) 2026 Kiran Pashikanti <kpatvt@gmail.com> (`target/pgo-jit/pgo/release/rnlua`)
  - `luajit`: LuaJIT 2.1.1795877850 -- Copyright (C) 2005-2026 Mike Pall. https://luajit.org/ (`/usr/bin/luajit`)
  - `lua55`: Lua 5.5.1  Copyright (C) 1994-2026 Lua.org, PUC-Rio (`ref/55/build-seed0/lua`)
- **Programs**: 23 standalone benchmarks in `bench/clx/` (`warmup.lua` is reported separately as startup; `dkjson.lua`, `run_load_shim.lua`, and `canada.json` are library/helper/data files). LuaJIT uses the provided `*_luajit.lua` variants for `binarytrees`, `fasta`, and `mandelbrot` (marked `*`), since LuaJIT 2.1 lacks Lua 5.3+ `<<`, `|`, and `//` operators. `fasta-output-20000.txt` is generated via `fasta.lua` (`N=20000`) for `knucleotide` and `regexdna`.

## Headline Summary (23 programs, geometric mean)

Ratios are **engine / baseline** (below `1.00x` means the row engine is faster; e.g., `0.25x` = 4x faster).

| Engine | vs LuaJIT 2.1 (cycles) | vs LuaJIT 2.1 (wall) | vs Lua 5.5 (cycles) | vs Lua 5.5 (wall) | vs Lua 5.5 (instr) |
|---|---:|---:|---:|---:|---:|
| Rustynail 5.5 (plain, JIT on) | 0.64x | 0.70x | 0.14x | 0.17x | 0.11x |
| Rustynail 5.5 (PGO, JIT on) | 0.61x | 0.68x | 0.14x | 0.16x | 0.11x |
| LuaJIT 2.1 (JIT on) | 1.00x | 1.00x | 0.22x | 0.24x | 0.17x |
| Standard Lua 5.5.1 (PUC) | 4.51x | 4.15x | 1.00x | 1.00x | 1.00x |

- **Rustynail (plain) vs Standard Lua 5.5**: **7.03x faster** (geomean `0.142` cycles; faster on 23/23 programs).
- **Rustynail (PGO) vs Standard Lua 5.5**: **7.34x faster** (geomean `0.136` cycles; faster on 23/23 programs).
- **Rustynail vs LuaJIT 2.1**: plain `0.641` cycles, PGO `0.614` cycles (PGO faster than LuaJIT on 22/23 programs).

## Per-Program Results: CPU Cycles (`cycles:u`, min of 5 runs)

Lower is better. Ratios `< 1.00x` mean Rustynail is faster. `*` = LuaJIT uses `*_luajit.lua` variant.

| Program | rnlua plain (Mcyc) | rnlua PGO (Mcyc) | LuaJIT (Mcyc) | Lua 5.5 (Mcyc) | plain / LuaJIT | PGO / LuaJIT | PGO / Lua 5.5 | Notes |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `3ddist` | 87.5 | 87.2 | 131.2 | 1112.8 | 0.67x | 0.66x | 0.08x | 8M math.sqrt loop, modulo coords |
| `ackermann` | 65.5 | 65.1 | 105.1 | 481.2 | 0.62x | 0.62x | 0.14x | deep recursion ackermann(3, 9) |
| `arraysum` | 68.6 | 68.7 | 89.7 | 496.7 | 0.76x | 0.77x | 0.14x | 15M integer array fill + sum |
| `binarytrees`* | 309.8 | 276.6 | 373.1 | 1040.8 | 0.83x | 0.74x | 0.27x | GC allocation tree stress (N=14) |
| `bubble` | 10.5 | 9.8 | 22.3 | 775.9 | 0.47x | 0.44x | 0.01x | O(N^2) bubble sort of 5,000 ints |
| `canada` | 157.9 | 144.2 | 225.8 | 563.2 | 0.70x | 0.64x | 0.26x | dkjson decode 2.25 MB GeoJSON + walk |
| `coro` | 327.5 | 325.3 | 383.3 | 1698.7 | 0.85x | 0.85x | 0.19x | 5M coroutine yield/resume |
| `fannkuchredux` | 1108.0 | 1109.0 | 1626.2 | 6284.2 | 0.68x | 0.68x | 0.18x | permutation flips (N=10) |
| `fasta`* | 186.6 | 185.6 | 198.9 | 736.1 | 0.94x | 0.93x | 0.25x | DNA sequence generator (N=200k) |
| `fib` | 86.2 | 85.6 | 113.1 | 970.2 | 0.76x | 0.76x | 0.09x | recursive fib(34) |
| `hashtable` | 672.9 | 636.4 | 725.8 | 2144.0 | 0.93x | 0.88x | 0.30x | 500k string-key insert + lookup |
| `json` | 529.1 | 520.9 | 1861.2 | 544.1 | 0.28x | 0.28x | 0.96x | recursive string-concat JSON encode (11k) |
| `knucleotide` | 139.9 | 135.6 | 139.2 | 247.2 | 1.00x | 0.97x | 0.55x | substring frequency hash + sort |
| `life` | 62.2 | 58.2 | 71.6 | 893.7 | 0.87x | 0.81x | 0.07x | Game of Life 40x20, 1200 gens |
| `mandelbrot`* | 28.0 | 27.4 | 89.0 | 583.9 | 0.31x | 0.31x | 0.05x | Mandelbrot 600x600 float + bitwise |
| `nbody` | 29.7 | 28.7 | 40.6 | 531.4 | 0.73x | 0.71x | 0.05x | N-body physics (N=100k) |
| `pi` | 43.2 | 42.5 | 450.3 | 1019.8 | 0.10x | 0.09x | 0.04x | 4M Monte Carlo Pi (math.fmod) |
| `ray` | 60.4 | 59.2 | 54.0 | 1196.9 | 1.12x | 1.10x | 0.05x | recursive sphere raytracer (256x256) |
| `realworld` | 946.2 | 850.6 | 961.4 | 2074.2 | 0.98x | 0.88x | 0.41x | mixed tokenizer/AST/GC/table/string suite |
| `regexdna` | 65.3 | 55.3 | 137.4 | 158.9 | 0.48x | 0.40x | 0.35x | Lua pattern match/gmatch/gsub |
| `sieve` | 86.0 | 85.2 | 210.0 | 684.2 | 0.41x | 0.41x | 0.12x | Sieve of Eratosthenes up to 8M |
| `skynet` | 444.1 | 384.8 | 451.6 | 1139.9 | 0.98x | 0.85x | 0.34x | 1M coroutine spawn tree |
| `spectralnorm` | 41.4 | 41.0 | 43.8 | 1017.0 | 0.94x | 0.94x | 0.04x | dense matrix-vector multiply (N=500) |
| **Geomean (23)** | — | — | — | — | **0.64x** | **0.61x** | **0.14x** | |

## Per-Program Results: Wall-Clock Time (ms, min of 5 runs)

| Program | rnlua plain (ms) | rnlua PGO (ms) | LuaJIT (ms) | Lua 5.5 (ms) | PGO / LuaJIT | PGO / Lua 5.5 |
|---|---:|---:|---:|---:|---:|---:|
| `3ddist` | 20.5 | 20.4 | 27.9 | 225.0 | 0.73x | 0.09x |
| `ackermann` | 15.7 | 15.4 | 22.7 | 99.0 | 0.68x | 0.16x |
| `arraysum` | 22.7 | 22.5 | 24.7 | 110.0 | 0.91x | 0.20x |
| `binarytrees`* | 68.0 | 62.8 | 82.1 | 217.5 | 0.76x | 0.29x |
| `bubble` | 3.6 | 4.0 | 5.8 | 157.7 | 0.69x | 0.03x |
| `canada` | 37.1 | 34.1 | 50.6 | 118.7 | 0.67x | 0.29x |
| `coro` | 69.3 | 69.0 | 80.0 | 340.6 | 0.86x | 0.20x |
| `fannkuchredux` | 227.6 | 227.1 | 320.9 | 1263.1 | 0.71x | 0.18x |
| `fasta`* | 41.0 | 40.3 | 42.2 | 149.6 | 0.96x | 0.27x |
| `fib` | 20.0 | 19.8 | 24.5 | 196.6 | 0.81x | 0.10x |
| `hashtable` | 142.8 | 137.6 | 151.2 | 434.5 | 0.91x | 0.32x |
| `json` | 170.9 | 166.0 | 733.2 | 160.1 | 0.23x | 1.04x |
| `knucleotide` | 33.4 | 31.9 | 32.4 | 54.5 | 0.98x | 0.58x |
| `life` | 15.4 | 14.9 | 15.8 | 184.7 | 0.94x | 0.08x |
| `mandelbrot`* | 8.2 | 8.3 | 19.3 | 118.5 | 0.43x | 0.07x |
| `nbody` | 8.0 | 8.0 | 9.6 | 109.0 | 0.83x | 0.07x |
| `pi` | 11.2 | 11.3 | 92.3 | 206.6 | 0.12x | 0.05x |
| `ray` | 14.9 | 14.9 | 12.6 | 240.7 | 1.18x | 0.06x |
| `realworld` | 198.5 | 180.1 | 202.8 | 423.2 | 0.89x | 0.43x |
| `regexdna` | 16.5 | 13.7 | 29.7 | 34.2 | 0.46x | 0.40x |
| `sieve` | 23.3 | 23.5 | 47.5 | 143.4 | 0.49x | 0.16x |
| `skynet` | 91.5 | 80.3 | 93.8 | 228.5 | 0.86x | 0.35x |
| `spectralnorm` | 11.3 | 10.8 | 10.2 | 205.4 | 1.06x | 0.05x |
| **Geomean (23)** | — | — | — | — | **0.68x** | **0.16x** |

## Startup Baseline (`warmup.lua`: `local x = 5`)

| Engine | cycles:u (kcyc, min) | instructions:u (kins, min) | wall (ms, min) |
|---|---:|---:|---:|
| Rustynail 5.5 (plain, JIT on) | 1235.4 | 921.4 | 1.35 |
| Rustynail 5.5 (PGO, JIT on) | 1146.3 | 841.7 | 1.33 |
| LuaJIT 2.1 (JIT on) | 657.9 | 631.5 | 1.04 |
| Standard Lua 5.5.1 (PUC) | 549.5 | 481.7 | 0.90 |

## Largest Wins and Gaps (Rustynail PGO vs LuaJIT 2.1, cycles)

- **Faster than LuaJIT**: `pi` (0.09x), `json` (0.28x), `mandelbrot` (0.31x), `regexdna` (0.40x), `sieve` (0.41x), `bubble` (0.44x), `ackermann` (0.62x), `canada` (0.64x)
- **Slower than LuaJIT**: `ray` (1.10x)

## Output Verification

- **Rustynail vs Standard Lua 5.5**: byte-for-byte identical stdout on **23/23** programs.
- **LuaJIT 2.1 vs Standard Lua 5.5**: exact stdout match on 20/23, numerically equivalent (Lua 5.1 double vs Lua 5.5 int/float `tostring` formatting) on 3/23 (`3ddist`, `arraysum`, `skynet`).

## Reproduce

```sh
python3 bench/clx/run.py --runs 5 --cpu 4
```
