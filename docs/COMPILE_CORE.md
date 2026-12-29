# Compile-core learnings and constraints

Permanent reference for anyone who starts a new trace-compile core, or any other compile-cost work, in rustynail. Written 2026-12-07
(branch `jit-gap218ca`, base main fb135b82; section 9 and 12 status updated by 219CB). It collects what was tried from November to December 2026, what it measured and why it
failed or shipped, so that nobody repeats it. Section 11 scopes the formation-pinned A/B harness and reports the census and prototype
behind the verdict. The same results, in short, are in docs/JIT_TRACE.md section 218CA.

**Conventions.** Section ids (`195BD`, `146A.1`, ...) point to docs/JIT_TRACE.md unless another file is named. Sections 138P-148N
exist only on the archived branches (see section 10.6). **[M]** measured, **[D]** derived from measured numbers by the stated
arithmetic, **[E]** estimate, **[U]** stated in an older brief or note but not found in the repository. Instruction counts are
`instructions:u` with `RUSTYNAIL_SEED=0` and `setarch -R`; they are deterministic to about 0.003 % run to run. Cycle numbers follow the
protocol of section 6.

---

## 1. Purpose and state of play

**State (main fb135b82, clean pass session-2026-12-07c, commit 9d8b9c0a) [M].**
- Lua 5.5 PGO build against LuaJIT 2.1: geomean **0.711x** LuaJIT cycles over 219 programs, faster on 147. Plain build 0.768x.
  Recomputed from `bench/results/session-2026-12-07c/fast_all.json` (min cycles, pgo vs lj): 0.7108, 147/219.
- Worst ratios: cd 1.54, raytrace 1.50, type_entry 1.43, towers 1.39, fmt_s 1.39, type_entry_stable 1.33, astar_jumper 1.33,
  game_loop 1.25. richards 1.23, havlak 1.04, deltablue 0.75 (faster than LuaJIT despite 29 % compile).

**Where the remaining gap is [M] (195BD, `bench/results/compile-phase0-v3/`).** On the compile-bound programs, compile is a large share
of a short run. Compile here means the recorder plus the trace pipeline; tier 1 is extra.

| program | compile % of run cycles (TSC, min of 12) | compile % of run instructions [D] |
|---|---|---|
| raytrace | 33.7 | ~27 (rec 22.7 M + pipeline 23.8 M of ~174 M) |
| deltablue | 28.9 | ~22 (49.5 / 227) |
| cd | 27.3 | ~22 (95.3 / 427) |
| game_loop | 22.0 | ~9 (10.6 / 121.5) |
| richards | 20.4 | ~15 (19.0 / 131) |
| fmt_s | 18.6 | ~4 (0.6 / 13.7) |
| towers | 15.2 | ~8 (10.2 / 135) |
| havlak | 12.8 | ~11 (39.1 / 369) |
| all 223 | median 0.8, p90 6.2, max 33.7 | |

Run totals in the [D] column are the 2026-12-07 base binary (`jit-knobs`, this branch); the compile parts come from 195BD. Both carry the
~40-instruction cost of each phase-counter read, so they are approximate.

The cycle share is larger than the instruction share on every program, by 1.2x (havlak) to 4x (fmt_s). Compile code is cold: L1i
misses, branch-predictor misses, low IPC (116.0.1, 116.5: 75 % of raytrace's branch mispredicts are in the trace compiler). The
"IPC 1.7-1.9 vs 3.0, 12-16x mispredicts" figures of the brief were not found in a document **[U]**; the direction is documented.

**Per unit [M] (195BD, LuaJIT comparison in project memory 2026-12-02 and 134C).** We compile less IR than LuaJIT: cd has 266 installed
traces against LuaJIT's 564 completed (STUDY_FORMATION: 238 vs 572). Each unit costs 2.5-8x more:
- Recorder: ~3.2 K instructions per recorded step (fit `21.4 K + 3225/step`).
- Pipeline: `43.6 K + 1275/IR + 474/snapshot entry + 3002/exit` per installed trace.
- LuaJIT, whole compile per IR on the cmicro kernels: 927 (dot) to 1435 (voxel). Ours at the time of 134C: 6150-8295.

**The decisive open question this document answers.** A new compile core (cheaper recorder, LuaJIT-shaped back end) is the one large
lever left. The previous one (v3) failed on whole programs, and the explanation at the time was "it changed which traces formed".

Section 11 measures that claim:
- Trace sets are stable under compile-only perturbations: 1-3 of 223 programs change.
- They are moderately sensitive to anything that moves allocation or GC timing: 6-27 %.
- v3's losses (+46 % to +123 % instructions) are 10-20x larger than any formation lottery measured (worst ±6 % instructions, ±8 %
  cycles). **v3 did not fail on formation noise.** It failed on exits, frames, coverage and allocation (section 2.1).
- A start-decision replay cannot pin formation.

---

## 2. Timeline of compile-core efforts

### 2.1 v3: a LuaJIT-architecture core (2026-12-02 .. 12-04; 126V, 134C-148N; branches `jit-gap138p` .. `jit-gap148n`, `integ150`)

**Precursors on main.**
- 126V `v2`: a second recorder in shadow at 2000-2600 instructions per step against 4050. Identical recordings on only 5/136 (cd).
  The back end was never started.
- 134C: cmicro unit benchmark, `scripts/cmicro.sh`. Measured 6-8x LuaJIT per IR. ra2 gave -25 % per unit but only -0.7..-1 % on whole
  programs.
- 135C: the loop pass as one copy.
- 136Q: quiet steps; the LuaJIT snapshot policy `snappol` (dot trace: 25 -> 16 snapshots, compile per IR -8 %) lost on whole programs
  through formation and exits.
- 136X: flat allocation records and lazy exits (`EXIT3`, `stubn`): exits + stubs + hash + install 48.6 K -> 15.5 K per dot trace
  (LuaJIT ~1.6 K). Shipped via integ139.

**v3 design (138P; knob `RUSTYNAIL_JIT_V3=1`, default off; `crates/rn-jit/src/tr3/`).** LuaJIT's structures one for one:
- 8-byte IR in a biased-ref array.
- Fold as a jump table on the opcode.
- LuaJIT's CSE and store-chain forwarding.
- Flat snapshots: a 12-byte header plus packed u32 entries, written-slot bitset, LuaJIT's merge rule.
- Recorder: reads types from the live stack, with no interpreter-state model and no lockstep.
- Back end: one backward pass, registers on demand, one stub per snapshot, exits restored by interpretation (`Snaps::from_v3`).
- Hot-path rules: fixed arenas, no `Vec` growth, no `HashMap`, no closures.
- Not-yet-implemented (NYI) bytecodes fall back to the old recorder: first with no penalty (144D.2), later refusing the head for v3 for
  good (145D.4).
- v3 was armed only for heads the old recorder classified as generic roots (141C).

**Evaluation and results [M].**

| stage | per IR in isolation (cmicro) | whole programs, knob off -> on (instructions) |
|---|---|---|
| 138P (shadow: no loop pass, no install) | dot 444, arith 468 (old 6006 / 5184; LuaJIT 927 / 952) | raytrace: 0 of 30 root recordings closed |
| 140I (installed) | dot 981, arith 1338, voxel 1465 | spectral_norm +231 %, matmul +187 % (every exit through the handler) |
| 141L (loop pass, inline stubs) | | matmul -21.9 %, spectral_norm -14.3 %: v3 **code** on simple loops beat the old core (21-22 vs 26-27 instr/iter) |
| 143I | dot 983, hit 860, voxel 1042, arith 1067 | raytrace +96.8 %, cd +72.4 %, richards +218 %, heapsort +125 %, queens +88 % |
| 144E (frameful inline stubs) | | raytrace +67 %, cd +66 %; **cycles** raytrace +35.7 %, cd +35.1 % |
| 145D | | raytrace +123 %, cd +110.6 %, stream_closures +104.7 % |
| 146A (frame cells, topstub) | | raytrace +55.6 %, cd +45.9 %; raytrace R=1 +38.5 %, **R=40 +74.9 %** |
| 147S (inline TNEW, sinking on v3 IR) | | raytrace R=40 +166 %, cd +88 % (147S is based on 145D, without frame cells) |
| 148N (branch only, never merged) | | cd +41 %, fib +197 %, permute +370 %, towers +127 % |

Coverage never reached its 80 % target. v3 installed raytrace 4 of 6 and cd 10 of 22 of the old core's root heads (148N, `scripts/v3-heads.py`).

**Why it lost (the sections' own attributions) [M].**
1. **Not compile cost.** Compile plus record went DOWN (146A.1: raytrace 55.9 -> 43.1 M, cd 103.2 -> 91.9 M). The steady state lost
   more than round 1 (R=40 +74.9 % / +166 % / +84.7 %).
2. **Exits and frames.** Frameful exits of v3 traces never got side traces (`ExitMeta::frame_cells` false), so every pass rebuilt the
   frame and ran the rest in tier 1. The excess was in tier 1 (146A.1): raytrace +118 of +143 M, cd +161 of +199 M, richards +61 of +72 M.
   Before that, about 50 % of richards ran in the Rust exit handler (143I). Exits below lazy-aware old parents always went through the
   handler.
3. **Allocation.** There was no sinking until 147S: cd +96 M allocation (145D.5), and `NEWTABLE` became `h_tnew` + `h_newref` per field.
4. **Missing old-core protocol.** Lazy frames and regions, E1 unrolling and E2 identity folding, frame cells, topstub,
   recursion probes and continuation heads, dynunroll policies, typesides, LeaveFrame/InnerLoop penalty bookkeeping, resink/sinkphi.
5. **Formation shifts caused by v3's own decisions, not by a lottery:**
   - heapsort +125 %: a v3 NYI fallback with no penalty moved the old recorder's attempt by one iteration onto break iterations, and the
     head was blacklisted.
   - queens: a refused `Identical` re-record led to a blacklist.
   - havlak: `PURGETNEW` cost +12.4 M.
   - stream_closures: one bug fix moved it by 1376 M (148N).
6. **Correctness holes never root-caused.** `ARGSLOT` under GC stress 2 (145D.6) and `VPOP` gave wrong output (148N.3).
7. **Process.** There was no early whole-program go/no-go gate. Per-component wins of 1-4 % piled up while integration ate the compile
   savings (project memory "v3 outcome"). The user stopped it on 2026-12-04.

**Unverified claims from older briefs [U].**
- "raytrace compile +35 %": the only matching number is the 144E whole-program **cycles** figure (+35.7 %).
- "cd exit materialise +52 M": not found. The nearest figures are 146A.1 materialise -24 M and 147S.3 +10 M (50 k sunk frameful exits).
- "parity when restricted to heads that install": not found. `exp-v3-only` (0323f2fc) adds `RUSTYNAIL_JIT_V3_ONLY` allowlists but
  committed no numbers.

### 2.2 The back-end rewrite that became the fused pass (87, 112, 113C/D, 114C/D, 115C/D; integ117, 2026-11-27 .. 12-02)

- **87 (`asmfuse`, S3, 2026-11-27).** The fused backward allocate + emit pass (`tr/fuse.rs`). Coverage was extended by `fusecov` (91, 103).
  It shipped as the default back end. This is the "merged ra+asm pass". Later briefs (S2', S1b, S4) proposed it again without knowing
  it already existed.
- **112 (`jit-gap112`, the "mandatory back-end rewrite" of feedback-backend-rewrite) [M].**
  - Budget: under 2000 pipeline instructions per IR, compile share under 15 %.
  - Result on cd: pipeline -5.1 % (79.1 M), 6040 -> 5730 per IR; whole run -0.89 % instructions. raytrace -0.43 %, other programs
    -0.1..-0.5 %. Machine code identical.
  - The compile share of cycles did not change within the noise.
  - The budget was not reached; 112.4 lists what blocks it.
- **113C (front half).** Forwarding and load CSE moved into the recorder and the side forwarding pass was deleted: cd front 20.33 -> 9.56 M,
  run -3.4 %. Sinking as IR marks was blocked by the snapshot interface the back end reads (113C.4).
- **113D/114D/115D (`be2`, direct encoding).** Back end per IR on cd 3511 -> 3183 (-9.3 %), in stages W/A/X/S/R. The flat profile
  persists: the cost is spread over per-op work.
- **114C (recorder).** 4697 -> 4008 per bytecode (-14.5 %). The goal of under 2000 was **not reached** (114C.4).
- **115C (pipeline middle, tier 1, per-recording).** cd compile 127.9 -> 125.9 M (24.9 -> 24.6 % of the run). Left over: deferred
  stubs (10.2 M), the tier-1 encoder, persistent per-trace data.
- **117 (integration).** On raytrace and cd: about 18-20 % fewer instructions, cycles about -12 % / -18 % (project memory "v3 outcome").
  **Lesson:** layer-by-layer rewrites give 7-28 % per component and a few percent per program. They cannot remove a 4-8x per-unit
  factor (luajit-compile-comparison memory). Skipping optional passes (`TRACE_OPT -sink,-loop,-fwd,-cse,-fold,-abc`) did not reduce
  raytrace compile (89 vs 88 Mcyc): the cost is in the mandatory machinery.

### 2.3 The 2026-12 compile-cost attack (192BA .. 217BZ)

All of these were measured with the clean tooling of 192BA-195BD. Most were byte-identical by construction or by proof.

| section | what | result [M] | verdict |
|---|---|---|---|
| 192BA / 194BC / 195BD | manifest, cost log, cold/warm, cost model | the model of section 4; two contaminations found (compilerep in the timer, manifest hashing in `install`) | tooling shipped (jit-knobs) |
| 193BB | tier-1 compile through the direct encoder (`benc::emit_program`), peephole skip, getenv once | tier-1 compile -19..-23 %, code bytes identical; whole programs geomean -0.095 %, best deltablue -1.33 % | shipped |
| 196BE | why `front` is superlinear on big roots | not a scan: the loop pass builds the peel up to 4 times (`nidx`/`ivreduce2` retries); one build is 1.8-2.1 K instr per source IR | docs |
| 197BF | `peelshare` (shared pre-roll, identical by construction), `peelabort` (early stop) | peelshare ON; peelabort ON after the user accepted the >64-PHI corner (verify mode `peelabort=2`) | shipped |
| 198BG | S1 (facts walk fused), `jit-codecmp.py` | -14..-19 instr per IR of the whole pipeline (stop line 30); S2' (<15/IR) and S1b (<30/IR) not built | S1 shipped |
| 199BH | recorder redesign, byte-identical | the best case of all IR-preserving changes is ~15 % of the recorder = 0.6-1.5 % of a program; recfast bits 1/4: -0.6 % rec_step | kill criterion unreachable |
| 200BI | lean emitters `fastemit` (EQ/NE/FLOAD/SLOAD/...) | -96 instr/IR on cd (-2.3 % pipeline); whole programs geomean -0.012 %, best richards -0.385 % | shipped (byte-identical); stage B (exit_map) stopped |
| 201BJ | `nfroot`: guard-free second entry for native-frame roots | towers kill criterion (-2 %) not met; stages 1-2 on | partly shipped |
| 202BK | root cause of the 191AZ fence | room check of a replaying side trace | docs |
| 203BL | `exitmap` stage B | cd -4, raytrace -12, richards +2, game_loop +6 instr/IR (bar -60) | built OFF |
| 204BM | specialised recorder handlers (recfast 8/32) | recorder -0.7..-2.3 % per step (bar -10 %) | shipped as recfast 40 |
| 206BO | forwarding index, CSE hash, snapshot-from-last (recfast 64/128/256) | A+B -0.3 .. **+4.4 %** (B worse everywhere); geomean 1.00000-1.00029 | built OFF |
| 207BP | recfast bits 1/2/4 removed | bits 1 and 4 were UNSOUND (gate: `aba_reused_callinfo...`, `dep_hooks_abort_with_dep_freed`) | removed |
| 208BQ | frame witness for native returns (towers) | unsound ceiling -0.95 % of towers (bar -0.8 % with all others within ±0.3 %) | not built |
| 209BR / 212BU | lean `TNEW` emitter | emit per TNEW -53..-65 %; whole programs best raytrace -0.088 % | shipped (fastemit 255) |
| 211BT | per-table partial replay across side traces | ceiling 0.37 % of cd (multi-table share 0.016 %), raytrace 0 | not built |
| 188AW | cheaper deferred stubs (shared stub, handler restore) | lazystub 2.0 % of cd; best case 0.4-0.6 % of cd; 230 distinct shapes in 446 stubs | not built |
| 189AX | lazy tier-1 cold paths | 90.9 % of cold bytes never run, but the saving is <1 % (best 1.4 % richards incl. lowering) | not built |
| 164W, 190AY | nested-loop entry, lazy second entry | no piece reaches the bar / not buildable for towers | not built |
| 205BN, 210BS | PGO layout regressions, symbol ordering | layout lottery; `PGO_SYMORDER` default 0 | tooling |
| 213BV / 214BW / 216BY | pairs-order relaxation, capacity-only arrays, relaxed sizing | ≤0.6 %; +0.22 %; -0.80 % but formation regressions (dijkstra +4.6 %, wordfreq +2.9 %) and json RSS +25 % | not shipped |
| 215BX | closed-form append growth | -0.666 % suite instructions (JIT on), storage -13 % | shipped |
| 217BZ | PGO training coverage of growth paths | hypothesis refuted: PGO had already cut the old path; the smaller gain is arithmetic | not shipped (RELEASE.md) |

**What the attack shows.** Every byte-identical or IR-identical cut lands at 0.01-1.5 % of a program. The pipeline per IR is a flat sum of
per-op generic frames (198BG.4: FLOAD costs 775 instructions to emit one load; EQ costs 1261). The recorder is 66 % handler logic plus
emission whose structure is the IR it must produce (199BH.1). The remaining factor needs a different design of the per-op work, not
fewer passes: "a visit costs 5-8 instructions per IR; the cost is the work per instruction, not the number of visits" (198BG).

---

## 3. Do-not-repeat table

| idea | where tried | result [M] | why it failed | revisit only if |
|---|---|---|---|---|
| side-trace deferral by count (`sidedefer=N`) | 160R | e.g. N=300: raytrace -10.3 % instr / -3.3 % cyc; fannkuch +22 %, richards +11.4 % cyc, expr_lang +18 % | a count rule cannot tell a cold exit from a slow-heating hot one; cycle gain < instruction gain everywhere | a continuation-cost measure exists (instructions run in the interpreter after the exit) |
| side-trace deferral by rate (`siderate`) | 175AJ (branch) | geomean within ±0.25 % at every setting; 9-27 programs > +1 % (bigint_rsa +13 %) | any deferral reshuffles which traces form; results non-monotonic in the knob | same as above |
| predict FnShort and skip recordings (`doomed=12`) | 169AC | raytrace -4.64 % instr but **+4.4 % cycles**, deltablue +3.8 % | a skipped sample moves every later trigger: the final trace set differs | never as a timeline-changing skip; `doomed=1` (shipped, -2.3 % raytrace) is the safe slice |
| retry policy `innerretry=0` | 169AC | raytrace +0.72, havlak +9.2, storage +10.5 % | needed re-records disappear | no |
| a priori blacklist of failed heads | STUDY_FORMATION 3 | -1..-10 % on 6 programs, **+22 % lua_lexer** | a blacklisted head was needed later | a predictor with a lua_lexer-proof guard |
| tier-1 skip / defer / lazy cold paths | 115C.2, 132F.2, 189AX | <1 % (best 1.4 % richards) | tier 1 is 3-5.5 % of a compile-bound program; it is the exit landing zone | tier 1 becomes >10 % of a target |
| shared exit stubs / handler-side restore | 188AW, `stubn` sweep | ≤0.4 % of cd; `stubn` 2 -> 255 = cd +5.3 % | the stubs that get built are hot; a stub embeds ~10 per-site addresses | a template-with-relocations design for the whole exit protocol (part of a new back end) |
| snapshot merging (LuaJIT `needsnap` / merge rule) | 120A.2 `snapmerge`, 136Q.3 `snappol` | dot 25 -> 16 snapshots, compile -8 %/IR, whole programs lose | our exits are expensive and fewer snapshots move exit counts, so formation changes | exits are cheap (LuaJIT-style restore by interpretation) AND exit counting is identical across code shapes (136X.2) |
| recorder handler redesign, IR-identical | 199BH, 204BM, 206BO | -0.6 % (bits 1/4), -0.7..-2.3 % (bits 8/32), -0.3..+4.4 % (indexes) | guard path ~600 instr + first snapshot ~900 instr per step are the real cost; indexes cost more to maintain than the 2.5-hop walks they replace | the IR to produce is different (a v3-style recorder) |
| forwarding index / CSE hash in the recorder | 206BO (A/B), 196BE (loop pass) | B worse +2.6..3.9 %; loop pass -2.2 % at best | walks are short (2.5 hops); maintenance costs as much as the walks | no |
| snapshot capture redesign (delta log, one-pass slot merge) | 199BH.4 (`recfast=2`), 113C.4 | cd -0.14 %, raytrace **+0.7 %** per step | every later pass reads snapshots as contiguous maps, so a delta log must be materialised again; insert/shift of 1-3 entries is cheaper than interleaved branches | snapshot readers (ra/fuse/asm/exit) change in the same project |
| fewer back-end passes: S2' (Direct::link), S1b (exit facts), S4 | 198BG.3 | ceilings <15 and <30 instr/IR | pass count is not the cost; the fused pass already exists (87) | no |
| `exit_map` rewrite (S5 stage B) | 200BI, 203BL | -4 instr/IR on cd (bar -60) | the map work moves, it does not shrink | snapshots share entry ranges by construction |
| fast emitters per op | 200BI, 209BR, 212BU | -96 instr/IR cd; whole programs ≤0.39 % | per-op generic frame removed for the top ops only | — (done) |
| per-op table-driven emitters / literal byte templates | 200BI.5 | not possible as byte templates (registers, disp8/32 forms, pool addresses per site) | | — |
| ra bookkeeping rewrite | 2026-12-07 analyst (memory "END STATE") | ~23 % of ra proper = ~0.75 % of cd | decisions, not bookkeeping, dominate | no |
| asm fixed cost (22.5 K per trace, stub emission) | 195BD.2, 188AW | half of the 43.6 K intercept | stub volume is per exit; shared stubs ceiling 0.4 % | a new exit protocol |
| install / place_code | 194BC (wrong 20-25 %), 195BD | 2-4 % of the pipeline | it was manifest hashing inside the window | no |
| compile arena / allocator swap | C19, STUDY_FORMATION | jemalloc/tcmalloc 1.001/1.005; tcmalloc slower | | no |
| allocation sinking beyond the current | 111A, 120A, 211BT | we already remove 47-54 % of real bytes (120A); per-table replay ceiling 0.016 % | | a new IR with sinking as marks (113C.4 blocker) |
| frame witness / guard-free entries for recursion | 201BJ, 208BQ, 190AY | towers -0.95 % unsound ceiling | towers' 106/108 rec sites are returns into continuation roots | no |
| link ABI as framed | memory (no-go list) | no-go | | |
| nfroot stage 3 | 201BJ | stage 2 missed the -2 % bar | | |
| loop-peel retries | 196BE, 197BF | peelshare/peelabort shipped | — (done) | |
| background / concurrent compile | C18 (JIT_PARKED), user decision 2026-12-03 | 0 % on `cycles:u` (it counts all threads); breaks `RUSTYNAIL_SEED=0` determinism | | wall time becomes the metric |
| BOLT on PGO, `x86-64-v3`, symbol ordering | C31, 205BN, 210BS | 0.999; no gain; layout lottery | | |
| PGO training broadening | 217BZ | refuted (training already covers growth: `set_int_dummy` 7.8 M, `newkey` 50.6 M) | | |
| GC nursery change on 5.4 | JIT_PARKED C71 | concat_op_str -20 % but queens +28 %, tremove_pop +22 % | GC schedule moves the trace-formation lottery | formation becomes independent of collector timing |
| relaxed array sizing | 213BV, 216BY | -0.80 % suite, dijkstra +4.6 %, wordfreq +2.9 %, json RSS +25 % | the size change reshuffles which iteration is recorded (formation) | a trace-side change makes recorded append shape independent of spare room |
| second mid-tier JIT (Maglev-style, "J4F") | JIT_PARKED index | NO-GO | an infinitely fast interpreter gains 11.7 % (INTERP_STUDY) | |
| interpreter rewrite / threaded dispatch | C32 | NO-GO | | |
| v3 core as built | 138P-148N | +46..+123 % instructions on whole programs | section 2.1 | section 12 |
| shadow back end (one-pass allocate+emit, LuaJIT-style `r`/`s` exit map), result dropped | **219CB** | 0.29-0.33 of the shipped back end per IR on the five compile-bound programs | n/a: not a failure; do not repeat step 1, build step 2 | — |
| shadow back end installed with per-trace fallback (hybrid: shadow body + shipped entry / stubs) | **220CC** | trace sets change in 13 of 96 programs (limit 3); 22 programs > +2 % instructions (loops 1.3-3.2x); coverage 13 % of traces, 3 % on cd; 83 % of asm + x86 cost is the protocol part | the body is a minor part of a small trace's back end; the shadow's loop lacks `cloop` / budget hoist / the first-iteration forms; frames, lazy regions, native push/return and helper ops were never ported | a protocol part that is cheap (templates with relocations) AND frame / helper emitters in the shadow; do not repeat a body-only install |
| formation replay by start decisions | **218CA** | does not pin: pinned runs lose more base traces than unpinned ones (raytrace +99 % pinned vs +3.7 % drifting) | section 11 | never at this level |

---

## 4. The measured cost model

**Pipeline shares, instructions, 223 programs, clean (195BD.1) [M]:** front 14.6 %, ra 41.3 %, asm 23.4 %, x86 3.5 %, exits 4.0 %,
install 3.8 %, other 9.6 %. The recorder is 47.9 % of recorder + pipeline (1237 M recorder against 1343 M pipeline). In cycles (TSC):
front 15.6, ra 36.2, asm 25.6, x86 2.9, exits 4.5, install 4.0, other 11.2; recorder 39.4 % of the two.

**Fits (instructions, installed traces, 195BD.2) [M].**

| set | n | intercept | per IR | per snapshot entry | per exit | R² |
|---|---|---|---|---|---|---|
| all | 6722 | 43.6 K ± 2.1 K | 1275 ± 58 | 474 ± 14 | 3002 ± 243 | 0.82 |
| root | 1191 | 53.4 K ± 10.8 K | 5134 ± 293 | 408 ± 39 | -4285 (collinear) | 0.77 |
| side | 5531 | 36.7 K ± 0.5 K | 1437 ± 14 | 354 ± 5 | 2227 ± 69 | 0.98 |

- Recorder: `21.4 K + 3225/step` (root 37.2 K + 3081, side 12.8 K + 3403). The fixed cost per recording includes `rec.close` (26 K).
- Fixed part of the 43.6 K intercept: asm 22.5 K (mostly stub emission), install 6.2 K, other 6.6 K, front 3.3 K, x86 2.4 K,
  res_env 2.4 K, exits 1.0 K.
- A 14-IR trace (38 % of all traces) costs ~72 K instructions, 60 % of it fixed.
- Cycles: `28.6 K + 197*ir + 42*snapents + 1131*exits` (R² 0.52, noisy). The fixed part is 48 % of a mean trace's ticks.

**Volume vs rate vs fixed [M].**
- `ra` is linear: 1.4-1.7 K per IR over 50x in size.
- `asm` and `install` per IR fall with size (fixed parts).
- `front` is superlinear only on big roots (root front per IR 1535 -> 2618; log-log slope 1.18), caused by repeated peel builds (196BE).
- 67 % of the pipeline cost sits in traces of 25-199 IR. cd: the roots of 200-799 IR are 75 % of the root pipeline. raytrace: traces of
  200-399 IR are 53.8 % of its cost.

**Per-step recorder anatomy (cd, 199BH.1) [M].**
- Quiet-step shell ~470 instructions (15 %); loud steps +0.27 K averaged; `step_tail` 237.
- Handlers 2125 per step (66 %), of which:
  - snapshots: 900 per snapshot, 0.4 per step;
  - IR emission ~450;
  - slot map ~150;
  - handler logic ~1.1 K.
- GETFIELD: 3.0 K per call (`hash_get` 2735, including the step's first snapshot and the `HLOAD` guard 860). SELF 8.5-10.9 K.

**Per-op back end (198BG.4, cd, probes included) [M].** Process + emit per op:

| op | process + emit (instructions) |
|---|---|
| EQ | 544 + 717 |
| FLOAD | 375 + 400 |
| SLOAD | 360 + 534 |
| HLOAD | 1036 + 964 |
| FCMP | 1098 + 944 |
| HREFK+HLOAD (pair emit) | 1517 |
| TNEW (raytrace emit) | 8286 (before 209BR) |

Guards are 44 % of process + emit. `exit_map` at the last guard of a snapshot costs 868-928.

**Cold vs warm [M].**
- Running the back end again on the same inputs right away is 2.72x faster (3.44x over 223 programs; `compilerep`, 192BA). This is an
  **upper bound**: the repeat replays an identical branch history, so the predictors memorise it (194BC).
- Minor faults are 2.2 per pipeline, a few percent of a trace's time (192BA.3).
- Top-down attribution of raytrace and cd against LuaJIT (116.0.1, PGO): retiring 21-23 % of the gap, FE latency 28-33 %,
  FE bandwidth 27-40 %. L1i fills per kcyc: raytrace 126.7 vs 13.1, cd 85.0 vs 40.4.

**Against LuaJIT per trace [M]** (project memory 2026-12-02, built LuaJIT with symbols):
- cd: ~440 K per trace vs ~113 K (~4x).
- raytrace: ~1.5 M per trace vs ~176 K (~8.5x).
- LuaJIT's own compile share: cd 20.7 % of instructions (cycles 24.7 %), raytrace 4.4 % (10.8 %).
- raytrace steady state is at parity: R=40 891 M vs 795 M cycles, with fewer instructions. Its whole gap is first-round compile.
- STUDY_FORMATION:
  - per successful side trace 216-957 kcyc vs LuaJIT 34-122;
  - per root 340-3600 vs 34-322;
  - the warm-up is 72-81 % compile.

**Ceilings [D].** If a component's cost went to zero, the whole-program cycle gain is about its share of compile cycles times the
compile share. cd: recorder 36.6 % of compile cycles x 27.3 % = 10 %; pipeline 17.3 %; back end (ra+asm+x86+exits+install, 70.5 % of the
pipeline ticks) 12.2 %. raytrace: recorder 13.9 %, pipeline 19.9 %, back end (62.2 % of pipeline ticks) 12.3 %. These are ceilings, not estimates. Cycles shrink
more than instructions only if the cold-code effect scales with volume (it does on these programs: section 1 table).

---

## 5. Formation sensitivity

**What a formation decision is.**
- Root: a head counter fires (`TrConfig::hot_loop` 256 back-edges, scaled by the work gate `wgate`), `cache::hot` decides, `begin_recording_at`
  plus `driver_start` arm the recorder.
- Side: an exit reaches `hot_exit` (16) and `exit_hot_policy` decides (family cap `maxside` 16, `polyside`/`heatside` grants, `innerside`,
  frame kinds), then `begin_side_recording_ex` plus `driver_start_side`.
- The outcome of the recording: closed, or aborted with a reason. Reasons with penalties: `MAX_ABORTS` 6, `doomed`, `second`, `fretry`,
  `sretry`, probes.
- Then the pipeline's outcome (installed or failed) and the policy state it updates.
- Limits that end a recording: `MAX_INS` 4000 (ir.rs; **not 1000 as one brief said**), side IR budget `sideins` 1100 (186AU; 1000
  before), `MAX_SNAPS` 500, root snapshot cap `snapwaste` 250 (160R), `MAX_PATH` 8000 steps, `MAX_EXTENT` 200 slots.

**Determinism [M] (192BA.2, 218CA).**
- Formation is deterministic in work units: `clock_reads=0` on all 223 programs; `wgate` (`WGATE_PROCESS` 30000) replaced the TSC `warm`
  gate.
- Same binary twice: 223/223 identical.
- `RUSTYNAIL_PAD` 3000 / 60000: 0 changes (192BA on 7 programs; 218CA on all 223).
- A busy loop on the same cpu: 0 changes.
- The one address-dependent program is corpus/astar_jumper: `pairs` over a table keyed by tables; ±2 % instructions run to run without
  `setarch -R`.

**What changes formation [M] (census, section 11.2):**
- Anything that moves the **Lua heap's byte count or the GC schedule**:
  - script path length (+119 characters: 37 of 223 programs);
  - the string-hash seed (22);
  - side-trace sinking (13);
  - GC mode (59).
- History: argument length (116.1, fixed by `argfix`, but see contradiction 1 in section 13), `Proto` +1 word (118.7: stream_closures
  -6.7 %, havlak -6.9 %, raytrace ±7 %), the 5.4 nursery size (C71: queens +28 %), table sizing (216BY), stack size (havlak: a pre-grown
  stack forms 354.65 M vs 389 M, 122B).
- Mechanism (116.1, 122B, C71): the collector schedule decides at which execution an exit first reaches its hot count and which iteration a
  recording sees. The channels found and closed in 122B: poll exits of deferred steps, in-trace resume, stack/CallInfo shrink at the atomic
  phase (keeproom), closures held by traces dying, shape ids after `clearkey`. Path length still moves 37 programs, so channels remain.
- **Any change in which recordings run or when exits get sides** (160R, 175AJ, 169AC, 180AO: "the trace set depends on the order the
  exits turn hot"; the same binary measured towers +4.0 % and +1.75 %).
- Code-shape-only changes perturb little [M]: fastemit, peelshare, recfast, lazystub, peelabort, compilerep and snaplive change 1-2
  programs (astar_jumper plus stream_closures for snaplive), and sideins=1000 changes 3. Exit counting must be identical across code
  shapes: before 136X's one-counting-rule fix, `stubn=16` changed six trace sets.

**Formation-sensitive programs [M].** 62 programs change their set under at least one of {path, seed, sinkside=1, GC mode}.
- Under 3 or more: expr_lang, lru_cache, cd, json, expr_compiler, lua_parser, particles_physics, real_dis_arm, text_adventure,
  real_dis_mips, real_dis_ppc, scheme_interp, stream_closures, astar_jumper, msgpack_pure, mustache_lustache, parser_combinator,
  penlight_mix, serpent_ser, testrunner_luaunit.
- Under the path change alone this includes the compile-bound **cd, raytrace and havlak**.
- Known from earlier work: sudoku, parser_combinator (213BV), wordfreq and dijkstra (216BY), bigint_rsa (175AJ), queens and tremove_pop
  (C71), bounce and list (C36), havlak and stream_closures (116, 118, 122B).

**Size of the lottery [M] (path +119 chars, same binary).**

| | instructions | cycles |
|---|---|---|
| stream_closures | -6.2 % | -8.3 % |
| parser_combinator | +5.1 % | +2.3..3.2 % |
| json | +3.6 % | +2.4..3.1 % |
| raytrace | **+3.7 %** | **-3.9 %** |
| lua_parser | +3.3 % | +2.9..3.5 % |
| havlak | -2.5 % | -5.2 % |

- Geomean over the 37 changed programs: 0.9991 (instructions). 13 moved by more than 1 %, 5 by more than 3 %.
- On the 186 programs whose set stayed equal, 1 moved by more than 1 %.
- **raytrace moves its instructions and its cycles in opposite directions** under a pure formation change.
- Implication: a candidate whose gain on a formation-sensitive program is under ~5 % instructions or ~8 % cycles cannot be judged on
  that program by one whole-program number.

---

## 6. Measurement traps and protocol

**Traps (each one burned at least one data set).**
1. **Instrumentation inside timed windows.** `compilerep=K` repeats ran inside the pipeline timer (192BA, superseded by 194BC). The
   manifest's hashing ran inside the install window, which made `install` look like 20-25 % of the pipeline; it is 2-4 % (194BC,
   superseded by 195BD). Cost data must come from `RUSTYNAIL_JIT_COSTLOG` + `RUSTYNAIL_JIT_PHASECTR=1` with `manifest=0 compilerep=0`
   (`jit-costfit.py` refuses anything else).
2. **Layout lottery in cycles.** Single-pad cycle ratios on short or trace-free programs flip sign with `RUSTYNAIL_PAD` (4K aliasing).
   PGO rebuilds move ±1-3 % (template_engine -3.3 % on a pure relink, 217BZ). Use `instructions:u` first, cycles as the median over 3 or
   more pad lengths, and the 218CA formation flags (section 5) before attributing a cycle move to code.
3. **Formation lottery.** See section 5. Instructions and cycles can move in opposite directions (169AC doomed=12: -4.64 % instructions /
   +4.4 % cycles; raytrace path change: +3.7 % / -3.9 %).
4. **PGO arithmetic.** PGO already cut part of each old path, so a change's gain is smaller in the PGO build than in the plain build. This is
   arithmetic, not training coverage (217BZ refuted the coverage hypothesis: 215BX storage 74 M saved plain vs 24 M PGO).
5. **Quiet machine.** A pass is valid only with LuaJIT canary drift under 1 % (`/usr/bin/luajit bench/awfy/richards.lua`) and no other
   jobs. cpu 12 is cpu 4's SMT sibling. The 06c pass was discarded (3 builders running).
6. **Identity across binaries.** `jit-manifest.py compare --exact` fails across different binaries: heap layout moves `movabs` immediates,
   `[r15-disp32]` cell offsets and truncated pointers. Use `scripts/jit-codecmp.py` (masked objdump), and validate it on a deliberate change
   first (198BG.1).
7. **Trace identity by creation number.** `jit-manifest.py compare` keys traces by `no`, so one extra aborted recording makes every later
   trace "differ". For formation questions use `scripts/jit-formation-census.py`, which keys by head and parent chain (218CA).
8. **Check mode is not proof.** recfast bits 1 and 4 passed check mode and a 223-program manifest but were unsound (207BP). Run the FULL
   trace suites (gate-light) with the new default ON before trusting evidence from bench programs.
9. **TSC ticks are not cycles.** STUDY_FORMATION measured 2.52 core cycles per tick; 194BC says "about 0.5 core cycle". The two
   contradict (section 13); convert only with a fresh measurement.
10. **/tmp is a 16 GB tmpfs.** Parallel gates and scratch fill it and dump-file tests fail with 0-byte files. Build inside the worktree
    and delete scratch.
11. **Cold vs warm repeats overstate.** `compilerep` repeats are an upper bound on the cache effect (predictor memory).

**Protocol that worked.** `perf stat -e instructions:u` with `RUSTYNAIL_SEED=0`, `setarch -R`, stdin `/dev/null`, under
`systemd-run ... MemoryMax=8G timeout`, one pinned cpu per worker. Instructions are deterministic, so one run is enough. Cycles: cpu 4
with cpu 12 idle, `setarch -R`, interleaved A/B, min of 15 or more, 3 pads, canary before and after.

---

## 7. Constraints a new core must satisfy

1. **Exact Lua semantics, differential tests** against reference Lua 5.4 and 5.5: vm_corpus, jit-diff seeds, the official suites through
   `rnlua` and through the C API (`cargo test -p rn-capi`).
2. **Both builds:** 5.5 and 5.4 (`cfg(rustynail_lua54)`). The 5.4 recorder differs (C63, C71).
3. **Mutant registry** (`tr/mutants.rs`, 1282 frozen names, `scripts/gate-mutant-map.tsv`). Every mutant must be caught by the trace
   suites; a new core brings its own mutants for every guard, exit and allocation rule.
4. **Gates:** `scripts/gate-light.sh` per change (fmt, mutant map, clippy 5.5/5.4, core, trace suites 5.5/5.4, vm_corpus, jit-diff 1-50,
   the mutant group). gate-heavy is not used (user decision 2026-12-03).
5. **Proof tooling:** byte-identical where claimed (`jit-codecmp.py`, `scripts/t1-identity.sh`), manifests for trace sets, the cost log
   for costs.
6. **Data model:** 16-byte TValues; non-moving GC; raw pointers to cells, counters and prototypes embedded in trace code; the C API
   (`librn_capi.a`) sees the same objects. There is no moving or compacting collector, so V8-style object layouts are not available.
7. **`pairs` order** is not required by the manual (manual.html 8219/8654). The project matches the reference order by choice
   (`table_diff.rs`, PLAN.md:136). Census (213BV): 223/223 bench programs and the official suites are order-independent; about 12 vm
   layout tests plus table_diff depend on it. Relaxing it buys ≤0.6 %.
8. **Tier 1 is the exit landing zone.** Every exit lands at a tier-1 label (`landing_cached`, `label_kind`). A new core must keep that
   contract or replace it everywhere.
9. **The exit protocol in full:**
   - lazy frames and regions (BUNDLE-K, 124B.1);
   - frame cells (S1);
   - deferred stubs (`lazystub`, `stubn` with one counting rule, 136X.2);
   - sunk-table replay (`resink`, `sinkside=4`);
   - direct links (`dj`, 187AV);
   - carry links (`regcarry`);
   - native push/return of recursion families (`rec_link_cell`, `nfroot`).
   v3 lost mostly here (section 2.1).
10. **Determinism:** no clock in policy (`clock_reads=0`), `RUSTYNAIL_SEED=0` reproducible, formation independent of compile cost.
11. **Memory safety rules** of CLAUDE.md (caps, timeouts, no allocations above ~100 MB in tests).

---

## 8. What other JITs teach

**V8 / node (measured here, `bench/js/RESULTS.md`, `bench/results/session-m/js_vs_node.md`) [M].**
- Default sizes: ours/node geomean 0.79 cycles over 33 programs (we win).
- 20x workloads (17 programs): ours/node 2.54; node is 2.4-8x faster on allocation- and method-heavy programs, where we are already level
  with LuaJIT.
- V8's lead is object layout (in-object fields, hidden-class transitions), a moving generational GC and scale. All are mostly unavailable
  under section 7.6/7.7.
- V8's tiering (Ignition -> Sparkplug -> Maglev -> TurboFan) compiles concurrently. `cycles:u` counts all threads, so concurrency does not
  reduce this metric (C18).

**LuaJIT (measured here) [M].**
- The gap is compile cost per unit (section 4). The steady state is at parity on raytrace.
- LuaJIT's structures that matter (read from source, project memory 2026-12-03):
  - no per-exit data at compile time: `snap_restoreval` reads the register/spill stored in the IR;
  - one pass over a snapshot's entries in `asm_snap_alloc`;
  - snapshots only when `needsnap`, merged when no guard was emitted since: the dot trace has 4 snapshots against our 12, and 573 B of
    code against our 2063 B;
  - one shared exit stub per snapshot.
- v3 reproduced these structures and reached LuaJIT's per-IR cost in isolation. It lost on integration with our exit protocol (section 2.1).

**Background, not measured here [E]:**
- **PyPy** (meta-tracing): bridges correspond to our side traces; trace limits and abort/blacklist bookkeeping are equivalent. Its warm-up
  is also slow.
- **SpiderMonkey Warp:** builds MIR from the baseline tier's inline-cache stubs (CacheIR), i.e. feedback-built IR. Our tier-1 inline caches
  (`t1ic`, 121D) carry part of that information.
- **JSC:** a four-tier design where the baseline JIT plays our tier 1's role.
- Code caches (V8 code cache, persistent JIT caches) change start-up, not the steady state. They would cut compile cost to near zero on
  repeated runs of the same script, but the benchmark protocol runs each program once in a fresh process.

---

## 9. Open options with expected size and kill criteria

All sizes are [E] unless marked; ceilings from section 4 [D].

| option | expected size | kill criterion | risk |
|---|---|---|---|
| **New back end under the fixed recorder IR and exit protocol** (section 12) | ceiling cd -12 %, raytrace -12 % cycles; expected at a 2x back-end cut: cd -6 %, raytrace -6 %, deltablue -5.5 %, game_loop -5 %, fmt_s -4 %, towers -4 % cycles | shadow back end <2x cheaper per IR on the 8 compile-bound programs at ≥90 % trace coverage | medium-high: the exit protocol (section 7.9) must be re-emitted. **Step 1 done (219CB, 2026-12-07): shadow = 0.29-0.33 of the shipped back end per IR (exits included) on cd, raytrace, deltablue, richards, game_loop; kill criterion not triggered; coverage 100 % with approximated tails (56 % on cd, 82 % on raytrace fully modelled); GO for step 2**
  **Step 2 done (220CC, 2026-12-07): install mode with per-trace fallback runs (hybrid: shadow body, shipped entry / stubs / tails through `asm::shadow_frame`); 74 of 78 bench programs give identical output, but the trace suite fails (tr_core 147 failures, 253 passes), kill criteria (a) trip (13 of 96 programs change trace set, limit 3) and (b) trip (22 of 96 programs > +2 % instructions, tight loops 1.3-3.2x), (c) not measurable (0 of 39 raytrace traces installed); coverage 13 % of traces, 3 % on cd; NO-GO for step 3 as built** |
| New recorder producing different IR (v3 route) | ceiling cd -10 %, raytrace -14 % cycles (recorder to zero) | no formation pinning is possible (section 11); judged only by whole-suite geomean with formation flags | high: v3's failure mode |
| Feedback-built IR (Warp-style, from tier-1 ICs) | unknown; replaces recording but changes the trace set entirely | a prototype on 3 programs must beat the old core per trace AND per program | very high |
| Immix-style young-table reclamation | suite ceiling -1.0..-1.5 %; binary_trees 24 %, metamethods 18 %, raytrace 4.8 % (2026-12-07 analyst, memory) | not started: ~70 allgc sites, lgc ages encoded by list position | high |
| Persistent code cache across runs | 0 on the benchmark protocol (fresh process per run) | — | protocol change, not a speedup |
| Background compile | 0 on `cycles:u` (C18) | — | breaks determinism |
| Formation robustness (fewer GC channels) | flattens the ±3-8 % per-program lottery of section 5 on ~37 programs; geomean ~0 | path perturbation must leave ≤5 programs changed | medium (122B found 5 channels; more remain) |

---

## 10. Process rules that worked

1. **Measure first.** Build a ceiling probe before any redesign (189AX, 188AW, 208BQ, 211BT each settled a question in hours).
2. **Kill criteria written before the prototype,** applied to measured numbers only. The user requires that redesigns be built rather
   than rejected from estimates (feedback-build-all-handles, feedback-raytrace-structural), so the kill point is "after a measured
   prototype".
3. **Instruction counts as the primary metric;** cycles only under section 6's protocol.
4. **One idea per branch,** knob-gated, default off until it passes. Archive dead branches in bundles (10.6).
5. **Byte-identical (or IR-identical) by construction where possible,** proved with `jit-codecmp.py` / manifests and a deliberate-change
   validation of the tool.
6. **Gate with the new defaults ON** (recfast 1/4 lesson, 207BP).
7. **Whole-program go/no-go early.** v3 had none: per-component wins hid an integration loss (2.1, process).
8. **Cleanup:** remove merged worktrees, scratch dirs and target dirs; /tmp is a 16 GB tmpfs.
9. **Archives.** Unmerged branches are in git bundles:
   - `~/bn-out/archive-unmerged-2026-12-06.bundle`: v3 = exp-v3-only, integ150, jit-gap144d/144e/145d/146a/147s/148n; also 159m, 162u,
     164w, 175aj, 178am, 180ao, 188aw, 189ax, 196be, 199bh, nbody-last, parked-sideretf, scratch-q, subkey-proto-a41842.
   - `~/bn-out/archive-unmerged-2026-12-07.bundle`: 203bl, 206bo, 208bq, 211bt, 213bv, 214bw, 216by.
   - `~/bn-out/archive-unmerged-2026-12-07b.bundle`: 217bz.

   Tips are listed beside each bundle. Read them in a scratch repo:
   `git init --bare /tmp/x && git -C /tmp/x fetch <bundle> '<b>:<b>' && git -C /tmp/x show <b>:docs/JIT_TRACE.md`.

---

## 11. The formation-pinned A/B harness: scope, census, prototype, verdict

### 11.1 The idea and where formation is decided

The idea: record the base binary's formation decisions and replay them so that a candidate compile core builds the same trace set. A new
core could then be judged per trace on whole programs, without the formation lottery.

Decision points:
- **Root:** `cache::hot` (cache.rs, `jit_tr_hot`). Head state Warm, no active recording, global penalty, the `wgate` work budget
  (`warm_elapsed`), pfam family members, then `begin_recording_at` + `driver_start`. `driver_start_in` can refuse: `DoomedFnShort`,
  `ContNotRecursive`, `NoLuaFrame`.
- **Side:** `exit_hot_policy`. Family cap and grants, `innerside`, busy/hook/penalty deferral, frame kinds, then
  `begin_side_recording_ex` + `driver_start_side`, which can refuse: `LazyForeign`, `DeadLabel`.
- **Outcome:** `finish_outcome` (abort reasons, `abort_retf`, penalties), then the pipeline and `cache::install`.
- Each attempt also writes policy state that later decisions read. Per prototype: `mark_selfref`, `idfold_decide`, `midfold_decide`,
  `fn_promoted`, probes, `cont_ok`, doomed samples, lazy flags. Per head: abort counts, `second`, `fretry`, `sretry`, blacklist. Per exit:
  `exit_st`, defer counters.
- What a candidate core perturbs:
  - refusals and aborts it decides differently (NYI, TooLong at its own IR/snapshot counts, `snapwaste`);
  - exit counts (if its guards or exit protocol differ);
  - allocation counts and timing (sinking, materialisation), which move the GC schedule (section 5);
  - the interleaving of recordings with execution.

### 11.2 The census (B2): how big is the lottery? [M]

Tool: `scripts/jit-formation-census.py` (new). It keys installed traces by (kind, head) for roots and (kind, head, parent key) for side
traces, so creation numbers do not matter, and it compares cost-log recordings for equal sets. Runs:
- `scripts/jit-manifest.py run` (new `--env K=V` with `{stem}` substitution, `--linkdir`);
- the jit-knobs build of fb135b82;
- 223 programs, `RUSTYNAIL_SEED=0`, `setarch -R`.

Instruction impact: `perf stat instructions:u`, min of 2, no manifest. Raw data: `bench/results/formation-census-218ca/`.

| perturbation | models | programs whose trace set changed (of 223) | worst cases (traces base -> run) | instruction impact on changed programs |
|---|---|---|---|---|
| same binary again | control | 0 | — | — |
| `RUSTYNAIL_PAD` 3000 / 60000 | environment size, stack offset | 0 / 0 | — | — |
| busy loop on the same cpu | timing | 0 | — | — |
| `compilerep=1` | extra back-end run: compile time + malloc pattern | 1 (astar_jumper) | astar 401 -> 402 | — |
| ASLR on (`--no-setarch`) | addresses | 1 (astar_jumper) | 401 -> 405 | — |
| `fastemit=0` | same code, other compile cost | 1 (astar) | | — |
| `peelshare=0`, `peelabort=0`, `recfast=0`, `lazystub=0` | compile-cost / stub timing changes | 1 (astar) each | | — |
| `snaplive=0` | snapshot entries: code shape, exit stubs | 2 (+ stream_closures) | stream_closures 229 -> 224 | stream_closures +2.4 % |
| `sideins=1000` | side IR budget (TooLong at a different size) | 3 (+ stream_closures, raytrace) | raytrace 48 -> 48 (+2 -2) | |
| `sinkside=1` | allocation in side traces (materialisations -> GC) | **13 (5.8 %)** | stream_closures 229 -> 216, expr_compiler 228 -> 204, cd 266 -> 252 | geomean 1.0147; particles +7.5 %, json +6.4 %, lua_parser +4.4 %, cd +2.1 % |
| string-hash seed 1 | table layouts, `pairs` order | **22 (9.9 %)** | inspect_lua, prototype_objects 179 -> 208 | richards +15.5 %, prototype_objects -10.7 % |
| script path +119 chars | heap bytes -> GC schedule (pure lottery) | **37 (16.6 %)** | stream_closures 229 -> 176, bigint_rsa 94 -> 130, havlak 94 -> 79 | geomean 0.9991; 13 > 1 %, 5 > 3 %; cycles in section 5 |
| GC incremental instead of generational | GC schedule (and GC cost) | **59 (26.5 %)** | vending_fsm 75 -> 114, inspect_lua 167 -> 121 | confounded by GC cost |

Reading:
- (a) Compile-only perturbations (cost, timing, stub laziness, same code) do not change formation: the only mover is the
  address-dependent astar_jumper.
- (b) Code-shape changes that keep the IR semantics (snaplive, sideins) change 1-2 more programs.
- (c) Anything that moves the GC schedule changes 6-27 % of the programs by ±1-15 % instructions.

**A candidate core changes formation through (c)** when its sinking, materialisation or allocation differ, and through its own decisions
(different refusals/aborts/limits). It does not change formation through compile cost.

### 11.3 The prototype (B3) [M]

Built behind `jit-knobs` only (`crates/rn-jit/src/tr/formlog.rs`, two hooks in `cache.rs`; the shipped build is unchanged by `cfg`):
- `RUSTYNAIL_JIT_FORMLOG=<path>` writes one line per recording start, in order, with its key and outcome: `R <line> <pc> i|f` or
  `S <family line> <family pc> <exit pc> <frames> i|f`.
- `RUSTYNAIL_JIT_FORMREPLAY=<path>` replays it in one of two modes:
  - outcome mode: the n-th start at a key records if the logged one installed, is refused as a transient failure if it failed, and is
    vetoed for good if the log has no n-th start;
  - `RUSTYNAIL_JIT_FORMREPLAY_MODE=count`: caps starts per key only.

Overhead with the variables unset: ≤0.01 % instructions (cd, raytrace, deltablue, havlak, richards).

| test | result |
|---|---|
| base vs base, count replay | 222/223 sets identical (astar_jumper varies anyway); **100 %** of the traces of the deterministic programs; instructions +0.01..+0.43 % on 14 programs (≤1 %: passes) |
| base vs base, outcome replay | **fails**: 97/223 sets differ, 21 programs lose every trace; raytrace +31.7 %, cd +33.9 %, stream_closures +138 % instructions. A refused failure loses the policy side effects of the failed recording (section 11.1), so later decisions diverge even on an identical run. |
| perturbed vs base, count replay (path +119) | sets still differ on 33 of 37 programs; base traces kept on the sensitive programs 86.6 % (unpinned 89.6 %); traces added 114 (unpinned 295); **raytrace +98.9 % instructions pinned vs +3.7 % unpinned**, havlak +2.15 % vs -2.46 %, json +5.5 % vs +3.7 % |
| perturbed vs base, count replay (`sinkside=1`) | 10 of 12 still differ; kept 85.6 % (unpinned 89.5 %) |
| perturbed vs base, count replay (GC incremental) | 45 of 58 still differ; kept 83.0 % (86.8 %) |
| perturbed vs base, count replay (seed 1) | 21 of 21 still differ; kept 78.7 % (89.4 %) |

Why replay cannot pin:
1. A start decision is not a formation decision. The trace depends on the iteration the recorder sees at that moment, and that moment is
   set by the program's state (GC schedule, exit counters), which a log cannot impose.
2. Capping starts per key removes extra traces but parks heads that the perturbed run needed at another moment. The pinned run loses
   more base traces than the free run.
3. Forcing outcomes needs the failed recordings' side effects. Reproducing those means running the recorder, i.e. rebuilding the
   recorder's decision state.

**Verdict on the harness: not feasible as scoped.** The base-vs-base criterion is met trivially by count mode. The perturbed criterion
("replay must pin the trace set where the unpinned run drifts") is not met and cannot be met at the start-decision level. Pinning is
neither necessary for compile-only changes (11.2 a) nor sufficient for allocation/GC-moving changes (11.3).

### 11.4 What to use instead

1. **Shadow compilation on identical inputs (no lottery by construction).** After the base pipeline's front passes, run the candidate back
   end on the same IR and snapshots, drop its result, and log its per-phase cost per trace into the cost log (as `compilerep` does). This
   gives per-trace compile comparisons on whole programs with the same trace set. v3 had a shadow mode (138P mode 2) for the recorder.
2. **Install mode with the census as the formation check.** Install the candidate's code for the traces it covers and run
   `jit-formation-census.py` against base. If the candidate keeps the IR and exit semantics, section 11.2 predicts 1-3 programs changing.
   More than that is a bug signal: different exit counts or allocation.
3. **Per-program formation flags.** For whole-program numbers, report the 62 formation-sensitive programs (section 5) separately, and
   judge them by suite geomean, never one by one.

---

## 12. Verdict: is a new compile core feasible?

**A full new core (recorder + IR + back end, the v3 shape): not recommended.**
- The lottery is not what killed v3. v3 lost +46..+123 % through exits, frames, coverage and allocation (2.1), 10-20x the worst formation
  move measured (11.2).
- No harness can pin formation for a candidate recorder (11.3).
- The recorder's ceiling is 10 % of cd and 14 % of raytrace cycles (section 4). Byte-identical recorder work reached 0.6-2.3 % (199BH,
  204BM).

**A new back end under the fixed recorder IR, snapshots and exit protocol: feasible, with a modest payoff.**
- Formation stays fixed by construction (11.2 a/b) and shadow compilation measures it per trace with no lottery.
- The back end (ra + asm + x86 + exits + install) is ~70 % of pipeline ticks and ~12 % of cd's and raytrace's cycles (ceiling [D]).
- v3 showed that a LuaJIT-shaped backward pass reaches ~235 instructions per IR for assembly in isolation (138P.3) against today's
  ~1.4 K/IR for ra alone (195BD.3). The hard part is the exit protocol: deferred stubs, frame cells, lazy regions, sunk replay, the 22.5 K
  fixed stub cost.

**Payoff on the compile-bound programs (cycles) [E].**

| program | ceiling (back end to zero) | expected at 2x | expected at 3x |
|---|---|---|---|
| cd | -12 % | -6 % | -8 % |
| raytrace | -12 % | -6 % | -8 % |
| deltablue | -11 % | -5.5 % | -7.5 % |
| game_loop | -10 % | -5 % | -6.5 % |
| fmt_s | -8 % | -4 % | -5.5 % |
| towers | -8 % | -4 % | -5.5 % |
| suite geomean | | ~-0.3..-0.5 % (median compile share 0.8 %) | |

- Expected ratios to LuaJIT at a 2x cut: cd 1.54 -> ~1.45, raytrace 1.50 -> ~1.41. **Parity is not reachable this way.**
- Confidence: low-medium. 112/113D got -5..-9 % of the back end per round. A 2x cut needs the per-op generic frame gone for all ops and a
  new exit emission, which is where v3's integration cost sat.

**First three steps and kill criteria.**
1. **Shadow back end (2-3 weeks [E]).** The candidate runs on the post-front IR of every installed trace, results dropped, and logs its
   cost per trace. Kill if back-end instructions per IR are not ≤50 % of the current fused pass on cd, raytrace, deltablue, richards and
   game_loop at ≥90 % trace coverage, **including** exit/stub emission.
   **Status (219CB, branch `jit-gap219cb`, one session): done, passes.** `tr/shadow.rs`, `RUSTYNAIL_JIT_SHADOW=1`, jit-knobs only. One backward
   pass that allocates and writes x86 bytes directly (per-ref `r`/`s` arrays as the exit map, one 15-byte deferred stub per snapshot, final branch
   displacements at emission). Measured per IR with the shipped `exits` phase charged to it: cd 0.289, raytrace 0.329, deltablue 0.317, richards
   0.329, game_loop 0.291 (instructions:u; without exits 0.26-0.31). Caveats stated in JIT_TRACE.md 219CB: 124 traces (117 of cd's) use approximated
   native-call / native-return tails; code size is 0.73-0.90 of the shipped (not within 15 %; sensitivity still 0.37-0.43); no inline fast paths for
   TNEW / NEWREF / LIB / TLEN; the code was never executed. The unset-variable overhead is 0.0013-0.0035 %. Step 2's first work is the exit protocol
   reading `r`/`s` (deferred-stub assembly, sunk replay, frame cells, lazy regions, direct links), then byte-exact tails and the inline fast paths.
2. **Install mode, per-trace fallback.** Kill if `jit-formation-census.py` shows more than 3 programs (astar_jumper excluded) with changed
   trace sets against base, or if any program rises by more than 2 % instructions, or if raytrace at R=40 (steady state) rises by more
   than 1 %.
   **Status (220CC, branch `jit-gap220cc`, one session): done, kill criteria (a) and (b) trip.** Hybrid install: the shadow's `r` / `s` become `Allocation::snap_locs` (the shipped exit builder, deferred stubs, frame cells, `resink`, `dlink` consume them unchanged) and `asm::shadow_frame` has the shipped `Cx` emit the entry checks, every stub kind and the tails around the shadow body. Needed fixes to the step-1 pass: loop PHI and invariant allocation (the prototype dropped the loop updates), operand eviction protection, writeback chunk order, unsigned-compare swap, constant-constant guards, `EQREF` of a proto constant, real stub / link displacements. Measured: code size 0.91 of the shipped (317 matched traces), 0.17 spills per trace, tight loops 1.3-3.2x instructions (the shadow's loop is 16 instr/iteration against 4.3), formation changes in 12 programs (6 with crashes), and **the entry / stub / tail protocol is ~83 % of the shipped `asm` + `x86` cost of a small trace**, so a body-only back end cannot reach the 2x of this section; the 0.29-0.33 of step 1 does not carry over (JIT_TRACE.md 220CC, "Consequence for the step-1 number"). Coverage is 13 % of traces (frames, lazy regions, native push / return, helper ops, first-iteration roots are refused): the compile-bound programs are the ones not covered. Continuing needs the frame / lazy emitters, the helper-op call forms and a loop of the shipped quality in the shadow **and** a protocol part that is not the shipped assembler (a template-with-relocations exit protocol, section 3 row "shared exit stubs").
3. **Clean pass.** Kill if cd and raytrace do not gain ≥4 % cycles on a clean pass (canary drift under 1 %, 3 pads), or if the suite
   geomean is worse.

---

## 13. Contradictions found between older documents and later measurements

1. **116 "formation independent of the command line"** vs 218CA: a 119-character longer script directory changes the trace sets of 37/223
   programs (stream_closures -6.2 % instructions, -8.3 % cycles). `argfix` removed the argument-string channel. The script path still
   enters the Lua heap (the chunk name `@path` of every prototype's source, `arg[0]`), so the GC schedule moves. 192BA's "formation is
   deterministic" holds for environment size and timing only.
2. **"IR limits 1000 IR"** (brief): the root limit is `MAX_INS` 4000 (ir.rs:17); the side limit is `sideins` 1100 since 186AU (1000
   before); `MAX_SNAPS` 500; root `snapwaste` 250.
3. **v3 claims in briefs**: "raytrace compile +35 %", "cd exit materialise +52 M" and "parity when restricted to heads that install" are
   not in any document (2.1). The +35 % is a whole-program cycles figure (144E).
4. **192BA install 15.6-25 %, 2.7x cold/warm** are superseded (194BC, 195BD): install is 2-4 %, and 2.7x is an upper bound dominated by
   predictor memory.
5. **TSC tick vs core cycle:** STUDY_FORMATION 1 tick = 2.52 core cycles; 194BC "about 0.5 core cycle". They cannot both hold. A Python
   busy loop on cpu 4 measured ~4.6 GHz core (3.87 G cycles in 0.84 s task-clock). The tick rate was not readable here
   (`msr/tsc` unsupported, no `tsc_freq_khz`).
6. **The PGO-dilution note** (memory, 2026-12-07 morning) was withdrawn by 217BZ: arithmetic, not training coverage.
7. **"Compile IPC 1.7-1.9 vs 3.0, mispredicts 12-16x"** (brief): not found in a document **[U]**. The documented evidence is cycle share >
   instruction share (section 1), 116.0.1 br-miss/kI (raytrace 1.99 vs LuaJIT 1.01) and 116.5 (75 % of raytrace's mispredicts in the
   compiler).
