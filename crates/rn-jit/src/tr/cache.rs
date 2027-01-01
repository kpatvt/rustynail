//! J5 trace runtime (docs/JIT_TRACE.md sections 3.1-3.6, task P6): configuration, the per-prototype [`TrProto`]
//! (dispatch cells, counters, penalty state), the per-state trace cache with generation-checked [`TrId`]s, dependency
//! edges (TR32), flush (TR18), charging (3.5) and the tier-1 lowering hook that emits the dispatch jumps and counting
//! stubs (TR20).
//!
//! Nothing here records, optimises or assembles a trace (P3a, P5b, PI do): the compile pipeline reaches this module
//! through [`begin_recording`] / [`abort_recording`] / [`install`] and the recorder through [`StartFn`].
//!
//! # Machine-code contract (docs/UNSAFE.md paragraph in the P6 report)
//!
//! * `cell[H]` is a `usize` in a boxed, never reallocated [`HeadData`]; tier-1 code embeds its address. Its target is
//!   a function of the head state ([`HeadData::target`]): the counting stub `C_H` (Warm, Recording), the trace entry
//!   or the `+tracemove` stub (Traced), `pcl[H]` (Black). Only Rust writes it, always to an address inside a live
//!   code block of the *current* tier-1 version or inside a live trace block.
//! * Dispatch `D_H` is exactly `Mov V7, &cell; Ld V7, [V7]; JmpR V7`; `C_H` falls into `pcl[H]` (downstream of `D_H`)
//!   or calls [`jit_tr_hot`].

use super::exit::ExitMeta;
use super::print;
use super::{mutants, TraceOpts};
use crate::ir::{Base, Cc, Op, Program, Src, M, W};
use crate::lower::{Cx, Kind, Lowered, RegionEnv, RegionOut};
use crate::mem::CodeBlock;
use crate::rt::{self, Fail, JitData, JitProto};
use crate::x86::{self, Emitted};
use rn_core::jit_hooks;
use rn_core::state::{CallInfo, Ci, State, Thread};
use rn_core::ver::active::OpCode;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::OnceLock;

// ---- configuration ----------------------------------------------------------------------------------------

/// `RUSTYNAIL_JIT_TRACE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrMode {
    /// No dispatch cells, no counters: tier-1 code is byte-identical to the build without traces.
    Off,
    /// Record hot loops (thresholds [`TrConfig::hot_loop`], [`TrConfig::hot_exit`]).
    On,
    /// Record at the first back-edge, side traces at the second exit, deterministic penalties.
    Always,
}

/// `RUSTYNAIL_JIT_TRACE_PREF` (TR19b, experiment X5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrPref {
    /// Trace first, J4 region after blacklisting (the shipped default, D5).
    Trace,
    /// Region first (every head of a J4 nest starts `Black`), the tracer after J4 gave the nest up.
    Region,
}

/// P-F: the process default of [`TrLimits::sidemin`].
pub const SIDEMIN_PROCESS: u32 = 4;
/// F4: the process default of [`TrLimits::snapprune`] (also the struct default).
pub const SNAPPRUNE_PROCESS: u32 = 1;
/// F5: the process default of [`TrLimits::hstoreguard`] (also the struct default).
pub const HSTOREGUARD_PROCESS: u32 = 1;
/// K5: the process default of [`TrLimits::slotlive`] (also the struct default).
pub const SLOTLIVE_PROCESS: u32 = 1;
/// Section 53: the process default of [`TrLimits::memtune`] (also the struct default). Off: the knob misses the bar on `awfy/nbody` (+2 % cycles at
/// identical instructions, docs/JIT_TRACE.md 53.5) while it is the largest gain of the section (geomean -2.05 % cycles against -0.97 %).
pub const MEMTUNE_PROCESS: u32 = 1;
/// Section 53: the process default of [`TrLimits::codemap`] (also the struct default).
pub const CODEMAP_PROCESS: u32 = 1;
/// Section 87: the process default of [`TrLimits::asmfuse`] (also the struct default): on (87.5: strictly cheaper, oracle-clean, whole set
/// geomean -0.03 %, no program above +0.1 %).
pub const ASMFUSE_PROCESS: u32 = 1;
/// Section 91 (`fusecov`): the process default of [`TrLimits::fusecov`] (also the struct default): room checks and native recursion; section 103.1:
/// bit 3 (traces compiled with `sloadhome` on, their home slots handled by the pass) on: without it the shipped `sloadhome=3` refused every trace.
/// Section 114D: bit 2 (rolled roots; the crash of 91.2 does not reproduce: `m1_interp_shapes` and the whole `tr_core` suite pass with it) and
/// bit 4 (side traces of a lazy region) on. Section 117: bit 2 off again (27): with it `tr_oracle::oracle_options` fails on
/// `core/t1i_inline [always +exitstorm=7 budget=3]` (a live slot holds a stale integer at a stay end); the failure is there with
/// `fusecov=31` on the 113D head 9279765 already, so it is the rolled-root path of the fused pass, not the merge.
pub const FUSECOV_PROCESS: u32 = 27;
/// Section 113D: the process default of [`TrLimits::be2`] (the struct default is the same).
pub const BE2_PROCESS: u32 = 15;
/// Section 200BI (`fastemit`): the process default of [`TrLimits::fastemit`] (also the struct default).
pub const FASTEMIT_PROCESS: u32 = 255 | 512 | 1024;
/// Section 114D (stage X): the process default of [`TrLimits::xdefer`].
pub const XDEFER_PROCESS: u32 = 1;
/// Section 111B-P: the process default of [`TrLimits::denc`] (the struct default is the same).
pub const DENC_PROCESS: u32 = 1;
/// Section 111B-P: the process default of [`TrLimits::nofwd`] (the struct default is the same).
pub const NOFWD_PROCESS: u32 = 1;
/// Section 111B-P: the process default of [`TrLimits::lazyexit`] (the struct default is the same).
pub const LAZYEXIT_PROCESS: u32 = 1;
/// S1: the process default of [`TrLimits::lazystub`] (also the struct default).
pub const LAZYSTUB_PROCESS: u32 = 1;
/// Section 80.1 (`gexit`): the process default of [`TrLimits::gexit`] (also the struct default).
pub const GEXIT_PROCESS: u32 = 3;
/// P1: the process default of [`TrLimits::presize`] (also the struct default).
pub const PRESIZE_PROCESS: u32 = 1;
/// E1: the process default of [`TrLimits::recunroll`] (also the struct default).
pub const RECUNROLL_PROCESS: u32 = 1;
/// E1: the process default of [`TrLimits::unrollk`] (also the struct default).
pub const UNROLLK_PROCESS: u32 = 3;
/// E1: the process default of [`TrLimits::unrollcode`] (also the struct default).
pub const UNROLLCODE_PROCESS: u32 = 400;
/// E4: [`TrProto::lazy_st`] values.
pub const LAZY_STATIC: u8 = 0;
/// E4: a prototype with loops whose lazy decision is pending (its first recording decides).
pub const LAZY_CAND: u8 = 1;
/// E4: decided lazy-aware.
pub const LAZY_ON: u8 = 2;
/// E4: decided eager for good (no recursion evidence at the first recording, or a `RETF` popped into it first).
pub const LAZY_OFF: u8 = 3;
/// E1: the largest `unrollk` (inlined self-call levels + 1; `RecCall::inl` holds `MAX_UNROLL_K - 1` frames).
pub const MAX_UNROLL_K: u32 = 4;
/// E1: unroll failures in a row after which `k` is lowered by one (section 34.2).
pub const UNROLL_FAILS: u8 = 12;
/// E1: the wait (entries of the head, plus `rand4`) after an `Unroll` failure.
pub const UNROLL_WAIT: i64 = 8;

/// E1: why a prototype went back to `k = 1` for good.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum UnrollDemote {
    /// Unrolled recordings kept failing in their unrolled part ([`UNROLL_FAILS`] per level).
    Fails = 1,
    /// The installed unrolled trace exited too often (the exit rule of section 34.2).
    Exits = 2,
    /// The unrolled family's code outgrew `unrollcode` (the code-growth rule of section 34.2).
    Code = 3,
}

/// E2: the process default of [`TrLimits::idfold`] (also the struct default).
pub const IDFOLD_PROCESS: u32 = 1;
/// E4: the process default of [`TrLimits::lazyloop`] (also the struct default).
pub const LAZYLOOP_PROCESS: u32 = 1;
/// E6: the process default of [`TrLimits::dlink`] (also the struct default).
pub const DLINK_PROCESS: u32 = 3;
/// Section 50 (`slink`): the process default of [`TrLimits::slink`] (also the struct default: plain link only for tests).
pub const SLINK_PROCESS: u32 = 2;
/// Wave 10B: `TrLimits::slink` in a process (`rnlua`): bit 0 (carry link via `slink_carry` for frameless exits only, keeping
/// `slink_count`/`slink_pre_divert`) with bit 1 (plain link fallback otherwise); struct default (tests) stays [`SLINK_PROCESS`].
pub const SLINK_PROCESS_ON: u32 = 3;
/// Section 51 (`rapol`): the process default of [`TrLimits::rapol`] (also the struct default): the trace register allocator's policy levers.
/// **5 = `RAPOL_VICTIM | RAPOL_RBP`** (docs/JIT_TRACE.md 51.4: -1.40 % instructions / -1.22 % cycles over the 33-program sample, no program above
/// +0.04 % instructions); `RAPOL_CALLSPILL` (2) stays off (lua_lexer's formation at the default hot threshold).
pub const RAPOL_PROCESS: u32 = 5;
/// Section 68 (`regcall`): the process default of [`TrLimits::regcall`] (also the struct default).
pub const REGCALL_PROCESS: u32 = 3;
/// E9: the process default of [`TrLimits::t1call`] (also the struct default).
pub const T1CALL_PROCESS: u32 = 0;
/// Section 38 (`deepprobe`): the process default of [`TrLimits::deepprobe`] (also the struct default).
pub const DEEPPROBE_PROCESS: u32 = 12;
/// T4 (`t4`, docs/JIT_TRACE.md section 46): the process default of [`TrLimits::t4`] (also the struct default).
pub const T4_PROCESS: u32 = 3;
/// T9 (`innerlink`, docs/JIT_TRACE.md section 47): the process default of [`TrLimits::innerlink`] (also the struct default).
pub const INNERLINK_PROCESS: u32 = 65;
/// Section 86.7 (`tickkeep`): the process default of [`TrLimits::tickkeep`] (the struct default is 0).
pub const TICKKEEP_PROCESS: u32 = 0;
/// Section 86.2 (`lazydec`): the process default of [`TrLimits::lazydec`] (the struct default is 0).
pub const LAZYDEC_PROCESS: u32 = 1;
/// T5 (`t5`, docs/JIT_TRACE.md section 48): the process default of [`TrLimits::t5`] (also the struct default).
pub const T5_PROCESS: u32 = 0;
/// T7 (`t7`, docs/JIT_TRACE.md section 48): the process default of [`TrLimits::t7`] (also the struct default).
pub const T7_PROCESS: u32 = 0;
/// Section 78.8 (`efkeep`): entry-failure flushes one head may skip (then the flush happens as before).
pub const EFKEEP_TIMES: u8 = 2;
/// Section 78.5 / 78.8 (`efkeep`): the process default of [`TrLimits::efkeep`] (the struct default is 0; on since section 94.3).
pub const EFKEEP_PROCESS: u32 = 4;
/// Section 81.2 (`eflazy`): the process default of [`TrLimits::eflazy`] (the struct default is 0; on since section 94.3).
pub const EFLAZY_PROCESS: u32 = 1;
/// Section 84.2 (`mrset`): the process default of [`TrLimits::mrset`] (the struct default is 0).
pub const MRSET_PROCESS: u32 = 3;
/// Section 78.4 (`outerlink`): the process default of [`TrLimits::outerlink`] (the struct default is 0; on since section 94.1).
pub const OUTERLINK_PROCESS: u32 = 1;
/// Section 92.1 (`sretry`): the process default of [`TrLimits::sretry`] (the struct default is 0; on since section 94.1).
pub const SRETRY_PROCESS: u32 = 64;
/// Section 59 (`reroot`): the process default of [`TrLimits::reroot`] (the struct default is 0; on since section 94.1).
pub const REROOT_PROCESS_ON: u32 = 50;
/// Section 88.9 (`rerootkeep`): the process default of [`TrLimits::rerootkeep`] (the struct default is [`REROOTKEEP_PROCESS`] = 75; 100 since section 94.1).
pub const REROOTKEEP_PROCESS_ON: u32 = 100;
/// Section 92.3 (`rerootgain`): the process default of [`TrLimits::rerootgain`] (the struct default is 0; on since section 94.1).
pub const REROOTGAIN_PROCESS: u32 = 110;
/// Section 92.2 (`libsite`): the process default of [`TrLimits::libsite`] (the struct default is 0; on since section 94.3).
pub const LIBSITE_PROCESS: u32 = 1;
/// Section 48 (`t5`): the value a process sets for [`TrLimits::t5`] (the struct default is [`T5_PROCESS`] = 0; 7 since section 94.3).
pub const T5_PROCESS_ON: u32 = 7;
/// Section 78.3 (`wgloop`): the process default of [`TrLimits::wgloop`] (the struct default is 0).
pub const WGLOOP_PROCESS: u32 = 16;
/// Section 78.2 (`fnleaf`): the process default of [`TrLimits::fnleaf`] (the struct default is 0; back on since section 81.1).
pub const FNLEAF_PROCESS: u32 = 16;
/// Section 78.1 (`stitch`): the process default of [`TrLimits::stitch`] (the struct default is 0; on since section 88.2).
pub const STITCH_PROCESS: u32 = 95;
/// Section 78.1 (`stitch` bit 1): fewest recorded steps of a side recording before it stitches at a C call.
pub const STITCH_SIDE_MIN: usize = 8;
/// Section 78.1 (`stitch` bit 0): leaf samples (`FnShort` recordings) of a prototype's function-entry head after which its continuation heads
/// record as generic roots (when the prototype never recursed and does not reach itself through an upvalue or a method).
pub const STITCH_SETTLE_SAMPLES: u8 = 2;
/// Section 78.1 (`stitch` bit 0): fewest recorded steps of a generic continuation root that ends at its root `RETURN`.
pub const STITCH_CONT_MIN: usize = 8;
/// Section 39.1 (T1, `retfsel`): the process default of [`TrLimits::retfsel`] (also the struct default).
pub const RETFSEL_PROCESS: u32 = 1;
/// Section 43.1 (TR24c, `restarts`): the process default of [`TrLimits::restarts`] (also the struct default).
pub const RESTARTS_PROCESS: u32 = 0;
/// Section 44.3 (`blfirst`): the process default of [`TrLimits::blfirst`] (also the struct default): **3** = `TooLong` and `Compile(..)` aborts of root recordings blacklist at the first occurrence.
pub const BLFIRST_PROCESS: u32 = 3;
/// Section 44.1 (T6, `t6`): the process default of [`TrLimits::t6`] (also the struct default).
pub const T6_PROCESS: u32 = 3;
/// Section 39.1 (T1): frames from the caller down that the `retfsel` recursion test looks at (the popped prototype among them = the pop is inside a
/// recursion).
pub const RETFSEL_DEPTH: usize = 16;
/// Section 38: a try after the probes is taken when its recorded path is at least `DEEPPROBE_NUM / DEEPPROBE_DEN` of the longest probe's (the probes'
/// strides do not repeat the iteration of the longest probe exactly; 7/8 took one of the deepest call trees of `rec_loop` at every hot threshold tried).
pub const DEEPPROBE_NUM: u64 = 7;
/// See [`DEEPPROBE_NUM`].
pub const DEEPPROBE_DEN: u64 = 8;
/// Section 38: probes with the same recorded path after which a deep site stops probing and compiles the last one (`awfy/list`: every probe of its
/// site had the same path, and twelve dropped recordings only delayed its formation).
pub const DEEPPROBE_UNIFORM: u32 = 4;
/// Section 38: [`HeadData::deep_n`] of a site that has finished probing.
pub const DEEP_DONE: u32 = u32::MAX;
/// E5: the process default of [`TrLimits::midfold`] (also the struct default).
pub const MIDFOLD_PROCESS: u32 = 1;
/// L1: the process default of [`TrLimits::bytext`] (also the struct default).
pub const BYTEXT_PROCESS: u32 = 1;
/// Section 111A-T: the process default of [`TrLimits::mattpl`] (also the struct default).
pub const MATTPL_PROCESS: u32 = 1;
/// Section 111A-T: the process default of [`TrLimits::tnewfast`] (also the struct default).
pub const TNEWFAST_PROCESS: u32 = 7;
/// Section 110.3: the process default of [`TrLimits::purebx`] (also the struct default).
pub const PUREBX_PROCESS: u32 = 1;
/// Section 111A-L: the process default of [`TrLimits::streqx`] (also the struct default).
pub const STREQX_PROCESS: u32 = 1;
/// Section 111A-L: the process default of [`TrLimits::bhcall`] (also the struct default).
pub const BHCALL_PROCESS: u32 = 1;
/// Section 111A-L: the process default of [`TrLimits::prunenil`] (also the struct default).
pub const PRUNENIL_PROCESS: u32 = 1;
/// Section 184AS: the process default of [`TrLimits::snaplive`] (also the struct default).
pub const SNAPLIVE_PROCESS: u32 = 7;
/// Section 111A-L: the process default of [`TrLimits::farr`] (also the struct default).
pub const FARR_PROCESS: u32 = 1;
/// Section 110.2: the process default of [`TrLimits::strtoinl`] (also the struct default).
pub const STRTOINL_PROCESS: u32 = 1;
/// B1 (section 59): the process default of [`TrLimits::pureb`] (also the struct default).
pub const PUREB_PROCESS: u32 = 1;
/// Section 163V (`bytenopush`): the process default of [`TrLimits::bytenopush`] (also the struct default).
pub const BYTENOPUSH_PROCESS: u32 = 7;
/// Section 167Z (`libnopush`): the process default of [`TrLimits::libnopush`] (also the struct default).
pub const LIBNOPUSH_PROCESS: u32 = 1;
/// Section 181AP (`convzero`): the process default of [`TrLimits::convzero`] (also the struct default).
pub const CONVZERO_PROCESS: u32 = 1;
/// Section 186AU (`sideins`): the process default of [`TrLimits::sideins`] (also the struct default): the IR budget of a side recording.
pub const SIDEINS_PROCESS: u32 = 1100;
/// Section 187AV (`dj`): the process default of [`TrLimits::dj`] (also the struct default).
pub const DJ_PROCESS: u32 = 3;
/// Section 201BJ (`nfroot`): the process default of [`TrLimits::nfroot`] (also the struct default).
pub const NFROOT_PROCESS: u32 = 1;
/// Section 171AF (`modk`): the process default of [`TrLimits::modk`] (also the struct default).
pub const MODK_PROCESS: u32 = 3;
/// B2 (section 59): the process default of [`TrLimits::opencall`] (also the struct default).
pub const OPENCALL_PROCESS: u32 = 1;
/// S73: the process default of [`TrLimits::landfix`] (also the struct default).
pub const LANDFIX_PROCESS: u32 = 1;
/// Section 75 (`oframe`): the process default of [`TrLimits::oframe`] (also the struct default).
pub const OFRAME_PROCESS: u32 = 1;
/// Section 75 (`retfuse`): the process default of [`TrLimits::retfuse`] (also the struct default).
pub const RETFUSE_PROCESS: u32 = 3;
/// Section 102.2 (`gmtid`): the process default of [`TrLimits::gmtid`] (also the struct default).
pub const GMTID_PROCESS: u32 = 1;
/// Section 104.1 (`abpred`): the process default of [`TrLimits::abpred`] (also the struct default).
pub const ABPRED_PROCESS: u32 = 5;
/// Section 104.2 (`tickjit`): the process default of [`TrLimits::tickjit`] (also the struct default).
pub const TICKJIT_PROCESS: u32 = 0;

/// Section 108.1 (`numwiden`): the process default of [`TrLimits::numwiden`] (also the struct default).
pub const NUMWIDEN_PROCESS: u32 = 0;
/// Section 105.1 (`loopdebt`): the process default of [`TrLimits::loopdebt`] (also the struct default).
pub const LOOPDEBT_PROCESS: u32 = 0;
/// Section 105.1 (`loopdebt`): the value a process uses unless `RUSTYNAIL_JIT_TRACE_LIMITS` names `loopdebt` (the struct default stays 0).
pub const LOOPDEBT_PROCESS_ON: u32 = 4000;
/// Section 105.3: `dynunroll` / `dynmiss` / `dynpol` in a process unless `RUSTYNAIL_JIT_TRACE_LIMITS` names them (struct defaults 0).
pub const DYNUNROLL_PROCESS_ON: u32 = 72;
/// Section 105.3: see [`DYNUNROLL_PROCESS_ON`].
pub const DYNMISS_PROCESS_ON: u32 = 3;
/// Section 105.3: see [`DYNUNROLL_PROCESS_ON`] (bits 5 and 7: no unrolled body with a generic `for`, none with a loop and a table-loaded callee).
pub const DYNPOL_PROCESS_ON: u32 = 160;
/// Section 105.1 (`ldpol`): the process default of [`TrLimits::ldpol`] (also the struct default).
pub const LDPOL_PROCESS: u32 = 0;
/// Section 75.7 (`dynunroll`): the process default of [`TrLimits::dynunroll`] (also the struct default).
pub const DYNUNROLL_PROCESS: u32 = 0;
/// Section 75.9 (`recinl`): the process default of [`TrLimits::recinl`] (also the struct default).
pub const RECINL_PROCESS: u32 = 4;
/// Section 75.10 (`sidepush`): the process default of [`TrLimits::sidepush`] (also the struct default).
pub const SIDEPUSH_PROCESS: u32 = 1;
/// Section 75.12 (`mfkeys`): the process default of [`TrLimits::mfkeys`] (also the struct default).
pub const MFKEYS_PROCESS: u32 = 1;
/// Section 76.2 (`sideback`): the process default of [`TrLimits::sideback`] (also the struct default).
pub const SIDEBACK_PROCESS: u32 = 0;
/// Section 76.3 (`sideblf`): the process default of [`TrLimits::sideblf`] (also the struct default).
pub const SIDEBLF_PROCESS: u32 = 65;
/// Section 76.4 (`carena`): the process default of [`TrLimits::carena`] (also the struct default).
pub const CARENA_PROCESS: u32 = 1;
/// Section 76.10 (`t1exit`): the process default of [`TrLimits::t1exit`] (also the struct default).
pub const T1EXIT_PROCESS: u32 = 15;
/// Section 76.11 (`hdrcse`): the process default of [`TrLimits::hdrcse`] (also the struct default).
pub const HDRCSE_PROCESS: u32 = 2;
/// Section 75.13 (`mfdeep`): the process default of [`TrLimits::mfdeep`] (also the struct default).
pub const MFDEEP_PROCESS: u32 = 1;
/// Section 75.14 (`mfshare`): the process default of [`TrLimits::mfshare`] (also the struct default).
pub const MFSHARE_PROCESS: u32 = 1;
/// Section 77.6 (`sloadhome`): the process default of [`TrLimits::sloadhome`] (also the struct default): 3 since section 77.10 fixed the two causes of
/// the round-2 failures (a loop invariant's home slot reused, the carry entry reading a parent spill slot as a home).
pub const SLOADHOME_PROCESS: u32 = 3;
/// Section 79.1 (`chainlive`): the process default of [`TrLimits::chainlive`] (also the struct default).
pub const CHAINLIVE_PROCESS: u32 = 1;
/// Section 79.2 (`pushtag`): the process default of [`TrLimits::pushtag`] (also the struct default).
pub const PUSHTAG_PROCESS: u32 = 1;
/// Section 79.3 (`rootproto`): the process default of [`TrLimits::rootproto`] (also the struct default).
pub const ROOTPROTO_PROCESS: u32 = 1;
/// Section 153D.1 (`patsite`): the process default of [`TrLimits::patsite`] (also the struct default).
pub const PATSITE_PROCESS: u32 = 1;
/// Section 153D.2 (`strfntls`): the process default of [`TrLimits::strfntls`] (also the struct default).
pub const STRFNTLS_PROCESS: u32 = 1;
/// Section 101.1 (`tailf0`): the process default of [`TrLimits::tailf0`] (the struct default is 0): bits 0-2, section 101.4.
pub const TAILF0_PROCESS: u32 = 7;
/// Section 111B.7 (`topstub`): the process default of [`TrLimits::topstub`] (the struct default is 0): on.
pub const TOPSTUB_PROCESS: u32 = 1;
/// Section 111B.6 (`recx`): the process default of [`TrLimits::recx`] (the struct default is 0): bits 0, 2, 3, 4, 5 (bit 1, the tail
/// stitch, costs awfy/list 4.3 % and real/lua_interp 6.1 % instructions and stays off; bit 4, the entry top, was off in section 111-I for
/// wrong results under `+exitstorm=3`: the entry snapshot had no `top`, fixed in section 117).
pub const RECX_PROCESS: u32 = 61;
/// Section 120A (`uvge`): process default of [`TrLimits::uvge`].
pub const UVGE_PROCESS: u32 = 1;
/// Section 79.4 (`mfside`): the process default of [`TrLimits::mfside`] (also the struct default).
pub const MFSIDE_PROCESS: u32 = 1;
/// Section 79.5 (`siteord`): the process default of [`TrLimits::siteord`] (also the struct default).
pub const SITEORD_PROCESS: u32 = 1;
/// Section 79.6 (`retremat`): the process default of [`TrLimits::retremat`] (also the struct default).
pub const RETREMAT_PROCESS: u32 = 1;
/// Section 79.7 (`dynmiss`): the process default of [`TrLimits::dynmiss`] (also the struct default).
pub const DYNMISS_PROCESS: u32 = 0;
/// Section 79.10 (`mfconst`): the process default of [`TrLimits::mfconst`] (also the struct default).
pub const MFCONST_PROCESS: u32 = 1;
/// Section 79.11 (`selfst`): the process default of [`TrLimits::selfst`] (also the struct default).
pub const SELFST_PROCESS: u32 = 1;
/// Section 151A.1 (`fwdnil`): the process default of [`TrLimits::fwdnil`] (also the struct default).
pub const FWDNIL_PROCESS: u32 = 1;
/// Section 151A.2 (`dse`): the process default of [`TrLimits::dse`] (also the struct default).
pub const DSE_PROCESS: u32 = 1;
/// Section 151B.1 (`tbardedupe`): the process default of [`TrLimits::tbardedupe`] (also the struct default).
pub const TBARDEDUPE_PROCESS: u32 = 1;
/// Section 151B.2 (`arefhoist`): the process default of [`TrLimits::arefhoist`] (also the struct default).
pub const AREFHOIST_PROCESS: u32 = 0;
/// Section 79.12 (`retpad`): the process default of [`TrLimits::retpad`] (also the struct default).
pub const RETPAD_PROCESS: u32 = 1;
/// Section 83.1 (`lzinner`): the process default of [`TrLimits::lzinner`] (also the struct default).
pub const LZINNER_PROCESS: u32 = 1;
/// Section 83.1 (`predl`): the process default of [`TrLimits::predl`] (also the struct default).
pub const PREDL_PROCESS: u32 = 1;
/// Section 83.2 (`chainloop`): the process default of [`TrLimits::chainloop`] (also the struct default).
pub const CHAINLOOP_PROCESS: u32 = 16;
/// Section 83.3 (`sidesub`): the process default of [`TrLimits::sidesub`] (also the struct default).
pub const SIDESUB_PROCESS: u32 = 1;
/// Section 89 (`lzretfmax`): the process default of [`TrLimits::lzretfmax`] (also the struct default).
pub const LZRETFMAX_PROCESS: u32 = 64;
/// Section 89 (`lzretf`): the process default of [`TrLimits::lzretf`] (also the struct default).
pub const LZRETF_PROCESS: u32 = 61;
/// Section 93.1 (`peep`): the process default of [`TrLimits::peep`] (also the struct default).
pub const PEEP_PROCESS: u32 = 31;
/// Section 93.2 (`smallkeys`): the process default of [`TrLimits::smallkeys`] (also the struct default).
pub const SMALLKEYS_PROCESS: u32 = 6;
/// Section 77.2 (`flink`): the process default of [`TrLimits::flink`] (also the struct default).
pub const FLINK_PROCESS: u32 = 1;
/// Section 77.3 (`uvk`): the process default of [`TrLimits::uvk`] (also the struct default).
pub const UVK_PROCESS: u32 = 11;
/// Section 116.2 (`recq`): the struct default of [`TrLimits::recq`] (the tests).
pub const RECQ_PROCESS: u32 = 0;
/// Section 116.3 (`gcdefer`): the struct default of [`TrLimits::gcdefer`] (the tests).
pub const GCDEFER_PROCESS: u32 = 0;
/// Section 122B.1: `recq` in a process (formation independent of the collector's timing, with [`GCDEFER_PROCESS_ON`]).
pub const RECQ_PROCESS_ON: u32 = 1;
/// Section 122B.1: `gcdefer` in a process: bits 0..4 (the deferred step, direct re-entry, the in-trace resume of polls and shape fills, the
/// kept room, the trace roots).
pub const GCDEFER_PROCESS_ON: u32 = 0;
/// Section 118 (`coent`): the process default of [`TrLimits::coent`] (bits 4..7: the direct switch, the wrap iterators of the generic `for`,
/// the yield and resume rows of tier 1; section 120D bit 8: the yield-row frames trusted by the switch; section 121D bit 9: the yield
/// row's own exit, bit 10: the yield performed by the stub of a trace that ends before it; bit 11, the wrap call in such a stub, stays
/// off: it loses, see docs/JIT_TRACE.md 121D.3); the struct default, used by the
/// tests, stays 0.
pub const COENT_PROCESS: u32 = 2032;
/// Section 156J: the process default of [`TrLimits::coswitch`] (the struct default, used by the tests, is 0).
pub const COSWITCH_PROCESS: u32 = 1;
/// Section 156J: the process default of [`TrLimits::cobody`] (the struct default, used by the tests, is 0).
pub const COBODY_PROCESS: u32 = 1;
/// G1: the process default of [`TrLimits::guarddiet`] (also the struct default).
pub const GUARDDIET_PROCESS: u32 = 1;
/// H1: the process default of [`TrLimits::hkaddr`] (also the struct default).
pub const HKADDR_PROCESS: u32 = 1;
/// N1a: the process default of [`TrLimits::ixfuse`] (also the struct default).
pub const IXFUSE_PROCESS: u32 = 1;
/// N1c: the process default of [`TrLimits::cloop`] (also the struct default).
pub const CLOOP_PROCESS: u32 = 11;
/// N1d: the process default of [`TrLimits::leaadd`] (also the struct default).
pub const LEAADD_PROCESS: u32 = 1;
/// Section 59: the process default of [`TrLimits::budhoist`] (also the struct default).
pub const BUDHOIST_PROCESS: u32 = 1;
/// Section 59: the process default of [`TrLimits::pollk`] (also the struct default).
pub const POLLK_PROCESS: u32 = 64;
/// Process-mode chunk-poll interval (`rnlua`): amortizes chunk-restart overhead and branch misses on tight hoisted loops while keeping struct default [`POLLK_PROCESS`] unchanged for tests.
pub const POLLK_PROCESS_ON: u32 = 4096;
/// Section 179AN: the process default of [`TrLimits::entrytrim`] (also the struct default).
pub const ENTRYTRIM_PROCESS: u32 = 3;
/// Section 63: the process default of [`TrLimits::bhmin`] (also the struct default).
pub const BHMIN_PROCESS: u32 = 16;
/// N1b: the process default of [`TrLimits::nidx`] (also the struct default).
pub const NIDX_PROCESS: u32 = 1;
/// Section 154G: the process default of [`TrLimits::ivreduce`] (also the struct default).
pub const IVREDUCE_PROCESS: u32 = 1;
/// Section 154G stage 2: the process default of [`TrLimits::ivreduce2`] (also the struct default).
pub const IVREDUCE2_PROCESS: u32 = 1;
/// Section 197BF: the process default of [`TrLimits::peelshare`] (also the struct default).
pub const PEELSHARE_PROCESS: u32 = 1;
/// Section 197BF: the process default of [`TrLimits::peelabort`] (also the struct default).
pub const PEELABORT_PROCESS: u32 = 1;
/// Section 135C.2: the process default of [`TrLimits::stubn`] (also the struct default).
pub const STUBN_PROCESS: u32 = 1;
/// Section 136X.3: `TrLimits::stubn` in a process (`rnlua`): an exit's stub is assembled at its second exit (the handler restores the first one as the
/// stub would count it, section 136X.2), so an exit taken once never assembles one; the struct default (the tests) stays [`STUBN_PROCESS`].
pub const STUBN_PROCESS_ON: u32 = 4;
/// S4: the process default of [`TrLimits::shapeguard`] (also the struct default).
pub const SHAPEGUARD_PROCESS: u32 = 1;
/// R1 (`regcarry`): the process default of [`TrLimits::regcarry`] (also the struct default).
pub const REGCARRY_PROCESS: u32 = 1;
/// BUNDLE-L A: the process default of [`TrLimits::aidx`] (also the struct default).
pub const AIDX_PROCESS: u32 = 0;
/// BUNDLE-L B: the process default of [`TrLimits::bhoist`] (also the struct default).
pub const BHOIST_PROCESS: u32 = 1;
/// BUNDLE-K L1: the process default of [`TrLimits::lazyci`] (also the struct default).
pub const LAZYCI_PROCESS: u32 = 1;
/// P-M4: the process default of [`TrLimits::recnat`] (native self-recursion on; K3a: also the struct default).
pub const RECNAT_PROCESS: u32 = 1;
/// R2: the process default of [`TrLimits::recany`] (K3a: also the struct default).
pub const RECANY_PROCESS: u32 = 1;
/// R2: the process default of [`TrLimits::siderooms`].
pub const SIDEROOMS_PROCESS: u32 = 1;
/// R2: the process default of [`TrLimits::nilstore`].
pub const NILSTORE_PROCESS: u32 = 1;
/// T3: process default of [`TrLimits::t3idx`] (two inline `__index` levels in the tier-1 table templates; K3a: also the struct default).
pub const T3IDX_PROCESS: u32 = 2;
/// BUNDLE-P (`laprune`): process value of [`TrLimits::laprune`] (K3a: also the struct default): when the `loopany` guard fires for a family whose root
/// trace unrolled no callee loop itself, only the side traces that did are flushed (the root and the other side traces stay) instead of the whole family.
pub const LAPRUNE_PROCESS: u32 = 1;
/// C36 (`cispare`): process value of [`TrLimits::cispare`] (K3a: also the struct default): a persistent entry failure whose cause is missing spare `CallInfo` nodes
/// behind the frame (`TR6b`) is repaired by extending the chain instead of flushing the root.
/// K4: a bit set: 1 = the persistent-failure repair (C36), 2 = the in-place repair at the entry of a root (`jit_tr_ci_spare_root`); 3 by default, `cispare=1` is the C36 behaviour.
pub const CISPARE_PROCESS: u32 = 3;
/// BUNDLE-L / BUNDLE-N (`cloreuse`): process value of [`TrLimits::cloreuse`] (also the struct default; 0 = off): the callee-identity guard of an inlined call compares the
/// loaded closure with a closure that the trace already holds in a register when it is the same object at record time (recursion through an upvalue, a call chain back to
/// a frame that is live), instead of checking its prototype against a code constant, and the callee frame then names that register: the `UREF` / `UVREL` / `UGE` / `ULOAD`
/// chain of the callee's upvalue loads CSEs with the earlier ones. `jit-trace/tail_loop` 0.71 x instructions / 0.46 x cycles, `rec_loop` 0.81 / 0.69. The CSE'd upvalue loads
/// are charged against the IR budget of deep recordings (`deepins`), so the substitution cannot turn a call tree that was too big (`TooLong`) into a huge unrolled trace
/// (`apps/expr_lang` was 1.5 x instructions without the charge, docs/JIT_PARKED.md C64).
pub const CLOREUSE_PROCESS: u32 = 1;
/// C36 (`domtop`): process value of [`TrLimits::domtop`] (K3a: also the struct default): the percent of a root's entries through ONE pre-roll site into a side
/// trace (at least [`TrLimits::domn`] entries) above which the root, recorded on a rare path, is re-recorded once (no penalty).
pub const DOMTOP_PROCESS: u32 = 82;
/// C36 (`domn`): process value of [`TrLimits::domn`]: entries a root needs before the `domtop` rule may fire.
pub const DOMN_PROCESS: u32 = 65536;
/// Section 59 (`reroot`): process value of [`TrLimits::reroot`] (also the struct default): the percent of a root's entries (at least `domn`) that leave through
/// ONE pre-roll site into a side trace above which the root is re-recorded once, steered away from the path it took at that site. 0 = off.
pub const REROOT_PROCESS: u32 = 0;
/// Section 59 (`rerootall`): process value of [`TrLimits::rerootall`]: the `reroot` rule also needs this percent of the entries to leave through any pre-roll
/// site (0 = no such condition).
pub const REROOTALL_PROCESS: u32 = 80;
/// Section 62 (`rerootchk`): process value of [`TrLimits::rerootchk`]: entries of the re-recorded root after which its pre-roll exit fraction is compared
/// with the flushed root's (0 = no check: the re-record is always kept).
pub const REROOTCHK_PROCESS: u32 = 1024;
/// Section 62 (`rerootkeep`): process value of [`TrLimits::rerootkeep`]: the re-recorded root is kept when its pre-roll exits are below `rerootkeep` percent
/// of the flushed root's pre-roll fraction; otherwise it is flushed and the head records unconstrained (the rule never fires there again).
pub const REROOTKEEP_PROCESS: u32 = 75;
/// P2 fix (`pollr15`): process value of [`TrLimits::pollr15`]. **1 = on everywhere** (section 97.2: the `programs/fib` cycle loss of C44 that kept native
/// self-recursion traces on the `movabs` form (value 2, the regression fix of 2026-11-12) is gone: fib -1.5 % instructions, cycles -0.2 %, towers -1.1 instructions
/// per move; whole set -0.05 % instructions, outputs identical). 0 = off, 2 = on except in traces of native self-recursion (`rec_call` / `rec_ret`).
pub const POLLR15_PROCESS: u32 = 1;
/// P2 bundle 1 (`xregs`): process value of [`TrLimits::xregs`] (K3a: the process value is also the struct default): bit 0 = `rbp` (`V9`), bit 1 = `r14` (`V10`) are allocatable in traces. **0 = off:**
/// the A/B gate of the bundle is not clean (docs/PERF.md "P2 bundle 1"); `RUSTYNAIL_JIT_TRACE_LIMITS=xregs=3` turns both on (geomean over the 223 programs: instructions
/// 0.985, cycles 0.982; `jit-trace/field_method` 0.69 / 0.76), and this constant is the one-line switch.
pub const XREGS_PROCESS: u32 = 0;
/// R1 (`rearm`): process value of [`TrLimits::rearm`] (K3a: also the struct default). **4:** the arming lasts four back-edges of the armed prototype's own loops
/// (all 223 programs, cycles 0.996, `corpus/class_middleclass` 0.75, `corpus/classic_vector` 0.89; 16 and 64 are within 0.2 %; docs/PERF.md "R1 rearm"); `RUSTYNAIL_JIT_TRACE_LIMITS=rearm=0` turns it off.
pub const REARM_PROCESS: u32 = 4;
/// R1: consecutive short rearm stays of one head before rearm entries into it are refused ([`HeadData::rearm_budget`]); one more try after [`REARM_WAIT`] refused attempts.
pub const REARM_BUDGET: u8 = 8;
/// R1: a head is only entered by a rearmed tick once its root trace has been entered this often (`HeadData::entry_ok`, since the install): a young trace is
/// still being shaped by its exits (side traces, re-records, the ineffective rule) and the rearmed entries, which come far more often than ticks, would change when
/// those decisions fall (`programs/heapsort`, `corpus2/dev/iter_pipeline` lost their loop traces that way).
pub const REARM_MIN_ENTRIES: u32 = 1024;
/// BUNDLE-P P1 / C45 (`rearmside`): process value of [`TrLimits::rearmside`] (K3a: also the struct default). A head whose root trace has fewer than [`REARM_MIN_ENTRIES`]
/// entries is nevertheless entered by a rearmed tick when its family already has this many installed side traces and (with [`REARMCLEAN_PROCESS`]) is clean (0 = never: the R1
/// rule). See [`rearm_young_ok`].
/// **2 (C45, with `rearmclean=1`):** `corpus/classic_vector` 0.86 cycles; without the clean test (`rearmclean=0`, the plain BUNDLE-P rule) `rearmside=3` cost
/// `corpus/lua_lexer` +4.8 % instructions, `awfy/json` +1.3 %, `awfy/queens` +3.2 % cycles (formation shifts; docs/PERF.md "BUNDLE-P", "BUNDLE-C45").
pub const REARMSIDE_PROCESS: u32 = 2;
/// C45 (`rearmclean`): process value of [`TrLimits::rearmclean`] (also the struct default): 1 = a young head is entered by a rearmed tick only when its family is *clean*: no
/// failed side recording so far (`Trace::side_faults`) and no member trace that unrolled a callee loop (`Trace::la_any`). Families that already had a failed side recording or
/// unrolled a callee loop (`heapsort`, `iter_pipeline`, `awfy/queens`, `corpus/lua_lexer`, `awfy/json`) are shaped by their exits for longer and the rearmed entries
/// change when those decisions fall; 0 = the plain `rearmside` rule.
pub const REARMCLEAN_PROCESS: u32 = 1;
/// BUNDLE-P P1 / C45: may a rearmed tick enter a head whose root trace has been entered `entry_ok` times and whose family holds `family_sides` installed side traces
/// (`clean`: see [`REARMCLEAN_PROCESS`]; ignored when `rearmclean` is 0)?
/// R1: after [`REARM_MIN_ENTRIES`] entries. P1: or, with `rearmside` = `k` > 0, as soon as `k` side traces are installed (the trace is being shaped productively;
/// the entries of the rearmed ticks are what makes its exits hot, and waiting for 1024 entries from the 1000-edge formation tick starves the cascade of side traces:
/// `corpus/classic_vector` needed 255 of its 1000 steps to get there). C45: and the family is clean.
pub fn rearm_young_ok(
    entry_ok: u32,
    family_sides: u32,
    clean: bool,
    rearmside: u32,
    rearmclean: u32,
) -> bool {
    if entry_ok >= REARM_MIN_ENTRIES {
        return true;
    }
    if rearmside == 0 || mutants::active("rearmside_never") {
        return false;
    }
    if family_sides < rearmside && !mutants::active("rearmside_any") {
        return false;
    }
    clean || rearmclean == 0
}
/// R1: refused rearm attempts after which a head whose budget ran out gets one more try.
pub const REARM_WAIT: u8 = 64;
/// R1: compiled bytecodes executed between two rearm entries into a head below which the stay in between counts as short.
pub const REARM_SHORT: u64 = 64;
/// P3 (`ncallee`): process value of [`TrLimits::ncallee`] (K3a: also the struct default): after an entry-failure flush of a root whose entry segment holds a callee
/// identity guard, the root is recorded again with its callee guards kept out of the entry segment (a callee mismatch becomes an ordinary exit with a side trace).
pub const NCALLEE_PROCESS: u32 = 1;
/// P3 (`chainre`): process value of [`TrLimits::chainre`] (K3a: the process value is also the struct default): the percent of a side trace's entries that must leave through its callee-guard exit (pass-through)
/// before the child subtree of that exit may be re-ordered.
pub const CHAINRE_PROCESS: u32 = 95;
/// P3 (`chainn`): process value of [`TrLimits::chainn`]: entries a side trace needs before the `chainre` rule may fire.
pub const CHAINN_PROCESS: u32 = 65536;
/// Section 155H (`sidereplace`): process value of [`TrLimits::sidereplace`] (K3a: also the struct default): the percent of the entries of a side trace since it was
/// attached that must leave through ONE guard exit when that exit becomes hot, for the side trace to be flushed and recorded again from its parent's exit (0 = off).
pub const SIDEREPLACE_PROCESS: u32 = 90;
/// Section 155H (`sidereplace`): replacements of one parent exit after which it keeps its side trace.
pub const SIDEREPLACE_MAX: u8 = 2;
/// Section 155H (`sidereplace`): fewest exits through the hot exit (the sample) for the rule to fire.
pub const SIDEREPLACE_MIN_EXITS: u64 = 16;
/// Section 160R (`snapwaste`): process value of [`TrLimits::snapwaste`] (also the struct default): the snapshot count at which a ROOT recording is abandoned
/// as `TooLong` because the loop pass (which copies the body, so its snapshots roughly double) would overflow [`ir::MAX_SNAPS`]; 0 = off.
pub const SNAPWASTE_PROCESS: u32 = 250;
/// Section 160R (`snapneg`): process value of [`TrLimits::snapneg`] (also the struct default): the per-prototype negative cache of snapshot overflows
/// (bit 0: later root recordings of the prototype get a smaller cap, bit 1: later root heads of the prototype are refused with a backoff); 0 = off.
pub const SNAPNEG_PROCESS: u32 = 1;
/// Section 160R (`snapneg`): the smallest cap a failed prototype's later recordings get.
pub const SNAPNEG_FLOOR: u32 = 100;
/// Section 169AC (`doomed`): process value of [`TrLimits::doomed`] (also the struct default): recordings that are predicted to fail are not made. Shipped: bit 0 only
/// (bits 1-3 changed the recording order of whole programs and lost in cycles, section 169AC.3).
/// Bit 0: after a root recording of a prototype ended `TooLong`, its other continuation heads are refused (transient backoff). Bit 1: after a side recording
/// ended `TooLong` the later side recordings of the same root prototype get half the IR budget. Bit 2: a function-entry head whose last `FnShort` sample ended
/// after a prefix with no branch and no call does not record again: the sample is counted as predicted (same penalty path). Bit 3: with bit 2, also a head
/// whose last two samples had the same signature (steps, depth, end pc).
pub const DOOMED_PROCESS: u32 = 1;
/// Section 169AC (`doomed` bit 2): identical `FnShort` signatures in a row (after the first) that make the next sample a predicted one.
pub const DOOMED_FN_REPEATS: u8 = 1;
/// Section 160R (`sidedefer`): process value of [`TrLimits::sidedefer`] (also the struct default): fewest exits an exit must have taken before it gets a side
/// trace (counted in report windows of `hot_exit` exits); 0 = off.
pub const SIDEDEFER_PROCESS: u32 = 0;
/// Section 160R (`sidedefer`): flag added to the threshold: only exits of side traces are deferred (exits of roots keep their immediate side trace).
pub const SIDEDEFER_SIDES: u32 = 1 << 20;
/// BUNDLE-C (`sbump`): process value of [`TrLimits::sbump`] (K3a: also the struct default): extra recursion unroll granted to the retry of a side attempt
/// whose previous attempt on the same exit ended `SideShort` inside inlined frames.
pub const SBUMP_PROCESS: u32 = 1;
/// Section 103.3 (`tfck`): process value of [`TrLimits::tfck`] (also the struct default).
pub const TFCK_PROCESS: u32 = 16;
/// Section 103.3 (`tfon`): process value of [`TrLimits::tfon`] (also the struct default).
pub const TFON_PROCESS: u32 = 1;
/// K3 (`fretry`): process value of [`TrLimits::fretry`] (also the struct default): the retry of a side attempt inside inlined frames whose previous attempt ended `SideShort` is not held to `framemin`.
pub const FRETRY_PROCESS: u32 = 1;
/// BUNDLE-D (`ccalls`): process value of [`TrLimits::ccalls`] (K3a: also the struct default). **1:** all 223 programs cycles 1.000 / instructions 0.999,
/// `corpus/class_middleclass` 0.890, `programs/metamethods` 0.933, `corpus/astar_jumper` 0.975, nothing above noise (docs/PERF.md "BUNDLE-D"); `ccalls=0` turns it off.
pub const CCALLS_PROCESS: u32 = 1;
/// BUNDLE-P P2 (`f2ifl`): process value of [`TrLimits::f2ifl`] (K3a: also the struct default). **1:** the float-to-integer guard behind `FFLOOR` is `cvttsd2si; cmp r, 1; jo` (docs/PERF.md "BUNDLE-P").
pub const F2IFL_PROCESS: u32 = 1;
/// Section 100.4 (`headoff`): process value of [`TrLimits::headoff`] (also the struct default), `asm::HEAD_OFFSET`.
pub const HEADOFF_PROCESS: u32 = 48;
/// Section 107 (`headadapt`): process value of [`TrLimits::headadapt`] (also the struct default).
pub const HEADADAPT_PROCESS: u32 = 0;
/// BUNDLE-Q (`t1q`): process value of [`TrLimits::t1q`] (K3a: also the struct default), a bit mask: **1** tier-1 `EQ` of two tables / userdata / functions answers raw-equal
/// and no-`__eq` pairs itself (inline: same payload, or both metatables absent / flagged without `__eq`; `jit_cmp` for the rest), **2** tier-1 `MOD` / `MODK` with a float
/// operand calls `jit_fmod` instead of leaving (docs/PERF.md "BUNDLE-Q"), **4** (BUNDLE-S) a tier-1 table read whose `__index` is a Lua function runs the handler as an in-place
/// frame of compiled code, **8** the same for `__newindex` stores (docs/PERF.md "BUNDLE-S"), **16** (BUNDLE-V) arithmetic / bitwise / unary metamethod frames (`Cold::ArithMm`, private
/// continuation entries), **32** `TAILCALL` inside a metamethod frame stays in compiled code, **64** the general `RETURN` (several / open results, vararg frames) of a metamethod frame
/// does (docs/PERF.md "BUNDLE-V"). Process value 125 = 1 + 4 + 8 + 16 + 32 + 64; a named value is clamped to 127.
pub const T1Q_PROCESS: u32 = 125;
/// R2 (`t1g`, docs/STUDY_RUNTIME_GAP.md): process value of [`TrLimits::t1g`] (also the struct default), a bit mask of the tier-1 generic-`for` paths:
/// **1** `CLOSE` skips its helper when nothing is open at or above its level (no open upvalue there, no to-be-closed variable registered), **2** `TFORCALL`
/// of the base library's `next` over a table calls the lean helper `jit_tfor_next` (no `savedpc`, no frame reload, no hook re-test: it cannot call, raise or
/// allocate) and falls back to `jit_tforcall` for anything it does not answer. Bit 7 (0x80) = named explicitly (then it also applies with
/// `RUSTYNAIL_JIT_TRACE=off`, which otherwise stays J4 exactly). **4** (section 77.14) `TFORCALL` of a compiled Lua closure iterator is a flat frame push;
/// on since section 82.1, whose per-iterator families keep the polymorphic heads it exposed (iter_pipeline) from being blacklisted.
pub const T1G_PROCESS: u32 = 7;
/// Section 82.1 (`pfam`): the default of [`TrLimits::pfam`]: 24 = eight members per generic-`for` head, keys with the upvalue closures' prototypes,
/// families switched on by a second iterator key (0 = off: one root per loop head).
pub const PFAM_PROCESS: u32 = 88;

/// Section 127B.1 (`pfam` bit 6): the `FamInfo::a` of a function-entry family: the key is the running closure (the frame's function slot), not
/// `R[A]`; with `deep` it mixes the prototypes of the closure's upvalue closures (`filter(pred, src)`'s `pred` and `src`).
pub const FAM_FN: u8 = 255;

/// Section 127B.1: entries of a family dispatch cache besides the first (four in all: pipelines nest three or four stages of one prototype).
pub const FAM_CACHE_MORE: usize = 3;

/// Section 127B.1: does the closure `v` of a [`FAM_FN`] head want its family on: some upvalue holds a Lua closure of another prototype (a stage of a
/// closure pipeline: `filter(pred, src)`), and none holds a closure of its own prototype (a recursive local function reads itself from an upvalue;
/// its native self-calls would go through the dispatch stub: `lua_interp` +2.4 %).
fn fnfam_wanted(v: &rn_core::value::Value) -> bool {
    let Some(cl) = v.as_lclosure() else {
        return false;
    };
    let me = cl.proto().as_ptr() as usize;
    let mut other = false;
    for i in 0..cl.nupvalues() {
        if let Some(u) = cl.upval(i).get().as_lclosure() {
            if u.proto().as_ptr() as usize == me && !mutants::active("fnfam_recursive") {
                return false;
            }
            other = true;
        }
    }
    other || mutants::active("fnfam_any_fn")
}

/// Section 127B.2 (`closrec`): the number of upvalues of the prototype at `p` (a constant of a trace: alive while the trace is).
pub(crate) fn closure_upvals(p: u64) -> usize {
    // SAFETY: `p` is the child prototype the recorder took from the parent prototype's `protos` (kept alive by it).
    unsafe {
        (*(p as usize as *const rn_core::func::Proto))
            .upvalue_descs()
            .len()
    }
}

/// Section 127B.2: the helper of `LIB closure`: a new Lua closure of the prototype `args[0]` whose upvalues are closed and hold the values
/// `args[1]` / `args[2]` (types in `fl`, 4 bits each: 1 integer, 2 float, 3 short string, 4 long string, 5 table, 6 Lua closure), as
/// `push_closure` + the frame's `RETURN` closing them would leave it. 0 ("did nothing": the trace exits before the instruction) when the
/// collector's debt says no or an allocation fails. No collector step, no Lua code.
///
/// # Safety
/// `args[0]` is a live prototype; the values are live objects of the types `fl` says.
pub(crate) unsafe fn closure_core(st: &mut State, fl: u32, args: [u64; 3]) -> u64 {
    use rn_core::value::{ctb, Value};
    // SAFETY: caller contract.
    let sub =
        unsafe { rn_core::value::Gc::from_raw(args[0] as usize as *mut rn_core::func::Proto) };
    let nup = sub.upvalue_descs().len();
    // (section 129B.1: the first two upvalues; `CLUPV` helpers right behind set the others, which stay null until then: nothing collects in
    // between, and the collector skips null upvalue slots of a closure being built)
    let first = nup.min(2);
    let fresh = (0..first).filter(|&j| (fl >> (4 * j)) & 15 != 7).count();
    let bytes =
        rn_core::func::lclosure_bytes(nup) + fresh * std::mem::size_of::<rn_core::func::UpVal>();
    if !st.heap().jit_alloc_ok(bytes) {
        return 0;
    }
    let mut vals = [Value::NIL; 2];
    for (j, v) in vals.iter_mut().enumerate().take(first) {
        if (fl >> (4 * j)) & 15 == 7 {
            continue; // (an inherited `UpVal`, set below)
        }
        let tag = match (fl >> (4 * j)) & 15 {
            1 => rn_core::value::LUA_VNUMINT,
            2 => rn_core::value::LUA_VNUMFLT,
            3 => rn_core::value::LUA_VSHRSTR,
            4 => rn_core::value::LUA_VLNGSTR,
            5 => rn_core::value::LUA_VTABLE,
            6 => rn_core::value::LUA_VLCL,
            _ => return 0,
        };
        let tag = if matches!((fl >> (4 * j)) & 15, 1 | 2) {
            u64::from(tag)
        } else {
            u64::from(ctb(tag))
        };
        // SAFETY: `Value` is `repr(C)` `{ tag word, payload }`; caller contract for the payload.
        *v = unsafe { std::mem::transmute::<[u64; 2], Value>([tag, args[1 + j]]) };
    }
    let heap = st.heap();
    let Ok(ncl) = heap.new_lclosure(nup) else {
        return 0;
    };
    // SAFETY: `ncl` has `nup` upvalue slots; nothing below collects (no collector step in a helper), so the unanchored closure survives.
    unsafe { ncl.set_proto(sub) };
    sub.note_closure();
    for (j, v) in vals.iter().enumerate().take(first) {
        let uv = if (fl >> (4 * j)) & 15 == 7 {
            // SAFETY: caller contract: the enclosing closure's live `UpVal` (its `UREF`).
            let uv = unsafe {
                rn_core::value::Gc::from_raw(args[1 + j] as usize as *mut rn_core::func::UpVal)
            };
            if mutants::active("closrec_inherit_copy") {
                // (mutant: a closed copy instead of the shared `UpVal`)
                let Ok(c) = heap.new_upval_closed(uv.get()) else {
                    return 0;
                };
                c
            } else {
                uv
            }
        } else {
            let Ok(uv) = heap.new_upval_closed(*v) else {
                return 0;
            };
            uv
        };
        ncl.set_upval(heap, j, uv);
    }
    ncl.as_ptr() as u64
}

/// Section 129B.1: the helper of `LIB CLUPV`: upvalue `fl >> 8` of the closure `args[0]` (built by `closure_core` right before) becomes a closed
/// upvalue holding `args[1]` (type code `fl & 15` as for `closure_core`) or the inherited `UpVal` `args[1]` (code 7); index 255 marks the closure
/// as made by the main chunk. Returns the closure, 0 when an allocation fails. No collector step, no Lua code.
///
/// # Safety
/// `args[0]` is the closure under construction; the value is a live object of the type the code says.
pub(crate) unsafe fn closure_upv_core(st: &mut State, fl: u32, args: [u64; 3]) -> u64 {
    use rn_core::value::{ctb, Value};
    // SAFETY: caller contract.
    let ncl =
        unsafe { rn_core::value::Gc::from_raw(args[0] as usize as *mut rn_core::func::LClosure) };
    let j = (fl >> 8) as usize;
    if j == 255 {
        ncl.set_mainmade();
        return args[0];
    }
    if j >= ncl.nupvalues() {
        return 0;
    }
    let code = fl & 15;
    let heap = st.heap();
    let uv = if code == 7 {
        // SAFETY: caller contract: the enclosing closure's live `UpVal`.
        unsafe { rn_core::value::Gc::from_raw(args[1] as usize as *mut rn_core::func::UpVal) }
    } else {
        let tag = match code {
            1 => rn_core::value::LUA_VNUMINT,
            2 => rn_core::value::LUA_VNUMFLT,
            3 => rn_core::value::LUA_VSHRSTR,
            4 => rn_core::value::LUA_VLNGSTR,
            5 => rn_core::value::LUA_VTABLE,
            6 => rn_core::value::LUA_VLCL,
            _ => return 0,
        };
        let tag = if matches!(code, 1 | 2) {
            u64::from(tag)
        } else {
            u64::from(ctb(tag))
        };
        if !heap.jit_alloc_ok(std::mem::size_of::<rn_core::func::UpVal>()) {
            return 0;
        }
        // SAFETY: `Value` is `repr(C)` `{ tag word, payload }`; caller contract for the payload.
        let v = unsafe { std::mem::transmute::<[u64; 2], Value>([tag, args[1]]) };
        let Ok(uv) = heap.new_upval_closed(v) else {
            return 0;
        };
        uv
    };
    ncl.set_upval(heap, j, uv);
    args[0]
}

/// Section 82.1 / 127B.1: the value a family is keyed by in frame `ci`: `R[A]` (the iterator), or the frame's closure for [`FAM_FN`].
fn fam_value(st: &rn_core::state::State, ci: Ci, a: u8) -> rn_core::value::Value {
    let func = ci.r().func.0;
    if a == FAM_FN {
        st.get(rn_core::state::StkId(func))
    } else {
        st.get(rn_core::state::StkId(func + 1 + usize::from(a)))
    }
}
/// BUNDLE-S S2 (`amt`): process value of [`TrLimits::amt`] (K3a: also the struct default). **1:** array reads / stores of tables with a metatable are recorded (docs/PERF.md "BUNDLE-S").
pub const AMT_PROCESS: u32 = 1;
/// BUNDLE-D (`armm`): process value of [`TrLimits::armm`] (K3a: the process value is also the struct default). **0:** `programs/metamethods` 2.24x cycles (the tier-1 continuation keeps the loop out of the trace), nothing gains (docs/PERF.md "BUNDLE-D").
/// Superseded by `t1q` bit 4 (BUNDLE-V: the same machinery with private continuation entries, no formation effect, `classic_vector` 0.67); the limit itself stays 0.
pub const ARMM_PROCESS: u32 = 0;
/// BUNDLE-D (`sbump2`): process value of [`TrLimits::sbump2`] (K3a: the process value is also the struct default). **0:** `corpus/class_middleclass` 1.008, `awfy/list` +22 %, `awfy/towers` +22 % (docs/PERF.md "BUNDLE-D").
pub const SBUMP2_PROCESS: u32 = 0;
/// BUNDLE-F (`stitch0`): process value of [`TrLimits::stitch0`] (K3a: the process value is also the struct default): a side recording that would stitch after 0 bytecodes is refused.
pub const STITCH0_PROCESS: u32 = 1;
/// BUNDLE-F (`fibdiet`): process value of [`TrLimits::fibdiet`] (K3a: the process value is also the struct default), a bit mask of the pieces of the slimmer native-recursion call protocol.
pub const FIBDIET_PROCESS: u32 = 0;
/// BUNDLE-G (`chaindepth`): process value of [`TrLimits::chaindepth`] (0 = unlimited chains). **4:** no program of the 223 changes by a single instruction, fdisp / mdisp K = 16..32 -5 .. -40 % cycles (docs/PERF.md "BUNDLE-G").
pub const CHAINDEPTH_PROCESS: u32 = 4;
/// BUNDLE-C (`fnpromo`): process value of [`TrLimits::fnpromo`] (K3a: also the struct default).
pub const FNPROMO_PROCESS: u32 = 6;
/// BUNDLE-C (`fnpromow`): process value of [`TrLimits::fnpromow`].
pub const FNPROMOW_PROCESS: u32 = 3;
/// K6 (`fnself`): process value of [`TrLimits::fnself`].
pub const FNSELF_PROCESS: u32 = 16;
/// K2 (`fnrec`): process value of [`TrLimits::fnrec`].
pub const FNREC_PROCESS: u32 = 4;
/// C36 (`second`): process value of [`TrLimits::second`] (K3a: also the struct default): the second chances of a head lost to a transient (bit 0 abort-count retry after `LeaveFrame`, bit 1 first identical re-record kept).
pub const SECOND_PROCESS: u32 = 3;
/// C39 (`innerretry`): process value of [`TrLimits::innerretry`] (K3a: also the struct default): retry rounds of a head blacklisted by `InnerLoop` aborts.
pub const INNERRETRY_PROCESS: u32 = 6;
/// C39 follow-up: extra doublings of the wait of every `innerretry` round (x4): a round costs one aborted recording and, when it succeeds,
/// a compile of a loop the first rounds could not record; the wait amortises that over the interpreted back-edges (apps/expr_lang: the 2nd
/// round, after 8k back-edges, installed an ineffective 84 KB root: +30 % instructions in a 100 ms program; lua_lexer runs 10^6 back-edges).
pub const INNERRETRY_WAIT_SHIFT: u8 = 2;
/// C38 (`sidenest`): process value of [`TrLimits::sidenest`] (K3a: also the struct default): a side trace that reaches a callee loop head with a root trace ends with a linking exit.
pub const SIDENEST_PROCESS: u32 = 1;

/// Section 158L (`leafdepth`): process value of [`TrLimits::leafdepth`] (also the struct default).
pub const LEAFDEPTH_PROCESS: u32 = 7;
/// Section 153E (`nestkeep`): process value of [`TrLimits::nestkeep`] (also the struct default).
pub const NESTKEEP_PROCESS: u32 = 1;
/// DYNMASK: process default of [`TrLimits::dynmask`] (a dynamic short-string key is looked up with the hash mask and node vector read from the table at run time: no `lsizenode` guard, a load that misses reads a static nil node instead of exiting; K3a: also the struct default).
pub const DYNMASK_PROCESS: u32 = 1;
/// BUNDLE-M item C1: process default of [`TrLimits::lockstep`] (0 = the recorder's lockstep cross-check (TR17) is off in a process; 1 = every recording; K >= 2 = one recording in K; the struct default, used by the tests, is 1; `+verify` and debug builds always run it).
pub const LOCKSTEP_PROCESS: u32 = 0;
/// BUNDLE-T1I: process default of [`TrLimits::t1inline`] (bit mask of the built-ins the tier-1 `CALL` / `TAILCALL` templates run inline, see `lower::t1inline::B_*`; 2047 = all rows (H2a added `setmetatable`: 1024; 1023 before), the default since C36: the `math.floor` bit used to cost `heldout/bigint_rsa` 1.3x through spare-`CallInfo` entry failures (cured by `cispare`, docs/JIT_PARKED.md C36); `t1inline=1021` leaves floor out, `t1inline=0` turns the feature off. The struct default, used by the tests, is 0.
pub const T1INLINE_PROCESS: u32 = 2047;
/// P2: process defaults of [`TrLimits::ineffcover`] and [`TrLimits::typesides`] (K3a: also the struct default).
pub const INEFFCOVER_PROCESS: u32 = 1;
pub const TYPESIDES_PROCESS: u32 = 1;
/// P-G: `TrLimits::warm` of the process configuration.
pub const DEFAULT_WARM: u32 = 1_200_000;
/// BUNDLE-1: process default of [`TrLimits::wgate`] (back-edges).
pub const WGATE_PROCESS: u32 = 30_000;
/// BUNDLE-1: process default of [`TrLimits::tailhook`].
pub const TAILHOOK_PROCESS: u32 = 1;
/// S2 (docs/JIT_TRACE.md section 64): process default of [`TrLimits::wgcall`] (0 = off).
pub const WGCALL_PROCESS: u32 = 0;
/// BUNDLE-C (`t1ccall`): process default of [`TrLimits::t1ccall`] (lean tier-1 call of light C functions).
pub const T1CCALL_PROCESS: u32 = 0;
/// Section 105.4 (`t1cowrap`): process default of [`TrLimits::t1cowrap`] (also the struct default).
pub const T1COWRAP_PROCESS: u32 = 0;
/// BUNDLE-C (`tfmt`): process default of [`TrLimits::tfmt`] (`string.format` of simple constant formats recorded).
pub const TFMT_PROCESS: u32 = 1;
/// BUNDLE-N: process default of [`TrLimits::retf`] = 3: bit 0 (1) = `RETF` in side recordings (the root frame is popped and the recording goes on in the caller), bit 1 (2) = the
/// frame-linking exit of a side trace is an inline stub (the "re-push"); bit 2 (4) = function-entry families stays OFF (regresses native-recursion families, docs/JIT_PARKED.md C38).
/// Flipped from 2 to 3 on 2026-11-10 with `retfmax` 1 (docs/PERF.md "RETF flip"); the lua_lexer gate of the N3 plan was waived. Section 77.7: 179 =
/// 3 | 16 | 32 | 128 (self-recursion pops into a numeric / `while` loop of the caller).
pub const RETF_PROCESS: u32 = 179;
/// BUNDLE-N: process default of [`TrLimits::retfmax`].
pub const RETFMAX_PROCESS: u32 = 1;
/// BUNDLE-V V2 (`upbar`): process value of [`TrLimits::upbar`] (K3a: also the struct default). **1:** `SETUPVAL` of a collectable value into an upvalue cell is recorded
/// (`USTORE` + `TBAR` with the upvalue write barrier); 0 = the recording aborts `Nyi(Setupval)` as before.
pub const UPBAR_PROCESS: u32 = 1;
/// BUNDLE-H / BUNDLE-R (`libcall`): process default of [`TrLimits::libcall`] (**1023** after BUNDLE-R; 7 in BUNDLE-H). Bit 0 = the missing library calls recorded: n-ary `string.char`, `math.random()`,
/// `string.lower` / `upper` / `reverse`; bit 1 = lean direct entries of the `LIB` helpers; bit 2 = inline `type`, string compares and `math.random`; bit 3 = `string.rep` recorded; bit 4 = its result length
/// class is a guard on the computed length (side traces); bit 5 = `table.unpack` of a small table inline; bit 6 = `table.move` of a small range inline; bit 7 = `tonumber` of a non-numeral string;
/// bit 8 = concatenated string keys through `HREFV`; bit 9 = lean entry of `LIB find`; bit 10 (T8, section 44.2) = `string.find` with a pattern without captures (`LIB FINDP`); bit 11 = `string.match` with no capture or one string capture (`LIB FINDM` + `SUB`);
/// bit 12 = `table.concat(t)` (`LIB CONCAT`); bit 13 = `string.format` float / precision / sign items; bit 14 = `string.char` of four or five codes;
/// bit 15 = `string.gsub` with a string replacement (`LIB GSUB`); bit 16 = `string.match` with several captures (`LIB MATCHN`);
/// bit 17 = `string.find` with captures (`LIB FINDN`).
pub const LIBCALL_PROCESS: u32 = 262143;
/// BUNDLE-J (`centry`): a C-entered function root whose trace has fewer IR instructions than this does not repay the entry from C (the interpreter runs the
/// calls; measured: entering compiled code from C costs about 280 instructions per call more than the interpreter's own entry, so the light roots of `a > b` (6 IR), a `pcall`'d
/// function (5-23 IR), a coroutine body (19), a gsub callback (30) and the 46 IR roots of `serpent_ser` lose or gain nothing; the object comparators of `oop_mixins` (70, 76 IR) win
/// 0.7 x cycles; 60 is the break-even of the entry cost (about 20 bytecodes of the interpreter) against the bytecodes a root of that size covers).
pub const CENTRY_MIN_IR: u32 = 60;
/// BUNDLE-J (`centrywait`): a C-entered function is compiled with its head at its first hot event from C but entered only from its `CENTRY_WAIT`-th (a function that enters at once
/// shifts the recording order of the other roots: `corpus/msgpack_pure` +4 % instructions).
pub const CENTRY_WAIT: u32 = 8;
/// BUNDLE-J (`centry`): process default of [`TrLimits::centry`] (0 = off, 1 = on, 2 = also without the entry back-off).
pub const CENTRY_PROCESS: u32 = 2;
/// BUNDLE-N (`randinl`): process default of [`TrLimits::randinl`] (1 = `math.random()` / `math.random(m [, n])` of a trace draw from the generator inline: the xoshiro step on the closure's
/// four integer upvalues in machine code, the helper is the slow path).
pub const RANDINL_PROCESS: u32 = 1;
/// BUNDLE-H (`tnextinl`): process default of [`TrLimits::tnextinl`] (bit 0 = `TNEXT` is header-safe: the loops of `pairs` / `next` peel).
pub const TNEXTINL_PROCESS: u32 = 3;
/// BUNDLE-1: process default of [`TrLimits::hdrlib`].
pub const HDRLIB_PROCESS: u32 = 2;

/// J2-2: process default of [`TrLimits::deep`] (0 = off).
pub const DEEP_PROCESS: u32 = 8;

/// BUNDLE-2: process default of [`TrLimits::sinkmt`]. SINK-F: 1 (an exit inside inlined frames that names sunk tables gets a side trace now).
pub const SINKMT_PROCESS: u32 = 1;
/// BUNDLE-5: process default of [`TrLimits::sinkside`]: 4 = 3 without the fence on the end (202BK: `Exit` ends inside frames and stitched ends too); 3 = 2 plus (191AZ) the tables a side trace replays from its parent (`resink`) are sunk again in every side trace; 2 = sinking in the side traces that link back to a root frame only (BUNDLE-L: raytrace 0.91 x,
/// `classic_vector` 0.93 x, `cd` 0.97 x cycles; 1 = every side / stitched trace, which loses on `awfy/json` and `stream_closures`; 0 = off), docs/JIT_PARKED.md A8.
pub const SINKSIDE_PROCESS: u32 = 4;
/// Section 86.4 (`sinkseg`): process default of [`TrLimits::sinkseg`].
pub const SINKSEG_PROCESS: u32 = 0;
/// Section 127B.2 (`closrec`): process default of [`TrLimits::closrec`].
pub const CLOSREC_PROCESS: u32 = 3;
/// Section 129B (`fnineff`): default of [`TrLimits::fnineff`].
pub const FNINEFF_PROCESS: u32 = 1;
/// Section 129B (`sidefnh`): default of [`TrLimits::sidefnh`].
pub const SIDEFNH_PROCESS: u32 = 1;

/// Section 111A.5 (`sinkphi`): struct default of [`TrLimits::sinkphi`] (the test harness's configuration: code-identity tests pin it).
pub const SINKPHI_PROCESS: u32 = 0;
/// Section 129B.4: `sinkphi` in a process ([`TrConfig::apply_process_limits`]; the struct default [`SINKPHI_PROCESS`] stays 0).
pub const SINKPHI_PROCESS_ON: u32 = 1;
/// Section 111A.4 (`hdrbar`): process default of [`TrLimits::hdrbar`] (also the struct default). Section 124B.3: 9 = the peeled root loops,
/// kept only when the body reuses a tenth of the trace (havlak -8.4 %, stream_closures -3.5 %, the rest of the 26-program set within 1 %).
/// Section 131B.2: 25 = 9 + bit 4, the decline decided before the peel is built (raytrace -1.07 %, deltablue -0.34 % instructions).
/// Section 221: 57 = 25 + bit 5, small loops keep their peel (suite -1.3 % instructions).
pub const HDRBAR_PROCESS: u32 = 57;
/// Section 111A.3 (`sinkdead`): process default of [`TrLimits::sinkdead`].
pub const SINKDEAD_PROCESS: u32 = 1;
/// J1-2: process default of [`TrLimits::sinkstub`]. SINK-F: 1.
pub const SINKSTUB_PROCESS: u32 = 1;
/// Section 52 (`resink`): process default of [`TrLimits::resink`] (also the struct default).
pub const RESINK_PROCESS: u32 = 1;
/// Section 52 (`sinkmm`): process default of [`TrLimits::sinkmm`] (also the struct default).
pub const SINKMM_PROCESS: u32 = 1;
/// SINK-R: process default of [`TrLimits::sinkroot`] (2: the shape is demoted for the root head only).
pub const SINKROOT_PROCESS: u32 = 2;
/// BUNDLE-P: process value of [`TrLimits::hoptop`]: a root through which 98 % of the entries leave by one pre-roll site into a side trace (4 checks in a row) is a
/// trampoline and is flushed. Counters only. Measured top-site shares at the checks of the 223 benchmark programs: `oop_methods` 99 % (the one program that needs the
/// rule: 3.8x slower without it), `ecs_world` 99 % (fires, neutral), `scheme_interp` 96 %, `deltablue` 95 % (flushing those two moves them by 0.88x / 1.43x in
/// instructions, so they must stay below the limit); every other program is below 90 %.
pub const HOPTOP_PROCESS: u32 = 98;
/// BUNDLE-B item 3: process value of [`TrLimits::maxside`] (K3a: also the struct default; it was 64): live side traces per family. Past the 16th, a side trace
/// costs its recording and compile (about 150k cycles each) and hops through exits that tier 1 serves as cheaply (json: 202 side traces, 185 -> 165 Mcyc with
/// 16 and 169 in tier 1 alone; queens 163 -> 142, deltablue 120 -> 115; richards, cd, bounce, havlak unchanged within noise). 8 loses on bounce and richards.
pub const MAXSIDE_PROCESS: u32 = 16;
/// BUNDLE-O: process values of [`TrLimits::polyside`] / [`TrLimits::polywait`] / `polyframes` (K3a: also the struct default).
/// **`POLYSIDE_PROCESS` is 48 (on, user decision): the measured configuration `polyside=48` (with `polywait` 2, `polyframes` 2) took `class_middleclass` to
/// 0.40 x (corpus 0.955, the 173 existing programs 1.002) at the price of `awfy/queens` 1.09 x and `awfy/cd` 1.04 x (docs/JIT_TRACE_REF.md, BUNDLE-O).
/// Accepted because OO-style code is the realistic case. One constant (0) turns it off.**
pub const POLYSIDE_PROCESS: u32 = 48;
/// See [`POLYSIDE_PROCESS`].
pub const POLYWAIT_PROCESS: u32 = 2;
/// See [`POLYSIDE_PROCESS`].
pub const POLYFRAMES_PROCESS: u32 = 2;
/// Section 39.2 (T3, `heatside`): process values of [`TrLimits::heatside`] / [`TrLimits::heatwait`] / [`TrLimits::heatbudget`] (also the struct defaults).
/// **16** (docs/JIT_TRACE.md section 40.3; 48 in section 39.2 cost +3.8 % cycles on `awfy/richards`, 12 in section 40.2 cost `regex_nfa`).
pub const HEATSIDE_PROCESS: u32 = 16;
/// See [`HEATSIDE_PROCESS`].
pub const HEATWAIT_PROCESS: u32 = 16;
/// See [`HEATSIDE_PROCESS`].
pub const HEATBUDGET_PROCESS: u32 = 64;
/// Section 39.2 (T3): process value of [`TrLimits::heatdepth`] (also the struct default).
pub const HEATDEPTH_PROCESS: u32 = 8;
/// K4: process value of [`TrLimits::innerside`] (also the struct default).
pub const INNERSIDE_PROCESS: u32 = 1;
/// BUNDLE-S: process value of [`TrLimits::loopany`] (K3a: also the struct default): `while` / `repeat` loops of inlined callees are unrolled, guarded by
/// [`TrLimits::loopanymax`] (a family whose exits inside callee frames keep needing side traces loses its unrolled loops). `iter_pipeline` 557 -> 70 ms; the
/// unguarded `loopany=1` cost `heapsort` 1.48 x and `awfy/cd` 1.50 x (docs/JIT_PARKED.md A25). One constant (0) turns it off.
pub const LOOPANY_PROCESS: u32 = 1;
/// BUNDLE-L: process value of [`TrLimits::loopanymax`] (also the struct default). 4 until BUNDLE-L: since `laprune` the guard no longer storms `heapsort`, and 4 blocked
/// the unrolled loops of `containers_lru_heap` (0.94 x cycles with 48), `lua_lexer` (0.97 x), `awfy/json` (0.98 x ins 0.96), `stream_closures` (0.94 x instructions);
/// 0 and 16-32 lose on `real_dis_mips` / `awfy/cd` / `dijkstra_routes` (formation-dependent, docs/JIT_PARKED.md A25), 40-48 lose on none above 1 % instructions.
pub const LOOPANYMAX_PROCESS: u32 = 48;
/// BUNDLE-B item 2: process value of [`TrLimits::tset`] (the three inline store paths and, BUNDLE-G1, bit 3 = the inline integer-key hash probe of `GETTABLE`; K3a: also the struct default).
pub const TSET_PROCESS: u32 = 31;

/// Is the limit `key` named in the `RUSTYNAIL_JIT_TRACE_LIMITS` string `s` (exact key match of an item `key=value`; the items are separated
/// like in [`TrLimits::parse`])? A process default is skipped only for a knob that is named. (Before K1 this was a substring test:
/// `deepins=` switched the `deep` default off, `monwarm=` counted as `warm`.)
pub fn names_limit(s: Option<&str>, key: &str) -> bool {
    s.is_some_and(|s| {
        s.split([' ', ','])
            .any(|w| w.split_once('=').map_or(w, |(k, _)| k) == key)
    })
}

/// `RUSTYNAIL_JIT_TRACE_LIMITS` (7.10).
///
/// **K3a: `TrLimits::default()` is the shipped configuration.** Every knob has the value of its `*_PROCESS` constant, so the tests (which start from
/// the default and name only what they vary) run the configuration that ships. Three knobs differ between a process and the default and are set by
/// [`TrConfig::apply_process_limits`] unless the limits string names them: `sidemin` (a start gate: 0 in tests, the twin programs are tiny), `wgate` (the
/// work-budget start gate: 0 in tests) and `lockstep` (the recorder cross-check: an assert-only oracle that does not change what is recorded; 1 in tests,
/// [`LOCKSTEP_PROCESS`] = 0 in a process). Field docs that say "struct default 0" were written before K3a and mean the old OFF default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrLimitsVals {
    /// Traces per state; reaching it flushes all of them (global penalty).
    pub maxtrace: u32,
    /// IR instructions per recording.
    pub maxrecord: u32,
    /// Snapshots per recording.
    pub maxsnap: u32,
    /// Side traces per root.
    pub maxside: u32,
    /// BUNDLE-O: side traces a family may hold beyond `maxside` (0 = none: the cap is hard). A family that is full defers an exit instead of
    /// blacklisting it: the exit reports again after every `hot_exit` more exits, and once it has been deferred `polywait` times (it has
    /// taken about `polywait * hot_exit` exits, deterministic) it gets a side trace if the family holds fewer than `maxside + polyside`.
    /// Polymorphic call sites (4 receiver classes) need one side trace per case; a flat cap of 16 left them in the interpreter.
    pub polyside: u32,
    /// See `polyside`: deferrals of a capped exit before it may exceed `maxside`.
    pub polywait: u32,
    /// Section 39.2 (T3): side traces a family may hold beyond `maxside` for exits that keep coming back after the family is full (any exit, not only
    /// the dispatch guards of `polyside`): such an exit is deferred (re-armed, no fault) instead of blacklisted, and once it has been reported
    /// `heatwait` times since the family filled up (about `heatwait * hot_exit` more exits, deterministic) it gets a side trace if the family holds
    /// fewer than `maxside + heatside` and the state has granted fewer than `heatbudget` such side traces. 0 = off (the hard cap). Default
    /// [`HEATSIDE_PROCESS`].
    pub heatside: u32,
    /// See `heatside`: reports of a capped exit before it may exceed `maxside` (default [`HEATWAIT_PROCESS`]).
    pub heatwait: u32,
    /// See `heatside`: side traces beyond `maxside` the `heatside` rule may grant in a state (a compile budget; default [`HEATBUDGET_PROCESS`]).
    pub heatbudget: u32,
    /// See `heatside`: an exit whose trace lies more than this many side links below its family root gets no grant (a chain that keeps re-exiting:
    /// `corpus2/dev/expr_compiler` grew a 48-link chain at one pc and lost 18 % instructions; default [`HEATDEPTH_PROCESS`]).
    pub heatdepth: u32,
    /// See `polyside`: only an exit that lies in at least `polyframes` inlined frames may exceed `maxside` (0 = any exit): the outcomes of branches
    /// inside the bodies of inlined methods (several receiver classes, each with its own paths).
    pub polyframes: u32,
    /// K4 (`innerside`): side recordings of a family that aborted `InnerLoop` (the path of an exit inside inlined frames reaches a loop of a callee
    /// frame) before the family gets no further side recording at exits inside inlined frames (0 = no such guard). A recursive function that
    /// contains a loop (`apps/expr_lang`'s `eval`: a loop trace whose every inlined recursion level ends in the loop of the next one) fails 55 of
    /// 184 side recordings that way, each costing a recording and nothing in return; the exits stay in tier 1.
    pub innerside: u32,
    /// Inlining depth.
    pub maxdepth: u32,
    /// Recursion unroll.
    pub unroll: u32,
    /// F2a: fewest bytecodes of a side trace (shorter ones are not installed, see `AbortReason::SideShort`); 0 = no
    /// minimum (the default of this struct, used by the tests). **P-F: the process default (`TrConfig::from_env`) is
    /// [`SIDEMIN_PROCESS`]**: a path of fewer bytecodes is cheaper in tier 1 than behind a side-trace hop (docs/JIT_TRACE_REF.md
    /// "P-F decisions and results").
    pub sidemin: u32,
    /// F2b: linking level. 0: the prototype's `InnerLoop` abort; 1 (default): a root recording that reaches an inner
    /// loop head of its own frame that has a root trace ends with a link into it (7.8 "Nests"); 2: also linking exits
    /// from inlined frames (heapsort's `sift`), which measured slower than the status quo (docs/JIT_TRACE_REF.md "F2b").
    pub nest: u32,
    /// F2b: stitching at C calls needs at least this many recorded bytecodes before the call (0: off).
    pub stitchmin: u32,
    /// P-E: backward edges of inlined callees' loops unrolled per recording (0: such a loop aborts `InnerLoop`).
    pub loopunroll: u32,
    /// P-E2: function-entry roots (pc 0 of a loop-free, non-vararg prototype that makes calls is a trace head); 0 = off.
    pub fnroot: u32,
    /// P-M3: native self-recursion (a function-entry root whose first self-call is a native frame push that jumps back
    /// to the trace head); 0 = off (the struct default; the process default is [`RECNAT_PROCESS`] = 1, P-M4). Implies the function-entry heads (like `fnroot`) but not the generic function roots.
    pub recnat: u32,
    /// BUNDLE-E (test knob, default 0, never set by a process default): continuation heads of `recany` also record for a prototype
    /// in which any recording observed a self-call (1), and its recordings may end in native returns (2). Reproduces the loop-recursion
    /// shapes of awfy `queens` that the deterministic work gate does not reach; see "BUNDLE-E decisions and results".
    pub contok: u32,
    /// R2: native recursion for any callee load (`SELF` methods, `GETTABUP` / `GETFIELD` globals and fields, not only `GETUPVAL`),
    /// native `RETURN0`, loops of recursive functions (implies function-entry heads for functions with loops) (0 = as P-M3:
    /// upvalue-loaded callees and `RETURN1` only).
    pub recany: u32,
    /// R2: a side trace entered with virtual frames that needs more stack / spare `CallInfo` nodes than its parent's checks guarantee checks
    /// them itself at its start (0 = the `Compile(side-room)` abort).
    pub siderooms: u32,
    /// R2: a store into an existing hash node that holds nil (a field that was assigned `nil` and is set again) is recorded
    /// (0 = the `Insert` abort).
    pub nilstore: u32,
    /// P-E2: fewest bytecodes a function-entry recording must execute.
    pub fnmin: u32,
    /// M1: `while` / `repeat` loops of inlined callees are unrolled (0 = the `InnerLoop` abort; struct default 0, process default [`LOOPANY_PROCESS`] = 1, guarded by `loopanymax`: unrolled loops of data-dependent trip count exit-storm, see docs).
    pub loopany: u32,
    /// Guard of `loopany`: side-trace attempts at exits inside an inlined callee frame that a family with unrolled callee loops may take before
    /// the family is flushed and its loops (site = callee prototype, loop head pc) are never unrolled again (they abort `InnerLoop` like with
    /// `loopany=0`). A callee loop of constant trip count leaves one such exit, one of data-dependent trip count one per distinct count.
    pub loopanymax: u32,
    /// BUNDLE-P: when the `loopany` guard fires and the family root unrolled no callee loop itself (only side traces did), flush only the side traces that
    /// unrolled (with their subtrees) and keep the root; a root that unrolled (the `heapsort` shape) still flushes the whole family (0 = always the family;
    /// default [`LAPRUNE_PROCESS`] (process and tests)).
    pub laprune: u32,
    /// C36: when the persistent-entry-failure rule fires for a trace that needs spare `CallInfo` nodes (`TR6b`: an inlined native call) and the frame lacks them (tier 1 that
    /// inlines a built-in never makes the real call that would have allocated them), allocate them, reset the head's failure account and keep the trace
    /// (0 = flush and re-record, which compiles to the same code and blacklists the head; default [`CISPARE_PROCESS`] (process and tests)). K4: bit 1 = that rule, bit 2 =
    /// the check at the entry of a root repairs the chain in place (`jit_tr_ci_spare_root`) instead of booking an entry failure.
    pub cispare: u32,
    /// BUNDLE-L: closure-identity reuse in the callee guard of inlined calls (see [`CLOREUSE_PROCESS`]; 0 = the `EQREF closure, proto` guard of before).
    pub cloreuse: u32,
    /// M1: the least number of recorded steps of such a side trace.
    pub sidestitchmin: u32,
    /// T3: the tier-1 `GETFIELD` / `SELF` / `GETTABUP` templates probe this many `__index` tables (instance -> class -> base class ...) inline (0 = the `jit_get` helper).
    pub t3idx: u32,
    /// BUNDLE-T1I: bit mask of the built-ins the tier-1 `CALL` template runs inline (bit 0 `type`, 1 `math.floor`, 2 `math.abs`, 3 `math.max`,
    /// 4 `math.min`, 5 `math.sqrt`, 6 `string.byte`, 7 `string.len`, 8 `select('#', ...)`, 9 `rawlen`; 0 = the `jit_call` helper for all).
    pub t1inline: u32,
    /// BUNDLE-M C1: the recorder's lockstep cross-check (TR17: the IR so far is run on a model and compared with the VM after every
    /// recorded instruction). 1 = every recording (struct default, tests), 0 = none, K >= 2 = every K-th recording of the process.
    /// `+verify` (and `debug_assertions`) force it on. The recorder's own bookkeeping that the lockstep used to drive (model handles of
    /// new tables, the element budget `Charge`, the `NEWREF` hash image) runs in both modes, so the recorded IR is identical.
    pub lockstep: u32,
    /// DYNMASK: dynamic short-string keys (`t[k]`, `k` an SSA value) use `HREFV` with `HREF_DYN` (the table is the operand; the node-vector size and the node
    /// pointer are read at run time, so a rehash between iterations does not exit) and a load of an absent key reads a static nil node (`HREF_NIL`)
    /// instead of recording the key's identity; a store of an absent dynamic key is the `NEWREF` helper. 0 = the `lsizenode`-guarded form (default [`DYNMASK_PROCESS`], in a process and in the tests).
    pub dynmask: u32,

    /// P2: the ineffective-trace rule counts only the pre-roll exits that leave the trace (no side trace attached to the exit,
    /// or a type-guard exit, which keeps the ping-pong rule of F2a); an exit that continues in a side trace is coverage, not
    /// a failed entry (0 = as before). A root whose tree still grows is not flushed by `Ineffective`; the exit-storm and
    /// hard-backstop rules still end pathological cases (see [`pre_exit_check`]).
    pub ineffcover: u32,
    /// P2: a hot type-guard exit of a rolled root or of a side trace gets a side trace too (0 = it flushes the family, `Rerec`).
    pub typesides: u32,
    /// BUNDLE-P: the deterministic hop rule (counters only): the percent of a root's entries that leave through ONE pre-roll site into a side trace
    /// (a trampoline root) from which the root is ineffective, `HOP_STREAK` checks in a row (0 = off: the struct default; [`HOPTOP_PROCESS`] in a process).
    pub hoptop: u32,
    /// C36: second chances for heads lost to a transient, once per head (bit 0: a head blacklisted by the abort count whose last abort was `LeaveFrame` waits `64 << MAX_ABORTS`
    /// back-edges, a different phase of the counter trigger, and has two more attempts, [`second_retry_due`]; bit 1: the first identical re-record of a head, after a flush
    /// by a hot exit or entry failures, is installed instead of blacklisting the head, [`ident_keep_due`]; 0 = both blacklist; default [`SECOND_PROCESS`] (process and tests)).
    pub second: u32,
    /// Section 88.9 (`rerootfam`): `reroot` does not fire on a root whose family has at least this many side traces (0 = no limit).
    pub rerootfam: u32,
    /// Section 92.1 (`sretry`): an exit whose second side attempt ended `SideShort` is not blacklisted: it waits `sretry` report windows (`hot_exit`
    /// exits each, at most 255) and the third attempt is not held to `sidemin` (0 = off: the second `SideShort` blacklists the exit).
    pub sretry: u32,
    /// Section 92.2 (`libsite`): the outcome guards of a `LIB` helper (`NE %find, 1` "found", any guard against a value other than 0) are ordinary
    /// exit sites with side traces, not allocation sites (0 = off: every `NE %lib, k` guard is an allocation site).
    pub libsite: u32,
    /// Section 92.3 (`rerootgain`): `reroot` fires only when the side trace's path promises `rerootgain` percent of the old root's completed
    /// iterations: `(c - x) * 100 >= (e - p) * rerootgain`, `c` the entries of the busiest pre-roll site's side trace, `x` the exits of that side
    /// trace, `e` the root's entries and `p` its pre-roll exits (0 = no condition).
    pub rerootgain: u32,
    /// Section 94.2 (`rerootfn`): 1 = `reroot` also fires on function-entry and continuation roots (as before 94.2); 0 = loop roots only (a function
    /// root's pre-roll share counts the exits of the loops it inlines, stream_closures +13 .. +17 %).
    pub rerootfn: u32,
    /// BUNDLE-C: a side recording that starts inside inlined frames at an exit whose previous attempt ended `SideShort` gets `sbump` more recursion unrolls
    /// ([`SideStart::ubump`]). The common case: a stitch exit at the recursion limit; a side trace starting AT the limit stitches again at its first call and is too short
    /// by construction, so the exit is blacklisted and storms in tier 1 (`regex_nfa`: two exits of 1 M each). 0 = off; default [`SBUMP_PROCESS`] (process and tests).
    pub sbump: u32,
    /// K3: a side recording that starts inside inlined frames at an exit whose previous attempt ended `SideShort` (an exit that stayed hot: it was taken
    /// another `fck x hot_exit` times) is not held to `framemin` (0 = off; default [`FRETRY_PROCESS`]). The first attempt keeps the cost control of H1.
    pub fretry: u32,
    /// BUNDLE-D (`ccalls`): the `LIB CCALLS` C-stack check is inline loads and a compare (the helper stays the slow path that answers 0 near the limit) (default [`CCALLS_PROCESS`], in a process and in the tests).
    pub ccalls: u32,
    /// BUNDLE-Q (`t1q`): bit mask of the tier-1 exits removed (1 = `EQ` of objects without a real `__eq` call, 2 = float `MOD`, 4 = BUNDLE-S `__index` Lua function frames, 8 = BUNDLE-S `__newindex` Lua function frames); bit 7 (0x80) = named explicitly (then it also applies
    /// with `RUSTYNAIL_JIT_TRACE=off`, which otherwise stays J4 exactly) (default [`T1Q_PROCESS`]).
    pub t1q: u32,
    /// Section 77.17 (`polyhead`): `Ineffective` flushes of a loop head whose traces inlined different prototypes are not counted as repeats (at
    /// most this many; each backs off `hot * 16`); 0 = Q3 as before (the second `Ineffective` flush blacklists).
    pub polyhead: u32,
    /// Section 82.1 (`pfam`): per-iterator trace families at generic-`for` loop heads. Bits 0-3: the most members (root traces) one head keeps, each keyed
    /// by the iterator function the loop calls (a Lua closure's prototype, a C function's address); 0 = off (one root per head, as before). Bit 4: the key
    /// also holds the prototypes of the iterator closure's upvalue closures (one level: `map(f, src)`'s `f` and `src`). Bit 6 (section 127B.1,
    /// `fnfam`): the function-entry head of a closure that calls its upvalues gets a family too, keyed by the running closure ([`FAM_FN`]).
    /// Default [`PFAM_PROCESS`].
    pub pfam: u32,
    /// R2 (`t1g`): bit mask of the tier-1 generic-`for` paths (1 = `CLOSE` without its helper when nothing is open, 2 = `TFORCALL` of `next` through the lean
    /// helper, 4 = section 77.14: `TFORCALL` of a compiled Lua closure iterator as a flat frame push, on since section 82.1); bit 7 (0x80) = named explicitly (then it also applies with `RUSTYNAIL_JIT_TRACE=off`) (default [`T1G_PROCESS`]).
    pub t1g: u32,
    /// BUNDLE-S S2 (`amt`): array reads and stores of a table that has a metatable are recorded (a non-nil element is a raw access; a nil element needs the flag guard of `__index` / `__newindex`) (default [`AMT_PROCESS`]).
    pub amt: u32,
    /// BUNDLE-P P2 (`f2ifl`): `F2I_EXACT` of an `FFLOOR` result (already integral or NaN/inf/out of range) is `cvttsd2si; cmp r, 1; jo exit` (an exact `-2^63` result also exits: the guard is conservative there) (default [`F2IFL_PROCESS`]).
    pub f2ifl: u32,
    /// Section 100.4 (`headoff`): the byte offset of a trace's loop head inside its 64-byte line (`asm::Cx::head_pad`; 0..=63; docs/JIT_TRACE.md
    /// section 100.4 and `asm::HEAD_OFFSET` for the layout effects it decides) (default [`HEADOFF_PROCESS`]).
    pub headoff: u32,
    /// Section 107 (`headadapt`): a looping root trace gets copies of its loop body at other head offsets and the run time keeps the one that measures fastest
    /// (docs/JIT_TRACE.md section 107). Bits 0-1: the number of alternatives (0 = off, 1, 2, 3), bit 2: try them in the other order, bits 4-11: the margin a
    /// variant must win by, in per mille (0 = 30), bits 12-13: variant + 1 forced (measurements), bit 14: cut the stays only, bit 15: the experiment starts at once and whatever its cost (tests). Default [`HEADADAPT_PROCESS`].
    pub headadapt: u32,
    /// BUNDLE-P P1 (`rearmside`): a rearmed tick also enters a young head (fewer than [`REARM_MIN_ENTRIES`] entries) whose family has this many installed side traces (0 = off; default [`REARMSIDE_PROCESS`]).
    pub rearmside: u32,
    /// C45 (`rearmclean`): 1 = `rearmside` only enters young heads of clean families (default [`REARMCLEAN_PROCESS`]); 0 = the plain rule.
    pub rearmclean: u32,
    /// BUNDLE-D (`armm`): tier 1 continues in compiled code after a Lua `__add/__sub/__mul/__div/__unm/...` metamethod returns (default [`ARMM_PROCESS`], in a process and in the tests).
    pub armm: u32,
    /// BUNDLE-D (`sbump2`): per-exit extra recursion unroll for side attempts that ended `Recursion`/`Depth` inside inlined frames, counter-bounded (default [`SBUMP2_PROCESS`], in a process and in the tests).
    pub sbump2: u32,
    /// BUNDLE-G (`chaindepth`): longest chain of callee-guard side traces (a megamorphic call site: link after link, each attached to the callee-guard exit of the previous
    /// one). A hot callee-guard exit at the end of a chain of this many links gets no further side trace (blacklisted: it stays an exit into tier 1), and the `chainre` re-order
    /// rule is unchanged. 0 = unlimited (struct default, [`CHAINDEPTH_PROCESS`] in a process).
    pub chaindepth: u32,
    /// BUNDLE-F (`stitch0`): 1 = a side recording of a function root with nothing recorded yet does not stitch (no chains of empty side traces; default [`STITCH0_PROCESS`] (process and tests)).
    pub stitch0: u32,
    /// BUNDLE-F (`fibdiet`): bit 0 = the room check after a native push computes from the register-held new function (no reload of the just-stored `ci.func`), bit 1 = fused callstatus test of a native return (default [`FIBDIET_PROCESS`], in a process and in the tests).
    pub fibdiet: u32,
    /// BUNDLE-C: per-site `fnroot`. A function-entry head of the recursion machinery (a probe, `fnroot=0`) that is about to be blacklisted by `FnShort` aborts (the
    /// function was entered from untraced code many times and never recursed) is promoted ONCE to a generic function-entry root of its prototype
    /// (what `fnroot=1` does to every function): the head gets a fresh abort budget and records as `fnroot` would. 0 = off; N = at most N promotions per state; default [`FNPROMO_PROCESS`] (process and tests).
    pub fnpromo: u32,
    /// BUNDLE-C: the promoted head waits `64 << fnpromow` entries before its first generic recording (a short program cannot repay a function root).
    pub fnpromow: u32,
    /// K6: `FnShort` budget of the function-entry head of a prototype whose closure reaches itself through an upvalue (`local function f .. f() ..`): a leaf-invocation sample says
    /// nothing about the recursion of such a function (most invocations of a tree recursion are leaves), so the head retries up to this many samples with a flat short wait before it
    /// is blacklisted. 0 = off (the budget of [`MAX_FN_SHORT`] and the doubling wait).
    pub fnself: u32,
    /// K2: a function-entry recording started while the same prototype is already running among the `fnrec` nearest caller frames (direct recursion through a method, a
    /// field or any other path than an upvalue: `self:permute(n1)`) marks the prototype `selfref` like [`TrLimits::fnself`] does for an upvalue: the `FnShort` leaf samples
    /// of its entry head get the extended budget. 0 = off (only the upvalue rule of K6).
    pub fnrec: u32,
    /// C39: retry rounds of a head blacklisted by two `InnerLoop` aborts in a row (a loop of an inlined callee the recording cannot unroll, or an inner loop of the root
    /// frame without a root trace). Each round waits `64 << (MAX_ABORTS + n)` back-edges (the loops of the callee may have got a trace, the guard of `loopany`
    /// may be satisfied, the callers of the loop may have another shape) and allows ONE attempt; an `InnerLoop` abort of that attempt ends the round. 0 = none
    /// (blacklisted for good, as before); default [`INNERRETRY_PROCESS`] (process and tests).
    pub innerretry: u32,
    /// C38 slice 1: 1 = a SIDE recording that reaches, inside an inlined callee frame, a loop head of that callee with a root trace ends with the frame-linking exit (as `nest=2` does for roots)
    /// instead of unrolling the loop (`loopany`) or aborting `InnerLoop`. Struct default 0, [`SIDENEST_PROCESS`] in a process.
    pub sidenest: u32,
    /// Section 153E: the nest rule (TR19b(a)) keeps the inner traces of a nest when a trace of an inner family inlines calls. The side traces of the
    /// inner root traces count too (the X5 test looked at the root traces only: an inner root that closes on the short path while its side traces inline the callees
    /// was flushed and the nest went to J4, whose region is not generated for a loop with calls).
    pub nestkeep: u32,
    /// Section 158L: bit 0 = a `CALL`, bit 1 = a metamethod call: the inlining depth limit (`maxdepth`) is lifted by ONE frame for a callee without calls (a leaf: no `CALL` / `TAILCALL` / `TFORCALL`
    /// in its code), a chain that ends at a leaf; a leaf cannot extend the chain, so the bound is `maxdepth + 1` frames and a recording that reaches the
    /// leaf is not aborted `Depth`.
    pub leafdepth: u32,
    /// C36: a root with at least `domn` entries since its trace was installed, of which `domtop` percent or more leave through ONE pre-roll site into a side trace for
    /// `HOP_STREAK` checks in a row, was recorded on a rare path of its loop: its family is flushed once (`FlushWhy::Dom`: no penalty counter, no identical-compile
    /// blacklisting) and the root is recorded again (0 = off; default [`DOMTOP_PROCESS`] (process and tests); `hoptop` stays the rule for the all-hopping trampoline).
    pub domtop: u32,
    /// C36: see `domtop`.
    pub domn: u32,
    /// Section 59: a root with at least `domn` entries since install, `reroot` percent or more of which leave through ONE pre-roll site into a side trace, is
    /// flushed once (no penalty) and re-recorded with a path constraint: a recording that follows the old root's path past the point where the side trace's
    /// path left it is dropped (no penalty, at most [`REROOT_TRIES`] times), so the new root takes the side trace's direction there. 0 = off; default
    /// [`REROOT_PROCESS`] (process and tests).
    pub reroot: u32,
    /// Section 59: the `reroot` rule fires only when all pre-roll exits together are at least `rerootall` percent of the entries (0 = no condition; default
    /// [`REROOTALL_PROCESS`]).
    pub rerootall: u32,
    /// Section 62: entries of a `reroot` re-record before the keep-or-revert check (0 = no check).
    pub rerootchk: u32,
    /// Section 62: keep a `reroot` re-record when its pre-roll exit percent is below `rerootkeep` percent of the flushed root's.
    pub rerootkeep: u32,
    /// P3: after an entry-failure flush of a root whose entry segment holds a callee identity guard (TR6d), the head is recorded again with callee guards kept out of the entry segment
    /// (0 = off; default [`NCALLEE_PROCESS`] (process and tests)).
    pub ncallee: u32,
    /// P3: a side trace of which `chainre` percent or more of at least `chainn` entries leave through its callee-guard exit into a child (a pass-through link of a
    /// megamorphic call chain), whose chain would visit fewer links per entry in hotness order, gets the child subtree flushed once per exit (the exit records the
    /// currently hot callee first). 0 = off; default [`CHAINRE_PROCESS`] (process and tests).
    pub chainre: u32,
    /// P3: see `chainre`.
    pub chainn: u32,
    /// Section 155H: a side trace whose guard exit becomes hot (the first report, `hot_exit` exits) while that exit alone took `sidereplace` percent or more of the
    /// side trace's entries since it was attached was recorded along a rare path (the path of the one execution that crossed its parent's threshold): it is flushed
    /// and its parent's exit records again, at most [`SIDEREPLACE_MAX`] times per exit. 0 = off; default [`SIDEREPLACE_PROCESS`] (process and tests).
    pub sidereplace: u32,
    /// Section 160R: a ROOT recording is abandoned (`TooLong`, no penalty beyond the usual) once its snapshot table holds this many snapshots: the loop pass
    /// copies the body, a recording past about half of `MAX_SNAPS` fails in the front end ("too many snapshots") after all of its steps were paid (raytrace: five roots of one
    /// function, 7 % of the run). 0 = off; default [`SNAPWASTE_PROCESS`].
    pub snapwaste: u32,
    /// Section 160R: the negative cache keyed by prototype: after a root recording of a prototype ended in a snapshot overflow (the `snapwaste` cap or the front end),
    /// bit 0: the later root recordings of the prototype get a cap of `snapwaste >> failures` (at least [`SNAPNEG_FLOOR`]); bit 1: the later root heads of the
    /// prototype are refused (transient backoff of the head). 0 = off; default [`SNAPNEG_PROCESS`].
    pub snapneg: u32,
    /// Section 169AC: doomed-recording prediction, see [`DOOMED_PROCESS`] (bit mask; 0 = off).
    pub doomed: u32,
    /// Section 160R: an exit gets its side trace only after it took `sidedefer` exits (the reports in between re-arm the counter, no fault, no blacklisting); 0 = off.
    pub sidedefer: u32,
    /// BUNDLE-B item 2: inline store paths of tier 1 (bit 0 `SETTABLE` with a short-string key into an existing node, bit 1 integer key in the hash part,
    /// bit 2 nil-slot stores, bit 3 the inline integer-key hash probe of `GETTABLE`, bit 4 H2b the inline insertion of a new key by `SETFIELD`; 0 = none).
    pub tset: u32,
    /// H1: such an exit (a family rooted at a function-entry or continuation head) gets its side trace when it has been taken
    /// `fck` times `hot_exit` times (a lower count made short programs record side traces that never repaid their compilation).
    pub fck: u32,
    /// Section 103.3 (`tfck`): an exit inside inlined frames of a family rooted at a generic-`for` head with per-iterator families (82.1: the
    /// iterator's frames are inlined, with `t1g` bit 2 the side trace may return through them) gets its side trace when it has been taken `tfck`
    /// times `hot_exit` times (0 / 1 = off; default [`TFCK_PROCESS`]).
    pub tfck: u32,
    /// Section 103.3 (`tfon`): 1 = `tfck` only in families that are on (polymorphic heads); 0 = in every generic-`for` family (default
    /// [`TFON_PROCESS`]).
    pub tfon: u32,
    /// H1: fewest bytecodes of a side trace that starts inside inlined frames and ends at a stitching exit (no link); shorter ones are
    /// `SideShort` (they are one `RETURN` of work).
    pub framemin: u32,
    /// P-B: the allocation storm guard (1 = on): a recording that allocates strings in every iteration aborts `AllocStorm` when the
    /// collector steps about as often as one iteration allocates. Default 0 here (the tests record regardless of the heap's pacing);
    /// the process configuration (`RUSTYNAIL_JIT_TRACE_LIMITS`, `allocguard=0|1`) defaults to 1.
    pub allocguard: u32,
    /// P-G: time-stamp-counter ticks that must pass between the first loop activity of the state (the first sampling tick
    /// of the interpreter's loops, or the first hot firing of a head) and its first recording; a script that ends within
    /// that time never pays for a trace (record, assemble and install cost 100k-300k cycles, more than the first
    /// few hundred microseconds of loop work could gain). A time gate bounds the delay of every longer program by the same
    /// absolute amount whatever its iterations cost (a gate counted in iterations delayed programs with heavy iterations by
    /// up to 25%, and changed the order in which `queens` formed its traces). 0 = record at the first firing (the plain
    /// default, used by the tests); the process configuration (`RUSTYNAIL_JIT_TRACE_LIMITS`, `warm=N`) defaults to
    /// [`DEFAULT_WARM`]. x86-64 only (like the compiler).
    pub warm: u32,
    /// BUNDLE-1: deterministic start gate: back-edges (loop sampling ticks count as `tick_period` each, a head's hot firing as
    /// `hot_loop`) that the state must have run since its first loop activity before the first recording (0 = off; replaces the
    /// time gate `warm`, which makes the trace set of a program vary from run to run). Default 0 here, [`WGATE_PROCESS`] in a process
    /// (unless `warm=` is named: `warm=0` then switches every gate off, `warm=N` selects the time gate as before).
    pub wgate: u32,
    /// S2 (docs/JIT_TRACE.md section 64): the work gate `wgate` weighs every call-like instruction of a loop body (`CALL`, `TAILCALL`,
    /// `TFORCALL`, `CONCAT`, `SELF`) as `1 + wgcall` bytecodes instead of 1 (a call is a whole C function or callee body that the loop
    /// length does not see: `string.format` in a 9-bytecode loop made the gate wait 3300 iterations of about 150 cycles each). Only
    /// the moment of the first recording changes. 0 = off (as before). Default 0 here, [`WGCALL_PROCESS`] in a process.
    pub wgcall: u32,
    /// BUNDLE-1: the interpreter's tail call (`pre_tail_call`) counts calls of its Lua callee like a call does (the callee is
    /// compiled and entered when hot); before, a function reached only by `return f(x)` was never counted (0 = as before).
    /// Default 0 here, [`TAILHOOK_PROCESS`] in a process.
    pub tailhook: u32,
    /// BUNDLE-1: header-safe peeling: loops with string `TLEN` and read-only `LIB` kinds are peeled (see
    /// `opt_mem::header_safe_ins`). 2 = also `LIB sub`, 3 = also `char`, 4 = also `tostring` (HDRSUB; `TNEW` / `SNEW` / `CONCAT` stay rolled). Default 0 here, [`HDRLIB_PROCESS`] in a process.
    pub hdrlib: u32,
    /// BUNDLE-2: allocation sinking of tables that are given a metatable (`setmetatable({...}, V)`, the object-constructor idiom): the `SETMT` helper
    /// and its guard become a `__gc`-absence flag guard on the metatable, the method lookups on the table are proved absent statically, and
    /// the exit restore sets the metatable of the materialised table (0 = such a table is never sunk). Default 0 here, [`SINKMT_PROCESS`] in a process.
    pub sinkmt: u32,
    /// BUNDLE-5: allocation sinking in side and stitched traces (their writeback is dead by the link target's active locals, or never runs). Default 0 here, [`SINKSIDE_PROCESS`] in a process.
    pub sinkside: u32,
    /// Section 86.4 (`sinkseg`): allocation sinking also in side traces with segments (`RETF` / `TAILF`): their writeback and link are in the last
    /// segment's coordinates, every snapshot names slots of its own segment (default [`SINKSEG_PROCESS`]).
    pub sinkseg: u32,
    /// Section 111A.3 (`sinkdead`, docs/JIT_TRACE.md section 111A.3): a sunk table that only dead slots name at an exit (bytecode liveness of every
    /// frame of the snapshot: dead temporaries, as `snapprune`; the slots above the innermost frame) is not built by the exit: the slots are restored
    /// as `nil`. 0 = off (every sunk table a snapshot names is materialised), 1 = on (the default: awfy/cd -2.3 % instructions, 92 k -> 73 k
    /// materialisations; raytrace and stream_closures unchanged).
    pub sinkdead: u32,
    /// Section 111A.4 (`hdrbar`, docs/JIT_TRACE.md section 111A.4): an op that is not header-safe (`TNEW`, `NEWREF`, `TSET`, `TLEN`, the string
    /// makers, most `LIB` kinds) no longer makes the forward / loop pass give the whole trace up: it is a barrier at its position (`TNEW`: none; an
    /// insertion into / `setmetatable` of a table the trace allocated and has not passed on: the header loads of that table; anything else: every
    /// header load, the bounds facts and the memory log), and a constructor's field stores are logged as hash cells. 0 = off (the trace keeps its
    /// recorded form), 1 = the peeled root loops only (what `sinkphi` needs), 2 = every trace (side, stitched and rolled traces pay the forward pass
    /// they gave up before: raytrace +6 M instructions of compile). Bit 3 (8, section 124B.3): a peel across barriers whose body reuses less than
    /// a tenth of the recorded instructions (hoisted, forwarded, merged loads) is declined (the recorded rolled trace is kept). A table `TLEN` cuts
    /// only that table's header loads (124B.3). Bit 4 (16, section 131B.2; with bit 3): the decline is decided before the peel is built (a head that
    /// declined before, an iteration longer than `opt_loop::HDRBAR_PEEL_MAX`, a predicted reuse below 7 %), else as soon as the rule's terms are
    /// known; a declined head is remembered (`HeadData::nopeel`).
    pub hdrbar: u32,
    /// Section 111A.5 (`sinkphi`, docs/JIT_TRACE.md section 111A.5; needs `hdrbar`): a table that a peeled loop carries from one iteration to the next
    /// (a `PHI` of the pre-roll's and the body's copy of one constructor, read only through its fields) is sunk: no allocation in the loop, the
    /// snapshots describe it by the `PHI`s of its field values, the exits build it. 0 = off, 1 = on.
    pub sinkphi: u32,
    /// Section 127B.2 (`closrec`): record `CLOSURE` (no upvalues, or at most two captured registers right before the frame's `RETURN`) as the
    /// `LIB closure` helper instead of aborting `Nyi`. Default [`CLOSREC_PROCESS`].
    pub closrec: u32,
    /// Section 129B.1 (`fnineff`): the ineffective-root rule of a function-entry loop root (a loop that starts the function: `flatmap`, `filter`) whose prototype never recursed uses the loop ratios (`INEFF_RATIO_PCT` / `SIDE_INEFF_RATIO_PCT`) instead of `FN_INEFF_RATIO_PCT` (20 %, measured on recursive roots: an early exit there materialises a frame chain). 0 = off, 1 = on. Default [`FNINEFF_PROCESS`].
    pub fnineff: u32,
    /// Section 129B.1 (`sidefnh`): a side recording whose root frame jumps back to the function-entry head of its prototype, which holds an installed root trace (a loop that starts the function: `flatmap`, `filter`), links there like at any traced loop head (`cache::head_traced` does not answer for function-entry heads). 0 = off, 1 = on. Default [`SIDEFNH_PROCESS`].
    pub sidefnh: u32,
    /// SINK-R: the ineffective-root rule is sink-aware: a root that would be flushed as ineffective while the sunk tables its pre-roll exits name
    /// exist is re-recorded once without sinking those shapes (0 = off, 1 = the shape is demoted globally, 2 = for the root head only).
    /// Default 0 here, [`SINKROOT_PROCESS`] in a process.
    pub sinkroot: u32,
    /// J1-2: an exit that must materialise sunk tables (frameless, not an entry check) is restored by its inline stub, which calls the light
    /// helper `exit::jit_tr_mat` instead of the whole exit handler (0 = the handler). Default 0 here, [`SINKSTUB_PROCESS`] in a process.
    pub sinkstub: u32,
    /// Section 111B.7 (`topstub`): frameless exits at a consumer of a multiple-result sequence (`CALL` / `TAILCALL` / `RETURN` / `SETLIST` with
    /// `B = 0`: the snapshot carries `top`) get an inline stub that stores `thread.top` (0 = the exit handler restores them, every time).
    /// Default 0 here, [`TOPSTUB_PROCESS`] in a process.
    pub topstub: u32,
    /// Section 52 (`sinkmm`, docs/JIT_TRACE.md section 52.2): the sunk-frame stub (`sinkstub`) also takes exits whose inlined frames include
    /// metamethod frames, on its attached path (a side trace hangs off the exit: the frames stay virtual, the stub stores the slots, calls
    /// `exit::jit_tr_mat` and jumps through the cell); without a side trace such an exit still goes through the handler, which rebuilds the
    /// metamethod frames (`nCcalls`, `CIST_MMRET`). 0 = off; default [`SINKMM_PROCESS`].
    pub sinkmm: u32,
    /// Section 52 (`resink`, docs/JIT_TRACE.md section 52.3): sunk allocations replayed into side traces. A side trace that starts at an exit whose
    /// snapshot holds sunk tables begins with a replay of them (`TNEW`, the field stores from the exit area's replay words, `setmetatable`); the sink pass
    /// sinks them again (the parent's exit then copies the field values instead of materialising) or reverts the replay. 0 = off; default
    /// [`RESINK_PROCESS`].
    pub resink: u32,
    /// J2-2: per-site deeper inlining: a loop recording that ended at the recursion or depth limit (`Recursion` / `Depth` abort) is
    /// re-recorded once, immediately, with `unroll` and `maxdepth` raised to this value (at most `exit::MAX_FRAMES`), and so are the
    /// side recordings of its family (0 = never, the struct default; process default [`DEEP_PROCESS`]).
    pub deep: u32,
    /// J2-2: most IR instructions of a deep recording (a bigger call tree aborts `TooLong`: the site keeps its penalties).
    pub deepins: u32,
    /// J2-2: a root recorded with the deep limits is exempt from the hop-rate rule of the ineffective-trace check (1; 0 = it is judged like any root).
    pub deephop: u32,
    /// BUNDLE-C: the tier-1 `CALL` template calls light C functions through the lean helper `jit_ccall` (default [`T1CCALL_PROCESS`]).
    pub t1ccall: u32,
    /// Section 105.4 (`t1cowrap`): the tier-1 `CALL` template calls native closures through `jit_cowrap`, which runs a `coroutine.wrap` function's
    /// fused resume without the Lua-callee attempt and the coroutine-function tests (default [`T1COWRAP_PROCESS`]).
    pub t1cowrap: u32,
    /// BUNDLE-C: `string.format` with a constant format of `%d %x %X %s %c` items (and plain widths) is recorded (`LIB FMT`) (default [`TFMT_PROCESS`]).
    pub tfmt: u32,
    /// BUNDLE-H: library calls on trace (bit 0 recorded calls, bit 1 lean `LIB` entries, bit 2 inline `type` / string compare / `random`) (default [`LIBCALL_PROCESS`]).
    pub libcall: u32,
    /// BUNDLE-N (RETF, docs/JIT_PARKED.md C38): frame-leaving side traces. Bit 0 (value 1): a side recording that reaches the `RETURN` of
    /// its root frame executes `RETF` (the pop is done natively and the trace continues in the caller); bit 1 (value 2): inline re-push
    /// stub; bit 2 (value 4): function-entry roots; bit 3 (8): test mode, the recording ends right after a pop. Section 77.7: bit 4 (16) a
    /// function-entry family's side recording pops when its root returns into a frame of the same closure; bit 5 (32) only into a call inside a
    /// loop of the caller; bit 6 (64) only when that loop's head has a root trace; bit 7 (128) not when that loop is a generic `for`. Section 77.15: bit 9 (512) a
    /// loop-free maybe-lazy caller is popped into when it never recursed (`TrProto::retf_demote`), off by default. Section 82.2: bit 8 (256) into a
    /// caller suspended at a flat `TFORCALL`. Section 86.1: bit 10 (1024, TAILF) after a pop the caller's `TAILCALL` of a Lua closure is recorded
    /// as the frame replacement. Section 86.2: bit 11 (2048) a side recording of a never recursive lazy-aware family is an eager trace that may
    /// pop (the family is pinned). Section 86.5: bit 12 (4096) with bit 2, a function-entry family's side recording does not pop (first pop) into a
    /// caller whose innermost loop around the call exists and has no installed root trace. Section 131B.1: bit 13 (8192) after a pop, a side
    /// recording of a function-entry family does not unroll the caller's loop (R2) and stops in front of the back edge to the caller's untraced
    /// head (the head gets its own root: nbody's +58 % with bits 2 + 9); bit 14 (16384) bit 2 pops only into a call inside a loop of the caller or a
    /// short continuation (`Rec::pop_cont_ok`). Default
    /// [`RETF_PROCESS`] = 179 (0 = off, byte-identical IR and machine code).
    pub retf: u32,
    /// BUNDLE-N: root `RETURN`s a recording may turn into `RETF` (default [`RETFMAX_PROCESS`]).
    pub retfmax: u32,
    /// Section 39.1 (T1): the per-family RETF selector. With `retf` bit 2 off, a side recording of a function-entry family (`fn_root`) may still pop
    /// its root frame at the root `RETURN` when (a) the innermost loop of the caller that contains its `CALL` has an installed root trace (the
    /// continuation reaches compiled code) and (b) the popped prototype is not among the [`RETFSEL_DEPTH`] frames from the caller down (no pop
    /// inside a recursion). Otherwise the old behaviour (the side trace ends before the `RETURN`). Never adds a form of `RETF` that `retf` bit 2
    /// does not allow. 0 = off. Default [`RETFSEL_PROCESS`].
    pub retfsel: u32,
    /// Section 43.1 (TR24c): in-place `Unstable` restarts of a root recording. A recording that closes its iteration with a slot of another type
    /// than its first read checked restarts at the head from the types the finished iteration produced (at most this many times) instead of aborting
    /// `Unstable` (which re-arms the head and records again at the next back-edge). 0 = off. Default [`RESTARTS_PROCESS`].
    pub restarts: u32,
    /// Section 44.3 (`blfirst`): blacklist at the FIRST occurrence of an `unchangeable` abort instead of the second identical one. A bit mask over the
    /// reasons it applies to: 1 `TooLong`, 2 `Compile(..)`, 4 `InnerLoop`, 8 the other unchangeable reasons (`Nyi`, `CFunc`, `Vararg`, `MultRet`,
    /// `TailCall`, `Recursion`, `Depth`, `TableHash`); 16 = also for the exits of side traces (default: root heads only). 0 = off.
    /// Default [`BLFIRST_PROCESS`].
    pub blfirst: u32,
    /// Section 44.1 (T6): tier-1 paths of the residue (with traces on only, like `tset`): bit 0 = the fused `NEWTABLE` + constant-key `SETFIELD`s
    /// (`templates_ctor.rs`), bit 1 = `math.min` / `math.max` of one integer and one float inline (`t1inline.rs`); 0 = off. Default [`T6_PROCESS`].
    pub t6: u32,
    /// BUNDLE-V V2: record upvalue stores of collectable values (default [`UPBAR_PROCESS`]).
    pub upbar: u32,
    /// BUNDLE-H: traversal steps on trace (bit 0: `TNEXT` is header-safe, the loops of `pairs` / `next` peel) (default [`TNEXTINL_PROCESS`]).
    pub tnextinl: u32,
    /// BUNDLE-N: inline `math.random` draws (default [`RANDINL_PROCESS`]; 0 = the helper call of before).
    pub randinl: u32,
    /// BUNDLE-J: C-entered function roots. A Lua function that a C function calls (`table.sort` comparator, `string.gsub` callback, `pcall`'d function; its caller's frame is a
    /// native frame) is entered into compiled code even when it is small and loop-free, gets a function-entry head (also without a `CALL`) that is a generic function root from the
    /// start (no recursion probe), and is exempt from the short-function minimum `fnmin` (1 = on, 2 = also without the entry back-off monitor; default [`CENTRY_PROCESS`]).
    pub centry: u32,
    /// BUNDLE-J: a C-entered function root whose trace has fewer IR instructions than this is not entered from C (default [`CENTRY_MIN_IR`]).
    pub centrymin: u32,
    /// BUNDLE-J: hot events from C before a registered function is entered (default [`CENTRY_WAIT`]).
    pub centrywait: u32,
    /// BUNDLE-K L1 (`lazyci`): natively pushed self-call frames of the function-entry / continuation traces are lazy (only `func` and the
    /// caller's `savedpc` are stored at the push; a chain is completed at every exit); 0 = off (struct and process default).
    pub lazyci: u32,
    /// BUNDLE-L A (`aidx`): the complemented index `~i` of an array load is an IR value (`NEG k` with a displacement for `k + c`, shared by the loads of the same
    /// index, loop invariant when the index is) instead of `mov; not` in front of every access; 0 = off (default [`AIDX_PROCESS`]).
    pub aidx: u32,
    /// BUNDLE-L B (`bhoist`): the bounds checks `ULT k + c, asize` of a counted `for` loop (induction slot `k` with step 1, loop guard `NE count, 0`) are replaced by three guards at the end
    /// of the pre-roll (`count ULT asize`, `k0 + c ULT asize`, `k0 + count + c ULT asize`); 0 = off (default [`BHOIST_PROCESS`]).
    pub bhoist: u32,
    /// P2-3b: the trace poll is `cmp byte [r15 + disp], 0` when the poll word is within reach of the per-state data (0 = address in a register) (struct default 0;
    /// process default [`POLLR15_PROCESS`] = 0).
    pub pollr15: u32,
    /// P2 bundle 1: extra general registers of the trace register allocator: bit 0 = `rbp` (`V9`, free: only the thunk's frame-pointer chain), bit 1 = `r14` (`V10`, the constants
    /// pointer of tier 1, reloaded from `ci.kcache` before every jump out of the trace) (0 = the 7 / 8 registers of before) (default [`XREGS_PROCESS`]).
    pub xregs: u32,
    /// R1: a stay of compiled code that hands a frame to the interpreter arms the sampling tick (`jit_hooks::rearm_tick`) for the next `rearm` back-edges
    /// (clamped to 64): the tick enters compiled code only at a head with an installed root trace (budgeted per head), without touching warm-up, start gate
    /// or head counters, and restores the formation countdown (0 = the tick counts down a whole period) (default [`REARM_PROCESS`]).
    pub rearm: u32,
    /// F4 (`snapprune`): the snapshots of a trace's root frame leave out the dead numeric temporaries (`snap::prune_snaps`; docs/JIT_TRACE.md TR3 / D7): 0 = off, 1 = on (default
    /// [`SNAPPRUNE_PROCESS`]).
    pub snapprune: u32,
    /// F5 (`hstoreguard`): an `HSTORE` into an existing node whose recorded value is not nil takes the `__newindex` guard of the table
    /// (`FLOAD metatable == 0`, or the metatable's flag cache says no `__newindex`; CSE'd by the header-fact rules) instead of the per-store
    /// exit on a nil old value: 0 = the old-value check, 1 = the metatable guard (default [`HSTOREGUARD_PROCESS`]).
    pub hstoreguard: u32,
    /// K5 (`slotlive`): a store into a table slot that the trace already proved to hold a non-nil value (an earlier typed `HLOAD` / `ALOAD` of the same
    /// slot, or an earlier store of a non-nil value, with no store of a nil that may alias in between) needs neither the `__newindex` guard of the
    /// table nor an old-value check: 0 = off, 1 = on (default [`SLOTLIVE_PROCESS`]).
    pub slotlive: u32,
    /// L1 (`bytext`): the inline `string.byte(s, i)` of a trace also reads long strings with external bytes (`LSTRFIX` / `LSTRMEM`: a long
    /// `table.concat` / `string.rep` / `string.pack` result adopted without a copy in 5.5) and library-buffer strings (`shrlen == -4`) instead of
    /// calling the helper for them: 0 = only regular long strings inline, 1 = all long kinds (default [`BYTEXT_PROCESS`]).
    pub bytext: u32,
    /// Section 111A-T (`mattpl`): a sunk table whose fields are distinct constant keys that fit its hash part (`SunkTable::fast`) is rebuilt at
    /// an exit from a template of its node vector (`rn_core::table::table_template`, made at the first materialisation of the exit's table):
    /// one co-allocated block, one copy of the node image, one store per value, instead of the allocation and one hash insertion per field.
    /// 0 = off, 1 = on (default [`MATTPL_PROCESS`]).
    pub mattpl: u32,
    /// Section 111A-T (`tnewfast`): the allocation of a `TNEW`. Bit 0: the lean helper entry `asm::jit_tr_tnew` (its own small frame) instead of
    /// the general class-A helper. Bit 1: a `TNEW` of a co-allocated size (hash part of up to four nodes, no array part; rn-core T1) is
    /// allocated by inline code of the trace (the collector / limit check on the heap's cells, a pop of the pool's free list, header and
    /// node stores), with the helper call as its slow path (empty list, a due collection, stress modes, a foreign allocator). Bit 2 (182AQ): also
    /// a `TNEW` with an array part of 1..=4 slots and no hash part (`{l, r}`: two pops, header and array block; needs bit 1). 0 = the
    /// general helper (default [`TNEWFAST_PROCESS`]).
    pub tnewfast: u32,
    /// Section 110.2 (`strtoinl`): `tonumber(s)` of a short string of 1..9 decimal digits (no sign, no blanks) is converted by inline code of the
    /// trace (an unrolled digit loop, the result in the pseudo node of `STRTO`); every other string takes the helper call as before: 0 = off,
    /// 1 = on (default [`STRTOINL_PROCESS`]).
    pub strtoinl: u32,
    /// Section 110.3 (`purebx`): a `LIB BYTE` of a `string.byte(s, i, j)` range (`pureb`: the recorder's guards prove `1 <= i` and `j <= #s`
    /// for every position) of a short string is one unchecked load: no bound checks, no helper call behind it: 0 = off (the checked inline
    /// load with the helper as its slow path), 1 = on (default [`PUREBX_PROCESS`]).
    pub purebx: u32,
    /// Section 111A-L (`farr`, 5.5): a float `ALOAD` from a table that is a *float array* (`rn_core::table::BITFARR`, maintained by every array
    /// store while `rn_core::table::farr_on()`: the process switch `RUSTYNAIL_FARR`) is recorded behind a guard of that bit and reads the value
    /// without its tag byte (a NaN looks at the tag): 0 = every load checks its tag, 1 = on (default [`FARR_PROCESS`]; nothing changes while
    /// the process switch is off: no table has the bit).
    pub farr: u32,
    /// Section 111A-L (`streqx`): the inline `==` of two long strings is assembled together with its outcome guard: equal / unequal jump
    /// straight to the continuation or to the guard's exit (no 2 / 1 / 0 value), the two kind bytes are tested with one compare, the lengths
    /// and the last eight bytes are compared from memory: 0 = the form of BUNDLE-G1, 1 = on (default [`STREQX_PROCESS`]).
    pub streqx: u32,
    /// Section 111A-L (`bhcall`): `budhoist` also hoists the budget of a loop whose only call sites are helpers that cannot raise, leave
    /// the trace or run Lua code (`TBAR`'s barrier, the slow path of a string comparison): 0 = call-free loops only, 1 = on (default
    /// [`BHCALL_PROCESS`]).
    pub bhcall: u32,
    /// Section 111A-L (`prunenil`): a dead temporary that holds a collectable value (a string, a table, a function) where `snapprune` would
    /// drop a number is restored as nil by the exit: the snapshot entry names the nil constant, so the value needs no register, no PHI and
    /// no spill for the exits' sake, and the stack never keeps a stale pointer: 0 = such entries keep their values, 1 = on (default
    /// [`PRUNENIL_PROCESS`]).
    pub prunenil: u32,
    /// Section 184AS (`snaplive`, bit mask): bit 0 = the step snapshots the recorder takes before a guard (not through `cur_snapshot`) leave out the slots
    /// above the innermost frame's top too (`oframe`); bit 1 = the snapshots of the root frame also leave out the slots above its top and the dead slots of the
    /// liveness at the exit pc, where the loop pass adds the loop state (`snap::live_oracle`); bit 2 = snapshots with inlined frames leave out the dead
    /// temporaries of every frame (numbers dropped, collectables restored as nil under `prunenil`), by the liveness of each frame's prototype at its resume pc. Default [`SNAPLIVE_PROCESS`].
    pub snaplive: u32,
    /// B1 (`pureb`, docs/JIT_TRACE.md section 59): a recorded `string.byte(s, i, j)` range (2..8 results) guards `j <= #s` once (one `TLEN`) and its
    /// `LIB BYTE` ops carry no guard of their own (`F_PUREB`: not DCE roots, a dead result is dropped): 0 = one `BYTE` + `NE 0` guard per result,
    /// 1 = on (default [`PUREB_PROCESS`]).
    pub pureb: u32,
    /// Section 163V (`bytenopush`): a recorded `string.byte(s, i, j)` range does not define the native's copies of results 2..n above its arguments (stale
    /// stack above the call's results, nothing reads them): 0 = they are defined (and carried as loop PHIs and snapshot entries), bit 0 = not defined,
    /// bit 1 = the pure range byte is one indexed load, bit 2 = and its `+ 1` / `- 1` pair is dropped when nothing else reads the biased value (default
    /// [`BYTENOPUSH_PROCESS`]).
    pub bytenopush: u32,
    /// Section 167Z (`libnopush`): a recorded library call with a fixed number of wanted results does not define the native's copy of its first result
    /// above its arguments (stale stack above the call's results, nothing reads it before a write): 0 = it is defined (and carried as a loop PHI and a
    /// snapshot entry), 1 = not defined (default [`LIBNOPUSH_PROCESS`]).
    pub libnopush: u32,
    /// Section 181AP (`convzero`): `CONV(i) + 0.0` (an integer converted to a float, plus the float constant `+0.0`: Lua's `i + 0.0`) is recorded as the `CONV`
    /// itself: the converted integer is never `-0.0`, so adding `+0.0` changes nothing. 0 = the `FADD` stays (default [`CONVZERO_PROCESS`]).
    pub convzero: u32,
    /// Section 186AU (`sideins`): the IR budget of a side recording (a quarter of it for a leashed one); default [`SIDEINS_PROCESS`] (1000 before 186AU).
    pub sideins: u32,
    /// Section 187AV (`dj`): direct jumps instead of the cell dispatch. Bit 0: the proven link (`link2`) at the end of a side trace is a `jmp rel32` to the second
    /// entry of the target root while the head offers that entry with the signature the trace was compiled for. Bit 1: the jump of a lazy native push / return
    /// through the `rec` cell is a `jmp rel32` to the inner entry the cell holds. The run time overwrites the first instruction of the sequence and writes it back
    /// whenever the head stops offering the entry (`HeadData::dj_resync`). 0 = the sequences always run (default [`DJ_PROCESS`]).
    pub dj: u32,
    /// Section 201BJ (`nfroot`): the guard-free inner entry of native-frame roots. Bit 0: a root that has an inner entry and a leading `SLOAD` run gets a second
    /// inner entry (`HeadData::rec_inner2`: the inner entry's room checks, the poll and the budget charge, the run's loads without their type checks), and a
    /// lazy native push whose pusher proves the slot tags of the frame it creates (`exit::push_facts`) is a patched jump to it (`DjKind::RecF`) while the
    /// head's root requires no more than the push proves. 0 = off (default [`NFROOT_PROCESS`]).
    pub nfroot: u32,
    /// Section 192BA (`compilerep`, knobs builds): the back end (allocation, assembly, encoding) runs this many more times per trace on the same inputs,
    /// the results dropped; the cost of the first and the last repeat goes to the cost log (the warm-versus-cold experiment). 0 = off (default).
    pub compilerep: u32,
    /// Section 171AF (`modk`): cheap `%` / `//`: bit 0 = an integer divisor that is a local (an `SLOAD`) holding a power of two (<= 2^31) or a magic-able
    /// constant at record time is guarded `== c` and the operation recorded with the constant (no `idiv`; the guard is loop invariant and peeled), bit 1 = a
    /// float `a % c` with `c` a constant power of two in `[1, 2^30]` is the inline floor-mod sequence plus a `>= 0` guard instead of the `fmod` call
    /// (default [`MODK_PROCESS`]).
    pub modk: u32,
    /// B2 (`opencall`, docs/JIT_TRACE.md section 59): in the bytecode liveness of `snapprune`, a `CALL` with `C == 0` (open results) defines every
    /// register from `A` up (the results are `A .. top`, the open reader that follows reads only those, nothing reads above them before a write):
    /// 0 = it defines nothing, 1 = on (default [`OPENCALL_PROCESS`]).
    pub opencall: u32,
    /// S73 (`landfix`, docs/JIT_TRACE.md section 73): the typed mid-block landing labels of tier 1 verify the tag of every register their static types know;
    /// a register that a snapshot pruned (dead by the `snapprune` liveness) holds a stale tag, so the check failed and every such exit ended the compiled
    /// stay in the interpreter. 1 = a known register that is dead at the label gets its tag rewritten instead of checked (a dead register is never read before
    /// it is written: only the tag has to be what tier 1's payload-only stores assume); 0 = every known register is checked (default [`LANDFIX_PROCESS`]).
    pub landfix: u32,
    /// Section 75 (`oframe`, docs/JIT_TRACE.md section 75): snapshots (and the writeback of a native self-call) leave out the slots at or above the top of
    /// the innermost frame (`base + maxstacksize`): the registers of inlined callees that have returned. Nothing can read them before a new frame writes
    /// them (the collector marks below `top` and clears above it); the exit / push no longer stores them. 0 = off, 1 = on (default [`OFRAME_PROCESS`]).
    pub oframe: u32,
    /// Section 75 (`retfuse`, docs/JIT_TRACE.md section 75): a native `RETURN0` whose guards run at the end of the trace (`t4` bit 0) and need no saved
    /// registers dispatches from the guards' site chain into one tail per site (the tail does not load `previous` / `savedpc` again nor walk the sites
    /// again). Bit 1 (with bit 0): also when the guards saved live registers (section 75.15). 0 = off, 1, 3 = on (default 3, [`RETFUSE_PROCESS`]).
    pub retfuse: u32,
    /// Section 75.7 (`dynunroll`, docs/JIT_TRACE.md section 75.7): a counted `for` of an inlined callee whose bounds are not trace constants is unrolled
    /// (the count computed and guarded from the run-time bounds, each iteration's `FORLOOP` guarded, the back edges charged to `loopunroll`) when its
    /// trip count at record time is at most this bound (bits 0-5), instead of aborting `InnerLoop` (or linking, T9). Bit 6: not in a frame whose
    /// prototype is already on the frame stack (section 75.8). 0 = off (default [`DYNUNROLL_PROCESS`]: the whole-set bar is not met, section 75.8).
    pub dynunroll: u32,
    /// Section 75.9 (`recinl`, docs/JIT_TRACE.md section 75.9): a continuation or loop recording of a lazy-aware family inlines root-frame self-calls
    /// as frames of an unroll chain (E1's lazy frames) up to `recinl & 7` frames deep; the self-call at the end of the chain is the native push that
    /// materialises the chain. Only for a prototype with a counted loop whose self-call is found through a table (method recursion); bit 3 drops that
    /// rule (measurement only). 0 / 1 = off; default 4 ([`RECINL_PROCESS`], sections 83.2 / 83.3: with `chainloop` the chain frames return and call again).
    pub recinl: u32,
    /// Section 75.10 (`sidepush`, docs/JIT_TRACE.md section 75.10): a side recording that starts inside inlined self-call frames of the root
    /// prototype (chain frames, virtual in the trace) may end with the native push of a self-call: the push materialises those frames as lazy frames
    /// first (E1's chain push). Only frames of the `recinl` shape (a prototype with a counted loop, a method self-call). 0 = off, 1 = on (default [`SIDEPUSH_PROCESS`]).
    pub sidepush: u32,
    /// Section 75.12 (`mfkeys`, docs/JIT_TRACE.md section 75.12): in a method family under E5's invariant, the other method keys `K` of `SELF A 0 K`
    /// (up to 4) whose lookup on register 0 gives a Lua closure found in a table `T` are verified by the region check too (the chain from register 0 reaches
    /// `T`, raw `T[K]` is a Lua closure) and kept by the family rule; a recording then reads them as `T[K]` (a constant table) instead of walking the chain.
    /// 0 = off, 1 = on (default [`MFKEYS_PROCESS`]).
    pub mfkeys: u32,
    /// Section 76.2 (`sideback`, docs/JIT_TRACE.md section 76.2): exponential back-off of side recordings at an exit whose last recording failed. After
    /// the `n`th failed recording (a fault) that leaves the exit a retry, the next attempt waits `2^(s * n) - 1` more report windows of `hot_exit` exits
    /// (`s` = bits 0-1, 1..3; at most 255 windows) instead of one. Bit 2: only after the failures whose cause is a property of the code (`unchangeable`,
    /// the ones whose identical repeat blacklists the exit); without it after every fault. Bit 3: only after the causes the bytecode path alone decides
    /// ([`sideback_path_reason`]: `CFunc`, `Nyi`, `Recursion`, `Depth`, ...). 0 = off (default [`SIDEBACK_PROCESS`]).
    pub sideback: u32,
    /// Section 76.3 (`sideblf`, docs/JIT_TRACE.md section 76.3): a side exit is blacklisted at the FIRST failed recording whose cause is a property of the
    /// code (`unchangeable`) and in this mask of cause classes (instead of at the second identical one): 1 `Depth`, 2 `Recursion`, 4 `LeaveFrame`,
    /// 8 `SideShort`, 16 `CFunc` / `Nyi(..)`, 32 `InnerLoop`, 64 `TooLong`, 128 `LeaveLoop`, 256 the other unchangeable causes. A retry that
    /// `sbump2` still has pending is kept. 0 = off (default [`SIDEBLF_PROCESS`] = 65: `Depth` and `TooLong`, section 76.3).
    pub sideblf: u32,
    /// Section 76.4 (`carena`, docs/JIT_TRACE.md section 76.4): the compile arena of `rn_core::carena` (bump allocation from recycled 16 KiB chunks
    /// while a recorder step, a trace pipeline, a tier-1 compile or a deferred exit stub runs). Process-wide: read when the process's JIT is set up.
    /// Only where the binary registers `rn_core::carena::CArena` as its allocator (`rnlua`, the trace test binaries). 0 = off, 1 = on (default [`CARENA_PROCESS`]).
    pub carena: u32,
    /// Section 76.10 (`t1exit`, docs/JIT_TRACE.md section 76.10): tier 1's out-of-line exit sequences (`savedpc = pc`, an optional refund, `ret`
    /// through the thunk's epilogue: about 45 bytes each) become `mov eax, pc; jmp` to one shared exit per prototype that computes the address of
    /// `pc` and leaves (12-20 bytes each); also the inline exit stubs of the instructions tier 1 does not compile and the `MMBIN` stubs.
    /// Bit 1: helper calls go through one trampoline per helper and prototype (`call rel32` instead of `mov rdi; mov rsi; movabs; call rax`).
    /// Bit 2: the inline `__index` chain walk of a constant-key read is one level body in a counted loop instead of `idx_levels` unrolled copies.
    /// Bit 3 (section 123F): the rarely taken inline code of the templates (mixed integer / float arithmetic and comparison leaves, the
    /// general call of `CALL`) out of line behind the main line (`lower::Cx::in_cold`).
    /// 0 = off, 15 = all (default [`T1EXIT_PROCESS`]).
    pub t1exit: u32,
    /// Section 76.11 (`hdrcse`, docs/JIT_TRACE.md section 76.11): the recorder reuses an `FLOAD` of the same table ref and header field emitted
    /// earlier in the recording when no instruction since may change a table header (`opt_mem::header_safe`, rule 4: allocation, key insertion,
    /// `TSET`, `TLEN`, library calls are barriers), so the node-count guard and the node / metatable loads of repeated field accesses of one table
    /// are recorded once (the loop pass, which does this for allocation-free root traces, gives up on traces with a barrier). Bit 0: in root
    /// recordings, bit 1: in side recordings. Default 2 ([`HDRCSE_PROCESS`]): side recordings only (bit 0 moves the root formation of
    /// apps/expr_lang, +3 % instructions, section 76.11).
    pub hdrcse: u32,
    /// Section 75.13 (`mfdeep`, docs/JIT_TRACE.md section 75.13): E5's fold of the family key also in an inlined chain frame (`unr`) that was called with
    /// the root's closure ref and whose register 0 is the root's entry register 0. 0 = off, 1 = on (default [`MFDEEP_PROCESS`]).
    pub mfdeep: u32,
    /// Section 75.14 (`mfshare`, docs/JIT_TRACE.md section 75.14): a second `mfkeys` lookup of the same key in one recording reuses the first one's value
    /// (the family rule admits no store of the key in any family trace, so `T[K]` is constant inside the region). 0 = off, 1 = on (default [`MFSHARE_PROCESS`]).
    pub mfshare: u32,
    /// Section 77.3 (`uvk`, docs/JIT_TRACE.md section 77.3): a `GETUPVAL` of an upvalue the compiler marked read-only (`UpvalDesc::ro`: the variable is
    /// never assigned after its initialisation) in a frame whose closure the trace holds by identity is the value seen at record time, a constant
    /// (numbers, booleans, nil, light C functions, Lua closures, tables, short strings). The frame's closure is guarded by identity once (`EQREF` with
    /// the closure's address, which a collection of the closure flushes); writes outside the language flush the traces (`jit_hooks::upval_changed`).
    /// Bits: 0 = on; 1 = no folding in the root frame of a recording (no identity guard on the root closure: awfy/cd, real_dis_arm formed worse);
    /// 2 = none in side recordings; 3 = a new identity guard only on a closure created by a main chunk (closures made per call of a factory are
    /// re-created and fail the guard: containers_lru_heap). Default 11 = 1 | 2 | 8 ([`UVK_PROCESS`], section 77.3).
    pub uvk: u32,
    /// Section 116.2 (`recq`): a table or closure the recorder holds that the collector frees during the recording is kept allocated until
    /// the recording ends (accounted as freed: every GC observable stays the interpreter's) instead of aborting the recording `DepFreed`;
    /// the recording aborts only when the closed trace holds such an object as a constant. Formation then no longer depends on where the
    /// collector's steps fall (the heap byte count, which the length of the program's path or arguments shifts): 0 = off, 1 = on (default
    /// [`RECQ_PROCESS`]).
    pub recq: u32,
    /// Section 116.3 (`gcdefer`), bits (section 122B.1): bit 0 (1): an allocation of a trace that would make a collector step due is made
    /// anyway and the trace leaves at its next loop-head poll, where the step is taken (`Heap::jit_alloc_ok`), instead of leaving at the
    /// allocation (P-B); only with sinking on (TR29.2: GC observables may differ from the interpreter's then); stress modes keep the exit.
    /// Bit 1 (2): a poll exit that took only that step re-enters the root's entry directly (not tier 1's head label). Bit 2 (4): such a poll
    /// exit resumes the trace right behind the poll (the shared exit routine's resume path, every register reloaded), and a shape guard's
    /// zero-id exit fills the id and resumes at the guard's key compares. Bit 3 (8): collections keep the stack room and spare `CallInfo`s
    /// installed traces ask for (`rn_core::state::jit_keep_room`). Bit 4 (16): the closures traces hold by identity are collector roots until
    /// the trace is retired or a full collection the program asks for (`uvkroot`). Struct default [`GCDEFER_PROCESS`] (0), process default
    /// [`GCDEFER_PROCESS_ON`].
    pub gcdefer: u32,
    /// Section 118 (`coent`): compiled coroutine bodies, a bit mask (handed to `rn_core::coro::set_coent` at registration). Bit 1 (2): a root
    /// recording ends at a `coroutine.yield` call with the stitching exit; bit 2 (4): also at the call of a `coroutine.wrap` function; bit 3
    /// (8): a resumed frame that continues behind a `CALL` enters its compiled code there through the lean entry (`rt::co_enter`); bit 4 (16):
    /// tier 1's call of a native closure goes through `jit_cowrap2` (the direct switch, `State::wrap_switch`); bit 5 (32): so does the generic
    /// `for`'s call of a `coroutine.wrap` iterator; bit 6 (64): `coroutine.yield` as an inline row of tier 1's `CALL` (`jit_t1_yield`); bit 7
    /// (128): `coroutine.resume` as an inline row through the direct switch (`jit_t1_resume`); bit 8 (256, section 120D): the switch trusts
    /// the yield frames of tier 1's yield row (`CIST_FASTY`) instead of re-validating them (`jit_cowrap3`); bit 9 (512, section 121D): the
    /// yield row leaves through its own exit (`jit_t1_yield_x`, `H_YIELD`, exit code `jit_hooks::YIELD_EXIT_CODE`, `CoExit::Yield`) instead
    /// of the error exit with a recorded status; bits 10 / 11 (1024 / 2048, section 121D): a root recording ends at a `coroutine.yield` / a
    /// `coroutine.wrap` call with the stitching exit and the back end gives the exits at that `CALL` the switch stub (`asm::CoEnd`: the slots
    /// stored, the switch done by a helper, then the yield exit / tier 1 behind the `CALL`). Process default
    /// [`COENT_PROCESS`], struct default 0.
    pub coent: u32,
    /// Section 156J (`coswitch`): 1 = the direct switch of `coent` bit 8 takes `State::wrap_switch_hot` (the same steps with the thread fields
    /// read once; docs/JIT_TRACE.md 156J). Process default [`COSWITCH_PROCESS`], struct default 0.
    pub coswitch: u32,
    /// Section 156J (`cobody`): 1 = `coent` bit 3 (8) is on whenever `coent` is not 0: a coroutine frame resumed by the generic resume path (the resumer is
    /// the interpreter, or a library function) continues in compiled code through the lean entry (`rt::co_enter`) when it was suspended behind a `CALL`
    /// inside a loop. Process default [`COBODY_PROCESS`], struct default 0.
    pub cobody: u32,
    /// Section 77.2 (`flink`, docs/JIT_TRACE.md section 77.2): a *frameful* side trace (one that starts inside inlined frames, S1) whose link
    /// continues at a root head of the root prototype at depth 0 is offered the root's guard-free second entry (A2) and the entry past the room
    /// checks (G1) like a frameless one; the assembler still takes them only when `exit::link_proof` proves the skipped type checks and the
    /// chain's room covers the target's. 0 = off, 1 = on (default [`FLINK_PROCESS`]).
    pub flink: u32,
    /// Section 77.6 (`sloadhome`, docs/JIT_TRACE.md section 77.6): an `SLOAD` that no snapshot, no end use and no `SSTORE` names keeps its value in its
    /// stack slot when the allocator spills it: no spill store at the definition, reloads from the stack (`ra::RaOpts::homes`); bit 1: also when plain
    /// snapshot entries name it (restored from the stack, `exit::ValSrc::Stack`). 0 = off, 1, 3 (default [`SLOADHOME_PROCESS`] = 3).
    pub sloadhome: u32,
    /// Section 79.1 (`chainlive`, docs/JIT_TRACE.md section 79.1): the writeback of a native push leaves out the dead numeric temporaries of the
    /// pushed frame (the slots above its arguments that the callee's bytecode liveness proves written before read at its entry; the F4 rule of
    /// `snapprune` applied to the callee). 0 = off, 1 = on (default [`CHAINLIVE_PROCESS`]).
    pub chainlive: u32,
    /// Section 79.2 (`pushtag`, docs/JIT_TRACE.md section 79.2): the writeback of a native push skips the tag store of a slot whose unmodified
    /// `SLOAD` saw the same static tag (B1's rule for push traces: the writeback runs before the base moves). 0 = off, 1 = on (default
    /// [`PUSHTAG_PROCESS`]).
    pub pushtag: u32,
    /// Section 79.3 (`rootproto`, docs/JIT_TRACE.md section 79.3): a call (inlined or the native push) whose callee is the root frame's own closure
    /// ref (the `SLOAD` of the function slot, as E5's fold gives it) takes no prototype guard: the root frame of a trace always runs the trace's
    /// prototype. 0 = off, 1 = on (default [`ROOTPROTO_PROCESS`]).
    pub rootproto: u32,
    /// Section 153D.1 (`patsite`): the `GMATCH` helper's step takes the direct scan of `gmatch("%x+")` patterns (what the interpreter's iterator
    /// does under `STR_FAST` `GMPLUS`) instead of the pattern matcher with its compiled-pattern cache lookup. 0 = off, 1 = on.
    pub patsite: u32,
    /// Section 153D.2 (`strfntls`): `lower` / `upper` / `reverse` of a string up to [`STRFN_STACK`] bytes build the result in a stack buffer
    /// instead of taking the thread-local scratch vector. 0 = off, 1 = on.
    pub strfntls: u32,
    /// Section 101.1 (`tailf0`, docs/JIT_TRACE.md section 101.1): bit 0: a side recording's `TAILCALL` of a Lua closure in its root frame is
    /// recorded as the frame replacement of TAILF (section 86.1) also before any pop (the root frame is the frame the side trace was entered in),
    /// instead of aborting `TailCall` / `LeaveFrame` or ending before it. Bit 1 (with bit 0): only when the callee is loaded by `GETUPVAL` /
    /// `GETTABUP`. Bit 2: a side recording that starts at the `TAILCALL`, does not pop and stitches at a C call is refused (`LeaveFrame`). 0 = off (default
    /// [`TAILF0_PROCESS`]).
    pub tailf0: u32,
    /// Section 111B.6 (`recx`, docs/JIT_TRACE.md section 111B.6): the native-recursion protocol where it had no rule. Bit 0: a root `RETURN A B k` with
    /// one or no result of a frame that provably has nothing to close (no `CLOSURE` in the prototype, the pc outside every generic `for`) is the
    /// plain `RETURN1` / `RETURN0` (native return, pops). Bit 1: a root `TAILCALL` in a recording of a native family ends with the stitching exit
    /// instead of aborting `TailCall`. Bit 2: a root `TAILCALL` of a short pure Lua function is the inlined call followed by the root's native
    /// return. Bit 3: a native return with fewer results than the site wants nil-fills. 0 = off (default [`RECX_PROCESS`]).
    pub recx: u32,
    /// Section 120A (`uvge`): the range guard of an upvalue access is one `UVGE` instead of `UVREL` + `UGE`. 0 = off, 1 = on (default
    /// [`UVGE_PROCESS`]).
    pub uvge: u32,
    /// Section 102.2 (`gmtid`, docs/JIT_TRACE.md section 102.2): `getmetatable(t)` whose result the next instruction compares (`EQ`) with a register
    /// that holds the same table at record time: the metatable word is guarded identical to that register first, and the `__metatable` absence
    /// proof is made on the register's table (loop-invariant when the register is: the peeled body's copy is CSE'd with the pre-roll's), the result
    /// is the register (the `EQ` folds). 0 = off (default [`GMTID_PROCESS`]).
    pub gmtid: u32,
    /// Section 108.1 (`numwiden`, docs/JIT_TRACE.md section 108.1): dynamic numbers. A field load (`HREFK` + `HLOAD`) of an integer or float value
    /// is recorded *widened*: it accepts either subtype, yields a float plus a kind (1 = integer), and the arithmetic over such values runs in floats
    /// with the kind carried along (exact: an integer kind keeps `|v| < 2^53`); a consumer that needs the subtype guards the kind there, snapshots
    /// and sunk fields restore the integer or the float by the kind. Bit 0: every number field load; bit 1: the field loads of the prototypes in
    /// which a field load left through a number-subtype guard (the family is flushed once and re-recorded); bit 2: the loads of a field the trace
    /// stored a dynamic number into. 0 = off (default [`NUMWIDEN_PROCESS`]).
    pub numwiden: u32,
    /// Section 104.1 (`abpred`, docs/JIT_TRACE.md section 104.1): abort prediction. Bit 0: a side exit whose recording aborted `InnerLoop` is retried only
    /// when the trace graph changed since (an install or a flush: the inner loop may have a trace to link to now); unchanged, the retry would follow the
    /// same path to the same loop, and the exit is blacklisted without recording. Bit 1: the same for the other causes whose second occurrence
    /// blacklists (`unchangeable`, not `SideShort` / `SideUntraced`). Bit 2: bit 0 only for the loop of a callee that every call enters (inline depth
    /// >= 1, no branch before the loop in the callee). Bit 3: a function-entry recording that ends `FnShort` exactly like the previous one of its head
    /// (same length, depth and end pc) counts as two leaf samples. 0 = off (default [`ABPRED_PROCESS`] = 5: bits 0 and 2).
    pub abpred: u32,
    /// Section 111B-R (R4, `tlpred`): a side recording that would start where an earlier side recording of this state ended `TooLong` is not made
    /// (its exit is blacklisted as after its own failure). "Where": bit 0: the same code position with the same chain of inlined frames (the
    /// prototype and pc of the exit, the prototype and call pc of every frame); bit 1: the same prototype and pc, any frames. Bit 2: only while
    /// the trace graph is as it was at that failure (`TrState::epoch`). Bit 3: the predicted recording is made, with a quarter of the side
    /// trace's IR limit (it ends `TooLong` early, or closes as it would have). 0 = off (default).
    pub tlpred: u32,
    /// Section 104.2 (`tickjit`, docs/JIT_TRACE.md section 104.2): jitter of the interpreter's sampling period (counter B), in 1/16ths of the period
    /// (each reset draws the countdown from `period * [1 - j/16, 1 + j/16)` with a fixed-seed generator). Breaks the phase lock of a program whose
    /// interpreter back-edges per round are about a multiple of the period (a loop that never gets sampled stays uncompiled: sha2_base64's
    /// `b64encode` with `dynunroll`). Bit 4 (16): only a phase-locked tick is jittered (the fourth consecutive firing at the same back-edge draws one
    /// jittered countdown; every other reset keeps the period). Process-wide. 0 = off (default [`TICKJIT_PROCESS`]).
    pub tickjit: u32,
    /// Section 105.1 (`loopdebt`, docs/JIT_TRACE.md section 105.1): interpreter loop back-edges an uncompiled prototype may run before it is compiled
    /// at a back-edge (`Proto::debt`), whatever the phase of the sampling tick: a loop the tick never samples (a phase lock, section 104.2) is
    /// compiled after this many of its own back-edges. Process-wide; read when a prototype is created. 0 = off (default [`LOOPDEBT_PROCESS`]).
    pub loopdebt: u32,
    /// Section 105.1 (`ldpol`): per-site rules of `loopdebt`. Bit 0: a debt that fires in a coroutine compiles nothing (policy). Default
    /// [`LDPOL_PROCESS`].
    pub ldpol: u32,
    /// Section 79.4 (`mfside`, docs/JIT_TRACE.md section 79.4): E5's fold of the family key also in a frame of the root prototype that `mfdeep` does
    /// not cover (a side trace's seeded chain frames, an inlined frame called with another closure ref), under a guard that the frame's register 0
    /// is the root frame's register 0. 0 = off, 1 = on (default [`MFSIDE_PROCESS`]).
    pub mfside: u32,
    /// Section 79.5 (`siteord`, docs/JIT_TRACE.md section 79.5): the continuation-site chains of native returns and pushes compare the family's
    /// self-call sites first, then the sites inside more loops. 0 = off (head order), 1 = on (default [`SITEORD_PROCESS`]).
    pub siteord: u32,
    /// Section 79.6 (`retremat`, docs/JIT_TRACE.md section 79.6): the guards of a fused native `RETURN0` do not save a clobbered register whose value
    /// is a pointer constant or an unmodified `SLOAD`'s payload; their failure path materialises it again. 0 = off, 1 = on (default
    /// [`RETREMAT_PROCESS`]).
    pub retremat: u32,
    /// Section 79.7 (`dynmiss`, docs/JIT_TRACE.md section 79.7): the adaptive per-site policy of `dynunroll`: after this many hot exits at the
    /// `FORLOOP` / `FORPREP` guards of a loop a trace unrolled by `dynunroll`, the site is banned and the family re-recorded. 0 = off (default
    /// [`DYNMISS_PROCESS`]).
    pub dynmiss: u32,
    /// Section 79.7 (`dynpol`): static per-site policy bits of `dynunroll` (1: not a loop skipped at record time; 2: not in side recordings;
    /// 4: not at depth 2 or more; 8: not a body with a call; 16: not at most one trip). Default 0.
    pub dynpol: u32,
    /// Section 79.10 (`mfconst`, docs/JIT_TRACE.md section 79.10): the region check of an E5 family also fixes the value of each extra method key
    /// (`mfkeys`) to the closure seen at the decision, and the recordings use that closure as a constant (no load, no type or prototype guard).
    /// 0 = off, 1 = on (default [`MFCONST_PROCESS`]).
    pub mfconst: u32,
    /// Section 79.11 (`selfst`, docs/JIT_TRACE.md section 79.11): the forward pass drops an array store of the value the element already holds
    /// (the nearest must-alias access produced that value, no may-alias store between). 0 = off, 1 = on (default [`SELFST_PROCESS`]).
    pub selfst: u32,
    /// Section 151A.1 (`fwdnil`): the forward pass forwards a `nil` stored value to a must-alias load of type nil (the load's metatable guard is a
    /// separate instruction that stays). 0 = off, 1 = on (default [`FWDNIL_PROCESS`]).
    pub fwdnil: u32,
    /// Section 151A.2 (`dse`): the cleanup of a peeled loop drops a store that a later store to the same must-alias address overwrites with no
    /// guard, load that may alias, call or allocation between ([`opt_mem::dse_dead_stores`]). 0 = off, 1 = on (default [`DSE_PROCESS`]).
    pub dse: u32,
    /// Section 151B.1 (`tbardedupe`): the loop optimiser drops a `TBAR t v` when the same `TBAR t v` was emitted earlier in the same straight-line
    /// region (nothing between that can run a collector step: no `POLL`, `BUDGET`, allocation, call or helper). 0 = off, 1 = on (default [`TBARDEDUPE_PROCESS`]).
    pub tbardedupe: u32,
    /// Section 151B.2 (`arefhoist`): the body copy of an `AREF` whose array base and index are loop-invariant is the pre-roll `AREF` (no second
    /// address instruction in the body). 0 = off, 1 = on (default [`AREFHOIST_PROCESS`]).
    pub arefhoist: u32,
    /// Section 79.12 (`retpad`, docs/JIT_TRACE.md section 79.12): a trace that ends in a native return gets no loop-head padding (it never jumps
    /// back to its head; the padding's `jmp` ran at every entry). 0 = off, 1 = on (default [`RETPAD_PROCESS`]).
    pub retpad: u32,
    /// Section 83.1 (`lzinner`, docs/JIT_TRACE.md section 83.1): a root trace of a lazy-aware family at a continuation head that does not end in a
    /// native push or return (a loop trace, peeled or not, or a trace that ends in an exit) gets the inner entry of the native-recursion roots, so a
    /// native return into its head continues the region instead of completing the chain and re-entering through the region check. 0 = off, 1 = on
    /// (default [`LZINNER_PROCESS`]).
    pub lzinner: u32,
    /// Section 83.1 (`predl`, docs/JIT_TRACE.md section 83.1): the pre-roll exits of a lazy-aware trace (not type-guard sites) may take E6's direct
    /// link to their side trace (policy: their exits no longer count towards the ineffective-trace rule once a side trace is attached, which
    /// `ineffcover` already ignores for such sites). 0 = off, 1 = on (default [`PREDL_PROCESS`]).
    pub predl: u32,
    /// Section 83.2 (`chainloop`, docs/JIT_TRACE.md section 83.2): the trip-count bound of a counted loop with run-time bounds inside an inlined
    /// chain frame (`recinl` / `sidepush`), unrolled as `dynunroll` unrolls (every guard kept), whatever `dynunroll` says, also in a recursive frame.
    /// 0 = off (default [`CHAINLOOP_PROCESS`]).
    pub chainloop: u32,
    /// Section 83.3 (`sidesub`, docs/JIT_TRACE.md section 83.3): a side recording that starts inside chain frames (`sidepush`) extends the chain
    /// like a continuation recording (`recinl`): its self-calls are inlined as further chain frames up to `recinl & 7` - 1 frames below the
    /// seeded ones (at most `MAX_INL` + 1 deep), which may return and call again, so a side trace holds the subtree of its own level. 0 = off,
    /// 1 = on (default [`SIDESUB_PROCESS`]).
    pub sidesub: u32,
    /// Section 89.1 (`lzretfmax`): the IR instructions a side recording may add after its lazy `RETF` (more: the recording aborts `RetfLong`, the exit records the native return next time); 0 = no limit (default [`LZRETFMAX_PROCESS`]).
    pub lzretfmax: u32,
    /// Section 89.1 (`lzretf`, docs/JIT_TRACE.md section 89.1): a side recording of a lazy-aware function-entry family pops its root frame at its `RETURN` into a caller of the same closure (RETF inside the region: the caller-site guard, no callstatus tests, the region root exits) and goes on recording in the caller (LuaJIT down-recursion). Bit 0: on; bit 1: only into a short continuation
    /// (`record::cont_short`); bit 2: a caller at another continuation site returns natively there instead of exiting; bit 3: not into a continuation
    /// that calls other receiver methods outside a loop (`record::cont_methods`); bit 4: not into a bare `RETURN0`; bit 5: a quarter of `lzretfmax` after a pop into a continuation without a loop. 0 = off; default 61
    /// ([`LZRETF_PROCESS`]: bits 0, 2, 3, 4, 5).
    pub lzretf: u32,
    /// Section 93.1 (`peep`, docs/JIT_TRACE.md section 93.1): shorter machine code for common IR shapes, same semantics. Bit 0: a byte / 32-bit `FLOAD`
    /// whose only user is an integer compare with a constant is fused into it (`cmp [t + field], imm`); bit 1: `TBAR` tests the colour bits with
    /// `test byte [m], imm`; bit 2: the `TBAR` slow path is out of line; bit 3: `HMISS` compares the key address without the key tag (a node holding
    /// another value with the same bits fails the guard: an exit, never a wrong answer); bit 4: no loop-head pad in a trace that ends in a native push
    /// through the dispatch cell (it never jumps to its own head). Default [`PEEP_PROCESS`].
    pub peep: u32,
    /// Section 93.2 (`smallkeys`, docs/JIT_TRACE.md section 93.2): the absent-key proof of a short-string key in a table whose node vector has at
    /// most `2^(smallkeys - 1)` nodes, all holding live short-string keys, is the key of every node (`HREFK` guards, shared by every miss and every
    /// field access of that table in the trace) instead of the `HMISS` chain of each key, when the node keys not yet checked by the recording cost
    /// no more guards than this key's chain plus the earlier misses of the table; value + 4: a `SELF` lookup covers whatever the cost. Bits 0-1 = 0:
    /// off; default [`SMALLKEYS_PROCESS`].
    pub smallkeys: u32,
    /// Section 111B-P (`lazyexit`, docs/JIT_TRACE.md section 111B-P): the slot list and the sunk tables of an exit description are built the first
    /// time something reads them (the exit handler, a deferred stub, a side trace's link entry, dumps) from a compact copy of the snapshot maps and
    /// their locations kept with the trace; the compile resolves only what the code and the cells need (landing address, frames, the stub
    /// decision's facts): 0 = every description is built with the trace, 1 = lazy (default [`LAZYEXIT_PROCESS`]).
    pub lazyexit: u32,
    /// Section 111B-P (`denc`, docs/JIT_TRACE.md section 111B-P): the compact generic exit stub of a trace (`mov eax, exitno; jmp trampoline`,
    /// behind the patchable `nop` for a deferred exit) is one micro-op that the encoder writes from a byte template, instead of two or three
    /// micro-ops through the general emitters: 0 = off, 1 = on (default [`DENC_PROCESS`]). Same bytes.
    pub denc: u32,
    /// Section 113D (`be2`, docs/JIT_TRACE.md section 113D): the second back end. Bit 0: the body of a fused trace is encoded while it is
    /// selected (`benc::BodyEnc`: no micro-op list, no reversal, no second walk by the encoder). Bit 1: so is everything around the body
    /// of a fused side trace (entry, tails, stubs), and the pieces are linked (`benc::Direct`: no micro-op program, no `x86::emit_ex`).
    /// Bit 2: a trace the fused pass does not take (looping roots, lazy regions, segments, carried links, preludes) is encoded while the
    /// assembler walks it (not with `headfit` / `headadapt` / the emulator, which rewrite or run the micro-op program). Bit 3: a deferred
    /// exit stub is encoded while it is selected.
    /// Same bytes as the micro-op path (`ccheck=1` compares; a debug build compares every deferred stub). 0 = off; default [`BE2_PROCESS`].
    pub be2: u32,
    /// Section 200BI (`fastemit`, docs/JIT_TRACE.md section 200BI): the lean emitters of the fused pass for the simple guard and load ops. A bitmask
    /// by family (1: `EQ` / `NE`, 2: `FLOAD`, 4: `SLOAD`, 8: `EQREF`, 16: `HLOAD` / `HREFK`, 32: `FCMP`, 64: `TNEW`); bit 8 (256): `check`, every
    /// fast-path op is also emitted the generic way and the bytes are compared (a mismatch panics). Same bytes as the generic path. Default
    /// [`FASTEMIT_PROCESS`].
    pub fastemit: u32,
    /// Section 114D (stage X, `xdefer`): with `lazystub` and `lazyexit`, the stub of every exit is decided at its first exit: the compile resolves the
    /// heads (landing, frames, `usable`) without the light scan, every guard's exit gets the patchable `nop` and the tagged generic stub, and
    /// [`exit`]'s handler builds the description, decides the stub (an exit whose stub would be generic stays with the handler) and tells the
    /// installer what the eager decision told it (double counting, direct links). 0 = off; default [`XDEFER_PROCESS`].
    pub xdefer: u32,
    /// Section 113C (`nofwd`, docs/JIT_TRACE.md sections 111B-P, 113C): 1 = the recorder forwards loads and merges header loads, bounds
    /// guards and dynamic-mask `HREFV`s while it records (`opt_mem::RecFwd`), and no forwarding pass runs on a side / stitched recording;
    /// 0 = the pass (`opt_loop::run_fwd`: the recording re-emitted through a second builder). Default [`NOFWD_PROCESS`] = 1.
    pub nofwd: u32,
    /// S1 (`lazystub`, docs/JIT_TRACE.md section 31): the stub of an exit that would get an inline stub is assembled at its first exit (the trace carries a
    /// 5-byte `nop` and a tagged generic stub instead; the handler assembles the stub, patches the branches to it and resumes in it): 1 = deferred
    /// (default [`LAZYSTUB_PROCESS`]), 0 = every stub with the trace.
    pub lazystub: u32,
    /// Section 87 (`asmfuse`, docs/JIT_TRACE.md section 87): an eligible trace is allocated and selected in one backward pass (`asm::fuse`) instead of
    /// `ra::allocate_hinted` + the forward `assemble_dl` walk. 0 off, 1 on, 2 on with three general and four double registers (tests: evictions
    /// and spills everywhere).
    pub asmfuse: u32,
    /// Section 91 (`fusecov`, docs/JIT_TRACE.md section 91): the trace kinds the fused pass of `asmfuse` covers beyond plain side traces. Bit 0: side
    /// traces with body room checks (R2 `side_room`), evictions of pinned values, extension slots high in the exit area; bit 1: native-recursion
    /// traces (`rec_call` / `rec_ret`); bit 2: rolled roots (not lazy, no loop); bit 3 (section 100.5): also while `sloadhome` is on (the fused
    /// allocation keeps no homes); bit 4 (section 114D): side traces of a lazy region. Default [`FUSECOV_PROCESS`].
    pub fusecov: u32,
    /// Section 80.1 (`gexit`, docs/JIT_TRACE.md section 80.1): the shared exit routine (save every register, call the exit handler, land) is one
    /// routine per state instead of a copy embedded in every trace (73 micro-ops, about 480 bytes); a trace's generic stubs jump to a 3-op
    /// trampoline into it. Not under the emulator modes (they run the program they were given). Bit 0: per state; bit 1 (with bit 0): compact
    /// generic stubs, `mov eax, exitno; jmp trampoline` (10 bytes instead of 27), the trampoline stores the exit and trace numbers. 0 = embedded,
    /// default 3 ([`GEXIT_PROCESS`]).
    pub gexit: u32,
    /// P1 (`presize`, docs/JIT_TRACE.md section 32): a group of constant-key insertions into a table the trace allocated, with nothing that can exit or
    /// look at the table in between, inserts its first key into the hash part the interpreter's growth reaches after the group (the growth steps
    /// replayed on the allocator) and the others inline, when the recorded interpreter layout equals the presized one: 1 = on (default
    /// [`PRESIZE_PROCESS`]), 0 = every insertion through the helper as before.
    pub presize: u32,
    /// E1 (`recunroll`, docs/JIT_TRACE.md section 34): up-recursion unrolling. The function-entry recording of a lazy-aware native-recursion
    /// prototype inlines its self-call up to `unrollk - 1` times and pushes the inlined frames (lazily) with the final native push: 0 = off
    /// (`k = 1`, the code of before), 1 = adaptive (the per-prototype policy of section 34.2 may demote a prototype to `k = 1`; default
    /// [`RECUNROLL_PROCESS`]), 2 = fixed `k` (no demotion: the tests' and the measurements' twin).
    pub recunroll: u32,
    /// E1: the unroll factor `k` (2 ..= [`MAX_UNROLL_K`]; default [`UNROLLK_PROCESS`]).
    pub unrollk: u32,
    /// E1: the code-growth rule: an unrolled family whose traces hold more than this many IR instructions in total demotes its prototype to
    /// `k = 1` (0 = no limit; default [`UNROLLCODE_PROCESS`]).
    pub unrollcode: u32,
    /// E2 (`idfold`, docs/JIT_TRACE.md section 34): region-scoped callee identity. In a lazy-aware native-recursion family, a `GETUPVAL` of the
    /// prototype's self upvalue whose value is the running closure records as the running closure (no identity chain); the chain runs at the
    /// region's checked entries (outer entries, returns of the region root through the plain dispatch cell) and the family admits no upvalue
    /// store. 0 = off, 1 = on (default [`IDFOLD_PROCESS`]).
    pub idfold: u32,
    /// E4 (`lazyloop`, docs/JIT_TRACE.md section 35): a native-recursion prototype with loops is lazy-aware like a loop-free one (its natively
    /// pushed frames are lazy, its loop traces belong to the region family): 0 = off (loops exclude a prototype, the code of before), 1 = on
    /// (default [`LAZYLOOP_PROCESS`]; E1 does not unroll such a prototype), 2 = on and E1 may unroll it.
    pub lazyloop: u32,
    /// E5 (`midfold`, docs/JIT_TRACE.md section 35.4): region-scoped method identity. In a lazy-aware family whose function is a method
    /// recursion (`self:m(..)` on its own register 0, which no instruction writes and no closure captures), `SELF` of that key on register 0 records
    /// as the running closure (no lookup chain); the region's checked entries verify `lookup(R[0], key) == closure`, every native push passes its
    /// own `R[0]` and the family admits no store that could change a lookup of the key (`__index`, the key, `setmetatable`). 0 = off, 1 = on
    /// (default [`MIDFOLD_PROCESS`]).
    pub midfold: u32,
    /// G1 (`guarddiet`): the entry state of a side trace's chain is inherited transitively (the slots the side trace does not touch keep the types its parent
    /// chain proved, for the exit snapshots' `ents` and the writeback tag stores) and a link to a guard-free second entry also skips the room checks when
    /// its source proves at least as much room: 0 = off, 1 = on (default [`GUARDDIET_PROCESS`]).
    pub guarddiet: u32,
    /// H1 (`hkaddr`): an `HREFK` whose users are all `HLOAD` / `HSTORE` addresses is fused into them (`ra::RaOpts::hkaddr`): the slot address is a displacement of
    /// the node register in the access, no `lea`: 0 = off, 1 = on (default [`HKADDR_PROCESS`]).
    pub hkaddr: u32,
    /// N1a (`ixfuse`): an integer `ADD x, #c` whose users are all the index operand of fused `AREF`s (`ALOAD` / `ASTORE` addresses) is fused into
    /// them (`ra::RaOpts::ixfuse`): the access addresses `[base + x + (tag base + c)]` / `[base + 8 * ~x - 8 * c]` and `x` stays live instead of the
    /// sum (no `mov; add` per access): 0 = off, 1 = on (default [`IXFUSE_PROCESS`]).
    pub ixfuse: u32,
    /// N1c (`cloop`): the counted-loop back-edge of a peeled loop: the loop-ending guard `NE count, #0`, the count's `ADD -1` and the index update become
    /// `add idx, step; sub count, 1; jae head` (one branch instead of two, the guard's exit undoes the updates first): 0 = off, 1 = on (default
    /// [`CLOOP_PROCESS`]). Bit 1 (section 102.3, with bit 0): also a loop with back-edge moves, when every move is register to register, its
    /// destination is read by neither the loop-ending guard's snapshot nor the tail, and the tail does not write its source: the moves are emitted in
    /// front of the tail. Bit 3 (section 110.4, with bits 0 and 1): also a move of a register into a spill slot (a carried value that only
    /// snapshots read; the same snapshot rule). Bit 1 in full: the moves are emitted in
    /// front of the tail (the guard's fall-through exit does not see them); not in a body with a float rounding op (`FFLOOR`) unless bit 2 is set (policy).
    pub cloop: u32,
    /// N1d (`leaadd`): an integer `ADD a, #imm` whose destination is another register than `a` is one `lea d, [a + imm]` instead of `mov d, a; add d, imm`:
    /// 0 = off, 1 = on (default [`LEAADD_PROCESS`]).
    pub leaadd: u32,
    /// Section 59 (`budhoist`): a call-free `cloop` loop charges its instruction budget once per chunk of iterations at the loop entry instead of once per
    /// iteration, and every body exit refunds the iterations not run (exact): 0 = off, 1 = on (default [`BUDHOIST_PROCESS`]).
    pub budhoist: u32,
    /// Section 59 (`pollk`): with `budhoist`, nonzero `K`: such a loop drops its per-iteration poll and polls at every chunk start, a chunk being at most `K`
    /// iterations; 0 = the body keeps its poll (default [`POLLK_PROCESS`]).
    pub pollk: u32,
    /// Section 179AN (`entrytrim`): per-entry cost of a root trace. Bit 0: the fall-through of a hoisted counted loop whose chunk bias is zero (every loop of
    /// fewer than `pollk` iterations) leaves through the plain exit instead of the refund trampoline (which adds `cnt * n` = 0 and `bias` = 0). Bit 1: the
    /// `entry_ok` count of the entry sequence is a memory compare and a memory add (no load / store pair) (default [`ENTRYTRIM_PROCESS`]).
    pub entrytrim: u32,
    /// Section 63 (`bhmin`): the per-loop policy of `budhoist`: a loop is hoisted only when the FORLOOP count its root recording observed (the iterations
    /// left in that loop instance) is at least `bhmin`; a smaller one keeps the per-iteration `POLL; BUDGET` body (0 = every eligible loop is hoisted;
    /// default [`BHMIN_PROCESS`]).
    pub bhmin: u32,
    /// N1b (`nidx`): in a peeled counted loop the complemented index `~(k + c)` of an `ALOAD` whose index is made of the induction variable `k` (the loop-carried
    /// `ADD k, #s`) is the carried value `-k` (a second PHI, updated `ADD -s` once per iteration) with a displacement, instead of `mov; not` in front of every
    /// access (the `aidx` mechanism for the loop's own induction variable only; `aidx` itself keeps its meaning for every other index): 0 = off, 1 = on
    /// (default [`NIDX_PROCESS`]).
    pub nidx: u32,
    /// Section 154G (`ivreduce`): in a peeled counted loop with `nidx`'s carried negated index `ne = -j`, the exits restore the loop variable `j` as `0 - ne` (a
    /// snapshot entry flagged `SNAP_NEG`: the stub negates), so the loop carries no register for `j`: 0 = off, 1 = on (default [`IVREDUCE_PROCESS`]).
    pub ivreduce: u32,
    /// Section 154G stage 2 (`ivreduce2`): `aidx`'s complemented index as an IR value (shared by the accesses of one index, hoisted when the index is loop invariant:
    /// no `mov; neg` / `mov; not` per access) in the loops where the allocator has registers for it: the loop is built again without it when the PHIs and
    /// the loop-invariant values held in general registers, with the new ones, leave fewer than `ivreduce2 - 1` free registers. 0 = off, `k` = slack `k - 1`.
    pub ivreduce2: u32,
    /// Section 197BF (`peelshare`): the builds of the loop pass's retries (`nidx`, `ivreduce2` dropped one at a time) that agree in `aidx` / `aidx2` start from a
    /// clone of the already built pre-roll instead of building it again (byte-identical output). 0 = off, 1 = on (default [`PEELSHARE_PROCESS`]).
    pub peelshare: u32,
    /// Section 197BF (`peelabort`): a peel build whose register-pressure failure (`nidx: register pressure`, `aidx2: register pressure`) is certain from a monotone
    /// lower bound of the held general values stops at once instead of after the whole body. 0 = off, 1 = on, 2 = verify (the doomed build is finished and
    /// the late outcome must be the same failure; counted in `PEEL_ABORT_*`). Default [`PEELABORT_PROCESS`].
    pub peelabort: u32,
    /// Section 135C.2 (`stubn`, docs/JIT_TRACE.md section 135C.2): a deferred exit stub (`lazystub`) is assembled at the `stubn`-th exit of its snapshot;
    /// the earlier exits are restored by the handler (the generic path). 1 = at the first exit (the behaviour of section 114D); default [`STUBN_PROCESS`].
    pub stubn: u32,
    /// S4 (`shapeguard`): a table's `HREFK`s are covered by ONE guard on the layout id of its node vector (`HSHAPE`, `shape.rs`) and skip their
    /// key compare: 0 = off, 1 = on (default [`SHAPEGUARD_PROCESS`]).
    pub shapeguard: u32,
    /// R1 (`regcarry`): register-carrying transitions (docs/JIT_TRACE.md section 16): the link at the end of a side trace hands the values the
    /// target root's leading `SLOAD`s would load in the registers (spill slots) the root's allocation holds them in, jumping to `HeadData::e3`
    /// instead of storing them to the stack and re-loading them; the root's snapshots restore those slots at every exit (dense). 0 = off, 1 = on
    /// (default [`REGCARRY_PROCESS`]).
    pub regcarry: u32,
    /// S4 (`shapedemote`): zero layout ids the exit handler fills (per state) before `ExitArea::shape_nofill` is set: the cold paths of the shape guards then re-check the keys of a
    /// table with a zero id instead of leaving through the handler (default [`SHAPE_DEMOTE`]).
    pub shapedemote: u32,
    /// S4 (`shapemin`): distinct keys a node vector's shape guard must cover in a trace to be assembled (default [`SHAPE_MIN`]; 0 = every guard).
    pub shapemin: u32,
    /// R1 (`carrymin`): the fewest carried slots a root needs to offer a third entry (default [`CARRY_MIN_SLOTS`]; the tests lower it).
    pub carrymin: u32,
    /// R1 (`carrylive`): 1 = carry only values the trace keeps live anyway (default), 0 = every unmodified leading `SLOAD` (the tests).
    pub carrylive: u32,
    /// Test knob (`lazypoison`, docs/JIT_TRACE.md section 36.1, default 0): a lazy push also stores `kcache = 0` and `callstatus = 0` into the frame it
    /// pushes, so that a lazy frame is visibly incomplete until the chain is completed, whatever an earlier frame left in the reused `CallInfo` node
    /// (the interpreter's `kcache` assertion then catches a frame that is never completed, in debug builds, with or without fresh nodes). Never set
    /// by a process default.
    pub lazypoison: u32,
    /// E6 (`dlink`, docs/JIT_TRACE.md section 36.3): direct transfers in lazy-aware recursion families. Bit 0: a guard whose exit has a side trace
    /// attached jumps straight to the side trace's link entry (its branches and the exit's patchable `nop` are re-pointed at the install of the side trace and
    /// back at its flush): the entry stores the exit map, adds the exit's refund to the budget register and continues behind the side trace's budget load (no exit
    /// counter, no budget store / reload, no cell). Bit 1: a native push / return keeps the budget in its register when it jumps to an inner entry (the word is
    /// stored only on the paths that leave). 0 = off, 3 = both (default [`DLINK_PROCESS`]).
    pub dlink: u32,
    /// Section 50 (`slink`, docs/JIT_TRACE.md section 50): direct side links for traces that are not lazy-aware (E6 `dlink` links those). An exit whose
    /// stub is an inline stub that continues through its cell (frameless or a frame cell, counted only for the hot count, no sunk tables) is marked
    /// linkable, and the side trace attached to it re-points the parent's branches to the exit at its link entry (E6's patching, undone at its flush).
    /// Bit 0 (carry link, register passing): the side trace is recorded with the exit map's register / spill values as carried loads (R1's
    /// `SLOAD_CARRIED`, no root third entry needed, frames virtual); its link entry stores only what it does not take in registers (constants, function
    /// slots, tags the stack lacks), adds the refund and joins the carry entry. Bit 1 (plain link, fallback when bit 0 is also set): no carried loads; the link entry
    /// stores the exit map, adds the refund and joins the plain entry behind its budget load (E6's link entry). 3 = frameless carry link (via `slink_carry`) with plain-link fallback; 0 = off; struct default [`SLINK_PROCESS`], process default [`SLINK_PROCESS_ON`].
    pub slink: u32,
    /// Section 51 (`rapol`, docs/JIT_TRACE.md section 51): policy levers of the trace register allocator (bits of `ra::RAPOL_*`; `ra::RaOpts::pol`).
    /// Bit 0 (`RAPOL_VICTIM`): the eviction victim is the value whose previous use is furthest away (Belady for the backward scan) instead of the
    /// value with the lowest defining ref (loop bodies only). Bit 1 (`RAPOL_CALLSPILL`): at a helper call that is always made, the values in
    /// caller-saved registers are spilled (one store at the definition, a reload behind a call only when read before the next one) instead of
    /// being saved and reloaded at every call. Bit 2 (`RAPOL_RBP`): `V9` (`rbp`) is allocatable in every trace (the register of `xregs` bit 0).
    /// 0 = every lever off (the allocator of section 50); default [`RAPOL_PROCESS`].
    pub rapol: u32,
    /// Section 68 (`regcall`, docs/JIT_TRACE.md section 68): the helper-call protocol of `LIB` calls. Bit 0: a `LIB` call whose operands are in
    /// general registers or constants passes them in the C argument registers (`Op::CallD`) to a register entry of its helper (the thread in
    /// `r8`, the result in `rax`) instead of through the exit area and the `thread -> state -> data` walk of the lean entries. Bit 1 (174AI): `LIB strlt` / `strle` of two short strings call a dedicated register entry
    /// (no kind decoding). 0 = off; default
    /// [`REGCALL_PROCESS`].
    pub regcall: u32,
    /// E9 (`t1call`, docs/JIT_TRACE.md section 37): the tier-1 call protocol. Bit 0 (`jret`): the tier-1 `CALL` marks the frame it pushes
    /// (`CIST_T1RET`) and stores the address of its per-site resume cell in it; the tier-1 return of such a frame jumps through the cell instead
    /// of looking the caller's resume entry up. Bit 7 (0x80) = named explicitly (then it also applies with `RUSTYNAIL_JIT_TRACE=off`, like
    /// `t1q`). Default [`T1CALL_PROCESS`].
    pub t1call: u32,
    /// Section 53 (`memtune`, docs/JIT_TRACE.md): the C allocator of the process is set up for the compiler's allocation pattern at the JIT's
    /// registration (glibc `mallopt`: freed memory at the top of the heap is kept up to 64 MiB instead of 128 KiB, the heap grows in 8 MiB
    /// steps, and blocks up to 32 MiB come from the heap instead of their own `mmap`), so that the vectors every compile allocates and frees
    /// do not go back to the kernel and fault in again (first-touch page faults). Process-wide, read once from the environment at
    /// `rt::register`; 0 = the allocator's defaults. Default [`MEMTUNE_PROCESS`].
    pub memtune: u32,
    /// Section 53 (`codemap`, docs/JIT_TRACE.md): the code arena maps its chunks twice (a shared anonymous mapping and a second view of its pages: an RX view the code runs at, an RW
    /// view every write goes through: `crate::mem` "Dual mapping"), so that installing a trace, placing a deferred stub and patching an exit
    /// need no `mprotect` and compiles pack densely (no page rounding per commit). A `fork` child gets private copies. 0 = the single
    /// mapping with `mprotect` flips. Default [`CODEMAP_PROCESS`].
    pub codemap: u32,
    /// Section 38 (`deepprobe`, docs/JIT_TRACE.md): a deep site (J2-2: a loop head whose recording ended at the recursion / depth limit) picks the
    /// iteration its root trace is recorded on: its first `deepprobe` closed root recordings are probes (dropped, the longest recorded path is
    /// kept), the next ones are dropped while their path is shorter than 7/8 of that, for at most `deepprobe` more recordings (the last one is
    /// taken whatever its length); four probes with one path, or an abort of a recording of the site, end the probing ([`TrProto::deep_probe`]).
    /// Policy only: it decides which iteration is recorded, never how a trace runs. 0 = off (the first closed recording compiles, as before).
    /// Default [`DEEPPROBE_PROCESS`].
    pub deepprobe: u32,
    /// T4 (`t4`, docs/JIT_TRACE.md section 46): native returns that cannot be made. Bit 0: the guards of a trace's native `RETURN` (callstatus,
    /// the caller suspended at a continuation site that wants the result count) run at the end of the trace instead of in front of its first charge;
    /// a failure (a call from outside the recursion: a method, `pcall`, a coroutine; a caller with another wanted count) exits through the snapshot of
    /// the `RETURN` (the body is done, tier 1 runs only the `RETURN`) instead of through the start snapshot (tier 1 ran the whole body); that exit
    /// never gets a side trace. Bit 1 (with bit 0): the start snapshot of such a trace, where now only the body's entry guards exit (table shapes),
    /// may get side traces (blacklisted before: a side trace there began with the same failing guards). 0 = off, 3 = both. Default [`T4_PROCESS`].
    pub t4: u32,
    /// T9 (`innerlink`, docs/JIT_TRACE.md section 47): nested-loop trace linking. Bit 0: a root recording that reaches the `FORPREP` of a counted
    /// loop with data-dependent bounds inside an inlined frame, whose loop head has an installed root trace, records the prep and ends with the
    /// frame-linking exit into that trace (instead of aborting `InnerLoop`). Bit 1: a side recording of a function-entry family pops its root frame
    /// (`RETF`) also when the caller's prototype has an installed trace that links into the popped prototype (the return half of bit 0). Bit 2: bit 0
    /// also for loops of frames deeper than the root frame's callee. Bit 3: bit 0 in side recordings too (after their `RETF`, or into a head a
    /// root trace links into). Bit 6 (section 186AU): bit 0's link only into the loop of a recursive prototype. 0 = off. Default [`INNERLINK_PROCESS`] (65 since 186AU).
    pub innerlink: u32,
    /// Section 86.2 (`lazydec`): bit 0: a loop-free prototype that is lazy-aware by the static rule (BUNDLE-K L1) is decided like an E4 candidate
    /// at the compile of its first root trace: it stays lazy-aware only when that trace is its function-entry trace ending in a native self-call;
    /// otherwise (and when nothing of it is folded by the region invariants) it becomes eager for good. 0 = off. Default 0 here, [`LAZYDEC_PROCESS`] (1)
    /// in a process.
    pub lazydec: u32,
    /// Section 86.7 (`tickkeep`): bit 0: the sampling tick armed after an allocation exit keeps the formation countdown and only re-enters
    /// compiled code (`jit_hooks::arm_tick_keep`), so the trace set does not depend on where the collector's debt crosses its threshold. Default 0
    /// here, [`TICKKEEP_PROCESS`] in a process.
    pub tickkeep: u32,
    /// T5 (`t5`, docs/JIT_TRACE.md section 48): `GETTABLE` / `SETTABLE` with an object key (a table, function, userdata or thread) on trace as an
    /// `HREFV` of the object form (pointer hash, chain walk). Bit 0: reads (a present key: typed `HLOAD`; an absent key: the `HREF_ABS` proof);
    /// bit 1: stores into a present key (`HSTORE` + barrier); bit 2: insertions of an absent key (`TSET` with an object key). 0 = off.
    /// Default [`T5_PROCESS`].
    pub t5: u32,
    /// T7 (`t7`, docs/JIT_TRACE.md section 48): leaf-function roots for `FnShort`. Bits 0-1: a function-entry head that `fnpromo` promoted to a generic function
    /// root (its probe recordings were all too short: `FnShort` x 4) records bodies of at least 0 (1), 4 (2) or 8 (3) bytecodes instead of `fnmin`. Bit 2: such a
    /// head waits four times as many entries (`fnpromow` + 2) before its first recording. Bit 3: only for a static leaf (no `CALL` / `TAILCALL` / `TFORCALL` in the
    /// prototype). 0 = off. Default [`T7_PROCESS`].
    pub t7: u32,
    /// Section 78.1 (`stitch`, docs/JIT_TRACE.md section 78.1): continuation traces and stitching for non-recursive code. Bit 0 (1): a continuation
    /// head (the instruction behind a `CALL`) of a prototype that never recursed records as a generic root (not refused `ContNotRecursive`, not
    /// restricted to recursion); it ends at its root `RETURN` (bit 3: a native return or a pop, else the stitching exit), at C calls it cannot
    /// record (stitch) or at a traced loop head of its frame (link). Bit 1 (2): side recordings of loop roots stitch at C calls they cannot record
    /// (after [`STITCH_SIDE_MIN`] steps). Bit 2 (4): the end of a `gmatch` iteration is recorded in side recordings of the loop's frame (the
    /// end-only `GMATCH_END` helper) and the recording goes on behind the loop. Bit 3 (8): a recording that reaches the `RETURN` of its root frame
    /// where nothing else applies pops it (`RETF`) when the caller's loop around the `CALL` is traced, else ends with the stitching exit before the
    /// `RETURN` (tier 1 returns into the caller's continuation head, whose trace runs on). Bit 4 (16): `string.format(f)` of a short constant
    /// format without `%`, `"" .. s` and `string.gmatch(s, p)` (root frame, or an inlined frame whose `TFORPREP` links) are recorded. Bit 5 (32):
    /// bit 0 without waiting for the entry head's recursion probe (only no native recursion and no self-reference). 0 = off.
    /// Default [`STITCH_PROCESS`].
    pub stitch: u32,
    /// Section 78.2 (`fnleaf`, docs/JIT_TRACE.md section 78.2): per-function `FnShort` policy. A function-entry head that `fnpromo` promoted to a
    /// generic function root, of a prototype of at most `fnleaf` instructions, records a body of any length when the recording entered no Lua
    /// callee (a dynamic leaf: C built-ins and intrinsics recorded inline are allowed), instead of aborting `FnShort` below `fnmin`. 0 = off.
    /// Default [`FNLEAF_PROCESS`].
    pub fnleaf: u32,
    /// Section 78.3 (`wgloop`, docs/JIT_TRACE.md section 78.3): the per-loop form of `wgcall`. A loop whose body holds exactly one call-like
    /// instruction, a `CALL` whose callee is a C function at the moment the gate charges (read from the local register or upvalue the callee was
    /// moved from), weighs that call as `1 + wgloop` bytecodes; every other loop is charged as before. 0 = off. Default 0 here, [`WGLOOP_PROCESS`] in a process.
    pub wgloop: u32,
    /// Section 78.4 (`outerlink`, docs/JIT_TRACE.md section 78.4): a side recording that reaches the head of an untraced loop of its root frame
    /// whose body contains a loop head with an installed trace (the outer loop of a traced inner loop) records on through the outer loop's
    /// iteration instead of aborting `SideUntraced`, and links at the inner head at any length (not `SideShort`). 0 = off. Default
    /// 0 here, [`OUTERLINK_PROCESS`] in a process.
    pub outerlink: u32,
    /// Section 78.5 (`efkeep`, docs/JIT_TRACE.md section 78.5): the persistent-entry-failure rule does not flush (`Rerec`) a root whose family
    /// has at least `efkeep` installed side traces: the failing entries keep going to tier 1 (or to the head's prelude) and the family's side
    /// traces stay (awfy/cd re-records 7 families and discards 52 traces). 0 = off. Default [`EFKEEP_PROCESS`].
    pub efkeep: u32,
    /// Section 81.2 (`eflazy`, docs/JIT_TRACE.md section 81.2): when a head's entry failures get persistent, the entry type checks of the installed root
    /// that the failing entry does not pass are remembered per head (`HeadData::eflazy`), and later root recordings of the head check those slots at
    /// their first use instead of in the entry segment. 0 = off. Default 0 here, [`EFLAZY_PROCESS`] in a process.
    pub eflazy: u32,
    /// Section 84.2 (`mrset`, docs/JIT_TRACE.md section 84.2): constructors filled by an open result list (`{ byte(s, i, j) }`): `string.byte(s, i, j)`
    /// with open results records (the count is guarded) and `SETLIST` with `B = 0` into a table the trace created grows its array part with the
    /// `ASIZE` helper (`luaH_resizearray`, as the interpreter) and stores (bit 0; bit 1: also an open list left by `VARARG`, `{ ... }`). 0 = off.
    /// Default 0 here, [`MRSET_PROCESS`] in a process.
    pub mrset: u32,
    /// Section 121D (`t1ic`): tier-1 inline caches of the constant-key hash probes: bit 0 = `GETFIELD` / `GETTABUP` / `SELF`, bit 1 =
    /// `SETFIELD` / `SETTABUP`, bit 2 = the chain walk of every constant-key probe compares the key's tag and pointer in memory. A per-site cell (owned by the prototype's `JitProto`) remembers the node offset and `lsizenode` of the last
    /// hit; the hit path guards `lsizenode` and the key in the cached node, a miss walks the chain and refills the cell. 0 = off. Default
    /// [`T1IC_PROCESS`] (process and tests).
    pub t1ic: u32,
    /// Section 156I (`strcmpfast`): the trace helper of string `<` / `<=` compares short strings with word loads
    /// (`rn_core::string::bytes_cmp_fast`) instead of libc `memcmp`. 0 = off, 1 = on; default [`STRCMPFAST_PROCESS`].
    pub strcmpfast: u32,
}

/// Section 156I: process value of [`TrLimits::strcmpfast`].
pub const STRCMPFAST_PROCESS: u32 = 1;

/// Section 121D: process value of [`TrLimits::t1ic`].
pub const T1IC_PROCESS: u32 = 7;

impl TrLimitsVals {
    /// Section 156J: the `coent` mask rn-core gets (`cobody` adds bit 3 to a non-zero mask).
    pub fn coent_effective(&self) -> u32 {
        if self.coent != 0 && self.cobody != 0 {
            self.coent | 8
        } else {
            self.coent
        }
    }

    /// The struct default without the mutants of the defaults (a constant: [`PROCESS_LIMITS`] is built from it).
    pub const fn base() -> TrLimitsVals {
        TrLimitsVals {
            polyhead: 0,
            pfam: PFAM_PROCESS,
            maxtrace: 1000,
            maxrecord: 4000,
            maxsnap: 500,
            maxside: MAXSIDE_PROCESS,
            polyside: POLYSIDE_PROCESS,
            polywait: POLYWAIT_PROCESS,
            heatside: HEATSIDE_PROCESS,
            heatwait: HEATWAIT_PROCESS,
            heatbudget: HEATBUDGET_PROCESS,
            heatdepth: HEATDEPTH_PROCESS,
            polyframes: POLYFRAMES_PROCESS,
            innerside: INNERSIDE_PROCESS,
            maxdepth: 4,
            unroll: 2,
            sidemin: 0,
            nest: 1,
            stitchmin: 32,
            loopunroll: 16,
            fnroot: 0,
            recnat: RECNAT_PROCESS,
            contok: 0,
            recany: RECANY_PROCESS,
            siderooms: SIDEROOMS_PROCESS,
            nilstore: NILSTORE_PROCESS,
            fnmin: 16,
            loopany: LOOPANY_PROCESS,
            loopanymax: LOOPANYMAX_PROCESS,
            laprune: LAPRUNE_PROCESS,
            cispare: CISPARE_PROCESS,
            cloreuse: CLOREUSE_PROCESS,
            sidestitchmin: 4,
            t3idx: T3IDX_PROCESS,
            t1inline: T1INLINE_PROCESS,
            lockstep: 1,
            dynmask: DYNMASK_PROCESS,
            ineffcover: INEFFCOVER_PROCESS,
            typesides: TYPESIDES_PROCESS,
            hoptop: HOPTOP_PROCESS,
            second: SECOND_PROCESS,
            rerootfam: 0,
            sretry: 0,
            libsite: 0,
            rerootgain: 0,
            rerootfn: 0,
            sbump: SBUMP_PROCESS,
            fretry: FRETRY_PROCESS,
            ccalls: CCALLS_PROCESS,
            armm: ARMM_PROCESS,
            f2ifl: F2IFL_PROCESS,
            headoff: HEADOFF_PROCESS,
            headadapt: HEADADAPT_PROCESS,
            t1q: T1Q_PROCESS,
            t1g: T1G_PROCESS,
            amt: AMT_PROCESS,
            rearmside: REARMSIDE_PROCESS,
            rearmclean: REARMCLEAN_PROCESS,
            sbump2: SBUMP2_PROCESS,
            stitch0: STITCH0_PROCESS,
            chaindepth: CHAINDEPTH_PROCESS,
            fibdiet: FIBDIET_PROCESS,
            fnpromo: FNPROMO_PROCESS,
            fnpromow: FNPROMOW_PROCESS,
            fnself: FNSELF_PROCESS,
            fnrec: FNREC_PROCESS,
            innerretry: INNERRETRY_PROCESS,
            sidenest: SIDENEST_PROCESS,
            nestkeep: NESTKEEP_PROCESS,
            leafdepth: LEAFDEPTH_PROCESS,
            domtop: DOMTOP_PROCESS,
            domn: DOMN_PROCESS,
            reroot: REROOT_PROCESS,
            rerootall: REROOTALL_PROCESS,
            rerootchk: REROOTCHK_PROCESS,
            rerootkeep: REROOTKEEP_PROCESS,
            ncallee: NCALLEE_PROCESS,
            chainre: CHAINRE_PROCESS,
            chainn: CHAINN_PROCESS,
            sidereplace: SIDEREPLACE_PROCESS,
            snapwaste: SNAPWASTE_PROCESS,
            snapneg: SNAPNEG_PROCESS,
            doomed: DOOMED_PROCESS,
            sidedefer: SIDEDEFER_PROCESS,
            tset: TSET_PROCESS,
            fck: 64,
            tfck: TFCK_PROCESS,
            tfon: TFON_PROCESS,
            framemin: 8,
            allocguard: 1,
            warm: 0,
            wgate: 0,
            wgcall: 0,
            tailhook: TAILHOOK_PROCESS,
            hdrlib: HDRLIB_PROCESS,
            sinkmt: SINKMT_PROCESS,
            sinkside: SINKSIDE_PROCESS,
            sinkseg: SINKSEG_PROCESS,
            sinkdead: SINKDEAD_PROCESS,
            hdrbar: HDRBAR_PROCESS,
            sinkphi: SINKPHI_PROCESS,
            closrec: CLOSREC_PROCESS,
            fnineff: FNINEFF_PROCESS,
            sidefnh: SIDEFNH_PROCESS,
            sinkroot: SINKROOT_PROCESS,
            sinkstub: SINKSTUB_PROCESS,
            topstub: 0,
            sinkmm: SINKMM_PROCESS,
            resink: RESINK_PROCESS,
            deep: DEEP_PROCESS,
            deepins: 300,
            deephop: 1,
            t1ccall: T1CCALL_PROCESS,
            t1cowrap: T1COWRAP_PROCESS,
            tfmt: TFMT_PROCESS,
            libcall: LIBCALL_PROCESS,
            retf: RETF_PROCESS,
            retfmax: RETFMAX_PROCESS,
            retfsel: RETFSEL_PROCESS,
            restarts: RESTARTS_PROCESS,
            blfirst: BLFIRST_PROCESS,
            t6: T6_PROCESS,
            upbar: UPBAR_PROCESS,
            tnextinl: TNEXTINL_PROCESS,
            randinl: RANDINL_PROCESS,
            centry: CENTRY_PROCESS,
            centrymin: CENTRY_MIN_IR,
            centrywait: CENTRY_WAIT,
            lazyci: LAZYCI_PROCESS,
            aidx: AIDX_PROCESS,
            bhoist: BHOIST_PROCESS,
            pollr15: POLLR15_PROCESS,
            xregs: XREGS_PROCESS,
            rearm: REARM_PROCESS,
            snapprune: SNAPPRUNE_PROCESS,
            hstoreguard: HSTOREGUARD_PROCESS,
            slotlive: SLOTLIVE_PROCESS,
            bytext: BYTEXT_PROCESS,
            mattpl: MATTPL_PROCESS,
            tnewfast: TNEWFAST_PROCESS,
            strtoinl: STRTOINL_PROCESS,
            purebx: PUREBX_PROCESS,
            farr: FARR_PROCESS,
            streqx: STREQX_PROCESS,
            bhcall: BHCALL_PROCESS,
            prunenil: PRUNENIL_PROCESS,
            snaplive: SNAPLIVE_PROCESS,
            pureb: PUREB_PROCESS,
            bytenopush: BYTENOPUSH_PROCESS,
            libnopush: LIBNOPUSH_PROCESS,
            convzero: CONVZERO_PROCESS,
            sideins: SIDEINS_PROCESS,
            dj: DJ_PROCESS,
            nfroot: NFROOT_PROCESS,
            compilerep: 0,
            modk: MODK_PROCESS,
            opencall: OPENCALL_PROCESS,
            landfix: LANDFIX_PROCESS,
            oframe: OFRAME_PROCESS,
            retfuse: RETFUSE_PROCESS,
            dynunroll: DYNUNROLL_PROCESS,
            recinl: RECINL_PROCESS,
            sidepush: SIDEPUSH_PROCESS,
            mfkeys: MFKEYS_PROCESS,
            sideback: SIDEBACK_PROCESS,
            sideblf: SIDEBLF_PROCESS,
            carena: CARENA_PROCESS,
            t1exit: T1EXIT_PROCESS,
            hdrcse: HDRCSE_PROCESS,
            mfdeep: MFDEEP_PROCESS,
            mfshare: MFSHARE_PROCESS,
            uvk: UVK_PROCESS,
            recq: RECQ_PROCESS,
            gcdefer: GCDEFER_PROCESS,
            coent: 0,
            coswitch: 0,
            cobody: 0,
            flink: FLINK_PROCESS,
            sloadhome: SLOADHOME_PROCESS,
            chainlive: CHAINLIVE_PROCESS,
            pushtag: PUSHTAG_PROCESS,
            rootproto: ROOTPROTO_PROCESS,
            tailf0: 0,
            patsite: PATSITE_PROCESS,
            strfntls: STRFNTLS_PROCESS,
            recx: 0,
            uvge: UVGE_PROCESS,
            gmtid: GMTID_PROCESS,
            numwiden: NUMWIDEN_PROCESS,

            abpred: ABPRED_PROCESS,
            tlpred: 0,
            tickjit: TICKJIT_PROCESS,
            loopdebt: LOOPDEBT_PROCESS,
            ldpol: LDPOL_PROCESS,
            mfside: MFSIDE_PROCESS,
            siteord: SITEORD_PROCESS,
            retremat: RETREMAT_PROCESS,
            dynmiss: DYNMISS_PROCESS,
            dynpol: 0,
            mfconst: MFCONST_PROCESS,
            selfst: SELFST_PROCESS,
            fwdnil: FWDNIL_PROCESS,
            dse: DSE_PROCESS,
            tbardedupe: TBARDEDUPE_PROCESS,
            arefhoist: AREFHOIST_PROCESS,
            retpad: RETPAD_PROCESS,
            lzinner: LZINNER_PROCESS,
            predl: PREDL_PROCESS,
            chainloop: CHAINLOOP_PROCESS,
            sidesub: SIDESUB_PROCESS,
            lzretfmax: LZRETFMAX_PROCESS,
            lzretf: LZRETF_PROCESS,
            peep: PEEP_PROCESS,
            smallkeys: SMALLKEYS_PROCESS,
            lazyexit: LAZYEXIT_PROCESS,
            denc: DENC_PROCESS,
            be2: BE2_PROCESS,
            fastemit: FASTEMIT_PROCESS,
            xdefer: XDEFER_PROCESS,
            strcmpfast: STRCMPFAST_PROCESS,
            nofwd: NOFWD_PROCESS,
            lazystub: LAZYSTUB_PROCESS,
            asmfuse: ASMFUSE_PROCESS,
            fusecov: FUSECOV_PROCESS,
            gexit: GEXIT_PROCESS,
            presize: PRESIZE_PROCESS,
            recunroll: RECUNROLL_PROCESS,
            unrollk: UNROLLK_PROCESS,
            unrollcode: UNROLLCODE_PROCESS,
            idfold: IDFOLD_PROCESS,
            lazyloop: LAZYLOOP_PROCESS,
            midfold: MIDFOLD_PROCESS,
            guarddiet: GUARDDIET_PROCESS,
            hkaddr: HKADDR_PROCESS,
            ixfuse: IXFUSE_PROCESS,
            cloop: CLOOP_PROCESS,
            leaadd: LEAADD_PROCESS,
            budhoist: BUDHOIST_PROCESS,
            pollk: POLLK_PROCESS,
            entrytrim: ENTRYTRIM_PROCESS,
            bhmin: BHMIN_PROCESS,
            nidx: NIDX_PROCESS,
            ivreduce: IVREDUCE_PROCESS,
            ivreduce2: IVREDUCE2_PROCESS,
            peelshare: PEELSHARE_PROCESS,
            peelabort: PEELABORT_PROCESS,
            stubn: STUBN_PROCESS,
            shapeguard: SHAPEGUARD_PROCESS,
            shapedemote: SHAPE_DEMOTE,
            shapemin: SHAPE_MIN,
            carrymin: CARRY_MIN_SLOTS as u32,
            carrylive: 1,
            regcarry: REGCARRY_PROCESS,
            lazypoison: 0,
            dlink: DLINK_PROCESS,
            slink: SLINK_PROCESS,
            rapol: RAPOL_PROCESS,
            regcall: REGCALL_PROCESS,
            t1call: T1CALL_PROCESS,
            memtune: MEMTUNE_PROCESS,
            codemap: CODEMAP_PROCESS,
            deepprobe: DEEPPROBE_PROCESS,
            t4: T4_PROCESS,
            innerlink: INNERLINK_PROCESS,
            lazydec: 0,
            tickkeep: 0,
            t5: T5_PROCESS,
            t7: T7_PROCESS,
            stitch: 0,
            fnleaf: 0,
            wgloop: 0,
            outerlink: 0,
            efkeep: 0,
            eflazy: 0,
            mrset: 0,
            t1ic: T1IC_PROCESS,
        }
    }
}

impl Default for TrLimitsVals {
    fn default() -> TrLimitsVals {
        #[allow(unused_mut)]
        let mut l = TrLimitsVals::base();
        if mutants::active("bb_default_ignored") {
            l.maxside = 64;
            l.tset = 0;
        }
        if mutants::active("polyside_default_ignored") {
            l.polyside = 0;
            l.polywait = 0;
            l.polyframes = 0;
        }
        if mutants::active("recnat_default_ignored") {
            l.recnat = 0;
        }
        if mutants::active("r2_default_ignored") {
            l.recany = 0;
            l.siderooms = 0;
            l.nilstore = 0;
        }
        if mutants::active("loopany_default_ignored") {
            l.loopany = 0;
        }
        if mutants::active("t3_default_ignored") {
            l.t3idx = 0;
        }
        if mutants::active("p2_default_ignored") {
            l.ineffcover = 0;
            l.typesides = 0;
        }
        if mutants::active("b5_default_ignored") {
            l.hoptop = 0;
            l.sinkmt = 0;
            l.sinkside = 0;
        }
        if mutants::active("centry_default_ignored") {
            l.centry = 0;
        }
        if mutants::active("rearmclean_default_ignored") {
            l.rearmclean = 0;
        }
        if mutants::active("tnextinl_default_ignored") {
            l.tnextinl = 0;
        }
        if mutants::active("libcall_default_ignored") {
            l.libcall = 0;
        }
        if mutants::active("b1_default_ignored") {
            l.tailhook = 0;
            l.hdrlib = 0;
        }
        if mutants::active("sinkroot_default_ignored") {
            l.sinkroot = 0;
        }
        if mutants::active("deep_default_ignored") {
            l.deep = 0;
        }
        if mutants::active("loopdiet_default_ignored") {
            l.pollr15 = 0;
        }
        if mutants::active("rearm_default_ignored") {
            l.rearm = 0;
        }
        l
    }
}

impl TrLimitsVals {
    /// Section 137K: the limits of a process without `RUSTYNAIL_JIT_TRACE_LIMITS`: [`TrLimitsVals::base`] with the process values that
    /// [`TrConfig::apply_process_limits`] sets (keep the two in step: `tr_core::s137k_process_limits_match` compares them).
    pub const fn process() -> TrLimitsVals {
        let mut l = TrLimitsVals::base();
        l.sidemin = SIDEMIN_PROCESS;
        l.lockstep = LOCKSTEP_PROCESS;
        l.wgate = WGATE_PROCESS;
        l.wgcall = WGCALL_PROCESS;
        l.stitch = STITCH_PROCESS;
        l.fnleaf = FNLEAF_PROCESS;
        l.efkeep = EFKEEP_PROCESS;
        l.eflazy = EFLAZY_PROCESS;
        l.wgloop = WGLOOP_PROCESS;
        l.outerlink = OUTERLINK_PROCESS;
        l.mrset = MRSET_PROCESS;
        l.sretry = SRETRY_PROCESS;
        l.reroot = REROOT_PROCESS_ON;
        l.rerootkeep = REROOTKEEP_PROCESS_ON;
        l.rerootgain = REROOTGAIN_PROCESS;
        l.libsite = LIBSITE_PROCESS;
        l.t5 = T5_PROCESS_ON;
        l.lazydec = LAZYDEC_PROCESS;
        l.tailf0 = TAILF0_PROCESS;
        l.recq = RECQ_PROCESS_ON;
        l.gcdefer = GCDEFER_PROCESS_ON;
        l.coent = COENT_PROCESS;
        l.coswitch = COSWITCH_PROCESS;
        l.cobody = COBODY_PROCESS;
        if l.budhoist != 0 {
            l.budhoist |= 2;
        }
        if l.tbardedupe != 0 {
            l.tbardedupe |= 2;
        }
        l.topstub = TOPSTUB_PROCESS;
        l.recx = RECX_PROCESS;
        l.tickkeep = TICKKEEP_PROCESS;
        l.loopdebt = LOOPDEBT_PROCESS_ON;
        l.dynunroll = DYNUNROLL_PROCESS_ON;
        l.dynmiss = DYNMISS_PROCESS_ON;
        l.dynpol = DYNPOL_PROCESS_ON;
        l.sinkphi = SINKPHI_PROCESS_ON;
        l.stubn = STUBN_PROCESS_ON;
        l.pollk = POLLK_PROCESS_ON;
        l.slink = SLINK_PROCESS_ON;
        l
    }

    /// Parses `name=value,...`; returns the limits and the offending items.
    pub fn parse(s: &str) -> (TrLimitsVals, Vec<String>) {
        let mut l = TrLimitsVals::default();
        let mut bad = Vec::new();
        for w in s.split([' ', ',']).filter(|w| !w.is_empty()) {
            let Some((k, v)) = w.split_once('=') else {
                bad.push(w.to_string());
                continue;
            };
            let Ok(v) = v.parse::<u32>() else {
                bad.push(w.to_string());
                continue;
            };
            match k {
                "maxtrace" if v > 0 => l.maxtrace = v,
                "maxrecord" if v > 0 => l.maxrecord = v,
                "maxsnap" if v > 0 => l.maxsnap = v,
                "maxside" => l.maxside = v,
                "polyside" => l.polyside = v,
                "polywait" => l.polywait = v,
                "heatside" => l.heatside = v.min(256),
                "heatwait" => l.heatwait = v.clamp(1, 255),
                "heatbudget" => l.heatbudget = v,
                "heatdepth" => l.heatdepth = v,
                "polyframes" => l.polyframes = v,
                "innerside" => l.innerside = v,
                "maxdepth" => l.maxdepth = v,
                "unroll" => l.unroll = v,
                "sidemin" => l.sidemin = v,
                "nest" => l.nest = v.min(2),
                "stitchmin" => l.stitchmin = v,
                "loopunroll" => l.loopunroll = v,
                "fnroot" => l.fnroot = v.min(1),
                "recnat" => l.recnat = v.min(1),
                "contok" => l.contok = v.min(2),
                "recany" => l.recany = v.min(1),
                "siderooms" => l.siderooms = v.min(1),
                "nilstore" => l.nilstore = v.min(1),
                "fnmin" => l.fnmin = v,
                "loopany" => l.loopany = v.min(1),
                "loopanymax" => l.loopanymax = v,
                "laprune" => l.laprune = v.min(1),
                "cispare" => l.cispare = v.min(3),
                "cloreuse" => l.cloreuse = v.min(1),
                "sidestitchmin" => l.sidestitchmin = v,
                "t3idx" => l.t3idx = v.min(4),
                "t1inline" => l.t1inline = v.min(2047),
                "lockstep" => l.lockstep = v.min(1_000_000),
                "dynmask" => l.dynmask = v.min(1),
                "ineffcover" => l.ineffcover = v.min(1),
                "typesides" => l.typesides = v.min(1),
                "hoptop" => l.hoptop = v.min(100),
                "second" => l.second = v.min(3),
                "sbump" => l.sbump = v.min(4),
                "fretry" => l.fretry = v.min(1),
                "ccalls" => l.ccalls = v.min(1),
                "armm" => l.armm = v.min(1),
                "f2ifl" => l.f2ifl = v.min(1),
                "headoff" => l.headoff = v.min(63),
                "headadapt" => l.headadapt = v.min(0xffff),
                "t1q" => l.t1q = v.min(0x7f) | 0x80,
                "t1g" => l.t1g = v.min(0x7f) | 0x80,
                "polyhead" => l.polyhead = v.min(63),
                "pfam" => l.pfam = v.min(127),
                "amt" => l.amt = v.min(1),
                "rearmside" => l.rearmside = v.min(64),
                "rearmclean" => l.rearmclean = v.min(1),
                "sbump2" => l.sbump2 = v.min(8),
                "stitch0" => l.stitch0 = v.min(1),
                "chaindepth" => l.chaindepth = v.min(256),
                "fibdiet" => l.fibdiet = v.min(15),
                "fnpromo" => l.fnpromo = v.min(64),
                "fnpromow" => l.fnpromow = v.min(12),
                "fnself" => l.fnself = v.min(200),
                "fnrec" => l.fnrec = v.min(64),
                "innerretry" => l.innerretry = v.min(16),
                "sidenest" => l.sidenest = v.min(1),
                "nestkeep" => l.nestkeep = v.min(1),
                "leafdepth" => l.leafdepth = v.min(31),
                "domtop" => l.domtop = v.min(100),
                "domn" => l.domn = v,
                "reroot" => l.reroot = v.min(100),
                "rerootall" => l.rerootall = v.min(100),
                "rerootchk" => l.rerootchk = v,
                "rerootkeep" => l.rerootkeep = v.min(100),
                "rerootfam" => l.rerootfam = v.min(1024),
                "sretry" => l.sretry = v.min(1023),
                "libsite" => l.libsite = v.min(1),
                "rerootgain" => l.rerootgain = v.min(10000),
                "rerootfn" => l.rerootfn = v.min(1),
                "ncallee" => l.ncallee = v.min(1),
                "chainre" => l.chainre = v.min(100),
                "chainn" => l.chainn = v,
                "sidereplace" => l.sidereplace = v.min(100),
                "snapwaste" => l.snapwaste = v.min(500),
                "snapneg" => l.snapneg = v.min(3),
                "doomed" => l.doomed = v.min(63),
                "sidedefer" => l.sidedefer = v.min(1 << 21),
                "tset" => l.tset = v.min(31),
                "fck" => l.fck = v.clamp(1, 1024),
                "tfck" => l.tfck = v.min(1024),
                "tfon" => l.tfon = v.min(1),
                "framemin" => l.framemin = v,
                "allocguard" => l.allocguard = v.min(1),
                "warm" => l.warm = v,
                "wgate" => l.wgate = v,
                "wgcall" => l.wgcall = v.min(1024),
                "tailhook" => l.tailhook = v.min(2),
                "hdrlib" => l.hdrlib = v.min(4),
                "sinkmt" => l.sinkmt = v.min(1),
                "sinkside" => l.sinkside = v.min(4),
                "sinkseg" => l.sinkseg = v.min(1),
                "sinkdead" => l.sinkdead = v.min(1),
                "hdrbar" => l.hdrbar = v & 59,
                "sinkphi" => l.sinkphi = v.min(1),
                "closrec" => l.closrec = v.min(3),
                "fnineff" => l.fnineff = v.min(1),
                "sidefnh" => l.sidefnh = v.min(1),
                "sinkroot" => l.sinkroot = v.min(2),
                "sinkstub" => l.sinkstub = v.min(1),
                "topstub" => l.topstub = v.min(1),
                "sinkmm" => l.sinkmm = v.min(1),
                "resink" => l.resink = v.min(1),
                "deep" => l.deep = v.min(8),
                "deepins" if v > 0 => l.deepins = v,
                "deephop" => l.deephop = v.min(1),
                "t1ccall" => l.t1ccall = v.min(1),
                "t1cowrap" => l.t1cowrap = v.min(1),
                "tfmt" => l.tfmt = v.min(1),
                "libcall" => l.libcall = v.min(262143),
                "retf" => l.retf = v.min(32767),
                "retfmax" => l.retfmax = v.min(8),
                "retfsel" => l.retfsel = v.min(1),
                "restarts" => l.restarts = v.min(4),
                "blfirst" => l.blfirst = v.min(31),
                "t6" => l.t6 = v.min(3),
                "upbar" => l.upbar = v.min(1),
                "tnextinl" => l.tnextinl = v.min(3),
                "randinl" => l.randinl = v.min(1),
                "centry" => l.centry = v.min(2),
                "centrymin" => l.centrymin = v.min(100_000),
                "centrywait" => l.centrywait = v.min(1000),
                "lazyci" => l.lazyci = v.min(2),
                "aidx" => l.aidx = v.min(1),
                "bhoist" => l.bhoist = v.min(1),
                "pollr15" => l.pollr15 = v.min(2),
                "xregs" => l.xregs = v.min(3),
                "rearm" => l.rearm = v.min(64),
                "snapprune" => l.snapprune = v.min(2),
                "hstoreguard" => l.hstoreguard = v.min(1),
                "slotlive" => l.slotlive = v.min(1),
                "bytext" => l.bytext = v.min(1),
                "mattpl" => l.mattpl = v.min(1),
                "tnewfast" => l.tnewfast = v.min(7),
                "strtoinl" => l.strtoinl = v.min(1),
                "purebx" => l.purebx = v.min(1),
                "farr" => l.farr = v.min(1),
                "streqx" => l.streqx = v.min(1),
                "bhcall" => l.bhcall = v.min(1),
                "prunenil" => l.prunenil = v.min(1),
                "snaplive" => l.snaplive = v.min(7),
                "pureb" => l.pureb = v.min(1),
                "bytenopush" => l.bytenopush = v.min(7),
                "libnopush" => l.libnopush = v.min(1),
                "convzero" => l.convzero = v.min(1),
                "sideins" => l.sideins = v.clamp(100, 3900),
                "dj" => l.dj = v.min(3),
                "nfroot" => l.nfroot = v.min(3),
                "compilerep" => l.compilerep = v.min(64),
                "modk" => l.modk = v.min(3),
                "opencall" => l.opencall = v.min(1),
                "landfix" => l.landfix = v.min(1),
                "oframe" => l.oframe = v.min(1),
                "retfuse" => l.retfuse = v.min(3),
                "dynunroll" => l.dynunroll = v.min(127),
                "recinl" => l.recinl = v.min(15),
                "sidepush" => l.sidepush = v.min(1),
                "mfkeys" => l.mfkeys = v.min(1),
                "sideback" => l.sideback = v.min(15),
                "sideblf" => l.sideblf = v.min(511),
                "carena" => l.carena = v.min(1),
                "t1exit" => l.t1exit = v.min(15),
                "hdrcse" => l.hdrcse = v.min(3),
                "mfdeep" => l.mfdeep = v.min(1),
                "mfshare" => l.mfshare = v.min(1),
                "uvk" => l.uvk = v.min(15),
                "recq" => l.recq = v.min(1),
                "gcdefer" => l.gcdefer = v.min(31),
                "coent" => l.coent = v.min(4095),
                "coswitch" => l.coswitch = v.min(1),
                "cobody" => l.cobody = v.min(1),
                "flink" => l.flink = v.min(1),
                "sloadhome" => l.sloadhome = v.min(3),
                "chainlive" => l.chainlive = v.min(1),
                "pushtag" => l.pushtag = v.min(1),
                "rootproto" => l.rootproto = v.min(1),
                "tailf0" => l.tailf0 = v.min(7),
                "patsite" => l.patsite = v.min(1),
                "strfntls" => l.strfntls = v.min(1),
                "recx" => l.recx = v.min(63),
                "uvge" => l.uvge = v.min(1),
                "gmtid" => l.gmtid = v.min(1),
                "numwiden" => l.numwiden = v.min(15),

                "abpred" => l.abpred = v.min(255),
                "tlpred" => l.tlpred = v.min(15),
                "tickjit" => l.tickjit = v.min(31),
                "loopdebt" => l.loopdebt = v.min(1 << 28),
                "ldpol" => l.ldpol = v.min(1),
                "mfside" => l.mfside = v.min(1),
                "siteord" => l.siteord = v.min(1),
                "retremat" => l.retremat = v.min(1),
                "dynmiss" => l.dynmiss = v.min(1000),
                "dynpol" => l.dynpol = v.min(255),
                "mfconst" => l.mfconst = v.min(1),
                "selfst" => l.selfst = v.min(1),
                "fwdnil" => l.fwdnil = v.min(1),
                "dse" => l.dse = v.min(1),
                "tbardedupe" => l.tbardedupe = v.min(3),
                "arefhoist" => l.arefhoist = v.min(1),
                "retpad" => l.retpad = v.min(1),
                "lzinner" => l.lzinner = v.min(1),
                "predl" => l.predl = v.min(1),
                "chainloop" => l.chainloop = v.min(63),
                "sidesub" => l.sidesub = v.min(1),
                "lzretfmax" => l.lzretfmax = v.min(1023),
                "lzretf" => l.lzretf = v.min(63),
                "peep" => l.peep = v.min(31),
                "smallkeys" => l.smallkeys = v.min(7),
                "lazyexit" => l.lazyexit = v.min(1),
                "denc" => l.denc = v.min(1),
                "be2" => l.be2 = v.min(15),
                "fastemit" => l.fastemit = v.min(0x1ff),
                "xdefer" => l.xdefer = v.min(1),
                "strcmpfast" => l.strcmpfast = v.min(1),
                "nofwd" => l.nofwd = v.min(1),
                "lazystub" => l.lazystub = v.min(1),
                "asmfuse" => l.asmfuse = v.min(2),
                "fusecov" => l.fusecov = v.min(31),
                "gexit" => l.gexit = v.min(3),
                "presize" => l.presize = v.min(1),
                "recunroll" => l.recunroll = v.min(2),
                "unrollk" => l.unrollk = v.clamp(1, MAX_UNROLL_K),
                "unrollcode" => l.unrollcode = v,
                "idfold" => l.idfold = v.min(1),
                "lazyloop" => l.lazyloop = v.min(2),
                "midfold" => l.midfold = v.min(2),
                "guarddiet" => l.guarddiet = v.min(1),
                "hkaddr" => l.hkaddr = v.min(1),
                "ixfuse" => l.ixfuse = v.min(1),
                "cloop" => l.cloop = v.min(15),
                "leaadd" => l.leaadd = v.min(1),
                "budhoist" => l.budhoist = v.min(3),
                "pollk" => l.pollk = v.min(1 << 20),
                "entrytrim" => l.entrytrim = v.min(3),
                "bhmin" => l.bhmin = v.min(1 << 30),
                "nidx" => l.nidx = v.min(1),
                "ivreduce" => l.ivreduce = v.min(1),
                "ivreduce2" => l.ivreduce2 = v.min(8),
                "peelshare" => l.peelshare = v.min(1),
                "peelabort" => l.peelabort = v.min(2),
                "stubn" => l.stubn = v.clamp(1, 255),
                "shapeguard" => l.shapeguard = v.min(1),
                "shapedemote" if v > 0 => l.shapedemote = v,
                "shapemin" => l.shapemin = v.min(64),
                "carrymin" => l.carrymin = v,
                "carrylive" => l.carrylive = v.min(1),
                "regcarry" => l.regcarry = v.min(3),
                "lazypoison" => l.lazypoison = v.min(1),
                "dlink" => l.dlink = v.min(3),
                "slink" => l.slink = v.min(15),
                "rapol" => l.rapol = v & super::ra::RAPOL_ALL,
                "regcall" => l.regcall = v.min(3),
                "deepprobe" => l.deepprobe = v.min(64),
                "t4" => l.t4 = v.min(3),
                "innerlink" => l.innerlink = v.min(127),
                "lazydec" => l.lazydec = v.min(1),
                "tickkeep" => l.tickkeep = v.min(1),
                "t5" => l.t5 = v.min(7),
                "t7" => l.t7 = v.min(15),
                "stitch" => l.stitch = v.min(127),
                "fnleaf" => l.fnleaf = v.min(8191),
                "wgloop" => l.wgloop = v.min(1024),
                "outerlink" => l.outerlink = v.min(1),
                "efkeep" => l.efkeep = v.min(1024),
                "eflazy" => l.eflazy = v.min(1),
                "mrset" => l.mrset = v.min(3),
                "t1ic" => l.t1ic = v.min(7),
                "t1call" => l.t1call = v.min(0x7f) | 0x80,
                "memtune" => l.memtune = v.min(1),
                "codemap" => l.codemap = v.min(1),
                _ => bad.push(w.to_string()),
            }
        }
        (l, bad)
    }
}

/// Section 137K: the limits a process runs with when `RUSTYNAIL_JIT_TRACE_LIMITS` is not set (the struct default with the process values of
/// [`TrConfig::apply_process_limits`]); a constant, so that a build without the `jit-knobs` feature folds every limit test.
pub const PROCESS_LIMITS: TrLimitsVals = TrLimitsVals::process();

/// Section 156I: the `strcmpfast` value of the last parsed limits (a build with `jit-knobs`; the trace helper has no state to read it from).
#[cfg(feature = "jit-knobs")]
pub static STRCMPFAST_DYN: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(STRCMPFAST_PROCESS);

/// Section 156I: is `strcmpfast` on?
#[inline(always)]
pub fn strcmpfast_on() -> bool {
    #[cfg(feature = "jit-knobs")]
    {
        STRCMPFAST_DYN.load(std::sync::atomic::Ordering::Relaxed) != 0
    }
    #[cfg(not(feature = "jit-knobs"))]
    {
        PROCESS_LIMITS.strcmpfast != 0
    }
}

/// Section 137K: with the `jit-knobs` feature (tests, the jit-diff harness) the limits are a value of a state's configuration, parsed from
/// `RUSTYNAIL_JIT_TRACE_LIMITS`.
#[cfg(feature = "jit-knobs")]
pub type TrLimits = TrLimitsVals;

/// Section 137K: without the `jit-knobs` feature (the shipped build) the limits are the constant [`PROCESS_LIMITS`]: `limits.x` reads a field of
/// a static whose value the compiler knows, so every option test on the compile path folds and the code of an option that is off is removed.
#[cfg(not(feature = "jit-knobs"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrLimits;

#[cfg(not(feature = "jit-knobs"))]
static PROCESS_LIMITS_STATIC: TrLimitsVals = PROCESS_LIMITS;

#[cfg(not(feature = "jit-knobs"))]
impl std::ops::Deref for TrLimits {
    type Target = TrLimitsVals;
    #[inline(always)]
    fn deref(&self) -> &TrLimitsVals {
        &PROCESS_LIMITS_STATIC
    }
}

/// Everything the trace runtime reads from the environment (`RUSTYNAIL_JIT_TRACE*`, `RUSTYNAIL_JIT_VERBOSE`,
/// `RUSTYNAIL_JIT_DUMP`), per state (tests override it with [`rt::set_trace`]).
#[derive(Clone, Debug)]
pub struct TrConfig {
    /// `RUSTYNAIL_JIT_TRACE`.
    pub mode: TrMode,
    /// Back-edges per head before recording (`RUSTYNAIL_JIT_TRACE_HOT`, first number).
    pub hot_loop: i32,
    /// Exits per exit site before a side trace / re-record (second number).
    pub hot_exit: u32,
    /// `RUSTYNAIL_JIT_TRACE_OPT`.
    pub opts: TraceOpts,
    /// `RUSTYNAIL_JIT_TRACE_LIMITS`.
    pub limits: TrLimits,
    /// `RUSTYNAIL_JIT_VERBOSE`: 0 off, 1 summary, 2 events.
    pub verbose: u8,
    /// F5: `RUSTYNAIL_JIT_TRACE_PREF` (X5): who owns a nest first, the tracer (default) or J4's regions.
    pub pref: TrPref,
    /// `RUSTYNAIL_JIT_DUMP=dir`.
    pub dump: Option<String>,
    /// Problems found while parsing (unknown options, bad numbers); printed at verbose >= 1.
    pub warnings: Vec<String>,
}

impl TrConfig {
    /// Defaults of `mode`: 256/16 back-edges/exits, `Always`: 1/2.
    #[allow(clippy::default_constructed_unit_structs)] // (a unit struct without `jit-knobs`)
    pub fn for_mode(mode: TrMode) -> TrConfig {
        let (hot_loop, hot_exit) = if mode == TrMode::Always {
            (1, 2)
        } else {
            (256, 16)
        };
        TrConfig {
            mode,
            hot_loop,
            hot_exit,
            opts: TraceOpts::default(),
            limits: TrLimits::default(),
            verbose: 0,
            pref: TrPref::Trace,
            dump: None,
            warnings: Vec::new(),
        }
    }

    /// The pure part of [`TrConfig::from_env`]. `mode`: `RUSTYNAIL_JIT_TRACE` (`off`/`on`/`always`; unset or empty =
    /// `on` since F9, unknown = `off` with a warning), `hot`: `loop[,exit]`, `opt`: `RUSTYNAIL_JIT_TRACE_OPT`, `limits`:
    /// `RUSTYNAIL_JIT_TRACE_LIMITS`, `verbose`: `RUSTYNAIL_JIT_VERBOSE`.
    pub fn parse(
        mode: Option<&str>,
        hot: Option<&str>,
        opt: Option<&str>,
        limits: Option<&str>,
        verbose: Option<&str>,
    ) -> TrConfig {
        let mut warnings = Vec::new();
        let m = match mode.map(|m| m.trim().to_ascii_lowercase()).as_deref() {
            Some("off" | "0" | "false") => TrMode::Off,
            // F9 (D3): unset or empty = `on` in every build that has the trace compiler
            None | Some("" | "on" | "1" | "true") => TrMode::On,
            Some("always") => TrMode::Always,
            Some(o) => {
                warnings.push(format!("unknown RUSTYNAIL_JIT_TRACE value {o:?} (off)"));
                TrMode::Off
            }
        };
        let mut c = TrConfig::for_mode(m);
        if let Some(h) = hot {
            let mut it = h.split(',').map(str::trim);
            if let Some(l) = it.next().filter(|s| !s.is_empty()) {
                match l.parse::<i32>() {
                    Ok(v) if v >= 1 => c.hot_loop = v,
                    _ => warnings.push(format!("bad RUSTYNAIL_JIT_TRACE_HOT loop count {l:?}")),
                }
            }
            if let Some(e) = it.next().filter(|s| !s.is_empty()) {
                match e.parse::<u32>() {
                    Ok(v) if v >= 1 => c.hot_exit = v,
                    _ => warnings.push(format!("bad RUSTYNAIL_JIT_TRACE_HOT exit count {e:?}")),
                }
            }
        }
        if let Some(o) = opt {
            let (opts, bad) = TraceOpts::parse_lenient(o);
            c.opts = opts;
            warnings.extend(bad);
        }
        #[cfg(feature = "jit-knobs")]
        if let Some(l) = limits {
            let (lim, bad) = TrLimits::parse(l);
            STRCMPFAST_DYN.store(lim.strcmpfast, std::sync::atomic::Ordering::Relaxed);
            c.limits = lim;
            warnings.extend(bad.into_iter().map(|b| format!("bad trace limit {b:?}")));
        }
        // section 137K: a build without `jit-knobs` runs the process limits only
        #[cfg(not(feature = "jit-knobs"))]
        if limits.is_some_and(|l| !l.trim().is_empty()) {
            warnings.push(
                "RUSTYNAIL_JIT_TRACE_LIMITS ignored: built without the jit-knobs feature"
                    .to_string(),
            );
        }
        c.verbose = match verbose.map(str::trim) {
            None | Some("" | "0") => 0,
            Some("1") => 1,
            Some(_) => 2,
        };
        c.warnings = warnings;
        c
    }

    /// TR30: Lua 5.4 traces are supported since F7a (the prototype refused them); kept as the single place where a
    /// configuration is validated against the build.
    pub fn checked(self) -> TrConfig {
        self
    }

    /// P-F: the limits that differ between a process (`rnlua`) and the struct defaults the tests use: side traces of fewer than
    /// [`SIDEMIN_PROCESS`] bytecodes are refused unless the limits string names `sidemin` itself; `recnat` is [`RECNAT_PROCESS`]
    /// unless the limits string names `recnat`.
    pub fn apply_process_limits(&mut self, limits_env: Option<&str>) {
        #[cfg(not(feature = "jit-knobs"))]
        let _ = limits_env;
        #[cfg(feature = "jit-knobs")]
        {
            // The struct default of every knob is the shipped value (K3a). Only the three that differ for a process remain here.
            if !names_limit(limits_env, "sidemin") && !mutants::active("sidemin_default_ignored") {
                self.limits.sidemin = SIDEMIN_PROCESS;
            }
            // BUNDLE-M C1: the lockstep cross-check of the recorder (an assert-only oracle: it does not change what is recorded) is on in tests, off in a process
            if !names_limit(limits_env, "lockstep") {
                self.limits.lockstep = LOCKSTEP_PROCESS;
            }
            // BUNDLE-1: a deterministic work budget instead of the time gate (`warm=` or `wgate=` named: as named; `warm=0` switches every gate off)
            if !(names_limit(limits_env, "warm") || names_limit(limits_env, "wgate"))
                && !mutants::active("b1_default_ignored")
            {
                self.limits.wgate = WGATE_PROCESS;
            } else if names_limit(limits_env, "warm") && !names_limit(limits_env, "wgate") {
                self.limits.wgate = 0;
            }
            if !names_limit(limits_env, "wgcall") {
                self.limits.wgcall = WGCALL_PROCESS;
            }
            // section 78.7 (`stitch`, `fnleaf`): likewise
            if !names_limit(limits_env, "stitch") {
                self.limits.stitch = STITCH_PROCESS;
            }
            if !names_limit(limits_env, "fnleaf") {
                self.limits.fnleaf = FNLEAF_PROCESS;
            }
            // section 78.8 (`efkeep`): likewise
            if !names_limit(limits_env, "efkeep") {
                self.limits.efkeep = EFKEEP_PROCESS;
            }
            if !names_limit(limits_env, "eflazy") {
                self.limits.eflazy = EFLAZY_PROCESS;
            }
            // section 78 (`wgloop`, `outerlink`): on in a process; the struct default 0 keeps the tests' formation as it was
            if !names_limit(limits_env, "wgloop") {
                self.limits.wgloop = WGLOOP_PROCESS;
            }
            if !names_limit(limits_env, "outerlink") {
                self.limits.outerlink = OUTERLINK_PROCESS;
            }
            if !names_limit(limits_env, "mrset") {
                self.limits.mrset = MRSET_PROCESS;
            }
            // section 94.1 (`sretry`, `reroot`, `rerootkeep`, `rerootgain`): on in a process, struct defaults 0
            if !names_limit(limits_env, "sretry") {
                self.limits.sretry = SRETRY_PROCESS;
            }
            if !names_limit(limits_env, "reroot") {
                self.limits.reroot = REROOT_PROCESS_ON;
            }
            if !names_limit(limits_env, "rerootkeep") {
                self.limits.rerootkeep = REROOTKEEP_PROCESS_ON;
            }
            if !names_limit(limits_env, "rerootgain") {
                self.limits.rerootgain = REROOTGAIN_PROCESS;
            }
            // section 94.3 (`libsite`, `t5`): on in a process, struct defaults 0
            if !names_limit(limits_env, "libsite") {
                self.limits.libsite = LIBSITE_PROCESS;
            }
            if !names_limit(limits_env, "t5") {
                self.limits.t5 = T5_PROCESS_ON;
            }
            // section 86.2: `lazydec` is on in a process (the struct default, used by the tests, stays 0)
            if !names_limit(limits_env, "lazydec") {
                self.limits.lazydec = LAZYDEC_PROCESS;
            }
            if !names_limit(limits_env, "tailf0") {
                self.limits.tailf0 = TAILF0_PROCESS;
            }
            // section 122B.1: `recq` and `gcdefer` are on in a process (the struct defaults, used by the tests, stay 0)
            if !names_limit(limits_env, "recq") {
                self.limits.recq = RECQ_PROCESS_ON;
            }
            if !names_limit(limits_env, "gcdefer") {
                self.limits.gcdefer = GCDEFER_PROCESS_ON;
            }
            // section 118: `coent` is on in a process (the struct default, used by the tests, stays 0)
            if !names_limit(limits_env, "coent") {
                self.limits.coent = COENT_PROCESS;
            }
            if !names_limit(limits_env, "coswitch") {
                self.limits.coswitch = COSWITCH_PROCESS;
            }
            if !names_limit(limits_env, "cobody") {
                self.limits.cobody = COBODY_PROCESS;
            }
            // section 111B.8: bit 1 of `budhoist` is on in a process (the struct default, used by the tests, stays [`BUDHOIST_PROCESS`])
            if !names_limit(limits_env, "budhoist") && self.limits.budhoist != 0 {
                self.limits.budhoist |= 2;
            }
            if !names_limit(limits_env, "tbardedupe") && self.limits.tbardedupe != 0 {
                self.limits.tbardedupe |= 2;
            }
            if !names_limit(limits_env, "topstub") {
                self.limits.topstub = TOPSTUB_PROCESS;
            }
            if !names_limit(limits_env, "recx") {
                self.limits.recx = RECX_PROCESS;
            }
            if !names_limit(limits_env, "tickkeep") {
                self.limits.tickkeep = TICKKEEP_PROCESS;
            }
            // section 105 (`loopdebt`, `dynunroll`, `dynmiss`, `dynpol`): on in a process, struct defaults 0
            if !names_limit(limits_env, "loopdebt") {
                self.limits.loopdebt = LOOPDEBT_PROCESS_ON;
            }
            if !names_limit(limits_env, "dynunroll") {
                self.limits.dynunroll = DYNUNROLL_PROCESS_ON;
            }
            if !names_limit(limits_env, "dynmiss") {
                self.limits.dynmiss = DYNMISS_PROCESS_ON;
            }
            if !names_limit(limits_env, "dynpol") {
                self.limits.dynpol = DYNPOL_PROCESS_ON;
            }
            // section 129B.4: `sinkphi` is on in a process (the struct default, used by the tests, stays 0)
            if !names_limit(limits_env, "sinkphi") {
                self.limits.sinkphi = SINKPHI_PROCESS_ON;
            }
            if !names_limit(limits_env, "stubn") {
                self.limits.stubn = STUBN_PROCESS_ON;
            }
            if !names_limit(limits_env, "pollk") {
                self.limits.pollk = POLLK_PROCESS_ON;
            }
            if !names_limit(limits_env, "slink") {
                self.limits.slink = SLINK_PROCESS_ON;
            }
        }
    }

    /// Reads the environment.
    pub fn from_env() -> TrConfig {
        let g = |k: &str| rn_core::env_cache::get(k);
        let limits = g("RUSTYNAIL_JIT_TRACE_LIMITS");
        let trace = std::env::var("RUSTYNAIL_JIT_TRACE").ok();
        let verbose = std::env::var("RUSTYNAIL_JIT_VERBOSE").ok();
        let mut c = TrConfig::parse(
            trace.as_deref(),
            g("RUSTYNAIL_JIT_TRACE_HOT"),
            g("RUSTYNAIL_JIT_TRACE_OPT"),
            limits,
            verbose.as_deref(),
        );
        c.dump = g("RUSTYNAIL_JIT_DUMP")
            .filter(|d| !d.is_empty())
            .map(str::to_owned);
        c.apply_process_limits(limits);
        // P-G: ... and the start gate for short scripts
        match g("RUSTYNAIL_JIT_TRACE_PREF").map(str::trim) {
            Some("region") => c.pref = TrPref::Region,
            Some("trace" | "") | None => {}
            Some(o) => c.warnings.push(format!(
                "unknown RUSTYNAIL_JIT_TRACE_PREF value {o:?} (trace)"
            )),
        }
        c
    }

    /// The process-wide configuration (read once).
    pub fn process() -> TrConfig {
        static C: OnceLock<TrConfig> = OnceLock::new();
        C.get_or_init(TrConfig::from_env).clone()
    }
}

// ---- ids --------------------------------------------------------------------------------------------------

/// Identity of a recording or trace: a slot of the state's trace table plus a generation counter that is bumped
/// whenever the slot is freed, so an id that outlived its trace is recognisably stale (TR32).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TrId {
    /// Slot in the state's trace table (this is the `trace_id` the exit area carries).
    pub slot: u32,
    /// Generation of the slot when the id was handed out.
    pub gen: u32,
}

/// Lifecycle of a loop head (3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadState {
    /// Counting back-edges (initial state; a head that never got hot stays here, "cold").
    Warm,
    /// A recording started at this head is active.
    Recording,
    /// The root trace of the head is installed.
    Traced,
    /// Blacklisted: tier 1 owns the loop for good.
    Black,
}

/// Why a trace is flushed; decides the state the head returns to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushWhy {
    /// Hot type-guard exit or persistent entry failures: re-record from the observed types (`rerec += 1`).
    Rerec,
    /// H3-G: a sunk allocation site was demoted (its exits materialise it too often): same head transition as `Dep` (re-record, no penalty).
    Unsink,
    /// Q2: most entries leave through a pre-roll guard (the trace never completes an iteration); same head
    /// transition as `Rerec` (`rerec += 1`, blacklist after [`MAX_RERECORD`]).
    Ineffective,
    /// A dependency prototype is being freed.
    Dep,
    /// C36: the root was recorded on a rare path of its loop (most entries hop through one side trace): re-record, no penalty, once per head.
    Dom,
    /// E1: the prototype was demoted to `k = 1` (section 34.2): its unrolled function-entry family is flushed and re-recorded, no penalty.
    Unroll,
    /// P3 (`chainre`): the child subtree of a pass-through callee-guard exit is flushed so that the exit records the currently hot callee first (side traces only: no head transition).
    Chain,
    /// Code cap or `maxtrace` reached (flush all, global penalty).
    Cap,
    /// The mode was switched off / the state closes.
    Off,
    /// F5 (TR19b(a)): the outer head of the nest went `Black`; the nest goes to J4, its traces are flushed and its heads
    /// become `Black`.
    Nest,
}

/// `exit hot` site classes (3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitSite {
    /// `SLOAD` / `ALOAD` / `ULOAD` typecheck exit.
    TypeGuard,
    /// Branch, bounds, loop-exit, callee-identity guards.
    Other,
    /// P-B: the guard behind a class-A allocation (`NE %alloc, 0` after `TNEW` / `SNEW` / `CONCAT` / `LIB`): taken when the
    /// collector would step right behind the allocation. No side trace is recorded for it (the side trace would allocate, and exit,
    /// again); the exit-storm rule [`alloc_storm`] watches how often it is taken.
    Alloc,
}

// ---- per-head data ----------------------------------------------------------------------------------------

/// `entry_ok` stops counting here (the entry sequence of P5c tests `>= ENTRY_OK_CAP` before incrementing: no wrap).
pub const ENTRY_OK_CAP: u32 = i32::MAX as u32;

thread_local! {
    /// Section 187AV (`dj`): per thread, the link sites patched to a direct jump, written back by a head that stopped offering its entry, and written back
    /// by the flush of their own trace (tests; see [`dj_counts`]).
    static DJ_COUNTS: Cell<[u64; 3]> = const { Cell::new([0; 3]) };
}

fn dj_count(i: usize, n: usize) {
    DJ_COUNTS.with(|c| {
        let mut a = c.get();
        a[i] += n as u64;
        c.set(a);
    });
}

/// Section 187AV (`dj`): `[patched, written back by a head, written back by a flush]` of this thread (tests).
#[doc(hidden)]
pub fn dj_counts() -> [u64; 3] {
    DJ_COUNTS.with(Cell::get)
}

/// Section 187AV (`dj`): the first instruction of the proven link sequence of an installed side trace, which `HeadData::dj_resync` overwrites with a
/// `jmp rel32` to the second entry of the head's root while the head offers it.
#[derive(Debug)]
pub struct DjSite {
    /// The side trace the site belongs to.
    pub id: TrId,
    /// The address of the first instruction of the sequence (at least five bytes long).
    pub at: usize,
    /// The five bytes found there at install.
    pub saved: [u8; 5],
    /// The signature of the entry guards the trace was compiled against (`HeadData::e2sig` must hold it).
    pub sig: u32,
    /// What the site jumps to.
    pub kind: super::asm::DjKind,
    /// The address the site jumps to now (0: it runs its sequence).
    pub to: usize,
    /// The code arena of the state (patching).
    pub arena: *mut crate::mem::CodeArena,
}

/// Counters, the dispatch cell and the penalty state of one loop head. `repr(C)` prefix: machine code addresses
/// `cell`, `ctr`, `pending`, `entry_fail`, `entry_ok` and `entry` ([`head_off`]).
#[repr(C)]
#[derive(Debug)]
pub struct HeadData {
    /// The dispatch cell `cell[H]` (an absolute code address).
    pub cell: Cell<usize>,
    /// Trace counter: back-edges left (decremented by the counting stub; negative = fire).
    pub ctr: Cell<i32>,
    /// Free-peel flag (3.3): the previous entry attempt failed.
    pub pending: Cell<u32>,
    /// Counted entry failures.
    pub entry_fail: Cell<u32>,
    /// Successful entries.
    pub entry_ok: Cell<u32>,
    /// Entry address of the installed root trace (the `+tracemove` stub jumps through it); 0 if none.
    pub entry: Cell<usize>,
    /// The head's pc.
    pub pc: u32,
    /// Section 82.1 (`pfam`): the family dispatch stub `F_H` of a family's main head in the current tier-1 version (0 = none: not a family head).
    pub fam_addr: Cell<usize>,
    /// State.
    pub state: Cell<HeadState>,
    /// Abort count `k` (3.3).
    pub k: Cell<u8>,
    /// Transient refusal count `kt`.
    pub kt: Cell<u8>,
    /// Re-record count.
    pub rerec: Cell<u8>,
    /// F2c: `LeaveLoop` abort count (a loop that is merely short is not a fault: separate, larger budget).
    pub kl: Cell<u8>,
    /// Section 104.1 (`abpred` bit 3): the end of the last `FnShort` recording of this head (steps, depth, pc), 0 if none.
    pub fnsig: Cell<u64>,
    /// Section 169AC (`doomed` bit 2): consecutive `FnShort` recordings of this head with the signature of the previous one.
    pub fnrep: Cell<u8>,
    /// Section 169AC: the last `FnShort` recording of this head ended after a prefix of the function with no branch and no call (the next one ends the same way).
    pub fnstraight: Cell<bool>,
    /// Reason of the last abort with an unchangeable cause (two in a row blacklist).
    pub last_reason: Cell<Option<&'static str>>,
    /// The recording or root trace of the head.
    pub trace: Cell<Option<TrId>>,
    /// `C_H` in the current tier-1 version.
    pub c_addr: Cell<usize>,
    /// `+tracemove` stub in the current tier-1 version (0 = none).
    pub m_addr: Cell<usize>,
    /// `pcl[H]` in the current tier-1 version.
    pub pcl_addr: Cell<usize>,
    /// Q3: shape hash of the last trace of this head flushed `Rerec` / `Ineffective` (0 = none).
    pub flushed_hash: Cell<u64>,
    /// Q3: number of `Ineffective` flushes of this head.
    pub ineff: Cell<u8>,
    /// Section 77.17 (`polyhead`): hash of the inlined prototypes of the last trace of this head flushed `Ineffective` (0 = none).
    pub ineff_deps: Cell<u64>,
    /// C36: the head had its `second` abort-count second chance.
    pub second: Cell<bool>,
    /// C39: `innerretry` rounds this head has had.
    pub inner_n: Cell<u8>,
    /// C36: the head had its `second` identical-compile second chance.
    pub ident_kept: Cell<bool>,
    /// C36: the head had its `domtop` re-record.
    pub dom_done: Cell<bool>,
    /// Section 59: the head had its `reroot` re-record (once per head).
    pub reroot_done: Cell<bool>,
    /// Section 62: while the head's `reroot` re-record is on probation, the flushed root's pre-roll exits in per mille of its entries, plus 1 (0 = none).
    pub reroot_old: Cell<u32>,
    /// Section 92.3: drops left of rolled (unpeelable) root recordings of a head flushed by `reroot` once its path constraint is gone (the
    /// unconstrained re-record must peel too; [`REROOT_TRIES`] when the rule fires, 0 when a root recording of the head closed peelable).
    pub reroot_rolled: Cell<u8>,
    /// Section 59: the path prefix a root recording of this head must not complete (pc, prototype, depth per step) and the drops left; cleared when a root
    /// recording of the head closes or the drops run out.
    pub reroot_avoid: RefCell<Option<(std::rc::Rc<Vec<(u32, usize, u8)>>, u8)>>,
    /// P3 (`ncallee`): the head is recorded with its callee guards out of the entry segment (set by an entry-failure flush of a trace whose entry segment held one; never reset).
    pub ncallee: Cell<bool>,
    /// BUNDLE-L B (`bhoist`): the head is recorded without hoisted bounds guards (set when a root with hoisted guards was flushed as ineffective; never reset).
    pub nohoist: Cell<bool>,
    /// Section 131B.2 (`hdrbar` bit 4): a root recording of the head had its peel across barriers declined (set by the driver; never reset): later
    /// root recordings keep the rolled trace without building the peel.
    pub nopeel: Cell<bool>,
    /// Section 81.2 (`eflazy`): root-relative slots (below 64) whose entry type check failed when the head's entry failures got persistent (set at the
    /// entry-failure flush; never reset): later root recordings check them at their first use.
    pub eflazy: Cell<u64>,
    /// T9 (`innerlink`): a root trace that ends with a frame-linking exit into this head was installed (set at install; never reset: a hint for the
    /// return half, `innerlink` bit 1).
    pub linked_in: Cell<bool>,
    /// Section 78.7 (`stitch` bit 6): an installed trace ends with a stitching exit that leads into this continuation head (a stitch at the `CALL`
    /// in front of it, or the stitching exit before a callee's root `RETURN` whose caller was suspended here).
    pub stitch_fed: Cell<bool>,
    /// Section 78.8 (`efkeep`): entry-failure flushes this head skipped.
    pub efkeeps: Cell<u8>,
    /// Section 78.7 (`stitch` bit 6): hot firings of this fed continuation head refused while it waits (`STITCH_FED_FIRES`).
    pub fed_fires: Cell<u8>,
    /// R1 (`rearm`): rearm entries still allowed before a short stay refunds nothing ([`REARM_BUDGET`] consecutive short ones end them for a while).
    pub rearm_budget: Cell<u8>,
    /// R1: refused rearm attempts since the budget ran out.
    pub rearm_wait: Cell<u8>,
    /// R1: the state's compiled-bytecode count (`Stats::insns`) at the last rearm entry into this head (0 = none).
    pub rearm_last: Cell<u64>,
    /// F2a: entry of the **prelude** side trace of the head (the trace of an entry-check exit that is taken more often
    /// than the root is entered): `cell[H]` points at it while the root is `Traced`; its failing entry checks continue
    /// in the root's entry and it ends with a jump through `entry`. 0 if none.
    pub pre: Cell<usize>,
    /// P-M3: address of the inner entry of the installed root trace (past its entry bookkeeping and budget load; 0 if none).
    pub rec_inner: Cell<usize>,
    /// Section 201BJ (`nfroot`): the second inner entry of the installed root (the type checks of its leading `SLOAD` run left out; 0 if none).
    pub rec_inner2_code: Cell<usize>,
    /// Section 201BJ (`nfroot`): the interned requirement list of the checks `rec_inner2_code` leaves out (`exit::e2_intern`).
    pub i2_sig_inst: Cell<u32>,
    /// Section 201BJ (`nfroot`): what a proven native push jumps to: `rec_inner2_code` exactly while `rec` is the inner entry (`set_rec`), else 0.
    pub rec2: Cell<usize>,
    /// P-M3: the cell a native return / self-call jumps through: the inner entry while the head is `Traced` and nothing else
    /// stands in front of the trace, else the same as `cell`.
    pub rec: Cell<usize>,
    /// BUNDLE-K L1 (`lazyci`): the head belongs to a state whose native recursion is lazy: [`HeadData::rec`] is then the inner entry or 0
    /// (never the plain cell: a jump site of a lazy region leaves the region before it enters anything else).
    pub lazy: Cell<bool>,
    /// A2: the guard-free second entry of the installed root trace (see `asm::Asm::entry2`; 0: none) and the interned signature
    /// ([`exit::e2_intern`]) of the entry guards it skips.
    pub e2_code: Cell<usize>,
    /// See `e2_code`.
    pub e2_sig_inst: Cell<u32>,
    /// A2: the cell a side trace's link jumps through when its chain proves the entry guards: `e2_code` while the head is `Traced`
    /// and `cell` is the root's entry itself (no prelude, no tracemove stub), else 0.
    pub e2: Cell<usize>,
    /// A2: the signature of `e2` (0 whenever `e2` is 0: a link compares it with the signature it was compiled for).
    pub e2sig: Cell<u32>,
    /// G1: the installed trace's second entry past its room checks (see `asm::Asm::entry2n`; 0: none), and the cell a link whose chain proves the room jumps
    /// through (`e2n_code` exactly while `e2` is `e2_code`, else 0).
    pub e2n_code: Cell<usize>,
    /// See `e2n_code`.
    pub e2n: Cell<usize>,
    /// Section 187AV (`dj`): the link sites of side traces whose proven link may be a direct jump to `e2` / `e2n` (see [`DjSite`]).
    pub dj: RefCell<Vec<DjSite>>,
    /// R1 (`regcarry`): the third entry of the installed root trace (see `asm::Asm::entry3`; 0: none) and the interned [`exit::CarryInfo`] it was compiled with.
    pub e3_code: Cell<usize>,
    /// See `e3_code`.
    pub e3_sig_inst: Cell<u32>,
    /// R1: the cell a carrying link jumps through: `e3_code` exactly while `e2` is `e2_code` (the guard-free entries are offered), else 0.
    pub e3: Cell<usize>,
    /// R1: the signature of `e3` (0 whenever `e3` is 0: a link compares it with the signature it was compiled for).
    pub e3sig: Cell<u32>,
    /// R1: set by every carrying link before it enters through `e3`: the stack slots of the root's carried (dense) values may be stale. The inline exit stubs of the
    /// root store the dense entries only while it is set (and clear it); a plain stack store of them is always sound (an unset flag, or one left set by an exit through
    /// the handler, means the stack is complete or the store writes the value it holds).
    pub stale: Cell<u32>,
    /// J2-2: the site is recorded with the deep limits (`TrLimits::deep`): set once, when a recording of the head ended at the
    /// recursion / depth limit (never reset: the site gets exactly one deeper re-record).
    pub deep: Cell<bool>,
    /// Section 38 (`deepprobe`): closed root recordings of the deep site so far (probes and dropped tries; [`DEEP_DONE`] once a recording was
    /// taken or a recording of the site aborted: the site probes once).
    pub deep_n: Cell<u32>,
    /// Section 38: the longest recorded path (bytecodes) among the deep site's probes.
    pub deep_best: Cell<u32>,
    /// Section 38: the shortest recorded path among the deep site's probes.
    pub deep_low: Cell<u32>,
}

/// Byte offsets of the fields machine code touches.
pub mod head_off {
    use super::HeadData;
    use std::mem::offset_of;
    /// `cell`.
    pub const CELL: usize = offset_of!(HeadData, cell);
    /// `ctr: i32`.
    pub const CTR: usize = offset_of!(HeadData, ctr);
    /// `pending: u32`.
    pub const PENDING: usize = offset_of!(HeadData, pending);
    /// `entry_fail: u32`.
    pub const ENTRY_FAIL: usize = offset_of!(HeadData, entry_fail);
    /// `entry_ok: u32`.
    pub const ENTRY_OK: usize = offset_of!(HeadData, entry_ok);
    /// `entry`.
    pub const ENTRY: usize = offset_of!(HeadData, entry);
    /// `rec` (BUNDLE-K L1: the plain `cell` of a head is at `rec - REC + CELL`).
    pub const REC: usize = offset_of!(HeadData, rec);
    /// `e2` (A2).
    pub const E2: usize = offset_of!(HeadData, e2);
    /// `e2sig: u32` (A2).
    pub const E2SIG: usize = offset_of!(HeadData, e2sig);
    /// `e2n: usize` (G1).
    pub const E2N: usize = offset_of!(HeadData, e2n);
    /// `e3: usize` (R1).
    pub const E3: usize = offset_of!(HeadData, e3);
    /// `e3sig: u32` (R1).
    pub const E3SIG: usize = offset_of!(HeadData, e3sig);
    /// `stale: u32` (R1).
    pub const STALE: usize = offset_of!(HeadData, stale);
}

/// Abort count at which a head goes `Black` (3.3).
pub const MAX_ABORTS: u8 = 6;
/// Transient refusal count at which a head goes `Black`.
pub const MAX_TRANSIENT: u8 = 10;
/// F2c: `LeaveLoop` aborts of one head after which it goes `Black` (the wait doubles each time, capped at `64 << 8`).
pub const MAX_LEAVE_LOOP: u8 = 16;
/// P-E2: `FnShort` aborts of one function-entry head after which it goes `Black`.
pub const MAX_FN_SHORT: u8 = 4;
/// Re-records after which a head goes `Black` (`rerec > 3`).
pub const MAX_RERECORD: u8 = 3;
/// `entry_fail` threshold of the prototype's re-record rule.
pub const ENTRY_FAIL_MIN: u32 = 64;

/// What a penalty decision did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Penalty {
    /// The next attempt waits for this many back-edges.
    Wait(i32),
    /// The head is blacklisted.
    Black,
}

impl HeadData {
    fn new(pc: u32) -> HeadData {
        HeadData {
            cell: Cell::new(0),
            ctr: Cell::new(0),
            pending: Cell::new(0),
            entry_fail: Cell::new(0),
            entry_ok: Cell::new(0),
            entry: Cell::new(0),
            pc,
            fam_addr: Cell::new(0),
            state: Cell::new(HeadState::Warm),
            k: Cell::new(0),
            kt: Cell::new(0),
            rerec: Cell::new(0),
            kl: Cell::new(0),
            fnsig: Cell::new(0),
            fnrep: Cell::new(0),
            fnstraight: Cell::new(false),
            last_reason: Cell::new(None),
            trace: Cell::new(None),
            c_addr: Cell::new(0),
            m_addr: Cell::new(0),
            pcl_addr: Cell::new(0),
            flushed_hash: Cell::new(0),
            ineff: Cell::new(0),
            ineff_deps: Cell::new(0),
            second: Cell::new(false),
            inner_n: Cell::new(0),
            linked_in: Cell::new(false),
            stitch_fed: Cell::new(false),
            efkeeps: Cell::new(0),
            fed_fires: Cell::new(0),
            ident_kept: Cell::new(false),
            dom_done: Cell::new(false),
            reroot_done: Cell::new(false),
            reroot_old: Cell::new(0),
            reroot_rolled: Cell::new(0),
            reroot_avoid: RefCell::new(None),
            ncallee: Cell::new(false),
            nohoist: Cell::new(false),
            nopeel: Cell::new(false),
            eflazy: Cell::new(0),
            rearm_budget: Cell::new(REARM_BUDGET),
            rearm_wait: Cell::new(0),
            rearm_last: Cell::new(0),
            pre: Cell::new(0),
            rec_inner: Cell::new(0),
            rec_inner2_code: Cell::new(0),
            i2_sig_inst: Cell::new(0),
            rec2: Cell::new(0),
            rec: Cell::new(0),
            e2_code: Cell::new(0),
            e2_sig_inst: Cell::new(0),
            e2: Cell::new(0),
            e2sig: Cell::new(0),
            e2n_code: Cell::new(0),
            e2n: Cell::new(0),
            dj: RefCell::new(Vec::new()),
            e3_code: Cell::new(0),
            e3_sig_inst: Cell::new(0),
            e3: Cell::new(0),
            e3sig: Cell::new(0),
            stale: Cell::new(0),
            lazy: Cell::new(false),
            deep: Cell::new(false),
            deep_n: Cell::new(0),
            deep_best: Cell::new(0),
            deep_low: Cell::new(0),
        }
    }

    /// Where `cell[H]` must point in the current state (TR20).
    pub fn target(&self) -> usize {
        // Section 82.1: a family's main head never records itself; tier 1 reaches its members through the dispatch stub (a `Black` main head: J4 or a
        // blacklist owns the loop, no member is entered)
        if self.fam_addr.get() != 0 && self.state.get() != HeadState::Black {
            return self.fam_addr.get();
        }
        match self.state.get() {
            HeadState::Warm | HeadState::Recording => self.c_addr.get(),
            HeadState::Traced => {
                if self.pre.get() != 0 {
                    self.pre.get()
                } else if self.m_addr.get() != 0 {
                    self.m_addr.get()
                } else {
                    self.entry.get()
                }
            }
            HeadState::Black => self.pcl_addr.get(),
        }
    }

    fn retarget(&self) {
        self.cell.set(self.target());
        self.set_rec();
    }

    /// Section 187AV (`dj`): the side trace `id` goes away: its site runs its sequence again (the trace may still be running inside the call that flushes it) and
    /// is forgotten, before its block can be released.
    fn dj_remove(&self, id: TrId) {
        let mut v = self.dj.borrow_mut();
        let plan: Vec<(usize, [u8; 5])> = v
            .iter()
            .filter(|s| s.id == id && s.to != 0)
            .map(|s| (s.at, s.saved))
            .collect();
        if !plan.is_empty() && !mutants::active("dj_flush_restore_skip") {
            let arena = v
                .iter()
                .find(|s| s.id == id)
                .map_or(std::ptr::null_mut(), |s| s.arena);
            let patches: Vec<(usize, &[u8])> = plan.iter().map(|(a, b)| (*a, &b[..])).collect();
            // SAFETY: as in `dj_resync`: the sites are in the block of the trace being flushed, which is released after this.
            if unsafe { (&mut *arena).patch(&patches) }.is_err() {
                panic!("internal error: dj: the link site of a flushed trace could not be patched back");
            }
            dj_count(2, plan.len());
        }
        if !mutants::active("dj_site_stale") {
            v.retain(|s| s.id != id);
        }
    }

    /// Section 187AV (`dj`): brings the registered link sites in line with what the head offers now: a site whose signature is the one `e2sig` holds jumps
    /// straight to `e2` (`e2n` for a site whose chain proves the room), every other site runs its sequence again. Runs behind every change of `e2`, `e2sig`
    /// and `e2n` (`set_rec`), before any trace code can run again: the patched `jmp` never outlives the offer it stands for.
    fn dj_resync(&self) {
        let mut v = self.dj.borrow_mut();
        if v.is_empty() {
            return;
        }
        let (e2, e2n, sig) = (self.e2.get(), self.e2n.get(), self.e2sig.get());
        let d2_pre = self.state.get() == HeadState::Traced
            && self.e2_code.get() != 0
            && self.m_addr.get() == 0
            && !self.lazy.get();
        let (pe2, pe2n, psig) = if d2_pre {
            (
                self.e2_code.get(),
                self.e2n_code.get(),
                self.e2_sig_inst.get(),
            )
        } else {
            (0, 0, 0)
        };
        let mut want: Vec<usize> = Vec::with_capacity(v.len());
        let rec = self.rec.get();
        let (rec2, i2req) = (self.rec2.get(), super::exit::e2_req(self.i2_sig_inst.get()));
        for s in v.iter() {
            use super::asm::DjKind;
            let mut to = match s.kind {
                DjKind::Rec => rec,
                // Section 201BJ (`nfroot`): a native push whose facts prove every check the second inner entry leaves out jumps there, else as `Rec`
                DjKind::RecF
                    if rec2 != 0
                        && (super::exit::facts_prove(&super::exit::facts_of(s.sig), &i2req)
                            || mutants::active("nfroot_proof_ignored")
                            || mutants::active("nfroot_offer_stale")) =>
                {
                    rec2
                }
                DjKind::RecF => rec,
                DjKind::PreE2 | DjKind::PreE2n
                    if pe2 != 0 && (psig == s.sig || mutants::active("dj_sig_ignored")) =>
                {
                    if s.kind == DjKind::PreE2n || mutants::active("dj_room_ignored") {
                        pe2n
                    } else {
                        pe2
                    }
                }
                DjKind::E2 | DjKind::E2n
                    if e2 != 0 && (sig == s.sig || mutants::active("dj_sig_ignored")) =>
                {
                    if s.kind == DjKind::E2n || mutants::active("dj_room_ignored") {
                        e2n
                    } else {
                        e2
                    }
                }
                _ => 0,
            };
            if mutants::active("dj_rec_stale") && s.kind.is_rec() && s.to != 0 {
                to = s.to; // (mutant: a native push / return site keeps its first target)
            }
            if mutants::active("dj_unpatch_skip") && to == 0 && s.to != 0 {
                to = s.to; // (mutant: a withdrawn offer leaves the patched jump)
            }
            if to != 0 && i32::try_from((to as i64).wrapping_sub((s.at + 5) as i64)).is_err() {
                to = 0;
            }
            want.push(to);
        }
        for (s, w) in v.iter_mut().zip(want) {
            if w == s.to {
                continue;
            }
            let bytes: [u8; 5] = if w == 0 {
                s.saved
            } else {
                let mut j = [0xE9u8, 0, 0, 0, 0];
                j[1..].copy_from_slice(&((w as i64 - (s.at + 5) as i64) as i32).to_le_bytes());
                j
            };
            // SAFETY: `s.at` is the first instruction of the link sequence of a live side trace (registered by `dj_register`, removed by its flush before its
            // block can be released); no code of this state runs while the run time (the recorder, an exit handler, a flush) changes a head, and the bytes
            // written are either the jump to an entry of the installed root (its block lives while the head offers it) or the bytes the trace was installed
            // with. One call per site: the sites of a head are in the blocks of different traces, which may be in different chunks. The arena is the one of
            // the state's `JitData`, which outlives every head of it.
            match unsafe { (&mut *s.arena).patch(&[(s.at, &bytes[..])]) } {
                Ok(()) => {
                    dj_count(usize::from(w == 0), 1);
                    s.to = w;
                }
                Err(_) if w == 0 => {
                    // (fail stop: a site would keep jumping into an entry the head no longer offers)
                    panic!("internal error: dj: a link site could not be patched back");
                }
                Err(_) => {}
            }
        }
    }

    /// P-M3: `rec` follows `cell`, except that a plain `Traced` head is entered at the inner entry.
    fn set_rec(&self) {
        let direct = self.state.get() == HeadState::Traced
            && self.rec_inner.get() != 0
            && self.pre.get() == 0
            && self.m_addr.get() == 0;
        let plain = if self.lazy.get() && !mutants::active("lazy_rec_cell_plain") {
            0
        } else {
            self.cell.get()
        };
        self.rec
            .set(if direct { self.rec_inner.get() } else { plain });
        // Section 201BJ (`nfroot`): the second inner entry is offered exactly while `rec` is the inner entry
        self.rec2.set(if direct && self.rec_inner2_code.get() != 0 {
            self.rec_inner2_code.get()
        } else if mutants::active("nfroot_offer_stale") {
            self.rec2.get() // (mutant: a withdrawn offer stays)
        } else {
            0
        });
        // A2: the guard-free entry is offered exactly while the dispatch cell is the root's entry
        // (Wave 11B preludes use `DjKind::PreE2`/`PreE2n` in `dj_resync`, leaving non-prelude `e2`/`e3` unchanged).
        let d2 = self.state.get() == HeadState::Traced
            && self.e2_code.get() != 0
            && self.pre.get() == 0
            && self.m_addr.get() == 0
            && !self.lazy.get();
        if d2 {
            self.e2.set(self.e2_code.get());
            self.e2sig.set(self.e2_sig_inst.get());
            self.e2n.set(self.e2n_code.get());
        } else if !mutants::active("link2_cell_stale_after_flush") {
            self.e2.set(0);
            self.e2sig.set(0);
            self.e2n.set(0);
        }
        self.dj_resync();
        if d2 && self.e3_code.get() != 0 && self.e2n_code.get() != 0 {
            self.e3.set(self.e3_code.get());
            self.e3sig.set(self.e3_sig_inst.get());
        } else {
            self.e3.set(0);
            self.e3sig.set(0);
        }
    }

    /// The counter fires after `n` more back-edges (`n <= 1`: at the next one).
    pub fn arm(&self, n: i64) {
        self.ctr
            .set((n - 1).clamp(0, i64::from(i32::MAX / 2)) as i32);
    }

    /// R1: no recording of this head has failed or been flushed yet (no penalty is counting).
    pub fn fresh(&self) -> bool {
        self.k.get() == 0 && self.kt.get() == 0 && self.kl.get() == 0 && self.rerec.get() == 0
    }

    /// R1: `n` back-edges that ran in the interpreter count toward the next firing, but the counter keeps at least `floor` (the
    /// recording must not start in the last iterations of the stay: a tick that lands near the end of a short loop would
    /// make every recording run past the loop's end, `LeaveLoop`).
    pub fn credit(&self, n: i64, floor: i32) {
        self.ctr
            .set((i64::from(self.ctr.get()) - n).max(i64::from(floor)) as i32);
    }

    fn set_state_raw(&self, s: HeadState) {
        self.state.set(s);
    }
}

/// `64 << k` plus the random bits: the penalty before the next attempt (3.3).
pub fn penalty(k: u8, rand4: i32) -> i64 {
    (64i64 << k.min(20)) + i64::from(rand4)
}

/// Per-prototype trace data: boxed fixed-length head table (address-stable, never reallocated, freed with the
/// descriptor; the T3 `T15Data` discipline).
#[derive(Debug)]
pub struct TrProto {
    heads: Box<[HeadData]>,
    /// pc -> head index + 1 (0 = not a head).
    index: Box<[u32]>,
    /// Recordings and traces that depend on this prototype as an inlined callee (TR32).
    deps: RefCell<Vec<TrId>>,
    /// pc -> absolute address of the pc's tier-1 label in the installed code version (0 = dead pc or not yet
    /// installed); rewritten with the head labels by every version install (PIa).
    pcs: Box<[Cell<usize>]>,
    rng: Cell<u32>,
    always: bool,
    hot: i32,
    line: i32,
    /// F5: the loop nests of the prototype in J4's sense, attached by the compile (empty: J4 is off).
    nests: std::cell::OnceCell<Box<[NestG]>>,
    /// Section 115C: BUNDLE-K L1's `callstatus` of the prototype's lazy frames (`Some(c)`: every `CALL` wants `c`), computed at the first
    /// trace compile that asks (the code does not change).
    lazy_cs: std::cell::OnceCell<Option<u32>>,
    /// F5: per-head J4 data, parallel to `heads`.
    ext: Box<[HeadExt]>,
    /// P-E2: pc 0 is a function-entry head (a root recorded from the first instruction of the function up to the
    /// `RETURN` of its frame), not a loop head.
    fn_head: Cell<bool>,
    /// P-M3 / R2: the continuation heads (the pcs after a `CALL` of a function-entry prototype).
    conts: RefCell<Vec<u32>>,
    /// R2: a native self-call of this prototype was recorded (it recurses, a native return into itself can happen).
    recursive: Cell<bool>,
    /// Section 77.15 (`retf` bit 9): a `RETF` recording popped into a frame of this lazy-aware (never recursive) prototype while it had a trace:
    /// no native self-call of it is compiled from now on (its frames must never become lazy under the popping trace).
    retf_pin: Cell<bool>,
    /// K6: a closure of this prototype reaches itself through an upvalue (seen by `driver_start`): its `FnShort` samples are leaf samples of a recursion.
    selfref: Cell<bool>,
    /// Section 160R (`snapneg`): root recordings of this prototype that ended in a snapshot overflow (the cap or the front end).
    snapfail: Cell<u8>,
    /// Section 169AC (`doomed` bit 0): root recordings of this prototype that ended `TooLong`.
    longfail: Cell<u8>,
    /// Section 169AC (`doomed` bit 1): side recordings under traces of this root prototype that ended `TooLong`.
    sidelong: Cell<u8>,
    /// BUNDLE-K L1: every trace of this prototype is lazy-aware (`TrLimits::lazyci`; fixed when the dispatch table is made).
    lazy: Cell<bool>,
    /// E1 (`recunroll`, docs/JIT_TRACE.md section 34.2): the prototype was demoted to `k = 1` for good (0 = not demoted; else the reason code
    /// [`UnrollDemote`] as `u8`).
    unroll_off: Cell<u8>,
    /// E1: unrolled function-entry recordings of this prototype that failed in their unrolled part since the last success.
    unroll_fails: Cell<u8>,
    /// E1: how many times `k` was lowered by failures (`k = unrollk - unroll_lvl`).
    unroll_lvl: Cell<u8>,
    /// E1: an unrolled function-entry trace of this prototype was installed (cleared again by a demotion).
    unroll_ok: Cell<bool>,
    /// E2 (`idfold`, section 34.3): 0 = undecided, 1 = folding on (self upvalue `idfold_uv`), 2 = off for good.
    idfold_st: Cell<u8>,
    /// E4 (`lazyloop`, section 35): the prototype has a backward jump (a loop); E1 unrolls it only with `lazyloop=2`.
    pub loops: Cell<bool>,
    /// E5 (`midfold`, section 35.4): 0 = undecided, 1 = folding on (key `midfold_kidx`), 2 = off for good.
    midfold_st: Cell<u8>,
    /// E5: the constant index of the method key, the key's address and the `__index` name's address (the family rule compares store keys with
    /// both).
    midfold_kidx: Cell<u32>,
    midfold_key: Cell<u64>,
    midfold_idx: Cell<u64>,
    /// Section 75.12 (`mfkeys`): the other method keys of the family: (constant index, key address, address of the table that holds the method).
    midfold_x: std::cell::RefCell<Vec<(u32, u64, u64)>>,
    /// Section 79.10 (`mfconst`): per extra key of `midfold_x`, the closure (address) the region check also requires as its value (0: none).
    midfold_xv: std::cell::RefCell<Vec<u64>>,
    /// Section 79.10: a region check found an extra key with another value: the family is flushed at its next recording start and keeps the loads.
    midfold_xstale: Cell<bool>,
    /// E5: installed traces of this prototype that folded a `SELF` (`Trace::midfold`): while any lives, every trace of the family keeps the
    /// checked entries, its pushes pass their own receiver and the family rule holds.
    midfold_live: Cell<u32>,
    /// E4: the lazy decision of a prototype with loops: [`LAZY_STATIC`] (not a candidate: `lazy` was fixed with the dispatch table), [`LAZY_CAND`]
    /// (undecided), [`LAZY_ON`] (decided lazy-aware), [`LAZY_OFF`] (decided eager for good).
    pub lazy_st: Cell<u8>,
    /// E2: the self upvalue index (valid while `idfold_st != 0` and it was on once).
    idfold_uv: Cell<u8>,
    /// E2: installed traces of this prototype that folded a `GETUPVAL` (`Trace::idfold`): while any lives, every trace of the family keeps the
    /// checked entries and the family admits no upvalue store.
    idfold_live: Cell<u32>,
    /// P-G: the block structure of the prototype for the recorder's count model (P-G, always on in the pipeline).
    landing: RefCell<Option<std::rc::Rc<Lowered>>>,
    /// F4: the pruning data of the prototype (`snap::prune_info` with no fault and no locals), computed by the first recording that closes: the liveness analysis is
    /// quadratic in the locals of a long chunk and every recording of the prototype (side traces included) needs the same answer.
    /// (one cell per value of the `opencall` knob: a state whose knob differs from the process default must not recompute the analysis at every recording, S74)
    prune: [std::cell::OnceCell<Option<std::sync::Arc<super::ir::PruneInfo>>>; 2],
    /// BUNDLE-C: the prototype's function-entry head was promoted to a generic function root (`TrLimits::fnpromo`).
    fnpromo: Cell<bool>,
    /// BUNDLE-J (`centry`): the prototype was first hot when a C function called it; its function-entry head is a C-entered function root (no `fnmin`, no recursion probe).
    cent: Cell<bool>,
    /// BUNDLE-J (`centry`): the C-entered root trace is too light to repay the entry from C (see [`CENTRY_MIN_IR`]): the prototype is not entered from C any more.
    cent_off: Cell<bool>,
    /// Section 82.1 (`pfam`): the per-iterator trace families of the prototype's generic-`for` heads.
    fams: Box<[FamInfo]>,
    /// Section 82.1: per head, the index + 1 of the family it is the main head or a member of (0 = none).
    fam_ix: Box<[u32]>,
}

/// Section 82.1 (`pfam`): one per-iterator trace family: a generic-`for` loop head (`main`, the head tier 1 dispatches through) and its member
/// heads, each a full head (state, penalties, root trace) keyed by the iterator function the loop calls. The main head never records: its dispatch
/// stub `F_H` enters the member of the running iterator, so a polymorphic loop keeps one root per iterator and a member that fails is blacklisted
/// alone. Members share the main head's pc and tier-1 labels; their cells are reached only through `F_H` and through links of their own traces.
#[derive(Debug)]
pub struct FamInfo {
    /// The main head.
    pub main: usize,
    /// `A` of the loop's `TFORCALL` (the iterator function is `R[A]`, unchanged by the loop body).
    pub a: u8,
    /// Index of the first member head (the members are `first .. first + keys.len()`).
    pub first: usize,
    /// The key of each member (0 = free slot).
    pub keys: Box<[Cell<u64>]>,
    /// `pfam` bit 4: keys include the prototypes of the iterator closure's upvalue closures.
    pub deep: bool,
    /// The dispatch stub's one-entry cache: the iterator's payload word (0 = empty) and the address of the cell it jumps through.
    pub cl: Cell<u64>,
    /// See `cl`.
    pub cc: Cell<usize>,
    /// Section 127B.1: the cache's further entries (the previous misses, most recent first: nested pipelines alternate closures of one
    /// prototype at every element), same layout as `cl` / `cc`.
    pub cl_more: [Cell<u64>; FAM_CACHE_MORE],
    /// See `cl_more`.
    pub cc_more: [Cell<usize>; FAM_CACHE_MORE],
    /// Cell holding the head's counting stub `C_H` (an iterator without a member while a slot is free).
    pub to_count: Cell<usize>,
    /// Cell holding the head's tier-1 label (an iterator without a member, every slot taken).
    pub to_pcl: Cell<usize>,
    /// Iterators refused a member because every slot was taken.
    pub full: Cell<u32>,
    /// The family is on: the main head dispatches through `F_H` (else it is a plain head until a recording sees a second iterator key).
    pub on: Cell<bool>,
    /// The key of the iterator of the last plain recording of the main head (0 = none yet).
    pub key0: Cell<u64>,
    /// `F_H` in the current tier-1 version.
    pub stub: Cell<usize>,
}

impl FamInfo {
    /// Section 82.1 / 127B.1: the key of the value `v` the family is keyed by ([`fam_value`]).
    fn key_of(&self, v: &rn_core::value::Value) -> u64 {
        // (mutant: a function-entry family keys the closure's prototype alone: every `filter` instance is one member)
        fam_key(
            v,
            self.deep && !(self.a == FAM_FN && mutants::active("fnfam_key_shallow")),
        )
    }

    /// Section 82.1 / 127B.1: empties both entries of the dispatch stub's cache (a member slot changed its key).
    fn clear_cache(&self) {
        self.cl.set(0);
        for c in &self.cl_more {
            c.set(0);
        }
    }
}

/// F5: what a head knows about J4 (kept next to `HeadData`, whose layout machine code depends on).
#[derive(Debug, Default)]
struct HeadExt {
    /// J4's promote-counter stub `W_H` in the current tier-1 version (0 = none: the nest is not warm in J4's sense in
    /// that version, or the version has no dispatch for this head).
    w_addr: Cell<usize>,
    /// Index + 1 of the nest this head lies in (0 = none, or J4 is off).
    nest: Cell<u32>,
    /// The head is `Black` and its nest is region-eligible (TR19): `cell[H]` targets `W_H`.
    region_wait: Cell<bool>,
}

/// F5: one J4 nest as the trace policy sees it (TR19): `lo` is the pc of its outer head.
#[derive(Debug)]
struct NestG {
    lo: u32,
    /// J4 owns the nest (promoted) or gave up on it: it is no longer region-eligible.
    closed: Cell<bool>,
}

impl TrProto {
    /// A table for the heads `head_pcs` of a function of `code_len` instructions. `hot` is the re-arm count,
    /// `always` makes the penalty bits deterministic, `seed` seeds them.
    pub fn new(
        code_len: usize,
        head_pcs: &[u32],
        hot: i32,
        always: bool,
        seed: u32,
        line: i32,
    ) -> TrProto {
        Self::new_fam(
            code_len,
            head_pcs,
            hot,
            always,
            seed,
            line,
            &[],
            0,
            false,
            false,
        )
    }

    /// [`TrProto::new`] with the per-iterator families of section 82.1: `fam` lists `(head pc, A of its TFORCALL)`, each family gets `k` member heads
    /// (appended behind the heads of `head_pcs`, not in the pc index).
    #[allow(clippy::too_many_arguments)]
    pub fn new_fam(
        code_len: usize,
        head_pcs: &[u32],
        hot: i32,
        always: bool,
        seed: u32,
        line: i32,
        fam: &[(u32, u8)],
        k: usize,
        deep: bool,
        eager: bool,
    ) -> TrProto {
        let mut index = vec![0u32; if head_pcs.is_empty() { 0 } else { code_len }];
        for (i, &pc) in head_pcs.iter().enumerate() {
            index[pc as usize] = i as u32 + 1;
        }
        let k = if fam.is_empty() { 0 } else { k };
        let mut all: Vec<u32> = head_pcs.to_vec();
        let mut fams = Vec::new();
        let mut fam_ix = vec![0u32; head_pcs.len()];
        for &(pc, a) in fam {
            let Some(main) = head_pcs.iter().position(|&p| p == pc) else {
                continue;
            };
            if k == 0 {
                break;
            }
            let first = all.len();
            fam_ix[main] = fams.len() as u32 + 1;
            for _ in 0..k {
                all.push(pc);
                fam_ix.push(fams.len() as u32 + 1);
            }
            fams.push(FamInfo {
                main,
                a,
                first,
                keys: (0..k).map(|_| Cell::new(0)).collect(),
                deep,
                cl: Cell::new(0),
                cl_more: Default::default(),
                cc_more: Default::default(),
                cc: Cell::new(0),
                to_count: Cell::new(0),
                to_pcl: Cell::new(0),
                full: Cell::new(0),
                on: Cell::new(eager),
                key0: Cell::new(0),
                stub: Cell::new(0),
            });
        }
        TrProto {
            fams: fams.into_boxed_slice(),
            fam_ix: fam_ix.into_boxed_slice(),
            heads: all.iter().map(|&pc| HeadData::new(pc)).collect(),
            index: index.into_boxed_slice(),
            deps: RefCell::new(Vec::new()),
            pcs: (0..code_len).map(|_| Cell::new(0)).collect(),
            rng: Cell::new(seed | 1),
            always,
            hot: hot.max(1),
            line,
            nests: std::cell::OnceCell::new(),
            lazy_cs: std::cell::OnceCell::new(),
            ext: all.iter().map(|_| HeadExt::default()).collect(),
            fn_head: Cell::new(false),
            conts: RefCell::new(Vec::new()),
            recursive: Cell::new(false),
            retf_pin: Cell::new(false),
            selfref: Cell::new(false),
            snapfail: Cell::new(0),
            longfail: Cell::new(0),
            sidelong: Cell::new(0),
            lazy: Cell::new(false),
            unroll_off: Cell::new(0),
            unroll_fails: Cell::new(0),
            unroll_lvl: Cell::new(0),
            unroll_ok: Cell::new(false),
            idfold_st: Cell::new(0),
            loops: Cell::new(false),
            lazy_st: Cell::new(LAZY_STATIC),
            midfold_st: Cell::new(0),
            midfold_kidx: Cell::new(0),
            midfold_key: Cell::new(0),
            midfold_idx: Cell::new(0),
            midfold_x: std::cell::RefCell::new(Vec::new()),
            midfold_xv: std::cell::RefCell::new(Vec::new()),
            midfold_xstale: Cell::new(false),
            midfold_live: Cell::new(0),
            idfold_uv: Cell::new(0),
            idfold_live: Cell::new(0),
            landing: RefCell::new(None),
            prune: [std::cell::OnceCell::new(), std::cell::OnceCell::new()],
            fnpromo: Cell::new(false),
            cent: Cell::new(false),
            cent_off: Cell::new(false),
        }
    }

    /// J2-1: is the head at `pc` a function-entry or continuation head (the heads of the recursion machinery)?
    pub fn is_rec_head(&self, pc: u32) -> bool {
        self.is_fn_head(pc) || self.is_cont_head(pc)
    }

    /// P-G: keeps the block structure of the tier-1 lowering that just compiled the prototype for the recorder (the
    /// count model reads only `sig` and the presence of `pc_labels`, identical in every version), without the program.
    pub(crate) fn set_landing(&self, mut l: Lowered) {
        crate::lower::recycle_prog_ops(std::mem::take(&mut l.prog.ops));
        l.prog = Program::default();
        l.points = Vec::new();
        l.resume = Vec::new();
        *self.landing.borrow_mut() = Some(std::rc::Rc::new(l));
    }

    /// P-M3: is the head at `pc` a continuation head (after a self-`CALL`) of a function-entry prototype?
    pub fn is_cont_head(&self, pc: u32) -> bool {
        pc != 0
            && self.fn_head.get()
            && self.head_index(pc).is_some()
            && self.conts.borrow().contains(&pc)
    }

    /// P-E2: is the head at `pc` the function-entry head?
    pub fn is_fn_head(&self, pc: u32) -> bool {
        pc == 0 && self.fn_head.get() && self.head_index(0).is_some()
    }

    /// Re-targets `cell[H]` of head `i` (TR20, TR19b(b)).
    fn retarget(&self, i: usize) {
        let h = &self.heads[i];
        let e = &self.ext[i];
        let t = if h.state.get() == HeadState::Black && e.region_wait.get() && e.w_addr.get() != 0 {
            e.w_addr.get()
        } else {
            h.target()
        };
        h.cell.set(t);
        h.set_rec();
    }

    /// F5 (TR19): attaches J4's nests to the heads. `region_first` (`TRACE_PREF=region`): every head of a nest starts
    /// `Black`, J4 owns the nest first and the tracer only gets it back when J4 gives up.
    pub fn attach_nests(&self, nests: &[(u32, u32)], region_first: bool) {
        let g: Box<[NestG]> = nests
            .iter()
            .map(|&(lo, _)| NestG {
                lo,
                closed: Cell::new(false),
            })
            .collect();
        if self.nests.set(g).is_err() {
            return;
        }
        for (i, h) in self.heads.iter().enumerate() {
            if let Some(n) = nests.iter().position(|&(lo, hi)| (lo..=hi).contains(&h.pc)) {
                self.ext[i].nest.set(n as u32 + 1);
                if region_first {
                    self.set_state(i, HeadState::Black);
                }
            }
        }
    }

    /// F5: recomputes the region-eligibility of every nest (after the labels of a version were installed).
    pub fn sync_all_nests(&self) {
        for n in 0..self.nests.get().map_or(0, |g| g.len()) {
            self.sync_nest(n);
        }
    }

    /// Head `i` changes state; `cell[H]` is re-targeted, and so are the cells of its nest (TR19: a nest is eligible for
    /// J4's promotion when no head is `Recording` or `Traced`, at least one is `Black` and J4 still owns the decision;
    /// then its `Black` heads count in `W_H`, otherwise they fall into `pcl[H]`).
    fn set_state(&self, i: usize, s: HeadState) {
        self.heads[i].set_state_raw(s);
        self.retarget(i);
        let n = self.ext[i].nest.get();
        if n != 0 {
            self.sync_nest(n as usize - 1);
        }
    }

    /// Is the nest `n` (index) region-eligible now (TR19)?
    pub fn nest_eligible(&self, n: usize) -> bool {
        let Some(g) = self.nests.get().and_then(|g| g.get(n)) else {
            return false;
        };
        if g.closed.get() {
            return false;
        }
        let mut black = false;
        for (h, _) in self.members(n) {
            match h.state.get() {
                HeadState::Recording | HeadState::Traced => return false,
                HeadState::Black => black = true,
                HeadState::Warm => {}
            }
        }
        black
    }

    fn sync_nest(&self, n: usize) {
        let elig = self.nest_eligible(n) && !mutants::active("w_cell_skip");
        for (h, i) in self.members(n) {
            let w = elig && h.state.get() == HeadState::Black;
            if mutants::active("region_wait_stale") && self.ext[i].region_wait.get() && !w {
                continue; // MUTANT: a head keeps counting for J4 after the nest stopped being eligible
            }
            self.ext[i].region_wait.set(w);
            if h.state.get() == HeadState::Black {
                self.retarget(i);
            }
        }
    }

    fn members(&self, n: usize) -> impl Iterator<Item = (&HeadData, usize)> + '_ {
        self.heads
            .iter()
            .enumerate()
            .filter(move |(i, _)| self.ext[*i].nest.get() as usize == n + 1)
            .map(|(i, h)| (h, i))
    }

    /// The index of the nest that contains pc `pc` (a head), if J4 nests are attached.
    pub fn nest_of_pc(&self, pc: u32) -> Option<usize> {
        let i = self.head_index(pc)?;
        match self.ext[i].nest.get() {
            0 => None,
            n => Some(n as usize - 1),
        }
    }

    /// J4 promoted nest `n` (its region is installed in the current version) or gave up on it (`promoted == false`):
    /// the nest is closed to the tracer's J4 stub. A promoted nest's heads are all `Black` (the region owns the loop,
    /// TR19); when J4 gave up, `TRACE_PREF=region` hands the heads back to the tracer.
    pub fn close_nest(&self, n: usize, promoted: bool, region_first: bool) {
        let Some(g) = self.nests.get().and_then(|g| g.get(n)) else {
            return;
        };
        g.closed.set(true);
        for (h, i) in self.members(n) {
            if promoted {
                if mutants::active("close_nest_keep_warm") && h.state.get() == HeadState::Warm {
                    continue; // MUTANT: a cold head of a promoted nest stays in the tracer's hands
                }
                if matches!(h.state.get(), HeadState::Warm | HeadState::Black) {
                    h.trace.set(None);
                    self.set_state(i, HeadState::Black);
                }
            } else if region_first && h.state.get() == HeadState::Black && h.c_addr.get() != 0 {
                self.to_warm(i, i64::from(self.hot));
            }
        }
        self.sync_nest(n);
    }

    /// F5 (TR19b(a), the nest rule): head `i` just went `Black`. When it is the outer head of its nest while an inner
    /// head is `Traced` and not linked from an outer trace, returns the traces to flush; the caller flushes them
    /// ([`FlushWhy::Nest`]) and calls [`TrProto::nest_to_black`].
    fn nest_rule_traces(&self, i: usize) -> Vec<TrId> {
        let h = &self.heads[i];
        let n = self.ext[i].nest.get() as usize;
        let Some(g) = n
            .checked_sub(1)
            .and_then(|n| self.nests.get().and_then(|g| g.get(n)))
        else {
            return Vec::new();
        };
        if g.closed.get() || h.pc != g.lo || h.state.get() != HeadState::Black {
            return Vec::new();
        }
        let members: Vec<&HeadData> = self.members(n - 1).map(|(h, _)| h).collect();
        if members
            .iter()
            .any(|m| m.state.get() == HeadState::Recording)
        {
            return Vec::new();
        }
        let traced: Vec<&HeadData> = members
            .into_iter()
            .filter(|m| m.state.get() == HeadState::Traced)
            .collect();
        // "linked from an outer trace": some other traced head lies outside it
        let unlinked = traced.iter().any(|j| !traced.iter().any(|o| o.pc < j.pc));
        if !unlinked {
            return Vec::new();
        }
        traced.iter().filter_map(|m| m.trace.get()).collect()
    }

    /// The nest of head `i` goes to J4 as a whole: every head still `Warm` or `Traced`-and-flushed becomes `Black`.
    fn nest_to_black(&self, i: usize) {
        let Some(n) = self.ext[i].nest.get().checked_sub(1) else {
            return;
        };
        for (h, j) in self.members(n as usize) {
            if h.state.get() == HeadState::Warm {
                h.trace.set(None);
                self.set_state(j, HeadState::Black);
            }
        }
    }

    /// Bytes the table keeps (charged with the descriptor).
    pub fn bytes_for(code_len: usize, heads: usize) -> usize {
        std::mem::size_of::<TrProto>()
            + std::mem::size_of::<usize>() // the `JitProto::tr` pointer (see `rt::descriptor_bytes`)
            + heads * (std::mem::size_of::<HeadData>() + std::mem::size_of::<HeadExt>() + std::mem::size_of::<NestG>())
            + code_len * (4 + std::mem::size_of::<usize>())
            + 4 * std::mem::size_of::<TrId>()
    }

    /// Bytes of this table.
    pub fn bytes(&self) -> usize {
        TrProto::bytes_for(self.pcs.len(), self.heads.len())
    }

    /// The heads, in pc order.
    pub fn heads(&self) -> &[HeadData] {
        &self.heads
    }

    /// Head `i`.
    pub fn head(&self, i: usize) -> &HeadData {
        &self.heads[i]
    }

    /// Section 82.1: the family head `i` belongs to (as the main head or a member).
    pub fn fam_of(&self, i: usize) -> Option<&FamInfo> {
        match self.fam_ix.get(i) {
            Some(&f) if f != 0 => self.fams.get(f as usize - 1),
            _ => None,
        }
    }

    /// Section 82.1: is head `i` a family's main head?
    pub fn is_fam_main(&self, i: usize) -> bool {
        self.fam_of(i).is_some_and(|f| f.main == i)
    }

    /// Section 82.1: is head `i` a family member?
    pub fn is_fam_member(&self, i: usize) -> bool {
        self.fam_of(i).is_some_and(|f| f.main != i)
    }

    /// Section 82.1: the families of the prototype.
    pub fn fams(&self) -> &[FamInfo] {
        &self.fams
    }

    /// Section 82.1: the head pc `pc` stands for in the context of a recording whose head is `am` (the head of the active recording of this
    /// prototype, if any): the member `am` when it belongs to the family of the head at `pc`, else the head at `pc`. Links, entry cells and the
    /// recorder's per-head questions of a member's recordings go to the member, everything else to the head tier 1 dispatches through.
    pub fn head_index_in(&self, pc: u32, am: Option<usize>) -> Option<usize> {
        let i = self.head_index(pc)?;
        match am {
            Some(m) if m != i && self.fam_of(m).is_some_and(|f| f.main == i) => Some(m),
            _ => Some(i),
        }
    }

    /// Section 82.1: the member of family `fi` keyed `key`; `alloc`: take a free slot for it when there is none (the dispatch cache is cleared).
    pub fn fam_member(&self, fi: &FamInfo, key: u64, alloc: bool) -> Option<usize> {
        if let Some(k) = fi.keys.iter().position(|c| c.get() == key) {
            return Some(fi.first + k);
        }
        if !alloc {
            return None;
        }
        // (a free slot, else the slot of a member that never failed and holds no trace: its iterator's prototype was collected, or it was flushed
        // as a dependency; a member with a penalty keeps its slot, the family's memory of that iterator)
        let k = fi.keys.iter().position(|c| c.get() == 0).or_else(|| {
            (0..fi.keys.len()).find(|&k| {
                let h = &self.heads[fi.first + k];
                h.state.get() == HeadState::Warm
                    && h.fresh()
                    && h.ineff.get() == 0
                    && h.trace.get().is_none()
            })
        })?;
        fi.keys[k].set(key);
        fi.clear_cache();
        Some(fi.first + k)
    }

    /// Section 82.1: a new tier-1 version of family head `i` (its dispatch stub `f`, counting stub `c`, label `pcl`).
    fn set_fam_version(&self, i: usize, f: usize, c: usize, pcl: usize) {
        let Some(fi) = self.fam_of(i) else { return };
        fi.to_count.set(c);
        fi.to_pcl.set(pcl);
        fi.clear_cache();
        if fi.cc.get() == 0 {
            // (the cache cell always names a valid cell: a payload word equal to the empty mark jumps through it)
            fi.cc.set(fi.to_pcl.as_ptr() as usize);
        }
        for c in &fi.cc_more {
            if c.get() == 0 {
                c.set(fi.to_pcl.as_ptr() as usize);
            }
        }
        fi.stub.set(f);
        self.heads[i].fam_addr.set(if fi.on.get() { f } else { 0 });
        self.retarget(i);
    }

    /// Section 82.1: family head `i` turns its family on (a recording saw a second iterator key): tier 1 dispatches through `F_H` from now on.
    fn fam_switch_on(&self, i: usize) {
        let Some(fi) = self.fam_of(i) else { return };
        fi.on.set(true);
        fi.clear_cache();
        self.heads[i].fam_addr.set(fi.stub.get());
        self.retarget(i);
    }

    /// Index of the head at `pc`.
    pub fn head_index(&self, pc: u32) -> Option<usize> {
        match self.index.get(pc as usize) {
            Some(&v) if v != 0 => Some(v as usize - 1),
            _ => None,
        }
    }

    /// The absolute address of the tier-1 label of `pc` in the installed code version (`None`: a dead pc, a pc out of
    /// range, or no version installed yet). Exits land here (`exit::Resolver::land_addr`, both `Land` kinds use the
    /// pc label; the `Mid` pre-payment is the exit's `land` operand). Rewritten with the head labels by every version
    /// install (TR19b(c)): read it when the exits are built, never cache it across a recompile.
    /// Section 115C: the pc label cells themselves (address-stable for the life of the prototype's record); the trace pipeline reads the
    /// addresses through them at the exits instead of copying one per pc at every compile.
    pub(crate) fn pc_cells(&self) -> &[Cell<usize>] {
        &self.pcs
    }

    /// Section 115C: the memo of [`TrProto::lazy_cs`] (`f` computes it once).
    pub(crate) fn lazy_cs(&self, f: impl FnOnce() -> Option<u32>) -> Option<u32> {
        *self.lazy_cs.get_or_init(f)
    }

    pub fn pc_addr(&self, pc: u32) -> Option<u64> {
        match self.pcs.get(pc as usize)?.get() {
            0 => None,
            a => Some(a as u64),
        }
    }

    /// Sets the pc label addresses of the installed version (`pc_map` offsets + 1, 0 = dead, relative to `base`).
    pub(crate) fn set_pc_map(&self, base: usize, map: &[u32]) {
        for (c, &o) in self.pcs.iter().zip(map) {
            c.set(if o == 0 { 0 } else { base + o as usize - 1 });
        }
    }

    /// Defined line of the prototype (for logs).
    pub fn line(&self) -> i32 {
        self.line
    }

    /// Sets the current tier-1 version's label addresses of head `i` and re-targets its cell (TR19b(c): the
    /// version-install path calls this for every head in the step that installs the version; `Traced` cells keep
    /// pointing at their trace unless the `+tracemove` stub changes).
    pub fn set_version(&self, i: usize, c: usize, m: usize, pcl: usize) {
        self.set_version_w(i, c, m, pcl, 0);
    }

    /// [`TrProto::set_version`] with J4's promote-counter stub `w` of the version (F5).
    pub fn set_version_w(&self, i: usize, c: usize, m: usize, pcl: usize, w: usize) {
        let h = &self.heads[i];
        if mutants::active("cell_stale_version") && h.pcl_addr.get() != 0 {
            return; // MUTANT: a later version install leaves the cell on the labels of the first version
        }
        h.c_addr.set(c);
        h.m_addr.set(m);
        h.pcl_addr.set(pcl);
        self.ext[i].w_addr.set(w);
        // (a `Traced` head's target is its trace, or the `+tracemove` stub of the new version: `target` knows)
        self.retarget(i);
    }

    /// R1: what one sampling tick of the interpreter adds to the counter of a head it enters tier 1 at: an eighth of the threshold.
    pub fn tick_credit(&self) -> i64 {
        i64::from((self.hot / 8).max(1))
    }

    /// R1: does any head of the prototype hold an installed root trace?
    pub fn any_traced(&self) -> bool {
        self.heads
            .iter()
            .any(|h| h.state.get() == HeadState::Traced)
    }

    /// Re-arms head `i` to the normal threshold.
    pub fn rearm(&self, i: usize) {
        self.heads[i].arm(i64::from(self.hot));
    }

    fn rand4(&self, pc: u32) -> i32 {
        if self.always {
            // deterministic: a hash of (seed, pc)
            let h = (self.rng.get() ^ pc.wrapping_mul(0x9E37_79B1)).wrapping_mul(0x85EB_CA6B);
            ((h >> 13) & 15) as i32
        } else {
            let mut x = self.rng.get();
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            self.rng.set(x);
            (x & 15) as i32
        }
    }

    /// Blacklists head `i` (its trace, if any, must already be flushed).
    pub fn blacklist(&self, i: usize) {
        self.set_state(i, HeadState::Black);
    }

    /// Head `i` is `Warm` and idle again with a counter of `n` back-edges.
    fn to_warm(&self, i: usize, n: i64) {
        let h = &self.heads[i];
        h.trace.set(None);
        h.entry.set(0);
        h.rec_inner.set(0);
        h.rec_inner2_code.set(0);
        h.i2_sig_inst.set(0);
        h.e2_code.set(0);
        h.e2n_code.set(0);
        h.e2_sig_inst.set(0);
        h.e3_code.set(0);
        h.e3_sig_inst.set(0);
        h.pre.set(0);
        h.entry_fail.set(0);
        h.entry_ok.set(0);
        h.pending.set(0);
        self.set_state(i, HeadState::Warm);
        h.arm(n);
    }

    /// A recording started at head `i` was aborted. A cause that cannot change (`unchangeable`: NYI opcode, C
    /// function, vararg callee, ...) twice in a row blacklists; otherwise the penalty is `2^k * 64 + rand4` and
    /// `k >= 6` blacklists (TR21).
    pub fn on_abort(&self, i: usize, reason: &'static str, unchangeable: bool) -> Penalty {
        self.on_abort_with(i, reason, unchangeable, 0)
    }

    /// [`TrProto::on_abort`] with the `fnself` limit of the configuration (K6).
    pub fn on_abort_with(
        &self,
        i: usize,
        reason: &'static str,
        unchangeable: bool,
        fnself: u32,
    ) -> Penalty {
        self.on_abort_blf(i, reason, unchangeable, fnself, 0)
    }

    /// [`TrProto::on_abort_with`] with the `blfirst` mask of section 44.3: an unchangeable abort of a reason in the mask blacklists at its first occurrence.
    pub fn on_abort_blf(
        &self,
        i: usize,
        reason: &'static str,
        unchangeable: bool,
        fnself: u32,
        blfirst: u32,
    ) -> Penalty {
        let h = &self.heads[i];
        h.trace.set(None);
        if reason == "Unroll" && !mutants::active("h9_fail_penalised") {
            // E1: an unrolled recording that failed in its unrolled part is data (the sampled invocation was too close to the leaves), not a
            // fault of the head: a short flat wait, `k` / `kl` untouched (the policy counts it in `on_unroll_fail`)
            let p = UNROLL_WAIT + i64::from(self.rand4(h.pc));
            self.to_warm_keep(i, p);
            return Penalty::Wait(p as i32);
        }
        if reason == "LeaveLoop" || reason == "FnShort" {
            // F2c: the recording ran past the end of a short loop (data, not a fault of the head): own budget, own
            // backoff; `k` and `last_reason` are untouched. The phase moves by `kl * 3` back-edges (plus `rand4`) so a
            // loop of 3-4 iterations per entry is not always sampled at the same iteration.
            let kl = h.kl.get().saturating_add(1);
            h.kl.set(kl);
            if reason == "FnShort"
                && kl >= MAX_FN_SHORT
                && fnself != 0
                && (self.selfref.get() || mutants::active("fnself_flag_ignored"))
                && (!self.recursive.get() || mutants::active("fnself_recursive_ignored"))
                && !mutants::active("fnself_never")
            {
                // K6: the fifth and later leaf samples of a self-referential function (the first four wait as before): the budget is `fnself` samples, the wait flat
                if u32::from(kl) >= fnself && !mutants::active("fnself_unbounded") {
                    self.set_state(i, HeadState::Black);
                    return Penalty::Black;
                }
                let p = 16 + i64::from(kl) * 3 + i64::from(self.rand4(h.pc));
                self.to_warm_keep(i, p);
                return Penalty::Wait(p as i32);
            }
            // (P-E2: a function-entry recording that ends short is a leaf-call sample; four in a row and the head is not
            // worth the recordings, each of which costs a lowering for the landing labels and an interpreter run)
            if kl
                >= if reason == "FnShort" && !mutants::active("fn_short_budget_ignored") {
                    MAX_FN_SHORT
                } else {
                    MAX_LEAVE_LOOP
                }
            {
                self.set_state(i, HeadState::Black);
                return Penalty::Black;
            }
            let p = penalty((kl - 1).min(8), self.rand4(h.pc)) + i64::from(kl) * 3;
            self.to_warm_keep(i, p);
            return Penalty::Wait(p as i32);
        }
        let k = h.k.get();
        let repeat = unchangeable
            && (h.last_reason.get() == Some(reason) || blfirst_applies(blfirst, reason, false));
        h.last_reason.set(unchangeable.then_some(reason));
        h.k.set(k.saturating_add(1));
        if repeat || k + 1 >= MAX_ABORTS {
            self.set_state(i, HeadState::Black);
            return Penalty::Black;
        }
        let p = penalty(k, self.rand4(h.pc));
        self.to_warm_keep(i, p);
        Penalty::Wait(p as i32)
    }

    /// C36: head `i` was just blacklisted by the abort count (changeable causes): once per head it returns to `Warm` with a long wait and two more attempts.
    pub fn second_chance(&self, i: usize) -> Option<Penalty> {
        let h = &self.heads[i];
        if h.second.get() && !mutants::active("second_retry_repeats") {
            return None;
        }
        h.second.set(true);
        h.k.set(MAX_ABORTS - 2);
        h.last_reason.set(None);
        let p = penalty(MAX_ABORTS, self.rand4(h.pc));
        self.to_warm_keep(i, p);
        Some(Penalty::Wait(p as i32))
    }

    /// BUNDLE-C: head `i` (a function-entry probe) was just blacklisted by `FnShort` aborts: once per prototype it returns to `Warm` with a fresh abort budget as a generic
    /// function root (see [`TrLimits::fnpromo`]).
    pub fn promote_fn(&self, i: usize, w: u32) -> Option<Penalty> {
        let h = &self.heads[i];
        if mutants::active("fnpromo_never")
            || (self.fnpromo.get() && !mutants::active("fnpromo_repeats"))
        {
            return None;
        }
        self.fnpromo.set(true);
        h.fnrep.set(0);
        h.k.set(0);
        // H1b: the promoted generic root gets one more leaf-sample retry than the single one `kl` left it (`FnShort` counted before the
        // promotion made the first post-promotion sample the last): a recursive function whose leaf invocations are half of the calls
        // (`binary_trees`' `ItemCheck`) otherwise dies on a run of leaf samples. Hopeless heads pay one more recording.
        if !mutants::active("fnpromo_kl_keep") {
            h.kl.set(MAX_FN_SHORT.saturating_sub(2));
        }
        h.last_reason.set(None);
        let p = penalty(w as u8, self.rand4(h.pc));
        self.to_warm_keep(i, p);
        Some(Penalty::Wait(p as i32))
    }

    /// E1: marks the prototype lazy-aware with a function-entry head (what the dispatch table does for a loop-free native-recursion prototype;
    /// public for the policy tests).
    pub fn mark_lazy_fn(&self) {
        self.lazy.set(true);
        self.fn_head.set(true);
    }

    /// E1: the unroll factor of the next function-entry recording (1 = none) for the knobs `recunroll` = `mode`, `unrollk` = `k`: `k` less the
    /// degradation steps of [`TrProto::on_unroll_fail`]; 1 for a prototype that is not lazy-aware or was demoted (adaptive mode only).
    pub fn unroll_k(&self, mode: u32, k: u32) -> u32 {
        if mode == 0 || k < 2 || !self.lazy.get() || !self.fn_head.get() {
            return 1;
        }
        if mode == 2 {
            return k.min(MAX_UNROLL_K);
        }
        if self.unroll_off.get() != 0 && !mutants::active("h9_demote_ignored") {
            return 1;
        }
        let kk = k
            .min(MAX_UNROLL_K)
            .saturating_sub(u32::from(self.unroll_lvl.get()));
        if kk < 2 {
            1
        } else {
            kk
        }
    }

    /// E4 (`lazyloop`, section 35.3): the unroll factor with the loop rule: a prototype with loops unrolls only with `lazyloop=2`.
    pub fn unroll_k_loops(&self, mode: u32, k: u32, lazyloop: u32) -> u32 {
        if self.loops.get() && lazyloop < 2 {
            1
        } else {
            self.unroll_k(mode, k)
        }
    }

    /// BUNDLE-K L1: is the prototype lazy-aware?
    pub fn is_lazy(&self) -> bool {
        self.lazy.get()
    }

    /// E5 (section 35.4): the compile of a root trace that folded a method lookup (`folded`) or not, `untraced`: no trace of the prototype is
    /// installed. A first trace without a fold turns folding off for good (nothing relies on it yet). True: turned off now.
    pub fn midfold_first(&self, folded: bool, untraced: bool) -> bool {
        if self.midfold_st.get() != 1 || folded || self.midfold_live.get() > 0 || !untraced {
            return false;
        }
        if mutants::active("midfold_first_keep") {
            return false;
        }
        self.midfold_st.set(2);
        true
    }

    /// E5: marks method folding on with key constant `kidx` (what `midfold_decide` does; public for the policy tests).
    pub fn mark_midfold(&self, kidx: u32) {
        self.midfold_kidx.set(kidx);
        self.midfold_st.set(1);
    }

    /// E5: is method folding on for the prototype?
    pub fn midfold_on(&self) -> bool {
        self.midfold_st.get() == 1
    }

    /// E4: marks the prototype a lazy candidate with loops (what the dispatch table does with `lazyloop`; public for the policy tests).
    pub fn mark_lazy_cand(&self) {
        self.loops.set(true);
        self.fn_head.set(true);
        self.lazy_st.set(LAZY_CAND);
    }

    /// E4 (section 35.1): the decision of a candidate at the compile of its first root trace (`on`: [`lazy_loop_rule`]; `untraced`: no trace of
    /// the prototype is installed). True: it became lazy-aware now. A prototype that is not an undecided candidate is left as it is.
    pub fn lazy_loop_decide(&self, on: bool, untraced: bool) -> bool {
        if self.lazy_st.get() != LAZY_CAND {
            return false;
        }
        if on && untraced {
            self.lazy_st.set(LAZY_ON);
            self.lazy.set(true);
            for h in self.heads() {
                h.lazy.set(true);
                h.set_rec();
            }
            true
        } else {
            self.lazy_st.set(LAZY_OFF);
            false
        }
    }

    /// E4 (section 35.1): may a `RETF` pop into a frame of this prototype with loops? A lazy-aware prototype refuses; an undecided candidate
    /// is decided eager for good now (it never becomes lazy-aware under a `RETF` trace that pops into it).
    pub fn retf_into(&self) -> bool {
        match self.lazy_st.get() {
            LAZY_ON => false,
            LAZY_CAND => {
                self.lazy_st.set(LAZY_OFF);
                true
            }
            _ => !self.lazy.get(),
        }
    }

    /// Section 77.15 (`retf` bit 9): may a `RETF` pop into a frame of this loop-free prototype? Not lazy-aware: yes. Lazy-aware but never observed
    /// recursing (no native self-call recorded, so none of its frames was ever lazy): yes; without an installed root trace it is also demoted to
    /// eager for good (the heads' cells recomputed as the E4 decision does), so it never becomes lazy-aware under the popping trace. A recursive
    /// one: no (its frames below a native push can be lazy).
    pub fn retf_demote(&self) -> bool {
        if self.lazy_st.get() != LAZY_STATIC {
            return self.retf_into();
        }
        if !self.lazy.get() {
            return true;
        }
        if self.recursive.get() && !mutants::active("retf_demote_recursive") {
            return false;
        }
        if self
            .heads()
            .iter()
            .any(|h| h.state.get() == HeadState::Traced)
        {
            self.retf_pin.set(true);
        } else {
            self.lazy_st.set(LAZY_OFF);
            self.lazy.set(false);
            for h in self.heads() {
                h.lazy.set(false);
                h.set_rec();
            }
        }
        true
    }

    /// E1: an unrolled recording failed in its unrolled part (`Unroll`). In the adaptive mode, [`UNROLL_FAILS`] failures in a row (no unrolled
    /// trace installed in between) lower `k` by one; below 2 the prototype is demoted to `k = 1` for good. `Some(reason)`: demoted now.
    pub fn on_unroll_fail(&self, mode: u32, k: u32) -> Option<UnrollDemote> {
        if mode != 1 || mutants::active("h9_fallback_never") {
            return None;
        }
        let f = self.unroll_fails.get().saturating_add(1);
        if f < UNROLL_FAILS {
            self.unroll_fails.set(f);
            return None;
        }
        self.unroll_fails.set(0);
        let lvl = self.unroll_lvl.get().saturating_add(1);
        self.unroll_lvl.set(lvl);
        if k.min(MAX_UNROLL_K).saturating_sub(u32::from(lvl)) < 2 {
            self.unroll_off.set(UnrollDemote::Fails as u8);
            return Some(UnrollDemote::Fails);
        }
        None
    }

    /// E1: an unrolled function-entry trace of this prototype is being installed: the failure count starts again.
    pub fn on_unroll_ok(&self) {
        self.unroll_fails.set(0);
        self.unroll_ok.set(true);
    }

    /// E1: demote the prototype to `k = 1` for good (adaptive mode); true when it was not demoted before.
    pub fn unroll_demote(&self, why: UnrollDemote) -> bool {
        if self.unroll_off.get() != 0 {
            return false;
        }
        self.unroll_off.set(why as u8);
        self.unroll_ok.set(false);
        true
    }

    /// E1: the demotion reason (0 = not demoted; [`UnrollDemote`] as `u8`).
    pub fn unroll_demoted(&self) -> u8 {
        self.unroll_off.get()
    }

    /// K6: the closure of this prototype reaches itself through an upvalue (`mark_selfref`; public for the policy tests).
    pub fn set_selfref(&self) {
        self.selfref.set(true);
    }

    /// K6: a native self-call of this prototype was recorded (`mark_recursive`; public for the policy tests).
    pub fn set_recursive(&self) {
        self.recursive.set(true);
    }

    /// BUNDLE-C: is the prototype's function-entry head promoted to a generic function root?
    pub fn fn_promoted(&self) -> bool {
        self.fnpromo.get()
    }

    /// BUNDLE-J: is the prototype's function-entry head a C-entered function root (`centry`)?
    pub fn is_cent(&self) -> bool {
        self.cent.get()
    }

    /// BUNDLE-J: the C-entered root trace of this prototype is too light: calls from C stay in the interpreter.
    pub fn cent_off(&self) -> bool {
        self.cent_off.get()
    }

    /// C39: head `i` was just blacklisted by `InnerLoop` aborts: round `n + 1` of `innerretry` returns it to `Warm` with a wait of `64 << (MAX_ABORTS + n)` back-edges and one attempt.
    pub fn inner_chance(&self, i: usize, max: u32) -> Option<Penalty> {
        let h = &self.heads[i];
        let n = h.inner_n.get();
        if !inner_retry_due(max, true, "InnerLoop", n) {
            return None;
        }
        h.inner_n.set(n + 1);
        h.k.set(MAX_ABORTS - 2);
        h.last_reason.set(Some("InnerLoop")); // the next `InnerLoop` abort ends the round
        let p = penalty(MAX_ABORTS + n + INNERRETRY_WAIT_SHIFT, self.rand4(h.pc));
        self.to_warm_keep(i, p);
        Some(Penalty::Wait(p as i32))
    }

    /// J2-2: head `i` is recorded with the deep limits from now on.
    pub fn head_deep(&self, i: usize) -> bool {
        self.heads[i].deep.get()
    }

    /// J2-2: the recording of head `i` ended at the recursion / depth limit: if the site has not had its deeper re-record yet, it gets it
    /// now (the head fires at the next back-edge, no penalty counter changes). False: the site had it already, the normal penalty applies.
    pub fn on_deep(&self, i: usize) -> bool {
        let h = &self.heads[i];
        if h.deep.get() && !mutants::active("deep_every_time") {
            return false;
        }
        h.deep.set(true);
        h.trace.set(None);
        self.to_warm_keep(i, 1);
        true
    }

    /// Section 38 (`deepprobe`): a root recording of the deep site `i` closed with a recorded path of `len` bytecodes; `probes` = the knob. True: the
    /// recording is dropped (a probe, or a short try), false: it is compiled. The first `probes` closed recordings are probes (their longest path is
    /// kept); afterwards the first recording whose path is at least [`DEEPPROBE_NUM`] / [`DEEPPROBE_DEN`] of that is taken, and the `probes`-th try
    /// is taken whatever its length. A probe is taken at once when the first [`DEEPPROBE_UNIFORM`] probes all had the same path (nothing to choose
    /// from). Once a recording is taken, or a recording of the site aborted ([`TrProto::deep_probe_end`]), the site never probes again.
    pub fn deep_probe(&self, i: usize, len: u32, probes: u32) -> bool {
        let h = &self.heads[i];
        let n = h.deep_n.get();
        if probes == 0 || n == DEEP_DONE || mutants::active("deepprobe_never") {
            return false;
        }
        if n < probes {
            let (best, low) = if n == 0 {
                (len, len)
            } else {
                (h.deep_best.get().max(len), h.deep_low.get().min(len))
            };
            h.deep_best.set(best);
            h.deep_low.set(low);
            if n + 1 >= DEEPPROBE_UNIFORM
                && best == low
                && !mutants::active("deepprobe_uniform_keep")
            {
                h.deep_n.set(DEEP_DONE);
                return false;
            }
            h.deep_n.set(n + 1);
            return true;
        }
        let long = u64::from(len) * DEEPPROBE_DEN >= u64::from(h.deep_best.get()) * DEEPPROBE_NUM;
        if long || n + 1 >= probes.saturating_mul(2) || mutants::active("deepprobe_any_try") {
            h.deep_n.set(DEEP_DONE);
            return false;
        }
        h.deep_n.set(n + 1);
        true
    }

    /// Section 38: a root recording of head `i` aborted (any reason but a dropped probe): a deep site stops probing for good (its recordings do not
    /// close reliably, so the next one that closes is compiled: dropping it could cost the site its only trace).
    pub fn deep_probe_end(&self, i: usize) {
        let h = &self.heads[i];
        if h.deep.get() && !mutants::active("deepprobe_abort_keeps") {
            h.deep_n.set(DEEP_DONE);
        }
    }

    /// Section 38: a probe or a short try was dropped: the head records again after one back-edge, or after two when the count of closed recordings
    /// is odd (alternating strides of two and three iterations, as the recording that closed used up the back-edge it ended at: a stride of two
    /// alone saw only every other iteration of a loop whose call depths alternate with an even period, `bench/jit-trace/rec_loop`).
    fn on_deep_probe(&self, i: usize) {
        let h = &self.heads[i];
        h.trace.set(None);
        self.to_warm_keep(i, 1 + i64::from(h.deep_n.get() & 1));
    }

    /// A recording of head `i` was dropped without fault of the head (a dependency or the root was freed, the
    /// recorder disappeared, traces were switched off): no penalty counter changes, the head waits a normal period.
    pub fn on_dropped(&self, i: usize) {
        self.heads[i].trace.set(None);
        self.to_warm_keep(i, i64::from(self.hot));
    }

    /// Like `to_warm` but keeps the entry counters (a failed recording does not touch a trace's statistics).
    fn to_warm_keep(&self, i: usize, n: i64) {
        let h = &self.heads[i];
        self.set_state(i, HeadState::Warm);
        h.arm(n);
    }

    /// The compile of a recording was refused for a transient reason (code cap, memory limit): penalty
    /// `2^kt * 64 + rand4`, `kt` separate from `k`; at `kt = 10` blacklist.
    pub fn on_transient(&self, i: usize) -> Penalty {
        let h = &self.heads[i];
        h.trace.set(None);
        let kt = h.kt.get();
        h.kt.set(kt.saturating_add(1));
        if kt + 1 >= MAX_TRANSIENT {
            self.set_state(i, HeadState::Black);
            return Penalty::Black;
        }
        let p = penalty(kt, self.rand4(h.pc));
        self.to_warm_keep(i, p);
        Penalty::Wait(p as i32)
    }

    /// `Unstable` (TR24c) or a hot type-guard exit / persistent entry failure: no penalty, `rerec += 1`, the counter
    /// fires at the next back-edge (so the next recording starts from the types the finished iteration produced);
    /// `rerec > 3` blacklists.
    pub fn on_rerecord(&self, i: usize) -> Penalty {
        let h = &self.heads[i];
        h.trace.set(None);
        let r = h.rerec.get().saturating_add(1);
        h.rerec.set(r);
        if r > MAX_RERECORD {
            self.set_state(i, HeadState::Black);
            return Penalty::Black;
        }
        self.to_warm(i, 1);
        Penalty::Wait(1)
    }

    /// Q3: an `Ineffective` flush of head `i`. The second one of the same head blacklists at once (the first
    /// re-record did not cure it); otherwise the `Rerec` transition.
    pub fn on_ineffective(&self, i: usize, poly: u32, deps: u64, hot: i32) -> Penalty {
        let h = &self.heads[i];
        let n = h.ineff.get().saturating_add(1);
        // Section 77.17 (`polyhead`): a polymorphic head (one loop serving several callees: a generic `for` over different iterator
        // closures) whose flushed trace inlined other prototypes than the last ineffective one is not counted as a repeat: the
        // first re-record did not fail again, it was made on another callee. At most `poly` such flushes; each waits `hot * 16`
        // iterations before the head re-records, so the next recording tends to see the head's next callee rather than the same one.
        if poly & 15 != 0 && h.inner_n.get() == 0 && !mutants::active("polyhead_never") {
            let prev = h.ineff_deps.get();
            h.ineff_deps.set(deps);
            // (bit 4: the re-record waits `hot * 16 << (n - 2)` iterations instead of re-recording at once; bit 5: also a repeat on the same
            // prototypes, i.e. a long back-off instead of the blacklist)
            let wait = if poly & 16 != 0 {
                (i64::from(hot) * 16) << (n.saturating_sub(2)).min(8)
            } else {
                1
            };
            if n >= 2 && (prev != deps || poly & 32 != 0) && u32::from(n) <= (poly & 15) + 1 {
                h.ineff.set(n);
                h.rerec.set(h.rerec.get().saturating_add(1));
                self.to_warm(i, wait);
                return Penalty::Wait(wait as i32);
            }
        }
        h.ineff.set(n);
        // C39 follow-up: a trace installed after retry rounds of `innerretry` (`inner_n > 0`) that turns out ineffective ends the head
        // for good (no re-record): the retried loop is the data-dependent inner loop the first rounds could not record, and its
        // re-record repeated the failure at 2x the code and 40k exits (apps/expr_lang +30 % instructions).
        if n >= 2 || h.inner_n.get() > 0 {
            h.trace.set(None);
            h.rerec.set(h.rerec.get().saturating_add(1));
            self.set_state(i, HeadState::Black);
            return Penalty::Black;
        }
        self.on_rerecord(i)
    }

    /// Section 77.17 (`polyhead` bit 5): a byte-identical re-record of a head whose `Ineffective` flushes are still inside the polymorphic budget
    /// backs off like an `Ineffective` flush (the head serves other callees later), instead of [`TrProto::on_identical`]'s blacklist.
    pub fn on_identical_poly(&self, i: usize, poly: u32, hot: i32) -> Penalty {
        let h = &self.heads[i];
        let n = h.ineff.get();
        if poly & 32 != 0
            && n >= 1
            && u32::from(n) <= (poly & 15)
            && !mutants::active("polyhead_never")
        {
            h.ineff.set(n.saturating_add(1));
            let wait = (i64::from(hot) * 16) << n.min(8);
            self.to_warm(i, wait);
            return Penalty::Wait(wait as i32);
        }
        self.on_identical(i)
    }

    /// Q3: a new compile of head `i` is byte-identical to the trace flushed last: re-installing it would repeat the
    /// failure. The head is blacklisted.
    pub fn on_identical(&self, i: usize) -> Penalty {
        let h = &self.heads[i];
        h.trace.set(None);
        self.set_state(i, HeadState::Black);
        Penalty::Black
    }

    /// A root entry check failed (the failure path of the trace; the machine code of P5b does exactly this with
    /// branch-free memory updates): counts the failure only when the previous entry attempt of the head failed too
    /// (free peel). Returns whether the threshold is reached (`entry_fail >= 64 && entry_fail * 4 > entry_ok`).
    pub fn note_entry_fail(&self, i: usize) -> bool {
        let h = &self.heads[i];
        h.entry_fail
            .set(h.entry_fail.get().saturating_add(h.pending.get()));
        h.pending.set(1);
        self.entry_fail_hot(i)
    }

    /// A successful entry.
    pub fn note_entry_ok(&self, i: usize) {
        let h = &self.heads[i];
        h.pending.set(0);
        // saturates at `ENTRY_OK_CAP` like the machine code of the entry sequence
        if h.entry_ok.get() < ENTRY_OK_CAP {
            h.entry_ok.set(h.entry_ok.get() + 1);
        }
    }

    /// Is the persistent-entry-failure threshold reached?
    pub fn entry_fail_hot(&self, i: usize) -> bool {
        let h = &self.heads[i];
        let (f, ok) = (h.entry_fail.get(), h.entry_ok.get());
        f >= ENTRY_FAIL_MIN && u64::from(f) * 4 > u64::from(ok)
    }
}

// ---- per-state cache --------------------------------------------------------------------------------------

/// Hook called when a recording must stop because a prototype of its dependency set (or its root) is being freed
/// (TR32). The recorder reports `Abort::DepFreed` the next time it runs; it cannot touch the `State` (the collector is
/// running), so the hook receives only the id. [`rec_aborted`] also answers the question.
pub type DepFreedFn = fn(TrId);

/// Starts a recording at `pc` of the Lua frame `ci` (P3a): arm the VM hook (`jit_hooks::rec_arm`) and remember `id`.
/// False = refused (nothing armed).
pub type StartFn = fn(&mut State, Ci, TrId, u32) -> bool;

static DEFAULT_START: OnceLock<StartFn> = OnceLock::new();

/// Installs the process-wide recorder entry (first registration wins); P3a calls it from its `register`.
pub fn install_recorder(f: StartFn) -> bool {
    DEFAULT_START.set(f).is_ok()
}

/// Counters for `RUSTYNAIL_JIT_VERBOSE=1`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrStats {
    /// Recordings started.
    pub started: u64,
    /// Traces installed.
    pub installed: u64,
    /// Recordings aborted, by reason.
    pub aborted: BTreeMap<&'static str, u64>,
    /// Traces flushed.
    pub flushes: u64,
    /// Re-record decisions.
    pub rerec: u64,
    /// Traces flushed by the ineffective-trace rule (a subset of `rerec`).
    pub ineffective: u64,
    /// `loopany` guard: families flushed with their unrolled callee loops blocked.
    pub la_blocked: u64,
    /// C36: heads given a second chance by `second`.
    pub retried: u64,
    /// C39: retry rounds started by `innerretry`.
    pub inner_retried: u64,
    /// BUNDLE-C: function-entry heads promoted to generic function roots by `fnpromo`.
    pub fn_promoted: u64,
    /// BUNDLE-J: prototypes registered as C-entered (`centry`).
    pub c_entered: u64,
    /// BUNDLE-J: C-entered function roots whose trace was too light (`CENTRY_MIN_IR`).
    pub c_light: u64,
    /// BUNDLE-J: calls from C that entered compiled code (`HotCall::Enter` for a C-entered call).
    pub c_enters: u64,
    /// C36: identical re-records installed by `second` bit 1.
    pub ident_kept: u64,
    /// Section 107 (`headadapt`): experiments started, given up for lack of samples, decided, and decided for an alternative.
    pub adapt_exps: u64,
    /// See `adapt_exps`.
    pub adapt_dry: u64,
    /// See `adapt_exps`.
    pub adapt_done: u64,
    /// See `adapt_exps`.
    pub adapt_won: u64,
    /// See `adapt_exps`: judged too dear for the age of the state.
    pub adapt_dear: u64,
    /// See `adapt_exps`: stays cut by their budget while a loop was judged, and how many of them entered compiled code again at once.
    pub adapt_cuts: u64,
    /// See `adapt_cuts`.
    pub adapt_reent: u64,
    /// C36: roots re-recorded by the `domtop` rule.
    pub dom_flushes: u64,
    /// Section 59: roots flushed by the `reroot` rule, root recordings dropped by its path constraint, constraints given up.
    pub reroots: u64,
    /// See `reroots`.
    pub reroot_drops: u64,
    /// See `reroots`.
    pub reroot_gaveup: u64,
    /// Section 62: `reroot` re-records kept / flushed by the probation check.
    pub reroot_kept: u64,
    /// See `reroot_kept`.
    pub reroot_reverts: u64,
    /// Section 92.3 (`rerootgain`): roots the `reroot` rule would have flushed whose side trace promised too few completed iterations.
    pub reroot_held: u64,
    /// Section 92.1 (`sretry`): side recordings started without `sidemin` after an exit's second `SideShort`.
    pub sretry_starts: u64,
    /// P3: chain re-orders (child subtrees flushed by [`chain_check`]).
    pub chain_flushes: u64,
    /// Section 155H (`sidereplace`): poor side traces flushed for a new recording from their parent's exit.
    pub side_replaced: u64,
    /// Section 160R: root recordings that ended in a snapshot overflow (the `snapwaste` cap or the front end), root starts the negative cache refused
    /// (`snapneg` bit 1), side attempts deferred (`sidedefer`).
    pub snap_overflows: u64,
    pub snap_refused: u64,
    /// Section 160R: root recordings started under a cap the negative cache shrank.
    pub snap_shrunk: u64,
    /// Section 169AC (`doomed`): continuation-head starts refused after a `TooLong` root (bit 0), side recordings started with the halved IR budget
    /// (bit 1), `FnShort` samples predicted instead of recorded (bit 2).
    pub doomed_cont: u64,
    pub doomed_side: u64,
    pub doomed_fn: u64,
    pub side_deferred: u64,
    /// Section 39.2 (T3, `heatside`): side traces granted beyond `maxside` to exits that kept coming back (counts against `heatbudget`).
    pub heat_granted: u64,
    /// Section 76.2 (`sideback`): exit reports skipped by the back-off after a failed side recording.
    pub side_backoff: u64,
    /// Section 104.1 (`abpred` bit 0/1): side retries skipped (the exit blacklisted) because the trace graph had not changed since its last failure.
    pub abpred_side: u64,
    /// Section 111B-R (`tlpred`): side recordings not made because one from the same position ended `TooLong`.
    pub tlpred_side: u64,
    /// Section 104.1 (`abpred` bit 3): `FnShort` samples counted twice (identical to the previous one of their head).
    pub abpred_fn: u64,
    /// Section 43.1 (TR24c, `restarts`): in-place `Unstable` restarts of root recordings (closed or not).
    pub restarts: u64,
    /// P3: chain checks made ([`chain_check`]).
    pub chain_checks: u64,
    /// BUNDLE-G (`chaindepth`): hot callee-guard exits at the end of a full chain that were blacklisted instead of getting another link.
    pub chain_deep: u64,
    /// P3: heads re-recorded with their callee guards out of the entry segment (`ncallee`).
    pub ncallee_heads: u64,
    /// Section 82.1 (`pfam`): misses of the family dispatch stubs (`jit_tr_fam` calls), member recordings started, iterators refused a member.
    pub fam_dispatch: u64,
    /// See `fam_dispatch`.
    pub fam_started: u64,
    /// See `fam_dispatch`.
    pub fam_full: u64,
    /// Families turned on (a head's recording saw a second iterator key).
    pub fam_on: u64,
    /// C36: persistent entry failures repaired by allocating spare `CallInfo` nodes (`cispare`).
    pub ci_repaired: u64,
    /// K4: root entries whose TR6b check found no spare `CallInfo` and was repaired in place (`jit_tr_ci_spare_root`).
    pub ci_root_repaired: u64,
    /// CP1: native entries (push / return) whose TR6b check found no spare `CallInfo` and was repaired in place (`jit_tr_ci_spare`).
    pub rec_ci_added: u64,
    /// `loopany` guard (`laprune`): side traces flushed alone (the root stayed).
    pub la_pruned: u64,
    /// `loopany` guard: guard firings that flushed the whole family.
    pub la_family: u64,
    /// `loopany` guard (`laprune`): pruned side traces that were the trace whose exit raised the guard (flushed under their own exit handler).
    pub la_self: u64,
    /// Heads blacklisted.
    pub blacklisted: u64,
    /// Transient refusals.
    pub refused: u64,
    /// Hot type-guard exits.
    pub exit_type_hot: u64,
    /// Hot other exits (counted only in the prototype).
    pub exit_other_hot: u64,
    /// Flushes that were deferred because an exit handler was running (TR18).
    pub deferred: u64,
    /// Entries into traces (summed from the heads of freed prototypes and, at report time, live ones).
    pub entered: u64,
    /// `+tracemove` stack moves.
    pub moves: u64,
    /// Exits taken by traces that were flushed (PI; live traces are added at report time).
    pub exits: u64,
    /// F2a: side recordings started.
    pub side_started: u64,
    /// S1: side recordings started at an exit inside inlined frames, with the frames kept virtual.
    pub side_framed: u64,
    /// Section 52 (`resink`): side traces installed that keep every table they replay sunk.
    pub resink_sides: u64,
    /// C38 slice 1: side traces installed that end with a frame-linking exit into a callee loop trace (`sidenest`).
    pub side_frame_links: u64,
    /// Section 86.2 (`lazydec`): static lazy-aware prototypes decided eager at their first root compile.
    pub lazydec_off: u64,
    /// Section 124B.1: lazy-aware side recordings started below a parent that is not lazy-aware (they start their own region).
    pub lazy_side_region: u64,
    /// Section 124B.1: side recordings refused because the parent is lazy-aware of another family (`LazyForeign`).
    pub lazy_foreign: u64,
    /// Section 86.7 (`tickkeep`): ticks armed after allocation exits that re-entered compiled code / found no trace.
    /// Section 105.1 (`loopdebt`): prototypes compiled at a back-edge by their loop debt.
    pub loopdebt: u64,
    pub tickkeep_enters: u64,
    pub tickkeep_misses: u64,
    /// F2a: side traces installed.
    pub side_installed: u64,
    /// F2a: side recordings that failed (aborted, refused, compile failed).
    pub side_failed: u64,
    /// F2a: side traces installed as the prelude of their head.
    pub side_preludes: u64,
    /// H3-A: exit-handler calls for an exit that is blacklisted (it will never get a side trace).
    pub black_handled: u64,
    /// F2a: side traces flushed (`flushes` counts the roots only).
    pub side_flushes: u64,
    /// S1 (`lazystub`): bytes of trace code installed (the trace blocks, without the deferred stubs).
    pub code_bytes: u64,
    /// S1: deferred stubs assembled at their first exit, their bytes, and the ones that could not be assembled or placed.
    pub dstubs: u64,
    pub dstub_bytes: u64,
    pub dstub_failed: u64,
    /// Section 114D (`xdefer`): deferred exits whose stub, decided at the first exit, is the generic one (they stay with the handler).
    pub dstub_generic: u64,
    /// Section 135C.2 (`stubn`): deferred exits restored by the handler while their snapshot waited for its `stubn`-th exit.
    pub dstub_waited: u64,
    /// S1: deferred stubs whose `nop` was patched into a `jmp` (the others resume through the handler at every exit).
    pub dstub_patched: u64,
    /// F2a: side recordings aborted, by reason.
    pub side_aborted: BTreeMap<&'static str, u64>,
    /// F2b: root traces installed that end with a link into an inner loop's trace (nest roots).
    pub nest_installed: u64,
    /// F2b: traces installed that end with a linking exit (inlined frames materialised, then the inner trace).
    pub frame_links: u64,
    /// F2b: traces installed that end with a stitching exit at a C call.
    pub stitches: u64,
    /// J1-1: `HREFK`+`HLOAD` pairs whose tag checks were fused into one compare (summed over the installed traces).
    pub hk_fused: u64,
    /// J1-1: of those, the pairs whose two guards exit through different snapshots.
    pub hk_split: u64,
    /// J2-2: sites re-recorded with the deep limits.
    pub deep_sites: u64,
    /// J2-2: recordings (root and side) started with the deep limits.
    pub deep_recs: u64,
    /// Section 38 (`deepprobe`): closed root recordings of deep sites dropped as probes or short tries.
    pub deep_probes: u64,
    /// F5: nests handed to J4 by the nest rule (TR19b(a)).
    pub nest_rule: u64,
    /// F5: times the nest rule was withheld because an inner trace inlines calls.
    pub nest_rule_kept: u64,
    /// E1: prototypes demoted to `k = 1` by the code-growth or exit rules (section 34.2).
    pub unroll_demoted: u64,
    /// E1: unrolled function-entry traces installed / families flushed by a demotion.
    pub unroll_installed: u64,
    pub unroll_flushed: u64,
    /// E2: traces installed that folded a `GETUPVAL` / recordings refused by the family's upvalue-store rule / prototypes whose folding was
    /// switched off by it.
    pub idfold_traces: u64,
    pub idfold_ustore: u64,
    pub idfold_banned: u64,
    /// E5: installed traces that folded a method `SELF`; recordings refused by the family rule; prototypes banned.
    pub midfold_traces: u64,
    pub midfold_refused: u64,
    pub midfold_banned: u64,
    /// E4: candidate prototypes with loops that were decided lazy-aware.
    pub lazyloop_on: u64,
    /// E6 (`dlink`): direct exit links patched in at a side trace's install / patched back at its flush.
    pub dlink_attached: u64,
    pub dlink_unlinked: u64,
    /// T4 (`t4`, docs/JIT_TRACE.md section 46): traces installed whose native return is guarded at the end (bit 0), side traces attached at the start
    /// snapshot of such a trace (bit 1).
    pub ret_late: u64,
    pub ret_start_sides: u64,
    /// R1: rearm ticks armed by a hand-off to the interpreter.
    pub rearm_arms: u64,
    /// R1: rearm ticks that entered a traced head.
    pub rearm_enters: u64,
    /// R1: rearm ticks that found no traced head (or a head over its budget).
    pub rearm_misses: u64,
    /// R1: rearmed ticks that found the formation countdown restored (below a whole period: the arming did not reset it).
    pub rearm_restored: u64,
    /// C45: rearmed ticks that met a young head with enough side traces whose family was refused for a failed side recording / for an unrolled callee loop (`rearmclean`).
    pub rearm_unclean: [u64; 2],
    /// T9 (`innerlink`): heads that became the target of a root trace's frame-linking exit; exits woken by the return half.
    pub inner_heads: u64,
    /// See `inner_heads`.
    pub inner_woken: u64,
    /// T9: root traces installed that end with the frame link behind a data-dependent `FORPREP` (bit 0); side traces installed that took a `RETF`
    /// of the return half (bit 1).
    pub inner_links: u64,
    /// See `inner_links`.
    pub inner_rets: u64,
    /// Section 78.5 (`efkeep`): entry-failure flushes the rule skipped.
    pub efkept: u64,
    /// Section 81.2 (`eflazy`): slots added to heads' `eflazy` sets.
    pub eflazy_slots: u64,
    /// Section 78.1 (`stitch`): installed traces by what they used (the bits of `Recorded::stitch_use`; section 101.1: bit 6 a TAILF before any
    /// pop, bit 7 a root tail call of a native followed by its pop).
    pub stitch_use: [u64; 8],
}

/// F2a: a side recording or trace hangs off exit `exit` (a snapshot index) of trace `parent` (7.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SideLink {
    parent: TrId,
    exit: u32,
    /// A prelude trace (see [`HeadData::pre`]): reached from the head's dispatch cell, not from the parent's exit cell.
    prelude: bool,
}

/// F2a: what an exit of a trace may still become (7.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SideSt {
    /// No side trace; one may be recorded when the exit gets hot.
    Free,
    /// This side trace is attached (`exit_cell[exit]` points at its entry).
    Has(TrId),
    /// Failed [`MAX_SIDE_FAILS`] times, or the family is full: the exit keeps landing in tier 1.
    Black,
    /// F2b: the last recording reached a loop head that has no root trace yet (`SideUntraced`): the exit waits until a
    /// root trace is installed in this prototype (then it is `Free` again with a fresh counter), instead of retrying
    /// every `hot_exit` exits.
    Wait,
}

/// Failed side recordings of one exit after which it is blacklisted (7.9: "the exit failed 4 times").
pub const MAX_SIDE_FAILS: u8 = 4;

struct Rec {
    root: usize,
    head: usize,
    deps: Vec<usize>,
    dep_freed: bool,
    charged: usize,
    exits: Option<Box<[Cell<u32>]>>,
    /// F2a: the exit cells of the trace being compiled ([`alloc_exit_cells`]) and their initial values.
    cells: Option<Box<[Cell<usize>]>>,
    cells_init: Vec<usize>,
    /// Section 52 (`resink`): the replay cells of the trace being compiled ([`alloc_exit_rcells`]).
    rcells: Option<Box<[Cell<usize>]>>,
    /// F2a: `Some` for a side recording.
    side: Option<SideLink>,
    no: u32,
}

struct Trace {
    root: usize,
    head: usize,
    deps: Vec<usize>,
    block: Option<CodeBlock>,
    own: usize,
    meta: usize,
    exits: Box<[Cell<u32>]>,
    /// Q3: [`shape_hash`] of the compile.
    hash: u64,
    /// Exit metadata of the exit handler ([`attach_exits`]); freed with the trace (retire / grave). The handler clones
    /// the `Arc`, so a flush requested inside it cannot free what it is reading.
    xmeta: Option<Arc<ExitMeta>>,
    no: u32,
    /// F2a: the entry address of the trace.
    entry: usize,
    /// F2a (TR8): `cells[k]` is where exit `k` continues after its state is restored (tier-1 label, or a side trace).
    cells: Box<[Cell<usize>]>,
    /// F2a: the values the cells started with (what a cell goes back to when its side trace is flushed alone).
    cells_init: Vec<usize>,
    /// Section 52 (`resink`): `rcells[k]` is the entry of the side trace attached to exit `k` when that side trace keeps the exit's sunk tables sunk
    /// (its stub then copies their field values into the replay words and does not materialise them), else 0. Only a value equal to the cell counts: a
    /// stale entry (the side trace was flushed, the cell holds the landing again) is never taken. Empty when the knob is off.
    rcells: Box<[Cell<usize>]>,
    /// F2a: `Some` for a side trace.
    side: Option<SideLink>,
    /// F2a: the root trace of the family (itself for a root).
    family: TrId,
    /// F2a: the side traces attached to this trace's exits.
    kids: Vec<TrId>,
    /// F2a: per exit: side-trace state and failed recordings.
    exit_st: Vec<SideSt>,
    fails: Vec<u8>,
    /// N3a: per exit: the last side recording that used `RETF` failed; the next one is recorded without (the exit keeps the trace that ends before the `RETURN`).
    noretf: Vec<bool>,
    /// F2a: the reason of the last failed side recording of each exit if its cause cannot change (two in a row
    /// blacklist the exit, as for a loop head, 3.3).
    last: Vec<Option<&'static str>>,
    /// F2a: `entry_ok` of the head when an entry-check exit first got hot and the prelude decision was deferred (see
    /// `side_attempt`).
    mark: Vec<Option<u32>>,
    /// F2a (roots): side traces of the whole family that exist now (`maxside`).
    nside: u32,
    /// P-M3: a native-return trace: its exits through the empty start-of-trace snapshot (the caller-site guard, the poll, the
    /// budget) never get side traces (the guard fails for every call from outside the recursion; a side trace would start with
    /// the same guard).
    no_start_side: bool,
    /// T4 (`t4` bit 0): the snapshot the late guards of a native return fail through (the state in front of the `RETURN`, see
    /// [`TraceInstall::ret_late_snap`]): its exits never get side traces either (a side trace there would start with the same guards and end at once).
    ret_late_snap: Option<u32>,
    /// Section 155H: the census line of this side trace was printed (`side_census_line`).
    censused: Cell<bool>,
    /// BUNDLE-O O0 (diagnostic, `RUSTYNAIL_JIT_EXITDUMP`): guard classes per snapshot ([`exit::guard_kinds`]).
    gk: Vec<u16>,
    /// `loopany` guard: the callee loops (prototype address, head pc) this trace unrolled.
    la: Vec<(usize, usize)>,
    /// `loopany` guard (family root): side attempts inside callee frames so far.
    la_sides: u32,
    /// C45 (family root): failed side recordings (`side_failed` with `fault`) of any trace of the family so far; never decremented (a flushed side trace's failures count).
    side_faults: u32,
    /// K4 (family root): side recordings of the family that aborted `InnerLoop` so far (see `TrLimits::innerside`).
    side_inner: u32,
    /// C45 (family root): a trace of the family unrolled a callee loop (`la` non-empty) at some time.
    la_any: bool,
    /// BUNDLE-O: per exit, how often a full family deferred it (see `TrLimits::polyside`).
    defer: Vec<u8>,
    /// Section 39.2 (T3): per exit, how often a full family deferred it under the `heatside` rule (its own count: the `polyside` counter `defer`
    /// keeps its meaning, and an exit deferred here counts once in the `loopany` guard's side attempts, at its first report).
    hdefer: Vec<u8>,
    /// Section 160R (`sidedefer`): per exit, the report windows the deferral rule let pass.
    sdefer: Vec<u8>,
    /// Section 76.2 (`sideback`): per exit, the report windows still to wait before the next side attempt (set by a failed recording).
    bwait: Vec<u8>,
    /// Section 104.1 (`abpred` bit 0): exits whose last side recording aborted with a deterministic cause, with the trace-graph epoch then
    /// (`(exit, epoch)`; usually empty).
    abmem: Vec<(u32, u64)>,
    /// P3: per snapshot, whether the exit counter counts twice per exit (`Asm::dbl`).
    dbl: Vec<bool>,
    /// P3 (`ncallee`): the entry segment of this root holds a callee identity guard (`EQREF` on an empty-map snapshot).
    entry_callee: bool,
    /// Section 81.2 (`eflazy`): the type checks of the root's entry segment, `(slot, type)` (empty for side traces and roots without any).
    entry_tys: Vec<(u16, super::ir::Ty)>,
    /// BUNDLE-L B: the trace holds hoisted bounds guards ([`TraceIr::hoisted`]).
    hoisted: bool,
    /// Section 79.7 (`dynmiss`): the loops this trace unrolled by `dynunroll` ([`TraceIr::dyn_sites`]).
    dyn_sites: Vec<(u64, u32)>,
    /// P3 (`chainre`): per exit, the child subtree of the exit was flushed for re-ordering ([`chain_check`]).
    chain_done: Vec<u8>,
    /// Section 155H (`sidereplace`): per exit, the side trace of the exit was replaced so often ([`side_replace_check`]).
    rep_done: Vec<u8>,
    /// P3 (family roots): chain re-orders of the whole family so far.
    chain_n: u32,
    /// S4: shape-guard exits (a layout id that was not computed yet, or another layout) of this trace so far ([`shape_miss`]).
    shape_miss: u32,
    /// P3: per exit, the exits counted before the counter was re-based by [`chain_check`] (one count per exit).
    chain_off: Vec<u64>,
    /// S1 (`lazystub`): the blocks of the deferred stubs assembled so far ([`add_defer_stub`]); freed with the trace, refunded with `dstub_own`.
    dstubs: Vec<CodeBlock>,
    dstub_own: usize,
    /// E1: the trace ends with an unrolled native self-call (the root of an unrolled family: the code-growth rule of section 34.2).
    unrolled: bool,
    /// E1: IR instructions of the trace (`TraceInstall::weight`; the code-growth rule sums them over a family: unlike code bytes it does not
    /// depend on whether exit stubs are deferred, `lazystub`).
    weight: u32,
    /// E1: the code-growth rule demoted the prototype; the family is flushed at the next exit through the handler (`unroll_doom_check`).
    unroll_doom: bool,
    /// E2: the trace folded a `GETUPVAL` of its family's self upvalue (counted in `TrProto::idfold_live`).
    idfold: bool,
    /// E5: the trace folded a method `SELF` of its family (counted in `TrProto::midfold_live`).
    midfold: bool,
    /// E6 (`dlink`): a side trace whose parent's exit branches were re-pointed at its link entry: the patched addresses with their bytes before the patch
    /// (written back when this side trace is flushed while its parent lives).
    dl_saved: Vec<(usize, Vec<u8>)>,
    /// Section 187AV (`dj`): the trace registered a link site with the head of its root (removed at its flush).
    dj: bool,
    /// Section 107 (`headadapt`): the loop-head selector of the trace (absolute addresses) and the variant it jumps to now.
    hsel: Option<HeadSel>,
    /// Section 107: the `entry_ok` of the head when [`adapt_stay_end`] last looked.
    hsel_seen: u32,
    /// Looks of [`adapt_stay_end`] at which the head had not been entered since the previous one.
    hsel_stale: u8,
    /// Whether this trace contains a peeled loop (`ir.loop_at.is_some()`).
    looped: bool,
    /// For a side trace, its recorded link target `(proto_ptr, target_pc)` (`None` if not linked to a head).
    link_target: Option<(usize, u32)>,
}

/// Section 107 (`headadapt`): see [`HeadSelInstall`]; absolute addresses.
struct HeadSel {
    pos: usize,
    end: usize,
    heads: Vec<usize>,
    offs: Vec<u8>,
    /// The variant the selector jumps to.
    cur: usize,
}

/// Section 107 (`headadapt`): the experiment of one trace: the variants take turns over stays of compiled code, each stay's cycles per unit of work are
/// booked to the variant that ran it, and when every variant has [`ADAPT_SAMPLES`] samples the one with the least cycles per unit stays (an alternative must win
/// by the margin, else the original stays). One experiment runs at a time; the state never goes back.
pub(crate) struct AdaptExp {
    id: TrId,
    /// The variant the running (or next) stay uses.
    v: usize,
    /// Per variant: samples and the least cycles per unit of work (x 2^20).
    n: Vec<u32>,
    best: Vec<u64>,
    /// The start of the running stay (rdtsc; 0 = none is being timed) and the trace's `entry_ok` then.
    t0: u64,
    ok0: u32,
    /// Stays that did not count (the trace was not entered, or too little ran) since the last one that did.
    dry: u32,
    /// The time (rdtsc ticks) one stay is cut to, and the margin (per mille) an alternative must win by: both follow the age of the state (the experiment is
    /// meant to cost a few per cent of the run so far; a short stay is a noisy sample, so it only judges large differences).
    target: u64,
    margin: u64,
    /// rdtsc at the end of the last stay (0 = none yet): the gap to the next one is what the cut cost outside compiled code.
    t_end: u64,
    /// Sum and count of the gaps between stays (statistics).
    gap_sum: u64,
    gap_n: u64,
    /// 1 when the variant's first (warming) stay of the pair is done.
    rep: u8,
}

/// Samples per variant before the decision.
const ADAPT_SAMPLES: u32 = 4;
/// The experiment's stays are cut to the age of the state divided by this, clamped to [`ADAPT_TARGET_MIN`], [`ADAPT_TARGET_MAX`] ticks.
const ADAPT_AGE_DIV: u64 = 600;
/// The age (rdtsc ticks) a state must have before an experiment starts.
const ADAPT_MIN_AGE: u64 = 40_000_000;
/// An experiment starts only when its estimated cost times this is at most the age of the state (4 %).
const ADAPT_COST_DIV: u64 = 20;
/// See [`ADAPT_AGE_DIV`].
const ADAPT_TARGET_MIN: u64 = 12_000;
/// See [`ADAPT_AGE_DIV`].
const ADAPT_TARGET_MAX: u64 = 600_000;
/// A stay counts as a sample when it executed at least this many budget units (bytecodes).
const ADAPT_MIN_WORK: u64 = 20_000;
/// A trace is picked for an experiment at a stay of at least this many units in which it was entered.
const ADAPT_PICK_WORK: u64 = 20_000;
/// Stays without a sample after which an experiment is given up (the original variant stays).
const ADAPT_DRY: u32 = 64;
/// The budget units a stay of compiled code starts with while a loop is judged.
pub(crate) const ADAPT_STAY: i32 = 400_000;
/// Looks at the list of unjudged traces without one being entered: after this many such looks a trace is dropped from it.
const ADAPT_STALE: u8 = 4;
/// Stays without an experiment after which the waiting traces are dropped (their loops are not what the stays are made of).
const ADAPT_LOOKS: u32 = 64;

// (a slot of the trace table: boxing `Trace` would cost an indirection in the exit handler's lookups for nothing)
#[allow(clippy::large_enum_variant)]
enum Body {
    Free,
    Rec(Rec),
    Trace(Trace),
}

struct Slot {
    gen: u32,
    body: Body,
}

/// BUNDLE-P: number of clock reads (time-stamp counter) made by trace policy decisions in this process (the warm gate `warm`). Zero under the default limits: a test asserts it.
static CLOCK_READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// BUNDLE-P: see [`CLOCK_READS`].
pub fn clock_reads() -> u64 {
    CLOCK_READS.load(std::sync::atomic::Ordering::Relaxed)
}

/// BUNDLE-P: a policy decision reads a clock (counted, see [`clock_reads`]).
pub(crate) fn note_clock_read() {
    CLOCK_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// The time-stamp counter (x86-64; the compiler exists for that target only).
#[inline]
fn tsc() -> u64 {
    note_clock_read();
    #[cfg(miri)]
    {
        0 // (Miri cannot call the intrinsic)
    }
    #[cfg(not(miri))]
    // SAFETY: `rdtsc` has no preconditions.
    unsafe {
        std::arch::x86_64::_rdtsc()
    }
}

/// BUNDLE-1: bytecodes of the loop whose head is `head` (head up to its backward edge; 8 when no edge to `head` is found): the weight
/// of one iteration in the start gate's count of executed work (a back-edge of a 3-instruction loop costs far less than one of a
/// 60-instruction body, and iteration counts alone made the delay of the first recording vary from 1x to 100x in time).
/// S2 (`TrLimits::wgcall`): every call-like instruction of the body (`CALL`, `TAILCALL`, `TFORCALL`, `CONCAT`, `SELF`) weighs `1 + wcall`
/// bytecodes (`wcall` 0 = the plain length). The fallback of a loop without a backward edge to `head` stays 8.
/// Section 78.3 (`wgloop`): `w` when the loop at `head` of the running frame `ci` (closure `cl`) holds exactly one call-like instruction, a
/// `CALL` whose callee is now a C function (moved from a local register or loaded from an upvalue of the closure in the body), else 0.
pub(crate) fn loop_c_call_weight(
    st: &State,
    ci: Ci,
    cl: &rn_core::value::Gc<rn_core::func::LClosure>,
    head: usize,
    w: u32,
) -> u32 {
    use rn_core::instruction::Instruction;
    use rn_core::ver::active::OpCode as O;
    if w == 0 || mutants::active("wgloop_never") {
        return 0;
    }
    let p = cl.proto();
    let code = p.code();
    let mut call = None;
    let mut end = None;
    for (j, &x) in code.iter().enumerate().skip(head) {
        let i = Instruction(x);
        match i.opcode() {
            Some(O::Jmp) if j as i64 + 1 + i64::from(i.sj()) == head as i64 => {
                end = Some(j);
                break;
            }
            Some(O::Forloop | O::Tforloop) if j as i64 + 1 - i64::from(i.bx()) == head as i64 => {
                end = Some(j);
                break;
            }
            Some(O::Call) if call.is_none() => call = Some(j),
            Some(O::Call | O::Tailcall | O::Tforcall | O::Concat | O::SelfOp) => return 0,
            _ => {}
        }
    }
    let (Some(c), Some(_)) = (call, end) else {
        return 0;
    };
    let a = Instruction(code[c]).a();
    // the callee load: the nearest instruction of the body before the `CALL` that writes register `A`
    let Some(ld) = (head..c)
        .rev()
        .map(|j| Instruction(code[j]))
        .find(|i| i.a() == a)
    else {
        return 0;
    };
    let base = ci.r().func.0 + 1;
    let v = match ld.opcode() {
        Some(O::Move) => st.get(rn_core::state::StkId(base + ld.b() as usize)),
        Some(O::Getupval) if (ld.b() as usize) < cl.nupvalues() => cl.upval(ld.b() as usize).get(),
        _ => return 0,
    };
    if v.tag() == rn_core::value::LUA_VLCF || v.as_cclosure().is_some() {
        w
    } else {
        0
    }
}

pub(crate) fn loop_len_w(code: &[u32], head: usize, wcall: u32) -> u64 {
    use rn_core::instruction::Instruction;
    use rn_core::ver::active::OpCode as O;
    let wcall = if mutants::active("wgcall_weight_skip") {
        0
    } else {
        u64::from(wcall)
    };
    let mut calls = 0u64;
    for (j, &w) in code.iter().enumerate().skip(head) {
        let i = Instruction(w);
        match i.opcode() {
            Some(O::Jmp) if j as i64 + 1 + i64::from(i.sj()) == head as i64 => {
                return (j - head + 1) as u64 + calls * wcall
            }
            Some(O::Forloop | O::Tforloop) if j as i64 + 1 - i64::from(i.bx()) == head as i64 => {
                return (j - head + 1) as u64 + calls * wcall
            }
            Some(O::Call | O::Tailcall | O::Tforcall | O::Concat | O::SelfOp) => calls += 1,
            _ => {}
        }
    }
    8
}

/// The trace cache of one state (inside `JitData`).
pub struct TrState {
    pub(crate) cfg: TrConfig,
    slots: Vec<Slot>,
    free: Vec<u32>,
    active: Option<TrId>,
    /// Detached traces whose block and metadata are freed at the next safe point (TR18): flushed while an exit
    /// handler (or an entry-failure path) was running in their code.
    grave: Vec<Trace>,
    in_handler: u32,
    live_traces: u32,
    /// Section 104.1 (`abpred`): bumped at every install and flush (the trace graph changed: a remembered side abort may end differently now).
    epoch: u64,
    /// Section 111B-R (`tlpred`): the start positions ([`tl_sig`]) of the side recordings that ended `TooLong`, with the epoch then (the oldest
    /// is dropped beyond [`TL_SIGS`]).
    tl_sigs: Vec<(u64, u64)>,
    /// Section 111B-R (`tlpred`): the side attempt made last: parent, exit, start position.
    tl_last: Option<(TrId, u32, u64)>,
    /// Section 107 (`headadapt`): the root traces with loop-head variants that no experiment has judged yet, whether the list is not empty or an
    /// experiment runs (what the stay code tests), and the running experiment.
    adapt: Vec<TrId>,
    pub(crate) adapt_on: bool,
    adapt_exp: Option<AdaptExp>,
    /// Section 107: rdtsc when the state was made (the age the experiment's stays follow).
    t0_tsc: u64,
    /// Section 107: rdtsc at the end of the last stay while no experiment runs (0 = none) and the gap between it and the next stay's start (what a cut costs).
    adapt_tend: u64,
    adapt_gap: u64,
    /// Section 107: stays that ended while the traces waited for a verdict (without an experiment running).
    adapt_looks: u32,
    /// Section 107: the exit counters of every live trace when the running stay began (restored when the stay was cut: a cut is no evidence about an exit).
    adapt_snap: Vec<(u32, Vec<u32>)>,
    /// Section 108.1 (`numwiden` bit 1): the prototypes (`Proto.code` addresses) whose field loads are recorded widened; shared with the recorder.
    pub(crate) numsites: std::rc::Rc<std::cell::RefCell<crate::fx::HashSet<u64>>>,
    global_pen: i64,
    global_k: u8,
    /// Section 77.3 (`uvk`): the traces that read read-only upvalues as constants (flushed by [`upval_changed`]; stale ids are harmless).
    pub(crate) uvk_ids: Vec<TrId>,
    /// Section 122B.1 (`uvkroot`): the closures installed traces hold by identity, by trace number (each one a root of the collector's multiset).
    uvk_roots: Vec<(u32, usize)>,
    /// Section 122B.1: closures of retired traces whose root entry is still to be removed (at the next point with the state at hand).
    uvk_unroot: Vec<usize>,
    /// Section 79.7 (`dynmiss`): hot exits seen per `dynunroll` site (`Proto.code` address, `FORPREP` pc).
    pub(crate) dyn_miss: crate::fx::HashMap<(u64, u32), u32>,
    /// Section 79.7: the `dynunroll` sites banned by the adaptive policy (recordings refuse to unroll them).
    pub(crate) dyn_ban: std::rc::Rc<Vec<(u64, u32)>>,
    /// Section 77.3: writes into read-only captured variables seen (`upval_changed`); after an upvalue join or [`UVK_MAX_EVENTS`] of them the
    /// state stops folding (`uvk_off`).
    pub(crate) uvk_events: u32,
    pub(crate) uvk_off: bool,
    /// P-G: time stamp of the first loop activity (0: none yet) and whether `TrLimits::warm` has elapsed.
    pub(crate) warm_t0: u64,
    pub(crate) warm_open: bool,
    /// BUNDLE-1: back-edges run since the start of the state (counted only while `TrLimits::wgate` is set and the gate is shut).
    pub(crate) warm_n: u64,
    /// BUNDLE-1: back-edges the head that fires next was armed for (0 = the threshold).
    pub(crate) warm_edges: u64,
    /// R1: the entry that `hot_loop` just granted to a rearm tick is not a stay for the entry monitor (consumed by `enter`).
    pub(crate) rearm_entering: bool,
    /// Section 81.1: the value `jit_hooks::hot_fired()` has when the tick armed by an allocation exit (N3b `arm_tick_next`) fires at the next
    /// back-edge (0 = none armed). That firing only enters compiled code: it does not compile the prototype it lands in.
    pub(crate) arm_fired: u64,
    /// Section 81.1: the prototypes (code pointers) of the frames the armed exit left, which that firing may compile (`None`: any).
    pub(crate) arm_protos: Option<[usize; 8]>,
    /// Section 84.1: memo of `exit::root_frame_in_loop` by the root frame's `savedpc` (direct-mapped; 0 = empty). The scan to the end of the
    /// prototype ran at every allocation exit (programs/json: 180 k exits, +0.7 % instructions). A prototype freed and another compiled at the
    /// same address can only read a stale answer, which chooses between two formation policies (no semantic effect).
    pub(crate) arm_loop_memo: [(usize, bool); 4],
    next_no: u32,
    pub(crate) stats: TrStats,
    /// H8: per-head diagnostics (`RUSTYNAIL_JIT_VERBOSE >= 1`; empty otherwise).
    pub(crate) diag: super::diag::Diag,
    starter: Option<StartFn>,
    side_starter: Option<StartSideFn>,
    dep_hook: Option<DepFreedFn>,
    /// F5: heads (descriptor key, head index) blacklisted by a flush; the nest rule runs on them in `request_flush`.
    nest_q: Vec<(usize, usize)>,
    /// BUNDLE-P: per trace, the readings of its previous hop-rate check ([`pre_exit_check`]). Per state (it was a thread-local, which let a second state
    /// on the same thread see the first one's readings).
    hops: BTreeMap<(u32, u32), HopSt>,
    /// Section 59 (`reroot`): the recorded paths of closed recordings (pc, prototype, depth per step), by trace id (filled only with the knob on).
    pub rr_paths: crate::fx::HashMap<(u32, u32), std::rc::Rc<Vec<(u32, usize, u8)>>>,
    /// BUNDLE-J (`centry`): code addresses of the prototypes that were first hot when a C function called them (read when the prototype is compiled).
    pub(crate) centry: crate::fx::HashSet<usize>,
    /// BUNDLE-J: hot events of registered C-entered functions so far (key: code address; the entries start at the `centrywait`-th).
    pub(crate) centry_seen: crate::fx::HashMap<usize, u32>,
    /// Section 80.1 (`gexit`): the state's shared exit routines (address; index 1: with the resume path of the deferred stubs), 0 = not built yet.
    /// Their code blocks live until the arena is dropped.
    pub(crate) gexit: [u64; 2],
}

/// BUNDLE-P: the state of one hop-rate check: `streak` the checks in a row that found the rate due.
#[derive(Clone, Copy)]
struct HopSt {
    streak: u32,
}

impl TrState {
    pub(crate) fn new(cfg: TrConfig) -> TrState {
        // H8: the sampler of the head table (`RUSTYNAIL_JIT_SAMPLE`), only with the verbose summary on
        if cfg.verbose >= 1 && cfg.mode != TrMode::Off {
            super::diag::enable();
            super::diag::start_sampler(super::diag::sample_hz(rn_core::env_cache::get(
                "RUSTYNAIL_JIT_SAMPLE",
            )));
        }
        TrState {
            cfg: cfg.checked(),
            slots: Vec::new(),
            free: Vec::new(),
            active: None,
            grave: Vec::new(),
            in_handler: 0,
            live_traces: 0,
            epoch: 0,
            tl_sigs: Vec::new(),
            tl_last: None,
            adapt: Vec::new(),
            adapt_on: false,
            adapt_exp: None,
            t0_tsc: adapt_rdtsc(),
            adapt_tend: 0,
            adapt_gap: 0,
            adapt_looks: 0,
            adapt_snap: Vec::new(),
            numsites: Default::default(),
            global_pen: 0,
            global_k: 0,
            uvk_ids: Vec::new(),
            uvk_roots: Vec::new(),
            uvk_unroot: Vec::new(),
            dyn_miss: Default::default(),
            dyn_ban: Default::default(),
            uvk_events: 0,
            uvk_off: false,
            warm_t0: 0,
            warm_open: false,
            warm_n: 0,
            warm_edges: 0,
            rearm_entering: false,
            arm_fired: 0,
            arm_protos: None,
            arm_loop_memo: [(0, false); 4],
            next_no: 1,
            stats: TrStats::default(),
            diag: Default::default(),
            starter: None,
            side_starter: None,
            dep_hook: None,
            nest_q: Vec::new(),
            hops: BTreeMap::new(),
            rr_paths: Default::default(),
            centry: Default::default(),
            centry_seen: Default::default(),
            gexit: [0; 2],
        }
    }

    /// P-G: the first loop activity of the state happens now (starts the clock of `TrLimits::warm`).
    #[inline]
    pub(crate) fn warm_touch(&mut self, len: u64) {
        if !self.warm_open {
            self.warm_n += u64::from(rn_core::jit_hooks::tick_period().max(1) as u32) * len;
        }
        if self.cfg.limits.wgate != 0 {
            return;
        }
        if self.warm_t0 == 0 && !self.warm_open && self.cfg.limits.warm != 0 {
            self.warm_t0 = tsc().max(1);
        }
    }

    /// P-G: has `TrLimits::warm` ticks passed since the first loop activity? (Starts the clock when this is the first.)
    #[inline]
    pub(crate) fn warm_elapsed(&mut self, len: u64) -> bool {
        if self.warm_open || (self.cfg.limits.warm == 0 && self.cfg.limits.wgate == 0) {
            return true;
        }
        // one hot firing of a head stands for `hot_loop` iterations of a loop of `len` bytecodes
        let edges = if self.warm_edges != 0 {
            std::mem::take(&mut self.warm_edges)
        } else {
            self.cfg.hot_loop.max(1) as u64
        };
        self.warm_n += edges * len;
        if self.cfg.limits.wgate != 0 {
            if self.warm_n >= u64::from(self.cfg.limits.wgate) {
                self.warm_open = true;
            }
            return self.warm_open;
        }
        self.warm_touch(0);
        if tsc().wrapping_sub(self.warm_t0) >= u64::from(self.cfg.limits.warm) {
            self.warm_open = true;
        }
        self.warm_open
    }

    pub(crate) fn has_deferred(&self) -> bool {
        !self.grave.is_empty()
    }

    fn slot_mut(&mut self, id: TrId) -> Option<&mut Slot> {
        self.slots
            .get_mut(id.slot as usize)
            .filter(|s| s.gen == id.gen)
    }

    /// BUNDLE-P P1 / C45: for the family of the trace `id`: (side traces installed, a side recording of the family failed, a member unrolled a callee loop); (0, true, true)
    /// for anything but a trace. The family is clean when neither flag is set.
    pub(crate) fn family_clean(&self, id: TrId) -> (u32, bool, bool) {
        match self.slot(id) {
            Some(Slot {
                body: Body::Trace(t),
                ..
            }) => match self.slot(t.family) {
                Some(Slot {
                    body: Body::Trace(f),
                    ..
                }) => (
                    f.nside,
                    f.side_faults != 0 && !mutants::active("rearmclean_ignores_faults"),
                    f.la_any && !mutants::active("rearmclean_ignores_la"),
                ),
                _ => (0, true, true),
            },
            _ => (0, true, true),
        }
    }

    fn slot(&self, id: TrId) -> Option<&Slot> {
        self.slots.get(id.slot as usize).filter(|s| s.gen == id.gen)
    }

    fn alloc(&mut self, body: Body) -> TrId {
        if let Some(s) = self.free.pop() {
            let sl = &mut self.slots[s as usize];
            sl.body = body;
            TrId {
                slot: s,
                gen: sl.gen,
            }
        } else {
            self.slots.push(Slot { gen: 1, body });
            TrId {
                slot: self.slots.len() as u32 - 1,
                gen: 1,
            }
        }
    }

    fn release(&mut self, id: TrId) {
        let s = &mut self.slots[id.slot as usize];
        s.gen = s.gen.wrapping_add(1).max(1);
        s.body = Body::Free;
        self.free.push(id.slot);
    }
}

// ---- helpers over descriptors -----------------------------------------------------------------------------

/// A handle to the descriptor of a compiled prototype (an address; test and driver support). Valid while the
/// prototype lives; every function taking it checks the descriptor is still registered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProtoRef(usize);

impl ProtoRef {
    /// The raw key (the `JitProto` address).
    pub fn key(self) -> usize {
        self.0
    }
}

fn tr_of<'a>(d: &JitData, key: usize) -> Option<&'a TrProto> {
    if !d.live.contains(&key) {
        return None;
    }
    // SAFETY: `key` is in `live`, i.e. a registered, not yet freed `JitProto` of this state; the table is a boxed
    // field that is never replaced, and the returned reference is used only while no code frees the descriptor
    // (all callers are synchronous and do not run Lua code or the collector while holding it).
    unsafe { (*(key as *const JitProto)).tr.as_deref() }
}

/// The compiled prototype running in the Lua frame below the current native frame (a test native calls this).
#[doc(hidden)]
pub fn caller_proto(st: &mut State) -> Option<ProtoRef> {
    let ci = st.ci().previous()?;
    ci_proto_ref(st, ci)
}

/// F4: [`super::snap::prune_info`] of `p`, cached in the prototype's trace table when the analysis is the real one (no mutant fault, `locals` off).
pub fn prune_cached(
    p: &rn_core::func::Proto,
    locals: bool,
    opencall: bool,
) -> Option<std::sync::Arc<super::ir::PruneInfo>> {
    let jp = p.jit.get() as usize;
    if jp > rt::NOJIT && !locals && !super::snap::prune_faulty() {
        // SAFETY: as in `landing_cached`.
        if let Some(tp) = unsafe { (*(jp as *const JitProto)).tr.as_deref() } {
            return tp.prune[usize::from(opencall)]
                .get_or_init(|| super::snap::prune_info(p, false, opencall))
                .clone();
        }
    }
    super::snap::prune_info(p, locals, opencall)
}

/// P-G: the block structure of `p` for the recorder (P-G, always on in the pipeline): the copy cached in the prototype's trace
/// table, filled by the first call; computed again, uncached, for a prototype without a table. The program, the resume
/// table and the region points are dropped from the cached copy (the count model does not read them).
pub fn landing_cached(p: &rn_core::func::Proto) -> Option<std::rc::Rc<Lowered>> {
    let jp = p.jit.get() as usize;
    if jp > rt::NOJIT {
        // SAFETY: as in `proto_ref`: a compiled prototype's `jit` is its live descriptor and `tr` is never replaced.
        if let Some(tp) = unsafe { (*(jp as *const JitProto)).tr.as_deref() } {
            if let Some(l) = tp.landing.borrow().as_ref() {
                return Some(l.clone());
            }
            let mut l = super::record::lower_for_landing(p)?;
            l.prog = Program::default();
            l.points = Vec::new();
            l.resume = Vec::new();
            let l = std::rc::Rc::new(l);
            *tp.landing.borrow_mut() = Some(l.clone());
            return Some(l);
        }
    }
    super::record::lower_for_landing(p).map(std::rc::Rc::new)
}

/// The [`ProtoRef`] the dependency edges (TR32) and [`with_tr`] key on, for a prototype of a state with traces on:
/// `None` when the prototype is not compiled, or has no trace table (it was compiled while traces were off, or it has
/// no candidate head). The handle is the descriptor's address: use it only while `p` is alive.
pub fn proto_ref(p: &rn_core::func::Proto) -> Option<ProtoRef> {
    let jp = p.jit.get() as usize;
    if jp <= rt::NOJIT {
        return None;
    }
    // SAFETY: a compiled prototype's `jit` is its live descriptor, which lives as long as the prototype (`p`); the
    // `tr` table is a boxed field that is never replaced.
    unsafe { (*(jp as *const JitProto)).tr.is_some() }.then_some(ProtoRef(jp))
}

fn ci_proto_ref(st: &mut State, ci: Ci) -> Option<ProtoRef> {
    let cl = rt::proto_of(st, ci)?;
    let jp = cl.proto().jit.get() as usize;
    (jp > rt::NOJIT).then_some(ProtoRef(jp))
}

/// Runs `f` on the trace table of `pr`.
#[doc(hidden)]
pub fn with_tr<R>(st: &mut State, pr: ProtoRef, f: impl FnOnce(&TrProto) -> R) -> Option<R> {
    // SAFETY: the per-state data is live.
    let d = unsafe { &*rt::data_ptr(st) };
    tr_of(d, pr.0).map(f)
}

fn d_of<'a>(st: &mut State) -> &'a mut JitData {
    // SAFETY: the per-state data is live as long as the state; callers do not keep two of these across a call that
    // takes the other (the usual discipline of `rt`: short-lived re-derived references).
    unsafe { &mut *rt::data_ptr(st) }
}

fn vlog(d: &JitData, s: impl FnOnce() -> String) {
    if d.tr.cfg.verbose >= 2 {
        eprintln!("[trace] {}", s());
    }
}

// ---- recording lifecycle ----------------------------------------------------------------------------------

/// Bytes charged transiently while a recording is active (3.5).
pub fn rec_bytes(l: &TrLimits) -> usize {
    l.maxrecord as usize * 16 + l.maxsnap as usize * 96
}

/// Why [`begin_recording`] did not start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Begin {
    /// The head is not `Warm`, or another recording is active, or a global penalty is pending.
    NotNow,
    /// The memory limit refused the buffers (transient penalty applied).
    Refused,
    /// No such head / descriptor.
    NoHead,
    /// Traces are off.
    Off,
}

/// Starts a recording of head `pc` of `pr` (what [`jit_tr_hot`] does before it calls the recorder): charges the
/// recording buffers, allocates the [`TrId`], marks the head `Recording`.
pub fn begin_recording(st: &mut State, pr: ProtoRef, pc: u32) -> Result<TrId, Begin> {
    begin_recording_at(st, pr, pc, None)
}

/// [`begin_recording`] for head `at` (section 82.1: a family member, whose pc is `pc`) instead of the head at `pc`.
pub fn begin_recording_at(
    st: &mut State,
    pr: ProtoRef,
    pc: u32,
    at: Option<usize>,
) -> Result<TrId, Begin> {
    let d = d_of(st);
    let Some(tp) = tr_of(d, pr.0) else {
        return Err(Begin::NoHead);
    };
    let Some(i) = at.or_else(|| tp.head_index(pc)) else {
        return Err(Begin::NoHead);
    };
    if d.tr.cfg.mode == TrMode::Off || !d.enabled {
        return Err(Begin::Off);
    }
    let h = tp.head(i);
    if h.state.get() != HeadState::Warm || d.tr.active.is_some() {
        return Err(Begin::NotNow);
    }
    // section 160R (`snapneg` bit 1): another root of a prototype whose recordings overflowed the snapshot table waits (transient backoff of the head)
    if snapneg_refuses(d.tr.cfg.limits.snapneg, tp.snapfail.get()) {
        d.tr.stats.snap_refused += 1;
        let p = tp.on_transient(i);
        note_black(d, tp, i, p);
        if p == Penalty::Black {
            nest_rule(st, tp, i);
        }
        return Err(Begin::Refused);
    }
    // section 169AC (`doomed` bit 0): another continuation head of a prototype whose root recording ended `TooLong` waits (the same body is recorded from another
    // pc, 160R: raytrace's `trace` heads 17, 49, 50, 53, 56, 67)
    if doomed_cont_refuses(
        d.tr.cfg.limits.doomed,
        tp.longfail.get(),
        tp.is_cont_head(tp.head(i).pc),
    ) {
        d.tr.stats.doomed_cont += 1;
        let p = tp.on_transient(i);
        note_black(d, tp, i, p);
        if p == Penalty::Black {
            nest_rule(st, tp, i);
        }
        return Err(Begin::Refused);
    }
    let bytes = rec_bytes(&d.tr.cfg.limits);
    if !jit_hooks::charge_code(st, bytes) {
        let d = d_of(st);
        d.tr.stats.refused += 1;
        let p = tp.on_transient(i);
        note_black(d, tp, i, p);
        if p == Penalty::Black {
            nest_rule(st, tp, i);
        }
        let d = d_of(st);
        vlog(d, || {
            format!("--- refused (memory limit) {}:{} pc {pc}", "proto", tp.line)
        });
        return Err(Begin::Refused);
    }
    let d = d_of(st);
    let no = d.tr.next_no;
    d.tr.next_no += 1;
    let id = d.tr.alloc(Body::Rec(Rec {
        root: pr.0,
        head: i,
        deps: Vec::new(),
        dep_freed: false,
        charged: bytes,
        exits: None,
        cells: None,
        cells_init: Vec::new(),
        rcells: None,
        side: None,
        no,
    }));
    d.tr.active = Some(id);
    d.tr.stats.started += 1;
    if d.tr.cfg.verbose >= 1 {
        d.tr.diag.started(pr.0, tp.line, pc);
    }
    h.state.set(HeadState::Recording);
    h.trace.set(Some(id));
    vlog(d, || format!("{no} start proto:{} pc {pc}", tp.line));
    Ok(id)
}

/// F2a: starts a side recording at exit `exit` (a snapshot index) of the live trace `parent`: charges the recording
/// buffers, allocates the [`TrId`]. The head and its penalties are not involved (the family's root stays `Traced`).
pub fn begin_side_recording(st: &mut State, parent: TrId, exit: u32) -> Result<TrId, Begin> {
    begin_side_recording_ex(st, parent, exit, false)
}

/// [`begin_side_recording`]; `prelude`: the new trace will be the head's prelude (reached from `cell[H]`).
pub fn begin_side_recording_ex(
    st: &mut State,
    parent: TrId,
    exit: u32,
    prelude: bool,
) -> Result<TrId, Begin> {
    let d = d_of(st);
    if d.tr.cfg.mode == TrMode::Off || !d.enabled {
        return Err(Begin::Off);
    }
    let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot(parent)
    else {
        return Err(Begin::NoHead);
    };
    if d.tr.active.is_some()
        || (exit as usize) >= t.exit_st.len()
        || t.exit_st[exit as usize] != SideSt::Free
    {
        return Err(Begin::NotNow);
    }
    let (root, head) = (t.root, t.head);
    let bytes = rec_bytes(&d.tr.cfg.limits);
    if !jit_hooks::charge_code(st, bytes) {
        let d = d_of(st);
        d.tr.stats.refused += 1;
        return Err(Begin::Refused);
    }
    let d = d_of(st);
    let no = d.tr.next_no;
    d.tr.next_no += 1;
    let id = d.tr.alloc(Body::Rec(Rec {
        root,
        head,
        deps: Vec::new(),
        dep_freed: false,
        charged: bytes,
        exits: None,
        cells: None,
        cells_init: Vec::new(),
        rcells: None,
        side: Some(SideLink {
            parent,
            exit,
            prelude,
        }),
        no,
    }));
    d.tr.active = Some(id);
    d.tr.stats.side_started += 1;
    vlog(d, || {
        format!(
            "{no} side start from exit {exit} of trace slot {}",
            parent.slot
        )
    });
    Ok(id)
}

/// Section 44.3 (`blfirst`): does the first occurrence of the unchangeable abort `reason` blacklist (mask bits of [`TrLimits::blfirst`])? `side`: the abort
/// is that of a side recording (needs bit 16).
pub fn blfirst_applies(mask: u32, reason: &str, side: bool) -> bool {
    if mutants::active("blfirst_never") || mask == 0 {
        return false;
    }
    if side && mask & 16 == 0 && !mutants::active("blfirst_side_always") {
        return false;
    }
    // the exit policy's own reasons (`side_failed` callers) are not recorder aborts
    if matches!(
        reason,
        "ChainDepth" | "InnerFamily" | "MaxSide" | "FrameKind"
    ) {
        return false;
    }
    let bit = if reason == "TooLong" {
        1
    } else if reason.starts_with("Compile(") {
        2
    } else if reason == "InnerLoop" {
        4
    } else {
        8
    };
    mask & bit != 0
}

/// F2a: the exit `exit` of `parent` failed to produce a side trace (`fault`: a recording that aborted or did not
/// compile; otherwise the attempt just could not run now). The exit counter is re-armed so that it reports again after
/// `hot_exit` more exits; the [`MAX_SIDE_FAILS`]th failure blacklists the exit.
fn side_failed(
    d: &mut JitData,
    link: SideLink,
    fault: bool,
    reason: &'static str,
    unchangeable: bool,
) {
    vlog(d, || {
        format!(
            "side failed: parent {:?} exit {} fault {fault} {reason}",
            link.parent, link.exit
        )
    });
    if fault {
        d.tr.stats.side_failed += 1;
        // C45: the family root remembers it
        let fam = match d.tr.slot(link.parent) {
            Some(Slot {
                body: Body::Trace(p),
                ..
            }) => Some(p.family),
            _ => None,
        };
        if let Some(Slot {
            body: Body::Trace(f),
            ..
        }) = fam.and_then(|f| d.tr.slot_mut(f))
        {
            f.side_faults = f.side_faults.saturating_add(1);
            if reason == "InnerLoop" {
                f.side_inner = f.side_inner.saturating_add(1);
            }
        }
    }
    // section 111B-R (`tlpred`): remember where a side recording that ran into a length limit started
    let tlpred = d.tr.cfg.limits.tlpred;
    if fault && reason == "TooLong" && tlpred & 3 != 0 {
        let sig =
            d.tr.tl_last
                .filter(|l| l.0 == link.parent && l.1 == link.exit)
                .map(|l| l.2);
        if let Some(sig) = sig {
            let epoch = d.tr.epoch;
            d.tr.tl_sigs.retain(|e| e.0 != sig);
            if d.tr.tl_sigs.len() >= TL_SIGS {
                d.tr.tl_sigs.remove(0);
            }
            d.tr.tl_sigs.push((sig, epoch));
        }
    }
    let sbump2 = d.tr.cfg.limits.sbump2;
    let blfirst = d.tr.cfg.limits.blfirst;
    let sideback = d.tr.cfg.limits.sideback;
    let sideblf = d.tr.cfg.limits.sideblf;
    let sretry = d.tr.cfg.limits.sretry;
    let abpred = d.tr.cfg.limits.abpred;
    let epoch = d.tr.epoch;
    let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot_mut(link.parent)
    else {
        return;
    };
    let k = link.exit as usize;
    if k >= t.exit_st.len() {
        return;
    }
    let mut repeat = false;
    if fault {
        t.fails[k] = t.fails[k].saturating_add(1);
        repeat = unchangeable
            && (t.last[k] == Some(reason)
                || blfirst_applies(blfirst, reason, true)
                || sideblf_applies(sideblf, reason))
            && !sbump2_pending(sbump2, reason, u32::from(t.fails[k]));
        t.last[k] = unchangeable.then_some(reason);
    }
    // section 92.1 (`sretry`): the second `SideShort` of an exit waits `sretry` windows for a third attempt without `sidemin`
    let sretry_wait = repeat && sretry_due(sretry & 255, reason, u32::from(t.fails[k]));
    if sretry_wait {
        repeat = false;
    }
    // section 104.1 (`abpred`): a deterministic failure that leaves a retry remembers the trace-graph epoch (the retry is skipped while it is unchanged)
    t.abmem.retain(|e| e.0 != link.exit);
    if fault
        && !repeat
        && abpred_remembers(abpred, reason, unchangeable, {
            let a = super::record::abort_at();
            (a.0, a.1)
        })
    {
        t.abmem.push((link.exit, epoch));
    }
    if reason == "SideUntraced"
        && t.fails[k] < MAX_SIDE_FAILS
        && !mutants::active("side_untraced_retry")
    {
        // F2b: wait for the head to get its trace (`install`); the counter stays past the divert value
        t.exit_st[k] = SideSt::Wait;
    } else if t.fails[k] >= MAX_SIDE_FAILS || repeat {
        // the counter stays where it is (past the divert value `hot_exit - 1`): the inline stub reports this exit no more
        black_exit(&mut t.exit_st, &t.exits, k);
    } else {
        // section 76.2 (`sideback`): a failed recording that leaves a retry waits `2^(s * fails) - 1` more windows first
        if fault && k < t.bwait.len() {
            t.bwait[k] = if sretry_wait {
                u8::try_from(sretry & 255).unwrap_or(u8::MAX)
            } else {
                sideback_wait(sideback, u32::from(t.fails[k]), unchangeable, reason)
            };
        }
        // the inline stub reports an exit when its counter passes `hot_exit - 1`: count `hot_exit` more
        t.exits[k].set(0);
    }
}

/// Section 111B-R (`tlpred`): most remembered `TooLong` start positions of a state.
const TL_SIGS: usize = 64;

/// Section 111B-R (`tlpred`): the start position of a side recording at exit `e`: the root code and pc, and with bit 0 of `mode` the code and
/// call pc of every inlined frame (with bit 1 alone: the code of the innermost frame and the pc).
fn tl_sig(e: &super::exit::ExitSnap, mode: u32) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut mix = |v: u64| {
        h = (h ^ v).wrapping_mul(0x0100_0000_01b3).rotate_left(23);
    };
    if mode & 1 != 0 {
        mix(e.root_code as u64);
        for f in &e.frames {
            mix(f.code as u64);
            mix(u64::from(f.call_pc));
        }
    } else {
        mix(e
            .frames
            .last()
            .map_or(e.root_code as u64, |f| f.code as u64));
    }
    mix(u64::from(e.pc));
    h
}

/// Section 104.1 (`abpred`): does a failed side recording ended `reason` remember the epoch for its exit's retry?
/// `at`: the inline depth the recording aborted at and whether that frame reaches the abort pc on every path from its entry (bit 2: `InnerLoop` only
/// at the loop a callee always enters (depth >= 1, a straight prefix): raytrace's recursive `trace`, whose object loop is its first statement; json's
/// recursive `walk` picks its loop by the node's kind, and a retry takes another branch).
pub fn abpred_remembers(abpred: u32, reason: &str, unchangeable: bool, at: (usize, bool)) -> bool {
    let (depth, straight) = at;
    if abpred & 3 == 0 || !unchangeable || mutants::active("abpred_never") {
        return false;
    }
    if reason == "InnerLoop" {
        return abpred & 1 != 0 && (abpred & 4 == 0 || (depth >= 1 && straight));
    }
    abpred & 2 != 0 && !matches!(reason, "SideShort" | "SideUntraced")
}

/// Section 92.1 (`sretry`): count a side recording started without `sidemin`.
pub fn stat_sretry(st: &mut State) {
    d_of(st).tr.stats.sretry_starts += 1;
}

/// Section 92.1 (`sretry`): does the `fails`th failed side attempt of an exit, ended `reason`, wait for a third attempt without `sidemin` instead of
/// blacklisting the exit?
pub fn sretry_due(sretry: u32, reason: &str, fails: u32) -> bool {
    sretry != 0 && reason == "SideShort" && fails == 2
}

/// Section 92.1 (`sretry`): is the side attempt at an exit whose previous attempts (`fails` of them, the last ended `last`) waited by [`sretry_due`]
/// exempt from `sidemin`?
pub fn sretry_free(sretry: u32, last: Option<&'static str>, fails: u32) -> bool {
    sretry != 0 && last == Some("SideShort") && fails >= 2
}

/// Section 76.2 (`sideback`): the report windows a side attempt waits after its exit's `fails`th failed recording (`unchangeable`: the cause is a
/// property of the code). `sideback`: bits 0-1 the shift `s` (0 = off), bit 2 only after `unchangeable` causes. `2^(s * fails) - 1`, at most 255.
pub fn sideback_wait(sideback: u32, fails: u32, unchangeable: bool, reason: &str) -> u8 {
    let s = sideback & 3;
    if s == 0 || fails == 0 || (sideback & 4 != 0 && !unchangeable) {
        return 0;
    }
    // bit 3: only the causes that are a property of the bytecode path itself (a C function, an unsupported instruction, the recursion / depth limits,
    // varargs, multiple results, tail calls, a table hash), not of the trace graph around the exit (`LeaveFrame`, `LeaveLoop`, `SideShort`,
    // `InnerLoop`: a trace for the frame or loop reached may appear) nor of the length (`TooLong`)
    if sideback & 8 != 0 && !sideback_path_reason(reason) {
        return 0;
    }
    if mutants::active("sideback_no_wait") {
        return 0;
    }
    let e = (s * fails).min(8);
    ((1u32 << e) - 1).min(255) as u8
}

/// Section 76.3 (`sideblf`): does the first failed side recording with the unchangeable cause `reason` blacklist its exit (mask of cause classes,
/// see [`TrLimits::sideblf`])?
pub fn sideblf_applies(mask: u32, reason: &str) -> bool {
    if mask == 0 || mutants::active("sideblf_never") {
        return false;
    }
    let bit = match reason {
        "Depth" => 1,
        "Recursion" => 2,
        "LeaveFrame" => 4,
        "SideShort" => 8,
        "CFunc" => 16,
        "InnerLoop" => 32,
        "TooLong" => 64,
        "LeaveLoop" => 128,
        // the exit policy's own reasons (`side_failed` callers) are not recorder aborts
        "ChainDepth" | "InnerFamily" | "MaxSide" | "FrameKind" => 0,
        r if r.starts_with("Nyi(") => 16,
        _ => 256,
    };
    mask & bit != 0
}

/// Section 76.2 (`sideback` bit 3): is `reason` a cause that the bytecode path alone decides?
pub fn sideback_path_reason(reason: &str) -> bool {
    matches!(
        reason,
        "CFunc" | "Vararg" | "MultRet" | "TailCall" | "Recursion" | "Depth" | "TableHash"
    ) || reason.starts_with("Nyi(")
}

/// K3 (`fretry`): is the side attempt at an exit inside inlined frames (`framed`) whose previous attempt ended `last` exempt from `framemin`? Only the retry after `SideShort`.
pub fn fretry_due(fretry: u32, last: Option<&'static str>, framed: bool) -> bool {
    if mutants::active("fretry_always") {
        return fretry != 0 && framed;
    }
    fretry != 0 && framed && last == Some("SideShort") && !mutants::active("fretry_never")
}

/// BUNDLE-D (`sbump2`): the extra recursion unroll of the next side attempt at an exit inside inlined frames (`framed`) whose last attempts (`fails` of them, the last
/// ended `last`) were cut by the recursion / depth limits: one more level per failed attempt, at most `sbump2` (0 = off). Counters only, per exit.
pub fn sbump2_extra(sbump2: u32, last: Option<&'static str>, fails: u32, framed: bool) -> u32 {
    if sbump2 == 0
        || !framed
        || mutants::active("sbump2_never")
        || !matches!(last, Some("SideShort" | "Recursion" | "Depth"))
    {
        return 0;
    }
    if mutants::active("sbump2_unbounded") {
        fails
    } else {
        fails.min(sbump2)
    }
}

/// BUNDLE-D (`sbump2`): does a failure with `reason` (the `fails`th at its exit) leave a retry with more unroll pending? Then it is not a "repeat" (the second identical
/// unchangeable abort that blacklists the exit): the escalation gets its attempts, bounded by `sbump2` failed attempts and by `MAX_SIDE_FAILS`.
pub fn sbump2_pending(sbump2: u32, reason: &str, fails: u32) -> bool {
    sbump2 != 0
        && matches!(reason, "SideShort" | "Recursion" | "Depth")
        && fails <= sbump2
        && !mutants::active("sbump2_never")
}

/// H3-A: bit of an exit counter that marks a blacklisted exit: the frame-materialising stub's periodic report test masks it in
/// (`asm::Asm::mat_stub`), so a `Black` exit is never diverted to the handler again.
pub const EXIT_BLACK_BIT: u32 = 1 << 30;

/// H3-A: an exit counter without the [`EXIT_BLACK_BIT`] flag.
#[inline]
pub fn exit_count(c: u32) -> u32 {
    c & !EXIT_BLACK_BIT
}

/// H3-A: blacklists exit `k` of `t` (no side trace will ever be attached) and silences its periodic handler report.
fn black_exit(exit_st: &mut [SideSt], exits: &[Cell<u32>], k: usize) {
    exit_st[k] = SideSt::Black;
    if !mutants::active("black_exit_report") {
        exits[k].set(exits[k].get() | EXIT_BLACK_BIT);
    }
}

/// H3-A: is exit `k` of trace `id` blacklisted? (statistics of the exit handler)
pub fn exit_is_black(st: &mut State, id: TrId, k: usize) -> bool {
    matches!(
        d_of(st).tr.slot(id),
        Some(Slot { body: Body::Trace(t), .. }) if t.exit_st.get(k) == Some(&SideSt::Black)
    )
}

fn note_black(d: &mut JitData, tp: &TrProto, i: usize, p: Penalty) {
    if p == Penalty::Black {
        d.tr.stats.blacklisted += 1;
        if tp.is_cent() && tp.head(i).pc == 0 && !mutants::active("centry_black_keeps_entering") {
            // BUNDLE-J (`centry`): a C-entered function root that will never have a trace: calls from C stay in the interpreter (each entry costs more than it saves)
            tp.cent_off.set(true);
        }
        vlog(d, || {
            format!(
                "--- head pc {} of proto:{} blacklisted",
                tp.head(i).pc,
                tp.line
            )
        });
    }
}

/// Blacklists head `i` of `pr` the way a failing recording does: a trace of the head is flushed first, the head goes
/// `Black`, and (with `rule`) the nest rule of TR19b(a) runs (tests; the pipeline reaches the same code through its penalty
/// decisions). A head that is being recorded is left alone.
#[doc(hidden)]
pub fn blacklist_head(st: &mut State, pr: ProtoRef, i: usize, rule: bool) {
    let d = d_of(st);
    let Some(tp) = tr_of(d, pr.0) else {
        return;
    };
    match tp.head(i).state.get() {
        HeadState::Recording => return,
        HeadState::Traced => {
            if let Some(id) = tp.head(i).trace.get() {
                let r = flush_or_defer(d, id, FlushWhy::Nest);
                if r > 0 {
                    jit_hooks::uncharge_code(st, r);
                }
            }
        }
        _ => tp.blacklist(i),
    }
    d_of(st).tr.stats.blacklisted += 1;
    if rule {
        nest_rule(st, tp, i);
    }
}

/// F5: head `i` of `tp` went `Black`: applies the nest rule of TR19b(a) (flush the nest's traces, every head `Black`,
/// the nest goes to J4). Needs J4 (`RUSTYNAIL_JIT_T15`) and the rule enabled (`-nestrule` turns it off).
fn nest_rule(st: &mut State, tp: &TrProto, i: usize) {
    let d = d_of(st);
    if d.t15.mode == crate::t15::runtime::T15Mode::Off
        || !d.tr.cfg.opts.nestrule
        || mutants::active("nest_rule_skip")
    {
        return;
    }
    let ids = tp.nest_rule_traces(i);
    if ids.is_empty() {
        return;
    }
    // X5 restriction (docs/JIT_TRACE_REF.md "F5 decisions"): an inner trace that inlines calls is kept (closures: the
    // inner loop's trace is worth more than a J4 region that is usually not generated for a loop with calls)
    if !mutants::active("nest_rule_inlined")
        && ids.iter().any(|id| {
            matches!(d.tr.slot(*id), Some(Slot { body: Body::Trace(t), .. }) if !t.deps.is_empty())
                || (d.tr.cfg.limits.nestkeep & 1 != 0
                    && !mutants::active("nestkeep_roots_only")
                    && family_inlines_calls(&d.tr, *id))
        })
    {
        d.tr.stats.nest_rule_kept += 1;
        return;
    }
    d.tr.stats.nest_rule += 1;
    let mut refund = 0;
    for id in ids {
        refund += flush_or_defer(d, id, FlushWhy::Nest);
    }
    tp.nest_to_black(i);
    vlog(d, || {
        format!(
            "--- nest rule: outer head pc {} of proto:{} is black, the nest goes to J4",
            tp.head(i).pc,
            tp.line
        )
    });
    if refund > 0 {
        jit_hooks::uncharge_code(st, refund);
    }
}

/// Section 153E (`nestkeep` bit 0): does a side trace attached (at any depth) to the trace `id` inline calls (record a dependency on a callee)?
fn family_inlines_calls(tr: &TrState, id: TrId) -> bool {
    let mut work = vec![id];
    let mut seen = 0;
    while let Some(i) = work.pop() {
        seen += 1;
        if seen > 256 {
            return false;
        }
        if let Some(Slot {
            body: Body::Trace(t),
            ..
        }) = tr.slot(i)
        {
            if !t.deps.is_empty() {
                return true;
            }
            work.extend(t.kids.iter().copied());
        }
    }
    false
}

/// Is the recording `id` still valid, i.e. neither stale nor flagged by a freed dependency (TR32)?
pub fn rec_aborted(st: &mut State, id: TrId) -> bool {
    match d_of(st).tr.slot(id) {
        Some(Slot {
            body: Body::Rec(r), ..
        }) => r.dep_freed,
        _ => true,
    }
}

fn rec_aborted_flag(d: &JitData, id: TrId) -> bool {
    matches!(d.tr.slot(id), Some(Slot { body: Body::Rec(r), .. }) if r.dep_freed)
}

/// Registers the DepFreed hook of this state (the recorder's flag setter).
pub fn set_dep_freed_hook(st: &mut State, f: Option<DepFreedFn>) {
    d_of(st).tr.dep_hook = f;
}

/// Registers the recorder entry for this state (overrides the process-wide one; tests).
pub fn set_starter(st: &mut State, f: Option<StartFn>) {
    d_of(st).tr.starter = f;
}

/// Allocates the exit counters of recording `id` (`n` words, address-stable) so that the assembler can embed their
/// addresses before the code exists; they move into the trace at [`install`].
pub fn alloc_exit_counters(st: &mut State, id: TrId, n: usize) -> Option<*const Cell<u32>> {
    match d_of(st).tr.slot_mut(id) {
        Some(Slot {
            body: Body::Rec(r), ..
        }) => {
            if let Some(b) = &r.exits {
                // a second call must not drop the first box (its address may be embedded in code already)
                return (b.len() == n).then_some(b.as_ptr());
            }
            let b: Box<[Cell<u32>]> = vec![Cell::new(0); n].into_boxed_slice();
            let p = b.as_ptr();
            r.exits = Some(b);
            Some(p)
        }
        _ => None,
    }
}

/// F2a: allocates the exit cells of recording `id` (`n` words, address-stable), initialised to the tier-1 landing
/// addresses `init[k]` (TR8: the stubs of the trace jump through them). They move into the trace at [`install`].
pub fn alloc_exit_cells(st: &mut State, id: TrId, init: Vec<usize>) -> Option<*const Cell<usize>> {
    match d_of(st).tr.slot_mut(id) {
        Some(Slot {
            body: Body::Rec(r), ..
        }) => {
            if let Some(b) = &r.cells {
                return (b.len() == init.len()).then_some(b.as_ptr());
            }
            let mut b = Vec::with_capacity(init.len());
            for &a in &init {
                b.push(Cell::new(a));
            }
            let b: Box<[Cell<usize>]> = b.into_boxed_slice();
            let p = b.as_ptr();
            r.cells = Some(b);
            r.cells_init = init;
            Some(p)
        }
        _ => None,
    }
}

/// Section 52 (`resink`): allocates the replay cells of recording `id` (`n` words, zero, address-stable); they move into the trace at [`install`].
pub fn alloc_exit_rcells(st: &mut State, id: TrId, n: usize) -> Option<*const Cell<usize>> {
    match d_of(st).tr.slot_mut(id) {
        Some(Slot {
            body: Body::Rec(r), ..
        }) => {
            if let Some(b) = &r.rcells {
                return (b.len() == n).then_some(b.as_ptr());
            }
            let b: Box<[Cell<usize>]> = vec![Cell::new(0); n].into_boxed_slice();
            let p = b.as_ptr();
            r.rcells = Some(b);
            Some(p)
        }
        _ => None,
    }
}

/// Section 52 (`resink`): the replay cell of exit `k` of trace `id` (`None`: no such trace or no replay cells).
pub fn rcell_of(st: &mut State, id: TrId, k: usize) -> Option<usize> {
    match d_of(st).tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => t.rcells.get(k).map(Cell::get),
        _ => None,
    }
}

/// Section 52 (`resink`): the side trace `id` was just installed: its parent's exit enters it without materialising the exit's sunk tables (`on`), or
/// as before.
pub fn set_rcell(st: &mut State, id: TrId, on: bool) {
    let d = d_of(st);
    let (link, entry) = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => match t.side {
            Some(sl) if !sl.prelude => (sl, t.entry),
            _ => return,
        },
        _ => return,
    };
    if let Some(Slot {
        body: Body::Trace(p),
        ..
    }) = d.tr.slot(link.parent)
    {
        if let Some(rc) = p.rcells.get(link.exit as usize) {
            rc.set(if on { entry } else { 0 });
            if on {
                d.tr.stats.resink_sides += 1;
            }
        }
    }
}

/// TR32: the recorder inlined a call to the prototype `callee`: register the edge against the recording `id` *now*
/// (not at install). A stale `id` is ignored. Returns whether an edge exists afterwards.
pub fn register_dep(st: &mut State, id: TrId, callee: ProtoRef) -> bool {
    if mutants::active("dep_edge_skip") {
        return false;
    }
    let d = d_of(st);
    let Some(tp) = tr_of(d, callee.0) else {
        return false;
    };
    let Some(sl) = d.tr.slot_mut(id) else {
        return false;
    };
    match &mut sl.body {
        Body::Rec(r) => {
            if !r.deps.contains(&callee.0) {
                r.deps.push(callee.0);
            }
        }
        Body::Trace(t) => {
            if !t.deps.contains(&callee.0) {
                t.deps.push(callee.0);
            }
        }
        Body::Free => return false,
    }
    let mut v = tp.deps.borrow_mut();
    if !v.contains(&id) {
        v.push(id);
    }
    true
}

fn end_rec_common(d: &mut JitData, id: TrId) -> Option<Rec> {
    if d.tr.active == Some(id) {
        d.tr.active = None;
    }
    let sl = d.tr.slot_mut(id)?;
    let Body::Rec(r) = std::mem::replace(&mut sl.body, Body::Free) else {
        return None;
    };
    // drop the edges of the dying recording
    for dep in &r.deps {
        if let Some(tp) = tr_of(d, *dep) {
            tp.deps.borrow_mut().retain(|x| *x != id);
        }
    }
    d.tr.release(id);
    Some(r)
}

/// The recording `id` was aborted by the recorder: frees the id, refunds the buffers and applies the penalty rule
/// (`unchangeable` causes twice in a row blacklist). A stale id is ignored.
pub fn abort_recording(st: &mut State, id: TrId, reason: &'static str, unchangeable: bool) {
    finish_abort(st, id, reason, AbortKind::Abort(unchangeable));
}

/// N3a: a side recording that had executed a `RETF` failed (any reason): the exit is not at fault, it is retried once without `RETF` (so the trace that ends
/// before the `RETURN` is not lost to the longer recording).
pub fn abort_retf(st: &mut State, id: TrId, reason: &'static str) {
    let d = d_of(st);
    let link = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Rec(r), ..
        }) => r.side,
        _ => None,
    };
    if let Some(l) = link {
        if let Some(Slot {
            body: Body::Trace(t),
            ..
        }) = d.tr.slot_mut(l.parent)
        {
            if let Some(f) = t.noretf.get_mut(l.exit as usize) {
                *f = true;
            }
        }
    }
    finish_abort(st, id, reason, AbortKind::Drop);
}

/// Section 130V: the v2 recorder fell back (a form it does not cover): no penalty; a root records again at its next back-edge (with the old
/// recorder: `v2::refuse` marked the head), a side exit counts again.
pub fn abort_v2(st: &mut State, id: TrId) {
    finish_abort(st, id, "V2Nyi", AbortKind::V2);
}

/// Like [`abort_recording`] for an `Unstable` re-record (no penalty, `rerec += 1`, the next back-edge records again).
pub fn abort_unstable(st: &mut State, id: TrId) {
    finish_abort(st, id, "Unstable", AbortKind::Unstable);
}

/// The compile of the recording was refused for a transient reason (code cap, memory limit).
pub fn abort_transient(st: &mut State, id: TrId, reason: &'static str) {
    finish_abort(st, id, reason, AbortKind::Transient);
}

/// Section 38 (`deepprobe`): the root recording `id` closed with a recorded path of `len` bytecodes. When its head is a deep site still choosing its
/// iteration ([`TrProto::deep_probe`]) the recording is dropped here (no penalty, the head records again at its next back-edge) and true is returned;
/// false: compile it.
pub fn deep_probe_drop(st: &mut State, id: TrId, len: u32) -> bool {
    let d = d_of(st);
    let probes = d.tr.cfg.limits.deepprobe;
    if probes == 0 || d.tr.cfg.limits.deep == 0 {
        return false;
    }
    let Some(Slot {
        body: Body::Rec(r), ..
    }) = d.tr.slot(id)
    else {
        return false;
    };
    if r.side.is_some() {
        return false;
    }
    let (root, head) = (r.root, r.head);
    let Some(tp) = tr_of(d, root).filter(|_| root != 0) else {
        return false;
    };
    if !tp.head_deep(head) || !tp.deep_probe(head, len, probes) {
        return false;
    }
    d.tr.stats.deep_probes += 1;
    vlog(d, || {
        format!(
            "--- deepprobe: proto:{} pc {} path {len} dropped (longest probe {}, closed {})",
            tp.line,
            tp.head(head).pc,
            tp.heads[head].deep_best.get(),
            tp.heads[head].deep_n.get()
        )
    });
    finish_abort(st, id, "DeepProbe", AbortKind::Probe);
    true
}

/// How a dying recording treats its head.
#[derive(Clone, Copy)]
enum AbortKind {
    /// Recorder abort (`unchangeable` cause).
    Abort(bool),
    /// `Unstable` re-record.
    Unstable,
    /// Transient refusal.
    Transient,
    /// Q3: identical to the generation flushed last.
    Identical,
    /// Not the head's fault (DepFreed, abandoned, traces off): no penalty.
    Drop,
    /// Section 38: a deep site's probe (or short try) closed and was dropped: no penalty, the next back-edge records again.
    Probe,
    /// Section 59: a root recording completed its head's avoided path: no penalty, the next back-edge records again.
    Reroot,
    /// Section 130V: the v2 recorder fell back: no penalty, the next back-edge records again (with the old recorder).
    V2,
}

fn finish_abort(st: &mut State, id: TrId, reason: &'static str, kind: AbortKind) {
    let d = d_of(st);
    let Some(r) = end_rec_common(d, id) else {
        return;
    };
    jit_hooks::uncharge_code(st, r.charged);
    let d = d_of(st);
    if let Some(link) = r.side {
        *d.tr.stats.side_aborted.entry(reason).or_insert(0) += 1;
        if d.tr.cfg.verbose >= 1 {
            let why = (reason == "StartRefused").then(super::diag::take_why);
            let root = match d.tr.slot(link.parent) {
                Some(Slot {
                    body: Body::Trace(p),
                    ..
                }) => Some((p.root, p.head)),
                _ => None,
            };
            if let Some((k, hi)) = root {
                if let Some(tp) = tr_of(d, k) {
                    let (l, pc) = (tp.line, tp.head(hi).pc);
                    d.tr.diag.aborted(k, l, pc, reason, true, why);
                }
            }
        }
        // section 169AC (`doomed` bit 1): the root prototype remembers a side recording that ended `TooLong`
        if reason == "TooLong" && !matches!(kind, AbortKind::Drop | AbortKind::V2) {
            if let Some(Slot {
                body: Body::Trace(p),
                ..
            }) = d.tr.slot(link.parent)
            {
                if let Some(tp) = tr_of(d, p.root).filter(|_| p.root != 0) {
                    tp.sidelong.set(tp.sidelong.get().saturating_add(1));
                }
            }
        }
        // a side recording never touches its head: only the exit it hangs off remembers the failure
        let (fault, unchangeable) = match kind {
            AbortKind::Drop | AbortKind::V2 => (false, false),
            AbortKind::Abort(u) => (true, u),
            _ => (true, false),
        };
        side_failed(d, link, fault, reason, unchangeable);
        if matches!(kind, AbortKind::V2) {
            // (section 130V: the exit reports again at its next pass: the old recorder records it then)
            let hot = d.tr.cfg.hot_exit;
            if let Some(Slot {
                body: Body::Trace(t),
                ..
            }) = d.tr.slot_mut(link.parent)
            {
                if let Some(c) = t.exits.get(link.exit as usize) {
                    c.set(hot.saturating_sub(1) as _);
                }
            }
        }
        vlog(d, || {
            format!(
                "--- side abort exit {} of trace slot {} {reason}",
                link.exit, link.parent.slot
            )
        });
        return;
    }
    *d.tr.stats.aborted.entry(reason).or_insert(0) += 1;
    // the root was freed meanwhile (`on_proto_free` zeroed it: a new descriptor may live at the same address)
    let Some(tp) = tr_of(d, r.root).filter(|_| r.root != 0) else {
        return;
    };
    // section 38: a deep site whose recording aborted stops probing (before `on_deep` below can make a new site of this head)
    if !matches!(kind, AbortKind::Probe | AbortKind::V2) {
        tp.deep_probe_end(r.head);
    }
    // section 169AC (`doomed` bit 0): the prototype remembers a root recording that ended `TooLong`
    if reason == "TooLong" && matches!(kind, AbortKind::Abort(_)) {
        tp.longfail.set(tp.longfail.get().saturating_add(1));
    }
    if reason == "Unroll" {
        // E1: the unroll policy of the prototype (section 34.2)
        let (mode, k) = (d.tr.cfg.limits.recunroll, d.tr.cfg.limits.unrollk);
        if let Some(why) = tp.on_unroll_fail(mode, k) {
            vlog(d, || {
                format!("--- unroll: proto:{} demoted to k = 1 ({why:?})", tp.line)
            });
        }
    }
    let p = match kind {
        AbortKind::Unstable => {
            d.tr.stats.rerec += 1;
            tp.on_rerecord(r.head)
        }
        AbortKind::Abort(u) => {
            // J2-2: a loop recording that hit the recursion / depth limit gets one deeper re-record
            if d.tr.cfg.limits.deep != 0
                && matches!(reason, "Recursion" | "Depth")
                && !tp.is_rec_head(tp.head(r.head).pc)
                && !mutants::active("deep_never")
                && tp.on_deep(r.head)
            {
                d.tr.stats.deep_sites += 1;
                vlog(d, || {
                    format!(
                        "--- deep site proto:{} pc {} after {reason}",
                        tp.line,
                        tp.head(r.head).pc
                    )
                });
                Penalty::Wait(1)
            } else {
                // section 104.1 (`abpred` bit 3): a leaf sample identical to the previous one (same length, same end) counts twice
                if reason == "FnShort"
                    && (d.tr.cfg.limits.abpred & 8 != 0 || d.tr.cfg.limits.doomed & 4 != 0)
                {
                    let (depth, straight, steps, pc) = super::record::abort_at();
                    let sig =
                        1 | (steps as u64) << 1 | (depth as u64 & 0xff) << 24 | u64::from(pc) << 32;
                    let h = &tp.heads[r.head];
                    let same = h.fnsig.replace(sig) == sig;
                    // (section 169AC: the run of identical signatures that makes the next sample a predicted one)
                    h.fnrep.set(if same {
                        h.fnrep.get().saturating_add(1)
                    } else {
                        0
                    });
                    h.fnstraight.set(straight);
                    if d.tr.cfg.limits.abpred & 8 != 0
                        && same
                        && !mutants::active("abpred_fnsig_ignored")
                    {
                        h.kl.set(h.kl.get().saturating_add(1));
                        d.tr.stats.abpred_fn += 1;
                    }
                }
                let p = tp.on_abort_blf(
                    r.head,
                    reason,
                    u,
                    d.tr.cfg.limits.fnself,
                    d.tr.cfg.limits.blfirst,
                );
                if second_retry_due(d.tr.cfg.limits.second, p == Penalty::Black, u, reason) {
                    if let Some(w) = tp.second_chance(r.head) {
                        d.tr.stats.retried += 1;
                        w
                    } else {
                        p
                    }
                } else if p == Penalty::Black
                    && reason == "FnShort"
                    && d.tr.cfg.limits.fnpromo != 0
                    && tp.is_fn_head(tp.head(r.head).pc)
                    && !tp.recursive.get()
                    && d.tr.stats.fn_promoted < u64::from(d.tr.cfg.limits.fnpromo)
                {
                    // T7 bit 2: a promoted leaf head waits four times as many entries before its first recording
                    let w =
                        d.tr.cfg.limits.fnpromow + if d.tr.cfg.limits.t7 & 4 != 0 { 2 } else { 0 };
                    if let Some(w) = tp.promote_fn(r.head, w.min(12)) {
                        d.tr.stats.fn_promoted += 1;
                        vlog(d, || {
                            format!("--- fnpromo: function head pc {} of proto:{} (code {}) becomes a generic function root", tp.head(r.head).pc, tp.line, tp.pcs.len())
                        });
                        w
                    } else {
                        p
                    }
                } else if p == Penalty::Black && reason == "InnerLoop" {
                    if let Some(w) = tp.inner_chance(r.head, d.tr.cfg.limits.innerretry) {
                        d.tr.stats.inner_retried += 1;
                        vlog(d, || {
                            format!(
                                "--- innerretry: head pc {} of proto:{} gets round {}",
                                tp.head(r.head).pc,
                                tp.line,
                                tp.heads[r.head].inner_n.get()
                            )
                        });
                        w
                    } else {
                        p
                    }
                } else {
                    p
                }
            }
        }
        AbortKind::Transient => {
            d.tr.stats.refused += 1;
            tp.on_transient(r.head)
        }
        AbortKind::Identical => {
            tp.on_identical_poly(r.head, d.tr.cfg.limits.polyhead, d.tr.cfg.hot_loop)
        }
        AbortKind::Drop => {
            tp.on_dropped(r.head);
            Penalty::Wait(tp.hot)
        }
        AbortKind::Probe => {
            tp.on_deep_probe(r.head);
            Penalty::Wait(1)
        }
        AbortKind::Reroot => {
            tp.heads[r.head].trace.set(None);
            tp.to_warm_keep(r.head, 1);
            Penalty::Wait(1)
        }
        AbortKind::V2 => {
            tp.to_warm_keep(r.head, 1);
            Penalty::Wait(1)
        }
    };
    note_black(d, tp, r.head, p);
    if d.tr.cfg.verbose >= 1 {
        let why = (reason == "StartRefused").then(super::diag::take_why);
        let (l, pc) = (tp.line, tp.head(r.head).pc);
        d.tr.diag.aborted(r.root, l, pc, reason, false, why);
        if p == Penalty::Black {
            let n = d.tr.stats.started;
            d.tr.diag.blacklisted(r.root, l, pc, n, reason);
        }
    }
    if p == Penalty::Black {
        nest_rule(st, tp, r.head);
    }
    let d = d_of(st);
    vlog(d, || {
        format!(
            "--- abort {}:{} pc {} {reason} ({p:?})",
            "proto",
            tp.line,
            tp.head(r.head).pc
        )
    });
}

// ---- install ----------------------------------------------------------------------------------------------

/// What the pipeline driver hands over to be installed (the machine code is position independent).
pub struct TraceInstall {
    /// The code block's contents.
    pub code: Vec<u8>,
    /// Offset of the trace entry in `code`.
    pub entry_off: usize,
    /// P-M3: offset of the inner entry (native entries), 0 if the trace has none.
    pub inner_off: usize,
    /// A2: offset of the guard-free second entry (see `asm::Asm::entry2`), 0 if none, and the interned signature of the guards it skips.
    pub e2_off: usize,
    /// G1: offset of the second entry past its room checks, 0 if none.
    pub e2n_off: usize,
    /// Section 201BJ (`nfroot`): offset of the second inner entry (see `HeadData::rec_inner2_code`), 0 if none, and the interned requirement list of the type
    /// checks it leaves out.
    pub i2_off: usize,
    /// See `i2_off`.
    pub i2_sig: u32,
    /// See `e2_off`.
    pub e2_sig: u32,
    /// R1: offset of the third entry (see `asm::Asm::entry3`), 0 if none, and the interned [`exit::CarryInfo`] of the run's values there.
    pub e3_off: usize,
    /// See `e3_off`.
    pub e3_sig: u32,
    /// R1: offset of the carry entry of a side trace compiled for register-carried entry (see `asm::Asm::entry_c`), 0 if none.
    pub ce_off: usize,
    /// P-M3: the trace ends with a native return.
    pub rec_ret: bool,
    /// Section 89.1 (`lzretf`): the exits whose side recordings must not pop their root frame (the region-root tests of lazy `RETF`s).
    pub noretf_exits: Vec<u32>,
    /// T4 (`t4` bit 0, docs/JIT_TRACE.md section 46): the guards of the native return run at the end of the trace and fail through this snapshot
    /// (the placeholder guard's, in front of the `RETURN`); `None` when they sit in front of the first charge.
    pub ret_late_snap: Option<u32>,
    /// `RUSTYNAIL_JIT_DUMP` text (IR and so on); written to `trace-<n>.txt` when a dump directory is set.
    pub text: Option<String>,
    /// Q3: [`shape_hash`] of the normalised IR / register allocation text (identifies a repeated compile).
    pub hash: u64,
    /// BUNDLE-J: number of IR instructions of the trace (the `centry` weight rule).
    pub weight: u32,
    /// E1: the trace ends with an unrolled native self-call (`RecCall::ninl != 0`).
    pub unrolled: bool,
    /// E2: the trace folded a `GETUPVAL` of the family's self upvalue (`TraceIr::idfold`).
    pub idfold: bool,
    /// E5: the trace folded a method `SELF` of the family.
    pub midfold: bool,
    /// E6 (`dlink`): offset of the link entry of a side trace (see `asm::Asm::entry_dl`), 0 if none. Section 50: with `ce_off != 0` it is a carry link entry
    /// (`slink`), which joins the carry entry.
    pub dl_off: usize,
    /// Section 50 (`slink`): the carried loads of the side trace are for its carry link only (`TraceIr::carry_link`): the exit's carry cell is not set.
    pub carry_link: bool,
    /// Section 107 (`headadapt`): the loop-head variants the code carries (`None`: it has none).
    pub hsel: Option<HeadSelInstall>,
}

/// Section 107 (`headadapt`): where the selector of a looping root's variants is, as offsets in the code: the `rel32` field of the `jmp` in front of the loop
/// head (`pos`) and its end (`end`, the base of the displacement), and the heads of the variants (index 0 the original) with their offsets inside their lines.
#[derive(Clone, Debug)]
pub struct HeadSelInstall {
    /// Offset of the `rel32` field.
    pub pos: usize,
    /// Offset of the end of the `jmp`.
    pub end: usize,
    /// Offsets of the variants' heads, the original first.
    pub heads: Vec<usize>,
    /// Their offsets inside their 64-byte lines.
    pub offs: Vec<u8>,
}

/// Why [`install`] did not install.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallError {
    /// `id` is stale or not a recording.
    Stale,
    /// A dependency prototype was freed during the recording (TR32); the recording was aborted.
    DepFreed,
    /// Transient refusal (memory limit / code cap / trace limit); the recording was aborted with a transient penalty.
    Refused,
    /// Permanent failure (the code could not be placed); the recording was aborted.
    Failed,
    /// Traces are off (mode `off` or the compiler disabled); the recording was aborted without penalty.
    Off,
}

/// FNV-1a of the normalised shape text of a compile (IR + register allocation); never 0.
pub fn shape_hash(shape: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in shape.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h | 1
}

/// Section 136X.3: the shape hash of a trace whose compile did not make it (no flushed generation of its head then), from the data kept with it
/// (0: none kept). MUTANT `lazyhash_late_zero`: the late hash is never made (a re-record identical to it is installed again).
fn late_hash(t: &Trace) -> u64 {
    if mutants::active("lazyhash_late_zero") {
        return 0;
    }
    t.xmeta
        .as_ref()
        .and_then(|m| m.snaps.data())
        .map_or(0, |td| shape_hash_ir(&td.ir, &td.al))
}

/// Section 136X.3: the flushed generation's hash of the head recording `id` is for (0: none).
pub fn flushed_hash_of(st: &mut State, id: TrId) -> u64 {
    let d = d_of(st);
    let (root, head) = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Rec(r), ..
        }) => (r.root, r.head),
        _ => return 0,
    };
    tr_of(d, root).map_or(0, |tp| {
        if head < tp.heads().len() {
            tp.head(head).flushed_hash.get()
        } else {
            0
        }
    })
}

/// P-G: the shape hash of a compile computed from the IR and the register allocation themselves (the same data the
/// `print::dump` / `ra::dump` text of Q3 shows: instructions, constants, snapshots and their entries, locations, moves),
/// without formatting the text (which cost about as much as the rest of the pipeline on a short trace). Equal shapes hash
/// equal; never 0.
pub fn shape_hash_ir(ir: &super::ir::TraceIr, al: &super::ra::Allocation) -> u64 {
    // Section 49 (`FXHASH`): the FxHash word mix (one multiply per word). The value is only compared with hashes of the same process (`Q3`), never
    // stored or printed. (Section 137K: the FNV walk it replaced is deleted.)
    shape_hash_fast(ir, al)
}

/// Section 135C.2: [`shape_hash_ir`] as one FxHash word mix per packed record (the same facts as the FNV walk it replaced, deleted in section 137K: per instruction the op, type,
/// flags, operands, `aux`, the allocation's destination, operand locations, stores, reloads and fusion; the constants, the loop marker, the snapshots
/// with their entries, the exit locations, the back-edge and entry moves), without the `Hash` trait's call per field (a mix per byte-sized field and a
/// length per slice: 11.8 k instructions per `dot` trace). Only compared with hashes of the same process.
fn shape_hash_fast(ir: &super::ir::TraceIr, al: &super::ra::Allocation) -> u64 {
    use super::ir::KVal;
    use super::ra::Loc;
    const K: u64 = 0x517c_c1b7_2722_0a95;
    #[inline(always)]
    fn mix(h: &mut u64, w: u64) {
        *h = (h.rotate_left(5) ^ w).wrapping_mul(K);
    }
    // a location in 20 bits: kind in the top 4, payload in the low 16
    #[inline(always)]
    fn lw(l: Loc) -> u64 {
        match l {
            Loc::None => 0,
            Loc::Const(r) => 1 << 16 | u64::from(r),
            Loc::G(n) => 2 << 16 | u64::from(n),
            Loc::X(n) => 3 << 16 | u64::from(n),
            Loc::Spill(s) => 4 << 16 | u64::from(s),
        }
    }
    let mut h = 0u64;
    mix(&mut h, ir.ins.len() as u64);
    for (i, ins) in ir.ins.iter().enumerate() {
        let ia = &al.ins[i];
        mix(
            &mut h,
            ins.op as u64
                | (ins.t as u64) << 8
                | u64::from(ins.flags) << 16
                | u64::from(ins.a) << 24
                | u64::from(ins.b) << 40,
        );
        let extra = ia.has_stores() || ia.has_pre() || ia.has_post();
        // `TOp::Fload` `aux` carries compile-time `tabsep` table identity (no codegen effect): exclude from identical-trace shape hash.
        let aux = if ins.op == super::ir::TOp::Fload {
            0
        } else {
            ins.aux
        };
        mix(
            &mut h,
            u64::from(aux)
                | lw(ia.dst) << 32
                | u64::from(al.fused[i]) << 52
                | u64::from(extra) << 53,
        );
        mix(
            &mut h,
            lw(ia.ops[0]) | lw(ia.ops[1]) << 20 | lw(ia.ops[2]) << 40,
        );
        if extra {
            mix(
                &mut h,
                u64::from(ia.nst) | u64::from(ia.npre) << 16 | u64::from(ia.npost) << 32,
            );
            for &s in al.stores(i) {
                mix(&mut h, u64::from(s));
            }
            for r in al.pre(i).iter().chain(al.post(i)) {
                mix(&mut h, lw(r.reg) | u64::from(r.slot) << 20);
            }
        }
    }
    mix(&mut h, ir.k.len() as u64);
    for k in &ir.k {
        match *k {
            KVal::Int(v) => {
                mix(&mut h, 1);
                mix(&mut h, v as u64);
            }
            KVal::Num(v) => {
                mix(&mut h, 2);
                mix(&mut h, v);
            }
            KVal::Pri(t) => mix(&mut h, 3 | (t as u64) << 8),
            KVal::Ptr(a, p) => {
                mix(&mut h, 4 | (p as u64) << 8);
                mix(&mut h, a);
            }
        }
    }
    mix(&mut h, ir.loop_at.map_or(0, |r| u64::from(r) + 1));
    mix(&mut h, ir.snaps.len() as u64);
    for sn in &ir.snaps {
        let (st, n) = sn.map;
        mix(
            &mut h,
            u64::from(sn.pc) | u64::from(sn.frame) << 32 | u64::from(n) << 40,
        );
        mix(&mut h, sn.refund as u32 as u64);
        for e in &ir.snapmap[st as usize..st as usize + usize::from(n)] {
            mix(
                &mut h,
                u64::from(e.slot) | u64::from(e.r) << 16 | u64::from(e.flags) << 32,
            );
        }
    }
    mix(&mut h, al.backedge_after as u64);
    let locs = al.snap_locs.flat();
    mix(&mut h, locs.len() as u64);
    for c in locs.chunks(3) {
        let mut w = 0u64;
        for (j, &l) in c.iter().enumerate() {
            w |= lw(l) << (20 * j);
        }
        mix(&mut h, w);
    }
    mix(
        &mut h,
        (al.entry_seq.len() as u64) | (al.backedge_seq.len() as u64) << 32,
    );
    for m in al.entry_seq.iter().chain(&al.backedge_seq) {
        mix(&mut h, lw(m.dst) | lw(m.src) << 20);
    }
    h | 1
}

fn trace_meta_bytes(exits: usize, deps: usize) -> usize {
    std::mem::size_of::<Trace>() + exits * 4 + deps * std::mem::size_of::<usize>()
}

/// Installs the compiled trace of recording `id`: places the code (charged, refunded on flush), turns the slot into a
/// trace, marks the head `Traced` and points `cell[H]` at the entry (or the `+tracemove` stub).
/// E6 (`dlink`, docs/JIT_TRACE.md section 36.3): re-points the branches of trace `parent` to exit `k` at `target` (the link entry of the side trace being
/// installed): the patchable `nop` of the exit's deferred stub becomes `jmp target`, every `jmp` / `jcc rel32` of the parent that branches to the `nop` or to
/// the stub assembled behind it branches to `target`. Only an exit the parent's assembly marked as linkable (`DeferInfo::dl_ok`: a frameless inline stub that
/// continues through its cell, no frames, sunk tables, `top`, pre-roll or chain counting, not an entry check) whose stub could be deferred. Returns the
/// patched addresses with their previous bytes (empty: nothing patched).
fn dlink_attach(d: &mut JitData, parent: TrId, k: usize, target: usize) -> Vec<(usize, Vec<u8>)> {
    let mut plan: Vec<(usize, Vec<u8>)> = Vec::new();
    {
        let Some(Slot {
            body: Body::Trace(p),
            ..
        }) = d.tr.slot(parent)
        else {
            return Vec::new();
        };
        let Some(df) = p.xmeta.as_ref().and_then(|m| m.defer.as_deref()) else {
            return Vec::new();
        };
        let at = df.patch_at.get(k).copied().unwrap_or(0);
        if at == 0
            || !df.dl_ok.get(k).is_some_and(std::cell::Cell::get)
            || df.failed.get(k).is_none_or(|f| f.get())
        {
            return Vec::new();
        }
        let rel = |end: usize| i32::try_from((target as i64).wrapping_sub(end as i64)).ok();
        let Some(r) = rel(at + super::asm::DEFER_PATCH_LEN) else {
            return Vec::new();
        };
        let mut j = vec![0xE9u8, 0, 0, 0, 0];
        j[1..].copy_from_slice(&r.to_le_bytes());
        plan.push((at, j));
        for &(pos, end) in df.sites.get(k).map_or(&[][..], |v| v.as_slice()) {
            let Some(r) = rel(end) else {
                return Vec::new();
            };
            plan.push((pos, r.to_le_bytes().to_vec()));
        }
    }
    // SAFETY: every address is inside the parent's live block (its `DeferInfo`); the code there is readable (RX).
    let saved: Vec<(usize, Vec<u8>)> = plan
        .iter()
        .map(|(a, b)| {
            (
                *a,
                unsafe { std::slice::from_raw_parts(*a as *const u8, b.len()) }.to_vec(),
            )
        })
        .collect();
    let patches: Vec<(usize, &[u8])> = plan.iter().map(|(a, b)| (*a, b.as_slice())).collect();
    // SAFETY: as above; the install runs from the recorder (no trace code is running: a trace never calls Lua code, TR1).
    if unsafe { d.arena.patch(&patches) }.is_err() {
        return Vec::new();
    }
    saved
}

/// E6 (`dlink`): the parent's exit a side trace `id` (a recording) would be attached to, when that exit can take a direct link: its snapshot (the link entry
/// stores its map), else `None` (prelude, frameful exit, an exit its parent's assembly did not mark linkable, a parent without the budget in `BUDGET_GPR`).
///
/// Section 115C: a reference to the parent's snapshot (it was cloned per compile); valid while the parent trace is installed, which nothing
/// in the pipeline step that reads it changes.
pub fn dlink_source<'a>(st: &mut State, id: TrId) -> Option<&'a super::exit::ExitSnap> {
    let d = d_of(st);
    if d.tr.cfg.limits.dlink & 1 == 0 && d.tr.cfg.limits.slink & 2 == 0 {
        return None;
    }
    let sl = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Rec(r), ..
        }) => r.side?,
        _ => return None,
    };
    if sl.prelude {
        return None;
    }
    let Some(Slot {
        body: Body::Trace(p),
        ..
    }) = d.tr.slot(sl.parent)
    else {
        return None;
    };
    let m = p.xmeta.as_ref()?;
    let df = m.defer.as_deref()?;
    let k = sl.exit as usize;
    // (section 50, `slink` bit 1: the same plain link for an exit of a trace that is not lazy-aware)
    let lz_ok = m.lazy && d.tr.cfg.limits.dlink & 1 != 0;
    let sl_ok =
        !m.lazy && d.tr.cfg.limits.slink & 2 != 0 && slink_exit_ok(d.tr.cfg.limits.slink, m, k);
    if !(lz_ok || sl_ok)
        || m.vb != super::ra::Loc::G(super::ra::BUDGET_GPR)
        || !df.dl_ok.get(k).is_some_and(std::cell::Cell::get)
        || df.patch_at.get(k).copied().unwrap_or(0) == 0
    {
        return None;
    }
    let es = m.snaps.get(k)?;
    if !(es.frames.is_empty() || es.frame_side_ok())
        || !es.sunk.is_empty()
        || es.top.is_some()
        || !es.usable
        || es.seg_pops != 0
        || !es.root_code.is_null()
    {
        return None;
    }
    Some(es)
}

/// Section 50 (`slink`): the parent's exit a side trace `id` (a recording) with carried loads would be attached to, when that exit can take a carry link: its
/// snapshot (the link entry stores what the side trace does not carry), else `None`.
///
/// Section 115C: a reference, as [`dlink_source`].
pub fn slink_source<'a>(st: &mut State, id: TrId) -> Option<&'a super::exit::ExitSnap> {
    let d = d_of(st);
    let sl = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Rec(r), ..
        }) => r.side?,
        _ => return None,
    };
    if sl.prelude {
        return None;
    }
    let Some(Slot {
        body: Body::Trace(p),
        ..
    }) = d.tr.slot(sl.parent)
    else {
        return None;
    };
    let m = p.xmeta.as_ref()?;
    let k = sl.exit as usize;
    if !slink_exit_ok(d.tr.cfg.limits.slink, m, k) {
        return None;
    }
    let es = m.snaps.get(k)?;
    if !(es.frames.is_empty() || es.frame_side_ok())
        || !es.sunk.is_empty()
        || es.top.is_some()
        || !es.usable
        || es.seg_pops != 0
        || !es.root_code.is_null()
    {
        return None;
    }
    Some(es)
}

/// Section 50 (`slink`): the exit counter of the parent's exit a side trace `id` (a recording) is attached to and the increment of its stub, when the parent is
/// not lazy-aware (E6's links of lazy-aware families do not count); `None` otherwise.
pub fn slink_count(st: &mut State, id: TrId) -> Option<(u64, i32)> {
    let d = d_of(st);
    let sl = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Rec(r), ..
        }) => r.side?,
        _ => return None,
    };
    let Some(Slot {
        body: Body::Trace(p),
        ..
    }) = d.tr.slot(sl.parent)
    else {
        return None;
    };
    if p.xmeta.as_ref()?.lazy {
        return None;
    }
    let k = sl.exit as usize;
    let ctr = p.exits.get(k)? as *const std::cell::Cell<u32> as u64;
    Some((
        ctr,
        if p.dbl.get(k).copied().unwrap_or(false) {
            2
        } else {
            1
        },
    ))
}

/// For a non-lazy pre-roll exit, returns the parent trace's generic-stub address
/// (`patch_at + DEFER_PATCH_LEN`) so `entry_dl` diverts every `INEFF_EXITS`-th exit to
/// `pre_exit_check` identically to `inline_stub`.
pub fn slink_pre_divert(st: &mut State, id: TrId) -> Option<u64> {
    let d = d_of(st);
    let sl = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Rec(r), ..
        }) => r.side?,
        _ => return None,
    };
    let Some(Slot {
        body: Body::Trace(p),
        ..
    }) = d.tr.slot(sl.parent)
    else {
        return None;
    };
    let m = p.xmeta.as_ref()?;
    if m.lazy {
        return None;
    }
    let k = sl.exit as usize;
    if !m.exits.get(k)?.pre {
        return None;
    }
    let at = m.defer.as_deref()?.patch_at.get(k).copied().unwrap_or(0);
    if at == 0 {
        return None;
    }
    Some((at + super::asm::DEFER_PATCH_LEN) as u64)
}

/// Section 192BA: the creation number, head line and head pc of the recording `id` (the cost log and the manifest; knobs builds only).
#[cfg(feature = "jit-knobs")]
pub(crate) fn rec_desc(st: &mut State, id: TrId) -> Option<(u32, i32, u32)> {
    let d = d_of(st);
    let Some(Slot {
        body: Body::Rec(r), ..
    }) = d.tr.slot(id)
    else {
        return None;
    };
    let (no, root, head) = (r.no, r.root, r.head);
    let (line, pc) = tr_of(d, root).map_or((0, 0), |tp| (tp.line, tp.head(head).pc));
    Some((no, line, pc))
}

/// Section 218CA: the head (`line`, `pc`) of the family root of the trace `id` (the key of a side start in the formation log).
#[cfg(feature = "jit-knobs")]
fn formlog_family_head(d: &JitData, id: TrId) -> (i32, u32) {
    let fam = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => t.family,
        _ => return (0, 0),
    };
    match d.tr.slot(fam) {
        Some(Slot {
            body: Body::Trace(f),
            ..
        }) => tr_of(d, f.root).map_or((0, 0), |tp| (tp.line, tp.head(f.head).pc)),
        _ => (0, 0),
    }
}

/// Section 192BA: the creation number of the parent trace of the recording `id` (a side recording).
#[cfg(feature = "jit-knobs")]
fn parent_no(d: &JitData, sl: &SideLink) -> Option<u32> {
    match d.tr.slot(sl.parent) {
        Some(Slot {
            body: Body::Trace(p),
            ..
        }) => Some(p.no),
        _ => None,
    }
}

pub fn install(st: &mut State, id: TrId, ti: TraceInstall) -> Result<TrId, InstallError> {
    let d = d_of(st);
    let (root, head, dep_freed, ndeps, no, nexits, side) = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Rec(r), ..
        }) => (
            r.root,
            r.head,
            r.dep_freed,
            r.deps.len(),
            r.no,
            r.exits.as_ref().map_or(0, |e| e.len()),
            r.side,
        ),
        _ => return Err(InstallError::Stale),
    };
    if d.tr.cfg.mode == TrMode::Off || !d.enabled {
        finish_abort(st, id, "Off", AbortKind::Drop);
        return Err(InstallError::Off);
    }
    if dep_freed {
        finish_abort(st, id, "DepFreed", AbortKind::Drop);
        return Err(InstallError::DepFreed);
    }
    // one more trace than allowed: flush all (global penalty), refuse this one
    if d.tr.live_traces >= d.tr.cfg.limits.maxtrace {
        flush_all(st, FlushWhy::Cap);
        abort_transient(st, id, "TraceLimit");
        return Err(InstallError::Refused);
    }
    // F2a: the parent trace must still exist with this exit free (it was flushed, or the exit got another trace)
    let family = match side {
        Some(sl) => match d.tr.slot(sl.parent) {
            Some(Slot {
                body: Body::Trace(p),
                ..
            }) if p.exit_st.get(sl.exit as usize) == Some(&SideSt::Free)
                && (!sl.prelude
                    || tr_of(d, p.root).is_some_and(|tp| {
                        let h = tp.head(p.head);
                        h.state.get() == HeadState::Traced
                            && h.trace.get() == Some(p.family)
                            && h.pre.get() == 0
                    })) =>
            {
                p.family
            }
            _ => {
                finish_abort(st, id, "ParentGone", AbortKind::Drop);
                return Err(InstallError::Stale);
            }
        },
        None => id,
    };
    // BUNDLE-J (`centry`): a C-entered function root that is too light to repay the entry from C: the prototype stays in the interpreter for calls from C
    // (the trace is installed all the same: flat calls from compiled callers can use it)
    if side.is_none() && d.tr.cfg.limits.centry != 0 {
        if let Some(tp) = tr_of(d, root) {
            if tp.is_cent() {
                vlog(d, || {
                    format!(
                        "centry: root of head {head} has {} IR instructions",
                        ti.weight
                    )
                });
            }
            if tp.is_cent()
                && tp.head(head).pc == 0
                && ti.weight < d.tr.cfg.limits.centrymin
                && !mutants::active("centry_weight_ignored")
            {
                tp.cent_off.set(true);
                d.tr.stats.c_light += 1;
            }
        }
    }
    // Q3: a compile byte-identical to the generation flushed last for this head would fail the same way
    let hash = ti.hash;
    if side.is_none() && !mutants::active("identical_reinstall") {
        let same =
            hash != 0 && tr_of(d, root).is_some_and(|tp| tp.head(head).flushed_hash.get() == hash);
        // C36 (`second` bit 1): the first identical re-record of a head is installed: the flush that preceded it (a hot exit, a burst of entry failures) was no evidence
        // against the code, and blacklisting would leave the loop in tier 1 for good; a second identical compile still blacklists
        let keep = same
            && tr_of(d, root).is_some_and(|tp| {
                let h = tp.head(head);
                let due = ident_keep_due(d.tr.cfg.limits.second, h.ident_kept.get());
                if due {
                    h.ident_kept.set(true);
                }
                due
            });
        if keep {
            d.tr.stats.ident_kept += 1;
            vlog(d, || {
                format!("second: identical re-record of head {head} installed once")
            });
        } else if same {
            finish_abort(st, id, "Identical", AbortKind::Identical);
            return Err(InstallError::Refused);
        }
    }
    let meta = trace_meta_bytes(nexits, ndeps);
    if !jit_hooks::charge_code(st, meta) {
        abort_transient(st, id, "MemLimit");
        return Err(InstallError::Refused);
    }
    let dp = rt::data_ptr(st);
    let placed = match rt::place_code(st, dp, &ti.code, usize::from(super::asm::LINE)) {
        Ok(p) => p,
        Err(e) => {
            jit_hooks::uncharge_code(st, meta);
            let d = d_of(st);
            let capped = d.arena.mapped() + ti.code.len() > d.arena.cap();
            if e == Fail::Retry {
                if capped && d.tr.live_traces > 0 {
                    flush_all(st, FlushWhy::Cap);
                }
                abort_transient(st, id, "CodeCap");
                return Err(InstallError::Refused);
            }
            abort_recording(st, id, "PlaceFailed", true);
            return Err(InstallError::Failed);
        }
    };
    let d = d_of(st);
    let entry = placed.block.addr() + ti.entry_off;
    let block_addr = placed.block.addr();
    d.tr.stats.code_bytes += ti.code.len() as u64;
    #[cfg(feature = "jit-knobs")]
    if super::costlog::on() {
        let (line, pc) = tr_of(d, root).map_or((0, 0), |tp| (tp.line, tp.head(head).pc));
        let parent = side.as_ref().and_then(|sl| parent_no(d, sl));
        super::costlog::on_install(no, line, pc, &ti.code, parent);
    }
    #[cfg(feature = "jit-knobs")]
    super::formlog::installed();
    if d.tr.cfg.verbose >= 1 || super::diag::sampling() {
        if let Some(tp) = tr_of(d, root) {
            let (l, pc) = (tp.line, tp.head(head).pc);
            if side.is_none() {
                d.tr.diag.installed(root, l, pc);
            }
            super::diag::note_range(
                block_addr,
                ti.code.len(),
                super::diag::Owner::Trace(no, root, l, pc),
            );
        }
    }
    // H8: `RUSTYNAIL_JIT_PERFMAP=2` names the block for `perf`
    if d.arena.perf_names() {
        let _ = d
            .arena
            .register_range(block_addr, ti.code.len(), &format!("TRACE-{no}"));
    }
    // debugging aid: `RUSTYNAIL_JIT_DUMP=dir` also writes `dir/code-<no>.bin`, the installed block's bytes (the same range `perf` names `TRACE-<no>`,
    // keyed by the trace number like `trace-<no>.txt`; `trace-<slot>.bin` is overwritten when a slot is reused), and `code-<no>.addr` (block address)
    if let Some(dir) = crate::dump_dir() {
        // SAFETY: the block was just placed and holds `ti.code.len()` bytes of code.
        let bytes = unsafe { std::slice::from_raw_parts(block_addr as *const u8, ti.code.len()) };
        let _ = std::fs::write(format!("{dir}/code-{no}.bin"), bytes);
        let _ = std::fs::write(
            format!("{dir}/code-{no}.addr"),
            format!("{block_addr:x} {entry:x}\n"),
        );
        if let Some(m) = IRMAP.with(|c| c.borrow_mut().take()) {
            let mut t = String::new();
            for (r, off, op, g) in m {
                t.push_str(&format!("{r} {off} {op} {}\n", u8::from(g)));
            }
            let _ = std::fs::write(format!("{dir}/code-{no}.irmap"), t);
        }
    }
    if ti.ret_late_snap.is_some() {
        d.tr.stats.ret_late += 1;
    }
    let t4_start_sides = d.tr.cfg.limits.t4 & 2 != 0;
    let sl = d.tr.slot_mut(id).expect("checked above");
    let Body::Rec(r) = std::mem::replace(&mut sl.body, Body::Free) else {
        unreachable!("checked above")
    };
    let rec_charge = r.charged;
    let exits = r.exits.unwrap_or_default();
    let cells = r.cells.unwrap_or_default();
    let cells_init = r.cells_init;
    let rcells = r.rcells.unwrap_or_default();
    let nex = exits.len();
    sl.body = Body::Trace(Trace {
        root: r.root,
        head: r.head,
        deps: r.deps,
        block: Some(placed.block),
        own: placed.own,
        meta,
        exits,
        hash,
        xmeta: None,
        no,
        entry,
        cells,
        cells_init,
        rcells,
        side,
        family,
        kids: Vec::new(),
        exit_st: vec![SideSt::Free; nex],
        fails: vec![0; nex],
        noretf: (0..nex)
            .map(|k| ti.noretf_exits.contains(&(k as u32)))
            .collect(),
        last: vec![None; nex],
        mark: vec![None; nex],
        nside: 0,
        // T4 (`t4` bit 1): with the guards of the native return at the end (bit 0), the start snapshot is no longer where a call from outside the
        // recursion exits; its exits (the entry guards of the body: the shape of the frame's tables) may get side traces
        no_start_side: ti.rec_ret && !(ti.ret_late_snap.is_some() && t4_start_sides),
        ret_late_snap: ti.ret_late_snap,
        censused: Cell::new(false),
        gk: Vec::new(),
        la: Vec::new(),
        la_sides: 0,
        side_faults: 0,
        side_inner: 0,
        la_any: false,
        defer: vec![0; nex],
        hdefer: vec![0; nex],
        sdefer: vec![0; nex],
        bwait: vec![0; nex],
        abmem: Vec::new(),
        dbl: Vec::new(),
        entry_callee: false,
        entry_tys: Vec::new(),
        hoisted: false,
        dyn_sites: Vec::new(),
        chain_done: vec![0; nex],
        rep_done: vec![0; nex],
        chain_n: 0,
        shape_miss: 0,
        dstubs: Vec::new(),
        dstub_own: 0,
        chain_off: vec![0; nex],
        unrolled: ti.unrolled,
        weight: ti.weight,
        unroll_doom: false,
        idfold: ti.idfold,
        midfold: ti.midfold,
        dl_saved: Vec::new(),
        dj: false,
        hsel: ti.hsel.as_ref().map(|h| HeadSel {
            pos: block_addr + h.pos,
            end: block_addr + h.end,
            heads: h.heads.iter().map(|o| block_addr + o).collect(),
            offs: h.offs.clone(),
            cur: 0,
        }),
        hsel_seen: 0,
        hsel_stale: 0,
        looped: false,
        link_target: None,
    });
    if side.is_none() && d.tr.cfg.limits.headadapt & 0x4000 != 0 {
        // (bit 14: stays are cut as during an experiment, nothing is judged; a measurement of the cost of the cut itself)
        d.set_adapt_budget(true);
        d.tr.adapt_on = true;
    }
    if ti.hsel.is_some() && side.is_none() {
        // (bits 12-13 of `headadapt`: variant + 1 forced for every trace, for measurements; no experiment then)
        let force = (d.tr.cfg.limits.headadapt >> 12) & 3;
        if force != 0 {
            adapt_select(d, id, force as usize);
        } else {
            d.tr.adapt.push(id);
            adapt_refresh(d);
        }
    }
    if ti.midfold {
        if let Some(tp) = tr_of(d, root) {
            tp.midfold_live.set(tp.midfold_live.get() + 1);
        }
        d.tr.stats.midfold_traces += 1;
    }
    if ti.idfold {
        if let Some(tp) = tr_of(d, root) {
            tp.idfold_live.set(tp.idfold_live.get() + 1);
        }
        d.tr.stats.idfold_traces += 1;
    }
    if ti.unrolled {
        d.tr.stats.unroll_installed += 1;
    }
    d.tr.active = None;
    d.tr.live_traces += 1;
    d.tr.epoch += 1;
    let hot_exit = d.tr.cfg.hot_exit;
    if let Some(sl) = side {
        // TR8: the parent's exit continues in the new trace from now on; nothing of the parent's code changes
        d.tr.stats.side_installed += 1;
        if sl.prelude {
            d.tr.stats.side_preludes += 1;
        }
        let mut start_side = false;
        if let Some(Slot {
            body: Body::Trace(p),
            ..
        }) = d.tr.slot_mut(sl.parent)
        {
            p.kids.push(id);
            p.exit_st[sl.exit as usize] = SideSt::Has(id);
            // T4 (`t4` bit 1): a side trace at the start snapshot of a native-return trace with late guards
            start_side = p.ret_late_snap.is_some()
                && p.xmeta.as_ref().is_some_and(|m| {
                    let k = sl.exit as usize;
                    k < m.snaps.len() && m.snaps.head(k).nframes() == 0 && m.snaps.no_slots(k)
                });
            if !sl.prelude {
                // (section 52: `set_rcell` sets it again once the new side trace says it replays)
                if let Some(rc) = p.rcells.get(sl.exit as usize) {
                    rc.set(0);
                }
                if let Some(c) = p.cells.get(sl.exit as usize) {
                    c.set(entry);
                }
                // R1: the carry cell of the exit (behind the exit cells, `Cx::inline_stub`)
                let ns = p.xmeta.as_ref().map_or(0, |m| m.snaps.len());
                if ti.ce_off != 0 && !ti.carry_link && ns != 0 && p.cells.len() == 2 * ns {
                    if let Some(c) = p.cells.get(ns + sl.exit as usize) {
                        c.set(block_addr + ti.ce_off);
                        // the stub of the exit tests its carry cell only when the counter equals the divert value (`Cx::inline_stub`): park it there
                        // (a flush of this side trace clears the cell: the divert then reaches the handler like the one at the hot count)
                        if let Some(x) = p.exits.get(sl.exit as usize) {
                            let hot1 = hot_exit.clamp(1, i32::MAX as u32) - 1;
                            x.set(hot1 | (x.get() & EXIT_BLACK_BIT));
                        }
                    }
                }
            }
        }
        if start_side {
            d.tr.stats.ret_start_sides += 1;
        }
        // E6 (`dlink`, docs/JIT_TRACE.md section 36.3): the parent's branches to the exit (and its patchable `nop`) go to the link entry of the new side trace
        if !sl.prelude
            && ti.dl_off != 0
            && if ti.ce_off == 0 {
                d.tr.cfg.limits.dlink & 1 != 0 || d.tr.cfg.limits.slink & 2 != 0
            } else {
                d.tr.cfg.limits.slink & 3 != 0
            }
        {
            let saved = dlink_attach(d, sl.parent, sl.exit as usize, block_addr + ti.dl_off);
            if !saved.is_empty() {
                d.tr.stats.dlink_attached += 1;
                if let Some(Slot {
                    body: Body::Trace(t),
                    ..
                }) = d.tr.slot_mut(id)
                {
                    t.dl_saved = saved;
                }
            }
        }
        if sl.prelude {
            // the head's dispatch goes through the prelude from now on (checked above)
            if let Some(tp) = tr_of(d, root) {
                let h = tp.head(head);
                h.pre.set(entry);
                h.retarget();
            }
        }
        if let Some(Slot {
            body: Body::Trace(f),
            ..
        }) = d.tr.slot_mut(family)
        {
            f.nside += 1;
        }
        vlog(d, || {
            format!(
                "{no} side{} exit {} of trace slot {} entry {entry:#x} code {}B head proto:{} pc {}",
                if sl.prelude { " (prelude)" } else { "" },
                sl.exit,
                sl.parent.slot,
                ti.code.len(),
                tr_of(d, root).map_or(0, |tp| tp.line),
                tr_of(d, root).map_or(0, |tp| tp.head(head).pc)
            )
        });
    } else {
        d.tr.stats.installed += 1;
    }
    if side.is_none() {
        // F2b: exits that waited for a root trace in this prototype try again (their counters start over)
        let retf_wake = d.tr.cfg.limits.retf & 1 != 0;
        for sl in d.tr.slots.iter_mut() {
            if let Body::Trace(t) = &mut sl.body {
                // (N3a: with `retf` a side trace that popped into a caller waits for a root trace in THAT prototype: any install wakes the waiting exits)
                if t.root == root || retf_wake {
                    for k in 0..t.exit_st.len() {
                        if t.exit_st[k] == SideSt::Wait {
                            t.exit_st[k] = SideSt::Free;
                            t.exits[k].set(0);
                        }
                    }
                }
            }
        }
    }
    if side.is_some() {
        // no head transition: the family's root keeps the head
    } else if let Some(tp) = tr_of(d, root) {
        let h = tp.head(head);
        h.entry.set(entry);
        h.rec_inner.set(if ti.inner_off != 0 {
            block_addr + ti.inner_off
        } else {
            0
        });
        h.rec_inner2_code
            .set(if ti.i2_off != 0 && ti.inner_off != 0 {
                block_addr + ti.i2_off
            } else {
                0
            });
        h.i2_sig_inst.set(ti.i2_sig);
        h.e2_code.set(if ti.e2_off != 0 {
            block_addr + ti.e2_off
        } else {
            0
        });
        h.e2n_code.set(if ti.e2n_off != 0 && ti.e2_off != 0 {
            block_addr + ti.e2n_off
        } else {
            0
        });
        h.e2_sig_inst.set(ti.e2_sig);
        h.e3_code.set(if ti.e3_off != 0 && ti.e2_off != 0 {
            block_addr + ti.e3_off
        } else {
            0
        });
        h.e3_sig_inst.set(ti.e3_sig);
        h.trace.set(Some(id));
        tp.set_state(head, HeadState::Traced);
        if d.live.contains(&root) {
            // N3b: the entries the monitor judged ran tier 1 code that left at once; a trace now runs the loop
            // SAFETY: `root` is in `live` (a registered, not yet freed `JitProto` of this state).
            unsafe { (*(root as *const JitProto)).reset_entry_backoff() };
        }
        vlog(d, || {
            format!(
                "{no} loop proto:{} pc {} entry {entry:#x} code {}B e2 {:#x} inner {:#x} i2 {:#x} rec_ret {} lazy {}",
                tp.line,
                h.pc,
                ti.code.len(),
                ti.e2_off,
                ti.inner_off,
                ti.i2_off,
                ti.rec_ret,
                h.lazy.get()
            )
        });
    }
    if let (Some(dir), Some(text)) = (d.tr.cfg.dump.as_deref(), ti.text.as_deref()) {
        let _ = std::fs::write(
            format!("{dir}/trace-{no}.txt"),
            print::trace_file(no, block_addr, entry, text),
        );
        // the machine code (`objdump -D -b binary -mi386:x86-64 trace-N.bin`; the block starts at `block_addr`)
        let _ = std::fs::write(format!("{dir}/trace-{no}.bin"), &ti.code);
    }
    jit_hooks::uncharge_code(st, rec_charge);
    Ok(id)
}

// ---- section 107: adaptive loop-head placement -----------------------------------------------------------

fn adapt_rdtsc() -> u64 {
    // SAFETY: rdtsc has no preconditions on x86-64.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Section 107: the `entry_ok` counter of the head of the trace `id` (a root trace), `None` when `id` is stale or not a trace.
fn adapt_entries(d: &JitData, id: TrId) -> Option<u32> {
    match d.tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) if t.hsel.is_some() => tr_of(d, t.root).map(|tp| tp.head(t.head).entry_ok.get()),
        _ => None,
    }
}

/// Section 107: points the selector of the trace `id` at its variant `v`. The selector is one `jmp rel32` in front of the loop head that every way into
/// the loop goes through; the variants are complete copies of the loop body inside the same block (they share its exit stubs), so a stay that is inside
/// one of them is unaffected. `false` when the trace is gone or the write failed.
fn adapt_select(d: &mut JitData, id: TrId, v: usize) -> bool {
    let verbose = d.tr.cfg.verbose;
    let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot_mut(id)
    else {
        return false;
    };
    let Some(h) = t.hsel.as_mut() else {
        return false;
    };
    if v >= h.heads.len() {
        return false;
    }
    if h.cur == v {
        return true;
    }
    // (MUTANT `headadapt_rel_off`: the displacement is off by one byte: the jump lands inside the first instruction of the head)
    let rel = (h.heads[v] as i64).wrapping_sub(h.end as i64)
        + i64::from(mutants::active("headadapt_rel_off"));
    let Ok(rel) = i32::try_from(rel) else {
        return false;
    };
    let bytes = rel.to_le_bytes();
    let at = h.pos;
    // SAFETY: `pos` is the `rel32` field of the selector `jmp` inside the trace's live block (it was checked at assembly to be the one reference of that
    // label, behind an `E9`); the bytes written keep the block valid code (a jump to the head of a variant, all of which are complete copies of the loop).
    // No trace code is running in this thread (the stay has not started or has ended), and the suspended activations of outer stays are not inside the
    // `jmp`.
    if unsafe { d.arena.patch(&[(at, &bytes)]) }.is_err() {
        return false;
    }
    h.cur = v;
    if verbose >= 1 {
        eprintln!(
            "[trace] headadapt: selector at {at:#x} -> variant {v} head {:#x} (off {})",
            h.heads[v], h.offs[v]
        );
    }
    true
}

/// Section 107 (`headadapt`): called in front of a stay of compiled code, when [`TrState::adapt_on`]. With an experiment running it points the selector at the
/// variant that is next and starts the clock; returns the clock (0: no experiment is timing this stay).
pub fn adapt_stay_begin(st: &mut State) -> u64 {
    let d = d_of(st);
    let verbose = d.tr.cfg.verbose;
    adapt_snapshot(d);
    let Some(ex) = d.tr.adapt_exp.as_ref() else {
        // no experiment yet: the stay is only timed (its rate and the gap behind the last cut plan the experiment)
        let now = adapt_rdtsc().max(1);
        if d.tr.adapt_tend != 0 {
            d.tr.adapt_gap = now.wrapping_sub(d.tr.adapt_tend);
        }
        return now;
    };
    let (id, v) = (ex.id, ex.v);
    let Some(ok) = adapt_entries(d, id) else {
        d.tr.adapt_exp = None;
        adapt_refresh(d);
        return 0;
    };
    if !adapt_select(d, id, v) {
        d.tr.adapt_exp = None;
        adapt_refresh(d);
        return 0;
    }
    if let Some(ex) = d.tr.adapt_exp.as_mut() {
        ex.ok0 = ok;
        ex.t0 = adapt_rdtsc().max(1);
        if ex.t_end != 0 {
            ex.gap_sum += ex.t0.wrapping_sub(ex.t_end);
            ex.gap_n += 1;
        }
        let _ = verbose;
        return ex.t0;
    }
    0
}

fn adapt_refresh(d: &mut JitData) {
    d.tr.adapt_on = !d.tr.adapt.is_empty() || d.tr.adapt_exp.is_some();
    // stays of compiled code are bounded while a loop is judged: the budget a stay starts with is `i32::MAX` otherwise, which is the whole run of a hot loop
    d.set_adapt_budget(d.tr.adapt_on);
    if !d.tr.adapt_on {
        d.tr.adapt_tend = 0;
    }
}

fn adapt_snapshot(d: &mut JitData) {
    let mut snap = std::mem::take(&mut d.tr.adapt_snap);
    snap.clear();
    for (i, sl) in d.tr.slots.iter().enumerate() {
        if let Body::Trace(t) = &sl.body {
            snap.push((i as u32, t.exits.iter().map(Cell::get).collect()));
        }
    }
    d.tr.adapt_snap = snap;
}

/// Section 107: a stay the experiment cut ended at an exit of some trace (the budget guard's), which counted it like any other: the counters go back to what
/// they were when the stay began (a counter that gets hot starts a side recording at the budget guard, which changes the trace graph the experiment is
/// meant to leave alone: lib/sel_n ran 20 % slower for it).
fn adapt_restore_exits(d: &mut JitData) {
    let snap = std::mem::take(&mut d.tr.adapt_snap);
    for (i, old) in &snap {
        if let Some(Slot {
            body: Body::Trace(t),
            ..
        }) = d.tr.slots.get(*i as usize)
        {
            if t.exits.len() == old.len() {
                for (c, &o) in t.exits.iter().zip(old) {
                    let cur = c.get();
                    if exit_count(cur) > exit_count(o) {
                        c.set(exit_count(o) | (cur & EXIT_BLACK_BIT));
                    }
                }
            }
        }
    }
    d.tr.adapt_snap = snap;
}

/// Section 107 (`headadapt`): called behind a stay of compiled code (`t0` from [`adapt_stay_begin`], `executed` the budget units the stay ran, `cut` the stay ended by its budget).
pub fn adapt_stay_end(st: &mut State, t0: u64, executed: u64, cut: bool) {
    let d = d_of(st);
    if cut {
        adapt_restore_exits(d);
    }
    let now = adapt_rdtsc();
    if d.tr.adapt_exp.is_some() {
        if t0 != 0 {
            adapt_sample(d, now.wrapping_sub(t0), executed);
        }
        return;
    }
    d.tr.adapt_tend = now;
    // (a program whose stays never get to judge a loop: nothing is left waiting, the stays are the process budget again)
    d.tr.adapt_looks += 1;
    if d.tr.adapt_looks > ADAPT_LOOKS && d.tr.cfg.limits.headadapt & 0x8000 == 0 {
        d.tr.adapt.clear();
        d.tr.stats.adapt_dry += 1;
        adapt_refresh(d);
        return;
    }
    if t0 == 0 || executed < ADAPT_PICK_WORK {
        return;
    }
    let cyc = now.wrapping_sub(t0).max(1);
    let age = now.wrapping_sub(d.tr.t0_tsc);
    // a young state is left alone (the experiment would cost a visible part of its run): one stay runs until it has the age
    let eager = d.tr.cfg.limits.headadapt & 0x8000 != 0;
    if age < ADAPT_MIN_AGE && !eager {
        let rate = u128::from(executed) * 1024 / u128::from(cyc);
        let want = rate * u128::from(ADAPT_MIN_AGE - age) / 1024;
        d.set_adapt_stay(want.clamp(u128::from(ADAPT_STAY.unsigned_abs()), 1 << 30) as i32);
        return;
    }
    // a long stay: the first unjudged trace whose loop was entered since it was last looked at gets the experiment
    let list = std::mem::take(&mut d.tr.adapt);
    let mut keep = Vec::with_capacity(list.len());
    let mut pick: Option<TrId> = None;
    for id in list {
        let Some(n) = adapt_entries(d, id) else {
            continue;
        };
        let Some(Slot {
            body: Body::Trace(t),
            ..
        }) = d.tr.slot_mut(id)
        else {
            continue;
        };
        let fresh = n != t.hsel_seen;
        t.hsel_seen = n;
        t.hsel_stale = if fresh { 0 } else { t.hsel_stale + 1 };
        if t.hsel_stale >= ADAPT_STALE {
            continue;
        }
        if fresh && pick.is_none() {
            pick = Some(id);
        }
        keep.push(id);
    }
    d.tr.adapt = keep;
    if let Some(id) = pick {
        let nv = match d.tr.slot(id) {
            Some(Slot {
                body: Body::Trace(t),
                ..
            }) => t.hsel.as_ref().map_or(0, |h| h.heads.len()),
            _ => 0,
        };
        d.tr.adapt.retain(|&x| x != id);
        let target = (age / ADAPT_AGE_DIV).clamp(ADAPT_TARGET_MIN, ADAPT_TARGET_MAX);
        // the experiment must stay a few per cent of the run so far: every stay costs its length and the gap a cut leaves outside compiled code
        if nv >= 2 && (eager || adapt_affordable(nv, target, d.tr.adapt_gap, age)) {
            d.tr.adapt_exp = Some(AdaptExp {
                id,
                v: 0,
                n: vec![0; nv],
                best: vec![u64::MAX; nv],
                t0: 0,
                ok0: 0,
                dry: 0,
                target,
                margin: 80u64.saturating_sub(target / 5000).clamp(25, 80),
                t_end: 0,
                gap_sum: 0,
                gap_n: 0,
                rep: 0,
            });
            d.tr.stats.adapt_exps += 1;
        } else {
            d.tr.stats.adapt_dear += 1;
        }
    }
    adapt_refresh(d);
}

/// Section 107: the variant an experiment keeps, from the least ticks per unit of work each measured (`best`, the original first): the one with the
/// least wins if it beats the original by `margin` per mille, else the original (the alternatives are the same code at another place: a tie is no reason
/// to switch).
#[doc(hidden)]
pub fn adapt_decide(best: &[u64], margin: u64) -> usize {
    let Some(&orig) = best.first() else {
        return 0;
    };
    // (MUTANT `headadapt_no_margin`: the fastest variant wins whatever the margin)
    let need = if mutants::active("headadapt_no_margin") {
        orig
    } else {
        orig.saturating_mul(1000 - margin.min(999)) / 1000
    };
    let mut win = 0usize;
    let mut least = need;
    for (k, &b) in best.iter().enumerate().skip(1) {
        if b < least {
            win = k;
            least = b;
        }
    }
    // (MUTANT `headadapt_slowest`: the slowest variant is kept)
    if mutants::active("headadapt_slowest") {
        win = (0..best.len()).max_by_key(|&k| best[k]).unwrap_or(0);
    }
    win
}

/// Section 107: whether an experiment of `nv` variants with stays of `target` ticks and a cut gap of `gap` ticks is a small enough part (a 25th) of the
/// `age` of the state.
#[doc(hidden)]
pub fn adapt_affordable(nv: usize, target: u64, gap: u64, age: u64) -> bool {
    // (MUTANT `headadapt_cost_ignored`: the gap is not counted)
    let gap = if mutants::active("headadapt_cost_ignored") {
        0
    } else {
        gap
    };
    let cost = 2 * (nv as u64) * u64::from(ADAPT_SAMPLES) * (target + gap);
    cost.saturating_mul(ADAPT_COST_DIV) <= age
}

/// Section 107: books one timed stay to the variant that ran it, and decides when every variant has its samples.
fn adapt_sample(d: &mut JitData, cyc: u64, executed: u64) {
    let Some(mut ex) = d.tr.adapt_exp.take() else {
        return;
    };
    let Some(ok) = adapt_entries(d, ex.id) else {
        adapt_refresh(d);
        return;
    };
    let entered = (ok.wrapping_sub(ex.ok0) as i32) > 0;
    ex.t0 = 0;
    ex.t_end = adapt_rdtsc();
    if d.tr.cfg.verbose >= 2 {
        eprintln!(
            "[trace] headadapt: stay v{} entered {entered} executed {executed} cyc {cyc}",
            ex.v
        );
    }
    // the next stay runs about `ex.target` ticks (at least enough work to count)
    if executed > 0 && cyc > 0 {
        let next = (u128::from(executed) * u128::from(ex.target) / u128::from(cyc))
            .clamp(u128::from(ADAPT_MIN_WORK) * 5 / 4, 1 << 30) as i32;
        d.set_adapt_stay(next);
    }
    if entered && executed >= ADAPT_MIN_WORK {
        ex.dry = 0;
        let per = cyc.saturating_mul(1 << 20) / executed.max(1);
        let v = ex.v;
        // a variant runs two stays in a row and the second one counts: the first is run with the predictor and caches of the variant that ran before
        // (sel_n: the alternating samples said 8 % for the variant that measured 2 % worse over the run)
        if ex.rep == 0 && !mutants::active("headadapt_warm_ignored") {
            ex.rep = 1;
        } else {
            ex.rep = 0;
            ex.n[v] += 1;
            ex.best[v] = ex.best[v].min(per);
            // the next variant with the fewest samples
            ex.v = (0..ex.n.len()).min_by_key(|&k| (ex.n[k], k)).unwrap_or(0);
        }
    } else {
        ex.dry += 1;
        if ex.dry >= ADAPT_DRY {
            // the trace is not what the stays run: back to the original, no verdict
            adapt_select(d, ex.id, 0);
            d.tr.stats.adapt_dry += 1;
            adapt_refresh(d);
            return;
        }
    }
    if ex.n.iter().all(|&n| n >= ADAPT_SAMPLES) {
        let margin = match (d.tr.cfg.limits.headadapt >> 4) & 0xff {
            0 => ex.margin,
            m => u64::from(m),
        };
        let win = adapt_decide(&ex.best, margin);
        adapt_select(d, ex.id, win);
        d.tr.stats.adapt_done += 1;
        if win != 0 {
            d.tr.stats.adapt_won += 1;
        }
        if d.tr.cfg.verbose >= 1 {
            eprintln!(
                "[trace] headadapt: age {} at {} units margin {margin}‰ target {} gap {} trace {} variants {:?} best {:?} -> {}",
                adapt_rdtsc().wrapping_sub(d.tr.t0_tsc),
                d.stats.insns,
                ex.target,
                ex.gap_sum / ex.gap_n.max(1),
                ex.id.slot,
                ex.n,
                ex.best,
                win
            );
        }
        adapt_refresh(d);
        return;
    }
    d.tr.adapt_exp = Some(ex);
}

// ---- flush ------------------------------------------------------------------------------------------------

/// Detaches the trace `id` (if it is one and not stale): the slot is released (the id is stale from now on, which
/// dedupes repeated requests), the head returns to the state `why` asks for (`cell[H]` is re-targeted), the
/// dependency edges are dropped. Returns the trace with its block and metadata *still allocated*; the caller frees
/// them now ([`retire`]) or, when an exit handler runs in that code, at the next safe point (TR18).
fn flush_now(d: &mut JitData, id: TrId, why: FlushWhy) -> Option<Trace> {
    let sl = d.tr.slot_mut(id)?;
    if !matches!(sl.body, Body::Trace(_)) {
        return None; // a recording is aborted by its owner (`abort_recording`), never flushed
    }
    let Body::Trace(t) = std::mem::replace(&mut sl.body, Body::Free) else {
        unreachable!("checked above")
    };
    d.tr.release(id);
    d.tr.live_traces -= 1;
    d.tr.epoch += 1;
    if t.side.is_some() {
        d.tr.stats.side_flushes += 1;
    } else {
        d.tr.stats.flushes += 1;
    }
    d.tr.stats.exits += trace_exits(&t);
    exit_dump(&t, "flushed");
    side_census_line(d, &t, None, "flushed");
    // (the kids still live lose their parent's counter with this flush: print their lines now)
    for &kid in &t.kids {
        if let Some(Slot {
            body: Body::Trace(kt),
            ..
        }) = d.tr.slot(kid)
        {
            side_census_line(d, kt, Some(&t), "flushed");
        }
    }
    if t.midfold {
        if let Some(tp) = tr_of(d, t.root) {
            tp.midfold_live.set(tp.midfold_live.get().saturating_sub(1));
        }
    }
    if t.idfold {
        if let Some(tp) = tr_of(d, t.root) {
            tp.idfold_live.set(tp.idfold_live.get().saturating_sub(1));
        }
    }
    let hot = d.tr.cfg.hot_loop;
    let mut blacklisted = false;
    let mut entries = 0;
    if let Some(tp) = tr_of(d, t.root) {
        let h = tp.head(t.head);
        entries = h.entry_ok.get();
        if d.tr.cfg.verbose >= 1 && t.side.is_none() && h.trace.get() == Some(id) {
            let w = match why {
                FlushWhy::Rerec => "Rerec",
                FlushWhy::Unsink => "Unsink",
                FlushWhy::Ineffective => "Ineffective",
                FlushWhy::Dep => "Dep",
                FlushWhy::Dom => "Dom",
                FlushWhy::Unroll => "Unroll",
                FlushWhy::Chain => "Chain",
                FlushWhy::Cap => "Cap",
                FlushWhy::Off => "Off",
                FlushWhy::Nest => "Nest",
            };
            d.tr.diag
                .flushed(t.root, tp.line, h.pc, w, u64::from(entries));
        }
        if h.trace.get() == Some(id) {
            if matches!(why, FlushWhy::Rerec | FlushWhy::Ineffective) {
                h.flushed_hash
                    .set(if t.hash != 0 { t.hash } else { late_hash(&t) });
            }
            // E1 (section 34.2): an unrolled function-entry root that the ineffective-trace rule flushes demotes its prototype to `k = 1` (the
            // re-record is the code of before, not the same unrolled trace again)
            if why == FlushWhy::Ineffective
                && t.unrolled
                && d.tr.cfg.limits.recunroll == 1
                && tp.unroll_demote(UnrollDemote::Exits)
            {
                d.tr.stats.unroll_demoted += 1;
            }
            let p = match why {
                FlushWhy::Rerec | FlushWhy::Ineffective => {
                    d.tr.stats.rerec += 1;
                    if why == FlushWhy::Ineffective {
                        d.tr.stats.ineffective += 1;
                    }
                    if why == FlushWhy::Ineffective {
                        let deps = {
                            let mut v: Vec<usize> = t.deps.clone();
                            v.sort_unstable();
                            v.iter().fold(0xcbf2_9ce4_8422_2325u64, |a, &x| {
                                (a ^ x as u64).wrapping_mul(0x0100_0000_01b3)
                            }) | 1
                        };
                        tp.on_ineffective(t.head, d.tr.cfg.limits.polyhead, deps, hot)
                    } else {
                        tp.on_rerecord(t.head)
                    }
                }
                FlushWhy::Dep
                | FlushWhy::Cap
                | FlushWhy::Unsink
                | FlushWhy::Dom
                | FlushWhy::Unroll
                | FlushWhy::Chain => {
                    tp.to_warm(t.head, i64::from(hot));
                    Penalty::Wait(hot)
                }
                FlushWhy::Off => {
                    tp.to_warm(t.head, i64::from(i32::MAX / 2));
                    Penalty::Wait(i32::MAX / 2)
                }
                FlushWhy::Nest => {
                    h.trace.set(None);
                    h.entry.set(0);
                    h.rec_inner.set(0);
                    h.rec_inner2_code.set(0);
                    h.i2_sig_inst.set(0);
                    h.e2_code.set(0);
                    h.e2n_code.set(0);
                    h.e2_sig_inst.set(0);
                    h.e3_code.set(0);
                    h.e3_sig_inst.set(0);
                    h.pre.set(0);
                    tp.blacklist(t.head);
                    Penalty::Black
                }
            };
            blacklisted = p == Penalty::Black;
        }
    }
    if blacklisted {
        d.tr.stats.blacklisted += 1;
        if d.tr.cfg.verbose >= 1 {
            if let Some(tp) = tr_of(d, t.root) {
                let (l, pc, n) = (tp.line, tp.head(t.head).pc, d.tr.stats.started);
                d.tr.diag.blacklisted(t.root, l, pc, n, "flush");
            }
        }
        if why != FlushWhy::Nest {
            d.tr.nest_q.push((t.root, t.head));
        }
    }
    for dep in &t.deps {
        if let Some(tp) = tr_of(d, *dep) {
            tp.deps.borrow_mut().retain(|x| *x != id);
        }
    }
    // Section 187AV (`dj`): the link site of this trace goes back to its sequence and is forgotten while the block lives
    if t.dj {
        if let Some(tp) = tr_of(d, t.root) {
            for h in tp.heads() {
                h.dj_remove(id);
            }
        }
    }
    // F2a (TR18): the stubs of a flushed trace may still run (the flush was requested inside an exit handler or an
    // entry-failure path of its own code): every frameless exit of it lands in tier 1 from now on, never in another
    // trace of the family, whose block is about to be freed too.
    if let Some(m) = &t.xmeta {
        for (k, c) in t.cells.iter().enumerate().take(m.snaps.len()) {
            let land = m.snaps.land(k);
            if land != 0 && !mutants::active("flush_keeps_cells") {
                c.set(land as usize);
            }
        }
        // R1: no exit of a flushed trace jumps into a side trace with registers any more
        if t.cells.len() == 2 * m.snaps.len() {
            for c in &t.cells[m.snaps.len()..] {
                c.set(0);
            }
        }
    }
    if t.side.is_some_and(|sl| sl.prelude) {
        // F2a: the head's prelude goes away: its dispatch cell targets the root (or tier 1) again
        if let Some(tp) = tr_of(d, t.root) {
            let h = tp.head(t.head);
            if h.pre.get() == t.entry {
                h.pre.set(0);
                if h.state.get() == HeadState::Traced {
                    h.retarget();
                }
            }
        }
    }
    if let Some(sl) = t.side {
        let mut dl_unlink = false;
        // F2a: a side trace goes away alone (a dependency freed): its parent's exit lands in tier 1 again, at once
        // (TR8: the cell is the only link, nothing else refers to the block). When the parent is flushed first (the
        // family goes with its root) its slot is stale and there is nothing to restore.
        if let Some(Slot {
            body: Body::Trace(p),
            ..
        }) = d.tr.slot_mut(sl.parent)
        {
            let k = sl.exit as usize;
            p.kids.retain(|x| *x != id);
            if p.exit_st.get(k) == Some(&SideSt::Has(id)) {
                p.exit_st[k] = SideSt::Free;
            }
            if let (Some(&home), Some(c)) = (p.cells_init.get(k), p.cells.get(k)) {
                if !mutants::active("side_cell_stale") {
                    c.set(home);
                }
            }
            if let Some(c) = p.exits.get(k) {
                c.set(0);
            }
            // R1: the carry cell of the exit
            let ns = p.xmeta.as_ref().map_or(0, |m| m.snaps.len());
            if ns != 0 && p.cells.len() == 2 * ns {
                if let Some(c) = p.cells.get(ns + k) {
                    c.set(0);
                }
            }
            // (P3: the counts before a re-base of the counter belong to the flushed side trace's chain)
            if let Some(o) = p.chain_off.get_mut(k) {
                *o = 0;
            }
            // E6 (`dlink`): the parent lives (this block): its branches go back to the exit's stub below
            dl_unlink = !t.dl_saved.is_empty();
        }
        // E6 (`dlink`): the parent's branches go back to the exit's stub before this trace's block can be released; the cell went back to its landing
        // above, so the stub continues in tier 1
        if dl_unlink && !mutants::active("dlink_unlink_skip") {
            let patches: Vec<(usize, &[u8])> =
                t.dl_saved.iter().map(|(a, b)| (*a, b.as_slice())).collect();
            // SAFETY: the addresses are branch fields / the patchable `nop` of the live parent's block (`dlink_attach` read them there); no code of the
            // parent runs while the flush does (a flush inside an exit handler returns into the shared exit routine, which is not patched).
            if unsafe { d.arena.patch(&patches) }.is_err() {
                // (fail stop: the parent's branches would lead into a block that is about to be freed)
                panic!(
                    "internal error: dlink: the branches of trace slot {} to exit {} could not be patched back",
                    sl.parent.slot, sl.exit
                );
            }
            d.tr.stats.dlink_unlinked += 1;
        }
        if let Some(Slot {
            body: Body::Trace(f),
            ..
        }) = d.tr.slot_mut(t.family)
        {
            f.nside = f.nside.saturating_sub(1);
        }
    }
    vlog(d, || {
        format!(
            "{} flush {why:?} (entries {entries}, exits {}; by snapshot {:?})",
            t.no,
            trace_exits(&t),
            t.exits
                .iter()
                .enumerate()
                .filter(|(_, c)| c.get() > 0)
                .map(|(k, c)| (k, c.get()))
                .collect::<Vec<_>>()
        )
    });
    Some(t)
}

/// Detaches `id` and the side traces hanging off it (F2a: a family goes with its root; the descendants have no head to
/// transition). The traces are returned parent first, blocks still allocated.
fn flush_tree(d: &mut JitData, id: TrId, why: FlushWhy) -> Vec<Trace> {
    let mut out = Vec::new();
    let Some(mut t) = flush_now(d, id, why) else {
        return out;
    };
    let kids = std::mem::take(&mut t.kids);
    out.push(t);
    if !mutants::active("side_family_flush_skip") {
        for k in kids {
            out.extend(flush_tree(d, k, why));
        }
    }
    out
}

/// Frees the block and metadata of a detached trace; returns the bytes to refund.
fn retire(d: &mut JitData, t: Trace) -> usize {
    if !d.tr.uvk_roots.is_empty() {
        let no = t.no;
        let mut i = 0;
        while i < d.tr.uvk_roots.len() {
            if d.tr.uvk_roots[i].0 == no {
                let (_, a) = d.tr.uvk_roots.swap_remove(i);
                d.tr.uvk_unroot.push(a);
            } else {
                i += 1;
            }
        }
    }
    if let Some(b) = t.block {
        // SAFETY: TR18: no activation of the trace exists (TR1/TR2) except inside the exit handler, and a trace
        // detached there is retired at a safe point instead; the head cell no longer points into the block.
        let _ = unsafe { d.arena.free(b) };
    }
    for b in t.dstubs {
        // SAFETY: as for the trace block: a deferred stub runs only as a part of an exit of its trace (the trace's patched branches lead to it).
        let _ = unsafe { d.arena.free(b) };
    }
    t.own + t.meta + t.dstub_own
}

/// S1 (`lazystub`): attaches the block of a deferred stub just placed for trace `id` (freed and refunded with the trace). If the trace is gone the block is freed
/// and refunded at once and the result is false.
pub fn add_defer_stub(
    st: &mut State,
    id: TrId,
    block: CodeBlock,
    own: usize,
    bytes: usize,
) -> bool {
    let d = d_of(st);
    let owner = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => Some((t.no, t.root, t.head)),
        _ => None,
    };
    let Some((no, root, head)) = owner else {
        // SAFETY: never executed (the address was not published).
        let _ = unsafe { d.arena.free(block) };
        jit_hooks::uncharge_code(st, own);
        return false;
    };
    if d.arena.perf_names() {
        let _ = d
            .arena
            .register_range(block.addr(), bytes, &format!("TRACE-{no}-STUB"));
    }
    if d.tr.cfg.verbose >= 1 || super::diag::sampling() {
        // (the sampler attributes the stub's samples to its trace, as for the trace block)
        if let Some(tp) = tr_of(d, root) {
            let (l, pc) = (tp.line, tp.head(head).pc);
            super::diag::note_range(
                block.addr(),
                bytes,
                super::diag::Owner::Trace(no, root, l, pc),
            );
        }
    }
    d.tr.stats.dstubs += 1;
    d.tr.stats.dstub_bytes += bytes as u64;
    if let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot_mut(id)
    {
        t.dstubs.push(block);
        t.dstub_own += own;
    }
    true
}

/// S1 (`lazystub`): a deferred stub's `nop` was patched into a `jmp`.
pub fn note_defer_patched(st: &mut State) {
    d_of(st).tr.stats.dstub_patched += 1;
}

/// S1 (`lazystub`): the deferred stub of exit `k` of trace `id` could not be assembled or placed (the exit stays with the handler).
pub fn note_defer_failed(st: &mut State, id: TrId, k: usize, why: &str) {
    let d = d_of(st);
    d.tr.stats.dstub_failed += 1;
    vlog(d, || {
        format!(
            "lazystub: exit {k} of trace slot {} not assembled: {why}",
            id.slot
        )
    });
}

/// Detaches `id` and retires it now, or parks it in the graveyard while an exit handler runs. Returns the bytes
/// to refund now.
fn flush_or_defer(d: &mut JitData, id: TrId, why: FlushWhy) -> usize {
    let ts = flush_tree(d, id, why);
    if ts.is_empty() {
        return 0;
    }
    if d.tr.in_handler > 0 && !mutants::active("flush_in_handler") {
        d.tr.stats.deferred += ts.len() as u64;
        d.tr.grave.extend(ts);
        0
    } else {
        ts.into_iter().map(|t| retire(d, t)).sum()
    }
}

/// Flush request (TR18): the head transition happens now (so a hot exit or a failing entry is reported once and
/// the head re-records at the next back-edge); the block and metadata are freed now, or at the next safe point
/// when an exit handler is running (a trace block must not be freed under the handler that was called from it).
pub fn request_flush(st: &mut State, id: TrId, why: FlushWhy) {
    let r = flush_or_defer(d_of(st), id, why);
    uvk_unroot(st);
    if r > 0 {
        jit_hooks::uncharge_code(st, r);
    }
    drain_nest_q(st);
}

/// F5: runs the nest rule on the heads a flush blacklisted.
fn drain_nest_q(st: &mut State) {
    let q = std::mem::take(&mut d_of(st).tr.nest_q);
    for (key, head) in q {
        let d = d_of(st);
        if let Some(tp) = tr_of(d, key) {
            nest_rule(st, tp, head);
        }
    }
}

/// Flushes every trace of the state (`maxtrace` / code cap: followed by a global penalty of `2^k * 1024`
/// back-edges; mode off: no penalty).
pub fn flush_all(st: &mut State, why: FlushWhy) {
    if why == FlushWhy::Off {
        if let Some(aid) = d_of(st).tr.active {
            finish_abort(st, aid, "Off", AbortKind::Drop);
        }
    }
    let d = d_of(st);
    let ids: Vec<TrId> =
        d.tr.slots
            .iter()
            .enumerate()
            .filter(|(_, s)| matches!(s.body, Body::Trace(_)))
            .map(|(i, s)| TrId {
                slot: i as u32,
                gen: s.gen,
            })
            .collect();
    if why == FlushWhy::Cap {
        d.tr.global_k = (d.tr.global_k + 1).min(10);
        d.tr.global_pen = 1024i64 << d.tr.global_k;
    }
    for id in ids {
        request_flush(st, id, why);
    }
}

/// P-V: the string metatable was replaced. Traces resolve `s:method` through the metatable they saw (a constant of the trace),
/// so every trace of the state is flushed and a recording in progress is dropped. No penalty: the heads re-record at once.
pub fn type_mt_changed(st: &mut State) {
    if mutants::active("strmt_flush_skip") {
        return;
    }
    if let Some(aid) = d_of(st).tr.active {
        finish_abort(st, aid, "Off", AbortKind::Drop);
    }
    flush_all(st, FlushWhy::Dep);
}

/// Section 77.3: writes into read-only captured variables after which a state stops folding them (each one flushes the folding traces).
pub const UVK_MAX_EVENTS: u32 = 16;

/// Section 77.3 (`uvk`): a captured variable was written outside the language (`debug.setupvalue` of a read-only upvalue, `debug.setlocal`,
/// `debug.upvaluejoin` touching a read-only upvalue: `join`). Every trace that read a read-only upvalue as a constant is flushed and a recording
/// in progress is dropped (no penalty: the heads re-record and see the new value). A join breaks the read-only property for good (the
/// joined cell may now be written by code that assigns it), so the state stops folding; so does a state that keeps writing such variables.
pub fn upval_changed(st: &mut State, join: u8) {
    if mutants::active("uvk_flush_skip") {
        return;
    }
    let d = d_of(st);
    d.tr.uvk_events = d.tr.uvk_events.saturating_add(1);
    if join != 0 || d.tr.uvk_events >= UVK_MAX_EVENTS {
        d.tr.uvk_off = true;
    }
    if let Some(aid) = d.tr.active {
        finish_abort(st, aid, "Off", AbortKind::Drop);
    }
    let ids = std::mem::take(&mut d_of(st).tr.uvk_ids);
    for id in ids {
        request_flush(st, id, FlushWhy::Dep);
    }
}

/// Section 77.3: whether the state stopped folding read-only upvalues (see [`upval_changed`]).
pub fn uvk_off(st: &mut State) -> bool {
    d_of(st).tr.uvk_off
}

type UvkReg = std::collections::HashMap<usize, Vec<(usize, TrId)>>;

/// Section 77.3: closure address -> (owning `JitData`, trace) for every closure a trace holds by identity. Process-wide because the collector's
/// free path has no state handle (as `free_code`, which reaches its owner through the descriptor).
fn uvk_reg() -> &'static std::sync::Mutex<UvkReg> {
    static R: OnceLock<std::sync::Mutex<UvkReg>> = OnceLock::new();
    R.get_or_init(|| std::sync::Mutex::new(UvkReg::new()))
}

/// Section 77.3: trace `id` (just installed) holds the closures `cls` by identity and reads read-only upvalues as constants: each closure is
/// marked (`LClosure::jitdep`) and registered, so that its collection flushes the trace before the address can be reused; the trace joins
/// the set [`upval_changed`] flushes.
/// Section 122B.1: removes the root entries of the closures of retired traces.
fn uvk_unroot(st: &mut State) {
    if d_of(st).tr.uvk_unroot.is_empty() {
        return;
    }
    for a in std::mem::take(&mut d_of(st).tr.uvk_unroot) {
        st.heap().jit_root_remove(a);
    }
}

pub fn uvk_register(st: &mut State, id: TrId, cls: &[usize]) {
    let dp = rt::data_ptr(st) as usize;
    d_of(st).tr.uvk_ids.push(id);
    if cls.is_empty() {
        return;
    }
    // section 122B.1 (`gcdefer` bit 4, `uvkroot`): the trace keeps the closures it holds by identity alive until it is retired (or a full
    // collection the program asks for frees them)
    let d = d_of(st);
    if d.tr.cfg.limits.gcdefer & 16 != 0 && !mutants::active("uvkroot_skip") {
        if let Some(Slot {
            body: Body::Trace(t),
            ..
        }) = d.tr.slot(id)
        {
            let no = t.no;
            for &a in cls {
                d.tr.uvk_roots.push((no, a));
            }
            for &a in cls {
                st.heap().jit_root_add(a);
            }
            super::exit::UVK_ROOTS.with(|c| c.set(c.get() + cls.len() as u64));
        }
    }
    let mut reg = uvk_reg().lock().unwrap_or_else(|e| e.into_inner());
    for &a in cls {
        // SAFETY: `a` is the address of a closure the recording held by identity and watched until it closed (a collection of it aborts
        // the recording `DepFreed`), and nothing collects between the close and the install.
        let c = unsafe { rn_core::value::Gc::from_raw(a as *mut rn_core::func::LClosure) };
        if !mutants::active("uvk_dep_skip") {
            c.set_jitdep();
        }
        reg.entry(a).or_default().push((dp, id));
    }
}

/// Section 77.3: the collector frees a closure marked by [`uvk_register`]: its traces are flushed (deferred while an exit handler runs, TR18).
/// Returns the bytes to refund.
pub fn uvk_closure_freed(addr: usize) -> usize {
    let list = {
        let mut reg = uvk_reg().lock().unwrap_or_else(|e| e.into_inner());
        reg.remove(&addr).unwrap_or_default()
    };
    let mut refund = 0;
    for (dp, id) in list {
        // SAFETY: the owning data outlives its heap (the heap, which frees the closure, is dropped before the per-state slot), as for
        // `free_code`.
        let d = unsafe { &mut *(dp as *mut JitData) };
        refund += flush_or_defer(d, id, FlushWhy::Dep);
    }
    refund
}

/// `jit.flush()`: a recording in progress is dropped and every trace is flushed (no penalty: the heads re-record).
pub fn control_flush(st: &mut State) {
    if let Some(aid) = d_of(st).tr.active {
        finish_abort(st, aid, "Off", AbortKind::Drop);
    }
    flush_all(st, FlushWhy::Dep);
}

/// Marks entry into the Rust exit handler (called from trace code): flushes requested until [`handler_leave`] are
/// deferred.
pub fn handler_enter(st: &mut State) {
    d_of(st).tr.in_handler += 1;
}

/// Section 122B.1: the number of traces waiting in the graveyard (a flush during an exit handler adds to it).
pub fn grave_len(st: &mut State) -> usize {
    d_of(st).tr.grave.len()
}

/// Section 121D (`coent` bit 10): the helper of a trace's switch stub (`asm::CoEnd`, kind 2): the direct switch of a `coroutine.wrap`
/// call ([`rn_core::jit_helpers::jit_tr_cowrap_core`]) inside the exit-handler bracket: the coroutine runs Lua code, which may flush traces
/// (the trace whose stub waits here among them); their blocks stay allocated until the next safe point after the switch.
///
/// # Safety
/// Called only from a trace's switch stub with the running thread and its current frame (`instr` = the `CALL`).
pub unsafe extern "C" fn jit_tr_cowrap(
    th: *mut rn_core::state::Thread,
    ci: *mut rn_core::state::CallInfo,
    instr: u64,
    _x: u64,
) -> u32 {
    // SAFETY: the stub passes the live thread.
    let mut st = unsafe { jit_hooks::state_from_thread(th.cast()) };
    handler_enter(&mut st);
    // SAFETY: as the caller's.
    let r = unsafe { rn_core::jit_helpers::jit_tr_cowrap_core(th, ci, instr) };
    handler_leave(&mut st);
    r
}

/// Leaves the exit handler. Deferred flushes run at the next safe point ([`safe_point`]).
pub fn handler_leave(st: &mut State) {
    let d = d_of(st);
    d.tr.in_handler = d.tr.in_handler.saturating_sub(1);
}

/// Retires the traces parked in the graveyard if no handler is active (called from `jit_tr_hot`, `rt::enter`, the
/// end of a recording and state close). `free_code` is *not* a safe point: the collector may run inside a handler.
pub fn safe_point(st: &mut State) {
    let d = d_of(st);
    if d.tr.in_handler > 0 || d.tr.grave.is_empty() {
        return;
    }
    let q = std::mem::take(&mut d.tr.grave);
    let mut refund = 0;
    for t in q {
        refund += retire(d, t);
    }
    uvk_unroot(st);
    jit_hooks::uncharge_code(st, refund);
}

/// What the exit handler does after [`exit_hot_policy`] (F2a).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotAction {
    /// Nothing: the exit keeps landing where its cell says.
    None,
    /// The family of the trace was flushed (deferred, TR18): the prototype's re-record rule.
    Flushed,
    /// A side recording was armed at the exit's pc: the handler leaves compiled code for the interpreter at `savedpc`
    /// after adding this many instructions (`rem` of the landing label: tier 1 gives the prepaid rest of the block back
    /// before it leaves) to the budget word.
    Interp(u32),
}

/// Who starts a side recording (the pipeline driver's `driver_start_side`): arm the recorder for the running frame
/// `ci` at `start.pc`; `Some(rem)`: armed (`rem` = instructions the landing label had prepaid), `None`: refused.
pub type StartSideFn = fn(&mut State, Ci, TrId, &SideStart) -> Option<u32>;

/// What a hot exit tells the side recorder.
#[derive(Clone, Debug)]
pub struct SideStart {
    /// The pc the parent's exit snapshot re-executes (in the root frame).
    pub pc: u32,
    /// The slots the exit stub restores, with their types.
    pub known: Vec<(u16, super::ir::Ty)>,
    /// Exact constant / `KPTR` values the parent exit snapshot guarantees in root-relative slots (non-prelude, non-sunk).
    pub consts: Vec<(u16, super::ir::Ty, u64)>,
    /// Alias groups `(slot, group_id)` of root-relative slots guaranteed to hold identical values at side-trace entry.
    pub aliases: Vec<(u16, u16)>,
    /// Parent-proven table header / shape / constant-ASTORE / __index-method facts at side-trace entry.
    pub mem: super::exit::SideMemFacts,
    /// The new trace is the head's prelude (see [`HeadData::pre`]).
    pub prelude: bool,
    /// S1: the inlined frames of the exit snapshot (outermost first): the side recording starts inside them with the
    /// frames virtual. Empty for an exit of the root frame.
    pub frames: Vec<SideFrame>,
    /// S1: what the parent's entry checks guarantee (stack extent, spare `CallInfo` nodes): a side trace with frames runs
    /// without entry checks and may not need more.
    pub max_extent: u16,
    /// See `max_extent`: spare `CallInfo` nodes.
    pub max_ci: u8,
    /// BUNDLE-C: extra recursion unrolls for this recording (see [`TrLimits::sbump`]).
    pub ubump: u32,
    /// K3 (`fretry`): the side trace may be shorter than `framemin` (the previous attempt at this exit ended `SideShort`).
    pub fretry: bool,
    /// Section 111B-R (`tlpred` bit 3): the recording gets a quarter of the IR limit of a side trace.
    pub leash: bool,
    /// Section 92.1 (`sretry`): the side trace may be shorter than `sidemin` (the exit's second attempt ended `SideShort`, [`sretry_free`]).
    pub sretry: bool,
    /// N3a: record without `RETF` (an earlier recording from this exit that used it failed).
    pub no_retf: bool,
    /// T9 (`innerlink` bit 1): the family root's head is the target of a root trace's frame-linking exit ([`HeadData::linked_in`]).
    pub inner_ret: bool,
    /// R1 (`regcarry`): the slots the exit's inline stub hands over in registers when a carry entry is attached (slot, type, where the exit map has the value);
    /// empty when the exit does not carry.
    pub carry: Vec<(u16, super::ir::Ty, super::ir::CarrySrc, bool)>,
    /// Section 50 (`slink`): `carry` was chosen for a carry link only (the exit's stub has no carry path for it: `slink_carry`).
    pub carry_link: bool,
    /// Section 52 (`resink`): the sunk tables of the exit the recording replays (empty: none).
    pub replay: Vec<super::exit::ReplayTab>,
    /// Section 124B.1: the parent trace was assembled lazy-aware (`ExitMeta::lazy`: its exits run inside a region whose root its family root
    /// stored) and was assembled for the root prototype whose `Proto.code` is `parent_root` (`ExitMeta::root_code`). A lazy-aware side trace whose parent is not (an eager trace that pushed a frame of
    /// another family natively, an eager side) starts a region of its own at its entry instead of completing a region nobody started.
    pub parent_lazy: bool,
    pub parent_root: usize,
    /// Section 141C: the parent trace was compiled by the v3 core (its exits enter a side trace in the plain trace ABI).
    pub parent_v3: bool,
}

/// S1: one inlined frame of the exit a side recording starts in (the fields of `exit::FrameRestore` the recorder needs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SideFrame {
    /// Root-relative slot of the frame's function slot.
    pub func_slot: u16,
    /// Results the call wants (`C - 1`).
    pub nresults: i16,
    /// The caller's `CALL` pc.
    pub call_pc: u32,
    /// Entered by a `TAILCALL`.
    pub tail: bool,
    /// A metamethod frame run in place (`CIST_MMRET`).
    pub mm: bool,
}

/// Section 82.1 (`pfam`): the head of the active recording when it is a family member of prototype `root` (the context of
/// [`TrProto::head_index_in`]).
pub fn active_member(st: &mut State, pr: ProtoRef) -> Option<usize> {
    let root = pr.0;
    let d = d_of(st);
    let id = d.tr.active?;
    match d.tr.slot(id) {
        Some(Slot {
            body: Body::Rec(r), ..
        }) if r.root == root => {
            let tp = tr_of(d, root)?;
            tp.is_fam_member(r.head).then_some(r.head)
        }
        _ => None,
    }
}

/// F2a: the entry address of the root trace of head `pc` of `pr` (0: none) and the address of the head's `entry` cell
/// (the link target of a prelude, TR8: the cell, not the address, is embedded in the code).
pub fn head_entry(st: &mut State, pr: ProtoRef, pc: u32) -> Option<(usize, u64)> {
    let am = active_member(st, pr);
    with_tr(st, pr, |tp| {
        tp.head_index_in(pc, am).map(|i| {
            let h = tp.head(i);
            (h.entry.get(), &h.entry as *const Cell<usize> as u64)
        })
    })
    .flatten()
}

static DEFAULT_START_SIDE: OnceLock<StartSideFn> = OnceLock::new();

/// Installs the process-wide side-recorder entry (first registration wins).
pub fn install_side_recorder(f: StartSideFn) -> bool {
    DEFAULT_START_SIDE.set(f).is_ok()
}

/// Registers the side-recorder entry for this state (overrides the process-wide one; tests).
pub fn set_side_starter(st: &mut State, f: Option<StartSideFn>) {
    d_of(st).tr.side_starter = f;
}

/// The prototype's rule for an exit site of trace `id` that reached the exit threshold (3.3): a type-guard site flushes
/// the trace (deferred, TR18) and re-records from the observed types; other sites are only counted. Kept for the
/// runtime tests and as the `maxside = 0` policy; the exit handler calls [`exit_hot_policy`]. Returns whether a flush
/// was requested.
pub fn exit_hot(st: &mut State, id: TrId, site: ExitSite) -> bool {
    let d = d_of(st);
    if !matches!(
        d.tr.slot(id),
        Some(Slot {
            body: Body::Trace(_),
            ..
        })
    ) {
        return false;
    }
    match site {
        ExitSite::TypeGuard => {
            d.tr.stats.exit_type_hot += 1;
            request_flush(st, id, FlushWhy::Rerec);
            true
        }
        ExitSite::Other | ExitSite::Alloc => {
            d.tr.stats.exit_other_hot += 1;
            false
        }
    }
}

/// An exit of trace `id` reached the hot threshold (called by the exit handler; `ci` is the root frame, `out` what the
/// restore did, `meta` the trace's exit metadata). The policy of 3.3 / 7.9 in the full build:
///
/// * a hot exit of a frameless snapshot gets a **side trace**: the handler has restored the exit to the stack, a
///   recording is armed at the snapshot's pc with the snapshot's slot types as known types, and the handler leaves for
///   the interpreter ([`HotAction::Interp`]); when the recording installs, `exit_cell[k]` points at the new trace;
/// * a type-guard exit of a trace that has no pre-roll to protect it against a ping-pong between a failing root and its
///   own side trace (a rolled root, or any side trace), or of a snapshot with inlined frames, keeps the prototype's rule:
///   flush the family and re-record from the observed types;
/// * other exits of snapshots with inlined frames are only counted;
/// * `maxside = 0` restores the prototype's policy exactly.
/// H1: is the family of trace `fam` rooted at a function-entry or continuation head (the exits of whose inlined frames got no side
/// traces before)?
/// Section 103.3 (`tfck`): is `fam` rooted at a head of a per-iterator generic-`for` family (its main head or a member)?
/// With `tfon` = 1 only a family that is on (a recording saw a second iterator key: the head is polymorphic).
fn tf_family(d: &JitData, fam: TrId) -> bool {
    let on_only = d.tr.cfg.limits.tfon != 0;
    match d.tr.slot(fam) {
        Some(Slot {
            body: Body::Trace(f),
            ..
        }) => tr_of(d, f.root)
            .is_some_and(|tp| tp.fam_of(f.head).is_some_and(|fi| !on_only || fi.on.get())),
        _ => false,
    }
}

fn fc_family(d: &JitData, fam: TrId) -> bool {
    match d.tr.slot(fam) {
        Some(Slot {
            body: Body::Trace(f),
            ..
        }) => tr_of(d, f.root).is_some_and(|tp| {
            let pc = tp.head(f.head).pc;
            tp.is_fn_head(pc) || tp.is_cont_head(pc)
        }),
        _ => false,
    }
}

pub fn exit_hot_policy(
    st: &mut State,
    ci: Ci,
    id: TrId,
    out: &super::exit::CoreOut,
    meta: &ExitMeta,
) -> HotAction {
    // E1: a family the code-growth rule doomed is flushed at its next hot exit through the handler (section 34.2)
    if unroll_doom_check(st, id) {
        return HotAction::Flushed;
    }
    let d = d_of(st);
    let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot(id)
    else {
        return HotAction::None;
    };
    let ex = meta.exits[out.exitno as usize];
    let snap = &meta.snaps[ex.snap as usize];
    let hot = d.tr.cfg.hot_exit;
    // S1: an exit inside plain inlined frames of a loop-root family (the frames stay virtual in the side trace)
    let frame_sides = snap.frame_side_ok()
        && meta.frame_cells
        && !match d.tr.slot(t.family) {
            _ if !mutants::active("fcfn_family_excluded") => false,
            Some(Slot {
                body: Body::Trace(f),
                ..
            }) => tr_of(d, f.root).is_some_and(|tp| {
                let pc = tp.head(f.head).pc;
                tp.is_fn_head(pc) || tp.is_cont_head(pc)
            }),
            _ => true,
        }
        && !mutants::active("frame_side_never");
    let fc_new = frame_sides && fc_family(d, t.family);
    let tfck = d.tr.cfg.limits.tfck;
    let tf_new = tfck > 1
        && frame_sides
        && !snap.frames.is_empty()
        && tf_family(d, t.family)
        // (MUTANT `tfck_ignored`: the iterator-frame exits of a generic-`for` family wait `hot_exit` only)
        && !mutants::active("tfck_ignored");
    let sides = d.tr.cfg.limits.maxside > 0
        && (snap.frames.is_empty() || frame_sides)
        && snap.top.is_none()
        && snap.usable
        && !meta.cells.is_null()
        && !t.exit_st.is_empty();
    let family = t.family;
    if out.count == hot
        && d.tr.cfg.limits.numwiden & 2 != 0
        && t.gk
            .get(ex.snap as usize)
            .is_some_and(|g| g & (64 | 128) != 0)
        && !mutants::active("numw_site_never")
    {
        // section 108.1 (`numwiden` bit 1): a hot exit at an integer / float field check: the field loads of the prototype of the exit's frame are
        // recorded widened from now on, and the family is re-recorded once (no penalty) instead of growing a side trace per subtype combination
        let code = snap
            .frames
            .last()
            .map_or(snap.code_or(meta.root_code), |f| f.code) as u64;
        // (bit 3: the site is the instruction, not the prototype)
        let code = if d.tr.cfg.limits.numwiden & 8 != 0 && code != 0 {
            code + 4 * u64::from(snap.pc)
        } else {
            code
        };
        if code != 0 && d.tr.numsites.borrow_mut().insert(code) {
            NUMW_SITES.with(|c| c.set(c.get() + 1));
            request_flush(st, family, FlushWhy::Unsink);
            return HotAction::Flushed;
        }
    }
    if out.count == hot {
        let code = snap
            .frames
            .last()
            .map_or(snap.code_or(meta.root_code), |f| f.code);
        if !code.is_null() && super::record::modk_site_hot(code as u64 + 4 * u64::from(snap.pc)) {
            vlog(d, || {
                format!(
                    "modk: exit {} (pc {}) hot: the divisor varies",
                    out.exitno, snap.pc
                )
            });
            request_flush(st, family, FlushWhy::Unsink);
            return HotAction::Flushed;
        }
    }
    if out.count == hot && !t.dyn_sites.is_empty() {
        let sites = t.dyn_sites.clone();
        if dyn_miss_check(st, family, &sites, snap) {
            return HotAction::Flushed;
        }
    }
    if out.count == hot
        && out.site == ExitSite::Other
        && !out.entry
        && !out.pre
        && side_replace_check(st, id, out.exitno as usize, ex.snap as usize)
    {
        return HotAction::Flushed;
    }
    let d = d_of(st);
    let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot(id)
    else {
        return HotAction::None;
    };
    if out.count == hot {
        let (e, sd) = (out.entry, sides);
        vlog(d, || {
            format!(
                "exit {} count {} hot: entry {e} sides {sd} site {:?} (side {} peeled {} frames {} top {} usable {} frame_sides {frame_sides})",
                out.exitno,
                out.count,
                out.site,
                t.side.is_some(),
                meta.peeled,
                snap.frames.len(),
                snap.top.is_some(),
                snap.usable
            )
        });
    }
    // section 78.1 (`stitch` bit 0): a family rooted at a continuation head of a non-recursive prototype is a straight-line trace of a polymorphic
    // call path (handlers, receivers): a type-guard exit there is another path, not an unstable loop: no `Rerec` flush (it would end in a blacklisted
    // head), the exit stays an ordinary one
    // (asked only for a type-guard exit that cannot get a side trace: the rest of the exits do not pay for the lookup)
    let cont_family = d.tr.cfg.limits.stitch & 1 != 0
        && out.site == ExitSite::TypeGuard
        && !sides
        && match d.tr.slot(family) {
            Some(Slot {
                body: Body::Trace(f),
                ..
            }) => tr_of(d, f.root).is_some_and(|tp| {
                let h = tp.head(f.head);
                tp.is_cont_head(h.pc)
                    && !tp.recursive.get()
                    // (section 78.7: with bit 6 only the families of fed continuation heads, never a self-referential prototype)
                    && (d.tr.cfg.limits.stitch & 64 == 0 || (h.stitch_fed.get() && !tp.selfref.get()))
            }),
            _ => false,
        };
    match out.site {
        ExitSite::TypeGuard if cont_family && !sides => {
            if out.count == hot {
                d.tr.stats.exit_type_hot += 1;
            }
            return HotAction::None;
        }
        ExitSite::TypeGuard => {
            // A non-peeled root trace at a loop head whose type guard at `head.pc` (depth 0)
            // fails on >= 50% of entries (e.g. sieve recording `is_prime[p] == true` when 93%
            // are `false`) re-records once (`rerec == 0`) so the dominant looping path becomes
            // the peeled root loop instead of ping-ponging with a non-looping side trace.
            let unpeeled_head_miss = t.side.is_none()
                && !meta.peeled
                && snap.frames.is_empty()
                && out.count >= hot
                && tr_of(d, t.root).is_some_and(|tp| {
                    let h = tp.head(t.head);
                    let entries = u64::from(h.entry_ok.get());
                    !tp.is_cont_head(h.pc)
                        && !tp.is_fn_head(h.pc)
                        && h.pc == snap.pc
                        && h.rerec.get() == 0
                        && entries >= u64::from(hot)
                        && u64::from(out.count) * 2 >= entries
                });
            let protected = !unpeeled_head_miss
                && ((t.side.is_none() && meta.peeled)
                    || (d.tr.cfg.limits.typesides != 0
                        && !mutants::active("typesides_ignored")
                        && !meta.v3_rerec));
            if !(sides && protected) {
                if out.count >= hot {
                    d.tr.stats.exit_type_hot += 1;
                    request_flush(st, family, FlushWhy::Rerec);
                    return HotAction::Flushed;
                }
                return HotAction::None;
            }
        }
        ExitSite::Other => {
            if out.count == hot {
                d.tr.stats.exit_other_hot += 1;
            }
            if !sides {
                return HotAction::None;
            }
        }
        ExitSite::Alloc => {
            if out.count == hot {
                d.tr.stats.exit_other_hot += 1;
            }
            return HotAction::None; // (P-B) the side trace would exit at the same allocation again
        }
    }
    let want = if fc_new && !mutants::active("fck_ignored") {
        hot.saturating_mul(d.tr.cfg.limits.fck)
    } else if tf_new {
        hot.saturating_mul(tfck)
    } else {
        hot
    };
    if out.count != want {
        return HotAction::None;
    }
    // N3a (RETF): the room the parent's entry checks promise is relative to the ENTRY frame; a child of a segment-k exit starts in the frame
    // popped `seg_pops` times, `seg_shift` slots lower, with that many more CallInfo nodes behind it
    let (pext, pdep) = child_room(meta.extent, meta.depth, snap.seg_shift, snap.seg_pops);
    side_attempt(
        st,
        ci,
        id,
        ex.snap,
        snap,
        out.entry,
        frame_sides,
        pext,
        pdep,
        want,
    )
}

/// N3a (RETF): the room (stack extent, spare `CallInfo` nodes) a side trace attached to an exit of segment `k` (the entry frame popped `seg_pops` times, `seg_shift`
/// slots lower) may count on, given the parent's entry-relative `extent` / `depth`: the child's coordinates start `seg_shift` slots below the entry frame, and its
/// root has `seg_pops` more `CallInfo` nodes behind it (the nodes of the popped frames exist).
pub fn child_room(extent: u16, depth: u8, seg_shift: u16, seg_pops: u8) -> (u16, u8) {
    if seg_pops == 0 {
        return (extent, depth);
    }
    (
        if mutants::active("retf_extent_unshifted") {
            extent
        } else {
            extent.saturating_add(seg_shift)
        },
        if mutants::active("retf_maxci_unshifted") {
            depth
        } else {
            depth.saturating_add(seg_pops)
        },
    )
}

/// Section 50 (`slink` bit 0): may exit `k` of a trace with metadata `m` take a carry link? The trace is not lazy-aware (E6 links those), keeps the budget
/// in `ra::BUDGET_GPR`, and its assembly marked the exit linkable (`DeferInfo::dl_ok`: a deferred inline stub that continues through its cell, counted only
/// for the hot count) with a patchable `nop` that was not given up.
fn slink_exit_ok(slink: u32, m: &super::exit::ExitMeta, k: usize) -> bool {
    if slink & 3 == 0
        || m.lazy
        || m.vb != super::ra::Loc::G(super::ra::BUDGET_GPR)
        || m.cells.is_null()
    {
        return false;
    }
    let Some(df) = m.defer.as_deref() else {
        return false;
    };
    df.dl_ok.get(k).is_some_and(std::cell::Cell::get)
        && df.patch_at.get(k).copied().unwrap_or(0) != 0
        && !df.failed.get(k).is_none_or(|f| f.get())
}

/// Section 50 (`slink` bit 0): the slots of exit `k` of trace `id` that a side trace attached through a carry link takes over in the registers / spill slots
/// of the exit map: every entry with a static non-constant type whose payload is in a register (not `V7` / `V10`) or a spill slot; the other entries (constants,
/// function slots of virtual frames, booleans and nil, strings of dynamic variant) are stored by the link entry as the stub would. Frames may stay virtual
/// (`ExitSnap::frame_side_ok`). Empty when the exit cannot take a carry link or nothing would be carried. The result is "link only": the exit's stub
/// has no carry path for it (`TraceIr::carry_link`).
fn slink_carry(
    d: &mut JitData,
    id: TrId,
    k: u32,
    snap: &super::exit::ExitSnap,
    virt: bool,
    prelude: bool,
) -> Vec<(u16, super::ir::Ty, super::ir::CarrySrc, bool)> {
    use super::exit::ValSrc;
    use super::ir::{CarrySrc, Ty};
    let slink = d.tr.cfg.limits.slink;
    if slink & 1 == 0
        || (slink & 3 == 3 && !snap.frames.is_empty())
        || prelude
        || !snap.sunk.is_empty()
        || snap.top.is_some()
        || !snap.usable
        || snap.seg_pops != 0
        || snap.slots.is_empty()
        || (!snap.frames.is_empty() && !(virt && snap.frame_side_ok()))
    {
        return Vec::new();
    }
    let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot(id)
    else {
        return Vec::new();
    };
    let Some(m) = t.xmeta.as_ref() else {
        return Vec::new();
    };
    if !slink_exit_ok(d.tr.cfg.limits.slink, m, k as usize) {
        return Vec::new();
    }
    let mut out: Vec<(u16, Ty, CarrySrc, bool)> = Vec::new();
    for s in &snap.slots {
        if snap.slots.iter().filter(|o| o.slot == s.slot).count() != 1 {
            return Vec::new();
        }
        let Some(ty) =
            super::exit::ty_of_tag(s.tag).filter(|t| !matches!(t, Ty::Nil | Ty::False | Ty::True))
        else {
            continue;
        };
        if s.tag == super::exit::TAG_DYN_STR
            || s.tag == super::exit::TAG_DYN_NUM
            || s.slot >= super::ir::SNAP_PSEUDO
            || s.func
        {
            continue;
        }
        let src = match s.src {
            ValSrc::Reg(r) if r != 10 && r != 7 && ty != Ty::Num => CarrySrc::G(r),
            ValSrc::Xmm(x) if ty == Ty::Num => CarrySrc::X(x),
            ValSrc::Spill(n) => CarrySrc::Spill(n),
            ValSrc::Stack(_) => return Vec::new(),
            _ => continue,
        };
        out.push((s.slot, ty, src, !super::exit::tag_store_redundant(snap, s)));
    }
    out
}

/// R1 (`regcarry`): the slots of exit `k` of trace `id` (snapshot `snap`) a side trace may take over in the registers of the exit map, with their types and
/// locations; empty when the exit cannot carry. The parent must have carry cells (`asm::AsmEnv::carry_exits`), the stub must not touch anything the side
/// trace would find changed (no frames, sunk tables, `top`, constants as sources), and every slot needs a static type.
fn carry_slots(
    d: &mut JitData,
    id: TrId,
    _k: u32,
    snap: &super::exit::ExitSnap,
    virt: bool,
    prelude: bool,
) -> Vec<(u16, super::ir::Ty, super::ir::CarrySrc, bool)> {
    use super::exit::ValSrc;
    use super::ir::CarrySrc;
    if !matches!(d.tr.cfg.limits.regcarry, 1 | 2) {
        return census_rej(1);
    }
    if virt || prelude {
        return census_rej(2);
    }
    if !snap.frames.is_empty() {
        return census_rej(3);
    }
    if !snap.sunk.is_empty() {
        return census_rej(4);
    }
    if snap.top.is_some() {
        return census_rej(5);
    }
    if !snap.usable || snap.seg_pops != 0 {
        return census_rej(6);
    }
    if snap.slots.is_empty() {
        return census_rej(7);
    }
    let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot(id)
    else {
        return census_rej(8);
    };
    let Some(m) = t.xmeta.as_ref() else {
        return census_rej(8);
    };
    // (`regcarry=1`: the side trace is only worth a carry entry if the family's root has a third entry for its link to carry into; section 50: or when
    // the exit takes a carry link, which saves the stub's stores and the side trace's loads whatever the side trace links to)
    if d.tr.cfg.limits.regcarry == 1
        && !tr_of(d, t.root).is_some_and(|tp| tp.head(t.head).e3_sig_inst.get() != 0)
        && !(d.tr.cfg.limits.slink & 3 == 1 && slink_exit_ok(d.tr.cfg.limits.slink, m, _k as usize))
    {
        return census_rej(9);
    }
    if m.cells.is_null()
        || t.cells.len() != 2 * m.snaps.len()
        || m.vb != super::ra::Loc::G(super::ra::BUDGET_GPR)
    {
        return census_rej(10);
    }
    let mut out = Vec::new();
    for s in &snap.slots {
        let Some(ty) = super::exit::ty_of_tag(s.tag).filter(|t| {
            !matches!(
                t,
                super::ir::Ty::Nil | super::ir::Ty::False | super::ir::Ty::True
            )
        }) else {
            return census_rej(11);
        };
        if s.tag == super::exit::TAG_DYN_STR
            || s.tag == super::exit::TAG_DYN_NUM
            || s.slot >= super::ir::SNAP_PSEUDO
            || s.func
        {
            return census_rej(12);
        }
        let src = match s.src {
            ValSrc::Reg(r) if r != 10 && r != 7 && (ty != super::ir::Ty::Num) => CarrySrc::G(r),
            ValSrc::Xmm(x) if ty == super::ir::Ty::Num => CarrySrc::X(x),
            ValSrc::Spill(n) => CarrySrc::Spill(n),
            _ => return census_rej(13),
        };
        if out.iter().any(|&(sl, _, _, _)| sl == s.slot) {
            return census_rej(14);
        }
        // (the stub of the carry path stores the entries whose tag the stack does not hold, tag and payload: the flag says "stored by the stub")
        out.push((s.slot, ty, src, !super::exit::tag_store_redundant(snap, s)));
    }
    CENSUS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    out
}

/// Section 154F (census, `RUSTYNAIL_JIT_VERBOSE`): why a side trace attached to an exit does not get the register-carrying entry
/// ([`carry_slots`]); index 0 = carried, 15 = no stub carry but a carry link (`slink`), 16 = neither.
pub static CENSUS: [std::sync::atomic::AtomicU32; 17] =
    [const { std::sync::atomic::AtomicU32::new(0) }; 17];
pub const CENSUS_NAMES: [&str; 17] = [
    "carry-stub",
    "regcarry-off",
    "virtual-or-prelude",
    "frames",
    "sunk-tables",
    "top",
    "unusable-snap-or-segpops",
    "no-slots-in-snap",
    "no-xmeta",
    "root-has-no-e3-and-no-slink",
    "no-cells-or-budget-reg",
    "slot-type-not-static",
    "dyn-or-func-slot",
    "slot-in-stack-or-const",
    "duplicate-slot",
    "carry-link",
    "neither",
];
fn census_rej(i: usize) -> Vec<(u16, super::ir::Ty, super::ir::CarrySrc, bool)> {
    CENSUS[i].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Vec::new()
}

/// R1: the fewest carried (dense) slots a root needs to offer a third entry: with fewer, the `stale` test on each of its exits costs more than the stores and
/// loads a carrying link saves (measured: `mandelbrot` +0.6 %, `richards` +0.8 % with one or two).
pub const CARRY_MIN_SLOTS: usize = 4;

fn side_attempt(
    st: &mut State,
    ci: Ci,
    id: TrId,
    k: u32,
    snap: &super::exit::ExitSnap,
    entry: bool,
    frame_side: bool,
    pextent: u16,
    pdepth: u8,
    per: u32,
) -> HotAction {
    let d = d_of(st);
    let link = SideLink {
        parent: id,
        exit: k,
        prelude: false,
    };
    let mut deferred_mark: Option<u32> = None;
    let (state, nside, prelude) = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => {
            let nside = match d.tr.slot(t.family) {
                Some(Slot {
                    body: Body::Trace(f),
                    ..
                }) => f.nside,
                _ => 0,
            };
            // The exit is the root's entry check and fails about as often as the root is entered (type_entry: every
            // run of the loop fails once and then enters): the side trace becomes the head's prelude, so that the
            // entries it serves do not pass through the failing root entry first. (`entry_ok` counts the successful
            // entries so far, `hot_exit` the failures: at most twice as many successes as failures.)
            let cand = (entry && t.side.is_none() && !mutants::active("prelude_never"))
                .then(|| {
                    tr_of(d, t.root).and_then(|tp| {
                        let h = tp.head(t.head);
                        (h.state.get() == HeadState::Traced
                            && h.trace.get() == Some(id)
                            && h.pre.get() == 0)
                            .then(|| h.entry_ok.get())
                    })
                })
                .flatten();
            // The first time the evidence is the whole history (successes since the root was installed, the loop may
            // have been entered without failing for a long time first: type_entry's first ~200 runs); when it speaks
            // against a prelude the decision waits for one more window of `hot_exit` failures and then looks only at
            // the successes in between.
            let (prelude, defer) = match (cand, t.mark.get(k as usize).copied().flatten()) {
                (Some(ok), None) if u64::from(ok) <= 2 * u64::from(d.tr.cfg.hot_exit) => {
                    (true, None)
                }
                (Some(ok), None) => (false, Some(ok)),
                (Some(ok), Some(m)) => (
                    u64::from(ok.saturating_sub(m)) <= 2 * u64::from(d.tr.cfg.hot_exit),
                    None,
                ),
                (None, _) => (false, None),
            };
            if let Some(ok) = defer {
                // (below, once the borrow of the trace ends)
                deferred_mark = Some(ok);
            }
            vlog(d, || {
                format!(
                    "side attempt exit {k}: entry {entry} root {} prelude {prelude} head {:?}",
                    t.side.is_none(),
                    tr_of(d, t.root).map(|tp| {
                        let h = tp.head(t.head);
                        (
                            h.state.get(),
                            h.trace.get() == Some(id),
                            h.pre.get(),
                            h.entry_ok.get(),
                        )
                    })
                )
            });
            (t.exit_st.get(k as usize).copied(), nside, prelude)
        }
        _ => return HotAction::None,
    };
    if state != Some(SideSt::Free) {
        return HotAction::None;
    }
    // section 160R (`sidedefer`): an exit that has not taken enough exits yet keeps its counter running (no fault); entry exits (preludes) are exempt
    let sd = d.tr.cfg.limits.sidedefer;
    let side_parent =
        matches!(d.tr.slot(id), Some(Slot { body: Body::Trace(t), .. }) if t.side.is_some());
    if sd & 0xF_FFFF != 0
        && (sd & SIDEDEFER_SIDES == 0 || side_parent)
        && ((!prelude && !entry) || mutants::active("sidedefer_prelude_deferred"))
    {
        let hot = per;
        let reports = match d.tr.slot_mut(id) {
            Some(Slot {
                body: Body::Trace(t),
                ..
            }) if (k as usize) < t.sdefer.len() => {
                let c = &mut t.sdefer[k as usize];
                *c = c.saturating_add(1);
                u32::from(*c)
            }
            _ => u32::MAX,
        };
        if sidedefer_waits(sd & 0xF_FFFF, reports, hot) {
            d.tr.stats.side_deferred += 1;
            side_failed(d, link, false, "SideDefer", false);
            return HotAction::None;
        }
    }
    // section 104.1 (`abpred`): the exit's last recording failed deterministically and the trace graph has not changed since: the retry would end
    // the same way (blacklisted like a second identical failure, no recording)
    let epoch = d.tr.epoch;
    if let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot_mut(id)
    {
        if let Some(j) = t.abmem.iter().position(|e| e.0 == k) {
            let same = t.abmem[j].1 == epoch;
            t.abmem.swap_remove(j);
            if same && (k as usize) < t.exit_st.len() {
                black_exit(&mut t.exit_st, &t.exits, k as usize);
                d.tr.stats.abpred_side += 1;
                vlog(d, || {
                    format!("--- abpred: exit {k} of trace slot {} not retried", id.slot)
                });
                return HotAction::None;
            }
        }
    }
    // section 111B-R (`tlpred`): a side recording from this position ended `TooLong` before: this one would run to the same limit
    let tlpred = d.tr.cfg.limits.tlpred;
    let mut tl_leash = false;
    if tlpred & 3 != 0 {
        d.tr.tl_last = Some((id, k, tl_sig(snap, tlpred)));
    }
    if tlpred & 3 != 0 && !d.tr.tl_sigs.is_empty() && !mutants::active("recd_tlpred_never") {
        let sig = tl_sig(snap, tlpred);
        let hit =
            d.tr.tl_sigs
                .iter()
                .any(|e| e.0 == sig && (tlpred & 4 == 0 || e.1 == epoch));
        if hit && tlpred & 8 != 0 {
            tl_leash = true;
            d.tr.stats.tlpred_side += 1;
        } else if hit {
            if let Some(Slot {
                body: Body::Trace(t),
                ..
            }) = d.tr.slot_mut(id)
            {
                if (k as usize) < t.exit_st.len() {
                    black_exit(&mut t.exit_st, &t.exits, k as usize);
                    d.tr.stats.tlpred_side += 1;
                    vlog(d, || {
                        format!(
                            "--- tlpred: exit {k} of trace slot {} not recorded",
                            id.slot
                        )
                    });
                    return HotAction::None;
                }
            }
        }
    }
    // section 76.2 (`sideback`): the exit's last recording failed: wait out the back-off windows (re-armed, no fault, not a side attempt)
    if let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot_mut(id)
    {
        if let Some(w) = t.bwait.get_mut(k as usize) {
            if *w > 0 {
                *w -= 1;
                d.tr.stats.side_backoff += 1;
                side_failed(d, link, false, "BackWait", false);
                return HotAction::None;
            }
        }
    }
    if d.tr.cfg.limits.loopanymax != 0
        && !snap.frames.is_empty()
        && !mutants::active("loopany_guard_never")
    {
        let sites = family_la(d, id);
        // (section 39.2: a report of an exit the `heatside` rule deferred is not another side attempt: it counted at its first report)
        let redeferred = matches!(d.tr.slot(id), Some(Slot { body: Body::Trace(t), .. })
            if t.hdefer.get(k as usize).is_some_and(|&c| heat_redeferred(c)));
        if !sites.is_empty() && !redeferred {
            let (fam, max) = match d.tr.slot(id) {
                Some(Slot {
                    body: Body::Trace(t),
                    ..
                }) => (t.family, d.tr.cfg.limits.loopanymax),
                _ => return HotAction::None,
            };
            let n = match d.tr.slot_mut(fam) {
                Some(Slot {
                    body: Body::Trace(f),
                    ..
                }) => {
                    f.la_sides += 1;
                    f.la_sides
                }
                _ => 0,
            };
            if n > max {
                vlog(d, || {
                    format!("loopany guard: family {fam:?} had {n} side attempts inside callee frames: sites blocked")
                });
                let root_unrolled = matches!(d.tr.slot(fam), Some(Slot { body: Body::Trace(f), .. }) if !f.la.is_empty());
                let plan = la_plan(d.tr.cfg.limits.laprune, root_unrolled);
                let mut victims: Vec<TrId> = Vec::new();
                if plan == LaPlan::Sides {
                    for (i, sl) in d.tr.slots.iter().enumerate() {
                        if let Body::Trace(x) = &sl.body {
                            if la_is_victim(x.family == fam, x.side.is_some(), !x.la.is_empty()) {
                                victims.push(TrId {
                                    slot: i as u32,
                                    gen: sl.gen,
                                });
                            }
                        }
                    }
                }
                for s in sites {
                    super::record::la_block(s);
                }
                d.tr.stats.la_blocked += 1;
                if plan == LaPlan::Sides {
                    vlog(d, || {
                        format!("loopany guard: root of {fam:?} unrolled nothing: pruned side traces {victims:?}, root kept")
                    });
                    if let Some(Slot {
                        body: Body::Trace(f),
                        ..
                    }) = d.tr.slot_mut(fam)
                    {
                        f.la_sides = 0;
                    }
                    if !mutants::active("laprune_never_flushes_sides") {
                        d.tr.stats.la_pruned += victims.len() as u64;
                        d.tr.stats.la_self += u64::from(victims.contains(&id));
                        // (a victim may be the trace whose exit is being handled: `request_flush` defers the retire while the handler runs;
                        // a victim inside the subtree of an earlier victim is stale by then and ignored)
                        for v in victims {
                            request_flush(st, v, FlushWhy::Dep);
                        }
                    }
                } else {
                    d.tr.stats.la_family += 1;
                    request_flush(st, fam, FlushWhy::Ineffective);
                }
                return HotAction::None;
            }
        }
    }
    if let Some(ok) = deferred_mark {
        if let Some(Slot {
            body: Body::Trace(t),
            ..
        }) = d.tr.slot_mut(id)
        {
            t.mark[k as usize] = Some(ok);
        }
        side_failed(d, link, false, "Defer", false);
        return HotAction::None;
    }
    // BUNDLE-G (`chaindepth`): a callee-guard exit at the end of a chain of `chaindepth` links gets no further link
    let cd = d.tr.cfg.limits.chaindepth;
    if cd != 0 && chain_refuse(d, id, k as usize, cd) {
        d.tr.stats.chain_deep += 1;
        side_failed(d, link, true, "ChainDepth", true);
        if let Some(Slot {
            body: Body::Trace(t),
            ..
        }) = d.tr.slot_mut(id)
        {
            black_exit(&mut t.exit_st, &t.exits, k as usize);
        }
        return HotAction::None;
    }
    // K4 (`innerside`): a family whose side recordings keep ending in a loop of an inlined callee frame gets no more of them inside inlined frames
    let lim = d.tr.cfg.limits.innerside;
    if lim != 0 && !snap.frames.is_empty() && !mutants::active("innerside_ignored") {
        let inner = match d.tr.slot(id) {
            Some(Slot {
                body: Body::Trace(t),
                ..
            }) => match d.tr.slot(t.family) {
                Some(Slot {
                    body: Body::Trace(f),
                    ..
                }) => f.side_inner,
                _ => 0,
            },
            _ => 0,
        };
        if inner >= lim {
            side_failed(d, link, true, "InnerFamily", true);
            if let Some(Slot {
                body: Body::Trace(t),
                ..
            }) = d.tr.slot_mut(id)
            {
                black_exit(&mut t.exit_st, &t.exits, k as usize);
            }
            return HotAction::None;
        }
    }
    let mut capped = nside >= d.tr.cfg.limits.maxside && !mutants::active("side_maxside_ignored");
    if capped {
        // BUNDLE-O: the family is full, but an exit that keeps coming back may still get a side trace up to `maxside + polyside`: it is
        // deferred (re-armed, no fault) until it has been reported `polywait` times
        let (poly, wait, cap) = {
            let l = &d.tr.cfg.limits;
            (l.polyside, l.polywait, l.maxside.saturating_add(l.polyside))
        };
        // only exits of a dispatch guard (callee identity, hash node / metatable of a method or field lookup): a polymorphic site; the cold
        // exits of branches / bounds / type checks keep the hard cap (awfy json / queens spent their extra side traces for nothing)
        let deep = snap.frames.len() as u32 >= d.tr.cfg.limits.polyframes
            || mutants::active("polyframes_ignored");
        let hot_family = poly > 0 && nside < cap && deep;
        if hot_family {
            let waited = match d.tr.slot_mut(link.parent) {
                Some(Slot {
                    body: Body::Trace(t),
                    ..
                }) if (k as usize) < t.defer.len() => {
                    let c = &mut t.defer[k as usize];
                    *c = c.saturating_add(1);
                    u32::from(*c) >= wait || mutants::active("polywait_ignored")
                }
                _ => false,
            };
            if waited {
                vlog(d, || {
                    format!("polyside: exit {k} (pc {} frames {}) of {:?} beyond the cap ({nside} side traces in the family)", snap.pc, snap.frames.len(), link.parent)
                });
                capped = false;
            } else {
                side_failed(d, link, false, "PolyWait", false);
                return HotAction::None;
            }
        }
    }
    if capped {
        // section 39.2 (T3, `heatside`): any exit of a full family that keeps coming back may get a side trace up to `maxside + heatside`, within the
        // state's budget: it is deferred (re-armed, no fault) until it has been reported `heatwait` times since the family filled up
        let (extra, wait, budget, maxdepth) = {
            let l = &d.tr.cfg.limits;
            (l.heatside, l.heatwait, l.heatbudget, l.heatdepth)
        };
        if let Some(waited) = heat_side_rule(
            nside,
            d.tr.cfg.limits.maxside,
            extra,
            d.tr.stats.heat_granted,
            budget,
            side_depth(d, link.parent),
            maxdepth,
        )
        .then(|| match d.tr.slot_mut(link.parent) {
            Some(Slot {
                body: Body::Trace(t),
                ..
            }) if (k as usize) < t.hdefer.len() => {
                let c = &mut t.hdefer[k as usize];
                *c = c.saturating_add(1);
                heat_waited(*c, wait)
            }
            _ => false,
        }) {
            if waited {
                d.tr.stats.heat_granted += 1;
                vlog(d, || {
                    format!("heatside: exit {k} (pc {} frames {}) of {:?} beyond the cap ({nside} side traces in the family) depth {}", snap.pc, snap.frames.len(), link.parent, side_depth(d, link.parent))
                });
                capped = false;
            } else {
                side_failed(d, link, false, "HeatWait", false);
                return HotAction::None;
            }
        }
    }
    if capped {
        // the family is full: this exit stays in tier 1 (7.9)
        side_failed(d, link, true, "MaxSide", true);
        if let Some(Slot {
            body: Body::Trace(t),
            ..
        }) = d.tr.slot_mut(id)
        {
            black_exit(&mut t.exit_st, &t.exits, k as usize);
        }
        return HotAction::None;
    }
    // another recording is active, a hook is installed, a global penalty is pending: not now, try again after
    // `hot_exit` more exits (no fault of the exit)
    if d.tr.active.is_some()
        || jit_hooks::rec_active()
        || st.hook_mask() != 0
        || d_of(st).tr.global_pen > 0
    {
        side_failed(d_of(st), link, false, "Busy", false);
        return HotAction::None;
    }
    let Some(start) = d_of(st)
        .tr
        .side_starter
        .or_else(|| DEFAULT_START_SIDE.get().copied())
    else {
        return HotAction::None;
    };
    if frame_side && snap.frame_side_ok() && !snap.frames.is_empty() {
        let sf: Vec<SideFrame> = snap
            .frames
            .iter()
            .map(|f| SideFrame {
                func_slot: f.func_slot,
                nresults: f.nresults,
                call_pc: f.call_pc,
                tail: f.tail,
                mm: f.mm,
            })
            .collect();
        if !super::record::side_frames_supported(st, &sf) {
            // (a metamethod frame of an instruction the recorder does not inline: the path ends the same way next time)
            side_failed(d_of(st), link, true, "FrameKind", true);
            return HotAction::None;
        }
    }
    // Section 218CA (`RUSTYNAIL_JIT_FORMREPLAY`, jit-knobs builds): a side start the logged run never made blacklists the exit
    #[cfg(feature = "jit-knobs")]
    {
        let d = d_of(st);
        let (fl, fp) = formlog_family_head(d, id);
        let a = super::formlog::admit_side(fl, fp, snap.pc, snap.frames.len());
        if a == super::formlog::Admit::Refuse {
            side_failed(d, link, false, "ReplayFail", false);
            return HotAction::None;
        }
        if a == super::formlog::Admit::Veto {
            side_failed(d, link, true, "Replay", true);
            if let Some(Slot {
                body: Body::Trace(t),
                ..
            }) = d.tr.slot_mut(id)
            {
                black_exit(&mut t.exit_st, &t.exits, k as usize);
            }
            return HotAction::None;
        }
    }
    let Ok(rid) = begin_side_recording_ex(st, id, k, prelude) else {
        side_failed(d_of(st), link, false, "Refused", false);
        return HotAction::None;
    };
    // S1: the frames stay virtual; slot numbers are root-relative in every frame, so the exit stub's slots are known
    // for a side trace with frames as well.
    let virt = frame_side && snap.frame_side_ok();
    if virt && !snap.frames.is_empty() {
        d_of(st).tr.stats.side_framed += 1;
    }
    vlog(d_of(st), || {
        format!(
            "side start at exit {k}: frames {} (mm {}) virtual {virt}",
            snap.frames.len(),
            snap.frames.iter().filter(|f| f.mm).count()
        )
    });
    let known: Vec<(u16, super::ir::Ty)> = if snap.frames.is_empty() || virt {
        let mut k: Vec<(u16, super::ir::Ty)> = snap
            .slots
            .iter()
            .filter_map(|s| super::exit::ty_of_tag(s.tag).map(|t| (s.slot, t)))
            .collect();
        // A1: the slots the exit leaves alone still hold the type of the parent's unmodified `SLOAD` of them
        // (a prelude is entered through the head's dispatch cell, not through the exit: nothing the parent's entry checks passed is known)
        for &(slot, t) in snap
            .ents
            .iter()
            .filter(|_| !prelude || mutants::active("tagskip_entry_fail"))
        {
            // (section 108.1: a slot the exit restores is never the parent's `SLOAD`'s, also when its tag is not static: a dynamic number is an integer
            // or a float by its kind)
            if !k.iter().any(|&(s, _)| s == slot)
                && (!snap.slots.iter().any(|s| {
                    s.slot == slot
                        && matches!(
                            s.tag,
                            super::exit::TAG_DYN_NUM
                                | super::exit::TAG_DYN_STR
                                | super::exit::TAG_NEG_INT
                        )
                }))
            {
                k.push((slot, t));
            }
        }
        k
    } else {
        Vec::new()
    };
    let (consts, aliases, mem): (
        Vec<(u16, super::ir::Ty, u64)>,
        Vec<(u16, u16)>,
        super::exit::SideMemFacts,
    ) = if !prelude && (snap.frames.is_empty() || virt) && snap.sunk.is_empty() {
        let from_ir = match d_of(st).tr.slot(id) {
            Some(Slot {
                body: Body::Trace(t),
                ..
            }) => t
                .xmeta
                .as_ref()
                .and_then(|m| m.snaps.side_facts(k as usize, snap)),
            _ => None,
        };
        if let Some(triple) = from_ir {
            triple
        } else {
            use super::exit::{ValSrc, TAG_DYN_NUM, TAG_DYN_STR, TAG_NEG_INT};
            let mut cs = Vec::new();
            let mut al: Vec<(u16, u16)> = Vec::new();
            let mut groups: Vec<(u8, ValSrc, u16)> = Vec::new();
            let mut next_gid = 0u16;
            for s in &snap.slots {
                if s.slot >= super::ir::SNAP_PSEUDO
                    || matches!(s.tag, TAG_DYN_NUM | TAG_DYN_STR | TAG_NEG_INT)
                {
                    continue;
                }
                let Some(ty) = super::exit::ty_of_tag(s.tag) else {
                    continue;
                };
                match s.src {
                    ValSrc::Imm(bits) => {
                        if matches!(
                            ty,
                            super::ir::Ty::Nil
                                | super::ir::Ty::False
                                | super::ir::Ty::True
                                | super::ir::Ty::Int
                                | super::ir::Ty::Num
                                | super::ir::Ty::Lfn
                                | super::ir::Ty::Lcf
                                | super::ir::Ty::Tab
                                | super::ir::Ty::ShrStr
                        ) {
                            cs.push((s.slot, ty, bits));
                        }
                    }
                    ValSrc::Stack(a) => {
                        let gid = match groups
                            .iter()
                            .find(|&&(t, src, _)| t == s.tag && src == ValSrc::Stack(a))
                        {
                            Some(&(_, _, g)) => g,
                            None => {
                                let g = next_gid;
                                next_gid = next_gid.saturating_add(1);
                                groups.push((s.tag, ValSrc::Stack(a), g));
                                if a < super::ir::SNAP_PSEUDO
                                    && snap.seg_pops == 0
                                    && snap.ents.iter().any(|&(sl, _)| sl == a)
                                    && !snap.slots.iter().any(|x| x.slot == a)
                                {
                                    al.push((a, g));
                                }
                                g
                            }
                        };
                        al.push((s.slot, gid));
                    }
                    ValSrc::Reg(_) | ValSrc::Xmm(_) | ValSrc::Spill(_) => {
                        let gid = match groups
                            .iter()
                            .find(|&&(t, src, _)| t == s.tag && src == s.src)
                        {
                            Some(&(_, _, g)) => g,
                            None => {
                                let g = next_gid;
                                next_gid = next_gid.saturating_add(1);
                                groups.push((s.tag, s.src, g));
                                g
                            }
                        };
                        al.push((s.slot, gid));
                    }
                }
            }
            let mut counts = vec![0u16; next_gid as usize];
            for &(_, g) in &al {
                counts[g as usize] = counts[g as usize].saturating_add(1);
            }
            al.retain(|&(_, g)| counts[g as usize] >= 2);
            (cs, al, super::exit::SideMemFacts::default())
        }
    } else {
        (Vec::new(), Vec::new(), super::exit::SideMemFacts::default())
    };
    let ci = if snap.frames.is_empty() || virt {
        ci
    } else {
        st.ci()
    };
    let frames: Vec<SideFrame> = if virt {
        snap.frames
            .iter()
            .map(|f| SideFrame {
                func_slot: f.func_slot,
                nresults: f.nresults,
                call_pc: f.call_pc,
                tail: f.tail,
                mm: f.mm,
            })
            .collect()
    } else {
        Vec::new()
    };
    let fretry;
    let sretry;
    let ubump = {
        let d = d_of(st);
        let (last, fails) = match d.tr.slot(id) {
            Some(Slot {
                body: Body::Trace(t),
                ..
            }) => (
                t.last.get(k as usize).copied().flatten(),
                t.fails.get(k as usize).copied().map_or(0, u32::from),
            ),
            _ => (None, 0),
        };
        let retry = matches!(last, Some("SideShort" | "Recursion"));
        fretry = fretry_due(d.tr.cfg.limits.fretry, last, !frames.is_empty());
        // (bit 8 of `sretry`: also exits inside inlined frames, which `fretry` covers otherwise)
        sretry = (d.tr.cfg.limits.sretry & 256 != 0 || frames.is_empty())
            && sretry_free(d.tr.cfg.limits.sretry & 255, last, fails);
        let base = if d.tr.cfg.limits.sbump != 0
            && retry
            && !frames.is_empty()
            && !mutants::active("sbump_never")
        {
            d.tr.cfg.limits.sbump
        } else {
            0
        };
        base + sbump2_extra(d.tr.cfg.limits.sbump2, last, fails, !frames.is_empty())
    };
    let no_retf = matches!(d_of(st).tr.slot(id), Some(Slot { body: Body::Trace(t), .. }) if t.noretf.get(k as usize).copied().unwrap_or(false));
    let inner_ret = d_of(st).tr.cfg.limits.innerlink & 2 != 0 && family_linked_in(d_of(st), id);
    let mut carry = carry_slots(d_of(st), id, k, snap, virt, prelude);
    // Section 50: an exit that cannot carry through its stub may still carry through a link
    let mut carry_link = false;
    if carry.is_empty() {
        carry = slink_carry(d_of(st), id, k, snap, virt, prelude);
        carry_link = !carry.is_empty();
        CENSUS[if carry_link { 15 } else { 16 }].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    // Section 52 (`resink`): the sunk tables of the exit are replayed into the side trace (the parent has replay cells: it was compiled with the knob on)
    let replay = {
        let d = d_of(st);
        let has_rcells = matches!(d.tr.slot(id), Some(Slot { body: Body::Trace(t), .. }) if t.rcells.len() > k as usize);
        // (section 191AZ, diagnostic tally of the verdict, in the order of the conditions below)
        #[cfg(feature = "jit-knobs")]
        if super::sink::diag::on() && !snap.sunk.is_empty() {
            let why = if d.tr.cfg.limits.resink == 0 {
                "resink-off"
            } else if !has_rcells {
                "parent-has-no-replay-cells"
            } else if prelude {
                "prelude"
            } else if !carry.is_empty() {
                "carry-taken"
            } else if !(snap.frames.is_empty() || virt) {
                "frames-not-virtual"
            } else if d.tr.cfg.opts.emurun || d.tr.cfg.opts.emuverify {
                "emu"
            } else {
                match super::exit::replay_tabs_why(snap) {
                    Ok(_) => "replayed",
                    Err(e) => e,
                }
            };
            super::sink::diag::side_ctx(snap, why);
        }
        if d.tr.cfg.limits.resink != 0
            && has_rcells
            && !prelude
            && carry.is_empty()
            && (snap.frames.is_empty() || virt)
            && !d.tr.cfg.opts.emurun
            && !d.tr.cfg.opts.emuverify
        {
            super::exit::replay_tabs(snap).unwrap_or_default()
        } else {
            Vec::new()
        }
    };
    let (parent_lazy, parent_root, parent_v3) = match d_of(st).tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => t.xmeta.as_ref().map_or((false, 0, false), |m| {
            (m.lazy, m.root_code as usize, m.v3_rerec)
        }),
        _ => (false, 0, false),
    };
    match start(
        st,
        ci,
        rid,
        &SideStart {
            parent_lazy,
            parent_root,
            parent_v3,
            pc: snap.pc,
            known,
            consts,
            aliases,
            mem,
            prelude,
            frames,
            max_extent: pextent,
            max_ci: pdepth,
            ubump,
            fretry,
            sretry,
            no_retf,
            inner_ret,
            carry,
            carry_link,
            replay,
            leash: tl_leash,
        },
    ) {
        Some(rem) => HotAction::Interp(rem),
        None => {
            vlog(d_of(st), || {
                format!(
                    "side start refused at exit {k} (frames {})",
                    snap.frames.len()
                )
            });
            abort_transient(st, rid, "StartRefused");
            HotAction::None
        }
    }
}

/// T9 (`innerlink` bit 1): is the head of the family root of trace `id` the target of a root trace's frame-linking exit?
fn family_linked_in(d: &JitData, id: TrId) -> bool {
    let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot(id)
    else {
        return false;
    };
    let fam = t.family;
    match d.tr.slot(fam) {
        Some(Slot {
            body: Body::Trace(f),
            ..
        }) if f.side.is_none() => tr_of(d, f.root)
            .is_some_and(|tp| f.head < tp.heads().len() && tp.head(f.head).linked_in.get()),
        _ => false,
    }
}

/// T9 (`innerlink` bit 3): is head `pc` of `pr` the target of a root trace's frame-linking exit ([`HeadData::linked_in`])?
pub fn head_linked_in(st: &mut State, pr: ProtoRef, pc: u32) -> bool {
    let am = active_member(st, pr);
    with_tr(st, pr, |tp| {
        tp.head_index_in(pc, am)
            .is_some_and(|i| tp.head(i).linked_in.get())
    })
    .unwrap_or(false)
}

/// Section 78.7 (`stitch` bit 6): marks the continuation head at `pc` of `pr` as fed by a stitching exit.
pub fn mark_stitch_fed(st: &mut State, pr: ProtoRef, pc: u32) {
    let _ = with_tr(st, pr, |tp| {
        if let Some(i) = tp.head_index(pc) {
            if tp.is_cont_head(pc) {
                tp.head(i).stitch_fed.set(true);
            }
        }
    });
}

/// Section 78.7 (`stitch` bit 6): hot firings a fed continuation head waits before its first recording (it must stay hot behind the stitch).
pub const STITCH_FED_FIRES: u8 = 6;

/// Section 78.7: counts a hot firing of the fed continuation head at `pc`; true once it has fired [`STITCH_FED_FIRES`] times.
pub fn fed_fire(st: &mut State, pr: ProtoRef, pc: u32, need: u8) -> bool {
    with_tr(st, pr, |tp| {
        tp.head_index(pc).is_some_and(|i| {
            let h = tp.head(i);
            let n = h.fed_fires.get().saturating_add(1);
            h.fed_fires.set(n);
            n > need
        })
    })
    .unwrap_or(false)
}

/// Section 78.7 (`stitch` bit 6): is the continuation head at `pc` of `pr` fed by a stitching exit?
pub fn head_stitch_fed(st: &mut State, pr: ProtoRef, pc: u32) -> bool {
    with_tr(st, pr, |tp| {
        !tp.recursive.get()
            && !tp.selfref.get()
            && tp
                .head_index(pc)
                .is_some_and(|i| tp.head(i).stitch_fed.get())
    })
    .unwrap_or(false)
}

/// Section 78.1 (`stitch`): counts an installed trace by the bits of `Recorded::stitch_use`.
pub fn note_stitch_use(st: &mut State, used: u8) {
    let d = d_of(st);
    for (k, c) in d.tr.stats.stitch_use.iter_mut().enumerate() {
        *c += u64::from(used >> k & 1);
    }
}

/// Records whether an installed trace is looped and (for a side trace) its link target `(proto_ref, target_pc)`.
pub fn set_trace_loop_info(
    st: &mut State,
    id: TrId,
    looped: bool,
    link_target: Option<(ProtoRef, u32)>,
) {
    if let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d_of(st).tr.slot_mut(id)
    {
        t.looped = looped;
        t.link_target = link_target.map(|(pr, pc)| (pr.0, pc));
    }
}

/// T9 (`innerlink`): counts an installed trace of bit 0 (`link`) / bit 1 (`ret`).
pub fn note_inner(st: &mut State, link: bool, ret: bool) {
    let d = d_of(st);
    d.tr.stats.inner_links += u64::from(link);
    d.tr.stats.inner_rets += u64::from(ret);
}

/// T9 (`innerlink`): a root trace that ends with a frame-linking exit into head `pc` of `pr` was installed.
/// The first time (bit 1 on): the exits of that head's family that were blacklisted after side recordings ended at the root `RETURN`
/// (`LeaveFrame`: the pop the return half now allows was refused) try again with fresh counters.
pub fn mark_linked_in(st: &mut State, pr: ProtoRef, pc: u32) {
    let am = active_member(st, pr);
    let fam = with_tr(st, pr, |tp| {
        tp.head_index_in(pc, am).and_then(|i| {
            let h = tp.head(i);
            let first = !h.linked_in.replace(true);
            first.then(|| h.trace.get())
        })
    })
    .flatten();
    let d = d_of(st);
    d.tr.stats.inner_heads += u64::from(fam.is_some());
    let fam = fam.flatten();
    let Some(fam) = fam.filter(|_| d.tr.cfg.limits.innerlink & 2 != 0) else {
        return;
    };
    if mutants::active("innerret_no_wake") {
        return;
    }
    let mut woken = 0u64;
    for sl in d.tr.slots.iter_mut() {
        if let Body::Trace(t) = &mut sl.body {
            if t.family != fam {
                continue;
            }
            for k in 0..t.exit_st.len() {
                if t.exit_st[k] == SideSt::Black && t.last[k] == Some("LeaveFrame") {
                    t.exit_st[k] = SideSt::Free;
                    t.fails[k] = 0;
                    t.last[k] = None;
                    t.exits[k].set(0);
                    woken += 1;
                }
            }
        }
    }
    d.tr.stats.inner_woken += woken;
}

/// F2b: counts an installed nest root (a root trace that ends with a link).
pub fn note_side_frame_link(st: &mut State) {
    d_of(st).tr.stats.side_frame_links += 1;
}

pub fn note_nest(st: &mut State, frame: bool) {
    if frame {
        d_of(st).tr.stats.frame_links += 1;
    } else {
        d_of(st).tr.stats.nest_installed += 1;
    }
}

/// J1-1: counts the fused `HREFK`+`HLOAD` pairs of an installed trace.
pub fn note_hk_fused(st: &mut State, n: u32, split: u32) {
    d_of(st).tr.stats.hk_fused += u64::from(n);
    d_of(st).tr.stats.hk_split += u64::from(split);
}

/// Section 43.1 (TR24c): counts an in-place `Unstable` restart of a root recording.
pub fn note_restart(st: &mut State) {
    d_of(st).tr.stats.restarts += 1;
}

/// Section 116.3 (`gcdefer`): a poll exit of trace `id` that only took a deferred collector step continues at its head's tier-1 label, whose
/// entry into the family's root counts one more successful entry: taken back here, so that the entry statistics (and the policies that
/// read them) are those of a run whose collector steps fell elsewhere.
pub fn uncount_resume_entry(st: &mut State, id: TrId, pc: u32, frameless: bool) -> usize {
    let d = d_of(st);
    let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot(id)
    else {
        return 0;
    };
    let (root, head) = (t.root, t.head);
    if let Some(tp) = tr_of(d, root) {
        let h = tp.head(head);
        // section 122B.1: the poll of a loop head (or of a link into it) re-enters the root's entry directly when the root is installed there;
        // a landing at the head's tier-1 label would run one iteration in tier 1, whose calls count entries of other heads
        let direct = if frameless
            && h.pc == pc
            && h.trace.get().is_some()
            && d.tr.cfg.limits.gcdefer & 2 != 0
        {
            h.entry.get()
        } else {
            0
        };
        h.entry_ok.set(h.entry_ok.get().saturating_sub(1));
        return direct;
    }
    0
}

/// F2b: counts an installed stitching trace.
pub fn note_stitch(st: &mut State) {
    d_of(st).tr.stats.stitches += 1;
}

/// P-M3: is the head at `pc` of `pr` a continuation head?
pub fn head_is_cont(st: &mut State, pr: ProtoRef, pc: u32) -> bool {
    let d = d_of(st);
    tr_of(d, pr.0).is_some_and(|tp| tp.is_cont_head(pc))
}

/// R2: `RUSTYNAIL_JIT_VERBOSE=3` prints the pc and opcode of every recording abort (a debugging aid).
pub fn verbose_aborts() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("RUSTYNAIL_JIT_VERBOSE").is_ok_and(|v| v == "3"))
}

/// J2-2: is the recording `id` (root or side) one of a family whose root head is recorded with the deep limits?
pub fn rec_deep(st: &mut State, id: TrId) -> bool {
    let d = d_of(st);
    let Some(Slot {
        body: Body::Rec(r), ..
    }) = d.tr.slot(id)
    else {
        return false;
    };
    let (root, head) = (r.root, r.head);
    let deep = tr_of(d, root).is_some_and(|tp| tp.head_deep(head));
    if deep {
        d.tr.stats.deep_recs += 1;
    }
    deep
}

/// Section 77.15: may a native self-call of `pr` be compiled (not after a `RETF` popped into its lazy-aware frames, see `TrProto::retf_pin`)?
pub fn retf_pinned(st: &mut State, pr: ProtoRef) -> bool {
    let d = d_of(st);
    tr_of(d, pr.0).is_some_and(|tp| tp.retf_pin.get() && tp.lazy.get())
}

/// R2: a native self-call of `pr` was recorded.
pub fn mark_recursive(st: &mut State, pr: ProtoRef) {
    let d = d_of(st);
    if let Some(tp) = tr_of(d, pr.0) {
        tp.recursive.set(true);
    }
}

/// K6: the closure being started at `pr` reaches itself through an upvalue.
pub fn mark_selfref(st: &mut State, pr: ProtoRef) {
    let d = d_of(st);
    if let Some(tp) = tr_of(d, pr.0) {
        tp.selfref.set(true);
    }
}

/// E1: the unroll factor of a function-entry recording of `pr` at `pc` (1 = none; see [`TrProto::unroll_k`]).
pub fn unroll_k(st: &mut State, pr: ProtoRef, pc: u32) -> u32 {
    let d = d_of(st);
    let (mode, k) = (d.tr.cfg.limits.recunroll, d.tr.cfg.limits.unrollk);
    if pc != 0 || mode == 0 {
        return 1;
    }
    let lazyloop = d.tr.cfg.limits.lazyloop;
    tr_of(d, pr.0).map_or(1, |tp| tp.unroll_k_loops(mode, k, lazyloop))
}

/// E4 (`lazyloop`, section 35.1): is the first root trace of a candidate prototype with loops one that makes it lazy-aware? Its function-entry
/// trace (`pc == 0`) ending in a native self-call, without `RETF` segments. A first trace that is a loop or a leaf path keeps the family eager:
/// its regions would end at every call (the leaves return through exits) and a lazy region pays its completion at every leave.
pub fn lazy_loop_rule(pc: u32, rec_call: bool, retf: bool) -> bool {
    (pc == 0 && rec_call && !retf) || mutants::active("lazyloop_decide_any")
}

/// E2 (`idfold`): whether `idfold_decide` has not yet decided for `pr`.
pub fn idfold_pending(st: &mut State, pr: ProtoRef) -> bool {
    let d = d_of(st);
    d.tr.cfg.limits.idfold != 0 && tr_of(d, pr.0).is_some_and(|tp| tp.idfold_st.get() == 0)
}

/// E2 (`idfold`, section 34.3): the decision, once per prototype, at the first function-entry or continuation recording of a lazy-aware prototype
/// that has no trace yet: folding is on when the running closure reaches itself through upvalue `self_uv` and the prototype has no `SETUPVAL` of
/// its own (it would only trip the family rule); otherwise off for good. A prototype that has a trace already stays off (its traces have no
/// checked entries).
pub fn idfold_decide(st: &mut State, pr: ProtoRef, self_uv: Option<u8>, has_setupval: bool) {
    let d = d_of(st);
    if d.tr.cfg.limits.idfold == 0 {
        return;
    }
    let Some(tp) = tr_of(d, pr.0) else {
        return;
    };
    if tp.idfold_st.get() != 0 {
        return;
    }
    // (no installed trace of the prototype: the heads' `trace` fields also name the recording being started)
    let untraced = !d
        .tr
        .slots
        .iter()
        .any(|sl| matches!(&sl.body, Body::Trace(t) if t.root == pr.0));
    vlog(d, || {
        format!(
            "--- idfold: proto:{} self upvalue {self_uv:?} lazy {} untraced {untraced} setupval {has_setupval}",
            tp.line,
            tp.lazy.get()
        )
    });
    match self_uv {
        Some(n) if tp.lazy.get() && untraced && !has_setupval => {
            tp.idfold_uv.set(n);
            tp.idfold_st.set(1);
        }
        _ => tp.idfold_st.set(2),
    }
}

/// E2: what a recording / compile of `pr` gets: the self upvalue to fold (`Some` while folding is on), and the self upvalue the region's checks
/// verify (`Some` while folding is on or a folded trace of the prototype is installed).
pub fn idfold_cfg(st: &mut State, pr: ProtoRef) -> (Option<u8>, Option<u8>) {
    let d = d_of(st);
    if d.tr.cfg.limits.idfold == 0 {
        return (None, None);
    }
    tr_of(d, pr.0).map_or((None, None), |tp| {
        let n = tp.idfold_uv.get();
        let on = tp.idfold_st.get() == 1;
        let ident = on || tp.idfold_live.get() > 0;
        (on.then_some(n), ident.then_some(n))
    })
}

/// E2: the family rule caught a trace with an upvalue store in a family under the region invariant (the recording is refused): folding goes off
/// for good and every family that holds a folded trace is doomed (flushed at its next hot exit through the handler, like the code-growth rule of
/// E1); once none is left, traces with upvalue stores install as before.
pub fn idfold_ban(st: &mut State, pr: ProtoRef) {
    let d = d_of(st);
    d.tr.stats.idfold_ustore += 1;
    let Some(tp) = tr_of(d, pr.0) else {
        return;
    };
    if tp.idfold_st.get() == 1 {
        tp.idfold_st.set(2);
        d.tr.stats.idfold_banned += 1;
    }
    let fams: Vec<TrId> =
        d.tr.slots
            .iter()
            .filter_map(|sl| match &sl.body {
                Body::Trace(t) if t.root == pr.0 && t.idfold => Some(t.family),
                _ => None,
            })
            .collect();
    for f in fams {
        if let Some(Slot {
            body: Body::Trace(t),
            ..
        }) = d.tr.slot_mut(f)
        {
            t.unroll_doom = true;
        }
    }
}

/// E1: the code-growth rule (section 34.2). A side trace was just installed in `family`; when the family's root is an unrolled function-entry
/// trace and the family (the root and every side trace) holds more than `unrollcode` IR instructions, the prototype is demoted to `k = 1`
/// (adaptive mode) and the family is flushed (re-recorded without unrolling, no penalty): the unrolled levels duplicate the leaf and down-recursion
/// side traces once per level, which costs instruction-cache misses when they are large (`awfy/towers`: L1i misses x3.2, cycles +36 %).
pub fn unroll_code_rule(st: &mut State, id: TrId) -> bool {
    let d = d_of(st);
    let (family, root) = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) if t.side.is_some() => (t.family, t.root),
        _ => return false,
    };
    let lim = d.tr.cfg.limits.unrollcode;
    if d.tr.cfg.limits.recunroll != 1 || lim == 0 || mutants::active("h9_code_rule_never") {
        return false;
    }
    let unrolled =
        matches!(d.tr.slot(family), Some(Slot { body: Body::Trace(f), .. }) if f.unrolled);
    if unrolled
        && matches!(d.tr.slot(family), Some(Slot { body: Body::Trace(f), .. }) if f.unroll_doom)
    {
        return false;
    }
    if !unrolled {
        return false;
    }
    let bytes: usize =
        d.tr.slots
            .iter()
            .filter_map(|sl| match &sl.body {
                Body::Trace(t) if t.family == family => Some(t.weight as usize),
                _ => None,
            })
            .sum();
    vlog(d, || {
        format!(
            "--- unroll: family slot {} weight {bytes} IR instructions",
            family.slot
        )
    });
    if bytes <= lim as usize {
        return false;
    }
    let Some(tp) = tr_of(d, root) else {
        return false;
    };
    if !tp.unroll_demote(UnrollDemote::Code) {
        return false;
    }
    d.tr.stats.unroll_demoted += 1;
    vlog(d, || {
        format!(
            "--- unroll: proto:{} demoted to k = 1 (family weight {bytes} > {lim} IR instructions)",
            tp.line
        )
    });
    // (the flush itself waits for the next exit of the family through the handler, `unroll_doom_check`: flushing here, at the end of a side
    // trace's pipeline, is not a safe point for a lazy-aware family, see section 34.2)
    if let Some(Slot {
        body: Body::Trace(f),
        ..
    }) = d.tr.slot_mut(family)
    {
        f.unroll_doom = true;
    }
    true
}

/// E1: called by the exit handler for a hot exit of trace `id` (`exit_hot_policy`): when its family was doomed by the code-growth rule, the family is flushed now
/// (deferred to the graveyard while the handler runs, like every policy flush of the handler). True: flushed.
pub fn unroll_doom_check(st: &mut State, id: TrId) -> bool {
    let d = d_of(st);
    let family = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => t.family,
        _ => return false,
    };
    let doomed =
        matches!(d.tr.slot(family), Some(Slot { body: Body::Trace(f), .. }) if f.unroll_doom);
    if !doomed || mutants::active("h9_doom_never") {
        return false;
    }
    d.tr.stats.unroll_flushed += 1;
    request_flush(st, family, FlushWhy::Unroll);
    true
}

/// E1: an unrolled function-entry trace of `pr` is being installed.
pub fn unroll_ok(st: &mut State, pr: ProtoRef) {
    let d = d_of(st);
    if let Some(tp) = tr_of(d, pr.0) {
        tp.on_unroll_ok();
    }
}

/// BUNDLE-K L1: are the traces of `pr` lazy-aware?
pub fn proto_lazy(st: &mut State, pr: ProtoRef) -> bool {
    let d = d_of(st);
    tr_of(d, pr.0).is_some_and(|tp| tp.lazy.get())
}

/// E4 (`lazyloop`, section 35.1): the lazy decision of a candidate prototype with loops, at the compile of its first root trace (any head). It
/// becomes lazy-aware when that trace is its function-entry trace ending in a native self-call (`on`) and no trace of it is installed; otherwise it
/// stays eager for good (a family whose first trace is a loop or a leaf path ends its regions at every call: the leaves return through exits, and
/// a lazy region pays its completion at every leave, section 35.3). The heads' `rec` / `e2` cells follow the new mode (`set_rec`).
pub fn lazy_loop_decide(st: &mut State, pr: ProtoRef, pc: u32, on: bool) {
    let d = d_of(st);
    let Some(tp) = tr_of(d, pr.0) else {
        return;
    };
    if tp.lazy_st.get() != LAZY_CAND {
        return;
    }
    let untraced = !d
        .tr
        .slots
        .iter()
        .any(|sl| matches!(&sl.body, Body::Trace(t) if t.root == pr.0));
    let on = on && d.tr.cfg.limits.lazyloop != 0;
    let lazy = tp.lazy_loop_decide(on, untraced);
    vlog(d, || {
        format!(
            "--- lazyloop: proto:{} pc {pc} untraced {untraced} -> {}",
            tp.line,
            if lazy { "lazy" } else { "eager" }
        )
    });
    if lazy {
        d.tr.stats.lazyloop_on += 1;
    }
}

/// Section 86.2 (`lazydec` bit 0): the E4 decision for a loop-free prototype that is lazy-aware by the static rule, at the compile of its first root trace
/// (`on`: that trace is the function-entry trace ending in a native self-call; `folded`: it folds by the region invariants, `idfold` / `midfold`, which
/// only a lazy-aware family may). Not `on`, nothing folded, no trace of it installed and never recursive: eager for good (its heads' cells follow).
/// Section 124B.1: counts a lazy-aware side recording that starts its own region (`foreign == false`) or was refused (`LazyForeign`).
pub fn count_lazy_side(st: &mut State, foreign: bool) {
    let s = &mut d_of(st).tr.stats;
    if foreign {
        s.lazy_foreign += 1;
    } else {
        s.lazy_side_region += 1;
    }
}

pub fn lazy_static_decide(st: &mut State, pr: ProtoRef, on: bool, folded: bool) {
    let d = d_of(st);
    if d.tr.cfg.limits.lazydec & 1 == 0 {
        return;
    }
    let Some(tp) = tr_of(d, pr.0) else {
        return;
    };
    if tp.lazy_st.get() != LAZY_STATIC || !tp.lazy.get() || on || folded || tp.recursive.get() {
        return;
    }
    let untraced = !d
        .tr
        .slots
        .iter()
        .any(|sl| matches!(&sl.body, Body::Trace(t) if t.root == pr.0));
    if !untraced {
        return;
    }
    tp.lazy_st.set(LAZY_OFF);
    tp.lazy.set(false);
    for h in tp.heads() {
        h.lazy.set(false);
        h.set_rec();
    }
    d.tr.stats.lazydec_off += 1;
}

/// E4: is `pr` an undecided lazy candidate (a prototype with loops whose first root trace is not compiled yet)?
pub fn proto_lazy_cand(st: &mut State, pr: ProtoRef) -> bool {
    let d = d_of(st);
    tr_of(d, pr.0).is_some_and(|tp| tp.lazy_st.get() == LAZY_CAND)
}

/// E5 (`midfold`, section 35.4): the decision, once per prototype, at its first recording (any head) while it is lazy-aware or a lazy candidate
/// with loops and has no trace yet. `key`: (constant index, key address, `__index` name address) of the method key (`SELF A 0 K` of the
/// prototype whose lookup on the running frame's register 0 is the running closure, register 0 never written nor captured: see `driver_start`).
/// Otherwise off for good.
pub fn midfold_decide(st: &mut State, pr: ProtoRef, key: Option<(u32, u64, u64)>) {
    let d = d_of(st);
    if d.tr.cfg.limits.midfold == 0 {
        return;
    }
    let Some(tp) = tr_of(d, pr.0) else {
        return;
    };
    if tp.midfold_st.get() != 0 {
        return;
    }
    let untraced = !d
        .tr
        .slots
        .iter()
        .any(|sl| matches!(&sl.body, Body::Trace(t) if t.root == pr.0));
    let lazyish = if d.tr.cfg.limits.midfold >= 2 {
        tp.lazy.get() || tp.lazy_st.get() == LAZY_CAND
    } else {
        tp.lazy_st.get() == LAZY_CAND
    };
    vlog(d, || {
        format!(
            "--- midfold: proto:{} key {key:x?} lazy {lazyish} untraced {untraced}",
            tp.line
        )
    });
    match key {
        Some((c, k, i)) if lazyish && untraced => {
            tp.midfold_kidx.set(c);
            tp.midfold_key.set(k);
            tp.midfold_idx.set(i);
            tp.midfold_st.set(1);
        }
        _ => tp.midfold_st.set(2),
    }
}

/// Section 75.12 (`mfkeys`): stores the other method keys of a family whose E5 decision just turned folding on (nothing when it did not).
pub fn midfold_set_extra(st: &mut State, pr: ProtoRef, x: Vec<(u32, u64, u64, u64)>) {
    let d = d_of(st);
    if d.tr.cfg.limits.mfkeys == 0 {
        return;
    }
    let cst = d.tr.cfg.limits.mfconst != 0;
    if let Some(tp) = tr_of(d, pr.0) {
        if tp.midfold_st.get() == 1 && tp.midfold_x.borrow().is_empty() {
            *tp.midfold_xv.borrow_mut() = x.iter().map(|e| if cst { e.3 } else { 0 }).collect();
            *tp.midfold_x.borrow_mut() = x.into_iter().map(|e| (e.0, e.1, e.2)).collect();
        }
    }
}

/// Section 79.10 (`mfconst`): the extra method keys of `pr` whose value the region check fixes: (constant index, closure address); `None`: none.
pub fn mfconst_vals(st: &mut State, pr: ProtoRef) -> Option<std::rc::Rc<Vec<(u32, u64)>>> {
    let d = d_of(st);
    if d.tr.cfg.limits.mfkeys == 0 || d.tr.cfg.limits.mfconst == 0 {
        return None;
    }
    let tp = tr_of(d, pr.0)?;
    let v: Vec<(u32, u64)> = tp
        .midfold_x
        .borrow()
        .iter()
        .zip(tp.midfold_xv.borrow().iter())
        .filter(|(_, &a)| a != 0)
        .map(|(e, &a)| (e.0, a))
        .collect();
    (!v.is_empty()).then(|| std::rc::Rc::new(v))
}

/// Section 79.10: a region check of `pr` found an extra method with another value than the fixed one: every trace of the prototype is flushed
/// (they may use the old closure as a constant) and the values are no longer fixed (the recordings load them, as `mfkeys` without `mfconst`).
pub fn mfconst_stale_flush(st: &mut State, pr: ProtoRef) {
    let d = d_of(st);
    let Some(tp) = tr_of(d, pr.0) else {
        return;
    };
    if !tp.midfold_xstale.get() {
        return;
    }
    tp.midfold_xstale.set(false);
    tp.midfold_xv.borrow_mut().iter_mut().for_each(|a| *a = 0);
    let ids: Vec<TrId> =
        d.tr.slots
            .iter()
            .enumerate()
            .filter_map(|(k, sl)| match &sl.body {
                Body::Trace(t) if t.root == pr.0 && t.side.is_none() => Some(TrId {
                    slot: k as u32,
                    gen: sl.gen,
                }),
                _ => None,
            })
            .collect();
    vlog(d, || {
        format!(
            "mfconst: an extra method was rebound: flush {} roots",
            ids.len()
        )
    });
    for id in ids {
        request_flush(st, id, FlushWhy::Unsink);
    }
}

/// Section 75.12: the other method keys of `pr` (empty: none, or `mfkeys` off).
pub fn midfold_extra(st: &mut State, pr: ProtoRef) -> Vec<(u32, u64, u64)> {
    let d = d_of(st);
    if d.tr.cfg.limits.mfkeys == 0 {
        return Vec::new();
    }
    tr_of(d, pr.0).map_or(Vec::new(), |tp| tp.midfold_x.borrow().clone())
}

/// E5: is the decision of `pr` still pending (the key search of `driver_start` runs only then)?
pub fn midfold_pending(st: &mut State, pr: ProtoRef) -> bool {
    let d = d_of(st);
    tr_of(d, pr.0).is_some_and(|tp| tp.midfold_st.get() == 0)
}

/// E5: what a recording / compile of `pr` gets: the key to fold (`Some` while folding is on), and the key the region's checks verify (`Some`
/// while folding is on or a folded trace of the prototype is installed). Both only for a prototype that is lazy-aware or still a candidate.
pub fn midfold_cfg(st: &mut State, pr: ProtoRef) -> (Option<u32>, Option<u32>) {
    let d = d_of(st);
    if d.tr.cfg.limits.midfold == 0 {
        return (None, None);
    }
    tr_of(d, pr.0).map_or((None, None), |tp| {
        if !(tp.lazy.get() || tp.lazy_st.get() == LAZY_CAND) {
            return (None, None);
        }
        let k = tp.midfold_kidx.get();
        let on = tp.midfold_st.get() == 1;
        let ident = on || tp.midfold_live.get() > 0;
        (on.then_some(k), ident.then_some(k))
    })
}

/// E5 (section 35.4): the compile of a root trace of `pr` that folded (`folded`) or not. When it is the first trace of the prototype and did
/// not fold, folding goes off for good (no trace relies on it yet): a family whose first trace has no method lookup to fold (`awfy/towers`: its
/// leaf path) would pay the checked entries' lookup at every region start for nothing.
pub fn midfold_first(st: &mut State, pr: ProtoRef, folded: bool) {
    let d = d_of(st);
    let Some(tp) = tr_of(d, pr.0) else {
        return;
    };
    let untraced = !d
        .tr
        .slots
        .iter()
        .any(|sl| matches!(&sl.body, Body::Trace(t) if t.root == pr.0));
    if tp.midfold_first(folded, untraced) {
        vlog(d, || {
            format!(
                "--- midfold: proto:{} first trace without a fold: off",
                tp.line
            )
        });
    }
}

/// E5: the key and the `__index` name the family rule compares with (0, 0 when the prototype has no method key).
pub fn midfold_keys(st: &mut State, pr: ProtoRef) -> (u64, u64) {
    let d = d_of(st);
    tr_of(d, pr.0).map_or((0, 0), |tp| (tp.midfold_key.get(), tp.midfold_idx.get()))
}

/// E5: the family rule caught a trace that may change a lookup of the key (or folding met an eager family): the recording is refused, folding
/// goes off for good and every family that holds a folded trace is doomed (flushed at its next hot exit through the handler, as in E1 / E2).
pub fn midfold_ban(st: &mut State, pr: ProtoRef) {
    let d = d_of(st);
    d.tr.stats.midfold_refused += 1;
    let Some(tp) = tr_of(d, pr.0) else {
        return;
    };
    if tp.midfold_st.get() == 1 {
        d.tr.stats.midfold_banned += 1;
    }
    tp.midfold_st.set(2);
    let fams: Vec<TrId> =
        d.tr.slots
            .iter()
            .filter_map(|sl| match &sl.body {
                Body::Trace(t) if t.root == pr.0 && t.midfold => Some(t.family),
                _ => None,
            })
            .collect();
    for f in fams {
        if let Some(Slot {
            body: Body::Trace(t),
            ..
        }) = d.tr.slot_mut(f)
        {
            t.unroll_doom = true;
        }
    }
}

/// E5 (`midfold`, section 35.4): the region check of a method family, called at its checked entries (`jit_tr_midfold_check(thread, ci, kidx,
/// 0)`, class N: reads only). 1 when `ci`'s register 0 is a table whose lookup of the constant `kidx` of `ci`'s prototype (a short string)
/// through raw gets and table `__index` links (no function, at most [`MIDFOLD_DEPTH`] tables) gives `ci`'s closure; 0 otherwise (the entry is
/// not taken: tier 1 runs the frame).
/// # Safety
/// `th` is the running thread and `ci` one of its Lua frames.
pub unsafe extern "C" fn jit_tr_midfold_check(
    th: *mut rn_core::state::Thread,
    ci: *mut rn_core::state::CallInfo,
    kidx: u32,
    _b: u32,
) -> u32 {
    if mutants::active("midfold_check_true") {
        return 1;
    }
    // SAFETY: contract.
    let st = unsafe { jit_hooks::state_from_thread(th.cast()) };
    // SAFETY: `ci` is a live Lua frame (contract).
    let func = unsafe { (*ci).func };
    let fv = st.get(func);
    let Some(cl) = fv.as_lclosure() else {
        return 0;
    };
    let p = cl.proto();
    let Some(key) = p.k().get(kidx as usize).and_then(|v| v.as_strref()) else {
        return 0;
    };
    let recv = st.get(rn_core::state::StkId(func.0 + 1));
    let idx = st.g().heap.tm_name(rn_core::meta::Tm::Index);
    let Some(mut t) = recv.as_table() else {
        return 0;
    };
    let t0 = t;
    let mut ok = 0;
    for _ in 0..MIDFOLD_DEPTH {
        let v = t.get_short_str(key);
        if !v.is_nil() {
            ok = u32::from(v.raw_equal(&fv));
            break;
        }
        let Some(m) = t.metatable() else {
            return 0;
        };
        match m.get_short_str(idx).as_table() {
            Some(n) => t = n,
            None => return 0,
        }
    }
    if ok == 0 || mutants::active("mfkeys_check_skip") {
        return ok;
    }
    // Section 75.12 (`mfkeys`): every other method key of the family is found, through the same kind of chain, in the very table its recordings read
    let Some(pr) = proto_ref(&p) else {
        return ok;
    };
    let mut st = st;
    let d = d_of(&mut st);
    let Some(tp) = tr_of(d, pr.0) else {
        return ok;
    };
    let xv = tp.midfold_xv.borrow();
    for (i, &(kc, _, tab)) in tp.midfold_x.borrow().iter().enumerate() {
        let Some(k2) = p.k().get(kc as usize).and_then(|v| v.as_strref()) else {
            return 0;
        };
        if !extra_found_in(t0, k2, idx, tab) {
            return 0;
        }
        // Section 79.10 (`mfconst`): the value too, when the family's traces may use it as a constant (MUTANT `mfconst_check_skip`: not checked)
        let want = xv.get(i).copied().unwrap_or(0);
        if want != 0 && !mutants::active("mfconst_check_skip") {
            // SAFETY: `extra_found_in` just found `k2` in the live table at `tab`.
            let holder = unsafe { rn_core::table::TableRef::from_raw(tab as *mut _) };
            let v = holder.get_short_str(k2);
            if v.as_lclosure().is_none_or(|c| c.as_ptr() as u64 != want) {
                tp.midfold_xstale.set(true);
                return 0;
            }
        }
    }
    ok
}

/// Section 75.12: is short string `k` found, walking raw gets and table `__index` links from `t` (at most [`MIDFOLD_DEPTH`] tables), in the table at
/// address `tab`, as a Lua closure?
pub fn extra_found_in(
    mut t: rn_core::table::TableRef,
    k: rn_core::string::StrRef,
    idx: rn_core::string::StrRef,
    tab: u64,
) -> bool {
    for _ in 0..MIDFOLD_DEPTH {
        let v = t.get_short_str(k);
        if !v.is_nil() {
            return t.as_ptr() as u64 == tab && v.as_lclosure().is_some();
        }
        let Some(m) = t.metatable() else {
            return false;
        };
        match m.get_short_str(idx).as_table() {
            Some(n) => t = n,
            None => return false,
        }
    }
    false
}

/// E5: the longest `__index` chain of tables [`jit_tr_midfold_check`] follows.
pub const MIDFOLD_DEPTH: usize = 8;

/// E4 (section 35.1): may a `RETF` recording pop into a frame of `p` (a prototype with loops; the loop-free superset is `maybe_lazy_proto`'s)? A
/// lazy-aware prototype refuses (its frames can be lazy); an undecided candidate is decided eager for good now, so it never becomes lazy-aware
/// under a `RETF` trace that pops into it. A prototype without a dispatch table could still become a candidate: refused.
pub fn retf_into_loop_proto(p: &rn_core::func::Proto) -> bool {
    let Some(pr) = proto_ref(p) else {
        return false;
    };
    // SAFETY: as in `proto_ref` (a compiled prototype's descriptor lives as long as `p`; the table is never replaced)
    let Some(tp) = (unsafe { (*(pr.0 as *const JitProto)).tr.as_deref() }) else {
        return false;
    };
    tp.retf_into()
}

/// Section 77.15: [`TrProto::retf_demote`] of `p` (a loop-free prototype `maybe_lazy_proto` flags); false without a dispatch table.
pub fn retf_demote_proto(p: &rn_core::func::Proto) -> bool {
    let Some(pr) = proto_ref(p) else {
        return false;
    };
    // SAFETY: as in `retf_into_loop_proto`
    let Some(tp) = (unsafe { (*(pr.0 as *const JitProto)).tr.as_deref() }) else {
        return false;
    };
    if !tp.retf_demote() {
        return false;
    }
    // Section 127B.4: the detector of a pop into a frame that can itself be lazy. A frame of a lazy-aware prototype is lazy only below a native
    // self-push, which exists only when the prototype is recursive (`mark_recursive`); a pop admitted into such a prototype would run the side
    // trace's eager code in a frame whose `top` / `kcache` / `callstatus` nobody filled (124B.1's stale region root). Checked after the decision,
    // independently of it: debug builds stop here, release builds refuse the pop.
    let lazy_frames = tp.lazy.get() && tp.recursive.get();
    debug_assert!(
        !lazy_frames,
        "RETF admitted into a recursive lazy-aware prototype (its frames below a native push are lazy)"
    );
    !lazy_frames
}

/// Section 133 (127B.4's post-condition for every admitted pop, `Rec::pop_into_ok`): can a frame of `p` be lazy (a lazy-aware prototype that
/// is recursive: its frames below a native self-push are lazy)? False without a dispatch table.
pub fn proto_lazy_frames(p: &rn_core::func::Proto) -> bool {
    let Some(pr) = proto_ref(p) else {
        return false;
    };
    // SAFETY: as in `retf_into_loop_proto`
    let Some(tp) = (unsafe { (*(pr.0 as *const JitProto)).tr.as_deref() }) else {
        return false;
    };
    tp.lazy.get() && tp.recursive.get()
}

/// Section 86.2 (`retf` bit 11): may a side recording of the lazy-aware family `pr` be an eager trace (and pop)? Only when the family's lazy mode is
/// the static one and no native self-call of it was ever compiled (`recursive` false: no frame of it was ever lazy); the family is then pinned
/// (`retf_pin`: a native self-call of it is refused from now on, see `retf_pinned`), so none ever is.
pub fn retf_side_demote(st: &mut State, pr: ProtoRef) -> bool {
    let d = d_of(st);
    tr_of(d, pr.0).is_some_and(|tp| {
        if tp.lazy_st.get() != LAZY_STATIC || tp.recursive.get() {
            return false;
        }
        tp.retf_pin.set(true);
        true
    })
}

/// R2: has a native self-call of `pr` been recorded?
pub fn proto_recursive(st: &mut State, pr: ProtoRef) -> bool {
    let d = d_of(st);
    tr_of(d, pr.0).is_some_and(|tp| tp.recursive.get())
}

/// P-E2: is the head at `pc` of `pr` the function-entry head?
pub fn head_is_fn(st: &mut State, pr: ProtoRef, pc: u32) -> bool {
    let d = d_of(st);
    tr_of(d, pr.0).is_some_and(|tp| tp.is_fn_head(pc))
}

/// F2a: is the head at `pc` of `pr` a loop head whose root trace is installed (`Some(true)`), a head without one
/// (`Some(false)`), or not a head (`None`)? The side recorder's question when it reaches a pc of the root frame.
/// (The function-entry head of P-E2 is not a loop head: `None`.)
/// Section 78.1 (`stitch` bit 3): the state of the continuation head at `pc` of a prototype that never recursed (installed trace or not);
/// `None` for any other pc.
/// Section 136Q: per pc of `p`, does its trace table have a head there (a loop, function-entry or continuation head; the head index is fixed
/// when the table is made)? [`head_traced`], [`head_traced_any`] and [`cont_head_traced`] answer `None` at every other pc. `None`: the
/// prototype has no trace table.
pub fn head_pcs(st: &mut State, p: &rn_core::func::Proto) -> Option<Box<[bool]>> {
    let pr = proto_ref(p)?;
    let n = p.code().len();
    with_tr(st, pr, |tp| {
        (0..n)
            .map(|pc| tp.head_index(pc as u32).is_some())
            .collect()
    })
}

pub fn cont_head_traced(st: &mut State, pr: ProtoRef, pc: u32) -> Option<bool> {
    with_tr(st, pr, |tp| {
        if !tp.is_cont_head(pc) || tp.recursive.get() {
            return None;
        }
        tp.head_index(pc)
            .map(|i| tp.head(i).state.get() == HeadState::Traced)
    })
    .flatten()
}

pub fn head_traced(st: &mut State, pr: ProtoRef, pc: u32) -> Option<bool> {
    let am = active_member(st, pr);
    with_tr(st, pr, |tp| {
        if tp.is_fn_head(pc) || tp.is_cont_head(pc) {
            return None;
        }
        tp.head_index_in(pc, am).map(|i| match tp.fam_of(i) {
            // Section 82.1: a family's main head is entered through its dispatch stub: traced when a member is
            Some(fi) if fi.main == i && fi.on.get() => {
                (0..fi.keys.len()).any(|k| tp.head(fi.first + k).state.get() == HeadState::Traced)
            }
            _ => tp.head(i).state.get() == HeadState::Traced,
        })
    })
    .flatten()
}

/// Section 86.3: [`head_traced`], and for the function-entry head (a loop that starts the function jumps back to it) whether its root trace is
/// installed.
pub fn head_traced_any(st: &mut State, pr: ProtoRef, pc: u32) -> Option<bool> {
    // (section 129B.1: the member of a function-entry family (127B.1) the active recording belongs to, like `head_traced`)
    let am = active_member(st, pr).filter(|_| !mutants::active("sidefnh_no_member"));
    let fnh = with_tr(st, pr, |tp| {
        if !tp.is_fn_head(pc) {
            return None;
        }
        tp.head_index_in(pc, am)
            .map(|i| tp.head(i).state.get() == HeadState::Traced)
    })
    .flatten();
    fnh.or_else(|| head_traced(st, pr, pc))
}

/// Section 82.1: head `ix - 1` when `ix != 0` and it is a head at `pc`, else the head at `pc`.
fn head_at(tp: &TrProto, pc: u32, ix: u32) -> Option<usize> {
    let i = ix as usize;
    if i != 0 && i <= tp.heads().len() && tp.head(i - 1).pc == pc {
        return Some(i - 1);
    }
    tp.head_index(pc)
}

/// The entry-failure counters of head `pc` reached the threshold (`jit_tr_entry_fail`): queue the flush and
/// re-record. Returns whether a flush was queued.
pub fn entry_fail_hot(st: &mut State, ci: Ci, pr: ProtoRef, pc: u32) -> bool {
    entry_fail_hot_at(st, ci, pr, pc, 0)
}

/// [`entry_fail_hot`] of head `ix - 1` (section 82.1: a family member, which shares its pc with the main head); `ix == 0`: the head at `pc`.
pub fn entry_fail_hot_at(st: &mut State, ci: Ci, pr: ProtoRef, pc: u32, ix: u32) -> bool {
    eflazy_learn(st, ci, pr, pc, ix);
    let d = d_of(st);
    let Some(tp) = tr_of(d, pr.0) else {
        return false;
    };
    let Some(i) = head_at(tp, pc, ix) else {
        return false;
    };
    if !tp.entry_fail_hot(i) {
        return false;
    }
    match tp.head(i).trace.get() {
        Some(id)
            if matches!(
                d.tr.slot(id),
                Some(Slot {
                    body: Body::Trace(_),
                    ..
                })
            ) =>
        {
            // section 78.5 (`efkeep`): a family that has grown side traces is kept (the entries that fail go on to tier 1)
            let keep = d.tr.cfg.limits.efkeep;
            // (section 78.8: at most `EFKEEP_TIMES` times per head: a root whose entries keep failing has stale entry assumptions (stream_closures:
            // kept 18458 times, +20 %), its re-record is worth the flush then)
            let kept = tp.head(i).efkeeps.get();
            if keep != 0
                && matches!(d.tr.slot(id), Some(Slot { body: Body::Trace(t), .. }) if t.nside >= keep)
                && kept < EFKEEP_TIMES
            {
                vlog(d, || {
                    let (ok, fail) = (tp.head(i).entry_ok.get(), tp.head(i).entry_fail.get());
                    let (ns, ex) = match d.tr.slot(id) {
                        Some(Slot {
                            body: Body::Trace(t),
                            ..
                        }) => (
                            t.nside,
                            t.exits.iter().map(|c| u64::from(c.get())).sum::<u64>(),
                        ),
                        _ => (0, 0),
                    };
                    format!("efkeep: head pc {pc} kept (entries ok {ok} fail {fail}, side traces {ns}, root exits {ex})")
                });
                tp.head(i).efkeeps.set(kept + 1);
                tp.head(i).entry_fail.set(0);
                tp.head(i).entry_ok.set(0);
                d.tr.stats.efkept += 1;
                return false;
            }
            // P3 (`ncallee`): a persistent entry failure of a root whose entry segment holds a callee identity guard: the callee changes between entries (a call
            // through a table of functions). The re-record keeps the callee guards in the body, where a mismatch is an ordinary exit with a side trace.
            let ec =
                matches!(d.tr.slot(id), Some(Slot { body: Body::Trace(t), .. }) if t.entry_callee);
            if ncallee_due(d.tr.cfg.limits.ncallee, ec) {
                if !tp.head(i).ncallee.replace(true) {
                    d.tr.stats.ncallee_heads += 1;
                }
                vlog(d, || {
                    format!("entry-fail flush of a root with a callee guard in its entry segment: head pc {pc} records its callee guards in the body")
                });
            }
            request_flush(st, id, FlushWhy::Rerec);
            true
        }
        _ => false,
    }
}

/// Section 81.2 (`eflazy`): the entry failures of head `pc` got persistent (`entry_fail_hot`): the frame `ci` is a failing entry at the head (the state
/// before the iteration). Every entry type check of the installed root whose slot holds a value of another type now is added to the head's
/// `eflazy` set: the re-record checks that slot at its first use, where a mismatch is a body exit with a side trace of its own instead of an entry
/// failure (roguelike_turns: `best` is nil at the loop's first iteration and a number after it, `away` true or false; which of them the re-record
/// saw at its start decided whether its entries failed, and three re-records in a row could blacklist the head).
fn eflazy_learn(st: &mut State, ci: Ci, pr: ProtoRef, pc: u32, ix: u32) {
    if d_of(st).tr.cfg.limits.eflazy == 0 {
        return;
    }
    let Some(i) =
        tr_of(d_of(st), pr.0).and_then(|tp| head_at(tp, pc, ix).filter(|&i| tp.entry_fail_hot(i)))
    else {
        return;
    };
    let mask = entry_type_misses(st, ci, pr, i);
    if mask == 0 {
        return;
    }
    let d = d_of(st);
    if let Some(tp) = tr_of(d, pr.0) {
        let h = tp.head(i);
        if h.eflazy.get() | mask != h.eflazy.get() {
            h.eflazy.set(h.eflazy.get() | mask);
            d.tr.stats.eflazy_slots += u64::from(mask.count_ones());
        }
    }
    vlog(d_of(st), || {
        format!("eflazy: head pc {pc}: entry checks of slots {mask:#x} failed: checked at their first use from now on")
    });
}

/// Section 81.2: the entry type checks of the root installed at head `i` of `pr` that the frame `ci` (an entry at the head) does not pass, as a slot mask.
fn entry_type_misses(st: &mut State, ci: Ci, pr: ProtoRef, i: usize) -> u64 {
    let d = d_of(st);
    let Some(tp) = tr_of(d, pr.0) else {
        return 0;
    };
    let tys = match tp.head(i).trace.get().and_then(|id| d.tr.slot(id)) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) if !t.entry_tys.is_empty() => t.entry_tys.clone(),
        _ => return 0,
    };
    let base = ci.r().func.0 + 1;
    let mut mask = 0u64;
    for (slot, ty) in tys {
        let v = st.get(rn_core::state::StkId(base + usize::from(slot)));
        if super::record::ty_of_value(&v) != Some(ty) {
            mask |= 1u64 << slot;
        }
    }
    mask
}

/// Pre-roll exits of trace `id` per entry at which it counts as ineffective: `exits * 10 >= entries * 9`.
pub const INEFF_RATIO_PCT: u64 = 90;
/// F2a: the same ratio for a root that has a side trace on a type-guard exit (see [`pre_exit_check`]).
pub const SIDE_INEFF_RATIO_PCT: u64 = 50;
/// P2: share of all pre-roll exits that one type-guard site with a side trace must take for the root to count as a persistent
/// type change (`ineffcover`).
pub const PERSIST_PCT: u64 = 80;
/// P2: share of the entries that leave through a pre-roll exit (covered by a side trace or not) from which a root is ineffective
/// anyway (`ineffcover`).
pub const COVER_PCT: u64 = 90;
/// P2: consecutive checks (1024 pre-roll exits apart) at which the entry rate must stay below the limit.
pub const HOP_STREAK: u32 = 4;

/// P-B: consecutive allocation exits (`ExitSite::Alloc`) of one family that follow each other within [`STORM_INSNS`] instructions
/// before the loop is given back to tier 1.
pub const STORM_STREAK: u32 = 64;
/// P-B: two allocation exits closer than this many executed instructions belong to a storm (the trace is left about once per
/// iteration; every exit costs more than the iteration it interrupts).
pub const STORM_INSNS: i64 = 200;
/// N3b: bytes the collector leaves between two steps at or above which allocation exits are never a storm (see [`alloc_storm`]).
pub const STORM_ROOM: usize = 512;

thread_local! {
    /// Section 108.1 (`numwiden` bit 1): prototypes whose field loads became widened through a hot integer / float exit (verbose statistics).
    pub static NUMW_SITES: Cell<u64> = const { Cell::new(0) };
}

thread_local! {
    static STORM: RefCell<BTreeMap<(u32, u32), (i32, u32)>> = const { RefCell::new(BTreeMap::new()) };
}

/// P-B: the counters of the storm rule for one family: `(budget word at the previous allocation exit, exits in a row within
/// [`STORM_INSNS`])`. Records an exit at `budget`; true when [`STORM_STREAK`] in a row have been seen (the streak starts again).
pub fn storm_step(e: &mut (i32, u32), budget: i32) -> bool {
    let delta = i64::from(e.0) - i64::from(budget);
    e.0 = budget;
    if (0..=STORM_INSNS).contains(&delta) {
        e.1 += 1;
    } else {
        e.1 = 0;
    }
    if e.1 >= STORM_STREAK && !mutants::active("storm_rule_skip") {
        e.1 = 0;
        true
    } else {
        false
    }
}

/// P-B: an allocation exit of trace `id` happened with the instruction budget word at `budget`. After [`STORM_STREAK`] such exits in a
/// row, each within [`STORM_INSNS`] instructions of the previous one (the collector steps behind nearly every allocation of the
/// loop, a trace exits at every iteration and runs slower than tier 1), the family is flushed like an ineffective trace
/// (`rerec += 1`: a few re-records, then the head is blacklisted and tier 1 owns it). Deterministic: it depends on instruction counts only.
/// Returns whether a flush was requested.
pub fn alloc_storm(st: &mut State, id: TrId, budget: i32) -> bool {
    // N3b: the budget word is refilled whenever the interpreter runs, so exits that are exactly periodic (every n iterations) show the
    // same word each time (a delta of 0) however large n is. The room the collector leaves between two steps tells a storm from that:
    // with more than `STORM_ROOM` bytes between steps a trace that allocates a few dozen bytes per iteration runs several iterations
    // per entry.
    if st.g().heap.jit_gc_step_hint() >= STORM_ROOM {
        STORM.with(|m| m.borrow_mut().clear());
        return false;
    }
    let family = match d_of(st).tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => t.family,
        _ => return false,
    };
    let flush = STORM.with(|m| {
        let mut m = m.borrow_mut();
        if m.len() > 256 {
            m.clear();
        }
        storm_step(
            m.entry((family.slot, family.gen)).or_insert((budget, 0)),
            budget,
        )
    });
    if flush {
        request_flush(st, family, FlushWhy::Ineffective);
    }
    flush
}

/// H3-G: the exit handler materialised a sunk table of a demoted shape: the family of trace `id` is flushed (re-recorded without sinking
/// that shape). Returns whether a flush was requested.
pub fn sink_demoted(st: &mut State, id: TrId) -> bool {
    let family = match d_of(st).tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => t.family,
        _ => return false,
    };
    request_flush(st, family, FlushWhy::Unsink);
    true
}

/// The ineffective-trace rule (Q2) for a root whose pre-roll sites took `p` exits while `e` entries passed the entry
/// segment: `p >= 90% of e`, or `>= 50%` when `guarded` (a side trace hangs off a type-guard exit of the root: F2a).
pub fn pre_exit_flush_due(p: u64, e: u64, guarded: bool) -> bool {
    pre_exit_flush_due_ex(p, e, guarded, false)
}

/// N5: the lowered (F2a) ratio only applies while the entries that pass the pre-roll are rare: `n` = exits through
/// non-pre-roll sites (loop-body guards, taken by entries that completed at least one iteration), `p` = pre-roll exits. A
/// loop whose guard fails every other iteration hops root -> side trace -> root and runs several iterations per hop
/// (`n` about `p`): that costs less than tier 1 (bench/lj/cliff_mixed_strings.lua: 897 -> 80 Mcyc with the rule off) and is
/// not flushed. A persistent change that fails in the pre-roll alone (`n` near 0) still is (type_late, sieve).
pub fn side_ratio_applies(p: u64, n: u64) -> bool {
    n * 2 < p
}

/// P-E2: ratio at which a function-entry root is ineffective: an early exit costs a materialised frame chain and a
/// handler call, which one completed entry has to repay (measured on `fib` / `rec_loop`, docs/JIT_TRACE_REF.md P-E2).
pub const FN_INEFF_RATIO_PCT: u64 = 20;

/// [`pre_exit_flush_due`] with the function-entry root rule.
pub fn pre_exit_flush_due_ex(p: u64, e: u64, guarded: bool, fn_root: bool) -> bool {
    pre_exit_flush_due_n(p, e, guarded, fn_root, 0)
}

/// [`pre_exit_flush_due_ex`] with the body-exit count `n` of N5 ([`side_ratio_applies`]).
pub fn pre_exit_flush_due_n(p: u64, e: u64, guarded: bool, fn_root: bool, n: u64) -> bool {
    let pct = if fn_root && !mutants::active("fn_ineff_pct_ignored") {
        FN_INEFF_RATIO_PCT
    } else if guarded && side_ratio_applies(p, n) && !mutants::active("ineffective_pct_ignored") {
        SIDE_INEFF_RATIO_PCT
    } else {
        INEFF_RATIO_PCT
    };
    p * 100 >= e * pct
}

/// The ineffective-trace rule (Q2). Called by the exit handler each time a pre-roll site of `id` reached another
/// multiple of [`exit::INEFF_EXITS`]: `P` = exits of all pre-roll sites of the trace (counters of `meta`), `E` =
/// `entry_ok` of its head (entries that passed the entry segment since the trace was installed). `P >= 90% of E` (and
/// `P >= INEFF_EXITS`, implied by the call condition) means nearly every entry leaves before completing one iteration
/// and every back-edge of the head pays an entry + exit for nothing: the trace is flushed like a persistently failing
/// one (`rerec += 1`, so after [`MAX_RERECORD`] re-records the head is blacklisted and tier 1 owns it). The decision
/// depends only on counters, hence is deterministic. Returns whether a flush was queued.
pub fn pre_exit_check(st: &mut State, ci: Ci, id: TrId, meta: &ExitMeta) -> bool {
    if mutants::active("ineffective_never") || meta.counters.is_null() {
        return false;
    }
    let mut p: u64 = 0;
    let mut n: u64 = 0;
    // P2 (`ineffcover`): `pu` = pre-roll exits that left the trace (no side trace attached to the site), `top` = the largest
    // pre-roll count of one type-guard site that has a side trace. Exits that continue in a side trace are coverage of the tree;
    // only a persistent type change (one such site takes `PERSIST_PCT` of all pre-roll exits) keeps the ping-pong rule of F2a.
    let cover = d_of(st).tr.cfg.limits.ineffcover != 0 && !mutants::active("ineff_cover_ignored");
    let (sides, root_looped, root_ptr): (Vec<SideSt>, bool, usize) = match d_of(st).tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => (t.exit_st.clone(), t.looped, t.root),
        _ => (Vec::new(), false, 0),
    };
    let root_loop_head: Option<(usize, u32)> = if root_looped {
        let Some(pr) = ci_proto_ref(st, ci) else {
            return false;
        };
        tr_of(d_of(st), pr.0).and_then(|tp| {
            tp.heads()
                .iter()
                .find(|h| h.trace.get() == Some(id))
                .filter(|h| !(tp.is_fn_head(h.pc) || tp.is_cont_head(h.pc)))
                .map(|h| (root_ptr, h.pc))
        })
    } else {
        None
    };
    let mut pu: u64 = 0;
    let mut top: u64 = 0;
    let mut top_any: u64 = 0;
    let mut top_loop_side: u64 = 0;
    let mut has_side = false;
    for (k, e) in meta.exits.iter().enumerate() {
        let side_at = sides.get(k);
        if matches!(side_at, Some(SideSt::Has(_))) {
            has_side = true;
        }
        // SAFETY: `counters` points at `exits.len()` cells owned by the (live) trace (ExitMeta contract).
        let c = u64::from(exit_count(unsafe { &*meta.counters.add(k) }.get()));
        if e.pre {
            p += c;
            if let Some(SideSt::Has(sid)) = side_at {
                top_any = top_any.max(c);
                let is_loop_side = root_loop_head.is_none_or(|target| {
                    matches!(
                        d_of(st).tr.slot(*sid),
                        Some(Slot {
                            body: Body::Trace(t),
                            ..
                        }) if t.link_target == Some(target)
                    )
                });
                if is_loop_side {
                    top_loop_side = top_loop_side.max(c);
                }
                if e.site == ExitSite::TypeGuard {
                    top = top.max(c);
                }
            } else {
                pu += c;
            }
        } else {
            n += c; // N5: body exits (includes entry-check exits, which a persistent failure flushes by its own rule)
        }
    }
    let persistent =
        !cover || (top * 100 >= p * PERSIST_PCT && !mutants::active("ineff_persist_never"));
    let p_all = p;
    if cover && !persistent {
        p = pu; // polymorphic: the side-trace hops are coverage, only the exits that left the trace count
    }
    let Some(pr) = ci_proto_ref(st, ci) else {
        return false;
    };
    let d = d_of(st);
    if !matches!(
        d.tr.slot(id),
        Some(Slot {
            body: Body::Trace(_),
            ..
        })
    ) {
        return false;
    }
    let Some(tp) = tr_of(d, pr.0) else {
        return false;
    };
    let Some((hix, h)) = tp
        .heads()
        .iter()
        .enumerate()
        .find(|(_, h)| h.trace.get() == Some(id))
    else {
        return false;
    };
    let e = u64::from(h.entry_ok.get());
    // Section 59 (`reroot`): a root through whose busiest pre-roll site `reroot` percent of the entries hop into one side trace was recorded on the
    // minority direction of a branch of its loop: flush it once and re-record it steered away from the path it took there (counters only: deterministic)
    let rr = d.tr.cfg.limits.reroot;
    // Section 62: probation of a `reroot` re-record: after `rerootchk` entries its pre-roll exit fraction must be below `rerootkeep` percent of the flushed
    // root's; otherwise it is flushed (no penalty) and the head records unconstrained (`reroot_done` stays set: the rule never fires there again)
    let old = h.reroot_old.get();
    let chk = d.tr.cfg.limits.rerootchk;
    if old != 0 && chk != 0 && e >= u64::from(chk) {
        h.reroot_old.set(0);
        let old_pm = u64::from(old - 1);
        let new_pm = p_all * 1000 / e.max(1);
        let keep = new_pm * 100 < old_pm * u64::from(d.tr.cfg.limits.rerootkeep)
            && !mutants::active("rerootchk_revert_always");
        let keep = keep || mutants::active("rerootchk_keep_always");
        vlog(d, || {
            format!(
                "rerootchk: root slot {} pre-roll exits {new_pm}/1000 of {e} entries against {old_pm}/1000 before: {}",
                id.slot,
                if keep { "kept" } else { "reverted" }
            )
        });
        if keep {
            d.tr.stats.reroot_kept += 1;
        } else {
            d.tr.stats.reroot_reverts += 1;
            h.reroot_avoid.borrow_mut().take();
            request_flush(st, id, FlushWhy::Dom);
            return true;
        }
    }
    if rr != 0
        && !h.reroot_done.get()
        && e >= u64::from(d.tr.cfg.limits.domn)
        && (d.tr.cfg.limits.rerootfn != 0 || !(tp.is_fn_head(h.pc) || tp.is_cont_head(h.pc)))
        && !mutants::active("reroot_never")
    {
        let mut best: Option<(usize, u64, TrId)> = None;
        for (k, x) in meta.exits.iter().enumerate() {
            if let (true, Some(SideSt::Has(sid))) = (x.pre, sides.get(k)) {
                let is_loop_side = root_loop_head.is_none_or(|target| {
                    matches!(
                        d.tr.slot(*sid),
                        Some(Slot {
                            body: Body::Trace(t),
                            ..
                        }) if t.link_target == Some(target)
                    )
                });
                if !is_loop_side {
                    continue;
                }
                // SAFETY: as above
                let c = u64::from(exit_count(unsafe { &*meta.counters.add(k) }.get()));
                if best.is_none_or(|b| c > b.1) {
                    best = Some((k, c, *sid));
                }
            }
        }
        let all_ok = p_all * 100 >= e * u64::from(d.tr.cfg.limits.rerootall);
        // section 88.9 (`rerootfam`): a root whose family has grown at least that many side traces is not re-rooted (the flush throws the family away)
        let fam = d.tr.cfg.limits.rerootfam;
        let nside = match d.tr.slot(id) {
            Some(Slot {
                body: Body::Trace(t),
                ..
            }) => t.nside,
            _ => 0,
        };
        let fam_ok = fam == 0 || nside < fam;
        // section 92.3 (`rerootgain`): the re-record follows the side trace's path; the entries of the side trace that leave it before its end
        // (its exits) are pre-roll exits of the re-record too: predict the completed iterations of both roots from counters
        let gain = d.tr.cfg.limits.rerootgain;
        let gain_ok = |c: u64, sid: TrId| -> bool {
            if gain == 0 {
                return true;
            }
            let x: u64 = match d.tr.slot(sid) {
                Some(Slot {
                    body: Body::Trace(t),
                    ..
                }) => t.exits.iter().map(|c| u64::from(exit_count(c.get()))).sum(),
                _ => return false,
            };
            let new_done = c.saturating_sub(x);
            let old_done = e.saturating_sub(p_all);
            let ok = new_done * 100 >= old_done * u64::from(gain);
            vlog(d, || {
                format!(
                    "rerootgain: root slot {} side slot {} entries {c} exits {x}: completes {new_done} against {old_done} of {e}: {}",
                    id.slot,
                    sid.slot,
                    if ok { "fire" } else { "keep" }
                )
            });
            ok
        };
        let held = std::cell::Cell::new(false);
        let best = best.filter(|b| {
            fam_ok && all_ok && b.1 * 100 >= e * u64::from(rr) && {
                let ok = gain_ok(b.1, b.2);
                if !ok {
                    h.reroot_done.set(true);
                    held.set(true);
                }
                ok
            }
        });
        if held.get() {
            d.tr.stats.reroot_held += 1;
        }
        if let Some((k, c, sid)) = best {
            h.reroot_done.set(true);
            if let Some(av) = reroot_avoid_path(&d.tr.rr_paths, id, sid, meta, k) {
                let n = av.len();
                *h.reroot_avoid.borrow_mut() = Some((av, REROOT_TRIES));
                h.reroot_rolled.set(REROOT_TRIES);
                h.reroot_old.set(
                    u32::try_from(p_all * 1000 / e.max(1))
                        .unwrap_or(u32::MAX - 1)
                        .min(u32::MAX - 1)
                        + 1,
                );
                d.tr.stats.reroots += 1;
                vlog(d_of(st), || {
                    format!("reroot: root slot {} had {}% of its {e} entries through pre-roll exit {k} ({c}; all pre-roll exits {}%): re-record avoiding its first {n} steps", id.slot, c * 100 / e.max(1), p_all * 100 / e.max(1))
                });
                request_flush(st, id, FlushWhy::Dom);
                return true;
            }
        }
    }
    // F2a: a root with a side trace on a type-guard exit can ping-pong with it (every entry fails the guard, the side
    // trace links back into the entry): the threshold is lower, so that a persistent type change is re-recorded as
    // the prototype did (a hot type-guard exit flushed the trace at once)
    let guarded = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => t.exit_st.iter().enumerate().any(|(k, s)| {
            matches!(s, SideSt::Has(_))
                && meta
                    .exits
                    .get(k)
                    .is_some_and(|e| e.site == ExitSite::TypeGuard)
        }),
        _ => false,
    };
    vlog(d, || {
        format!(
            "pre-roll check trace slot {} p {p} e {e} n {n} guarded {guarded}",
            id.slot
        )
    });
    vlog(d, || {
        let mut o = String::new();
        for (k, x) in meta.exits.iter().enumerate() {
            // SAFETY: as above
            let c = exit_count(unsafe { &*meta.counters.add(k) }.get());
            if c > 0 {
                let st = match d.tr.slot(id) {
                    Some(Slot {
                        body: Body::Trace(t),
                        ..
                    }) => format!("{:?}", t.exit_st.get(k)),
                    _ => String::new(),
                };
                o += &format!(" [{k}: pre {} {:?} {st} x{c}]", x.pre, x.site);
            }
        }
        format!("pre-roll sites{o}")
    });
    // P2: coverage does not excuse a root whose entries are too short to repay the hop: when (nearly) every entry leaves the root's
    // pre-roll for a side trace, root, hop and the return to the head are pure overhead if the entries come at a high rate
    // (oop_methods: entry -> exit -> side -> entry per iteration, ~100 cycles apart; richards / deltablue: thousands of cycles of
    // work in the tree per entry). The rate is measured between two checks of the same trace with the time-stamp counter.
    let mut hopping = false;
    if hop_rule_applies(cover, tp.head_deep(hix) && d.tr.cfg.limits.deephop != 0)
        && p_all * 100 >= e * COVER_PCT
    {
        // BUNDLE-P: the default rule is deterministic (counters only): a root through which `hoptop` percent of the entries leave by ONE pre-roll
        // site, into the same side trace, never runs its own loop (a trampoline: the loop runs in the side trace, without the root's loop
        // optimisations).
        let lim = &d.tr.cfg.limits;
        let lim_top = u64::from(lim.hoptop);
        let m = &mut d.tr.hops;
        if m.len() > 256 {
            m.clear();
        }
        let key = (id.slot, id.gen);
        let prev = m.get(&key).copied();
        let (mut streak, mut due) = (0u32, false);
        let mut dom_only = false;
        if let Some(p0) = prev {
            let by_top = lim_top != 0
                && top_loop_side * 100 >= e * lim_top
                && !mutants::active("hop_top_ignored");
            let by_dom = dom_due(lim.domtop, lim.domn, top_loop_side, e, h.dom_done.get());
            dom_only = by_dom && !by_top;
            due = (by_top || by_dom) && !mutants::active("ineff_hop_never");
            streak = if due { p0.streak + 1 } else { 0 };
        }
        m.insert(key, HopSt { streak });
        // a transient fast phase (warm-up, a burst of short entries) must not flush a tree: the rate has to hold for HOP_STREAK checks
        hopping = due && streak >= HOP_STREAK;
        if hopping && dom_only {
            // C36: the root sits on a rare path of its loop: one re-record (once per head, so no re-record loop), nothing else changes
            h.dom_done.set(true);
            d.tr.stats.dom_flushes += 1;
            vlog(d_of(st), || {
                format!("dominant side: root slot {} had {}% of its {e} entries through one side trace: re-record once", id.slot, top_any * 100 / e.max(1))
            });
            request_flush(st, id, FlushWhy::Dom);
            return true;
        }
        vlog(d_of(st), || {
            format!("hop rate: top site {}% of the entries (limit {lim_top}) streak {streak} hopping {hopping}", top_any * 100 / e.max(1))
        });
    }
    // (section 129B.1, `fnineff`: a function-entry loop root (a loop starts the function: a backward `JMP` to pc 0) of a prototype that never
    // recursed is judged like a loop root)
    let fn_loop = d.tr.cfg.limits.fnineff != 0
        && tp.is_fn_head(h.pc)
        && !tp.recursive.get()
        && !tp.selfref.get()
        && (mutants::active("fnineff_any_fn")
            || rt::proto_of(st, ci).is_some_and(|cl| loops_to_entry(cl.proto().code())));
    let d = d_of(st);
    let Some(tp) = tr_of(d, pr.0) else {
        return false;
    };
    let fn_covered_nonrec = d.tr.cfg.limits.fnineff != 0
        && tp.is_fn_head(h.pc)
        && !tp.recursive.get()
        && !tp.selfref.get()
        && has_side
        && n.saturating_add(p_all.saturating_sub(pu)) > pu;
    let fn_rule = tp.is_fn_head(h.pc) && !fn_loop && !fn_covered_nonrec;
    // BUNDLE-L B (`bhoist`): a root with hoisted bounds guards (and no sunk tables) whose pre-roll exit is covered by a
    // side trace (`p == 0`, `n == 0`, e.g. a growing array loop failing the hoisted bounds check on every entry) flushes
    // promptly after 4 * INEFF_EXITS bounces (>= 75% of entries) instead of waiting ~55K bounces to reach 98% hop rate.
    let no_sunk = meta
        .exits
        .iter()
        .all(|ex| meta.snaps[ex.snap as usize].sunk.is_empty());
    let bhoist_fast = d.tr.cfg.limits.hoptop != 0
        && no_sunk
        && matches!(d_of(st).tr.slot(id), Some(Slot { body: Body::Trace(t), .. }) if t.hoisted)
        && !h.nohoist.get()
        && p == 0
        && n == 0
        && top_any >= 4 * u64::from(super::exit::INEFF_EXITS)
        && top_any * 100 >= e * 75;
    if !hopping && !bhoist_fast && !pre_exit_flush_due_n(p, e, guarded, fn_rule, n) {
        return false;
    }
    // BUNDLE-L B (`bhoist`): a root with hoisted bounds guards that leaves before its body most of the time (the loop runs past the array part, or a
    // later check of the original body failed first): re-record once without the hoist (counter-based, once per head, no penalty).
    if matches!(d_of(st).tr.slot(id), Some(Slot { body: Body::Trace(t), .. }) if t.hoisted)
        && !h.nohoist.get()
    {
        h.nohoist.set(true);
        vlog(d_of(st), || {
            format!("bhoist: ineffective root slot {} with hoisted bounds guards: re-record without the hoist", id.slot)
        });
        return sink_demoted(st, id);
    }
    // SINK-R (`sinkroot`): a root whose leaving pre-roll exits name sunk tables is re-recorded once without sinking those shapes (Unsink: no penalty)
    // before it is flushed as ineffective. Counter-based and once per (shape, key): a shape already demoted falls through to the flush below.
    if d_of(st).tr.cfg.limits.sinkroot != 0 && !mutants::active("sinkroot_never") {
        let scoped = d_of(st).tr.cfg.limits.sinkroot == 2;
        let pk = rt::proto_of(st, ci).map_or(0, |cl| cl.proto().as_ptr() as u64);
        let mut any = false;
        for (k, ex) in meta.exits.iter().enumerate() {
            // SAFETY: as above.
            let c = exit_count(unsafe { &*meta.counters.add(k) }.get());
            if !ex.pre || c == 0 {
                continue;
            }
            for t in &meta.snaps[ex.snap as usize].sunk {
                let sh = super::sink::shape_of(t.b, t.c, t.fields.first().map_or(0, |f| f.key));
                let key = if scoped {
                    super::sink::scoped_shape(sh, pk, h.pc)
                } else {
                    sh
                };
                any |= super::sink::demote_shape(key);
            }
        }
        if any {
            vlog(d_of(st), || {
                format!("sinkroot: ineffective root slot {} with sunk pre-roll exits: re-record without sinking", id.slot)
            });
            return sink_demoted(st, id);
        }
    }
    request_flush(st, id, FlushWhy::Ineffective);
    true
}

/// Section 129B.1 (`fnineff`): does a backward `JMP` of `code` lead to pc 0 (a loop that starts the function)?
fn loops_to_entry(code: &[u32]) -> bool {
    code.iter().enumerate().any(|(j, &w)| {
        let i = rn_core::instruction::Instruction(w);
        i.opcode() == Some(rn_core::ver::active::OpCode::Jmp)
            && j as i64 + 1 + i64::from(i.sj()) == 0
    })
}

/// J2-2: does the hop-rate rule of [`pre_exit_check`] apply to a root? It does with `ineffcover` (`cover`), except for a root recorded with the
/// deep limits: its tree is a fixed set of call shapes whose side-trace hops are inline stub jumps, and a deep tree done in ~100 cycles per entry
/// sat at the threshold of the removed clock rule (`hopcyc`, K1), where the timing of the run decided whether the whole family was flushed (rec_loop: 145 or
/// 610 Mcyc from run to run).
pub fn hop_rule_applies(cover: bool, deep: bool) -> bool {
    cover && !(deep && !mutants::active("deep_hop_rule_kept"))
}

/// [`entry_fail_hot`] for the head whose installed trace is `id` (the exit handler of an entry-check exit knows the
/// trace, not the head pc). `ci` is the root frame.
pub fn entry_fail_hot_id(st: &mut State, ci: Ci, id: TrId) -> bool {
    let Some(pr) = ci_proto_ref(st, ci) else {
        return false;
    };
    let d = d_of(st);
    let Some(tp) = tr_of(d, pr.0) else {
        return false;
    };
    let Some((i, pc)) = tp
        .heads()
        .iter()
        .enumerate()
        .find(|(_, h)| h.trace.get() == Some(id))
        .map(|(i, h)| (i, h.pc))
    else {
        return false;
    };
    entry_fail_hot_at(st, ci, pr, pc, i as u32 + 1)
}

// ---- free_code / state hooks ------------------------------------------------------------------------------

/// The prototype with descriptor `key` is being freed (called from `rt::free_code` after it left `live`):
/// flushes the traces rooted at it and those that depend on it, aborts recordings that depend on it (TR32), and
/// returns the bytes to refund.
pub(crate) fn on_proto_free(d: &mut JitData, key: usize, tp: &TrProto) -> usize {
    let mut refund = 0;
    if d.tr.cfg.verbose >= 1 {
        for (i, h) in tp.heads().iter().enumerate() {
            let pc = h.pc;
            let lh = super::diag::LiveHead {
                state: match h.state.get() {
                    HeadState::Warm => "Warm",
                    HeadState::Recording => "Recording",
                    HeadState::Traced => "Traced",
                    HeadState::Black => "Black",
                },
                kind: if tp.is_fn_head(pc) {
                    "fn"
                } else if tp.is_cont_head(pc) {
                    "cont"
                } else {
                    "loop"
                },
                entry_ok: h.entry_ok.get(),
                entry_fail: h.entry_fail.get(),
            };
            let _ = i;
            d.tr.diag.snapshot(key, tp.line, pc, lh);
        }
    }
    let mut ids: Vec<TrId> = tp.deps.take();
    for h in tp.heads() {
        d.tr.stats.entered += u64::from(h.entry_ok.get());
        if let Some(id) = h.trace.get() {
            ids.push(id);
        }
    }
    for id in ids {
        match d.tr.slot(id).map(|s| matches!(s.body, Body::Rec(_))) {
            Some(true) => {
                let hook = d.tr.dep_hook;
                if let Some(Slot {
                    body: Body::Rec(r), ..
                }) = d.tr.slot_mut(id)
                {
                    r.dep_freed = true;
                    // the address may be reused by a descriptor compiled during the recording (TR4b)
                    if r.root == key {
                        r.root = 0;
                    }
                    r.deps.retain(|x| *x != key);
                }
                vlog(d, || format!("recording {} lost a dependency", id.slot));
                if let Some(f) = hook {
                    f(id);
                }
            }
            Some(false) => refund += flush_or_defer(d, id, FlushWhy::Dep),
            None => {}
        }
    }
    let _ = key;
    refund
}

/// Mutant `tailhook_ignored` (the injection site lives in `rt::hot_call`): the knob reads as off.
pub(crate) fn mutant_tailhook_ignored() -> bool {
    mutants::active("tailhook_ignored")
}

/// Mutant `retired_freed_early` (the injection site lives in `rt::recompile_inner`, which frees the retired block).
pub(crate) fn mutant_retired_freed_early() -> bool {
    mutants::active("retired_freed_early")
}

/// F5 (TR19b(c), `+verify`): every exit landing address of every live trace lies in a code block of a live prototype
/// (its current block or one of its retired versions). A retired block freed too early, or a trace that outlived the
/// prototype whose code it lands in, fails here.
pub(crate) fn verify_landings(d: &JitData) {
    if !d.tr.cfg.opts.verify {
        return;
    }
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for &k in &d.live {
        // SAFETY: every key of `live` is a registered, not yet freed descriptor of this state.
        let jp = unsafe { &*(k as *const JitProto) };
        ranges.push((jp.block.addr(), jp.block.size()));
        if let Some(t) = jp.t15.as_deref() {
            ranges.extend(t.retired.iter().map(|b| (b.addr(), b.size())));
        }
    }
    for (slot, sl) in d.tr.slots.iter().enumerate() {
        let Body::Trace(t) = &sl.body else { continue };
        let Some(m) = &t.xmeta else { continue };
        for k in 0..m.snaps.len() {
            let a = m.snaps.land(k) as usize;
            assert!(
                a == 0 || ranges.iter().any(|&(b, n)| a >= b && a < b + n),
                "trace slot {slot} (root {:#x} live {}, head {}, side {}): exit {k} lands at {a:#x}, in no live tier-1 block (a retired code version was freed too early); blocks {ranges:x?}",
                t.root,
                d.live.contains(&t.root),
                t.head,
                t.side.is_some()
            );
        }
    }
}

/// Traces were switched back on: every `Warm` head counts normally again (the off-path of [`hot`] and
/// `FlushWhy::Off` parked them at `2^30`).
pub(crate) fn rearm_all(d: &JitData) {
    if d.tr.cfg.mode == TrMode::Off || !d.enabled {
        return;
    }
    for &k in &d.live {
        if let Some(tp) = tr_of(d, k) {
            for (i, h) in tp.heads().iter().enumerate() {
                if h.state.get() == HeadState::Warm {
                    tp.rearm(i);
                }
            }
        }
    }
}

/// State close: the summary of `RUSTYNAIL_JIT_VERBOSE=1`.
pub(crate) fn report(d: &JitData) {
    if d.tr.cfg.mode == TrMode::Off || d.tr.cfg.verbose == 0 {
        return;
    }
    let mut entered = d.tr.stats.entered;
    for &k in &d.live {
        if let Some(tp) = tr_of(d, k) {
            entered += tp
                .heads()
                .iter()
                .map(|h| u64::from(h.entry_ok.get()))
                .sum::<u64>();
        }
    }
    eprint!(
        "{}",
        print::stats_report(&d.tr.stats, entered, &d.tr.cfg.warnings)
    );
    // PI: exits taken by the traces still live at close (flushed traces take their counters with them)
    let (mut exits, mut traces) = (d.tr.stats.exits, 0u32);
    for sl in &d.tr.slots {
        if let Body::Trace(t) = &sl.body {
            traces += 1;
            exits += trace_exits(t);
            exit_dump(t, "live");
            side_census_line(d, t, None, "live");
        }
    }
    eprintln!("[trace] exits {exits} (live traces {traces})");
    if let Some(t) = super::asm::fastemit::stats_line() {
        eprintln!("{t}");
    }
    eprintln!(
        "[trace] code: traces {} B; lazystub: stubs built {} ({} B), patched {}, failed {}",
        d.tr.stats.code_bytes,
        d.tr.stats.dstubs,
        d.tr.stats.dstub_bytes,
        d.tr.stats.dstub_patched,
        d.tr.stats.dstub_failed
    );
    if d.tr.stats.dstub_generic != 0 {
        eprintln!(
            "[trace] xdefer: deferred exits with the generic stub {}",
            d.tr.stats.dstub_generic
        );
    }
    if d.tr.stats.dstub_waited != 0 {
        eprintln!(
            "[trace] stubn: deferred exits restored by the handler before their stub {}",
            d.tr.stats.dstub_waited
        );
    }
    // H8: the per-head table (and the sampler's shares, when it ran)
    let prof = super::diag::profile();
    let live = |k: usize, l: i32, pc: u32| -> Option<super::diag::LiveHead> {
        let tp = tr_of(d, k).filter(|tp| tp.line == l)?;
        let i = tp.head_index(pc)?;
        let h = tp.head(i);
        Some(super::diag::LiveHead {
            state: match h.state.get() {
                HeadState::Warm => "Warm",
                HeadState::Recording => "Recording",
                HeadState::Traced => "Traced",
                HeadState::Black => "Black",
            },
            kind: if tp.is_fn_head(pc) {
                "fn"
            } else if tp.is_cont_head(pc) {
                "cont"
            } else {
                "loop"
            },
            entry_ok: h.entry_ok.get(),
            entry_fail: h.entry_fail.get(),
        })
    };
    eprint!(
        "{}",
        super::diag::head_report(&d.tr.diag, prof.as_ref(), &live)
    );
    // Section 82.1 (`pfam`): the members of the families that are on (the per-head table above merges them into their main head's row)
    for &k in &d.live {
        let Some(tp) = tr_of(d, k) else { continue };
        for fi in tp.fams().iter().filter(|f| f.on.get()) {
            let pc = tp.head(fi.main).pc;
            eprintln!(
                "[pfam] line {} pc {pc}: {} members, {} refused (full)",
                tp.line,
                fi.keys.len(),
                fi.full.get()
            );
            for (j, key) in fi.keys.iter().enumerate().filter(|(_, c)| c.get() != 0) {
                let h = tp.head(fi.first + j);
                eprintln!(
                    "[pfam]   member {j} key {:#x} {:?} k {} rerec {} ineff {} entries {} (fail {}) trace {:?}",
                    key.get() & 0xffff_ffff,
                    h.state.get(),
                    h.k.get(),
                    h.rerec.get(),
                    h.ineff.get(),
                    h.entry_ok.get(),
                    h.entry_fail.get(),
                    h.trace.get().map(|t| t.slot)
                );
            }
        }
    }
}

/// What the `loopany` guard flushes when it fires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaPlan {
    /// The whole family (root included) as `Ineffective`.
    Family,
    /// Only the side traces that unrolled a blocked loop (`laprune`): the root unrolled none.
    Sides,
}

/// C36 (`domtop`): is a root with `e` entries since its trace was installed, `top_any` of which left through its busiest pre-roll site into a side trace, to be
/// re-recorded (once per head: `done`)?
pub fn dom_due(domtop: u32, domn: u32, top_any: u64, e: u64, done: bool) -> bool {
    domtop != 0
        && top_any * 100 >= e * u64::from(domtop)
        && e >= u64::from(domn)
        && (!done || mutants::active("dom_repeats"))
        && !mutants::active("dom_never")
}

/// C36 (`second` bit 0): does an abort that just blacklisted its head (`black`) get the head's second chance? Only a changeable cause of the kind `LeaveFrame`: the
/// recording started at a back-edge from which the loop leaves its function before it closes (a phase effect of the counter trigger; awfy/list at `wgate=45000`). Other
/// changeable causes (`IntMiss`, `LeaveLoop`, `StartRefused`) are data or property of the head and recorded worse traces than tier 1 when retried (regex_nfa +28 %).
pub fn second_retry_due(second: u32, black: bool, unchangeable: bool, reason: &str) -> bool {
    black
        && !unchangeable
        && reason == "LeaveFrame"
        && second & 1 != 0
        && !mutants::active("second_retry_never")
}

/// C39 (`innerretry`): does an abort `reason` that just blacklisted its head (`black`) start retry round `done + 1` of at most `max`?
pub fn inner_retry_due(max: u32, black: bool, reason: &str, done: u8) -> bool {
    black
        && reason == "InnerLoop"
        && (u32::from(done) < max || mutants::active("inner_retry_unbounded"))
        && !mutants::active("inner_retry_never")
}

/// C36 (`second` bit 1): is an identical re-record of a head (the compile equals the trace flushed last) installed once instead of blacklisting the head
/// (`kept_before`: it was already)?
pub fn ident_keep_due(second: u32, kept_before: bool) -> bool {
    second & 2 != 0
        && !mutants::active("second_identical_never")
        && (!kept_before || mutants::active("second_identical_repeats"))
}

/// `loopany` guard policy (pure): the family root that unrolled a callee loop itself is the exit-storm trace (flush the family); a root that
/// unrolled nothing is good, only its unrolling side traces are the storm.
pub fn la_plan(laprune: u32, root_unrolled: bool) -> LaPlan {
    if laprune != 0 && !root_unrolled && !mutants::active("laprune_flushes_root") {
        LaPlan::Sides
    } else {
        LaPlan::Family
    }
}

/// `loopany` guard policy (pure): is a trace flushed by the pruning plan (a side trace of the firing family that unrolled a loop)?
pub fn la_is_victim(same_family: bool, is_side: bool, has_la: bool) -> bool {
    same_family && is_side && has_la
}

/// `loopany` guard: records the callee loops trace `id` unrolled.
pub fn set_la_sites(st: &mut State, id: TrId, la: Vec<(usize, usize)>) {
    let d = d_of(st);
    let nonempty = !la.is_empty();
    let fam = match d.tr.slot_mut(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => {
            t.la = la;
            Some(t.family)
        }
        _ => None,
    };
    if nonempty {
        // C45: the family is no longer clean
        if let Some(Slot {
            body: Body::Trace(f),
            ..
        }) = fam.and_then(|f| d.tr.slot_mut(f))
        {
            f.la_any = true;
        }
        vlog(d, || {
            format!("loopany: trace {id:?} unrolled callee loops, family {fam:?} is not clean for rearmside")
        });
    }
}

/// `loopany` guard: the callee loops unrolled by the traces of the family of `id`.
fn family_la(d: &JitData, id: TrId) -> Vec<(usize, usize)> {
    let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot(id)
    else {
        return Vec::new();
    };
    let fam = t.family;
    let mut v: Vec<(usize, usize)> = Vec::new();
    for sl in &d.tr.slots {
        if let Body::Trace(x) = &sl.body {
            if x.family == fam {
                for s in &x.la {
                    if !v.contains(s) {
                        v.push(*s);
                    }
                }
            }
        }
    }
    v
}

/// Section 114D (`xdefer`): the stub of exit `k` of trace `id`, decided at its first exit, counts the exit twice (what `set_gkinds` was told at the
/// install for an eagerly decided stub).
pub fn set_dbl(st: &mut State, id: TrId, k: usize) {
    if let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d_of(st).tr.slot_mut(id)
    {
        if t.dbl.len() <= k {
            t.dbl.resize(k + 1, false);
        }
        t.dbl[k] = true;
    }
}

/// Section 114D (`xdefer`): a deferred exit turned out to have the generic stub (it stays with the handler).
pub fn note_defer_generic(st: &mut State) {
    d_of(st).tr.stats.dstub_generic += 1;
}

/// Section 135C.2 (`stubn`): a deferred exit restored by the handler before its stub was assembled.
pub fn note_defer_waited(st: &mut State) {
    d_of(st).tr.stats.dstub_waited += 1;
}

/// BUNDLE-O O0: attaches the guard classes of the snapshots to the installed trace (diagnostic dump only).
pub fn set_gkinds(st: &mut State, id: TrId, gk: Vec<u16>, dbl: &[u32]) {
    if let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d_of(st).tr.slot_mut(id)
    {
        t.dbl = vec![false; gk.len()];
        for &s in dbl {
            if let Some(x) = t.dbl.get_mut(s as usize) {
                *x = true;
            }
        }
        t.gk = gk;
    }
}

/// P3 (`ncallee`): the entry segment of trace `id` holds a callee identity guard (`EQREF` on an empty-map snapshot).
pub fn set_entry_callee(st: &mut State, id: TrId, v: bool) {
    if let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d_of(st).tr.slot_mut(id)
    {
        t.entry_callee = v;
    }
}

/// Section 81.2 (`eflazy`): the type checks of the entry segment of root `id`.
pub fn set_entry_tys(st: &mut State, id: TrId, v: Vec<(u16, super::ir::Ty)>) {
    if let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d_of(st).tr.slot_mut(id)
    {
        t.entry_tys = v;
    }
}

/// Section 81.2 (`eflazy`): the slots of head `pc` of `pr` whose entry checks root recordings leave at their first use (0 with the knob off).
pub fn head_eflazy(st: &mut State, pr: ProtoRef, pc: u32) -> u64 {
    let d = d_of(st);
    if d.tr.cfg.limits.eflazy == 0 {
        return 0;
    }
    tr_of(d, pr.0)
        .and_then(|tp| tp.head_index(pc).map(|i| tp.head(i).eflazy.get()))
        .unwrap_or(0)
}

/// BUNDLE-L B: the trace `id` holds hoisted bounds guards.
pub fn set_hoisted(st: &mut State, id: TrId, v: bool) {
    if let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d_of(st).tr.slot_mut(id)
    {
        t.hoisted = v;
    }
}

/// Section 79.7 (`dynmiss`): the loops trace `id` unrolled by `dynunroll`.
pub fn set_dyn_sites(st: &mut State, id: TrId, v: Vec<(u64, u32)>) {
    if let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d_of(st).tr.slot_mut(id)
    {
        t.dyn_sites = v;
    }
}

/// Section 79.7 (`dynmiss`): the banned `dynunroll` sites for a recording (`None`: the policy is off or nothing is banned).
/// Section 108.1 (`numwiden` bit 1): the prototypes whose field loads are recorded widened (the recorder reads the shared set).
pub fn numsites(
    st: &mut State,
) -> Option<std::rc::Rc<std::cell::RefCell<crate::fx::HashSet<u64>>>> {
    let d = d_of(st);
    (d.tr.cfg.limits.numwiden & 2 != 0).then(|| d.tr.numsites.clone())
}

pub fn dyn_ban(st: &mut State) -> Option<std::rc::Rc<Vec<(u64, u32)>>> {
    let d = d_of(st);
    (d.tr.cfg.limits.dynmiss != 0 && !d.tr.dyn_ban.is_empty()).then(|| d.tr.dyn_ban.clone())
}

/// Section 79.7 (`dynmiss`): a hot exit of trace `t` restored inner frames and stands at the `FORLOOP` (continuation guard) or the `FORPREP` (count /
/// skip guards) of a loop the trace unrolled by `dynunroll`: the unrolled copy's trip count did not hold. After `dynmiss` such hot exits the site is
/// banned (later recordings refuse to unroll it, as with `dynunroll` off) and the family is flushed to re-record (no penalty). Returns whether it
/// flushed. A policy decision: no semantic effect (every guard of an unrolled loop stays, a banned site records as with the knob off).
fn dyn_miss_check(
    st: &mut State,
    family: TrId,
    sites: &[(u64, u32)],
    snap: &super::exit::ExitSnap,
) -> bool {
    let lim = d_of(st).tr.cfg.limits.dynmiss;
    if lim == 0 || sites.is_empty() {
        return false;
    }
    let Some(f) = snap.frames.last() else {
        return false;
    };
    let code = f.code;
    if code.is_null() {
        return false;
    }
    // SAFETY: the innermost frame's prototype is a dependency of the trace (alive while it is installed); `pc` is a pc of its code.
    let w = rn_core::instruction::Instruction(unsafe { *code.add(snap.pc as usize) });
    let site = match w.opcode() {
        Some(rn_core::ver::active::OpCode::Forprep) => snap.pc,
        Some(rn_core::ver::active::OpCode::Forloop) => snap.pc.wrapping_sub(w.bx()),
        _ => return false,
    };
    let key = (code as u64, site);
    if !sites.contains(&key) {
        return false;
    }
    let d = d_of(st);
    let n = d.tr.dyn_miss.entry(key).or_insert(0);
    *n += 1;
    if *n < lim || d.tr.dyn_ban.contains(&key) {
        return false;
    }
    std::rc::Rc::make_mut(&mut d.tr.dyn_ban).push(key);
    vlog(d, || {
        format!("dynmiss: site pc {site} banned after {lim} hot exits: re-record the family")
    });
    request_flush(st, family, FlushWhy::Unsink);
    true
}

/// S4: zero layout ids the exit handler fills (per state) before the cold paths of the shape guards stop calling it ([`TrLimits::shapedemote`]).
pub const SHAPE_DEMOTE: u32 = 256;

/// S4: process default of [`TrLimits::shapemin`].
pub const SHAPE_MIN: u32 = 3;

/// S4: the exit handler of a shape-guard miss: the layout-id slot of the node vector `node` (`2^lsizenode` nodes) was 0 when the trace tested it; computes and stores the
/// id. Returns the slot's value *before* (0 expected: the cold path of the guard only goes to the handler for a zero slot).
///
/// # Safety
/// `node` is the first node of a live hash part of `2^lsizenode` nodes (the trace's guard just read its slot).
pub unsafe fn shape_fill(node: *mut rn_core::table::Node, lsizenode: u8) -> u64 {
    // SAFETY: contract of this function.
    let before = unsafe { super::shape::slot_of(node, lsizenode) };
    if before == 0 {
        // SAFETY: contract of this function.
        unsafe { super::shape::fill_node(node, lsizenode) };
    }
    before
}

/// S4: trace `id` exited through its shape guard's handler (the layout id of the table was 0 and the handler computed it). Counts the exit. There is no demotion: a
/// loop that meets a fresh table every iteration (or inserts into the tables it reads) spends the state's budget of fills (`TrLimits::shapedemote`, `ExitArea::shape_nofill`),
/// after which the guards' cold paths re-check the keys instead of calling the handler; re-recording the family (the S4 policy before) threw away its side traces and
/// recorded the loop again at an arbitrary iteration, which cost 7 to 17 % of the instructions of deltablue, cd, astar and richards.
/// Always `false` (nothing was flushed).
pub fn shape_miss(st: &mut State, id: TrId) -> bool {
    let d = d_of(st);
    if let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot_mut(id)
    {
        t.shape_miss = t.shape_miss.saturating_add(1);
        super::shape::MISSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    false
}

/// Section 59 (`reroot`): drops of a constrained root recording before the constraint is given up.
pub const REROOT_TRIES: u8 = 16;

/// Section 59 (`reroot`): the path prefix a root recording of head `pc` of `pr` must not complete, if any.
pub fn head_reroot_avoid(
    st: &mut State,
    pr: ProtoRef,
    pc: u32,
) -> Option<std::rc::Rc<Vec<(u32, usize, u8)>>> {
    let am = active_member(st, pr);
    let d = d_of(st);
    let tp = tr_of(d, pr.0)?;
    let i = tp.head_index_in(pc, am)?;
    let a = tp.head(i).reroot_avoid.borrow();
    a.as_ref().map(|x| x.0.clone())
}

/// Section 92.1: is the recording `id` a root recording of a head that carries a `reroot` path constraint?
pub fn reroot_pending(st: &mut State, id: TrId) -> bool {
    let d = d_of(st);
    if d.tr.cfg.limits.reroot == 0 {
        return false;
    }
    let Some(Slot {
        body: Body::Rec(r), ..
    }) = d.tr.slot(id)
    else {
        return false;
    };
    let (root, head) = (r.root, r.head);
    root != 0
        && tr_of(d, root).is_some_and(|tp| {
            tp.heads
                .get(head)
                .is_some_and(|h| h.reroot_avoid.borrow().is_some() || h.reroot_rolled.get() > 0)
        })
}

/// Section 59: the recording `id` closed (`side`: a side recording) with this path: kept for the `reroot` rule; a root recording ends its head's constraint.
pub fn reroot_closed(
    st: &mut State,
    id: TrId,
    side: bool,
    path: &[u32],
    protos: &[super::ir::ProtoKey],
    depths: &[u8],
) {
    let d = d_of(st);
    if d.tr.cfg.limits.reroot == 0 {
        return;
    }
    if d.tr.rr_paths.len() >= 4096 {
        d.tr.rr_paths.clear();
    }
    let v: Vec<(u32, usize, u8)> = path
        .iter()
        .zip(protos)
        .zip(depths)
        .map(|((&pc, pr), &dp)| (pc, pr.0, dp))
        .collect();
    d.tr.rr_paths.insert((id.slot, id.gen), std::rc::Rc::new(v));
    if side {
        return;
    }
    if let Some(Slot {
        body: Body::Rec(r), ..
    }) = d.tr.slot(id)
    {
        let (root, head) = (r.root, r.head);
        if let Some(tp) = tr_of(d, root).filter(|_| root != 0) {
            tp.heads[head].reroot_avoid.borrow_mut().take();
            tp.heads[head].reroot_rolled.set(0);
        }
    }
}

/// Section 59: a root recording completed the avoided path prefix: dropped without penalty (the next back-edge records again); after
/// [`REROOT_TRIES`] drops the constraint is given up.
pub fn abort_reroot(st: &mut State, id: TrId) {
    let d = d_of(st);
    d.tr.stats.reroot_drops += 1;
    if let Some(Slot {
        body: Body::Rec(r), ..
    }) = d.tr.slot(id)
    {
        let (root, head) = (r.root, r.head);
        if let Some(tp) = tr_of(d, root).filter(|_| root != 0) {
            let mut a = tp.heads[head].reroot_avoid.borrow_mut();
            if a.is_none() {
                // (section 92.3: a rolled unconstrained re-record)
                let r = &tp.heads[head].reroot_rolled;
                r.set(r.get().saturating_sub(1));
            }
            let left = a.as_ref().map_or(0, |x| x.1.saturating_sub(1));
            if left == 0 && a.is_some() {
                *a = None;
                d.tr.stats.reroot_gaveup += 1;
            } else if let Some(x) = a.as_mut() {
                x.1 = left;
            }
        }
    }
    finish_abort(st, id, "Reroot", AbortKind::Reroot);
}

/// Section 59: the path prefix the re-record of root `root` must not complete: the root's path up to the first step where the path of the side trace `side`
/// (attached to pre-roll exit `k`) leaves it. `None` when a path is unknown or the side trace's path never leaves the root's (a type-only difference).
fn reroot_avoid_path(
    paths: &crate::fx::HashMap<(u32, u32), std::rc::Rc<Vec<(u32, usize, u8)>>>,
    root: TrId,
    side: TrId,
    meta: &ExitMeta,
    k: usize,
) -> Option<std::rc::Rc<Vec<(u32, usize, u8)>>> {
    let r = paths.get(&(root.slot, root.gen))?;
    let s = paths.get(&(side.slot, side.gen))?;
    let snap = meta.snaps.get(meta.exits.get(k)?.snap as usize)?;
    let depth = u8::try_from(snap.frames.len()).ok()?;
    let &(pc0, pr0, d0) = s.first()?;
    if pc0 != snap.pc {
        return None;
    }
    let at = (1..r.len()).find(|&i| r[i].0 == pc0 && r[i].1 == pr0 && r[i].2 == depth)?;
    let mut i = 0;
    while at + i < r.len() && i < s.len() {
        let (a, b) = (r[at + i], s[i]);
        if a.0 != b.0 || a.1 != b.1 || a.2.wrapping_sub(depth) != b.2.wrapping_sub(d0) {
            break;
        }
        i += 1;
    }
    if at + i >= r.len() || i >= s.len() || i == 0 {
        return None;
    }
    Some(std::rc::Rc::new(r[..=at + i].to_vec()))
}

/// BUNDLE-L B: is the head `pc` of `pr` to be recorded without hoisted bounds guards?
pub fn head_nohoist(st: &mut State, pr: ProtoRef, pc: u32) -> bool {
    let am = active_member(st, pr);
    let d = d_of(st);
    tr_of(d, pr.0)
        .and_then(|tp| tp.head_index_in(pc, am).map(|i| tp.head(i).nohoist.get()))
        .unwrap_or(false)
}

/// Section 131B.2 (`hdrbar` bit 4): did a root recording of the head `pc` of `pr` have its peel across barriers declined (the loop pass then keeps
/// the rolled trace without building the peel)?
pub fn head_nopeel(st: &mut State, pr: ProtoRef, pc: u32) -> bool {
    let am = active_member(st, pr);
    let d = d_of(st);
    tr_of(d, pr.0)
        .and_then(|tp| tp.head_index_in(pc, am).map(|i| tp.head(i).nopeel.get()))
        .unwrap_or(false)
}

/// Section 221 (`hdrbar` bit 5): was a root of the head `pc` of `pr` flushed `Rerec` / `Ineffective` before?
pub fn head_reflushed(st: &mut State, pr: ProtoRef, pc: u32) -> bool {
    let am = active_member(st, pr);
    let d = d_of(st);
    tr_of(d, pr.0)
        .and_then(|tp| {
            tp.head_index_in(pc, am)
                .map(|i| tp.head(i).flushed_hash.get() != 0)
        })
        .unwrap_or(false)
}

/// Section 131B.2 (`hdrbar` bit 4): the loop pass declined the peel across barriers of the root recording / trace `id`: its head remembers it
/// (never reset; a mutant forgets it).
pub fn head_mark_nopeel(st: &mut State, id: TrId) {
    if mutants::active("hdrbar_nopeel_forgotten") {
        return;
    }
    let d = d_of(st);
    let (root, head) = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Rec(r), ..
        }) if r.side.is_none() => (r.root, r.head),
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) if t.side.is_none() => (t.root, t.head),
        _ => return,
    };
    if let Some(tp) = tr_of(d, root) {
        if head < tp.heads().len() {
            tp.head(head).nopeel.set(true);
        }
    }
}

/// P3 (`ncallee`): is the head `pc` of `pr` to be recorded with its callee guards out of the entry segment?
pub fn head_ncallee(st: &mut State, pr: ProtoRef, pc: u32) -> bool {
    if mutants::active("ncallee_never") {
        return false;
    }
    let am = active_member(st, pr);
    let d = d_of(st);
    d.tr.cfg.limits.ncallee != 0
        && tr_of(d, pr.0)
            .and_then(|tp| tp.head_index_in(pc, am).map(|i| tp.head(i).ncallee.get()))
            .unwrap_or(false)
}

/// P3 (`ncallee`): is a persistent entry failure of a root to set the head's flag? Pure rule: the knob is on, the flushed trace had a callee guard in its entry segment.
pub fn ncallee_due(ncallee: u32, entry_callee: bool) -> bool {
    ncallee != 0
        && (entry_callee || mutants::active("ncallee_without_entry_guard"))
        && !mutants::active("ncallee_never")
}

/// Section 160R (`snapwaste` / `snapneg`): the snapshot cap of a root recording of a prototype that already had `fails` snapshot overflows (0 = no cap).
pub fn snapwaste_cap(snapwaste: u32, neg: u32, fails: u8) -> u32 {
    if snapwaste == 0 || mutants::active("snapwaste_never") {
        return 0;
    }
    if neg & 1 == 0 || fails == 0 || mutants::active("snapneg_cap_ignored") {
        return snapwaste;
    }
    let shifted = snapwaste >> u32::from(fails).min(8);
    if mutants::active("snapneg_floor_ignored") {
        return shifted.max(1);
    }
    shifted.max(SNAPNEG_FLOOR.min(snapwaste))
}

/// Section 160R (`snapwaste`): does a recording with `snaps` snapshots under the cap `cap` end (`side`: a side recording, which the loop pass does not copy: never)?
pub fn snapwaste_over(cap: u32, side: bool, snaps: usize) -> bool {
    if cap == 0 || (side && !mutants::active("snapwaste_side_capped")) {
        return false;
    }
    if mutants::active("snapwaste_at_cap") {
        snaps >= cap as usize
    } else {
        snaps > cap as usize
    }
}

/// Section 160R (`snapneg` bit 1): is a root start refused because its prototype had `fails` snapshot overflows?
pub fn snapneg_refuses(neg: u32, fails: u8) -> bool {
    neg & 2 != 0 && fails > 0 && !mutants::active("snapneg_refuse_never")
}

/// Section 169AC (`doomed` bit 0): is a root start of a continuation head refused because its prototype had `fails` root recordings that ended `TooLong`?
pub fn doomed_cont_refuses(doomed: u32, fails: u8, cont: bool) -> bool {
    doomed & 1 != 0 && cont && fails > 0 && !mutants::active("doomed_cont_never")
}

/// Section 169AC (`doomed` bit 1): the IR budget of a side recording under a root prototype with `fails` earlier `TooLong` side recordings.
pub fn doomed_side_ins(doomed: u32, fails: u8, base: usize) -> usize {
    if doomed & 2 == 0 || fails == 0 || mutants::active("doomed_side_never") {
        base
    } else if mutants::active("doomed_side_quarter") {
        base / 4
    } else {
        base / 2
    }
}

/// Section 169AC (`doomed` bit 2): does a `FnShort` head whose last sample ended after a prefix with no branch and no call (`straight`: every invocation ends
/// there) predict its next sample? Bit 3: also a head with `rep` identical signatures in a row ([`DOOMED_FN_REPEATS`]).
pub fn doomed_fn_predicts(doomed: u32, rep: u8, straight: bool) -> bool {
    if doomed & 4 == 0 || mutants::active("doomed_fn_never") {
        return false;
    }
    if straight && !mutants::active("doomed_fn_straight_ignored") {
        return true;
    }
    if doomed & 8 == 0 {
        return false;
    }
    let need = DOOMED_FN_REPEATS + ((doomed >> 4) & 3) as u8;
    if mutants::active("doomed_fn_early") {
        rep + 1 >= need
    } else {
        rep >= need
    }
}

/// Section 169AC (`doomed` bit 1): the side-recording IR budget for recording `id` (a side recording; `base` otherwise).
pub fn side_ins_for(st: &mut State, id: TrId, base: usize) -> usize {
    let d = d_of(st);
    let doomed = d.tr.cfg.limits.doomed;
    if doomed & 2 == 0 {
        return base;
    }
    let fails = side_root_proto(d, id).map_or(0, |tp| tp.sidelong.get());
    let ins = doomed_side_ins(doomed, fails, base);
    if ins != base {
        d.tr.stats.doomed_side += 1;
    }
    ins
}

/// The root prototype of the trace that side recording `id` hangs off.
fn side_root_proto(d: &JitData, id: TrId) -> Option<&TrProto> {
    let link = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Rec(r), ..
        }) => r.side?,
        _ => return None,
    };
    let root = match d.tr.slot(link.parent) {
        Some(Slot {
            body: Body::Trace(p),
            ..
        }) => p.root,
        _ => return None,
    };
    tr_of(d, root).filter(|_| root != 0)
}

/// Section 169AC (`doomed` bit 2): should the `FnShort` recording of the head at `pc` of `pr` be skipped (predicted from its last samples)? When it should, the
/// sample is accounted for like a recorded one (same penalty, same promotion) with the signature of the last one.
pub fn doomed_fn_skip(st: &mut State, pr: ProtoRef, pc: u32) -> bool {
    let d = d_of(st);
    if d.tr.cfg.limits.doomed & 4 == 0 {
        return false;
    }
    let Some(tp) = tr_of(d, pr.0) else {
        return false;
    };
    let Some(i) = tp.head_index(pc) else {
        return false;
    };
    let h = &tp.heads[i];
    // (a prototype that may recurse records its entry head as a recursion probe: the leaf samples say nothing about the next invocation, `binary_trees`)
    if h.fnsig.get() == 0
        || tp.recursive.get()
        || tp.selfref.get()
        || !doomed_fn_predicts(d.tr.cfg.limits.doomed, h.fnrep.get(), h.fnstraight.get())
    {
        return false;
    }
    d.tr.stats.doomed_fn += 1;
    super::record::set_abort_at_sig(h.fnsig.get());
    true
}

/// Section 160R (`sidedefer`): does the side attempt of an exit wait? `reports` = the attempts so far including this one, `per` = the exits between two
/// reports.
pub fn sidedefer_waits(sd: u32, reports: u32, per: u32) -> bool {
    if sd == 0 || mutants::active("sidedefer_never") {
        return false;
    }
    if mutants::active("sidedefer_count_ignored") {
        return reports <= 1;
    }
    reports.saturating_mul(per) < sd
}

/// Section 160R (`snapwaste`): the cap of the next root recording of `pr` (see [`snapwaste_cap`]).
pub fn snap_cap_for(st: &mut State, pr: ProtoRef) -> u32 {
    let d = d_of(st);
    let l = &d.tr.cfg.limits;
    let (sw, neg) = (l.snapwaste, l.snapneg);
    if sw == 0 {
        return 0;
    }
    let fails = tr_of(d, pr.0).map_or(0, |tp| tp.snapfail.get());
    let cap = snapwaste_cap(sw, neg, fails);
    if cap < sw && cap != 0 {
        d.tr.stats.snap_shrunk += 1;
    }
    cap
}

/// Section 160R (`snapneg`): root recording `id` ended in a snapshot overflow: its prototype remembers it.
pub fn snap_overflow_note(st: &mut State, id: TrId) {
    let d = d_of(st);
    let root = match d.tr.slot(id) {
        Some(Slot {
            body: Body::Rec(r), ..
        }) if r.side.is_none() => r.root,
        _ => return,
    };
    d.tr.stats.snap_overflows += 1;
    if d.tr.cfg.limits.snapneg == 0 || mutants::active("snapneg_note_lost") {
        return;
    }
    if let Some(tp) = tr_of(d, root).filter(|_| root != 0) {
        tp.snapfail.set(tp.snapfail.get().saturating_add(1));
    }
}

/// Section 155H (`sidereplace`): the pure decision. `n` = exits through the hot exit of the side trace, `entries` = entries of the side trace since it was attached
/// (the parent's exit counter minus what it held at the attachment), `done` = replacements of the parent exit so far. True when the knob is on, the sample is at
/// least [`SIDEREPLACE_MIN_EXITS`], the exit took at least `pct` percent of the entries and the parent exit is within [`SIDEREPLACE_MAX`].
pub fn sidereplace_due(pct: u32, n: u64, entries: u64, done: u8) -> bool {
    if pct == 0 || mutants::active("sidereplace_never") {
        return false;
    }
    if done >= SIDEREPLACE_MAX && !mutants::active("sidereplace_unbounded") {
        return false;
    }
    if n < SIDEREPLACE_MIN_EXITS && !mutants::active("sidereplace_sample_ignored") {
        return false;
    }
    if mutants::active("sidereplace_rate_ignored") {
        return true;
    }
    n * 100 >= entries.max(n) * u64::from(pct)
}

/// Section 155H (`sidereplace`): which exits are judged at all (pure). Not judged: callee-guard exits (the `chainre` chains), exits whose counter counts twice (frame
/// exits: their sample is half the count and the census's 100 % cases there were legitimate chains: `lua_lexer` +27 % instructions), the LAST exit of a trace (its end: a recording
/// that stopped at a constant-false guard or at a site it cannot compile leaves through it on every entry, a new recording would end the same way) and the exits of side traces
/// whose parent is itself a side trace (they sit behind another recording's guards, and their exits are mostly type checks of the shared entry snapshot that a new recording from
/// the same exit fails the same way: 75 of the 83 replacements in `parser_combinator` were such pairs, +6.8 % instructions) and the families of a recursive prototype.
pub fn sidereplace_site_ok(
    callee_guard: bool,
    dbl: bool,
    exitno: usize,
    nexits: usize,
    parent_is_side: bool,
    recursive: bool,
) -> bool {
    if callee_guard || dbl || exitno >= nexits {
        return false;
    }
    // (a family whose prototype recurses grows chains of self-similar side traces, each link leaving through the same exit: a new recording from the first link
    // gives the same shape; `parser_combinator` +5.9 % instructions with 3 replacements of such links)
    if recursive && !mutants::active("sidereplace_recursive") {
        return false;
    }
    if exitno + 1 == nexits && !mutants::active("sidereplace_last_exit_judged") {
        return false;
    }
    !parent_is_side || mutants::active("sidereplace_side_parents")
}

/// Section 155H (`sidereplace`): the guard exit `exitno` (snapshot `snap`) of side trace `id` just became hot. A side trace follows the path of the ONE execution that
/// crossed its parent's threshold; when that was a rare path, nearly every entry leaves at a guard of the side trace again (type_entry: the outer loop counter's guard
/// failed on 95 % of 39458 entries, so every outer iteration went trace 1 -> 2 -> 4 -> 3). The first report of that exit decides: [`sidereplace_due`] on the exit's count and
/// the entries since the attachment; then the side trace is flushed with its subtree (the TR8 case, as `chain_check`: the parent's cell goes back to its landing address, the
/// counter restarts, the exit is `Free`) and the parent's exit records again after `hot_exit` more exits, on whatever path then runs. Callee-guard exits (the
/// `chainre` chains), preludes and entry checks are not judged. Returns whether `id` was flushed.
fn side_replace_check(st: &mut State, id: TrId, exitno: usize, snap: usize) -> bool {
    let d = d_of(st);
    let pct = d.tr.cfg.limits.sidereplace;
    if pct == 0 {
        return false;
    }
    let hot = u64::from(d.tr.cfg.hot_exit);
    let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot(id)
    else {
        return false;
    };
    let Some(sl) = t.side.filter(|sl| !sl.prelude) else {
        return false;
    };
    let Some(Slot {
        body: Body::Trace(p),
        ..
    }) = d.tr.slot(sl.parent)
    else {
        return false;
    };
    let k = sl.exit as usize;
    if k >= p.exits.len()
        || !sidereplace_site_ok(
            t.gk.get(snap).is_some_and(|g| g & 1 != 0),
            t.dbl.get(snap).copied().unwrap_or(false),
            exitno,
            t.exits.len(),
            p.side.is_some(),
            tr_of(d, t.root).is_some_and(|tp| tp.recursive.get()),
        )
    {
        return false;
    }
    let n = norm_count(t, exitno, t.exits[exitno].get());
    let entries = norm_count(p, k, p.exits[k].get()).saturating_sub(hot);
    let done = p.rep_done.get(k).copied().unwrap_or(u8::MAX);
    if !sidereplace_due(pct, n, entries, done) {
        return false;
    }
    let parent = sl.parent;
    let fnroot = tr_of(d, t.root).map(|tp| {
        let pc = tp.head(t.head).pc;
        (tp.is_fn_head(pc), tp.is_cont_head(pc), tp.recursive.get())
    });
    let (p_root, t_exits, t_gk, t_kids) = (
        p.side.is_none(),
        t.exits.len(),
        t.gk.get(snap).copied().unwrap_or(0),
        t.kids.len(),
    );
    vlog(d, || {
        format!(
            "sidereplace: side trace slot {} (parent slot {} root {p_root} exit {k}): exit {exitno} of {t_exits} (gk {t_gk}) took {n} of {entries} entries since the attachment, kids {t_kids}, family root (fn, cont, recursive) {fnroot:?}: flushed with its subtree (replacement {} of this exit)",
            id.slot, parent.slot, done + 1
        )
    });
    if let Some(Slot {
        body: Body::Trace(pt),
        ..
    }) = d.tr.slot_mut(parent)
    {
        pt.rep_done[k] = pt.rep_done[k].saturating_add(1);
    }
    d.tr.stats.side_replaced += 1;
    request_flush(st, id, FlushWhy::Chain);
    true
}

/// P3 (`chainre`): re-orders of one exit's child subtree after which the exit keeps its chain.
pub const CHAIN_MAX_EXIT: u8 = 3;
/// P3 (`chainre`): re-orders of one family after which no chain of it is re-ordered again.
pub const CHAIN_MAX_FAMILY: u32 = 12;
/// P3 (`chainre`): a re-order must save at least this many link visits per entry (percent of one link).
pub const CHAIN_GAIN_PCT: u64 = 100;
/// P3 (`chainre`): longest chain walked.
const CHAIN_WALK: usize = 64;

/// P3 (`chainre`): the pure decision. `v[0]` is the number of entries of the checked side trace (its link `0`), `v[i + 1]` the number of calls that left link `i` through its
/// callee-guard exit (= the entries of link `i + 1`): the chain has `m = v.len() - 1` links and `v[m]` calls leave the last one. The calls that took link `i` are
/// `v[i] - v[i + 1]`. `done`: re-orders of this link's attachment exit so far, `fam`: of the family. True when
///   * `v[0] >= chainn` (entries),
///   * link 0 is a pass-through: `v[1] * 100 >= v[0] * chainre` (at most `100 - chainre` percent of its entries take it),
///   * the chain has at least two links and the order of its links is worse than hotness order by at least [`CHAIN_GAIN_PCT`] percent of a link visit per entry
///     (the thrash bound: a uniform chain, which any order serves equally, never fires),
///   * the exit and the family are within their bounds.
pub fn chain_due(chainre: u32, chainn: u32, v: &[u64], done: u8, fam: u32) -> bool {
    if chainre == 0 || mutants::active("chain_never") || v.len() < 3 {
        return false;
    }
    if (done >= CHAIN_MAX_EXIT || fam >= CHAIN_MAX_FAMILY) && !mutants::active("chain_unbounded") {
        return false;
    }
    if v[0] < u64::from(chainn) {
        return false;
    }
    if v[1] * 100 < v[0] * u64::from(chainre) && !mutants::active("chain_pass_ignored") {
        return false;
    }
    let m = v.len() - 1;
    let mut shares: Vec<u64> = (0..m).map(|i| v[i].saturating_sub(v[i + 1])).collect();
    let cur: u64 = shares
        .iter()
        .enumerate()
        .map(|(i, s)| (i as u64 + 1) * s)
        .sum();
    shares.sort_unstable_by(|a, b| b.cmp(a));
    let ideal: u64 = shares
        .iter()
        .enumerate()
        .map(|(i, s)| (i as u64 + 1) * s)
        .sum();
    let gain = cur - ideal;
    gain * 100 >= v[0] * CHAIN_GAIN_PCT || mutants::active("chain_gain_ignored")
}

/// BUNDLE-G (`chaindepth`): the exit counters of the chain above exit `k` of trace `id`, from the top: `c[0]` is the counter of the exit that hosts the first link (the
/// calls that reached the chain), `c[i]` that of the callee-guard exit of link `i` (the calls that left it), the last is exit `k` of `id` itself, so `c.len() - 1` is
/// the number of links. Empty when exit `k` is not a callee-guard exit (nothing to cap) or `id` is not part of a chain. Counters only: no clock.
pub(crate) fn chain_counts(d: &JitData, id: TrId, k: usize) -> Vec<u64> {
    let is_cg = |t: &Trace, e: usize| t.gk.get(e).is_some_and(|g| g & 1 != 0);
    let mut c = Vec::new();
    match d.tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) if is_cg(t, k) => c.push(norm_count(t, k, t.exits[k].get())),
        _ => return c,
    }
    let mut cur = id;
    for _ in 0..512 {
        let Some(Slot {
            body: Body::Trace(t),
            ..
        }) = d.tr.slot(cur)
        else {
            break;
        };
        let Some(sl) = t.side.filter(|sl| !sl.prelude) else {
            break;
        };
        let Some(Slot {
            body: Body::Trace(p),
            ..
        }) = d.tr.slot(sl.parent)
        else {
            break;
        };
        let e = sl.exit as usize;
        if !is_cg(p, e) {
            break;
        }
        c.push(norm_count(p, e, p.exits[e].get()));
        cur = sl.parent;
    }
    if c.len() < 2 {
        return Vec::new();
    }
    c.reverse();
    c
}

/// BUNDLE-G (`chaindepth`): the calls a chain of at least `chaindepth` links must serve (percent of the calls that reach its first link) for the chain to be extended.
pub const CHAIN_COVER_PCT: u64 = 30;

/// BUNDLE-G (`chaindepth`): the pure rule over [`chain_counts`] (`hot`: exits a side trace waits for, i.e. what the counter of a link's parent exit held when the link was
/// started). A call that reached link `i` was matched there or left it, so the share of the calls that reach the chain and leave its last link is the product over the
/// links of `c[i] / (c[i-1] - hot)` (the calls that entered link `i` since it exists). True (no further link) when the chain has `cd` links and that share exceeds
/// `100 - CHAIN_COVER_PCT` percent: a wide, flat dispatch, where every further link makes all the unmatched calls pay one more pass-through for a share of about
/// `1 / (callees left)`.
pub fn chain_refuse_rule(cd: u32, c: &[u64], hot: u64) -> bool {
    if cd == 0
        || c.len() < 2
        || ((c.len() - 1) as u32) < cd
        || mutants::active("chaindepth_ignored")
    {
        return false;
    }
    if mutants::active("chaindepth_cover_ignored") {
        return true;
    }
    // fixed point, 1.0 = 1 << 20
    let one = 1u128 << 20;
    let mut left = one;
    for i in 1..c.len() {
        let entered = c[i - 1].saturating_sub(hot).max(1);
        let q = (u128::from(c[i]) * one / u128::from(entered)).min(one);
        left = left * q / one;
    }
    left * 100 > one * (100 - CHAIN_COVER_PCT) as u128
}

/// BUNDLE-G (`chaindepth`): [`chain_refuse_rule`] of the hot callee-guard exit `k` of trace `id`.
pub(crate) fn chain_refuse(d: &JitData, id: TrId, k: usize, cd: u32) -> bool {
    let c = chain_counts(d, id, k);
    chain_refuse_rule(cd, &c, u64::from(d.tr.cfg.hot_exit))
}

/// P3 (`chainre`): the callee-guard exit of trace `t` that carries the most exits: `(exit, count)` (the counter is normalised to one count per exit).
fn chain_exit(t: &Trace) -> Option<(usize, u64)> {
    t.exits
        .iter()
        .enumerate()
        .filter(|(k, _)| t.gk.get(*k).is_some_and(|g| g & 1 != 0))
        .map(|(k, c)| (k, norm_count(t, k, c.get())))
        .filter(|&(_, n)| n > 0)
        .max_by_key(|&(_, n)| n)
}

/// P3: all exits `t` took, including those counted before a counter was re-based ([`chain_check`]), in counter units.
fn trace_exits(t: &Trace) -> u64 {
    t.exits
        .iter()
        .enumerate()
        .map(|(k, c)| {
            u64::from(exit_count(c.get()))
                + t.chain_off.get(k).copied().unwrap_or(0)
                    * if t.dbl.get(k).copied().unwrap_or(false) {
                        2
                    } else {
                        1
                    }
        })
        .sum()
}

/// P3: the exit count of exit `k` of `t` as the number of exits (the counter of a frame-cell `mat_stub` exit counts twice per exit; `chain_off` holds what was
/// counted before the counter was re-based).
fn norm_count(t: &Trace, k: usize, c: u32) -> u64 {
    let n = u64::from(exit_count(c));
    t.chain_off.get(k).copied().unwrap_or(0)
        + if t.dbl.get(k).copied().unwrap_or(false) {
            n / 2
        } else {
            n
        }
}

/// P3 (`chainre`): exit `exitno` of trace `id` (a callee-guard exit of a side trace, which has a side trace attached) took another [`exit::CHAIN_EXITS`] exits. A megamorphic
/// call site is a chain of side traces ordered by recording time; a link that carries few calls but sits in front of the hot ones costs a pass-through (an exit stub and a
/// cell jump) per call. When the chain from this trace down passes [`chain_due`] the trace is flushed with everything below it, once per attachment exit (bounded by
/// [`CHAIN_MAX_EXIT`] / [`CHAIN_MAX_FAMILY`]): its parent's exit records the callee that is called now first, then the next one, so that the chain follows the current hotness.
/// Soundness: the flush of a side trace with its subtree is the TR8 case (the parent's cell goes back to its landing address, the counter restarts, the exit is `Free`; no code
/// address of the flushed traces is embedded anywhere: links go through cells), executed through [`request_flush`], so that inside the exit handler the blocks are parked and
/// retired at the next safe point (TR18) and the stubs of the flushed trace land in tier 1; the callee prototypes drop their TR32 edges with the traces. Returns whether `id` was flushed.
pub fn chain_check(st: &mut State, id: TrId, exitno: usize) -> bool {
    let d = d_of(st);
    let (chainre, chainn) = (d.tr.cfg.limits.chainre, d.tr.cfg.limits.chainn);
    if chainre == 0 {
        return false;
    }
    let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot(id)
    else {
        return false;
    };
    let Some(sl) = t.side.filter(|sl| !sl.prelude) else {
        return false;
    };
    if t.gk.get(exitno).is_none_or(|g| g & 1 == 0)
        || !matches!(t.exit_st.get(exitno), Some(SideSt::Has(_)))
    {
        return false;
    }
    let Some(Slot {
        body: Body::Trace(p),
        ..
    }) = d.tr.slot(sl.parent)
    else {
        return false;
    };
    let k = sl.exit as usize;
    let done = p.chain_done.get(k).copied().unwrap_or(u8::MAX);
    let mut v = vec![
        norm_count(p, k, p.exits[k].get()),
        norm_count(t, exitno, t.exits[exitno].get()),
    ];
    let mut cur = match t.exit_st[exitno] {
        SideSt::Has(c) => c,
        _ => return false,
    };
    for _ in 0..CHAIN_WALK {
        let Some(Slot {
            body: Body::Trace(ct),
            ..
        }) = d.tr.slot(cur)
        else {
            break;
        };
        let Some((k2, n)) = chain_exit(ct) else {
            v.push(0);
            break;
        };
        v.push(n);
        match ct.exit_st.get(k2) {
            Some(SideSt::Has(nx)) => cur = *nx,
            _ => break,
        }
    }
    let family = t.family;
    let parent = sl.parent;
    let fam_n = match d.tr.slot(family) {
        Some(Slot {
            body: Body::Trace(f),
            ..
        }) => f.chain_n,
        _ => 0,
    };
    d.tr.stats.chain_checks += 1;
    vlog(d, || {
        format!("chain check: side trace slot {} (parent slot {} exit {k}) counts {v:?} done {done} family {fam_n}", id.slot, parent.slot)
    });
    if !chain_due(chainre, chainn, &v, done, fam_n) {
        // the counter of the exit is re-based, so that the stub diverts again after another CHAIN_EXITS exits (the inline test is an equality: no mask on the hot path)
        if !mutants::active("chain_no_rebase") {
            let hot = d.tr.cfg.hot_exit;
            if let Some(Slot {
                body: Body::Trace(tm),
                ..
            }) = d.tr.slot_mut(id)
            {
                let c = tm.exits[exitno].get();
                let n = exit_count(c);
                if n > hot {
                    let dbl = tm.dbl.get(exitno).copied().unwrap_or(false);
                    tm.chain_off[exitno] += u64::from(n - hot) / if dbl { 2 } else { 1 };
                    tm.exits[exitno].set(hot | (c & EXIT_BLACK_BIT));
                }
            }
        }
        return false;
    }
    vlog(d, || {
        format!("chain re-order: side trace slot {} (parent slot {} exit {k}) counts {v:?}: flushed with its subtree (re-order {} of this exit)", id.slot, parent.slot, done + 1)
    });
    // the side attempts of the flushed links inside callee frames are given back to the `loopany` guard of the family: the re-recorded chain makes them again
    // (they would block the exits of the new chain after a few links otherwise; the bound of the re-order itself is `CHAIN_MAX_*`)
    let mut n_sub = 0u32;
    let mut stack = vec![id];
    while let Some(x) = stack.pop() {
        if let Some(Slot {
            body: Body::Trace(xt),
            ..
        }) = d.tr.slot(x)
        {
            n_sub += 1;
            stack.extend(xt.kids.iter().copied());
        }
    }
    if let Some(Slot {
        body: Body::Trace(pt),
        ..
    }) = d.tr.slot_mut(parent)
    {
        pt.chain_done[k] = pt.chain_done[k].saturating_add(1);
    }
    if let Some(Slot {
        body: Body::Trace(f),
        ..
    }) = d.tr.slot_mut(family)
    {
        f.chain_n += 1;
        f.la_sides = f.la_sides.saturating_sub(n_sub);
    }
    d.tr.stats.chain_flushes += 1;
    request_flush(st, id, FlushWhy::Chain);
    true
}

/// Section 155H (dynamic census of poor side traces, `RUSTYNAIL_JIT_VERBOSE=1`): one line per side trace that was entered, at its flush or at the close
/// of the state. `entries` is the exit counter of the parent's exit it hangs on (the stub keeps counting after the side trace is attached; no cost is added to
/// the hot path), `exits` the counters of the side trace's own exits (index = exit number, in guard order); `scripts/side-poor.py` aggregates. A side trace whose parent
/// was flushed first has no parent counter (`entries -1`). `parent` is the parent's trace number.
fn side_census_line(d: &JitData, t: &Trace, held: Option<&Trace>, tag: &str) {
    if d.tr.cfg.verbose == 0 {
        return;
    }
    let Some(link) = &t.side else { return };
    if t.censused.replace(true) {
        return;
    }
    // (`held`: the parent, already detached from its slot by its flush)
    let live = match d.tr.slot(link.parent) {
        Some(Slot {
            body: Body::Trace(p),
            ..
        }) => Some(p),
        _ => None,
    };
    let (entries, pno) = match held.or(live) {
        Some(p) => (
            p.exits
                .get(link.exit as usize)
                .map_or(-1i64, |c| norm_count(p, link.exit as usize, c.get()) as i64),
            i64::from(p.no),
        ),
        None => (-1, -1),
    };
    let ex: Vec<String> = t
        .exits
        .iter()
        .enumerate()
        .map(|(k, c)| norm_count(t, k, c.get()).to_string())
        .collect();
    eprintln!(
        "[sidecensus] {tag} trace {} parent {pno} exit {} prelude {} entries {entries} exits {}",
        t.no,
        link.exit,
        link.prelude,
        ex.join(",")
    );
}

/// BUNDLE-O O0: is the per-exit dump (`RUSTYNAIL_JIT_EXITDUMP=1`) on?
pub fn exit_dump_on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| rn_core::env_cache::get("RUSTYNAIL_JIT_EXITDUMP") == Some("1"))
}

/// BUNDLE-O O0: one line per exit of `t` that was taken (`RUSTYNAIL_JIT_EXITDUMP=1`).
fn exit_dump(t: &Trace, tag: &str) {
    if !exit_dump_on() {
        return;
    }
    let Some(m) = &t.xmeta else { return };
    for (k, c) in t.exits.iter().enumerate() {
        let n = exit_count(c.get());
        if n == 0 || k >= m.exits.len() {
            continue;
        }
        let sk = m.exits[k].snap as usize;
        let sn = m.snaps.head(sk);
        let code = m
            .snaps
            .frames_of(sk)
            .last()
            .map_or(sn.code_or(m.root_code), |f| f.code);
        // SAFETY: `code` is the code vector of a prototype the trace depends on (live while the trace is) and `pc` lies in it.
        let w = unsafe { *code.add(sn.pc as usize) };
        let op = rn_core::instruction::Instruction(w).opcode();
        let gk = t.gk.get(m.exits[k].snap as usize).copied().unwrap_or(0);
        eprintln!(
            "[exitdump] {tag} trace {} side {} head {} exit {k} n {n} pc {} op {:?} frames {} gk {gk} st {:?} fails {} last {:?} black {} land {:#x} link {}",
            t.no,
            t.side.is_some(),
            t.head,
            sn.pc,
            op,
            sn.nframes(),
            t.exit_st.get(k),
            t.fails.get(k).copied().unwrap_or(0),
            t.last.get(k).copied().flatten(),
            c.get() & EXIT_BLACK_BIT != 0,
            sn.land_addr,
            sn.link_cell != 0
        );
    }
}

/// `jit_tr_hot`'s decision (3.1), after the descriptor lookup.
fn hot(st: &mut State, ci: Ci, pr: ProtoRef, pc: u32) -> bool {
    safe_point(st);
    let d = d_of(st);
    let Some(tp) = tr_of(d, pr.0) else {
        return false;
    };
    let Some(i) = tp.head_index(pc) else {
        return false;
    };
    let h = tp.head(i);
    if d.tr.cfg.mode == TrMode::Off || !d.enabled {
        h.arm(i64::from(i32::MAX / 2));
        return false;
    }
    // A recording whose recorder is gone (root frame unwound, coroutine abandoned, hook disarmed) or that lost a
    // dependency never reports back: drop it here so the state can record again (contract: docs/JIT_TRACE.md 4.2).
    if let Some(aid) = d.tr.active {
        if rec_aborted_flag(d, aid) || !jit_hooks::rec_active_for(st) {
            finish_abort(st, aid, "Abandoned", AbortKind::Drop);
        }
    }
    let d = d_of(st);
    if h.state.get() != HeadState::Warm || d.tr.active.is_some() || jit_hooks::rec_active() {
        tp.rearm(i);
        return false;
    }
    if d.tr.global_pen > 0 {
        d.tr.global_pen -= i64::from(tp.hot);
        tp.rearm(i);
        return false;
    }
    let (wcall, wloop) = (d.tr.cfg.limits.wgcall, d.tr.cfg.limits.wgloop);
    let len = st.ci_lclosure(ci).map_or(8, |cl| {
        let w = wcall + loop_c_call_weight(st, ci, &cl, pc as usize, wloop);
        loop_len_w(cl.proto().code(), pc as usize, w)
    });
    let d = d_of(st);
    if !d.tr.warm_elapsed(len) {
        // P-G: the state has run loops for too short a time for a trace to pay off yet. BUNDLE-1: with the work gate the head fires
        // again as soon as the budget is used up (the head that was due first stays first: a gate that re-armed every head to the
        // full threshold changed the order in which the loops of a nest formed their traces, mandelbrot: 16 M entries instead of 1 M)
        let wg = u64::from(d.tr.cfg.limits.wgate);
        if wg != 0 && !mutants::active("wgate_full_rearm") {
            let left =
                (wg.saturating_sub(d.tr.warm_n) / len.max(1) + 1).min(i64::from(tp.hot) as u64);
            d.tr.warm_edges = left;
            h.arm(left as i64);
        } else {
            tp.rearm(i);
        }
        return false;
    }
    let Some(start) = d.tr.starter.or_else(|| DEFAULT_START.get().copied()) else {
        // no recorder yet (prototype before P3a): stay warm, look again much later
        h.arm(i64::from(i32::MAX / 2));
        return false;
    };
    // Section 82.1 (`pfam`): the counter of a family's main head fired: the member of the running iterator records (a free slot is taken for a
    // new iterator; every slot taken: refused, the dispatch stub then sends that iterator to tier 1)
    let mut at = None;
    if let Some(fi) = tp.fam_of(i).filter(|fi| fi.main == i) {
        let v = fam_value(st, ci, fi.a);
        let key = fi.key_of(&v);
        if fi.a == FAM_FN && !fi.on.get() && fi.key0.get() == 0 && fnfam_wanted(&v) {
            // (section 127B.1: a function-entry family is switched on at the head's first fire when the closure is a pipeline stage: once its
            // root is installed the head no longer fires, so a second key would never be seen by a recording)
            d_of(st).tr.stats.fam_on += 1;
            tp.fam_switch_on(i);
        }
        let d = d_of(st);
        if !fi.on.get() {
            // (a plain head until a recording of it sees an iterator other than the last one's: monomorphic loops never pay the dispatch)
            if fi.key0.get() == 0 || fi.key0.get() == key {
                fi.key0.set(key);
            } else {
                d.tr.stats.fam_on += 1;
                tp.fam_switch_on(i);
            }
        }
    }
    if let Some(fi) = tp.fam_of(i).filter(|fi| fi.main == i && fi.on.get()) {
        let v = fam_value(st, ci, fi.a);
        let key = fi.key_of(&v);
        let d = d_of(st);
        let Some(m) = tp.fam_member(fi, key, true) else {
            d.tr.stats.fam_full += 1;
            fi.clear_cache();
            tp.rearm(i);
            return false;
        };
        if tp.head(m).state.get() != HeadState::Warm {
            // (a stale cache entry sent a traced or blacklisted member's iterator here)
            fi.clear_cache();
            tp.rearm(i);
            return false;
        }
        d.tr.stats.fam_started += 1;
        // (the counter of the main head starts over: the next fire is another iterator's, or this one's after a failed recording)
        tp.rearm(i);
        at = Some(m);
    }
    // Section 218CA (`RUSTYNAIL_JIT_FORMREPLAY`, jit-knobs builds): a start the logged run never made parks the head for good
    #[cfg(feature = "jit-knobs")]
    match super::formlog::admit_root(tp.line, pc) {
        super::formlog::Admit::Record => {}
        super::formlog::Admit::Refuse => {
            tp.rearm(i);
            return false;
        }
        super::formlog::Admit::Veto => {
            tp.head(i).arm(i64::from(i32::MAX / 2));
            return false;
        }
    }
    let Ok(id) = begin_recording_at(st, pr, pc, at) else {
        return false;
    };
    if start(st, ci, id, pc) {
        true
    } else {
        abort_transient(st, id, "StartRefused");
        false
    }
}

/// `jit_tr_hot(thread, ci, head_pc, 0) -> 0 | 1` (3.1): called by the counting stub when the head counter went
/// negative, with the frame exact and before the head's block count. 1: a recording was armed (`ci.trap = 1` by the
/// recorder's start); the stub leaves to tier-1's `exit_at(H)` so the interpreter runs `H` in the hooked copy. 0:
/// continue at `pcl[H]`.
///
/// # Safety
/// Called only from compiled code with the running thread and its current Lua frame.
pub unsafe extern "C" fn jit_tr_hot(th: *mut Thread, ci: *mut CallInfo, a: u32, _b: u32) -> u32 {
    // SAFETY: `th` is the live thread pinned in `r12`, `ci` its current frame (`r13`).
    let (mut st, ci) = unsafe { (jit_hooks::state_from_thread(th.cast()), Ci::from_raw(ci)) };
    match ci_proto_ref(&mut st, ci) {
        Some(pr) => u32::from(hot(&mut st, ci, pr, a)),
        None => 0,
    }
}

/// Section 82.1 (`pfam`): the family key of an iterator value: a Lua closure's prototype (with `deep`, mixed with the prototypes / functions of its
/// upvalue closures), a C function's address, 1 for anything else. Never 0 (the free-slot mark).
pub fn fam_key(v: &rn_core::value::Value, deep: bool) -> u64 {
    let fkey = |v: &rn_core::value::Value| -> u64 {
        if let Some(cl) = v.as_lclosure() {
            cl.proto().as_ptr() as usize as u64
        } else if let Some(f) = v.as_light_cfn() {
            f as usize as u64
        } else if let Some(c) = v.as_cclosure() {
            c.f as usize as u64
        } else {
            0
        }
    };
    let mut k = fkey(v);
    if deep {
        if let Some(cl) = v.as_lclosure() {
            for i in 0..cl.nupvalues() {
                let u = cl.upval(i).get();
                let x = fkey(&u);
                if x != 0 {
                    k = (k ^ x.rotate_left(17 + 7 * i as u32)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                }
            }
        }
    }
    if k == 0 {
        1
    } else {
        k
    }
}

/// Section 82.1: the cell family `fi` sends iterator key `key` to, and whether the answer may be cached (`main`: the family's main head).
fn fam_target(tp: &TrProto, fi: &FamInfo, key: u64) -> usize {
    let main = tp.head(fi.main);
    match tp.fam_member(fi, key, false) {
        // (through the member's dispatch cell: its root's guarded entry, which checks everything the key does not)
        Some(m) if mutants::active("pfam_guard_free_entry") && tp.head(m).e2.get() != 0 => {
            tp.head(m).e2.as_ptr() as usize
        }
        Some(m) => tp.head(m).cell.as_ptr() as usize,
        // (a free slot: the counting stub, whose fire takes it; every slot taken: tier 1 runs the loop, the per-family failure memory)
        None if fi.keys.iter().any(|c| c.get() == 0) && main.state.get() == HeadState::Warm => {
            fi.to_count.as_ptr() as usize
        }
        None => {
            fi.full.set(fi.full.get().saturating_add(1));
            fi.to_pcl.as_ptr() as usize
        }
    }
}

/// `jit_tr_fam(thread, ci, head_pc, 0) -> 0` (section 82.1): the miss path of the family dispatch stub `F_H` of the generic-`for` head `head_pc`:
/// keys the running iterator `R[A]`, stores the cell the stub jumps through (a member's dispatch cell, the counting stub or the label) and the
/// iterator word in the one-entry cache. No Lua code runs, nothing is allocated or collected.
///
/// # Safety
/// Called only from compiled code with the running thread and its current Lua frame.
pub unsafe extern "C" fn jit_tr_fam(th: *mut Thread, ci: *mut CallInfo, a: u32, _b: u32) -> u32 {
    // SAFETY: as in `jit_tr_hot`.
    let (mut st, ci) = unsafe { (jit_hooks::state_from_thread(th.cast()), Ci::from_raw(ci)) };
    let Some(pr) = ci_proto_ref(&mut st, ci) else {
        return 0;
    };
    let d = d_of(&mut st);
    d.tr.stats.fam_dispatch += 1;
    let Some(tp) = tr_of(d, pr.0) else { return 0 };
    let Some(i) = tp.head_index(a) else { return 0 };
    let Some(fi) = tp.fam_of(i) else { return 0 };
    let v = fam_value(&st, ci, fi.a);
    let key = fi.key_of(&v);
    // SAFETY: the payload word of a value is its second word (`TValue` layout).
    let word = unsafe { *(&v as *const rn_core::value::Value as *const u64).add(1) };
    let cell = fam_target(tp, fi, key);
    // (section 127B.1: the previous misses move down one entry, the oldest is dropped)
    if !mutants::active("fam_cache_one") {
        for k in (1..FAM_CACHE_MORE).rev() {
            fi.cc_more[k].set(fi.cc_more[k - 1].get());
            fi.cl_more[k].set(fi.cl_more[k - 1].get());
        }
        fi.cc_more[0].set(fi.cc.get());
        fi.cl_more[0].set(fi.cl.get());
    }
    fi.cc.set(cell);
    fi.cl.set(word);
    0
}

/// `jit_tr_entry_fail(thread, ci, head_pc, 0)`: the persistent-entry-failure threshold of a trace was reached
/// (3.3): queues the flush (the failure path runs inside the trace's code block, TR18) and returns 0.
///
/// # Safety
/// Called only from compiled code with the running thread and its current Lua frame.
pub unsafe extern "C" fn jit_tr_entry_fail(
    th: *mut Thread,
    ci: *mut CallInfo,
    a: u32,
    b: u32,
) -> u32 {
    // SAFETY: as in `jit_tr_hot`.
    let (mut st, ci) = unsafe { (jit_hooks::state_from_thread(th.cast()), Ci::from_raw(ci)) };
    if let Some(pr) = ci_proto_ref(&mut st, ci) {
        let d = d_of(&mut st);
        d.tr.in_handler += 1; // a trace's failure path is running: defer the flush to the next safe point
        if !ci_spare_repair(&mut st, pr, a, b) {
            entry_fail_hot_at(&mut st, ci, pr, a, b);
        }
        let d = d_of(&mut st);
        d.tr.in_handler -= 1;
    }
    0
}

/// CP1: `jit_tr_ci_spare(thread, ci, depth, 0) -> 1 | 0`: the `CallH` target of the TR6b repair of a frame entered natively (a push or a native
/// return): makes sure `depth` `CallInfo` nodes follow the running frame, as a flat call would have (`luaE_extendCI`). 0 = allocation failure
/// (the trace then continues in tier 1 as before). No Lua code runs, nothing is collected, no trace metadata is touched.
///
/// # Safety
/// Called only from compiled code with the running thread and its current Lua frame (`thread.ci`).
pub unsafe extern "C" fn jit_tr_ci_spare(
    th: *mut Thread,
    ci: *mut CallInfo,
    depth: u32,
    _b: u32,
) -> u32 {
    // SAFETY: as in `jit_tr_hot`; `ci` is the running frame (`r13`), which in a lazy chain is not `thread.ci`.
    let (mut st, ci) = unsafe { (jit_hooks::state_from_thread(th.cast()), Ci::from_raw(ci)) };
    let mut n = depth as usize;
    if mutants::active("recci_short") {
        n = n.saturating_sub(1);
    }
    // (mutant `recci_lazy_stale`: behind `thread.ci`, which a lazy chain leaves stale)
    let from = if mutants::active("recci_lazy_stale") {
        st.ci()
    } else {
        ci
    };
    // SAFETY: `from` is a node of the thread's list.
    match unsafe { st.ensure_spare_ci_after(from, n) } {
        Some(added) => {
            if added > 0 {
                d_of(&mut st).tr.stats.rec_ci_added += 1;
            }
            1
        }
        None => 0,
    }
}

/// K4 (`cispare`): `jit_tr_ci_spare_root(thread, ci, depth, 0) -> 1 | 0`: the repair of the TR6b check at the entry of a root, called from the trace's entry
/// sequence (the frame is a running tier-1 frame, nothing of the trace is live yet): as [`jit_tr_ci_spare`], counted in `ci_root_repaired`.
/// 0 = allocation failure (the entry fails as before).
///
/// # Safety
/// Called only from compiled code with the running thread and its current Lua frame.
pub unsafe extern "C" fn jit_tr_ci_spare_root(
    th: *mut Thread,
    ci: *mut CallInfo,
    depth: u32,
    _b: u32,
) -> u32 {
    // SAFETY: as in `jit_tr_ci_spare`.
    let (mut st, ci) = unsafe { (jit_hooks::state_from_thread(th.cast()), Ci::from_raw(ci)) };
    let mut n = depth as usize;
    if mutants::active("rootci_short") {
        n = n.saturating_sub(1);
    }
    // SAFETY: `ci` is a node of the thread's list.
    match unsafe { st.ensure_spare_ci_after(ci, n) } {
        Some(added) => {
            if added > 0 {
                d_of(&mut st).tr.stats.ci_root_repaired += 1;
            }
            1
        }
        None => 0,
    }
}

/// C36 (`cispare`): the entry-failure threshold of head `pc` was reached; when the installed trace needs spare `CallInfo` nodes (`TR6b`, `meta.depth`) and the
/// running frame lacks them, they are allocated, the head's failure account restarts and no flush happens. Returns whether it repaired.
/// (Tier 1 with inlined built-ins (`t1inline`) never makes the call that would have extended the chain, so a leaf called at the deepest call depth reached so far
/// fails every entry of a trace with an intrinsic call: a flush re-records the same code, which is then refused as `Identical` and the head is blacklisted.)
fn ci_spare_repair(st: &mut State, pr: ProtoRef, pc: u32, ix: u32) -> bool {
    let d = d_of(st);
    if d.tr.cfg.limits.cispare & 1 == 0 || mutants::active("cispare_never") {
        return false;
    }
    let Some(tp) = tr_of(d, pr.0) else {
        return false;
    };
    let Some(i) = head_at(tp, pc, ix) else {
        return false;
    };
    if !tp.entry_fail_hot(i) {
        return false;
    }
    let depth = match tp.head(i).trace.get().and_then(|id| match d.tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => t.xmeta.as_ref().map(|m| m.depth),
        _ => None,
    }) {
        Some(n) if n > 0 => usize::from(n),
        _ => return false,
    };
    match st.ensure_spare_ci(depth) {
        Some(added) if added > 0 => {
            let d = d_of(st);
            d.tr.stats.ci_repaired += 1;
            if let Some(tp) = tr_of(d, pr.0).filter(|_| !mutants::active("cispare_flush_anyway")) {
                let h = tp.head(i);
                h.entry_fail.set(0);
                h.entry_ok.set(0);
                h.pending.set(0);
            }
            vlog(d_of(st), || {
                format!("cispare: head pc {pc}: {added} spare CallInfo node(s) allocated (trace needs {depth}), entry-failure account restarted")
            });
            // (mutant `cispare_flush_anyway`: the repair is made, the account stays and the flush follows)
            !mutants::active("cispare_flush_anyway")
        }
        _ => false,
    }
}

/// `jit_tr_move(thread, ci, 0, 0)`: `+tracemove` (8): moves the stack right before a trace entry.
///
/// # Safety
/// Called only from compiled code with the running thread and its current Lua frame.
pub unsafe extern "C" fn jit_tr_move(th: *mut Thread, _ci: *mut CallInfo, _a: u32, _b: u32) -> u32 {
    // SAFETY: as in `jit_tr_hot`.
    let mut st = unsafe { jit_hooks::state_from_thread(th.cast()) };
    // Section 98.3: a stack above `TRACEMOVE_BIG` slots moves once every `cap / TRACEMOVE_BIG` entries (each move copies the whole stack: a
    // recursion that enters a trace at every level until the stack overflows was quadratic, `s83_subtree` (6) ran 90 s under `+tracemove`)
    let every = (jit_hooks::stack_cap(&mut st) / TRACEMOVE_BIG).max(1) as u64;
    if every > 1 {
        let tick = TRACEMOVE_TICK.with(|c| {
            let v = c.get().wrapping_add(1);
            c.set(v);
            v
        });
        if tick % every != 0 {
            return 0;
        }
    }
    d_of(&mut st).tr.stats.moves += 1;
    jit_hooks::stress_move_stack(&mut st);
    0
}

/// Section 98.3: the stack size (slots) above which `+tracemove` moves only every `cap / TRACEMOVE_BIG`-th trace entry.
const TRACEMOVE_BIG: usize = 32 * 1024;

thread_local! {
    /// Section 98.3: the trace entries of big stacks under `+tracemove` (see [`jit_tr_move`]).
    static TRACEMOVE_TICK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

// ---- tier-1 lowering hook ---------------------------------------------------------------------------------

/// What the lowering hook decided for one head.
pub(crate) struct HeadLabels {
    pc: u32,
    d: crate::ir::L,
    c: crate::ir::L,
    m: Option<crate::ir::L>,
    /// F5: J4's promote-counter stub of the head (`None`: the nest is not warm in this version).
    w: Option<crate::ir::L>,
    /// Section 82.1: the family dispatch stub `F_H` (`None`: not a family head).
    f: Option<crate::ir::L>,
}

/// State of one run of the dispatch hook: the table it creates (or borrows, for a recompile of a prototype that
/// already has one) and the labels to resolve once the code is placed.
pub(crate) struct Dispatch<'t> {
    ext: Option<&'t TrProto>,
    owned: Option<Box<TrProto>>,
    labels: Vec<HeadLabels>,
    cfg: DispatchCfg,
    /// F5: J4's nests of the prototype (attached to the table by the first compile).
    nests: Vec<(u32, u32)>,
    region_first: bool,
    /// F5 `+allblack`: every head starts `Black`.
    all_black: bool,
    /// F5: the nests (pc ranges) whose heads this version has no dispatch for: the region of a promoted nest owns the
    /// loop, its heads are `Black` for good and need no `D_H`.
    skip: Vec<(u32, u32)>,
}

impl<'t> Dispatch<'t> {
    /// A first compile (`ext = None`: the table is created by the hook) or a recompile.
    pub(crate) fn new(cfg: DispatchCfg, ext: Option<&'t TrProto>) -> Dispatch<'t> {
        Dispatch {
            ext,
            owned: None,
            labels: Vec::new(),
            cfg,
            nests: Vec::new(),
            region_first: false,
            all_black: false,
            skip: Vec::new(),
        }
    }

    /// F5: J4's nests of the prototype (`scan_nests`); the table gets them attached by [`Dispatch::finish`].
    pub(crate) fn with_nests(mut self, nests: &[(u32, u32)], region_first: bool) -> Self {
        self.nests = nests.to_vec();
        self.region_first = region_first;
        self
    }

    /// F5 `+allblack`: every head of the new table starts `Black`.
    pub(crate) fn all_black(mut self, on: bool) -> Self {
        self.all_black = on;
        self
    }

    /// F5: no dispatch for the heads inside these (promoted) nests.
    pub(crate) fn skipping(mut self, skip: &[(u32, u32)]) -> Self {
        self.skip = skip.to_vec();
        self
    }

    /// `(pc, D_H label, C_H label)` of every head (tests).
    #[doc(hidden)]
    pub fn head_labels(&self) -> Vec<(u32, crate::ir::L, crate::ir::L)> {
        self.labels.iter().map(|l| (l.pc, l.d, l.c)).collect()
    }

    /// Bytes of the table created by the hook (0 without heads or for a borrowed table).
    pub(crate) fn table_bytes(&self) -> usize {
        self.owned.as_ref().map_or(0, |t| t.bytes())
    }

    fn resolve(&self, tp: &TrProto, base: usize, low: &Lowered, em: &Emitted) {
        let pcmap = crate::t15::runtime::pc_map(low, em);
        tp.set_pc_map(base, &crate::t15::runtime::land_map(low, em));
        let off = |l: crate::ir::L| em.label_off.get(l as usize).copied().flatten();
        for (i, h) in tp.heads().iter().enumerate() {
            let pcl = pcmap
                .get(h.pc as usize)
                .copied()
                .filter(|&o| o != 0)
                .map_or(0, |o| base + o as usize - 1);
            // (a head without labels in this version: the dispatch is gone, the promoted nest's region owns it)
            let hl = self.labels.iter().find(|l| l.pc == h.pc);
            let c = hl.and_then(|l| off(l.c)).map_or(0, |o| base + o);
            let m = hl.and_then(|l| l.m).and_then(off).map_or(0, |o| base + o);
            let w = hl.and_then(|l| l.w).and_then(off).map_or(0, |o| base + o);
            if tp.is_fam_member(i) {
                // Section 82.1: a member has the main head's counting stub and label (never the dispatch stub: a member's fallback re-entering
                // `F_H` would loop), no stack-move stub and no J4 stub
                let c = if mutants::active("pfam_member_cell_stub") {
                    hl.and_then(|l| l.f).and_then(off).map_or(c, |o| base + o)
                } else {
                    c
                };
                tp.set_version_w(i, c, 0, pcl, 0);
                continue;
            }
            tp.set_version_w(i, c, m, pcl, w);
            if tp.is_fam_main(i) {
                let f = hl.and_then(|l| l.f).and_then(off).map_or(0, |o| base + o);
                tp.set_fam_version(i, f, c, pcl);
            }
        }
    }

    /// First compile: resolves the labels against the placed code at `base`, arms the counters and hands the table
    /// over (`None` when the function has no candidate head).
    pub(crate) fn finish(
        mut self,
        base: usize,
        low: &Lowered,
        em: &Emitted,
    ) -> Option<Box<TrProto>> {
        let tp = self.owned.take()?;
        if !self.nests.is_empty() {
            tp.attach_nests(&self.nests, self.region_first);
        }
        if self.all_black {
            for i in 0..tp.heads().len() {
                tp.blacklist(i);
            }
        }
        self.resolve(&tp, base, low, em);
        tp.sync_all_nests();
        for i in 0..tp.heads().len() {
            if tp.head(i).ctr.get() != i32::MAX {
                tp.rearm(i);
            }
        }
        Some(tp)
    }

    /// Recompile (TR19b(c)): the version-install path rewrites every non-trace cell to the new version's labels
    /// in the same step that installs the version. `Traced` cells keep pointing at their traces.
    pub(crate) fn install_version(&self, base: usize, low: &Lowered, em: &Emitted) {
        if let Some(tp) = self.ext {
            self.resolve(tp, base, low, em);
        }
    }
}

/// R2: most continuation heads (targets of native returns) of one prototype (`TraceEnv::rec_sites` has this many entries).
pub const MAX_CONT_SITES: usize = 6;

/// Parameters of [`emit_dispatch`].
#[derive(Clone, Copy)]
pub(crate) struct DispatchCfg {
    pub hot: i32,
    pub always: bool,
    pub tracemove: bool,
    /// Section 82.1: `TrLimits::pfam` (0 with `+tracemove`).
    pub pfam: u32,
    pub seed: u32,
    pub line: i32,
    /// P-E2: the prototype may get a function-entry head (not vararg, `fnroot` limit on).
    pub fn_root: bool,
    /// P-M3: native self-recursion: function-entry heads also get continuation heads.
    pub recnat: bool,
    /// BUNDLE-K L1: `TrLimits::lazyci != 0`; `lazy_any`: `lazyci >= 2` (also prototypes whose `CALL`s want different result counts).
    pub lazy: bool,
    pub lazy_any: bool,
    /// E4 (`lazyloop`): a prototype with loops may be lazy-aware too.
    pub lazy_loop: bool,
    /// M1: a function with loops also gets the function-entry head (a loop-free path through it is what the recording sees).
    pub fn_loops: bool,
    /// R2: continuation heads for any callee load, native `RETURN0` (`TrLimits::recany`).
    pub rec_any: bool,
    /// BUNDLE-J (`centry`): the prototype was first hot when called from C: it gets the function-entry head although it has no `CALL`, as a generic function root.
    pub c_entered: bool,
    /// Section 78.2 (`fnleaf`): a loop-free function whose only calls are tail calls (`return setmetatable{...}`) gets the entry head too.
    pub fn_tail: bool,
}

fn mem(base: crate::ir::V, off: i32) -> M {
    M {
        base: Base::Reg(base),
        off,
    }
}

/// Emits, for every trace candidate head, the dispatch jump `D_H`, the counting stub `C_H` and (with `+tracemove`)
/// the stack-move stub, and routes every edge into the head through `D_H` (TR20). Runs as the region hook of
/// `lower_ex`, i.e. after the tier-1 code of every instruction and before the out-of-line code.
pub(crate) fn emit_dispatch(
    cx: &mut Cx<'_>,
    env: &RegionEnv<'_>,
    dis: &mut Dispatch<'_>,
) -> RegionOut {
    let c = dis.cfg;
    // Skip standalone loop heads for tiny statically constant numeric `for` loops (<= 4 trips) so outer loops
    // unroll them inline instead of paying millions of 3-trip trace entries/exits (kept under `always` mode).
    let tiny_const_for = |h: usize| -> bool {
        if c.always || h < 4 || !matches!(env.ops.get(h - 1), Some(Some(OpCode::Forprep))) {
            return false;
        }
        let a = env.ins[h - 1].a();
        let (i0, i1, i2) = (env.ins[h - 4], env.ins[h - 3], env.ins[h - 2]);
        if !matches!(env.ops[h - 4], Some(OpCode::Loadi))
            || !matches!(env.ops[h - 3], Some(OpCode::Loadi))
            || !matches!(env.ops[h - 2], Some(OpCode::Loadi))
            || i0.a() != a
            || i1.a() != a + 1
            || i2.a() != a + 2
        {
            return false;
        }
        let (vi, vl, vs) = (i0.sbx() as i64, i1.sbx() as i64, i2.sbx() as i64);
        if vs == 0 {
            return false;
        }
        let trips = if vs > 0 {
            if vl < vi {
                0
            } else {
                (vl - vi) / vs + 1
            }
        } else if vi < vl {
            0
        } else {
            (vi - vl) / (-vs) + 1
        };
        trips <= 4
    };
    let mut pcs: Vec<u32> = env
        .backedges
        .iter()
        .map(|&(_, h)| h)
        .filter(|&h| {
            let h = h as usize;
            env.kinds[h] != Kind::Stub
                && !env.follower[h]
                && !dis
                    .skip
                    .iter()
                    .any(|&(lo, hi)| (lo..=hi).contains(&(h as u32)))
        })
        .collect();
    // P-E2: a loop-free function that calls something gets the entry head (its callees are what a recording can inline)
    let fn_head = c.fn_root
        && (env.backedges.is_empty() || c.fn_loops)
        && env.kinds[0] != Kind::Stub
        && !env.follower[0]
        && (env.ops.iter().any(|o| matches!(o, Some(OpCode::Call)))
            || (c.c_entered && !mutants::active("centry_no_head"))
            || (c.fn_tail
                && env.ops.iter().any(|o| matches!(o, Some(OpCode::Tailcall)))
                // (section 78.7: every tail callee is a global or an upvalue (`return setmetatable{...}`), never a method or field of an argument
                // (`return self.task:run(m)`: a polymorphic dispatcher, awfy/richards +29 %))
                && (0..env.ins.len())
                    .filter(|&pc| matches!(env.ops[pc], Some(OpCode::Tailcall)))
                    .all(|pc| {
                        let a = env.ins[pc].a();
                        (1..=12usize)
                            .filter(|k| *k <= pc)
                            .find(|k| env.ins[pc - k].a() == a && env.ops[pc - k].is_some())
                            .is_some_and(|k| {
                                matches!(env.ops[pc - k], Some(OpCode::Gettabup | OpCode::Getupval))
                            })
                    }))
            || mutants::active("fn_head_calls_ignored"))
        && (!env.ops.iter().any(|o| matches!(o, Some(OpCode::Tbc)))
            || mutants::active("fn_head_tbc_ignored"));
    let mut conts: Vec<u32> = Vec::new();
    if fn_head {
        pcs.push(0);
        // P-M3: continuation heads: the instruction after a `CALL` whose callee was just read from an upvalue (a recursive
        // local function), where a native `RETURN` of a self-call continues (the "up" traces). R2 (`rec_any`): also a callee
        // read by `SELF` (method), `GETTABUP` (global function) or `GETFIELD`, at most `MAX_CONT_SITES` sites.
        if c.recnat {
            for (pc, i) in env.ins.iter().enumerate() {
                if !matches!(env.ops[pc], Some(OpCode::Call)) || pc + 1 >= env.ins.len() {
                    continue;
                }
                let a = i.a();
                let uv = if c.rec_any {
                    // R2: the callee load is the nearest instruction before the `CALL` that writes register `A`, up to 12 back (the
                    // arguments of a method call can take that many instructions)
                    (1..=12usize)
                        .filter(|k| *k <= pc)
                        .find(|k| env.ins[pc - k].a() == a && env.ops[pc - k].is_some())
                        .is_some_and(|k| {
                            matches!(
                                env.ops[pc - k],
                                Some(
                                    OpCode::Getupval
                                        | OpCode::SelfOp
                                        | OpCode::Gettabup
                                        | OpCode::Getfield
                                )
                            )
                        })
                } else {
                    (1..=3usize).filter(|k| *k <= pc).any(|k| {
                        matches!(env.ops[pc - k], Some(OpCode::Getupval))
                            && env.ins[pc - k].a() == a
                    })
                };
                let p = pc + 1;
                if uv
                    && env.kinds[p] != Kind::Stub
                    && !env.follower[p]
                    && conts.len() < MAX_CONT_SITES
                {
                    pcs.push(p as u32);
                    conts.push(p as u32);
                }
            }
        }
    }
    pcs.sort_unstable();
    pcs.dedup();
    let mut out = RegionOut::default();
    // (a function without loops still gets a table: it is the home of the dependency edges of its callers' traces)
    if dis.ext.is_none() {
        // Section 82.1 (`pfam`): the generic-`for` heads (the target of a `TFORLOOP` right behind its `TFORCALL`) get per-iterator families
        let mut fam: Vec<(u32, u8)> = if c.pfam & 15 != 0 && !c.tracemove {
            pcs.iter()
                .filter(|&&h| h != 0 && !conts.contains(&h))
                .filter_map(|&h| {
                    env.backedges.iter().find_map(|&(j, hh)| {
                        let j = j as usize;
                        (hh == h
                            && j >= 1
                            && matches!(env.ops.get(j), Some(Some(OpCode::Tforloop)))
                            && matches!(env.ops.get(j - 1), Some(Some(OpCode::Tforcall))))
                        .then(|| (h, env.ins[j - 1].a() as u8))
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        // Section 127B.1 (`pfam` bit 6, `fnfam`): the function-entry head of a function with loops that calls a closure read from one of its
        // upvalues (`filter(pred, src)`'s closure: `src()`, `pred(v)`) is keyed by the running closure (its prototype mixed with the prototypes of
        // its upvalue closures), so every pipeline instance gets its own root instead of one root whose callee guards fail for the others. Not for
        // the loop-free lazy-aware functions (BUNDLE-K L1: their region chains assume one family per prototype).
        if c.pfam & 64 != 0
            && c.pfam & 15 != 0
            && !c.tracemove
            && fn_head
            && !env.backedges.is_empty()
        {
            let upcall = (0..env.ins.len()).any(|pc| {
                matches!(env.ops[pc], Some(OpCode::Call | OpCode::Tailcall)) && {
                    let a = env.ins[pc].a();
                    (1..=12usize)
                        .filter(|k| *k <= pc)
                        .find(|k| env.ins[pc - k].a() == a && env.ops[pc - k].is_some())
                        .is_some_and(|k| matches!(env.ops[pc - k], Some(OpCode::Getupval)))
                }
            });
            if upcall {
                fam.insert(0, (0, FAM_FN));
            }
        }
        let tp = TrProto::new_fam(
            env.ins.len(),
            &pcs,
            c.hot,
            c.always,
            c.seed,
            c.line,
            &fam,
            (c.pfam & 15) as usize,
            c.pfam & 16 != 0,
            c.pfam & 32 != 0,
        );
        // BUNDLE-K L1: a loop-free function with the entry head of native recursion is lazy-aware (all of its traces, cells and heads)
        // (and every `CALL` of it wants the same number of results: the leave then completes the chain in line; with different counts it
        // calls the Rust helper at every exit, which cost `awfy/list` 6 % instructions)
        let mut has_open_call = false;
        let same_c = {
            let mut cs = env
                .ops
                .iter()
                .zip(env.ins.iter())
                .filter(|(o, _)| matches!(o, Some(OpCode::Call)))
                .map(|(_, i)| {
                    if i.c() == 0 {
                        has_open_call = true;
                    }
                    i.c()
                });
            let first = cs.next();
            cs.all(|x| Some(x) == first)
        };
        // A lazy native return does not update `thread.top`, so a `CALL C=0` continuation's inner entry skips its
        // `entry_top` check only when every reachable return of the prototype produces the exact same fixed result count.
        let open_ret_ok = if has_open_call {
            let last_pc = env.ops.len().saturating_sub(1);
            let last_targeted = env
                .ins
                .iter()
                .enumerate()
                .any(|(pc, ins)| match env.ops[pc] {
                    Some(OpCode::Jmp) => (pc as isize + 1 + ins.sj() as isize) as usize == last_pc,
                    Some(OpCode::Forprep) => pc + 2 + ins.bx() as usize == last_pc,
                    _ => false,
                });
            let mut ret_n: Option<u32> = None;
            let mut same_ret = true;
            for (pc, (o, i)) in env.ops.iter().zip(env.ins.iter()).enumerate() {
                // Skip compiler-emitted unreachable `RETURN` right after `TAILCALL` and untargeted implicit trailing `RETURN0`.
                if pc > 0 && matches!(env.ops[pc - 1], Some(OpCode::Tailcall)) {
                    continue;
                }
                if pc == last_pc
                    && !last_targeted
                    && matches!(o, Some(OpCode::Return0))
                    && pc > 0
                    && matches!(
                        env.ops[pc - 1],
                        Some(OpCode::Return | OpCode::Return0 | OpCode::Return1 | OpCode::Tailcall)
                    )
                {
                    continue;
                }
                let n = match o {
                    Some(OpCode::Return0) => Some(0),
                    Some(OpCode::Return1) => Some(1),
                    Some(OpCode::Return) => {
                        let b = i.b();
                        if b == 0 {
                            same_ret = false;
                            break;
                        }
                        Some(b - 1)
                    }
                    _ => None,
                };
                if let Some(n) = n {
                    match ret_n {
                        None => ret_n = Some(n),
                        Some(x) if x == n => {}
                        Some(_) => {
                            same_ret = false;
                            break;
                        }
                    }
                }
            }
            same_ret && ret_n.is_some()
        } else {
            true
        };
        let base =
            c.lazy && fn_head && c.recnat && !c.c_entered && open_ret_ok && (same_c || c.lazy_any);
        let lazy = base && env.backedges.is_empty();
        tp.lazy.set(lazy);
        tp.loops.set(!env.backedges.is_empty());
        // E4 (`lazyloop`, section 35.1): a prototype with loops is a candidate; whether it becomes lazy-aware is decided at the start of its first
        // recording (`lazy_loop_decide`: a function-entry recording with evidence of recursion), not here (most functions with loops are not
        // recursive, and a lazy family pays at its links and exits)
        if base && !lazy && c.lazy_loop {
            tp.lazy_st.set(LAZY_CAND);
        }
        for h in tp.heads() {
            h.lazy.set(lazy);
            if tiny_const_for(h.pc as usize) {
                h.ctr.set(i32::MAX);
            }
        }
        dis.owned = Some(Box::new(tp));
    }
    let tp: &TrProto = match (dis.ext, dis.owned.as_deref()) {
        (Some(t), _) => t,
        (None, Some(t)) => t,
        _ => return out,
    };
    if fn_head {
        tp.fn_head.set(true);
        *tp.conts.borrow_mut() = conts;
        if c.c_entered && !mutants::active("centry_not_promoted") {
            // (a C-entered function is a generic function root from its first recording: nothing to probe for)
            tp.cent.set(true);
            tp.fnpromo.set(true);
        }
    }
    for &pc in &pcs {
        let Some(i) = tp.head_index(pc) else {
            continue; // (a recompile never has heads the first compile did not)
        };
        let h = tp.head(i);
        let cell = h.cell.as_ptr() as usize as u64;
        let ctr = h.ctr.as_ptr() as usize as u64;
        let entry = h.entry.as_ptr() as usize as u64;
        let (d, cl, fire) = (cx.p.label(), cx.p.label(), cx.p.label());
        let pcl = cx.pcl[pc as usize];
        // D_H: the dispatch jump. Black and Traced heads pay exactly these three ops.
        cx.op(Op::Bind(d));
        cx.op(Op::Mov(7, cell));
        cx.ld(7, W::B8, mem(7, 0));
        cx.op(Op::JmpR(7));
        // C_H: the counting stub; falls into pcl[H], which is downstream of D_H.
        cx.op(Op::Bind(cl));
        cx.op(Op::Mov(0, ctr));
        cx.ld(1, W::B4, mem(0, 0));
        cx.op(Op::Sub(1, Src::Imm(1)));
        cx.st(W::B4, mem(0, 0), 1);
        cx.br(Cc::Lt, 1, Src::Imm(0), fire);
        cx.op(Op::Jmp(pcl));
        cx.op(Op::Bind(fire));
        cx.op(Op::CallH {
            f: jit_tr_hot as *const () as usize as u64,
            a: pc,
            b: 0,
        });
        if let Some(e) = cx.cfg.calls {
            cx.op(Op::ReloadFrame {
                stack_off: e.stack_off,
            });
        }
        cx.br(Cc::Eq, 0, Src::Imm(0), pcl);
        let x = cx.exit_at(pc);
        cx.op(Op::Jmp(x));
        let m = if c.tracemove && cx.cfg.calls.is_some() {
            let m = cx.p.label();
            cx.op(Op::Bind(m));
            cx.op(Op::CallH {
                f: jit_tr_move as *const () as usize as u64,
                a: pc,
                b: 0,
            });
            if let Some(e) = cx.cfg.calls {
                cx.op(Op::ReloadFrame {
                    stack_off: e.stack_off,
                });
            }
            cx.op(Op::Mov(7, entry));
            cx.ld(7, W::B8, mem(7, 0));
            cx.op(Op::JmpR(7));
            Some(m)
        } else {
            None
        };
        // Section 82.1: the family dispatch stub `F_H` (the main head's target): a hit of the one-entry cache (the iterator word of the last miss)
        // jumps through the cell the miss chose; a miss asks `jit_tr_fam`, which picks the member of the running iterator (or the counting stub, or
        // the label) and refills the cache
        let f = tp.fam_of(i).filter(|fi| fi.main == i).map(|fi| {
            let (f, slow) = (cx.p.label(), cx.p.label());
            let cl_addr = fi.cl.as_ptr() as usize as u64;
            let cc_addr = fi.cc.as_ptr() as usize as u64;
            let mut next = cx.p.label();
            cx.op(Op::Bind(f));
            // (section 127B.1: a function-entry family keys the frame's closure, the slot below `R[0]`)
            let key_at = if fi.a == FAM_FN {
                let mut m = crate::lower::fr(0, 8);
                m.off -= 16;
                m
            } else {
                crate::lower::fr(u32::from(fi.a), 8)
            };
            cx.ld(1, W::B8, key_at);
            cx.op(Op::Mov(7, cl_addr));
            cx.ld(0, W::B8, mem(7, 0));
            cx.br(Cc::Ne, 1, Src::V(0), next);
            cx.op(Op::Mov(7, cc_addr));
            cx.ld(7, W::B8, mem(7, 0));
            cx.ld(7, W::B8, mem(7, 0));
            cx.op(Op::JmpR(7));
            // (section 127B.1: the further entries, most recent miss first)
            for k in 0..FAM_CACHE_MORE {
                cx.op(Op::Bind(next));
                next = if k + 1 == FAM_CACHE_MORE {
                    slow
                } else {
                    cx.p.label()
                };
                cx.op(Op::Mov(7, fi.cl_more[k].as_ptr() as usize as u64));
                cx.ld(0, W::B8, mem(7, 0));
                cx.br(Cc::Ne, 1, Src::V(0), next);
                cx.op(Op::Mov(7, fi.cc_more[k].as_ptr() as usize as u64));
                cx.ld(7, W::B8, mem(7, 0));
                cx.ld(7, W::B8, mem(7, 0));
                cx.op(Op::JmpR(7));
            }
            cx.op(Op::Bind(slow));
            cx.op(Op::CallH {
                f: jit_tr_fam as *const () as usize as u64,
                a: pc,
                b: 0,
            });
            if let Some(e) = cx.cfg.calls {
                cx.op(Op::ReloadFrame {
                    stack_off: e.stack_off,
                });
            }
            cx.op(Op::Mov(7, cc_addr));
            cx.ld(7, W::B8, mem(7, 0));
            cx.ld(7, W::B8, mem(7, 0));
            cx.op(Op::JmpR(7));
            f
        });
        out.heads.push((pc, d));
        out.resume_overrides.push((pc, d));
        dis.labels.push(HeadLabels {
            pc,
            d,
            c: cl,
            m,
            w: env.warm_stub.get(&pc).copied(),
            f,
        });
    }
    out
}

// ---- test support -----------------------------------------------------------------------------------------

/// Snapshot of a head for tests.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadInfo {
    /// pc.
    pub pc: u32,
    /// State.
    pub state: HeadState,
    /// Counter.
    pub ctr: i32,
    /// Cell.
    pub cell: usize,
    /// `C_H`.
    pub c_addr: usize,
    /// Tracemove stub.
    pub m_addr: usize,
    /// `pcl[H]`.
    pub pcl_addr: usize,
    /// Trace entry.
    pub entry: usize,
    /// `k`.
    pub k: u8,
    /// `kt`.
    pub kt: u8,
    /// `rerec`.
    pub rerec: u8,
    /// Entry counters.
    pub entry_fail: u32,
    /// Entry counters.
    pub entry_ok: u32,
    /// Entry counters.
    pub pending: u32,
    /// Trace or recording.
    pub trace: Option<TrId>,
    /// F5: `W_H` (J4's promote-counter stub) in the current version.
    pub w_addr: usize,
    /// F5: the cell targets `W_H`.
    pub region_wait: bool,
    /// A2: the guard-free second entry cell and its signature.
    pub e2: usize,
    /// A2: see `e2`.
    pub e2sig: u32,
}

/// Snapshot of the heads of `pr`.
#[doc(hidden)]
pub fn head_infos(st: &mut State, pr: ProtoRef) -> Vec<HeadInfo> {
    with_tr(st, pr, |tp| {
        tp.heads()
            .iter()
            .enumerate()
            .map(|(i, h)| HeadInfo {
                pc: h.pc,
                state: h.state.get(),
                ctr: h.ctr.get(),
                cell: h.cell.get(),
                c_addr: h.c_addr.get(),
                m_addr: h.m_addr.get(),
                pcl_addr: h.pcl_addr.get(),
                entry: h.entry.get(),
                k: h.k.get(),
                kt: h.kt.get(),
                rerec: h.rerec.get(),
                entry_fail: h.entry_fail.get(),
                entry_ok: h.entry_ok.get(),
                pending: h.pending.get(),
                trace: h.trace.get(),
                w_addr: tp.ext[i].w_addr.get(),
                region_wait: tp.ext[i].region_wait.get(),
                e2: h.e2.get(),
                e2sig: h.e2sig.get(),
            })
            .collect()
    })
    .unwrap_or_default()
}

/// Attaches the exit metadata to the installed trace `id` (right after [`install`]); replaces an earlier one. `None`
/// when `id` is stale.
pub fn attach_exits(st: &mut State, id: TrId, meta: ExitMeta) -> Option<Arc<ExitMeta>> {
    match d_of(st).tr.slot_mut(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => {
            // F2a: an exit whose cell does not start at its tier-1 landing address is chained (a prelude's entry checks
            // continue in the root trace): nothing may replace that
            for (k, home) in t.cells_init.iter().enumerate() {
                // (S1: the cell of an exit with virtual-able frames starts at 0)
                if k < meta.snaps.len()
                    && meta.snaps.land(k) as usize != *home
                    && !(*home == 0 && meta.snaps.frame_side_ok(k))
                    && k < t.exit_st.len()
                {
                    black_exit(&mut t.exit_st, &t.exits, k);
                }
            }
            if t.no_start_side {
                for k in 0..meta.snaps.len() {
                    if meta.snaps.nframes(k) == 0 && k < t.exit_st.len() && meta.snaps.no_slots(k) {
                        black_exit(&mut t.exit_st, &t.exits, k);
                    }
                }
            }
            if let Some(ls) = t.ret_late_snap {
                for (k, e) in meta.exits.iter().enumerate() {
                    if e.snap == ls && k < t.exit_st.len() {
                        black_exit(&mut t.exit_st, &t.exits, k);
                    }
                }
            }
            let m = Arc::new(meta);
            t.xmeta = Some(Arc::clone(&m));
            Some(m)
        }
        _ => None,
    }
}

/// The live trace in `slot` and its exit metadata (the exit handler's lookup by `ExitArea.trace_id`).
pub fn exit_meta(st: &mut State, slot: u32) -> Option<(TrId, Arc<ExitMeta>)> {
    let sl = d_of(st).tr.slots.get(slot as usize)?;
    match &sl.body {
        Body::Trace(t) => Some((TrId { slot, gen: sl.gen }, Arc::clone(t.xmeta.as_ref()?))),
        _ => None,
    }
}

/// [`exit_meta`] without the reference count: a raw pointer to the metadata of the live trace in `slot` (P-L). The exit
/// handler uses it so that an exit costs no atomic increment and decrement (about 40 cycles of the ~127 an exit took).
///
/// Validity: the pointee is owned by the trace body (`Trace::xmeta`). While the handler runs (`in_handler > 0`, set by
/// [`handler_enter`], which the caller must call *before* the first use of the pointer and keep until its last) a flush
/// only parks the body in the graveyard ([`safe_point`] and [`retire`] do nothing while a handler is active), and
/// `attach_exits` runs only when a trace is installed, never inside a handler. So the pointer stays valid until
/// [`handler_leave`].
/// Fast exit-handler entry: looks up trace slot metadata and marks `in_handler += 1` in one `d_of(st)` lookup.
#[inline]
pub(crate) fn exit_enter(
    st: &mut State,
    slot: u32,
) -> Option<(TrId, *const ExitMeta, *mut JitData)> {
    let dp = rt::data_ptr(st);
    // SAFETY: `dp` is the live per-state `JitData` pointer (same contract as `d_of`).
    let d = unsafe { &mut *dp };
    let sl = d.tr.slots.get(slot as usize)?;
    match &sl.body {
        Body::Trace(t) => {
            let meta = Arc::as_ptr(t.xmeta.as_ref()?);
            let id = TrId { slot, gen: sl.gen };
            d.tr.in_handler += 1;
            Some((id, meta, dp))
        }
        _ => None,
    }
}

/// Leaves the exit handler using a cached `JitData` pointer (paired with [`exit_enter`]).
#[inline]
pub(crate) fn handler_leave_d(dp: *mut JitData) {
    // SAFETY: `dp` came from `exit_enter` for this state and stays live across the handler bracket.
    unsafe {
        let d = &mut *dp;
        d.tr.in_handler = d.tr.in_handler.saturating_sub(1);
    }
}

pub fn exit_meta_ptr(st: &mut State, slot: u32) -> Option<(TrId, *const ExitMeta)> {
    let sl = d_of(st).tr.slots.get(slot as usize)?;
    match &sl.body {
        Body::Trace(t) => Some((TrId { slot, gen: sl.gen }, Arc::as_ptr(t.xmeta.as_ref()?))),
        _ => None,
    }
}

/// What the slot `slot` of the trace table holds (diagnostics of the exit handler): "free", "recording", "trace
/// (side)", "trace (root)" or "trace without metadata".
#[doc(hidden)]
pub fn slot_kind(st: &mut State, slot: u32) -> &'static str {
    match d_of(st).tr.slots.get(slot as usize).map(|s| &s.body) {
        None => "out of range",
        Some(Body::Free) => "free",
        Some(Body::Rec(_)) => "recording",
        Some(Body::Trace(t)) if t.xmeta.is_none() => "trace without metadata",
        Some(Body::Trace(t)) if t.side.is_some() => "trace (side)",
        Some(Body::Trace(_)) => "trace (root)",
    }
}

/// Is `id` a live trace?
#[doc(hidden)]
pub fn trace_live(st: &mut State, id: TrId) -> bool {
    matches!(
        d_of(st).tr.slot(id),
        Some(Slot {
            body: Body::Trace(_),
            ..
        })
    )
}

thread_local! {
    /// Debugging aid (`RUSTYNAIL_JIT_ASMMAP=1`): the IR-to-code map of the trace being installed.
    static IRMAP: std::cell::RefCell<Option<Vec<(u32, usize, String, bool)>>> = const { std::cell::RefCell::new(None) };
}
/// Debugging aid: the IR-to-code map of the trace about to be installed (`(ref, code offset, op, guard)`).
pub fn set_irmap(m: Vec<(u32, usize, String, bool)>) {
    IRMAP.with(|c| *c.borrow_mut() = Some(m));
}

/// Section 187AV (`dj`): registers the proven link sequence of the freshly installed side trace `id` (its first instruction at `off` in the block, the entry
/// signature `sig` it was compiled against, `room`: it enters past the room checks) with the head whose `HeadData::e2` cell is at `link2_cell`: the
/// head's offer patches it to a direct jump now and whenever it makes the offer again, and writes the sequence back whenever it withdraws it.
pub fn dj_register(
    st: &mut State,
    id: TrId,
    off: usize,
    kind: super::asm::DjKind,
    cell: u64,
    sig: u32,
) {
    let d = d_of(st);
    let Some(base) = (match d.tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => t.block.as_ref().map(|b| b.addr()),
        _ => None,
    }) else {
        return;
    };
    let at = base + off;
    // SAFETY: `at` is inside the block of the trace just installed (the code is readable); its first instruction is a `mov` of a 64-bit immediate into a
    // register (`emit_link`): at least five bytes long, so that the `jmp rel32` replaces nothing but that instruction's bytes.
    let saved: [u8; 5] = unsafe { std::ptr::read(at as *const [u8; 5]) };
    if !(matches!(saved[0], 0x48 | 0x49 | 0x4C | 0x4D | 0xB8..=0xBF)) {
        return; // (not the instruction expected: the sequence stays as it is)
    }
    // SAFETY: `cell` is the address of `HeadData::e2` (the proven link, `SideEnv::link2_cell`) or `HeadData::rec` (a native push / return) of a head of the
    // root prototype of the trace just compiled, live while the trace is.
    let at_cell = if kind.is_rec() {
        head_off::REC
    } else {
        head_off::E2
    };
    let h = unsafe { &*((cell as usize - at_cell) as *const HeadData) };
    let arena: *mut crate::mem::CodeArena = &mut d.arena;
    h.dj.borrow_mut().push(DjSite {
        id,
        at,
        saved,
        sig,
        kind,
        to: 0,
        arena,
    });
    if let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot_mut(id)
    {
        t.dj = true;
    }
    h.dj_resync();
}

/// Section 187AV (`dj`, tests): [`dj_register`] for the head `head` (an index) of prototype `pr`.
#[doc(hidden)]
pub fn dj_register_head(
    st: &mut State,
    id: TrId,
    off: usize,
    kind: super::asm::DjKind,
    pr: ProtoRef,
    head: usize,
    sig: u32,
) {
    let Some(cell) = with_tr(st, pr, |tp| {
        if kind.is_rec() {
            &tp.head(head).rec as *const Cell<usize> as u64
        } else {
            &tp.head(head).e2 as *const Cell<usize> as u64
        }
    }) else {
        return;
    };
    dj_register(st, id, off, kind, cell, sig);
}

/// Section 187AV (`dj`, tests): the sites registered with head `head` of `pr`: `(address, the jump target now (0: none), the five bytes there)`.
#[doc(hidden)]
pub fn dj_sites(st: &mut State, pr: ProtoRef, head: usize) -> Vec<(usize, usize, [u8; 5])> {
    with_tr(st, pr, |tp| {
        tp.head(head)
            .dj
            .borrow()
            .iter()
            // SAFETY: the site is inside the block of a live trace (a registered site is removed by its trace's flush).
            .map(|s| {
                (s.at, s.to, unsafe {
                    std::ptr::read(s.at as *const [u8; 5])
                })
            })
            .collect()
    })
    .unwrap_or_default()
}

pub fn trace_block(st: &mut State, id: TrId) -> Option<(usize, usize)> {
    match d_of(st).tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => t.block.as_ref().map(|b| (b.addr(), b.size())),
        _ => None,
    }
}

/// Exit counters of trace `id`.
#[doc(hidden)]
pub fn trace_exit_counters(st: &mut State, id: TrId) -> Vec<u32> {
    match d_of(st).tr.slot(id) {
        Some(Slot {
            body: Body::Trace(t),
            ..
        }) => t.exits.iter().map(|c| exit_count(c.get())).collect(),
        _ => Vec::new(),
    }
}

/// The `(address, size)` of the blocks parked in the graveyard.
#[doc(hidden)]
pub fn grave_blocks(st: &mut State) -> Vec<(usize, usize)> {
    d_of(st)
        .tr
        .grave
        .iter()
        .filter_map(|t| t.block.as_ref().map(|b| (b.addr(), b.size())))
        .collect()
}

/// Number of live traces and of traces waiting in the graveyard.
#[doc(hidden)]
pub fn counts(st: &mut State) -> (u32, usize) {
    let d = d_of(st);
    (d.tr.live_traces, d.tr.grave.len())
}

/// The statistics of this state.
pub fn tr_stats(st: &mut State) -> TrStats {
    d_of(st).tr.stats.clone()
}

/// The recording active in this state, if any.
#[doc(hidden)]
pub fn active_recording(st: &mut State) -> Option<TrId> {
    d_of(st).tr.active
}

/// The global penalty still pending (back-edges).
#[doc(hidden)]
pub fn global_penalty(st: &mut State) -> i64 {
    d_of(st).tr.global_pen
}

/// Machine code of a *fake trace* (tests; there is no compile pipeline yet): increments the `u64` at `counter`,
/// optionally calls `handler(thread, ci, a, b)`, then jumps to `land` (`pcl[H]`, i.e. the trace "fails its entry"
/// and tier 1 continues; the computation is unchanged).
#[doc(hidden)]
pub fn fake_trace_code(counter: usize, land: usize, handler: Option<(u64, u32, u32)>) -> Vec<u8> {
    let mut p = Program::default();
    p.push(Op::Mov(0, counter as u64));
    p.push(Op::Ld {
        dst: 1,
        w: W::B8,
        m: mem(0, 0),
    });
    p.push(Op::Add(1, Src::Imm(1)));
    p.push(Op::St {
        w: W::B8,
        m: mem(0, 0),
        src: Src::V(1),
    });
    if let Some((f, a, b)) = handler {
        p.push(Op::CallH { f, a, b });
    }
    p.push(Op::Mov(7, land as u64));
    p.push(Op::JmpR(7));
    x86::emit(&p).expect("fake trace").code
}

/// What [`lower_probe`] found.
#[doc(hidden)]
pub struct Probe {
    /// The micro-ops of the whole function.
    pub ops: Vec<Op>,
    /// `(pc, D_H, C_H)` per head (empty without the hook).
    pub heads: Vec<(u32, crate::ir::L, crate::ir::L)>,
    /// The tier-1 label of every pc.
    pub pc_labels: Vec<Option<crate::ir::L>>,
}

fn caller_closure_proto(st: &mut State) -> Option<rn_core::value::Gc<rn_core::func::Proto>> {
    let ci = st.ci().previous()?;
    Some(rt::proto_of(st, ci)?.proto())
}

/// Lowers the calling Lua function with (`trace = true`) or without the dispatch hook and returns the micro-ops (the
/// "dump check" of the dispatch path, tests).
#[doc(hidden)]
pub fn lower_probe(st: &mut State, trace: bool) -> Option<Probe> {
    let p = caller_closure_proto(st)?;
    let d = d_of(st);
    let env = rt::call_env(st, d);
    let cfg = crate::lower::LowerCfg {
        code_addr: p.code_ptr() as usize,
        interrupt_addr: jit_hooks::interrupt_flag_addr(),
        calls: Some(env),
        consts: p.k(),
        t15_warmup: None,
    };
    if !trace {
        let mut low = crate::lower::lower(p.code(), cfg)?;
        return Some(Probe {
            ops: std::mem::take(&mut low.prog.ops),
            heads: Vec::new(),
            pc_labels: std::mem::take(&mut low.pc_labels),
        });
    }
    let mut dis = Dispatch::new(
        DispatchCfg {
            hot: 4,
            always: true,
            tracemove: d.tr.cfg.opts.tracemove,
            pfam: d.tr.cfg.limits.pfam,
            seed: 1,
            line: p.linedefined,
            fn_root: false,
            recnat: false,
            lazy: false,
            lazy_any: false,
            lazy_loop: false,
            fn_loops: false,
            rec_any: false,
            c_entered: false,
            fn_tail: false,
        },
        None,
    );
    let mut low = {
        let mut hook = |cx: &mut Cx<'_>, env: &RegionEnv<'_>| emit_dispatch(cx, env, &mut dis);
        crate::lower::lower_ex(p.code(), cfg, Some(&mut hook), false)?
    };
    Some(Probe {
        ops: std::mem::take(&mut low.prog.ops),
        heads: dis.head_labels(),
        pc_labels: std::mem::take(&mut low.pc_labels),
    })
}

/// `(bytes the state generated for the calling Lua function, bytes of the plain `lower` + `emit`)`: with traces off
/// they must be equal (the dump identity of 3.1, in-process).
#[doc(hidden)]
pub fn tier1_bytes(st: &mut State) -> Option<(Vec<u8>, Vec<u8>)> {
    let p = caller_closure_proto(st)?;
    let jp = p.jit.get() as usize;
    if jp <= rt::NOJIT {
        return None;
    }
    // SAFETY: a compiled prototype's `jit` is its live descriptor (the caller is running it).
    let jp = unsafe { &*(jp as *const JitProto) };
    let d = d_of(st);
    let mut env = rt::call_env(st, d);
    // section 121D: the inline-cache cells of the placed code (their address is embedded in it)
    env.ic = rt::ic_env(jp, d);
    let cfg = crate::lower::LowerCfg {
        code_addr: p.code_ptr() as usize,
        interrupt_addr: jit_hooks::interrupt_flag_addr(),
        calls: Some(env),
        consts: p.k(),
        t15_warmup: None,
    };
    let htramp = env.t1exit & 2 != 0;
    let low = crate::lower::lower(p.code(), cfg)?;
    let expected = x86::with_htramp(htramp, || x86::emit(&low.prog)).ok()?.code;
    // SAFETY: the block is the committed, readable code of the live descriptor.
    let actual = unsafe {
        std::slice::from_raw_parts(
            jp.block.addr() as *const u8,
            expected.len().min(jp.block.size()),
        )
    }
    .to_vec();
    Some((actual, expected))
}

/// BUNDLE-J: is the function-entry head of `pr` a C-entered function root (`centry`)?
pub fn fn_cent(st: &mut State, pr: ProtoRef) -> bool {
    let d = d_of(st);
    tr_of(d, pr.0).is_some_and(|tp| tp.is_cent())
}

/// BUNDLE-C: is the function-entry head of `pr` promoted to a generic function root (`fnpromo`)?
/// Section 78.1 (`stitch` bit 0): has the recursion probe of the prototype's function-entry head given up (the head is blacklisted, was
/// promoted to a generic function root or recorded [`STITCH_SETTLE_SAMPLES`] leaf samples) without the prototype ever recursing natively or
/// being marked self-referential?
/// `any` (`stitch` bit 5): no probe evidence needed, only the absence of recursion and self-reference.
pub fn fn_probe_settled(st: &mut State, pr: ProtoRef, pc: u32, any: bool) -> bool {
    let d = d_of(st);
    tr_of(d, pr.0).is_some_and(|tp| {
        !tp.recursive.get()
            && !tp.selfref.get()
            && (tp.fn_promoted()
                || (any && pc != 0)
                || tp.head_index(0).is_some_and(|i| {
                    tp.is_fn_head(0)
                        && (tp.head(i).state.get() == HeadState::Black
                            || tp.head(i).kl.get() >= STITCH_SETTLE_SAMPLES)
                }))
    })
}

pub fn fn_promoted(st: &mut State, pr: ProtoRef) -> bool {
    let d = d_of(st);
    tr_of(d, pr.0).is_some_and(|tp| tp.fn_promoted())
}

/// Section 39.1 (T1, `retfsel`): the head of the innermost loop of `code` that contains the instruction at `pc` (a backward `JMP`, `FORLOOP` or
/// `TFORLOOP` at `j` with target `h`, `h <= pc < j`; the largest such `h`). `None`: `pc` is in no loop of the function.
pub fn enclosing_loop_head(code: &[u32], pc: usize) -> Option<u32> {
    use rn_core::instruction::Instruction;
    use rn_core::ver::active::OpCode as O;
    let outer = mutants::active("retfsel_outer_loop");
    let mut best: Option<usize> = None;
    for (j, &w) in code.iter().enumerate() {
        let i = Instruction(w);
        let t = match i.opcode() {
            Some(O::Jmp) => j as i64 + 1 + i64::from(i.sj()),
            Some(O::Forloop | O::Tforloop) => j as i64 + 1 - i64::from(i.bx()),
            _ => continue,
        };
        if t < 0 || t > j as i64 {
            continue;
        }
        let t = t as usize;
        if t <= pc && pc < j && best.is_none_or(|b| if outer { t < b } else { t > b }) {
            best = Some(t);
        }
    }
    best.map(|b| b as u32)
}

/// Section 39.1 (T1, `retfsel`): may a side recording of a function-entry family pop its root frame into the caller? `caller_loop`: the state
/// of the head of the caller's innermost loop around the call site (`Some(true)` = root trace installed, `Some(false)` = a head without one,
/// `None` = no loop, or not a head); `recursive`: the popped prototype is among the frames from the caller down.
pub fn retf_sel_rule(caller_loop: Option<bool>, recursive: bool) -> bool {
    if mutants::active("retfsel_never") {
        return false;
    }
    (caller_loop == Some(true) || (caller_loop.is_some() && mutants::active("retfsel_untraced_ok")))
        && (!recursive || mutants::active("retfsel_recursion_ok"))
}

/// Section 39.2 (T3, `heatside`): may an exit of a full family (`nside` side traces, `maxside` the cap) be deferred towards a side trace beyond the cap?
/// Only while the family holds fewer than `maxside + extra`, the state has granted fewer than `budget` such side traces (`granted`) and the exit's trace
/// lies at most `maxdepth` side links below its family root (`depth`).
#[allow(clippy::too_many_arguments)]
pub fn heat_side_rule(
    nside: u32,
    maxside: u32,
    extra: u32,
    granted: u64,
    budget: u32,
    depth: u32,
    maxdepth: u32,
) -> bool {
    if extra == 0 || mutants::active("heatside_never") {
        return false;
    }
    (nside < maxside.saturating_add(extra) || mutants::active("heatside_cap_ignored"))
        && (granted < u64::from(budget) || mutants::active("heatside_budget_ignored"))
        && (depth <= maxdepth || mutants::active("heatdepth_ignored"))
}

/// Section 39.2 (T3, `heatside`): has a deferred exit been reported often enough (`reports` deferrals since its family filled up) to get its side trace?
pub fn heat_waited(reports: u8, wait: u32) -> bool {
    u32::from(reports) >= wait || mutants::active("heatwait_ignored")
}

/// Section 39.2 (T3): side links from the trace `id` up to its family root (0 = a root).
pub(crate) fn side_depth(d: &JitData, id: TrId) -> u32 {
    let mut n = 0;
    let mut cur = id;
    while let Some(Slot {
        body: Body::Trace(t),
        ..
    }) = d.tr.slot(cur)
    {
        match t.side {
            Some(l) if n < 1000 => {
                n += 1;
                cur = l.parent;
            }
            _ => break,
        }
    }
    n
}

/// Section 39.2 (T3, `heatside`): is a report of an exit that the rule deferred `hdefer` times a repeat (not another side attempt for the `loopany`
/// guard, which counts each exit once, at its first report: the deferrals of a full family must not trip it, 5.4 `dijkstra_routes` +6.6 % otherwise)?
pub fn heat_redeferred(hdefer: u8) -> bool {
    hdefer > 0 && !mutants::active("heatdefer_counts_la")
}
