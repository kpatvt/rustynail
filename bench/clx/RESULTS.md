# `bench/clx` Benchmark Results: Rustynail vs LuaJIT vs Standard Lua 5.5

- **Date**: 2026-12-13 16:02
- **Commit**: `d1e939bc`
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
| Rustynail 5.5 (plain, JIT on) | 0.64x | 0.69x | 0.14x | 0.17x | 0.11x |
| Rustynail 5.5 (PGO, JIT on) | 0.61x | 0.67x | 0.13x | 0.16x | 0.11x |
| Rustynail 5.5 (JIT off / interpreter) | 3.70x | 3.48x | 0.82x | 0.85x | 0.89x |
| LuaJIT 2.1 (JIT on) | 1.00x | 1.00x | 0.22x | 0.24x | 0.17x |
| Standard Lua 5.5.1 (PUC) | 4.53x | 4.11x | 1.00x | 1.00x | 1.00x |

- **Rustynail (plain) vs Standard Lua 5.5**: **7.06x faster** (geomean `0.142` cycles; faster on 23/23 programs).
- **Rustynail (PGO) vs Standard Lua 5.5**: **7.41x faster** (geomean `0.135` cycles; faster on 23/23 programs).
- **Rustynail vs LuaJIT 2.1**: plain `0.641` cycles, PGO `0.611` cycles (PGO faster than LuaJIT on 22/23 programs).
- **Rustynail JIT speedup** (`rnlua` vs `RUSTYNAIL_JIT=off`): **5.78x faster** (geomean `0.173` cycles).

## Per-Program Results: CPU Cycles (`cycles:u`, min of 5 runs)

Lower is better. Ratios `< 1.00x` mean Rustynail is faster. `*` = LuaJIT uses `*_luajit.lua` variant.

| Program | rnlua plain (Mcyc) | rnlua PGO (Mcyc) | LuaJIT (Mcyc) | Lua 5.5 (Mcyc) | plain / LuaJIT | PGO / LuaJIT | PGO / Lua 5.5 | Notes |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| `3ddist` | 87.5 | 87.2 | 131.3 | 1089.6 | 0.67x | 0.66x | 0.08x | 8M math.sqrt loop, modulo coords |
| `ackermann` | 68.6 | 66.6 | 105.3 | 483.0 | 0.65x | 0.63x | 0.14x | deep recursion ackermann(3, 9) |
| `arraysum` | 69.1 | 69.9 | 88.9 | 497.2 | 0.78x | 0.79x | 0.14x | 15M integer array fill + sum |
| `binarytrees`* | 310.5 | 275.0 | 380.0 | 1041.1 | 0.82x | 0.72x | 0.26x | GC allocation tree stress (N=14) |
| `bubble` | 10.5 | 10.1 | 22.4 | 776.2 | 0.47x | 0.45x | 0.01x | O(N^2) bubble sort of 5,000 ints |
| `canada` | 164.4 | 145.4 | 226.0 | 570.1 | 0.73x | 0.64x | 0.25x | dkjson decode 2.25 MB GeoJSON + walk |
| `coro` | 329.8 | 329.0 | 382.3 | 1726.1 | 0.86x | 0.86x | 0.19x | 5M coroutine yield/resume |
| `fannkuchredux` | 1113.6 | 1113.8 | 1611.6 | 6203.8 | 0.69x | 0.69x | 0.18x | permutation flips (N=10) |
| `fasta`* | 187.7 | 186.7 | 199.1 | 734.2 | 0.94x | 0.94x | 0.25x | DNA sequence generator (N=200k) |
| `fib` | 86.1 | 85.6 | 112.2 | 974.2 | 0.77x | 0.76x | 0.09x | recursive fib(34) |
| `hashtable` | 752.9 | 701.9 | 795.7 | 2357.1 | 0.95x | 0.88x | 0.30x | 500k string-key insert + lookup |
| `json` | 523.8 | 514.3 | 1978.3 | 550.3 | 0.26x | 0.26x | 0.93x | recursive string-concat JSON encode (11k) |
| `knucleotide` | 261.6 | 240.1 | 285.1 | 486.2 | 0.92x | 0.84x | 0.49x | substring frequency hash + sort |
| `life` | 82.4 | 77.3 | 102.0 | 1209.6 | 0.81x | 0.76x | 0.06x | Game of Life 40x20, 1200 gens |
| `mandelbrot`* | 29.4 | 28.9 | 89.0 | 635.7 | 0.33x | 0.32x | 0.05x | Mandelbrot 600x600 float + bitwise |
| `nbody` | 29.8 | 29.1 | 40.8 | 543.5 | 0.73x | 0.71x | 0.05x | N-body physics (N=100k) |
| `pi` | 43.0 | 42.5 | 451.2 | 1014.2 | 0.10x | 0.09x | 0.04x | 4M Monte Carlo Pi (math.fmod) |
| `ray` | 61.0 | 59.9 | 53.9 | 1242.4 | 1.13x | 1.11x | 0.05x | recursive sphere raytracer (256x256) |
| `realworld` | 963.8 | 860.6 | 995.1 | 2173.4 | 0.97x | 0.86x | 0.40x | mixed tokenizer/AST/GC/table/string suite |
| `regexdna` | 83.8 | 69.5 | 175.2 | 200.1 | 0.48x | 0.40x | 0.35x | Lua pattern match/gmatch/gsub |
| `sieve` | 104.0 | 102.7 | 243.4 | 844.1 | 0.43x | 0.42x | 0.12x | Sieve of Eratosthenes up to 8M |
| `skynet` | 435.7 | 384.0 | 452.9 | 1141.1 | 0.96x | 0.85x | 0.34x | 1M coroutine spawn tree |
| `spectralnorm` | 42.1 | 40.6 | 44.0 | 1045.5 | 0.96x | 0.92x | 0.04x | dense matrix-vector multiply (N=500) |
| **Geomean (23)** | — | — | — | — | **0.64x** | **0.61x** | **0.13x** | |

## Per-Program Results: Wall-Clock Time (ms, min of 5 runs)

| Program | rnlua plain (ms) | rnlua PGO (ms) | rnlua JIT off (ms) | LuaJIT (ms) | Lua 5.5 (ms) | PGO / LuaJIT | PGO / Lua 5.5 |
|---|---:|---:|---:|---:|---:|---:|---:|
| `3ddist` | 21.3 | 20.4 | 205.3 | 27.6 | 224.0 | 0.74x | 0.09x |
| `ackermann` | 17.1 | 16.2 | 117.1 | 22.7 | 99.0 | 0.71x | 0.16x |
| `arraysum` | 22.1 | 22.9 | 104.5 | 25.3 | 110.8 | 0.90x | 0.21x |
| `binarytrees`* | 69.1 | 63.0 | 133.5 | 81.0 | 218.9 | 0.78x | 0.29x |
| `bubble` | 4.0 | 3.9 | 156.1 | 6.2 | 158.2 | 0.64x | 0.02x |
| `canada` | 37.5 | 34.4 | 93.8 | 51.1 | 120.2 | 0.67x | 0.29x |
| `coro` | 69.8 | 69.8 | 147.5 | 79.7 | 339.1 | 0.88x | 0.21x |
| `fannkuchredux` | 229.4 | 227.6 | 1276.3 | 326.6 | 1253.0 | 0.70x | 0.18x |
| `fasta`* | 40.9 | 40.4 | 145.5 | 41.9 | 149.6 | 0.96x | 0.27x |
| `fib` | 20.7 | 19.1 | 206.2 | 25.5 | 196.0 | 0.75x | 0.10x |
| `hashtable` | 154.4 | 145.6 | 162.2 | 159.0 | 463.6 | 0.92x | 0.31x |
| `json` | 163.5 | 160.6 | 175.5 | 873.2 | 159.0 | 0.18x | 1.01x |
| `knucleotide` | 71.9 | 65.5 | 101.5 | 70.6 | 111.2 | 0.93x | 0.59x |
| `life` | 19.4 | 18.6 | 253.0 | 19.5 | 241.1 | 0.96x | 0.08x |
| `mandelbrot`* | 7.4 | 7.4 | 128.2 | 19.0 | 120.1 | 0.39x | 0.06x |
| `nbody` | 7.7 | 7.8 | 110.7 | 9.4 | 111.5 | 0.83x | 0.07x |
| `pi` | 10.9 | 10.4 | 187.3 | 92.3 | 206.4 | 0.11x | 0.05x |
| `ray` | 14.3 | 14.1 | 266.4 | 12.7 | 251.0 | 1.11x | 0.06x |
| `realworld` | 355.6 | 329.8 | 597.7 | 315.9 | 675.4 | 1.04x | 0.49x |
| `regexdna` | 22.0 | 18.2 | 20.4 | 38.9 | 43.9 | 0.47x | 0.42x |
| `sieve` | 23.9 | 29.6 | 196.1 | 52.1 | 147.8 | 0.57x | 0.20x |
| `skynet` | 92.7 | 82.4 | 92.7 | 96.9 | 237.3 | 0.85x | 0.35x |
| `spectralnorm` | 10.2 | 10.5 | 258.5 | 10.4 | 213.1 | 1.01x | 0.05x |
| **Geomean (23)** | — | — | — | — | — | **0.67x** | **0.16x** |

## Startup Baseline (`warmup.lua`: `local x = 5`)

| Engine | cycles:u (kcyc, min) | instructions:u (kins, min) | wall (ms, min) |
|---|---:|---:|---:|
| Rustynail 5.5 (plain, JIT on) | 1465.1 | 919.6 | 1.12 |
| Rustynail 5.5 (PGO, JIT on) | 1322.9 | 839.3 | 1.20 |
| Rustynail 5.5 (JIT off / interpreter) | 1396.5 | 910.3 | 1.11 |
| LuaJIT 2.1 (JIT on) | 726.7 | 631.0 | 0.85 |
| Standard Lua 5.5.1 (PUC) | 609.4 | 481.7 | 0.83 |

## Largest Wins and Gaps (Rustynail PGO vs LuaJIT 2.1, cycles)

- **Faster than LuaJIT**: `pi` (0.09x), `json` (0.26x), `mandelbrot` (0.32x), `regexdna` (0.40x), `sieve` (0.42x), `bubble` (0.45x), `ackermann` (0.63x), `canada` (0.64x)
- **Slower than LuaJIT**: `ray` (1.11x)

## Output Verification

- **Rustynail vs Standard Lua 5.5**: byte-for-byte identical stdout on **23/23** programs.
- **LuaJIT 2.1 vs Standard Lua 5.5**: exact stdout match on 20/23, numerically equivalent (Lua 5.1 double vs Lua 5.5 int/float `tostring` formatting) on 3/23 (`3ddist`, `arraysum`, `skynet`).

## Reproduce

```sh
python3 bench/clx/run.py --runs 5 --cpu 4
```
