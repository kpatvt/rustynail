# Release checklist

Steps for the person cutting a release. The version is **0.1.1 and not tagged yet**: no release has been cut. The build
scripts are `scripts/release-build.sh` (one Lua series: `rnlua`, `rnluac`) and `scripts/release.sh` (the full matrix with the C API
library and headers).

Release defaults (since 2026-11-11):
- **PGO is the default.** `scripts/release-build.sh` builds the profile-guided `rnlua` (instrumented build, training run over
  `scripts/train.sh`, optimised build: about 10 minutes, not bit-reproducible); `--no-pgo` gives the plain build, `--pgo` is
  accepted and does nothing, `--lua54` selects the 5.4 series (use `--out` for a separate directory). `scripts/release.sh`
  defaults to `--variants pgo,default`.
- **Stripped.** `dist/rnlua` and `dist/rnluac` are `strip --strip-all` (about 3 MB for `rnlua`); the C API library
  `librn_capi.a` in `release.sh` output is `--strip-debug`. Unstripped copies stay in the `target*/` build directories.
- **Path remapping.** Every build path (release-build, release, pgo, build-fast, bolt) passes `--remap-path-prefix` for the
  source tree (`/rustynail`), cargo home (`/cargo`), rustup home (`/rustup`), toolchain sysroot (`/rustc`) and home directory
  (`/build-home`), and `-ffile-prefix-map` for the C shim (`scripts/release-env.sh`).
- **Privacy check.** The scripts run `strings -a` over the shipped executables and libraries and fail when they contain the
  builder's home directory (`/home/`), user name or host name. Run it by hand on anything you publish:
  `strings -a dist/rnlua dist/rnluac | grep -c -E "/home/|$(id -un)|$(hostname)"` must print 0.
- **`BUILD-INFO.txt`** (release.sh) records the commit, the date, rustc, the target triple and `uname -sm`; no kernel release,
  host name or user. `BUILD-INFO.txt` and `SHA256SUMS` are generated files (ignored by the repository).

Checklist:

- [x] Repository URL set (`[workspace.package]` `repository`/`homepage` = https://github.com/kpatvt/rustynail).
- [x] Decide the version (`[workspace.package] version`, now 0.1.1), update it, commit.
- [ ] Licence check: `python3 scripts/gen-notice.py --check` (NOTICE must match the dependency graph; the release script
  runs it), `cargo deny check` (see `deny.toml`), and `rnlua --license | head` prints the embedded texts.
- [ ] Known-good test list (see `docs/JIT_TESTING.md`, "Release triage (BUNDLE Y)" for the documented exceptions). Known
  environment quirk: 5.4 `all.lua` fails at `gc.lua:487` (`collectgarbage("count") <= m + 1`) when the binary path is exactly
  100 characters long (it passes at 108 and with a shorter path; identical on the commit before the crate rename); run the 5.4
  official suite from a checkout path of another length, or exclude `all.lua`.
- [ ] Build both series: `scripts/release-build.sh --out dist-5.5` and `scripts/release-build.sh --lua54 --out dist-5.4`
  (or `scripts/release.sh` for everything). PGO needs `llvm-profdata` of rustc's LLVM (the rustup component `llvm-tools-preview`).
- [ ] Verify the artifacts: `cd dist && sha256sum -c SHA256SUMS`; `rnlua --version` (the `JIT: on` line), `rnlua --license`,
  `rnluac --license` and a smoke script (the scripts do these); the C module test (`cargo test -p rn-cli --test cmodule`, or
  load `tests/c/samplemod.c` built against `vendor/lua-5.5/src`, with `LUA_CPATH`, through the stripped binary); the strings check above.
- [ ] Tag the commit that was built (BUILD-INFO.txt records it) with an annotated tag `vX.Y.Z` and push the tag.
- [ ] Publish the artifacts together with `SHA256SUMS`, `LICENSE`, `LICENSE-LUA`, `NOTICE`.

## Verification A (2026-11-10)

Tree: main `ec66eb16` plus the `VA:` commits of branch `<worktree>` (fixes VA-1 .. VA-10 below). Logs of the run: `~/.cache/vaLog/`.
Every command ran under `systemd-run --user --scope -p MemoryMax=8G -p MemorySwapMax=0` and a timeout, stdin on `/dev/null`.

| Step | Command | Result | Time | Exceptions |
|---|---|---|---|---|
| A1 full mutant run (first) | 3 shards of `tr_mutants every_registered`, `TR_MUT_JOBS=2 TR_CORE_JOBS=2` (docs/JIT_TESTING.md) | registry 624: 617 ran, 612 caught, **5 survived**, 2 reported `not injected` (runner bug), 5 skipped (5.4-only) | 26 min | all 7 analysed and fixed below |
| A1 re-runs of the affected rows | `TR_MUT_ONLY=...` per fix | every affected row caught | seconds each | |
| A1 `mutants_are_caught_by_live_programs` | alone, then one mutant per process (3 at a time) | 23 of 23 mutants caught (one process per mutant, `rolled_no_writeback` excluded: caught by `tr_asm` / `mutant_probe_live_programs` in the sharded runner); `snap_prune_dead` took 11 min, the others 20-70 s | | the single-process test hits its timeout (the documented `rolled_no_writeback` hang) |
| A1 full mutant run (final tree, registry 625) | same 3 shards | **registry 625: 620 ran, 620 caught, 0 survived, 0 not injected, 5 skipped (5.4-only)**; shards 207 / 205 / 208 caught (ran under CPU contention from Miri: about 110 min wall instead of 26) | | |
| A2 `scripts/asan.sh` | ASan official suite (rnlua and lua.c), C API sections, sample C module | `ASAN OK`, also after the last code change | 3 min | |
| A2 `scripts/asan-jit.sh` | JIT official suite, corpus, GC stress, stackmove, trace corpus, jit-diff 1..40, `rn-jit` tests, `tr_*` tests | clean after the fixes (jit-diff 0 diffs, no LeakSanitizer report; `tr_*`: one failure fixed, VA-3); the first `tr_*` step was killed by the 8 GB cgroup (16 test threads under ASan), re-run with `RUST_TEST_THREADS=3 TR_CORE_JOBS=2 TR_P8A_JOBS=2` | 25 min | |
| A2 ext under ASan | `scripts/ext-matrix.sh --rnlua <asan rnlua>`: 9 programs (`buf_*`, `tbl_new_clear`, `rn_*`), modes default, JIT off / always, traces always, GC inc, GC stress 1 and 2 | 7 modes x 9 programs pass, ASan silent (exercises `buf_store.rs`) | 2 min | |
| A3 Miri | `scripts/miri.sh`, 2 full passes + targeted re-runs (below) | UB found and fixed (VA-5, VA-6) | about 4 h | what Miri cannot run (below) |
| A4 `cargo test -p rn-capi` | 3 runs (random seeds) | 4/4 each | 1 s each | |
| A4 `cargo test -p rn-cli` | cmodule, ext, license, jit_defaults, sigint | all pass | | |
| A4 vm_corpus | `cargo test --release -p rustynail -p rn-cli` | 9/9 | 46 s | |
| A4 GC stress matrix | every `tests/vm` program (154, `heavy_` excluded) against JIT off in the same collector mode: `RUSTYNAIL_GC_STRESS=1,2` x `RUSTYNAIL_GC_MODE=inc,gen` x {JIT default, `JIT=off`, `JIT_TRACE=always`, `JIT=always JIT_TRACE=always`}; `RUSTYNAIL_GC_VERIFY=1` on the 87 small programs, stress 1,2 x inc,gen x {default, traces always} | 24 configurations: 0 diffs, 0 timeouts | 3 min | the corpus programs are tiny (10-30 ms each) |
| A4 `rn-jit` suite (5.5) | `cargo test -p rn-jit --features tr_mutants,t15_oracle`, skipping the live mutant test, the runner and the three 35-minute `tr_oracle` tests | all pass | 25 min | |
| A5 5.4 all.lua | `--cfg rustynail_lua54`, release `rnlua`, `vendor/lua-tests-5.4/all.lua` x 10 (2 at a time) | 10/10 `final OK`; the gc.lua:487 failure did not reproduce | 4 min | |
| A5 `cargo xtask official --lua-version 5.4 --release` | 30 files | ours 30/30, reference 30/30 | 2 min | status file timing noise reverted |
| A5 5.4 unit tests | `cargo test -p rn-core -p rn-std -p rn-compiler -p rn-cli -p rn-capi` | all pass after VA-9 / VA-10 | | |
| A5 vm_corpus 5.4 | `cargo test --release -p rustynail -p rn-cli` | 9/9 | 28 s | |
| A5 jit-diff 5.4 | seeds 1..100, sets `tr`, `bs`, `nr`, `bv`, modes `off tr trdef trstorm tremu trstack` + `ref` (`ref/54` lua) | 400 seed runs, 3 diffs, all one flake (below) | 40 min | |
| A5 `rn-jit` under 5.4 | `tr_core`, `tr_identity`, `tr_record`, `t15_oracle`, ... | pass except the 5.4 exceptions below | | |

### Fixes (commit, root cause)

- **VA-1 `9c064b1e`** (real bug, 5.5): `table.move` inside a trace over ONE table reloaded elements between stores; a guard failing between two stores re-ran the `CALL` over half-moved elements (wrong result for overlapping moves; natural trigger: a float / string mark travelling through the range). Found because `tr_core::instruction_count_identity` (`br_lib`, `+exitstorm=7`) failed its baseline in every mutant shard (so `tfor_lua_ret_cost_skip` and `fside_rem_root` reported "survived"). Fix: pre-read all elements of the range before the first store. New mutant `tmove_no_preread` (registry 625), detector `tr_core::va_tmove_overlap_programs`.
- **VA-2 `aa952531`** (runner): `injected()` did not recognise `vbytes_mutant("name")`; `vbytes_no_credit` / `vbytes_no_limit_guard` were reported "not injected" although their sites exist. Both are caught.
- **VA-3** (stale detector, `exit_top_ignored`, `exit_top_off_by_one_slot`): no F4 program exits at a snapshot with a multiple-result top any more under the shipped defaults, so `thread.top = base + slot` of the handler restore was never checked. The `tr_exit` random restore scenarios now carry tops. A follow-up commit clears the top in the inline-stub comparison (found by the debug assertions of the ASan-JIT build).
- **VA-4** (stale detector, `black_exit_report`): with `sidenest=1` no blacklisted exit reaches the materialising stub; the test also runs with `sidenest=0`.
- **VA-5** (real UB under Stacked Borrows, introduced by M3): `promote_hash(&self)` read the string contents through a `&LuaString`; now `promote_hash(p: *const LuaString)` / `short_hash(p)`. 24 `core-lib` tests, `table_diff` and all `interp` shards failed before.
- **VA-6** (Miri harness): `rdtsc` under `cfg(miri)` returns 0 (the recorder `miri_*` tests died on the intrinsic); two `tr_exit` tests that Miri cannot run are `cfg_attr(miri, ignore)`; `t15_core_emu::dummy_ci` kept its block as an integer in a static (reported as a leak); a `jit_layout` test used `ptr.add(wrapping_sub(..))` (pointer arithmetic overflow) instead of `sub`.
- **VA-7** (LeakSanitizer, jit-diff seeds 3, 17, 20, 32, 37): not a leak. The per-state `JitData` lives in an anonymous mapping (so traces can poll with a rel32 operand), which LSan does not scan; the generated programs end with `os.exit(3)`, which leaves the state allocated (`close_state` runs finalizers; the Rust heap and the JIT data are freed by `Drop`). Without the final `os.exit`, or without JIT, LSan is silent. Fix: builds with `--cfg rustynail_lsan` (set by `scripts/asan.sh`, `scripts/asan-jit.sh`) register the mapping with `__lsan_register_root_region` and unregister it before `munmap`; no suppression file, a block that is left after a normal close is still reported.
- **VA-8** (real miscompile, 5.4 only, pre-existing at `ec66eb16`): `asm::tlen_fast` replicates the 5.5 length hint; 5.4's `luaH_getn` moves `alimit` under other rules, so tables with holes gave a different border and limit (`tlen_inline`, `instruction_count_identity`, `tr_identity` failed). The 5.4 build called the helper for every `#t` (later: 5.4 inlines the states that leave `alimit` unchanged, see `docs/JIT_PARKED.md` "5.4 gap work").
- **VA-9**: `string.buffer` dict / metatable arrays use the entries up to the first nil (the same on both versions; 5.4's `#{"a", nil, "b"}` is 3 and raised `bad options table`).
- **VA-10** (5.4 test expectations): `tests/vm/table_growth_layout.lua` byte columns are constant under 5.4 (our object sizes differ from the 5.4 reference by design, docs/STATUS.md); `rn_buffer_ext` (5.5 float formatting) is skipped under the 5.4 cfg.

Commits: VA-1 `9c064b1e`, VA-2 `aa952531`, VA-3 `43278729` + `a5d56524`, VA-4 `3f321e30`, VA-5 `4b0d18d2`, VA-6 `1c037215` + `d057de36` + `ca44e3b5`, VA-7 `237e773e`, VA-8 `076d90fc`, VA-9 `9f77ece6`, VA-10 `0c034fff` + `6ec5b23d`.

### Miri: passes, coverage, what could not run

- **Pass 1** (`scripts/miri.sh --jobs 8 core-lib core-it compiler interp jit jit-trace`, Stacked Borrows, 5.5): core-lib 80/104 (24 UB, VA-5), core-it 0/1 (VA-5), compiler 7/7, interp 0/36 (VA-5), jit 75/76 (a leak report, VA-6), jit-trace 139/144 (5, VA-6).
- **Pass 2** (same suites without compiler, after the fixes): core-lib 103/104 (1 UB, VA-6 `jit_layout`), core-it 1/1, interp 9 passed and 8 cancelled (see below), jit 76/76, jit-trace 142/142.
- **Targeted re-runs** (no third full pass): `jit_layout` passes; interp shards `inc_06`, `inc_07` pass. The other interp shards were cancelled twice by the 8 GB cgroup OOM killer (10 and 8 parallel Miri processes of about 2.3 GB each); three more shards (`gen_00`, `inc_00`, `pool_00`, one per allocator / collector mode) ran with 3 jobs: all three were killed again by the 8 GB cgroup OOM killer after 45 min (`0 passed, 3 failed`, SIGTERM / SIGKILL, kernel log `oom-kill`; the shards `*_00` are the largest ones) -- no UB report in any of them, but also no pass. Interp shards that passed after the fix: `gen_01 gen_02 gen_06 gen_07 gen_09 gen_10 gen_11 inc_01 inc_02 inc_06 inc_07`; the rest of the 36 were not re-run after the fix and are not claimed (before the fix they failed with the single VA-5 UB; `core-lib` and `table_diff` cover the same code).
- Not runnable under Miri (unchanged from docs/UNSAFE.md): `rn-capi` (C callers); `io` / `os` / `string.format` through libc FFI (the `rn-std` tests that use them, and `lazy_leave_completes_the_chain_...`); executable memory and machine code (`mem.rs`, native JIT tests; the JIT is off under `cfg(miri)`); the iced-x86 oracle tests (third-party Stacked Borrows reports); `fmat_ops_equal_restore` (emulator stores through integer addresses of two worlds); `table_diff` against the reference process; the 7 interp scripts of `MIRI_SKIP` (hours under Miri); `rn-std --lib` (no unit tests there). `string.buffer` / `buf_store.rs` is covered by ASan through the ext matrix, not by Miri.
- 5.4 under Miri and Tree Borrows were not run (time).

### Remaining exceptions

(The 5.4 `rn-jit` test exceptions, the ASan-JIT re-run and the Miri `*_00` shards below were taken up in "Verification A2".)

- **`mutants_are_caught_by_live_programs`** as a single test never finishes within its timeout (`rolled_no_writeback`, documented); run per mutant, see the table.
- **5.4 `rn-jit` tests that also fail on the base commit** (five of them checked in a separate worktree) and are not fixed: `nr_retf_traces_are_installed`, `nr_n3_programs` (RETF is inert under 5.4 by design, the tests assert RETF traces); `c36_cispare_programs`, `p3_fdisp_programs`, `rawfn_programs`, `tr_record::ba_ops_record_their_guards` (5.5 policy statistics; the `libcall` bits are 5.5-only); `t1i_inline_programs`, `tlen_inline_programs`, `twins_options` under `+verify` (recorder lockstep: the 5.4 model of `alimit` after `#t` is one off, `table N: VM alimit 12, IR 11`; production runs have no lockstep and give the interpreter's output, jit-diff 5.4 is clean); `t15_oracle::oracle_corpus` (`Forloop: slot N is in defs but was not written`, gen:39). The 5 `V54_ONLY` mutant rows were not run.
- **jit-diff 5.4**, 3 diffs (seed 82 `ref` and `tremu`, seed 92 `trstorm`): the traceback names the failing C function `math.random` or `type` depending on the string-hash seed (`package.loaded` scan order); the reference `lua` 5.4 alternates the same way (6 runs: 3 and 3), and with `RUSTYNAIL_SEED=0` all modes agree. Not a JIT difference.
- **ASan-JIT**: the official suite, corpus and jit-diff steps ran before the last commits (`rdtsc` cfg, `jit_layout`, 5.4-only changes); `asan.sh` and the `tr_exit` binary were re-run afterwards; the 5.5 `rn-jit` suite ran on the final tree.
- **Miri `gen_00`, `inc_00`, `pool_00`** (and the shards not listed as passed) did not complete under the 8 GB cap: unverified, not a finding.
- Not run, by instruction: fuzzing, benchmarks. `cargo fmt` / clippy not applied.

## Verification B (fuzz, 2026-11-10)

Tree: `476a891e` plus three harness commits (`8679ddce`, `12531b1b`, `d4f22c7d`: fuzz crate only, no production code changed).
Build: `cd fuzz && cargo +nightly fuzz build --features trace` (ASan on, `debug-assertions`, opt-level 1), target dir outside the repo.
Every process ran in its own `systemd-run --user --scope -p MemoryMax=8G -p MemorySwapMax=0`, `-jobs=2 -workers=2`, `-rss_limit_mb=2500` (3000 from slot 2 on),
`-timeout=30`, stdin `/dev/null`, at most two such processes at a time. Seeds: `fuzz/make_seeds.sh`, `make_jit_seeds.sh`, `make_trace_seeds.sh`
(+ 4 hand-made `run_source` seeds using `jit.flush`/`buffer`), union per target. Logs: `~/.cache/vbLogs`, corpora `~/.cache/vbCorpus` (not merged into
the repo: 14-109 MB each, over the 5 MB limit).

Sandbox change (harness): the shared sandbox now opens the `jit` table (`jit.flush/on/off/status`). `run_source` keeps all of it; `jit_diff` removes
`on/off/status` (they make the interpreter and compiled runs differ by design) and keeps `jit.flush`, which the grammar emits as a statement and at
loop heads. `string.buffer` and `table.new/clear` were already open in every execution target.

Total fuzz wall clock: about 10 300 s of the 10 800 s budget (slot 1 about 1 500 s because both targets stopped early on the RSS limit; slots 2-4
1 800 / 1 500 / 1 500 s; slot 5 about 2 700 s with undump overlapping its last 15 min; final slot 1 250 s). Executions are summed over the two jobs of
each target.

| Target | Wall time | Executions | Coverage (cov / features / corpus units) at end | Corpus dir (disk) | Findings |
|---|---|---|---|---|---|
| run_source (JIT/trace bits, GC modes, ext + jit table) | 1 490 + 2 010 + 1 250 s (slots 1, 5, 7) | 0.33 M + 0.27 M + 0.10 M | 60 910 / 316 798 / 5 163 | 36 MB | 0 bugs; RSS-limit stops (finding 4) |
| jit_diff (interpreter vs tier 1 / T15 / trace modes) | about 1 100 + 1 100 + 1 000 s (slots 1, 5, 7; each run stopped early on the RSS limit) | 54 k + 55 k + 45 k | 59 518 / 294 801 / 5 074 | 37 MB | 4 harness findings, 0 production bugs |
| trace_ir (trace IR, regalloc, assembler/emulator) | 1 800 s | 0.90 M | 10 977 / 43 430 / 2 888 | 14 MB | 0 |
| capi_calls (random C API call programs) | 1 800 s | 1.40 M | 7 662 / 45 147 / 3 718 | 42 MB | 0 |
| table_ops (model-checked table ops, table.new/clear) | 1 500 s | 6.5 M | 1 419 / 7 242 / 1 245 | 28 MB | 0 |
| string_lib (patterns, format, pack, rep, buffer ops) | 1 500 s | 3.9 M | 9 387 / 25 091 / 4 452 | 45 MB | 0 |
| buffer_ops (string.buffer put/get/encode/decode, malformed bytes) | 1 500 s | 0.65 M | 6 318 / 35 200 / 2 464 | 14 MB | 0 |
| lex_parse | 1 500 s | 13.1 M | 5 103 / 31 719 / 3 500 | 109 MB | 0 |
| undump (malformed precompiled chunks) | 900 s | 13.6 M | 5 145 / 27 584 / 4 052 | 104 MB | 0 |

Findings (all harness or resource issues, none a production bug; regression inputs in `fuzz/regress/`):

1. `jit_diff` timeout/slow unit (`8679ddce`, `jit_diff-slow-huge-const-for.bin`, `jit_diff-timeout-huge-const-for2.bin`): `for i = -0x80000000, 27` or `-2^63, 23` with a constant bound is 2^31..2^63 iterations; the grammar ticked only half of the loop bodies, so the tick budget never expired (20-30 s). Fix: a huge constant start forces a tick.
2. `jit_diff` slow unit, 10 s (`12531b1b`, `jit_diff-slow-tick-grace-phaselock.bin`): after the tick budget is exhausted the harness grants a constant 500-tick grace and raises again; a loop body of period 21 ticks (1 outer tick + 20 coroutine ticks, 501 and 21 share the factor 3) raised only inside a coroutine, which swallows the error, so the outer `ipairs` over a growing table never ended (until the watchdog). Fix: the grace is `400 + hash(count) % 211`, deterministic and equal in both runs.
3. `jit_diff` 15 s unit (`12531b1b`, `jit_diff-slow-nested-const-while.bin`) and 20 s unit (`d4f22c7d`, `jit_diff-slow-nested-repeat-insert.bin`): nested constant-bound `while`/`repeat` loops (14^k iterations; quadratic `table.insert(t, 1, x)` inside an `ipairs` over a growing table) without ticks. Fix: nested loops always tick. Residual slow units of 3-10 s remain: a compiled run with `jit.flush()` at every iteration re-records its traces each time (0.155 s compiled vs 0.007 s interpreted for 4000 iterations with the release `rnlua`; far more under ASan + debug assertions); the watchdog stops such runs and they are not compared. That is the expected cost of `jit.flush`, not a defect.
4. OOM stops (10 `oom-*` artifacts in run_source and jit_diff, 20-35 min into a process): libFuzzer's own growth. The heap report at the stop shows 150 MB live, 75% of it `InputInfo::UpdateFeatureFrequency` vectors (libFuzzer feature tables, 300 k features), plus ASan quarantine and fragmentation. Every artifact, run alone, uses 100-860 MB and finishes in 0-15 s, and the same input repeated 500 times in one process grows only by the ASan quarantine, so it is not a Lua-side leak. The 2-job runs of `run_source`/`jit_diff` therefore stop after about 1 000-2 000 s even with `-ignore_crashes=1`; they were restarted from the saved corpus.

Not done / limits of this campaign: the budget was split over nine targets, so `jit_diff` and `run_source` got about 50 min each at 22-130 exec/s under ASan; their coverage was still rising at the end (they did not plateau). `trace_ir`, `capi_calls`, `table_ops`, `string_lib`, `buffer_ops`, `lex_parse`, `undump` were flat for the last minutes. The 5.4 build was not fuzzed. `jit_diff` reaches the trace modes only through the escape-byte seeds and mutations of them. `run_source` has no oracle for the `jit` table (it checks only for crashes, leaks and GC invariants). Corpora were not merged into the repository. The full cargo test suites were not re-run: no production or test code changed (only `fuzz/`, a separate workspace; `cargo +nightly fuzz build --features trace` is the check).

## Verification A2 (2026-11-11)

Tree: `b1d97839` plus the `VA2` commits of branch `<worktree>` (V1 `65d44089`, V2c `1c1132bf`, V2d `060e57d2`, V2a/b `f6fd7336`).
Every command ran under `systemd-run --user --scope -p MemoryMax=...` (6-8 GB; Miri 12 GB for a whole shard, 4 GB per script) and a timeout, stdin on `/dev/null`. Logs: `~/.cache/va2Log/`.

| Item | Command | Result | Exceptions |
|---|---|---|---|
| V1 Miri `gen_00`, `inc_00`, `pool_00` as whole shards | `cargo +nightly miri nextest run -j 1 -p rn-std --test interp_scripts -E 'test(/^<shard>$/)'`, `MIRIFLAGS="-Zmiri-disable-isolation -Zmiri-deterministic-floats"`, cap 12 GB, timeout 90 min | all three killed by the 90-minute timeout (`SIGTERM [5397 s]`; nextest prints `0 passed, 1 failed` for the kill), peak RSS 5-7 GB (no OOM), **no UB, leak or unsupported-operation report in any log** | not a pass: a shard is 10 scripts and one of them does not finish (next row). `gen_00` ran alone first; `inc_00` and `pool_00` ran side by side (24 GB were free) |
| V1 Miri per script (the 10 scripts of shard 0, each in its own process, `INTERP_ONLY=<name>`, cap 4 GB, 25 min) | same command with `INTERP_ONLY` (`65d44089`) | **27 of 30 script runs pass** (9 of 10 scripts in each of gen, inc, pool; 75-170 s each): `arith_01_int_basic`, `arith_14_tostring_numbers`, `closures_06_recursive_local`, `err_04_nested_pcall`, `goto_03_nested_loops_break`, `meta_09_close_ordering`, `strings_01_methods`, `tables_07_table_of_tables`, `vararg_01_basic`; no UB report | `co_14_cstack_overflow.lua` (nested coroutines up to the C-stack limit, 300 dropped `wrap` closures) was cut at 25 minutes in every mode, no report before the cut: it is what makes the shards exceed 90 minutes. Not verified under Miri (native and ASan runs cover it). |
| V2 5.4 `rn-jit --features trace` suites | `RUSTFLAGS="--cfg rustynail_lua54"`, `tr_core` (`--skip mutants_are_caught_by_live_programs`, 187), `tr_policy` 49, `tr_asm` 48, `tr_loop` 27, `tr_record` 35, `tr_exit` 36, `tr_ra` 19, `tr_determinism` 2, `tr_runtime` 43, `tr_record_calls` 36, `tr_hook` 14, `tr_poll` 3, `tr_passes` 15, `tr_ir` 18, `tr_class_a_pb` 19, `tr_hashd` 5 | all pass (`tr_coro` has no 5.4 tests) | none |
| V2 5.4 tier 1 and tier 1.5 | `jit_arith`, `jit_table`, `jit_calls`, `jit_loops`, `jit_lifetime`, `jit_alloc`, `jit_stress`, `arith_diff`, `table_diff`, `emu_diff`, `emu_ops_diff`, `tr_bd`, `jit_review_{hooks,count}`, `jit_cstack`, `t15_analysis`, `t15_core_emu`, `t15_runtime`, `t15_core` 63, `t15_policy` 26, `t15_stress` 88, `rn-jit --lib` 84, `cargo test -p rn-core -p rn-std --features jit` | all pass | none |
| V2 5.4 `t15_oracle::oracle_corpus` | `--features trace,t15_oracle` | 230 programs, 139 enter a region, 0 violations | harness fix V2d |
| V2 5.4 mutants (the 5 `V54_ONLY` rows) | `TR_MUT_ONLY=atouch_skip,atouch_hoisted,forloop54_no_ctl_copy,alimit_touch,tfor54_no_ctl_copy cargo test -p rn-jit --features tr_mutants,t15_oracle --test tr_mutants -- every_registered` (5.4 cfg) | 5 registered, **5 caught**: `atouch_skip`, `atouch_hoisted` (`tr_core::mutant_probe_live_programs`), `forloop54_no_ctl_copy` (`tr_record::golden_ir_dumps`, `mutant_probe_live_programs`), `alimit_touch` (`tr_asm::hand_atouch_follows_alimit_touch` and the emulator tests), `tfor54_no_ctl_copy` (`tr_core::f3b_programs_run_on_traces`) | none |
| V2 5.4 release tests | `cargo test --release -p rustynail -p rn-cli -p rn-capi` (`ref/` linked into the worktree, so `vm_corpus` compares against the reference) | all pass (vm_corpus 9/9) | none |
| V2 `cargo xtask official --lua-version 5.4 --release` | | ours 30/30, reference 30/30; `tests/official-status-5.4.toml` timing noise reverted | none |
| V2 jit-diff 5.4 | `RUSTYNAIL_SEED=0`, seeds 1..100, `JITDIFF_TSET=tr,bs,nr,bv`, modes `off tr trdef trstorm tremu trstack ref` (`ref/54/build-seed0/lua`) | 4 x 100 seeds, **0 diffs**, 0 timeouts (`tr`: 13 slow skips of the reference column) | none |
| V2 5.5 after the production change | `cargo test -p rn-core -p rn-std --features jit` (106), `cargo test --release -p rustynail -p rn-cli` (vm_corpus 9/9 against `ref/55`), `cargo test -p rn-capi` (4/4), `rn-jit --features trace`: `tr_core` 187 (`--skip mutants_are_caught_by_live_programs --test-threads=3`), `tr_policy` 49, `tr_asm` 47, `tr_loop` 27, `tr_record` 35, `tr_exit` 36, `tr_ra` 19, `tr_determinism` 2, `tr_runtime` 43, `tr_record_calls` 37, `tr_hook` 14, `tr_poll` 3, `tr_passes` 15, `tr_ir` 18, `tr_class_a_pb` 19, `tr_hashd` 6, `tr_coro` 5, the tier-1 / 1.5 suites above, `rn-jit --lib` 84 | all pass | none |
| V3 `scripts/asan-jit.sh` (5.5, full, final tree) | `RUST_TEST_THREADS=3 TR_CORE_JOBS=2 TR_P8A_JOBS=2 scripts/asan-jit.sh ~/.cache/va2TargetAsan` | **`ASAN-JIT OK`**: official suite (JIT=always, JIT=on, default, TRACE=always, TRACE=on), `tests/vm` corpus (JIT, T15, `+shadow`, `+exitstorm=7`, TRACE modes, `+emurun`, passes off), GC stress 1, stackmove, jit-diff trace modes seeds 1..40 (0 diffs), `rn-jit --features jit` and all `tr_*` binaries (`tr_core` 187 in 909 s): no AddressSanitizer or LeakSanitizer report | the 5.4 ASan build was not run |

### Fixes and test changes

- **V2c `1c1132bf`** (real recorder bug, 5.4 only, production code). `'VM alimit 64, IR 63'` under `+verify` was not a wrong model of `#t`. The lockstep checker (and the recorder's look-ahead reads: the generic-for end test of `t[i+1]`, `lib_border` / `lib_border_exact`, the post-step element resync) read table elements through `TableRef::get_int_arr`, which performs the 5.4 `alimit_touch` side effect. The observer moved the VM's array limit: a touch of the last element after `luaH_getn` (here `rawlen(h)` after `h[i] = nil`) had lowered the limit raised it again. The same reads in a production recording moved `alimit` of tables that the interpreter would not have touched, and `#t` of a table with holes depends on `alimit` (the border). Fix: `TableRef::peek_int_arr` (the same read without the touch, identical on 5.5) for the reads that look at elements the VM has not just accessed itself. `t1i_inline_programs`, `tlen_inline_programs`, `twins_options` pass on 5.4. No new regression test: the three existing `+verify` tests fail without the fix.
- **V2d `060e57d2`** (harness). `t15_oracle` poisons the `defs \ uses` slots before an instruction and requires the instruction to overwrite them. The 5.4 effects table has the control-variable copy `a + 3` as a `def` of `FORLOOP` / `FORPREP`, which 5.4 writes only when the loop runs (the exit path and a skipped loop write nothing; the slot is dead there, so the analysis's kill is sound). The check flagged every loop exit (gen:39). The two opcodes are exempt on 5.4 (no poisoning). Not a region-analysis bug; the 5.5 effects table has the slot in `uses` as well, which is why the check never fired there.
- **V2a `f6fd7336`** (test expectations, 5.4). `nr_retf_traces_are_installed`, `nr_n3_programs` assert on 5.4 that no RETF trace is installed (inert by design) and that the output equals the knob-off run. `rawfn_programs`: `rawget` / `rawset` are not recorded as library calls on 5.4 (`CFunc` abort in `record.rs`), so only the output is compared. `ba_ops_record_their_guards`: the `next` part is 5.5 only (same reason). New `TR_CORE_VERBOSE` env var for the `tr_core` child jobs.
- **V2b `f6fd7336`** (5.4 policy expectations). `p3_fdisp_programs`: on 5.4 the callee guard is not in the entry segment of this loop's root trace (the exit log shows every exit as a body exit with a side trace, `entry false`), so no entry failure happens, the P3 rule has nothing to flag (`ncallee_heads` 0) and the loop is not given up in either setting; the test asserts `heads <= 1` and `blacklisted <= off`. I did not find out why the 5.4 recording keeps the guard out of the entry segment (5.5: `heads == 1`). `c36_cispare_programs`: the repair works on 5.4 (`ci_repaired >= 1`), but `rerecord` is 2 in both knob settings (5.5: 0 with the knob): after the repair restarted the entry account the root of `mul_small` is flushed by the exit-ratio rule (`flush Rerec (entries 0, exits 6000)`); the test asserts `on.rerecord <= off.rerecord` on 5.4. Why the 5.5 root survives the same exit ratio was not chased; outputs are equal in every mode.

### Remaining exceptions

- Miri `gen_00`, `inc_00`, `pool_00` as whole shards: not completed (90 min each, no report); 27 of 30 script runs pass individually, the three `co_14_cstack_overflow` runs were cut at 25 min.
- `c36_cispare` / `p3_fdisp` on 5.4: weaker expectations (above), the 5.4 policy difference is not explained.
- 5.4 under ASan, Miri and Tree Borrows: not run.

## lib/char under PGO: store-forwarding stall (2026-11-12)

Symptom: `bench/lib/char.lua` took 265 Mcyc in the PGO build against 177 in the plain build, with fewer instructions (800M vs 892M; IPC 3.05 vs 4.94).
Cause (not PGO layout): `string.char(a, b, c)` in a trace calls `char_core`, which assembles the bytes with three 1-byte stores into a stack buffer and
then reads them back with a wider load. `perf record` + `annotate` (`taskset` to one CPU, `RUSTYNAIL_SEED=0`): in the PGO build 91% of the cycles
sit on the instruction after `movzwl 0x4(%rsp),%esi` (LLVM merged the hash's first two byte reads of `fast_hash` into one 2-byte load over two byte stores);
in the plain build 85% sit on the masked vector load of libc's `__memcmp_evex_movbe` (`vpcmpnequb (%rdi),%ymm18{%k2}`) that compares the buffer with the
interned string. Neither load can be forwarded from the byte stores, so each stalls until the stores retire. Branch misses were equal (139k vs 137k).
PGO only changed which of the two wide loads LLVM emitted (inlining decisions), and the 2-byte merge is the worse one.
Fix: `char_core` uses the fresh variant of the intern probe (`short_core::<true>`); its 1..3 byte hash reads are volatile, and the probe's chain compare of a
fresh string of at most 8 bytes is a byte-wise volatile loop (`bytes_eq_fresh`). Result (min of 5, Mcyc / Minstr): plain 177 -> 151, PGO 265 -> 140.
The other programs of the list (m_type, os_clock, tonumber_int, knucleotide) have different causes: next section.

## The remaining PGO > plain programs of the session report (2026-11-12)

Re-measured on the build above (min of 7, `taskset` on an idle-sibling CPU, `RUSTYNAIL_SEED=0`, the same script path; Mcyc / Minstr, plain vs PGO):

| program | plain | PGO | verdict |
|---|---|---|---|
| lib/m_type | 168 / 1103 | 178 / 1084 (+5%) | real; fixed (below) |
| lib/os_clock | 116 / 318 | 121 / 331 (+4%) | real, instructions +4.1% in PGO; not fixed |
| lib/tonumber_int | 136-139 / 905 | 141 / 846 (+1.6..4.7%) | noise: the plain figure alone moves 3% between rebuilds; PGO executes 6.5% fewer instructions |
| programs/knucleotide | 1071 / 6858 | 1097 / 6300 (+2.4%) | reproducible but below 3%, PGO executes 8% fewer instructions; not located |

lib/m_type: every `math.type(i)` hashed and probed the string table for a static `"integer"` (240 instructions per call, ~36 cycles at IPC 6.6 in a
helper); PGO inlined the probe into the 18 KB `jit_tr_alloc` (3 dependent loads for the area pointer, a spill and reload of it) and ended 5% behind.
Fix: the heap owns the two result strings as fixed interned strings (`Heap::num_type_name`, like the `__metatable` name) and the recorder embeds
their addresses as constants (`lib_math_type`): no helper call. m_type 166 -> 10.5 Mcyc plain, 175 -> 10.2 PGO (instructions 1103M -> 63M / 1084M -> 63M).
**Follow-up (gate run on the merged tip): the constant was reverted to a helper call.** A constant has no collector check, but the interpreter's `math.type`
pushes its result with `check_gc` and the trace helpers keep that contract (a helper reports 0, and the trace exits, exactly when a step would be due:
`tr_class_a_pb::lib_helpers_exit_exactly_when_a_step_would_be_due`, mutant `lib_no_gc_check`); where pending debt exists (not observed in a test) the interpreter would step at that `CALL`
and the constant would step later. `TYPENAME` 8/9 is now a helper fast path (the fixed string, no hashing, `jit_alloc_ok(0)` first): plain m_type 11 Mcyc (constant,
no check) / 92 Mcyc (helper) / 170 Mcyc (before the fixed strings); instructions 63M / 609M / 1103M. **Inline guard (built after):** `asm::typename_fast` reads the heap's cells (`Heap::jit_gc_cells`: `stp`, both stress flags, `total + virt < threshold`, `total + ext <= limit`) and embeds the
result string as a constant when the collector would stay idle; a stopped collector or any state the inline check refuses runs the helper (the slow path, same answers). m_type 609M -> 196M instructions (the
constant without check was 63M; the guard is ~29 instructions per call); detectors of the mutant `lib_no_gc_check` for the inline form: `tr_core::bm_mtype_gc_matrix`. The two heap strings shift the
allocation byte counts of every program by about 70 bytes, which exposed a latent trace/interpreter difference (not caused by the strings): `jit-diff` hook
mode `count` seed 74 `tron` on 5.5 (`RUSTYNAIL_SEED=0`; fixed strings or any equal shift of the heap's initial size reproduces it, a trace differing from
the interpreter by a few instructions at a count-hook boundary in a program with `__gc` finalizers and sunk allocations); the same seed fails on 5.4 `tr`
(seed 240, also on the commit before this session's 5.4 work), so it is not new.
Instruction counts of the other 94 `bench/lib` programs are unchanged (+-0.1%, except find_cap/find_pat PGO -1.3% from the new profile); cycle moves of
4-15% in programs with identical instruction counts (tsort_cmp, m_random_f, fmt_q, sel_n) flip between rebuilds of the same source: layout, not code.

lib/os_clock: not syscall specific. A pure C function through the same path (`os.difftime` in a loop) shows the same +13 instructions per call in PGO
(302.6M vs 317.8M, +3.7% cycles); it is the generic template native-call path (`jit_call` / `pre_call_native_fast`, 6 KB in PGO against 0.9 KB plain,
everything inlined), about 270 instructions per call. For os_clock 96-98% of the samples carry no symbol (kernel entry), so perf cannot locate the 13 extra
instructions; the cycle noise of the program alone is +-5%. A real fix is a leaner call path (the queued C-call work), not a tweak here.

lib/m_type, os_clock, tonumber_int and knucleotide are all near IPC 6 (the cycles sit on helper entry loads: `th -> state -> area` pointer chasing and the
arguments just stored by the trace; the stores and loads are both 8 bytes, so unlike lib/char there is no store-forwarding mismatch).


- `c36_cispare` / `p3_fdisp` on 5.4: weaker expectations (above); see "Verification A3" for what was found.
- 5.4 under Tree Borrows: not run (5.4 ASan-JIT and the 5.4 Miri `rn-core` job were run in A3).

## Verification A3 (2026-11-12)

- **`twins_limits_and_caps` (tr_core) failure in the CI asan-jit job: not reproduced.** 30 runs of the test alone in the normal build
  (`RUST_TEST_THREADS=3 TR_CORE_JOBS=2 TR_P8A_JOBS=2 TR_CORE_TIMEOUT=600`, 8 GB cap): 30 passes, about 30 s each. 30 runs under ASan (the
  `scripts/asan-jit.sh` build and environment, same settings, run while other builds and Miri jobs loaded the machine, load average 7 to 25):
  30 passes, 140 to 250 s each; the 5.4 full `scripts/asan-jit.sh` ran `tr_core` 187/187 (900 s). Under concurrent load (4 test processes at once, 8 children, 3 rounds, normal build): 12 of 12 passed. No child timeout, crash or output difference was seen, so the one CI failure remains unexplained. The child
  diagnostics were added after that failure (`tr_core child TIMED OUT after` / `took` lines, the `<no result: status ...>` body and the
  stderr tail in the failure message), so the next occurrence will say whether it was a timeout, a signal or an output difference. The most likely
  explanation, a 120 s child timeout on a loaded shared runner (the test runs six child processes per program), is already addressed by `TR_CORE_TIMEOUT=600`
  in ci.yml; this is a guess, not a finding.
- **Miri (local, nightly, the commands of the `miri` and `miri-jit` jobs).** `cargo +nightly miri test -p rn-core --lib -- string:: heap:: tests_table tests_gc value:: alloc::`:
  5.5 and 5.4 each 48 passed, 0 failed (no UB, no leak report). `scripts/miri.sh jit` (Stacked Borrows, 5.5, `--jobs 3`): 76 tests run, 76 passed.
  Not run: `miri.sh` `jit-trace`, `interp*`, `core-it`, `compiler` suites (not part of the CI jobs), `miri-jit` on 5.4 (CI runs it on 5.5 only), Tree Borrows.
- **5.4 policy tests.** On 5.4 `p3_fdisp_programs` and `c36_cispare_programs` pass (with the weaker 5.4 expectations in the tests) and the full 5.4
  `scripts/asan-jit.sh` (`LUA_VERSION=5.4`, CI parallelism) prints `ASAN-JIT OK` (official suite, corpus, T15, trace modes, jit-diff seeds 1..40: 0 diffs,
  `rn-jit` and all `tr_*` binaries). Explanation of `p3_fdisp`: found. On 5.4 every integer-key array access records an `ATOUCH` (the `alimit_touch`
  effect, `record.rs` `array_ref`), and the recorder treats it as a store (`first_store`), so no callee guard that follows `fs[ops[i]]` may use the
  entry snapshot (TR6d `entry_ok`): the guard is an ordinary body exit with a side trace, there is no entry failure and `ncallee_heads` stays 0. This is
  by design (an entry-snapshot exit would re-execute the iteration past an effect), not a bug. Check: with the test-only mutant `atouch_skip`
  (`RUSTYNAIL_JIT_MUT=atouch_skip`, `tr_mutants` feature) the 5.4 run behaves like 5.5 (`ncallee=0`: re-records, `Identical` abort; `ncallee=1`: `heads == 1`, no re-record
  penalty). `c36_cispare`: the same mutant changes nothing, so `ATOUCH` is not the cause there. Cause (found afterwards): on 5.4 the repair ran only twice
  (`repaired 2`, 5.5: 391) because the entry check that kept failing was TR6a (stack room), not TR6b. `ensure_spare_ci` then returned `Some(0)` (the spare
  `CallInfo` nodes were there), the repair declined and the entry-failure rule flushed the root. In the test program the trace of `mul_small` needs `extent`
  31 on 5.4 (30 on 5.5: its frame plus `LUA_MINSTACK` for the inlined `math.floor`); a fresh coroutine has 40 stack slots and the call sits at `func` 8
  (5.4: one more `for` slot than 5.5, so `func` is one higher): 8 + 1 + 31 >= 40 fails, 8 + 1 + 30 passes. So it is a one-slot difference of frame layout
  and not a policy difference. The repair does not grow the stack (reallocating it inside the entry-failure helper, from the failure path of a trace, is
  outside TR1 and was not attempted); a trace that needs more room than a fresh coroutine has is still flushed and ends `Identical`/blacklisted
  (output unchanged, only slower). The test program now keeps `a` and the sum in upvalues (two registers fewer in `work`), the call sits two slots lower
  and `c36_cispare_programs` asserts `rerecord == 0` on both versions (the weaker 5.4 branch is gone).
  Outputs are equal in every mode on both versions.

## Verification A4 (2026-11-13): the open correctness items of the A3 gate run

- **jit-diff hook mode, `RUSTYNAIL_SEED=0`: 5.5 seed 74 `count` / `tron`, 5.4 seed 240 `count` and `both` / `tr` (accepted timing difference; harness fixed).**
  Evidence: the snippet `l3s6` (`__gc` finalizers on its objects) runs hooked; the count-hook event count and the line hash differ by a few events. With
  `collectgarbage("stop")` at the top all modes agree, so the cause is when the finalizers run (a count / line event that falls inside a finalizer is not delivered:
  hooks are off while a finalizer runs, as in PUC). The pacing differs from the heap size at the start of the snippet: in the reduced program
  (`collectgarbage("count")` after each loop iteration, `RUSTYNAIL_GC_STRESS=2`) the trace mode is 96 bytes lower from the first iteration on, and a program as small as
  `local function f(v) return (math.floor(v)) end; f(1); collectgarbage()` ends with 96 bytes more in use under the interpreter than with `t1inline` (tier 1 and traces:
  the inline built-in makes no real C call, so no spare `CallInfo` node is allocated and the stack does not grow by `LUA_MINSTACK`; `t1inline=0` gives equal counts; the same
  effect is `cispare`, docs/JIT_TRACE_REF.md C36). That moved GC steps and thereby finalizers, which is how two fixed heap strings (a few bytes of allocation) made seed 74 flip.
  Not a soundness bug: only `collectgarbage("count")` and GC pacing differ, both unspecified; PUC itself differs between builds. (An error at the stack limit could in
  principle be raised one call later by the inline path; not observed, same accepted class.) Fix: `tests/jitdiff/gen.lua` `run()` drains the pending finalizers and stops the
  collector for every hooked snippet (a hooked snippet runs the interpreter only, no compiled-code coverage is lost). Result: 5.5 seed 74 and 5.4 seed 240 clean,
  hook=all seeds 1..200 (5.5) and 200..400 (5.4), modes `off tr tron`, 0 diffs (see the numbers in the commit). No regression test of the harness itself.
- **5.4 t15 shadow gate vacuous (by design; exempted loudly).** `emit_region` returns `None` for 5.4 prototypes (T-5.5: regions need the 5.4 `FORLOOP` layout and
  `alimit_touch` in typed array ops, "T9b", never built): 5.4 runs show `t15 policy: regions 0`, `shadow_checked 0` (the `promoted` / `recompiled` counters only count attempts, so
  `NOREGIONS` never fired either). All `t15*` modes / corpus runs on 5.4 re-run tier 1. `scripts/jit-diff.sh` prints `NOSHADOW-5.4 ... exempt` for a 5.4 binary and still fails
  `NOSHADOW` on 5.5. Enabling needs T9b. Documented in docs/JIT_TESTING.md.
- **Loose-ends run on the tree after 86c114b (2026-11-13; details in docs/JIT_TESTING.md "Loose ends run").** Full mutant runner (registry 647, 3 shards): 5.5 638 caught / 1 survivor (`frame_side_never`), 5.4 625 / 2 (`frame_side_never`,
  `tnext_inl_array_end_skip`); both detectors were strengthened (`Stats::side_framed`; `bm_next_ends`, the 5.4 detection of the latter had been about 50% per run) and re-run caught on both versions; `lazy_mat_no_leave` stays `UNDETECTED` (above).
  jit-diff, seeds 1..300, modes `off tr tron trstorm tremu trstack trverify` (`trdef` instead of `tron` for `nr`), `RUSTYNAIL_SEED=0`: 5.4 `tr` 0 diffs (35 slow skips), `bk` 0 diffs (162 slow skips of 300: the baseline of the recursion programs is slow), `bc` 0, `br` 0;
  5.5 `nr` 0; 5.5 all hook variants `off tr tron` seeds 1..200: 0 diffs and 0 timeouts. The hook-variant timeouts (5.4 seeds 291 / 317, about 3 per 100 seeds on 5.5) were a generator bug (an iterator that never ended in every mode and in PUC), fixed in `tests/jitdiff/gen.lua`.
- **5.4 mutant survivors (runner `TR_MUT_ONLY=...`, 5.4 cfg, base 3fc4d7a plus the test changes).**
  * `cofuse_*` (7): the five `tr_coro` detectors were `cfg(not(rustynail_lua54))` (their expected files are the 5.5 reference's). co_11 / co_14 / co_15 print the same on `ref/54`;
    co_12 / co_13 differ, so `co_12_errors_status.expected54` and `co_13_close_tbc_hooks.expected54` (from `ref/54/build/lua`) were added and the five tests run on both versions.
    All seven caught on 5.4 now.
  * `retf_*`: 12 of the 23 survive on 5.4 (the detectors `nr_retf_traces_are_installed` / `nr_n3_programs` assert RETF traces, which 5.4 never installs); the other 11 are caught
    by unit tests. The 12 are in `V55_ONLY` with a comment.
  * `lazy_mat_no_leave`: survives on 5.5 AND 5.4 (also at the base commit; it is not a 5.4 item). A trap emitted at the skipped completion shows that `bk_obs3` (new, `tests/lazyci/bk_obs3.lua`:
    an exit inside an inlined callee of a native recursion, CallInfo nodes scrambled with tail-called frames and other constants before each run) and `r2_rec` execute the stub with lazy frames
    above the root, yet nothing they print depends on the fields the completion writes. `bk_obs3` stays as coverage (see below: detected since the verifier check).
    Re-investigated with a temporary instrumented build: at the skipped site `callstatus` and `trap` of the lazy frames are already correct (the lazy push stores them), `top` and `kcache` are
    stale; poisoning the completion with a wrong `callstatus` is caught by `bk_obs3`, poisoning `top`, `kcache` (zeroed constants) or `trap` alone is not caught by any `bk_lazy_programs` job, including the
    new `bk_obs4` (table fields with constant string keys after each return).     **Now detected (both versions).** The previous detectors could not see it because the stale `top` / `kcache` belong to the frame the inlined callee returns to (the innermost lazy frame, 290-300 of the stub's
    entries per `bk_lazy_programs` run have exactly that one stale frame, `badk=badtop=1`), and every program-visible read after the return (`return r`, the parent's constants) happens in a frame that is complete or does not read
    a constant; the poisoning experiments that were tried changed no output. What IS observable is the state itself: the interpreter's invariant for a Lua frame in the `thread.ci` chain is
    `top = func + 1 + maxstacksize` and `kcache = proto.k`. `Heap::verify()` (`RUSTYNAIL_GC_VERIFY=1`, after every collector step) now checks both for every Lua frame of every thread (`crates/rn-core/src/gc/mod.rs`, thread arm
    of `verify_refs`); `tests/lazyci/bk_obs5.lua` (= `bk_obs3` with `collectgarbage("step", 0)` inside the inlined callee, i.e. between the exit and the next leave) runs under it in `bk_lazy_programs` (4 jobs). The unmutated build passes; with the
    mutant the child aborts on the assertion. (The stress levels of `RUSTYNAIL_GC_STRESS` never reached the inline stub in the jobs tried, so `bk_obs5` uses explicit steps.) Without the verifier the `top` half is a latent memory hazard
    rather than an observable one: a collector cycle inside the callee computes the stack shrink from the `ci->top` of the chain, and a stale small `top` of the resumed frame could let the stack shrink below that frame's registers.
    The `UNDETECTED` list is gone (the mechanism was removed with its last entry).
  * `smi_black_skip`: was caught on 5.5 (`a1_setmt_old`) and survived on 5.4. Investigated: no collector bug and no masked barrier. Counting the calls of the barrier's slow path in the unmutated
    `a1_setmt_old` under GC stress 2 shows that the program never stores a white metatable into a black table during a mark phase on 5.4 (inc: 48 calls, all in the sweep phase, where the barrier is only
    an optimisation; gen: none, the metatables created by `pre` are old after the hundreds of per-safepoint young collections before `apply` runs), while on 5.5 there are 1716 mark-phase calls. So the
    mutant was reached (black table, white metatable) but harmless there, which is also why the verifier said nothing. A deterministic program (`tr_core::a1_setmt_black` = `tests/vm/gc_17`, tests
    `setmt_black_barrier_programs`: generational, and incremental with one-unit steps) creates the interleaving on both versions: the unmutated build passes it (5.5 and 5.4, verify, exit storms, stress 1 and 2), the
    mutant fails it on both. The `UNDETECTED` entry is gone.

## Verification A5 (2026-11-14): sanitizer, Miri, fuzz, PGO and 5.4 jit-diff pass on `9ef182b` (plus `b30e2eb`)

Tree: main `9ef182b` (Bundles L/M/N, CP1/CP2, lazyci ON, C70-C72, pattern-cache lazy TLS, table spare capacity) plus one test-bookkeeping commit (`b30e2eb`, below); no production code changed.
All commands under `systemd-run --user --scope -p MemoryMax=8G -p MemorySwapMax=0` with a timeout and stdin `/dev/null`, one heavy job at a time, scratch target directories (deleted afterwards).

| Step | Command | Result |
|---|---|---|
| 1 ASan 5.5 | `scripts/asan.sh <dir>` | `ASAN OK` (official suite through rnlua and lua.c, 15 C API sections, sample C module) |
| 1 ASan 5.4 | `LUA_VERSION=5.4 scripts/asan.sh <dir>` | `ASAN OK` |
| 2 Miri (5.5, stacked borrows) | `scripts/miri.sh --jobs 4 core-lib core-it jit jit-trace` | `core-lib` 105/105 (table growth, heap, GC), `core-it` (`table_diff`) pass, `jit` 76/76; `jit-trace` 140/142: the 2 failures were the mutant-registry bookkeeping tests, not Miri findings (see below); no UB, no leak report |
| 2 Miri, rn-std | `cargo miri test -p rn-std --lib -- pattern::patc::tests::cache_is_per_thread_and_lazy` | pass |
| 3 Fuzz (300 s each, `--features trace`, ASan, `-rss_limit_mb=2500 -timeout=30`, seeds from `make_seeds.sh` + `make_jit_seeds.sh`) | `cargo +nightly fuzz run --target x86_64-unknown-linux-gnu --features trace <t>` | `lex_parse` 1.59 M runs, `undump` 3.67 M, `run_source` 240 k, `string_lib` 436 k, `table_ops` 740 k, `capi_calls` 87 k: all exit 0, no artifact |
| 4 PGO release builds | `scripts/release-build.sh --out <dir>` and `--lua54` | both build (about 105 s each on this machine, 181 / 179 training runs, 0 failed); `strings -a rnlua rnluac \| grep -c -E "/home/\|<user>\|<host>"` = 0 for both series; `rnlua --version` shows `JIT: on`; hello script prints; official suite through the stripped PGO binary: 5.5 32 files and 5.4 31 files (`all.lua`, `heavy.lua` excluded), 0 failures |
| 5 5.4 jit-diff `bk` | `RUSTYNAIL_SEED=0 JITDIFF_TSET=bk`, 5.4 PGO binary | see below |

- **`b30e2eb` (real, test-side)**: `tr::mutants::tests::registry_is_the_frozen_list` expected 649 names (the registry has 650 since `ctl_alias_no_guard`, C71) and `tr_mutants::table_covers_the_registry_exactly_once` found the `TABLE` rows out of registry order (`ctl_alias_no_guard` after `bhoist_step_any`; `recci_lazy_stale` before `retf_lazy_caller_ok`). Both failed natively on main as well. Count and row order fixed; both pass under Miri.
- **jit-diff `bk`, 5.4, seeds 1..300**: the 162 "slow skips" of the earlier sweep are all `trstack` (stackmove makes deep recursion quadratic: `SLOWSKIP` exists only for stack modes). Modes `off tr tron trstorm tremu trverify` (lockstep on, `TMO=120`): 300 seeds, 0 diffs, 0 timeouts, 0 skips (about 2 minutes). `off trstack` with `TMO=100` (300 s per stack run), seeds 1..121 before the run was stopped for time: 61 compared, 0 diffs; 60 still timed out at 300 s (the recursion and stack-overflow templates); seeds 122..300 not run in `trstack`. Seeds 82 and 92 (known base diff) fall into the stack timeouts here and are covered by the non-stack modes only.
- **Not run**: Miri `interp` (the per-script `INTERP_ONLY` runs of `tables_18` / `tables_19` did not finish in 25 minutes under Miri; same limit as in "Verification A2"), Miri 5.4, `asan-jit.sh`, fuzz targets `jit_diff`, `trace_ir`, `buffer_ops`, the 5.4 fuzz build, `cargo test` suites.

## 205BN: PGO front-end regression of the interpreter-heavy programs (2026-12-06)

Symptom: programs with few or no installed traces (template_engine, containers_lru_heap, fmt_q, ...) were 3-6% slower in cycles
in the PGO build of main a40875cd than in the 12-05d build (631f25fd) at equal instructions, with +20-30% ops from the x86 decoder,
+12-20% op-cache misses and +8-13% L1i misses. Rebuilt both with symbols (`scripts/pgo-build.sh`, nice, cpus 5-7, unstripped
`pgo/release/rnlua`): the old rebuild reproduces the old cycles (template_engine 1.006 vs the cached binary), the new rebuild the
regression (template_engine +4%, containers_lru_heap +2%, fmt_q +4%; msgpack_pure and json_roundtrip are noise, only their counters move).

### Layout diff (`nm -S -n`, same toolchain, same text window; lld 23.1.1 links)

| function | old 631f25fd (addr, size, addr mod 64) | new 38352f78 |
|---|---|---|
| `run_mode::<false>` hot part | 0xde730, 0xde5b (57 KB), 48 | 0xe8e70, 0x10579 (67 KB), 48 |
| `run_mode::<false>` second copy (rn_std instance) | 0x1ae570, 0x7988 | 0x2213a0, 0x7aa5 |
| `str_gsub` | 0xc29c0, 0x74d2, 0 | 0xcc530, 0x72b6, 48 |
| `gmatch_aux` | 0xd36e0, 0x18a9, 32 | 0xd57c0, 0x1b9f, 0 |
| `MatchState::cm` / `m` | 0xaf240 f5f, 0 / 0x13b4f0 110b, 48 | 0xb06b0 f5f, 48 / 0x1400d0 1349, 16 |
| `str_format` | one function, 0x7e79 | stub (0x13) + `format_at` 0xad86 (44 KB) |
| `.text` | 0x4a99b3 | 0x493323 (smaller) |

No source line of `vm_unsafe.rs` or the string library changed: the hot part of the interpreter loop grew by 10 KB (67 KB hot) because
of the inlining decisions after 182AQ (`#[inline(always)]` pool pops/pushes in `alloc.rs`/`table.rs`) and the profile; `format_at` is
`str_format` outlined with a different shape. `perf record`: template_engine 30% run_mode, 17% str_gsub, 9% gmatch_aux, 8% cm (both
builds); msgpack_pure gains 3.5% more in `sweepgen`. Relinking the same profile (`-Cprofile-use` of the new build, unchanged flags)
reproduces the binary bit for bit: the link is deterministic, all variation between PGO builds comes from the training profile.

### fmt_q (E4)
The `%q` quoting loop (`addquoted`, inlined into `format_at`) is the same source in both builds, but in the new build it kept the
output `Vec`'s length in a stack slot (load, increment, store per byte: a store-forwarding chain) where the old build kept it in a
register; instructions +0.5%, cycles +3.7%, backend dispatch stalls +21%. Fix: `addquoted` is `#[inline(never)]` and copies plain
runs with one `extend_from_slice`: fmt_q -9% cycles (-14% instructions), output verified identical (3000 random strings vs the old
implementation).

### Experiments (cycles ratio vs the OLD build, median of 3 pads (26/40/81), min of 15, cpu 4, `setarch -R`; `scripts/bn-measure.py`)

| build | template_engine | containers_lru_heap | fmt_q | median of 10 | worst | verdict |
|---|---|---|---|---|---|---|
| new (current main) | 1.04 | 1.02-1.03 | 1.03 | 1.003 | 1.044 | baseline |
| E1a `PGO_REPEAT=2` | 1.034 | 1.006 | 1.026 | 1.0045 | 1.034 | no effect |
| E1b `PGO_INTERP=1` (JIT-off pass of real/lib/train/apps) | 1.044 | 1.037 | 1.067 | 1.016 | 1.067 | worse (instructions +1..+5%) |
| E2 symbol ordering only (relink of the new profile) | 1.015 | 1.013 | 1.041 | 1.014 | 1.041 | helps template_engine ~3% |
| E3a `-align-all-nofallthru-blocks=5` | 1.043 | 1.024 | 1.036 | 1.021 | 1.043 | no gain, .text +22% |
| E3b `-align-all-functions=6` | 1.026 | 1.017 | 1.041 | 1.014 | 1.041 | no gain |
| c1 = E2 + `addquoted` fix (fresh PGO build) | 1.000 | 1.017-1.023 | 0.943 | 0.9995 | 1.023 | ships |
| c2 = c1 + `inline` instead of `inline(always)` on pool_pop2/free_small | 1.021 | 1.011 | 0.962 | 0.994 | 1.045 | no gain, `run_mode` size unchanged |
| dist (release-build.sh, stripped; final rerun) | 1.005 | 1.010 | 0.931 | 1.004 | 1.025 | |

Final proof (dist vs new, 3 pads, min of 15): 10 programs median 0.990 / geomean 0.984 (template_engine 0.960, fmt_q 0.910,
containers 0.991, worst find_cap 1.019); the 25 interpreter-heavy suite programs median 0.9994, worst load_small 1.035, gsub_tbl 1.021;
whole suite (223, one pad, min of 5): instructions geomean 0.9996, cycles geomean 0.9977.

### What ships
* `scripts/pgo.sh`: hot-function symbol ordering of the final link (lld `--symbol-ordering-file`), opt-in since 210BS (`PGO_SYMORDER=1`).
  `scripts/symorder-patterns.txt` (committed, demangled regexes, hottest first) is resolved by `scripts/gen-symorder.py` against the
  instrumented binary of the same build (same v0 mangled names as the final binary; names that do not exist are ignored). The file is
  not embedded in the binary; `release-build.sh` privacy check passes. The plain (non-PGO) build is unchanged.
* `addquoted` out of line.
* Training knobs `PGO_CORPUS=1`, `PGO_INTERP=1` (default off, measured: no gain). Not shipped: alignment flags, `PGO_REPEAT=2`.
* To regenerate after the hot set changes: edit `symorder-patterns.txt` from `perf record -e cycles:u` of the interpreter-heavy programs.

### Caveats
* The machine was loaded by other builders: the canary (`/usr/bin/luajit bench/awfy/richards.lua`, min of 5, cycles:u) read 39.98M
  (22:55), 35.30M (23:04) and 45.14M (23:22): drift of +28% over the final run, so every number above is soft. Identical binaries
  (`new` as both columns of different runs) differ by up to 3% on short programs (lib/load_small, table_hash, prototype_objects are
  bimodal with the pad), and msgpack_pure/json_roundtrip moved +-4% between runs. The strict ship rule (no program above +2% on 3-pad
  medians) is not met by load_small (+3.5%) and gsub_tbl (+2.1%) in the final rerun; both are within the observed run-to-run noise
  and their instruction counts are unchanged.
* The decoder/op-cache signature of the interpreter-heavy programs persists in every variant (decoder ops +20-30% vs old): it follows
  the 10 KB larger hot part of `run_mode`, which no layout or training knob removed. Shrinking it needs source-level inlining changes
  of the 182AQ table pool paths; `c2` (plain `inline`) did not change the size.

## 210BS: symbol ordering, lib/lower and lib/setmt (2026-12-07)

Task: bin-f (main 47bfb6b9, PGO, symbol ordering on) vs bin-e (a40875cd, no ordering): lib/lower +8..12%, lib/setmt +5..14%, several
single-pad movers, at equal instructions.

### 1. Does the ordering cause it? No
Same-profile A/B pairs (one PGO training, `scripts/pgo.sh` with `PGO_SYMORDER=0`, then the final link repeated with and without
`--symbol-ordering-file`; stripped; cpu 4, `setarch -R`, interleaved, 3 pads, min of 11; ratios vs bin-e, geomean over the programs):

| profile | ordering off | ordering on | notes |
|---|---|---|---|
| P0 (14 programs) | 0.986 (worst 1.016) | 0.987 (worst 1.021) | lower 1.016 / 0.995, setmt 0.987 / 0.986: no regression in either |
| P2 (19 programs, + the 5 other 205BN programs) | 1.0025 | 1.0002 | lower 1.20 / 1.13 in both (see 2) |
| P3 (19 programs) | 0.975 (worst 1.042) | 0.980 (worst 1.050) | on has four programs above +3% |

bin-f itself, in the same runs: lower 1.20..1.40, setmt 1.04..1.05, tonumber_bad 1.03, mustache 1.02, load_small 1.03: it does not reproduce
in the rebuilds (setmt 0.99..1.01 everywhere). The ordering is neutral to slightly negative in all three pairs; json/msgpack/fmt_q
recoveries come from the profile/`addquoted`, not from the ordering. Consequence: `PGO_SYMORDER` is now opt-in (default 0).

### 2. Mechanism
* `lib/lower` (and `upper`): the hot spot (60-70% of the cycles) is the `caseid` scan of `str_lower` / the trace helper
  `jit_tr_libd_strfn`: `s.iter().any(is_ascii_uppercase)`, a 5-instruction byte loop (`movzbl; add; inc; cmp; jae`) of 23 bytes that,
  depending on where the link puts it, straddles a 64-byte line (bin-f: 0x11ff70..0x11ff89, bin-e: 0xc1a50..0xc1a69 inside one line;
  fresh rebuild: 0xc1670..0xc1689 straddling, +20%). Per-iteration cost of such a loop is a function of the decoder/op-cache lines it
  touches, so equal instructions, +20..40% cycles. It is an `iter().any` in two places (rn-std and the JIT's own copy), so every PGO
  link rolled the dice twice.
* `lib/setmt`: 62-70% of the cycles are one instruction of JIT code; the rest is `sweepgen`'s free path (`mov %rcx,0(%r13)` after a
  cache-missing load of the dead object); byte-identical code in bin-e and bin-f. Not reproducible in rebuilds: heap/cache placement noise,
  nothing to fix in the code.
* `run_mode::<false>` hot part: 67.9 KB (0x10594) in the rebuilds; the `#[inline(always)]` allocator dispatchers (`AllocImpl::*`) expanded the
  custom-allocator (`dyn Allocator`) arm at every table/string alloc and free site. Outlining them (`#[cold] #[inline(never)]`
  `dyn_*` helpers in alloc.rs) gives 65.2 KB (0xfe9d, -2.7 KB). Source attribution of the bytes of the 67.9 KB (debug line table):
  vm_unsafe.rs 16.7 KB, state.rs 5.8, call.rs 5.1, table.rs 5.1, alloc.rs 4.1 (pool paths), number.rs 3.7. bin-a was not rebuilt with
  symbols, so the +10 KB of 205BN is not attributed beyond that.

### 3. Fix (shipped)
* `rn_std::strfast::any_in_range::<LO, HI>`: first-byte test inline, then SWAR words (8 bytes per step, early exit, zero-padded tail) out of line;
  used by `str_lower`, `str_upper` and the JIT helper `caseid_identity`. Unit test against the byte-wise version for every byte value, every length < 20
  and position. lib/lower instructions -36%, cycles -13..-15% vs bin-e; `upper` unchanged after the first-byte fast path (without it +27% instructions; with the
  out-of-line first-byte test +4%).
* `AllocImpl` custom-allocator arms cold and out of line (run_mode -2.7 KB; instructions equal).
* `PGO_SYMORDER` default off; `symorder-patterns.txt` / `gen-symorder.py` stay as opt-in tooling.
* `addquoted` (205BN) stays.

### Final measurement
Shipped candidate = `scripts/release-build.sh` output (stripped, PGO, ordering off, the fixes above; its privacy/smoke checks pass) vs bin-e (cpu 4,
`setarch -R`, interleaved, canary `/usr/bin/luajit bench/awfy/richards.lua` min of 5 cycles:u before/after the batches: 35.40M / 35.47M / 35.46M, drift
below 0.2%):
* 23 programs (the 14 of the task + load_small, table_hash, prototype_objects, gsub_tbl, find_cap, upper, oop_mixins, wordfreq, gc_churn), 3 pads,
  min of 15: median 0.9976, geomean 0.9786; lower 0.847 (instructions 0.639), tonumber_bad 0.815, fmt_q 0.906, lru_cache 0.970, json_roundtrip 0.974,
  msgpack_pure 0.975; worst table_hash 1.028 (equal instructions, bimodal with the profile/pad: 0.986 in the previous build, 1.059 in another), oop_mixins 1.018,
  gc_churn 1.012, gsub_tbl 1.010, upper 1.010; setmt 1.003, template_engine 0.992, tsort_cmp 0.996.
* whole suite (223 programs, one pad, min of 5): instructions geomean 0.9978, cycles geomean 0.9984, median 1.0001; the 25 interpreter-heavy
  programs (smallest JIT-off/JIT-on cycles ratio of bin-e): median 1.0001, geomean 0.9983. Single-pad outliers (gc_churn 1.057, it_pairs_hash 1.048,
  str_lt 1.039) have equal instructions and are within the bimodal layout noise seen for the identical-code programs above.

### Caveats
* The strict "no program above +2%" rule is missed by table_hash (+2.8%, 3-pad median, equal instructions) in the shipped build; it is a layout
  lottery program (0.986 / 1.059 / 1.028 in three builds of the same code).
* Every PGO training gives a different layout, so single-build results of identical-code programs move by +-3%; the A/B pairs of section 1 isolate
  the link order only.
* The measured binary's `any_in_range` is the final source; an earlier build used `chunks_exact` instead of `as_chunks` (same code).

## 217BZ: does the PGO training set under-exercise array growth? (2026-12-07)

*Experiment branch `jit-gap217bz` (not merged; archived in ~/bn-out/archive-unmerged-2026-12-07b.bundle). The `PGO_GROWTH` knob and the synthetic growth programs are not on main; the result was negative: the hypothesis (PGO training under-covers array growth) is refuted.*

Question: with 215BX (`grow_append` / `set_int_dummy` / `rehash_append`), the gain of the PGO build is diluted (suite instructions 0.9981 vs
0.9934 for the plain build; storage 0.933 vs 0.839, diff_levenshtein 0.860 vs 0.821, bigint_rsa 0.958 vs 0.890). Hypothesis: the
training set barely runs the growth paths, so LLVM treats the new fast path as cold.

### Training set (scripts/train.sh)
Every program of bench/{awfy,apps,programs,lib,jit-trace,real} (173 programs, JIT default), bench/train/*.lua, the GC-heavy ones again with
`RUSTYNAIL_GC_MODE=inc`, bench/micro, tests/vm, 17 official-suite files; one pass (`PGO_REPEAT=1`), `RUSTYNAIL_SEED=0`, 181 counted runs.
`awfy/storage` (twice: JIT default and `GC_MODE=inc`), `lib/tinsert_*`, `awfy/json`, `awfy/havlak`, `apps/events` ARE in the training set;
diff_levenshtein, bigint_rsa, regex_nfa, sudoku_solver, bignum_arith, parser_combinator and the rest of bench/corpus, corpus2/dev,
corpus2/heldout (50 of the 223 suite programs) are NOT (opt-in `PGO_CORPUS=1`, 205BN).

### 1. Profile counts (V0 = current training; `llvm-profdata merge --text` of `pgo-data/merged.profdata`; IR-level, pre-inlining counters)
| function | V0 hot block count (max block) | V1 (+synthetic) | V2 (+synthetic +6 corpus) |
|---|---|---|---|
| `table::set_int_dummy` | 7.8M (39.6M) | 14.5M (94.6M) | 30.1M (131.4M) |
| `table::grow_append_nk` (calls) | 6.5M | 14.8M | 16.4M |
| `table::newkey` (max block) | 50.6M | 50.6M | 50.6M |
| `table::resizearray` (max block) | 11.1M | 20.1M | 29.2M |
| `jit_tr_tset` (entries) | 14.2M | 21.9M | 46.3M |
| `run_mode::<false>` (entries) | 77.4M | | |

Reference: 99% of all counted block executions lie in blocks with count >= 63,914 (the LLVM "hot" cutoff); the hottest block in the profile is
134.7M (`sweepgen`). The growth blocks (6-40M) lie at the 60-75% quantile: HOT, not cold. (The entry counter of `grow_append_nk` /
`set_int_dummy`, 4273 / 5803, is a cold-path counter: the spanning-tree instrumentation does not put counter 0 at the entry.)
**Hypothesis refuted**: the growth functions are matched by the profile and hot in V0, and storage / tinsert_* are in the training set. The
dilution is arithmetic: PGO had already removed part of what 215BX removes (inlining and layout of the old path), so the same source change saves
24M instructions on storage in the PGO build against 74M in the plain build, and PGO storage (339.3M) is already 12% BELOW plain (385.4M);
there is no plain-build gap to recover.

### 2. Variants (instructions:u, `RUSTYNAIL_SEED=0`, pad 26, min of 3, all 223 programs; `scripts/ins-all.py`)
V0 = current training rebuilt in this session, V1 = + `PGO_GROWTH=1` (bench/train/growth/{append_loops,build_shapes,small_seqs}.lua, each with the
JIT on and off: 6 more runs), V2 = + `PGO_GROWTH=2` (V1 + diff_levenshtein, bigint_rsa, regex_nfa, sudoku_solver, bignum_arith, parser_combinator).
V0 reproduces bin-h (the 07c PGO build): instructions equal to 0.01% on every program (the training is deterministic).

| ratio vs V0 | all 223 | not in V0's training (50) | not in V2's training (44) | the 6 programs V2 added |
|---|---|---|---|---|
| bin-h (07c) | 0.9999 | 0.9997 | 0.9996 | 1.0000 |
| V1 | 0.9993 | 0.9976 | 0.9982 | 0.9936 |
| V2 | 0.9999 | 0.9981 | 0.9988 | 0.9931 |
| plain build (bin-h p55) | 1.0684 | 1.0711 | 1.0733 | 1.0551 |

The honest measure is column 3 (programs in neither V0's nor V2's training): V1 -0.18%, V2 -0.12%, noise level. Per program, M instructions
V0 / V1 / V2 / plain: storage 339.3 / 338.0 / 348.6 (+2.7%) / 385.4; diff_levenshtein 1619.8 / 1574.0 / 1534.8 / 1643.0; bigint_rsa 3993.2 / 3977.3 /
4051.0 (+1.4%) / 4343.0; tinsert_append 720.1 / 720.2 / 728.6 / 751.8; regex_nfa 3373.0 / 3356.6 / 3394.6 / 3587.3; awfy/json 279.6 / 279.1 / 280.1 /
300.0; havlak 329.1 / 330.3 / 332.3 / 368.4. Best: V1 diff_levenshtein 0.972, V2 0.947 (in V2's training: not honest). Worst: V1 fmt_g 1.025, V2 storage 1.027.

### 3. Cycles (`scripts/bn-measure.py`, cpu 4, `setarch -R`, pads 26/40/81, min of 15, 35 programs: the 10 growth targets, 14 others, 11 controls;
canary luajit richards 35.011M before / 35.026M after, drift 0.04%)
| pair | geomean (35) | median | worst | growth-10 geomean |
|---|---|---|---|---|
| bin-h vs V0 (same profile, different link: the layout-lottery floor) | 0.9985 | 1.0000 | 1.009 (best template_engine 0.967) | 0.998 |
| V1 vs V0 | 0.9951 | 1.0003 | fmt_q 1.040, tinsert_append 1.013 | 0.994 |

V1 movers: diff_levenshtein 0.958, astar_jumper 0.946 (instructions 0.973), tinsert_front 0.979, classic_vector 0.978, template_engine 0.977;
storage 1.005, tinsert_append 1.013, fmt_q 1.040 (instructions +1.2%). V2 was not measured in cycles (it fails the instruction criteria).

### Verdict: not shipped
* hypothesis refuted (growth is hot in the shipped profile);
* storage stays at 338-349M (V0 339.3M): the "half of the plain gap" target (~326M, or the 350M figure of the brief, which V0 already meets) is not
  improved by V1 and V2 gets storage +2.7% and bigint_rsa +1.4% worse;
* V1 gives -0.18% instructions on programs outside the training and -0.5% cycles geomean, but fmt_q +4.0% (floor: 0.9%) and tinsert_append +1.3%
  (a growth target) violate the no-regression rule.
`train.sh` default is unchanged (`PGO_GROWTH` is an opt-in knob, default 0; the synthetic programs live in `bench/train/growth/`, outside the
`bench/train/*.lua` glob); the plain build and `release-build.sh` are untouched (privacy check and smoke run of the stripped V0 binary pass).

### Caveats
* Overfitting: V2 trains on 6 programs of the evaluation suite, its gain on those (diff_levenshtein -5%) is not evidence; only the "not in
  training" columns count.
* Same-source rebuilds of one profile differ in link layout (bin-h vs V0: 0.9985 geomean, up to 3.3% on template_engine), so single-program cycle
  moves below ~1% (up to 3% on lottery programs) are not claims; every training change reshuffles layout again.
* Instruction counts are the deterministic criterion; the cycles run covers 35 of 223 programs.
