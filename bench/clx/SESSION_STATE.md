# Rustynail Optimization Session State (Waves 1–5)

- **Saved**: 2026-12-24 13:48 (local)
- **Workspace**: `/home/user/Projects/rustynail`
- **Branch / Commit**: `main` @ `f1b923d2`
- **Archived Wave 4 session**: [bench/results/session-2026-12-19/](file:///home/user/Projects/rustynail/bench/results/session-2026-12-19/README.md)
- **Pre-wave baseline**: [bench/results/session-2026-12-16/session.json](file:///home/user/Projects/rustynail/bench/results/session-2026-12-16/session.json)

## Commits (Waves 1–5)
- `f96a4e24`: Wave 1 (`format %q`, pure LIB/CONCAT/STRTO/TLEN LICM, USTORE DSE+tag elision, param self-recursion)
- `f71e3e11`: Wave 2 (loop-side filtering, lib recording, tight-loop cleanups)
- `dda3d82c`: Wave 3 (Tier-1 `__len` metamethod, `mrset` vararg `Setlist`, entry trims)
- `7a4da09b`: Wave 4 (compile-time diet and allocation elimination)
- `4d3350c7`: Wave 5C (archive Wave 4 PGO full session results under `bench/results/session-2026-12-19/`)
- `f1b923d2`: Wave 5A+5B (`HMISS` dead-key fix, `opt_mem::hash_table` `HREF_DYN`, extended `lib::TOSTR`, inline 1-byte `string.sub` via `Heap::jit_onebyte_ptr` + `sub_1byte_fast`; `poly_field` dropped after A/B/C testing)

## Headline PGO Results (`cycles:u`, min of 5)

### Full Session (n=303 vs LuaJIT 2.1, n=323 vs PUC Lua 5.5)
| Stage | `rnpgo / lj` | `rnpgo / puc` | `>1.50x` | `>1.35x` | `>1.20x` | `>1.00x` | Notes |
|---|---:|---:|---:|---:|---:|---:|---|
| Baseline (Dec 16) | `0.8581x` | `0.1469x` | 29 | 33 | 45 | 121 | Pre-Waves |
| Wave 4 (Dec 19) | `0.6958x` | `0.1182x` | 7 | 11 | 24 | 100 | Archived in `session-2026-12-19/` |
| **Wave 5 (`f1b923d2`)** | **`0.6858x`** | **`0.1172x`** | **6** | **9** | **23** | **98** | **-20.1% vs baseline (1.46x faster than LJ; 8.53x faster than PUC); -1.4% vs Wave 4; beats LJ on 205/303** |

#### Top Wave 5 Movers vs Wave 4 PGO
- `lib/sub_1char`: `-48.6%` (`82.21M -> 42.22M`, `0.43x` vs LJ)
- `lib_const/sub_1char_const`: `-45.8%` (`85.34M -> 46.22M`, `0.72x` vs LJ)
- `programs/string_ops`: `-13.5%` (`1055.71M -> 913.45M`, `0.50x` vs LJ)
- `corpus2/dev/event_promise`: `-13.0%` (`358.17M -> 311.56M`, `0.66x` vs LJ)
- `corpus/template_etlua`: `-12.0%` cyc / `-20.0%` insns (`1146.84M -> 1009.71M`, `0.55x` vs LJ)
- `corpus/json_rxi`: `-5.3%` (`1418.78M -> 1343.83M`, `1.10x` vs LJ)
- `corpus/astar_jumper`: `-4.2%` (`1437.28M -> 1376.33M`, `1.34x` vs LJ)
- `corpus2/dev/text_adventure`: `-2.3%` (`1520.19M -> 1484.98M`, `1.23x` vs LJ)

### `bench/clx` (23 programs, CPU 4, min of 5)
- **Wave 5 PGO (`f1b923d2`)**: **`0.6165x` vs LuaJIT 2.1** (1.62x faster; beats LJ **22/23**, sole `>1.0x` is `ray` at `1.10x`), **`0.1356x` vs PUC Lua 5.5** (7.37x faster), **0 mismatches**.

### Verification Status
- **Correctness**: 0 `rnpgo` issues across all 323 session + 23 `clx` programs (`same` on every run).
- **Lua 5.5 `vendor/lua-tests-5.5/all.lua` (`-e "_U=true"`)**: `final OK !!!` (0.89s).
- **Lua 5.4 `cargo check --workspace`**: green (0 errors).
- **`rn-core --lib`**: 129/129 passed.
- **`rn-jit --features trace`**: green across all integration targets (including `tr_asm` 53/53, `tr_record_calls`, `tr_tlib_fast` 3/3 with `wave5_tostring_sub1byte_and_poly_field`, `tr_v3_run` 16/16); `tr_core` 401/402 — sole failure is pre-existing `m_lockstep_identity` (`FLOAD p64 %6 1 aux=2` vs `aux=1` from commit `d1e939bc`).

## Ready-to-Use Binaries
- Plain release: `target/release/rnlua`
- Wave 5 PGO: `target/pgo-jit/pgo/release/rnlua` (built via `PGO_FEATURES=jit PGO_OUT=target/pgo-jit bash scripts/pgo.sh`; 181 training runs, 0 failed, 558 raw profiles merged)

*(Note: `/tmp/w5_pgo_bench` was cleared on server restart; skip archiving Wave 5 separately and commit a full session archive after Wave 6.)*

## Wave 6 Candidate Buckets
1. **Inner-Loop Entry, Short-Loop Overhead & FP IPC**: `apps/raytrace` (`1.54x`, IPC-bound), `jit-trace/type_entry` (`1.41x`), `jit-trace/type_entry_stable` (`1.31x`), `jit-trace/dot` (`1.17x`), `clx/ray` (`1.10x`, sole `>1.0x` in `clx`).
2. **Recursive & Polymorphic Tree/Dispatch Workloads**: `micro/tower_moves` (`2.13x`), `awfy/cd` (`1.55x`), `awfy/towers` (`1.45x`), `corpus/astar_jumper` (`1.34x`), `awfy/richards` (`1.27x`).
3. **Compile-Time & Startup Tax**: `startup/many_loops` (`3.85x`, #1 worst ratio), `startup/hello` (`1.95x`), `startup/ten_ms` (`1.34x`).
4. **Tight Micro / Stdlib Fast Paths**: `lib/fmt_s` (`1.42x`), `micro/call_c` (`1.28x`), `micro/call_arg_ret` (`1.27x`, `2.51x` insns), `lib_const/tonumber_flt_const` (`1.24x`), `micro/float_for` (`1.24x`), `lib/m_sin` (`1.22x`), `lib/find_plain` (`1.21x`).

## Constraints & Workflow Notes
- **Never modify any `.lua` benchmark file** under `bench/`.
- Preserve 100% Lua 5.5 & Lua 5.4 correctness and strict IEEE-754 bit-exactness.
- Always run `cargo` / `rnlua` commands with `ulimit -v 8000000`, `timeout`, and `</dev/null`; do **not** set `ulimit -v` for Python benchmark scripts.
- Pass `HOME=/tmp/...` when running `scripts/bench_session.py` inside the sandbox.
